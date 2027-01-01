//! Separate plugin startup options from external activation arguments to avoid treating internal switches as file-open requests.
//! @author kongweiguang

use std::{ffi::OsString, path::PathBuf};

use kerminal_application::{AppError, AppResult};

/// Dev mode must use an isolated data root; formal install changes still apply only on a normal restart.
#[derive(Clone, Debug, Default)]
pub struct PluginStartupOptions {
    pub safe_mode: bool,
    pub dev_plugin: Option<PathBuf>,
}

impl PluginStartupOptions {
    /// Consume only known plugin arguments; remaining arguments keep order and native encoding per the existing external activation contract.
    pub fn parse(
        arguments: impl IntoIterator<Item = OsString>,
        isolated_root: bool,
    ) -> AppResult<(Self, Vec<OsString>)> {
        let mut arguments = arguments.into_iter();
        let mut options = Self::default();
        let mut activation = Vec::new();
        if let Some(executable) = arguments.next() {
            activation.push(executable);
        }
        while let Some(argument) = arguments.next() {
            if argument == "--safe-mode" {
                options.safe_mode = true;
            } else if argument == "--dev-plugin" {
                if options.dev_plugin.is_some() || !isolated_root {
                    return Err(AppError::invalid(
                        "开发插件必须指定独立 KERMINAL_CONFIG_ROOT，且只能加载一个目录",
                    ));
                }
                let path = arguments
                    .next()
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .ok_or_else(|| AppError::invalid("--dev-plugin 必须指定绝对目录"))?;
                options.dev_plugin = Some(path);
            } else {
                activation.push(argument);
            }
        }
        if options.safe_mode && options.dev_plugin.is_some() {
            return Err(AppError::invalid("安全模式不加载开发插件"));
        }
        Ok((options, activation))
    }

    /// The environment is read once in the composition root so async tasks do not observe different arguments mid-startup.
    pub fn current() -> AppResult<(Self, Vec<OsString>)> {
        Self::parse(
            std::env::args_os(),
            std::env::var_os("KERMINAL_CONFIG_ROOT").is_some_and(|value| !value.is_empty()),
        )
    }
}
