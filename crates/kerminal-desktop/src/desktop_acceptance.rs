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
    // 原生性能探针只编译进验收构建，始终使用显式隔离根，不进入普通迁移或服务装配。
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
    // 离线校验必须早于配置迁移和桌面初始化；脚本只能读取显式指定的根目录。
    if let Some(exit_code) =
        crate::configuration_validation::run_from_args(std::env::args_os().skip(1))
    {
        return Some(exit_code);
    }
    // 导入只接收显式来源、目标与执行模式，不能让普通启动触及旧版真实数据。
    if let Some(exit_code) = crate::profile_import::run_from_args(std::env::args_os().skip(1)) {
        return Some(exit_code);
    }
    // 扩展页验收只使用显式测试目录与隔离根，不改变普通发行版的固定市场来源。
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
    // 列表性能验收使用正式外部工厂及分页运行服务，默认发行构建不开放独立探针入口。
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
    // 主机类型表单验收由隔离启动器的环境变量触发，普通启动不注册该入口。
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
                // 脚本验收不可弹原生 MessageBox，否则隐藏窗口失败会阻塞并打断用户的前台工作。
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
