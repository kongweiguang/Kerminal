//! Feature-gated acceptance CLI entry dispatchers isolated from the desktop startup root.
//!
//! @author kongweiguang

#[cfg(feature = "acceptance-metrics")]
use crate::native_list_probe;
#[cfg(all(feature = "acceptance", feature = "right-rail-acceptance"))]
use crate::plugin_extensions_acceptance;
#[cfg(all(windows, feature = "right-rail-acceptance"))]
use crate::plugin_host_form_acceptance;
#[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
use crate::plugin_list_performance_acceptance;
#[cfg(feature = "right-rail-acceptance")]
use crate::{
    external_plugin_acceptance, host_editor_acceptance, plugin_acceptance, right_rail_acceptance,
    settings_acceptance,
};

/// Dispatch any compiled acceptance CLI flag before configuration migration or window creation.
/// Returns Some(exit_code) when an acceptance mode handled the process invocation.
///
/// @author kongweiguang
pub(crate) fn try_run_acceptance_from_args() -> Option<i32> {
    #[cfg(not(feature = "acceptance-metrics"))]
    if std::env::args_os().nth(1).is_some_and(|argument| {
        argument == "--native-list-probe" || argument == "--native-list-probe-worker"
    }) {
        eprintln!("原生列表探针未编译；请使用 --features acceptance-metrics 构建。");
        return Some(2);
    }
    // Native performance probes compile only into acceptance builds, always use an explicit isolated root, and never enter regular migration or service assembly.
    #[cfg(feature = "acceptance-metrics")]
    if let Some(argument) = std::env::args_os().nth(1) {
        let result = if argument == "--native-list-probe" {
            Some(native_list_probe::run())
        } else if argument == "--native-list-probe-worker" {
            Some(native_list_probe::run_worker())
        } else {
            None
        };
        if let Some(result) = result {
            if let Err(error) = result {
                eprintln!("原生列表探针失败：{error}");
                return Some(1);
            }
            return Some(0);
        }
    }
    // Offline validation must precede the config root gate and desktop initialization; the script can only read the explicitly specified root directory.
    if let Some(exit_code) =
        crate::configuration_validation::run_from_args(std::env::args_os().skip(1))
    {
        return Some(exit_code);
    }
    // Extension page acceptance uses only explicit test directories and isolated roots, without changing the fixed marketplace source of regular releases.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--plugin-extensions-acceptance")
    {
        #[cfg(all(feature = "acceptance", feature = "right-rail-acceptance"))]
        {
            if let Err(error) = plugin_extensions_acceptance::run() {
                eprintln!("插件扩展页验收运行失败：{error}");
                return Some(1);
            }
            return Some(0);
        }
        #[cfg(not(all(feature = "acceptance", feature = "right-rail-acceptance")))]
        {
            eprintln!("插件扩展页验收需要 acceptance 与 right-rail-acceptance features");
            return Some(1);
        }
    }
    // List performance acceptance uses the formal external factory and paged runtime services; default release builds expose no standalone probe entry.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--plugin-list-performance-acceptance")
    {
        #[cfg(all(feature = "acceptance-metrics", feature = "right-rail-acceptance"))]
        {
            if let Err(error) = plugin_list_performance_acceptance::run() {
                eprintln!("插件列表性能验收运行失败：{error}");
                return Some(1);
            }
            return Some(0);
        }
        #[cfg(not(all(feature = "acceptance-metrics", feature = "right-rail-acceptance")))]
        {
            eprintln!("插件列表性能验收需要 acceptance-metrics 与 right-rail-acceptance features");
            return Some(1);
        }
    }
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--external-plugin-acceptance")
    {
        #[cfg(feature = "right-rail-acceptance")]
        {
            if let Err(error) = external_plugin_acceptance::run() {
                eprintln!("外部插件验收运行失败：{error}");
                return Some(1);
            }
            return Some(0);
        }
        #[cfg(not(feature = "right-rail-acceptance"))]
        {
            eprintln!("外部插件验收入口未编译；请使用 --features right-rail-acceptance 构建。");
            return Some(2);
        }
    }
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--plugin-acceptance")
    {
        #[cfg(feature = "right-rail-acceptance")]
        {
            if let Err(error) = plugin_acceptance::run() {
                eprintln!("插件验收运行失败：{error}");
                return Some(1);
            }
            return Some(0);
        }
        #[cfg(not(feature = "right-rail-acceptance"))]
        {
            eprintln!("插件验收入口未编译；请使用 --features right-rail-acceptance 构建。");
            return Some(2);
        }
    }
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--host-editor-acceptance")
    {
        #[cfg(feature = "right-rail-acceptance")]
        {
            if let Err(error) = host_editor_acceptance::run() {
                eprintln!("主机编辑器验收运行失败：{error}");
                return Some(1);
            }
            return Some(0);
        }
        #[cfg(not(feature = "right-rail-acceptance"))]
        {
            eprintln!("主机编辑器验收入口未编译；请使用 --features right-rail-acceptance 构建。");
            return Some(2);
        }
    }
    // Host form acceptance is triggered by an env var in the isolated launcher; regular startup does not register this entry.
    if std::env::var_os("KERMINAL_PLUGIN_HOST_FORM_OUTPUT").is_some() {
        #[cfg(all(windows, feature = "right-rail-acceptance"))]
        {
            if let Err(error) = plugin_host_form_acceptance::run() {
                eprintln!("主机类型表单验收运行失败：{error}");
                return Some(1);
            }
            return Some(0);
        }
        #[cfg(not(all(windows, feature = "right-rail-acceptance")))]
        {
            eprintln!(
                "主机类型表单验收入口未编译；需要 Windows 与 right-rail-acceptance features。"
            );
            return Some(2);
        }
    }
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--right-rail-drag-acceptance")
    {
        #[cfg(all(windows, feature = "right-rail-acceptance"))]
        {
            if let Err(error) = right_rail_acceptance::run_drag_acceptance() {
                eprintln!("右栏拖拽验收运行失败：{error}");
                return Some(1);
            }
            return Some(0);
        }
        #[cfg(not(all(windows, feature = "right-rail-acceptance")))]
        {
            eprintln!("右栏拖拽验收仅在启用 right-rail-acceptance 的 Windows 构建中可用。");
            return Some(2);
        }
    }
    #[cfg(feature = "right-rail-acceptance")]
    let settings_acceptance_requested = settings_acceptance::requested();
    #[cfg(not(feature = "right-rail-acceptance"))]
    let settings_acceptance_requested = std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--settings-acceptance");
    if settings_acceptance_requested {
        #[cfg(feature = "right-rail-acceptance")]
        {
            if let Err(error) = settings_acceptance::run() {
                eprintln!("设置验收运行失败：{error}");
                return Some(1);
            }
            return Some(0);
        }
        #[cfg(not(feature = "right-rail-acceptance"))]
        {
            eprintln!("设置验收入口未编译；请使用 --features right-rail-acceptance 构建。");
            return Some(2);
        }
    }
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--right-rail-acceptance")
    {
        #[cfg(feature = "right-rail-acceptance")]
        {
            if let Err(error) = right_rail_acceptance::run() {
                // Script acceptance must not pop a native MessageBox; a hidden window failure would block and interrupt the user's foreground work.
                eprintln!("右栏验收运行失败：{error}");
                return Some(1);
            }
            return Some(0);
        }
        #[cfg(not(feature = "right-rail-acceptance"))]
        {
            eprintln!("右栏验收入口未编译；请使用 --features right-rail-acceptance 构建。");
            return Some(2);
        }
    }
    None
}
