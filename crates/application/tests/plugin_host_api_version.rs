//! The compatibility of the single-source version of the host plugin API has been restored; no plugin processes or desktop operations are initiated.
//!
//! @author kongweiguang

use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use kerminal_application::{
    external_contributions::{ExternalContributionError, ExternalDeclarations, PreparedPlugin},
    plugins::HOST_API_VERSION,
};
use kerminal_domain::plugins::{PluginId, PluginVersion};
use kerminal_plugin_protocol::{ManifestPolicy, ValidatedPackage, parse_manifest};
use serde_json::json;

/// Based on the real protocol parsing list, we focus on the compatibility determination of the host API itself.
///
/// @author kongweiguang
fn prepared_plugin(api: &str) -> PreparedPlugin {
    let document = json!({
        "schema":1,"id":"acme.qrcode","name":{"en":"QR Code"},
        "description":{"en":"QR tools"},"version":"1.0.0","api":api,
        "publisher":"acme","runtime":{"kind":"none"},
        "views":{},"contributes":{}
    });
    let manifest = parse_manifest(
        &serde_json::to_vec(&document).unwrap(),
        ManifestPolicy::ThirdParty,
    )
    .unwrap();
    PreparedPlugin {
        id: PluginId::parse("acme.qrcode").unwrap(),
        version: PluginVersion::parse("1.0.0").unwrap(),
        directory: PathBuf::from("unused"),
        package: Arc::new(ValidatedPackage {
            manifest,
            files: BTreeMap::new(),
            views: BTreeMap::new(),
            configuration_schemas: BTreeMap::new(),
        }),
        native_views: BTreeMap::new(),
        localizations: BTreeMap::new(),
        resources: BTreeMap::new(),
    }
}

/// When the new capability plugin declares `>=1.1.0 <2.0.0`, the old 1.0 host must refuse to
/// assemble it. It cannot consider the lack of certain capabilities as compatibility. The plugin
/// identity is retained for easy identification during the installation process.
#[test]
fn api_1_1_only_plugin_is_rejected_by_legacy_1_0_host() {
    let plugin = prepared_plugin(">=1.1.0 <2.0.0");
    let error = ExternalDeclarations::prepare(&plugin, "1.0.0", "en")
        .expect_err("1.0 宿主不得接受 1.1 插件");
    // For reference matching and binding identities using references: Binding by value will remove
    // the payload of `Incompatible(String)`, and subsequent diagnostic formatting of `{error:?}`
    // will result in a value that has been partially moved by borrow, making it impossible to
    // compile.
    assert!(
        matches!(&error, ExternalContributionError::Incompatible(id) if id == "acme.qrcode"),
        "实际错误: {error:?}"
    );
}

/// The same plugin must be compatible with the current authoritative host contract (1.1.0). After
/// declaring convergence to a single constant, the directory assembly and startup verification will
/// show the same version.
#[test]
fn api_1_1_only_plugin_is_accepted_by_authoritative_host_version() {
    let plugin = prepared_plugin(">=1.1.0 <2.0.0");
    ExternalDeclarations::prepare(&plugin, HOST_API_VERSION, "en")
        .expect("当前宿主契约必须接受 1.1 插件");
}

/// When the old plugin still declares `^1.0`, the 1.1 host continues to accept it in a
/// backward-compatible manner according to semver standards. This prevents the single-source
/// upgrade from causing all existing plugins to become incompatible at once.
#[test]
fn legacy_caret_1_0_plugin_stays_compatible_with_1_1_host() {
    let plugin = prepared_plugin("^1.0");
    ExternalDeclarations::prepare(&plugin, HOST_API_VERSION, "en")
        .expect("旧 ^1.0 插件在 1.1 宿主仍须兼容");
}

/// The authoritative constant must still be 1.1.0. This ensures that any subsequent changes to the
/// value will not revert it back to 1.0, thereby preventing new functionality plugins from being
/// installed again. It also prevents accidental upgrades to the main version from destroying
/// compatibility with versions prior to ^1.0. The SDK and JSON-RPC versions are not subject to this
/// requirement.
#[test]
fn authoritative_host_api_version_is_pinned_to_1_1() {
    assert_eq!(HOST_API_VERSION, "1.1.0");
}
