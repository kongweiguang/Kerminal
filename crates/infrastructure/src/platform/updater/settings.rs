//! Updater endpoint, signature public key, and controlled configuration for download restrictions.
//!
//! @author kongweiguang

use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use cargo_packager_updater::{Config, WindowsConfig, WindowsUpdateInstallMode, url::Url};
use minisign_verify::PublicKey;
use semver::Version;

use kerminal_application::{AppError, AppResult};

#[cfg(windows)]
use super::windows_install;

/// Implement unified restrictions on the duration of requests and the maximum size of downloaded packages. This helps prevent unbounded operation or caching issues caused by remote metadata.
pub(super) const MAX_UPDATE_BYTES: u64 = 1024 * 1024 * 1024;

/// The configuration is updated only with endpoints, public keys, and the current version that are explicitly provided. Keys derived from any user environment variables are not used.
#[derive(Clone)]
pub struct UpdaterSettings {
    current_version: Version,
    config: Config,
    timeout: Duration,
    max_update_bytes: u64,
}

impl UpdaterSettings {
    /// The trusted root has been officially established, and sufficient space has been reserved in the installation package for downloading the necessary files. List checking process also has a limited time limit.
    ///
    /// @author kongweiguang
    pub fn from_release_config(
        current_version: &str,
        endpoint: &str,
        public_key: &str,
    ) -> AppResult<Self> {
        let endpoint = Url::parse(endpoint).map_err(|_| AppError::invalid("更新地址格式无效"))?;
        let decoded_key = STANDARD
            .decode(public_key)
            .map_err(|_| AppError::invalid("更新签名公钥格式无效"))?;
        let key_text = std::str::from_utf8(&decoded_key)
            .map_err(|_| AppError::invalid("更新签名公钥格式无效"))?;
        PublicKey::decode(key_text).map_err(|_| AppError::invalid("更新签名公钥格式无效"))?;

        Self::new(
            current_version,
            vec![endpoint],
            public_key.to_owned(),
            Duration::from_secs(300),
            MAX_UPDATE_BYTES,
        )
    }

    /// Fixed HTTPS, SemVer, passive NSIS settings, as well as resource limits. This ensures that both production and test endpoints follow the same validation criteria.
    pub fn new(
        current_version: &str,
        endpoints: Vec<Url>,
        public_key: String,
        timeout: Duration,
        max_update_bytes: u64,
    ) -> AppResult<Self> {
        Self::build(
            current_version,
            endpoints,
            public_key,
            timeout,
            max_update_bytes,
        )
    }

    /// Unify the validation process for both official and test configurations, to avoid granting more relaxed network policies during testing.
    fn build(
        current_version: &str,
        endpoints: Vec<Url>,
        public_key: String,
        timeout: Duration,
        max_update_bytes: u64,
    ) -> AppResult<Self> {
        if endpoints.is_empty()
            || endpoints
                .iter()
                .any(|endpoint| !is_allowed_endpoint(endpoint))
        {
            return Err(AppError::invalid("更新地址必须是无凭据的 HTTPS 地址"));
        }
        if public_key.trim().is_empty() {
            return Err(AppError::invalid("更新签名公钥不能为空"));
        }
        if timeout.is_zero() || timeout > Duration::from_secs(300) {
            return Err(AppError::invalid("更新请求超时时间无效"));
        }
        if max_update_bytes == 0 || max_update_bytes > MAX_UPDATE_BYTES {
            return Err(AppError::invalid("更新包大小限制无效"));
        }
        let current_version = Version::parse(current_version)
            .map_err(|_| AppError::invalid("当前应用版本不是有效 SemVer"))?;
        Ok(Self {
            current_version,
            config: Config {
                endpoints,
                pubkey: public_key,
                windows: Some(WindowsConfig {
                    installer_args: None,
                    install_mode: Some(WindowsUpdateInstallMode::Passive),
                }),
            },
            timeout,
            max_update_bytes,
        })
    }

    /// Updates are only available in the officially recognized installation formats. This prevents developers from creating executables that could trigger unauthorized installations.
    pub fn supports_current_runtime() -> bool {
        #[cfg(target_os = "linux")]
        {
            std::env::var_os("APPIMAGE").is_some()
        }
        #[cfg(target_os = "windows")]
        {
            windows_install::is_current_install()
        }
        #[cfg(target_os = "macos")]
        {
            is_current_macos_bundle()
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            false
        }
    }

    /// Return the order in which the frozen endpoints will be unfrozen. The checking logic will attempt to unfreeze each endpoint one by one, based on the remaining global time limit.
    pub(super) fn endpoints(&self) -> &[Url] {
        &self.config.endpoints
    }

    /// Leave the installer configuration and trust root for SDK Update; metadata is only read, and this contract is not reconstructed automatically.
    pub(super) fn config(&self) -> Config {
        self.config.clone()
    }

    /// A fixed current SemVer number is provided. The sorting rules used for determining whether to continue using the same Version of the SDK remain unchanged.
    pub(super) fn current_version(&self) -> &Version {
        &self.current_version
    }

    /// The metadata check temporarily reduced the single timeout period. When updating the object download, the original timeout period in the settings will be restored.
    pub(super) const fn download_timeout(&self) -> Duration {
        self.timeout
    }

    /// Return the maximum number of downloads after the signature process is completed. It’s important to ensure that the server’s metadata doesn’t alter this setting.
    pub(super) const fn max_update_bytes(&self) -> u64 {
        self.max_update_bytes
    }
}

/// In macOS in-place updates, only the main program within the application package is considered eligible for update. The raw development binaries are not considered valid bundles that can be replaced.
#[cfg(target_os = "macos")]
fn is_current_macos_bundle() -> bool {
    let Ok(executable) = std::env::current_exe() else {
        return false;
    };
    let Some(macos) = executable.parent() else {
        return false;
    };
    let Some(contents) = macos.parent() else {
        return false;
    };
    executable
        .file_name()
        .is_some_and(|name| name == "kerminal")
        && macos.file_name().is_some_and(|name| name == "MacOS")
        && contents.file_name().is_some_and(|name| name == "Contents")
        && contents
            .parent()
            .and_then(|bundle| bundle.extension())
            .is_some_and(|extension| extension == "app")
}

/// The update source must be a HTTPS connection without credentials, and this requirement applies to all build configurations.
fn is_allowed_endpoint(endpoint: &Url) -> bool {
    let has_safe_authority = endpoint.host().is_some()
        && endpoint.username().is_empty()
        && endpoint.password().is_none()
        && endpoint.fragment().is_none();
    has_safe_authority && endpoint.scheme() == "https"
}
