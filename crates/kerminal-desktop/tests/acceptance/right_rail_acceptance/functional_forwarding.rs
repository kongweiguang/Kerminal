//! Verify create, cancel, real data plane, stop, and delete loops for all four production SSH tunnel directions.
//!
//! @author kongweiguang

use std::{
    error::Error,
    ffi::OsStr,
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use gpui::{InputEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent};
use gpui_kit::{AnyWindowHandle, AsyncApp, Bounds, ElementId, Entity, Pixels};
use kerminal_application::{
    preferences::ThemeMode,
    sessions::{
        ShellCommandOutcome, ShellCommandRequest, TerminalCommandAvailability, UiSessionBinding,
    },
};
use kerminal_domain::{
    identity::HostId,
    operations::{
        ForwardEndpoint, ForwardKind, ForwardState, PortForwardConfig, ProxyApplyScope,
        ProxyProtocol, RemoteAccessScope,
    },
};
use kerminal_ui::{
    AppServices, RootView,
    features::operations::proxy_panel::{ProxyCurrentApplication, ProxyCurrentAvailability},
};

use super::{
    RightRailCaptureContext, ToolRailToolId, activate_dialog_tool,
    functional::{FunctionalRecord, checkpoint, poll_root},
};

const FIXTURE_WSL_DISTRIBUTION: &str = "Ubuntu-22.04";
const FIXTURE_CONNECT_TIMEOUT: Duration = Duration::from_millis(600);
const STOPPED_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const FIXTURE_READ_TIMEOUT: Duration = Duration::from_secs(2);
const FIXTURE_RESPONSE_TIMEOUT: Duration = Duration::from_secs(12);
const FIXTURE_RETRY_INTERVAL: Duration = Duration::from_millis(150);
const WSL_COMMAND_TIMEOUT: Duration = Duration::from_secs(12);

/// Keeps the configuration and protocol probe from different forwarding cases from being mixed.
struct ForwardCase {
    config: PortForwardConfig,
    label: &'static str,
    probe: ForwardProbe,
}

struct ForwardFixture {
    config: PortForwardConfig,
    forward_id: String,
    label: &'static str,
    probe: ForwardProbe,
}

#[derive(Clone, Copy)]
enum ForwardProbe {
    LocalHttp {
        bind_port: u16,
    },
    LocalSocks {
        bind_port: u16,
        destination_port: u16,
    },
    RemoteHttp {
        bind_port: u16,
        expected_body: &'static str,
    },
    RemoteSocks {
        bind_port: u16,
        destination_port: u16,
        expected_body: &'static str,
    },
}

struct LocalHttpFixture {
    port: u16,
    stopping: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<Result<(), io::Error>>>,
}

enum CleanupReadback {
    Deleted,
    State(ForwardState),
}

/// Verify all four tunnel types through the production add form in turn; remote SOCKS must also read back proxy variables in the same fixture shell.
///
/// @author kongweiguang
pub(super) async fn run(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
    services: &kerminal_ui::AppServices,
) -> Result<(), Box<dyn Error>> {
    let host_id = &capture.fixture_host_id;
    let run_id = capture
        .output_directory
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| io::Error::other("验收输出目录缺少唯一名称"))?;
    activate_dialog_tool(
        cx,
        root,
        window,
        ToolRailToolId::Ports,
        host_id,
        "ports functional",
    )
    .await?;
    verify_add_form_cancel(cx, root, window, capture, records).await?;

    let local_bind = unused_loopback_port()?;
    let local_config = acceptance_config(
        host_id,
        &fixture_forward_name(run_id, "local")?,
        ForwardKind::Local,
        local_bind,
        Some(capture.container_target_port),
    )?;
    run_forward_case(
        cx,
        root,
        window,
        capture,
        records,
        services,
        ForwardCase {
            config: local_config,
            label: "local",
            probe: ForwardProbe::LocalHttp {
                bind_port: local_bind,
            },
        },
    )
    .await?;

    let socks_bind = unused_loopback_port()?;
    let socks_config = acceptance_config(
        host_id,
        &fixture_forward_name(run_id, "dynamic-local")?,
        ForwardKind::Dynamic,
        socks_bind,
        None,
    )?;
    run_forward_case(
        cx,
        root,
        window,
        capture,
        records,
        services,
        ForwardCase {
            config: socks_config,
            label: "dynamic-local",
            probe: ForwardProbe::LocalSocks {
                bind_port: socks_bind,
                destination_port: capture.container_target_port,
            },
        },
    )
    .await?;

    let local_http = LocalHttpFixture::start()?;
    let remote_bind = unused_remote_loopback_port(cx).await?;
    let remote_config = acceptance_config(
        host_id,
        &fixture_forward_name(run_id, "remote")?,
        ForwardKind::Remote,
        remote_bind,
        Some(local_http.port),
    )?;
    run_forward_case(
        cx,
        root,
        window,
        capture,
        records,
        services,
        ForwardCase {
            config: remote_config,
            label: "remote",
            probe: ForwardProbe::RemoteHttp {
                bind_port: remote_bind,
                expected_body: "fixture-local-ok",
            },
        },
    )
    .await?;

    verify_client_only_fixture(cx, local_http.port).await?;
    let remote_socks_bind = unused_remote_loopback_port(cx).await?;
    let remote_socks_config = acceptance_config(
        host_id,
        &fixture_forward_name(run_id, "dynamic-remote")?,
        ForwardKind::RemoteDynamic,
        remote_socks_bind,
        None,
    )?;
    run_forward_case(
        cx,
        root,
        window,
        capture,
        records,
        services,
        ForwardCase {
            config: remote_socks_config,
            label: "dynamic-remote",
            probe: ForwardProbe::RemoteSocks {
                bind_port: remote_socks_bind,
                destination_port: local_http.port,
                expected_body: "fixture-local-ok",
            },
        },
    )
    .await?;
    drop(local_http);
    Ok(())
}

/// Record the formal form actually opening and cancel read-back; later directions still each go through the same production Add save path.
///
/// @author kongweiguang
async fn verify_add_form_cancel(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
) -> Result<(), Box<dyn Error>> {
    let dialog_open = window.update(cx, |_, window, app| {
        root.update(app, |root, root_cx| {
            root.open_right_rail_acceptance_forward_add(window, root_cx)
        })
    })?;
    if !dialog_open {
        return Err(io::Error::other("SSH 隧道新增表单生产入口未能打开").into());
    }
    checkpoint(
        cx,
        window,
        capture,
        records,
        "forward-add-dialog",
        "production_local_forward_form_opened_before_cancel",
    )
    .await?;
    verify_forward_form_feedback(cx, root, window, capture, records).await?;
    poll_root(
        cx,
        root,
        window,
        "取消 SSH 隧道新增表单",
        |root, _, cx| {
            Ok(root
                .close_right_rail_acceptance_forward_add(cx)
                .then_some(()))
        },
    )
    .await?;
    poll_root(
        cx,
        root,
        window,
        "新增表单取消回读",
        |root, _, cx| {
            Ok(root
                .right_rail_acceptance_forward_add_closed(cx)
                .then_some(()))
        },
    )
    .await?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        "forward-add-cancelled",
        "form_and_root_confirmation_owner_closed_after_cancel",
    )
    .await
}

/// All three themes trigger port errors via real submit buttons; the form remains and toast does not cover bottom actions.
///
/// @author kongweiguang
async fn verify_forward_form_feedback(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
) -> Result<(), Box<dyn Error>> {
    let host = &capture.fixture_host_id;
    let input_id = window.update(cx, |_, window, app| {
        root.update(app, |root, cx| {
            root.right_rail_acceptance_invalid_forward_port(host, window, cx)
        })
    })??;
    let submit_id: ElementId = "forward-start".into();
    let cancel_id: ElementId = "forward-cancel".into();
    for (mode, operation) in [
        (ThemeMode::Light, "forward-form-error-light"),
        (ThemeMode::Dark, "forward-form-error-dark"),
        (ThemeMode::System, "forward-form-error-system"),
    ] {
        window.update(cx, |_, _, app| {
            root.update(app, |root, cx| {
                root.set_right_rail_acceptance_theme(mode, cx);
                root.clear_right_rail_acceptance_forward_form_status(host, cx)
            })
        })??;
        let _ = super::frame_signature(cx, window)?;
        let before = (
            observed_bounds(cx, window, &input_id)?,
            observed_bounds(cx, window, &submit_id)?,
            observed_bounds(cx, window, &cancel_id)?,
        );
        click_observed_control(cx, window, &submit_id)?;
        poll_root(
            cx,
            root,
            window,
            "隧道表单校验错误",
            |root, _, _| {
                root.right_rail_acceptance_forward_form_status(host)
                    .map(|message| message.filter(|message| !message.trim().is_empty()))
            },
        )
        .await?;
        let _ = super::frame_signature(cx, window)?;
        let after = (
            observed_bounds(cx, window, &input_id)?,
            observed_bounds(cx, window, &submit_id)?,
            observed_bounds(cx, window, &cancel_id)?,
        );
        if !same_bounds(before.0, after.0)
            || !same_bounds(before.1, after.1)
            || !same_bounds(before.2, after.2)
        {
            return Err(io::Error::other("表单错误改变了字段或页脚按钮位置").into());
        }
        let toast = window
            .update(cx, |_, window, _| {
                window.debug_selector_bounds("rr-workbench-feedback-toast")
            })?
            .ok_or_else(|| io::Error::other("表单校验后的 toast 不在当前绘制帧"))?;
        if overlaps(toast, after.1) || overlaps(toast, after.2) {
            return Err(io::Error::other("表单错误 toast 遮挡提交或取消按钮").into());
        }
        checkpoint(
            cx,
            window,
            capture,
            records,
            operation,
            "invalid_port_kept_form_geometry_and_visible_unobstructed_toast",
        )
        .await?;
    }
    window.update(cx, |_, _, app| {
        root.update(app, |root, cx| {
            root.set_right_rail_acceptance_theme(ThemeMode::Light, cx);
            root.clear_right_rail_acceptance_forward_form_status(host, cx)
        })
    })??;
    Ok(())
}

/// Identify real inputs or buttons via Kit's current-frame nodes; invisible nodes cannot be layout evidence.
///
/// @author kongweiguang
fn observed_bounds(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    id: &ElementId,
) -> Result<Bounds<Pixels>, Box<dyn Error>> {
    window
        .update(cx, |_, window, _| {
            let node = gpui_kit::base::test_support::find(window, &[], id)
                .ok_or_else(|| io::Error::other(format!("缺少验收控件 {id:?}")))?;
            if !node.visible() {
                return Err(io::Error::other(format!("验收控件不可见 {id:?}")));
            }
            Ok(node.bounds())
        })?
        .map_err(Into::into)
}

/// Click control centers only into the private window, ensuring validation passes through real button events.
///
/// @author kongweiguang
fn click_observed_control(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    id: &ElementId,
) -> Result<(), Box<dyn Error>> {
    let position = observed_bounds(cx, window, id)?.center();
    window.update(cx, |_, window, app| {
        for event in [
            MouseMoveEvent {
                position,
                ..MouseMoveEvent::default()
            }
            .to_platform_input(),
            MouseDownEvent {
                button: MouseButton::Left,
                position,
                click_count: 1,
                ..MouseDownEvent::default()
            }
            .to_platform_input(),
            MouseUpEvent {
                button: MouseButton::Left,
                position,
                click_count: 1,
                ..MouseUpEvent::default()
            }
            .to_platform_input(),
        ] {
            let _ = window.dispatch_event(event, app);
        }
    })?;
    Ok(())
}

/// Tolerate only floating-point drawing rounding, avoiding treating visible layout jitter as stable.
///
/// @author kongweiguang
fn same_bounds(first: Bounds<Pixels>, second: Bounds<Pixels>) -> bool {
    (first.origin.x.as_f32() - second.origin.x.as_f32()).abs() < 0.05
        && (first.origin.y.as_f32() - second.origin.y.as_f32()).abs() < 0.05
        && (first.size.width.as_f32() - second.size.width.as_f32()).abs() < 0.05
        && (first.size.height.as_f32() - second.size.height.as_f32()).abs() < 0.05
}

/// Compare rectangle intersection directly, avoiding guessing from toast stacking whether underlying buttons are covered.
///
/// @author kongweiguang
fn overlaps(first: Bounds<Pixels>, second: Bounds<Pixels>) -> bool {
    first.origin.x < second.origin.x + second.size.width
        && second.origin.x < first.origin.x + first.size.width
        && first.origin.y < second.origin.y + second.size.height
        && second.origin.y < first.origin.y + first.size.height
}

/// Use independent names and config per type, cleaning up resources by the same ID after any lifecycle failure.
///
/// @author kongweiguang
async fn run_forward_case(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
    services: &AppServices,
    case: ForwardCase,
) -> Result<(), Box<dyn Error>> {
    let ForwardCase {
        config,
        label,
        probe,
    } = case;
    poll_root(
        cx,
        root,
        window,
        "通过生产表单创建 fixture 隧道",
        |root, window, cx| {
            root.create_right_rail_acceptance_forward(&config, window, cx)
                .map(|started| started.then_some(()))
        },
    )
    .await?;
    let forward_id = poll_root(
        cx,
        root,
        window,
        "回读 fixture 隧道 ID",
        |root, _, cx| root.right_rail_acceptance_forward_id(&config, cx),
    )
    .await?;
    let fixture = ForwardFixture {
        config,
        forward_id,
        label,
        probe,
    };
    let lifecycle =
        run_forward_lifecycle(cx, root, window, capture, records, services, &fixture).await;
    if let Err(primary_error) = lifecycle {
        if let Err(cleanup_error) = cleanup_forward(cx, root, window, &fixture).await {
            return Err(io::Error::other(format!(
                "{} 隧道验收失败：{primary_error}；清理原 ID 也失败：{cleanup_error}",
                fixture.label
            ))
            .into());
        }
        return Err(primary_error);
    }
    Ok(())
}

/// After saving verify the real protocol, stop, and confirmed delete; remote proxy restore verification must span deletion of the original definition.
///
/// @author kongweiguang
async fn run_forward_lifecycle(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
    services: &AppServices,
    fixture: &ForwardFixture,
) -> Result<(), Box<dyn Error>> {
    checkpoint(
        cx,
        window,
        capture,
        records,
        operation_name(fixture.label, "created"),
        "production_snapshot_returned_unique_stopped_forward_id",
    )
    .await?;
    if fixture.label == "dynamic-remote" {
        verify_proxy_unavailable_notice(cx, root, window, capture, records, fixture).await?;
    }
    poll_root(
        cx,
        root,
        window,
        "启动 fixture SSH 隧道",
        |root, _, cx| {
            root.start_right_rail_acceptance_forward(&fixture.config, &fixture.forward_id, cx)
                .map(|started| started.then_some(()))
        },
    )
    .await?;
    poll_root(
        cx,
        root,
        window,
        "回读 fixture 隧道活动态",
        |root, _, cx| {
            root.right_rail_acceptance_forward_state_ready(
                &fixture.config,
                &fixture.forward_id,
                ForwardState::Active,
                cx,
            )
            .map(|ready| ready.then_some(()))
        },
    )
    .await?;
    verify_active_data_plane(cx, fixture).await?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        operation_name(fixture.label, "active"),
        "real_http_or_socks5_connect_returned_expected_fixture_body",
    )
    .await?;
    let proxy_binding = if fixture.label == "dynamic-remote" {
        Some(verify_proxy_application(cx, root, window, capture, records, services, fixture).await?)
    } else {
        None
    };

    poll_root(
        cx,
        root,
        window,
        "停止 fixture SSH 隧道",
        |root, _, cx| {
            root.stop_right_rail_acceptance_forward(&fixture.config, &fixture.forward_id, cx)
                .map(|started| started.then_some(()))
        },
    )
    .await?;
    poll_root(
        cx,
        root,
        window,
        "回读 fixture 隧道停止态",
        |root, _, cx| {
            root.right_rail_acceptance_forward_state_ready(
                &fixture.config,
                &fixture.forward_id,
                ForwardState::Stopped,
                cx,
            )
            .map(|ready| ready.then_some(()))
        },
    )
    .await?;
    verify_stopped_data_plane(cx, fixture).await?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        operation_name(fixture.label, "stopped"),
        "same_forward_id_stopped_and_data_plane_refused_connections",
    )
    .await?;

    if fixture.label == "local" {
        open_forward_delete_confirmation(cx, root, window, fixture).await?;
        checkpoint(
            cx,
            window,
            capture,
            records,
            "forward-delete-confirmation",
            "production_delete_confirmation_opened_for_exact_forward",
        )
        .await?;
        poll_root(
            cx,
            root,
            window,
            "取消 fixture 隧道删除确认",
            |root, _, cx| {
                root.cancel_right_rail_acceptance_forward_delete(
                    &fixture.config,
                    &fixture.forward_id,
                    cx,
                )
                .map(|cancelled| cancelled.then_some(()))
            },
        )
        .await?;
        poll_root(
            cx,
            root,
            window,
            "确认取消后原定义仍处于停止态",
            |root, _, cx| {
                if root.right_rail_acceptance_forward_delete_confirmation_ready(
                    &fixture.config,
                    &fixture.forward_id,
                    cx,
                )? {
                    return Ok(None);
                }
                root.right_rail_acceptance_forward_state_ready(
                    &fixture.config,
                    &fixture.forward_id,
                    ForwardState::Stopped,
                    cx,
                )
                .map(|ready| ready.then_some(()))
            },
        )
        .await?;
        checkpoint(
            cx,
            window,
            capture,
            records,
            "forward-delete-cancelled",
            "same_forward_definition_remains_stopped_after_cancel",
        )
        .await?;
    }
    open_forward_delete_confirmation(cx, root, window, fixture).await?;
    poll_root(
        cx,
        root,
        window,
        "删除 fixture SSH 隧道",
        |root, _, cx| {
            root.delete_right_rail_acceptance_forward(&fixture.config, &fixture.forward_id, cx)
                .map(|started| started.then_some(()))
        },
    )
    .await?;
    poll_root(
        cx,
        root,
        window,
        "回读 fixture 隧道删除",
        |root, _, cx| {
            root.right_rail_acceptance_forward_deleted(&fixture.config, &fixture.forward_id, cx)
                .map(|deleted| deleted.then_some(()))
        },
    )
    .await?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        operation_name(fixture.label, "deleted"),
        "production_snapshot_no_longer_contains_fixture_forward_id_or_name",
    )
    .await?;
    if let Some(binding) = proxy_binding {
        verify_proxy_restoration(
            cx,
            root,
            window,
            capture,
            records,
            services,
            (fixture, binding),
        )
        .await?;
    }
    Ok(())
}

/// Explicit rejection in stopped state must produce one new workspace notice, not impersonated by old state or card copy.
///
/// @author kongweiguang
async fn verify_proxy_unavailable_notice(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
    fixture: &ForwardFixture,
) -> Result<(), Box<dyn Error>> {
    window.update(cx, |_, _, app| {
        root.update(app, |root, cx| {
            root.clear_right_rail_acceptance_forward_status(&fixture.config, cx)
        })
    })??;
    click_proxy_menu_item(
        cx,
        window,
        fixture,
        &["应用到当前终端", "Apply to current terminal"],
    )
    .await?;
    poll_root(
        cx,
        root,
        window,
        "停止态代理错误提示",
        |root, _, _| {
            root.right_rail_acceptance_forward_status(&fixture.config)
                .map(|message| message.filter(|message| !message.trim().is_empty()))
        },
    )
    .await?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        "forward-proxy-error-toast",
        "stopped_proxy_action_reported_in_workbench_feedback",
    )
    .await?;
    window.update(cx, |_, _, app| {
        root.update(app, |root, cx| {
            root.clear_right_rail_acceptance_forward_status(&fixture.config, cx)
        })
    })??;
    Ok(())
}

/// Set distinct original values in the same SSH pane, then apply via the production menu and verify with the real shell environment.
///
/// @author kongweiguang
async fn verify_proxy_application(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
    services: &AppServices,
    fixture: &ForwardFixture,
) -> Result<UiSessionBinding, Box<dyn Error>> {
    let binding = wait_proxy_state(
        cx,
        root,
        window,
        fixture,
        ProxyCurrentApplication::NotApplied,
        None,
    )
    .await?;
    run_fixture_shell(
        services,
        &binding,
        "seed",
        "export ALL_PROXY='rr-original-upper' all_proxy='rr-original-lower'",
    )
    .await?;
    refresh_proxy_projection(cx, root, window, fixture)?;
    let fresh = wait_proxy_state(
        cx,
        root,
        window,
        fixture,
        ProxyCurrentApplication::NotApplied,
        None,
    )
    .await?;
    if fresh != binding {
        return Err(io::Error::other("设置原始环境期间 fixture 终端已换代").into());
    }

    for (mode, name, operation) in [
        (ThemeMode::Light, "light", "forward-proxy-light"),
        (ThemeMode::Dark, "dark", "forward-proxy-dark"),
        (ThemeMode::System, "system", "forward-proxy-system"),
    ] {
        window.update(cx, |_, _, app| {
            root.update(app, |root, cx| {
                root.set_right_rail_acceptance_theme(mode, cx)
            })
        })?;
        checkpoint(
            cx,
            window,
            capture,
            records,
            operation,
            "active_remote_socks_panel_in_selected_theme",
        )
        .await?;
        super::menus::capture_menu(
            cx,
            window,
            &capture.output_directory,
            name,
            "remote SOCKS menu",
            "forward-proxy",
            &format!("rr-forward-more-{}", fixture.forward_id),
        )
        .await?;
    }
    window.update(cx, |_, _, app| {
        root.update(app, |root, cx| {
            root.set_right_rail_acceptance_theme(ThemeMode::Light, cx)
        })
    })?;
    click_proxy_menu_item(
        cx,
        window,
        fixture,
        &["应用到当前终端", "Apply to current terminal"],
    )
    .await?;
    let applied = wait_proxy_state(
        cx,
        root,
        window,
        fixture,
        ProxyCurrentApplication::Applied,
        Some(&fixture.forward_id),
    )
    .await;
    if applied.is_err() {
        checkpoint(
            cx,
            window,
            capture,
            records,
            "forward-proxy-apply-failed",
            "fixture_terminal_after_proxy_application_timeout",
        )
        .await?;
        let endpoint = format!(
            "socks5h://{}:{}",
            fixture.config.bind.host, fixture.config.bind.port
        );
        let check = format!(
            "[ \"$(printenv ALL_PROXY)\" = '{endpoint}' ] && [ \"$(printenv all_proxy)\" = '{endpoint}' ]"
        );
        let actual = run_fixture_shell(services, &binding, "diagnostic-applied", &check).await;
        eprintln!("fixture shell proxy values after timeout: {actual:?}");
    }
    let applied = applied?;
    if applied != binding {
        return Err(io::Error::other("代理应用到了不同的 fixture 终端").into());
    }
    let endpoint = format!(
        "socks5h://{}:{}",
        fixture.config.bind.host, fixture.config.bind.port
    );
    let check = format!(
        "[ \"$(printenv ALL_PROXY)\" = '{endpoint}' ] && [ \"$(printenv all_proxy)\" = '{endpoint}' ]"
    );
    run_fixture_shell(services, &binding, "applied", &check).await?;
    let text = window.update(cx, |_, _, app| {
        root.update(app, |root, _| {
            root.right_rail_acceptance_forward_terminal_text(&fixture.config)
        })
    })??;
    if text.is_some_and(|text| text.contains("\\137\\137\\113\\105\\122")) {
        return Err(io::Error::other("终端仍显示长串八进制代理命令").into());
    }
    checkpoint(
        cx,
        window,
        capture,
        records,
        "forward-proxy-applied",
        "same_fixture_shell_exports_both_actual_socks_proxy_values",
    )
    .await?;
    capture_proxy_result_themes(cx, root, window, capture, records, fixture, true).await?;
    verify_refresh_stability(
        cx,
        root,
        window,
        capture,
        records,
        fixture,
        (&binding, false),
    )
    .await?;
    Ok(binding)
}

/// After tunnel deletion, explicitly restore in the original pane and verify both original values (including case) via a child process environment.
///
/// @author kongweiguang
async fn verify_proxy_restoration(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
    services: &AppServices,
    target: (&ForwardFixture, UiSessionBinding),
) -> Result<(), Box<dyn Error>> {
    let (fixture, binding) = target;
    let endpoint = format!(
        "socks5h://{}:{}",
        fixture.config.bind.host, fixture.config.bind.port
    );
    let still_applied = format!(
        "[ \"$(printenv ALL_PROXY)\" = '{endpoint}' ] && [ \"$(printenv all_proxy)\" = '{endpoint}' ]"
    );
    run_fixture_shell(services, &binding, "after-delete", &still_applied).await?;
    refresh_proxy_projection(cx, root, window, fixture)?;
    let current = wait_proxy_state(
        cx,
        root,
        window,
        fixture,
        ProxyCurrentApplication::Applied,
        Some(&fixture.forward_id),
    )
    .await?;
    if current != binding {
        return Err(io::Error::other("删除后代理恢复绑定发生变化").into());
    }
    verify_refresh_stability(
        cx,
        root,
        window,
        capture,
        records,
        fixture,
        (&binding, true),
    )
    .await?;
    let _ = super::frame_signature(cx, window)?;
    super::menus::click_selector(cx, window, "rr-forward-orphan-recovery")?;
    let restored = wait_proxy_state(
        cx,
        root,
        window,
        fixture,
        ProxyCurrentApplication::NotApplied,
        None,
    )
    .await?;
    if restored != binding {
        return Err(io::Error::other("代理恢复到了不同的 fixture 终端").into());
    }
    run_fixture_shell(services, &binding, "restored", "[ \"$(printenv ALL_PROXY)\" = 'rr-original-upper' ] && [ \"$(printenv all_proxy)\" = 'rr-original-lower' ]").await?;
    checkpoint(
        cx,
        window,
        capture,
        records,
        "forward-proxy-restored-after-delete",
        "original_fixture_shell_environment_restored_after_forward_deletion",
    )
    .await?;
    capture_proxy_result_themes(cx, root, window, capture, records, fixture, false).await?;
    Ok(())
}

/// Switch themes one by one for the same terminal and forwarding state; the restored original row is deleted, so no fake menu screenshot.
///
/// @author kongweiguang
async fn capture_proxy_result_themes(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
    fixture: &ForwardFixture,
    applied: bool,
) -> Result<(), Box<dyn Error>> {
    let themes = if applied {
        [
            (ThemeMode::Light, "light", "forward-applied-light"),
            (ThemeMode::Dark, "dark", "forward-applied-dark"),
            (ThemeMode::System, "system", "forward-applied-system"),
        ]
    } else {
        [
            (ThemeMode::Light, "light", "forward-restored-light"),
            (ThemeMode::Dark, "dark", "forward-restored-dark"),
            (ThemeMode::System, "system", "forward-restored-system"),
        ]
    };
    for (mode, name, operation) in themes {
        window.update(cx, |_, _, app| {
            root.update(app, |root, cx| {
                root.set_right_rail_acceptance_theme(mode, cx)
            })
        })?;
        checkpoint(
            cx,
            window,
            capture,
            records,
            operation,
            if applied {
                "proxy_applied_to_fixture_terminal"
            } else {
                "original_proxy_environment_restored"
            },
        )
        .await?;
        if applied {
            super::menus::capture_menu(
                cx,
                window,
                &capture.output_directory,
                name,
                "applied remote SOCKS menu",
                "forward-proxy-applied",
                &format!("rr-forward-more-{}", fixture.forward_id),
            )
            .await?;
        }
    }
    window.update(cx, |_, _, app| {
        root.update(app, |root, cx| {
            root.set_right_rail_acceptance_theme(ThemeMode::Light, cx)
        })
    })?;
    Ok(())
}

/// Click real refresh and immediately re-read the proxy gate; the original restore action is only disabled while reading, without losing binding or moving position.
///
/// @author kongweiguang
async fn verify_refresh_stability(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    capture: &RightRailCaptureContext,
    records: &mut Vec<FunctionalRecord>,
    fixture: &ForwardFixture,
    target: (&UiSessionBinding, bool),
) -> Result<(), Box<dyn Error>> {
    let (binding, orphan) = target;
    poll_root(
        cx,
        root,
        window,
        "刷新前代理动作就绪",
        |root, _, cx| {
            let loading =
                root.right_rail_acceptance_forward_loading(&fixture.config.host_id, cx)?;
            let action = root.right_rail_acceptance_proxy_action(
                &fixture.config,
                &fixture.forward_id,
                binding,
                cx,
            )?;
            Ok((!loading && action == (false, true)).then_some(()))
        },
    )
    .await?;
    let selector = if orphan {
        "rr-forward-orphan-recovery".to_owned()
    } else {
        format!("rr-forward-more-{}", fixture.forward_id)
    };
    let _ = super::frame_signature(cx, window)?;
    let path = capture.output_directory.join(if orphan {
        "forward-orphan-refresh-loading.png"
    } else {
        "forward-refresh-loading.png"
    });
    window.update(cx, |_, window, app| {
        let before_refresh = window
            .debug_selector_bounds("rr-forwards-refresh")
            .ok_or_else(|| io::Error::other("缺少隧道刷新按钮"))?;
        let before_action = window
            .debug_selector_bounds(&selector)
            .ok_or_else(|| io::Error::other("刷新前缺少原代理动作"))?;
        let orphan_id: ElementId = "operations-forward-orphan-recovery".into();
        if orphan {
            let node = gpui_kit::base::test_support::find(window, &[], &orphan_id)
                .ok_or_else(|| io::Error::other("刷新前恢复按钮未绘制"))?;
            if !node.supports_click() {
                return Err(io::Error::other("刷新前恢复按钮不可点击"));
            }
        }
        let position = before_refresh.center();
        for event in [
            MouseMoveEvent {
                position,
                ..MouseMoveEvent::default()
            }
            .to_platform_input(),
            MouseDownEvent {
                button: MouseButton::Left,
                position,
                click_count: 1,
                ..MouseDownEvent::default()
            }
            .to_platform_input(),
            MouseUpEvent {
                button: MouseButton::Left,
                position,
                click_count: 1,
                ..MouseUpEvent::default()
            }
            .to_platform_input(),
        ] {
            let _ = window.dispatch_event(event, app);
        }
        let (loading, action) = root
            .update(app, |root, cx| {
                let loading =
                    root.right_rail_acceptance_forward_loading(&fixture.config.host_id, cx)?;
                root.refresh_right_rail_acceptance_proxy(&fixture.config, cx)?;
                let action = root.right_rail_acceptance_proxy_action(
                    &fixture.config,
                    &fixture.forward_id,
                    binding,
                    cx,
                )?;
                Ok::<_, String>((loading, action))
            })
            .map_err(io::Error::other)?;
        if !loading || action != (true, true) {
            return Err(io::Error::other(format!(
                "刷新未保留原恢复动作与忙碌门禁：loading={loading}, action={action:?}"
            )));
        }
        let clear = window.draw(app);
        clear.clear(app);
        let after_refresh = window
            .debug_selector_bounds("rr-forwards-refresh")
            .ok_or_else(|| io::Error::other("刷新期间按钮消失"))?;
        let after_action = window
            .debug_selector_bounds(&selector)
            .ok_or_else(|| io::Error::other("刷新期间原代理动作消失"))?;
        if !same_bounds(before_refresh, after_refresh) || !same_bounds(before_action, after_action)
        {
            return Err(io::Error::other("刷新期间按钮或原代理动作发生位移"));
        }
        if orphan {
            let node = gpui_kit::base::test_support::find(window, &[], &orphan_id)
                .ok_or_else(|| io::Error::other("刷新期间恢复按钮未绘制"))?;
            // Kit's AccessKit node omits the disabled flag; its Click action is
            // the observable distinction between an enabled and disabled Button.
            if node.supports_click() {
                return Err(io::Error::other(format!(
                    "刷新期间恢复按钮仍支持点击：disabled={:?}",
                    node.disabled()
                )));
            }
            let position = after_action.center();
            for event in [
                MouseMoveEvent {
                    position,
                    ..MouseMoveEvent::default()
                }
                .to_platform_input(),
                MouseDownEvent {
                    button: MouseButton::Left,
                    position,
                    click_count: 1,
                    ..MouseDownEvent::default()
                }
                .to_platform_input(),
                MouseUpEvent {
                    button: MouseButton::Left,
                    position,
                    click_count: 1,
                    ..MouseUpEvent::default()
                }
                .to_platform_input(),
            ] {
                let _ = window.dispatch_event(event, app);
            }
            let action = root
                .update(app, |root, cx| {
                    root.right_rail_acceptance_proxy_action(
                        &fixture.config,
                        &fixture.forward_id,
                        binding,
                        cx,
                    )
                })
                .map_err(io::Error::other)?;
            if action != (true, true) {
                return Err(io::Error::other(format!(
                    "刷新期间点击改变了原恢复事务：action={action:?}"
                )));
            }
        }
        window
            .render_to_image()
            .map_err(io::Error::other)?
            .save(&path)
            .map_err(io::Error::other)?;
        Ok::<_, io::Error>(())
    })??;
    poll_root(cx, root, window, "原代理刷新回执", |root, _, cx| {
        let loading = root.right_rail_acceptance_forward_loading(&fixture.config.host_id, cx)?;
        let action = root.right_rail_acceptance_proxy_action(
            &fixture.config,
            &fixture.forward_id,
            binding,
            cx,
        )?;
        Ok((!loading && action == (false, true)).then_some(()))
    })
    .await?;
    let _ = super::frame_signature(cx, window)?;
    window.update(cx, |_, window, _| {
        window
            .debug_selector_bounds(&selector)
            .ok_or_else(|| io::Error::other("刷新回执后原代理动作消失"))
    })??;
    checkpoint(
        cx,
        window,
        capture,
        records,
        if orphan {
            "forward-orphan-refresh-stable"
        } else {
            "forward-proxy-refresh-stable"
        },
        "same_binding_recovery_action_preserved_during_and_after_refresh",
    )
    .await?;
    Ok(())
}

/// Read-only state must satisfy prompt readiness, specified app state, and original forwarding identity together; timeout keeps the latest snapshot to separate execution from prompt issues.
///
/// @author kongweiguang
async fn wait_proxy_state(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    fixture: &ForwardFixture,
    application: ProxyCurrentApplication,
    expected_recovery: Option<&str>,
) -> Result<UiSessionBinding, Box<dyn Error>> {
    let mut latest = String::new();
    let result = poll_root(
        cx,
        root,
        window,
        "代理回读和终端提示符",
        |root, _, cx| {
            let state =
                root.right_rail_acceptance_proxy_session(&fixture.config, &fixture.forward_id, cx)?;
            let status = root.right_rail_acceptance_forward_status(&fixture.config)?;
            latest = format!("state={state:?}, status={status:?}");
            Ok(state.and_then(|(session, recovery, _)| {
                (session.application == application
                    && session.availability == ProxyCurrentAvailability::Ready
                    && recovery.as_deref() == expected_recovery)
                    .then_some(session.binding)
            }))
        },
    )
    .await;
    result.map_err(|error| {
        io::Error::other(format!("{error}; expected={application:?}, last={latest}")).into()
    })
}

/// After actively updating the current panel, wait for the authoritative snapshot, avoiding the test's own read-only shell command leaving a stale prompt projection.
///
/// @author kongweiguang
fn refresh_proxy_projection(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    fixture: &ForwardFixture,
) -> Result<(), Box<dyn Error>> {
    window.update(cx, |_, _, app| {
        root.update(app, |root, cx| {
            root.refresh_right_rail_acceptance_proxy(&fixture.config, cx)
        })
    })??;
    Ok(())
}

/// Run fixture commands on the exact UI binding and wait for a new prompt; retry only explicit rejections before injection, never replaying unknown outcomes.
///
/// @author kongweiguang
async fn run_fixture_shell(
    services: &AppServices,
    binding: &UiSessionBinding,
    label: &'static str,
    command: &str,
) -> Result<(), Box<dyn Error>> {
    let sessions = Arc::clone(&services.sessions);
    let binding = binding.clone();
    let command = command.to_owned();
    let outcome = services
        .executor
        .run(move |cancellation| async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            let (epoch, outcome) = loop {
                let epoch =
                    wait_fixture_prompt(sessions.as_ref(), &binding, None, deadline, &cancellation)
                        .await?;
                let request = ShellCommandRequest {
                    session_id: binding.session_id.clone(),
                    expected_ui_binding: Some(binding.clone()),
                    command_id: format!("rr-proxy-{label}"),
                    command: command.clone(),
                    timeout: Duration::from_secs(20),
                };
                match sessions
                    .execute_shell_command(request, cancellation.clone())
                    .await
                {
                    Ok(outcome) => break (epoch, outcome),
                    Err(error)
                        if matches!(
                            error.public_code(),
                            kerminal_application::PublicErrorCode::Conflict
                                | kerminal_application::PublicErrorCode::CapabilityNotSupported
                        ) && tokio::time::Instant::now() < deadline =>
                    {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Err(error) => return Err(error),
                }
            };
            if matches!(outcome, ShellCommandOutcome::Finished { exit_code: 0, .. }) {
                wait_fixture_prompt(
                    sessions.as_ref(),
                    &binding,
                    Some(epoch),
                    deadline,
                    &cancellation,
                )
                .await?;
            }
            Ok(outcome)
        })
        .await?;
    if !matches!(outcome, ShellCommandOutcome::Finished { exit_code: 0, .. }) {
        return Err(
            io::Error::other(format!("fixture shell {label} 校验失败：{outcome:?}")).into(),
        );
    }
    Ok(())
}

/// When completion receipts precede the next OSC 133 prompt, wait for a new epoch while always verifying original session identity and deadline.
///
/// @author kongweiguang
async fn wait_fixture_prompt(
    sessions: &dyn kerminal_application::SessionService,
    binding: &UiSessionBinding,
    previous_epoch: Option<u64>,
    deadline: tokio::time::Instant,
    cancellation: &tokio_util::sync::CancellationToken,
) -> kerminal_application::AppResult<u64> {
    loop {
        if cancellation.is_cancelled() {
            return Err(kerminal_application::AppError::cancelled(
                "fixture shell probe cancelled",
            ));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(kerminal_application::AppError::timeout(
                "fixture shell prompt",
            ));
        }
        let context = sessions
            .terminal_command_context(binding.session_id.clone())
            .await?;
        if context.session_id != binding.session_id
            || context.owner != binding.owner
            || context.session_generation != binding.session_generation
        {
            return Err(kerminal_application::AppError::conflict(
                "fixture shell binding changed",
            ));
        }
        if context.availability == TerminalCommandAvailability::Available
            && context.prompt_ready
            && context.prompt_line_empty
            && !context.alternate_screen
            && previous_epoch.is_none_or(|epoch| context.prompt_epoch > epoch)
        {
            return Ok(context.prompt_epoch);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Trigger through the real menu item's accessibility label and in-window mouse events, preventing tests bypassing product menu wiring.
///
/// @author kongweiguang
async fn click_proxy_menu_item(
    cx: &mut AsyncApp,
    window: AnyWindowHandle,
    fixture: &ForwardFixture,
    expected_labels: &[&str],
) -> Result<(), Box<dyn Error>> {
    let _ = super::frame_signature(cx, window)?;
    super::menus::click_selector(
        cx,
        window,
        &format!("rr-forward-more-{}", fixture.forward_id),
    )?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let _ = super::frame_signature(cx, window)?;
        let result = window.update(cx, |_, window, app| {
            let items = gpui_kit::base::test_support::snapshots(window)
                .into_iter()
                .filter(|node| node.role() == Some(gpui::Role::MenuItem))
                .collect::<Vec<_>>();
            if items
                .iter()
                .filter_map(|node| node.label())
                .any(|label| label.contains("上次操作") || label.contains("Last operation"))
            {
                return Err(io::Error::other("代理菜单仍包含上次操作提示"));
            }
            let Some(item) = items.iter().find(|node| {
                node.label()
                    .is_some_and(|label| expected_labels.contains(&label))
            }) else {
                return Ok(false);
            };
            if item.disabled() == Some(true) || !item.visible() {
                return Err(io::Error::other(format!(
                    "代理菜单项不可用：{expected_labels:?}"
                )));
            }
            let position = item.bounds().center();
            for event in [
                MouseMoveEvent {
                    position,
                    ..MouseMoveEvent::default()
                }
                .to_platform_input(),
                MouseDownEvent {
                    button: MouseButton::Left,
                    position,
                    click_count: 1,
                    ..MouseDownEvent::default()
                }
                .to_platform_input(),
                MouseUpEvent {
                    button: MouseButton::Left,
                    position,
                    click_count: 1,
                    ..MouseUpEvent::default()
                }
                .to_platform_input(),
            ] {
                let _ = window.dispatch_event(event, app);
            }
            Ok(true)
        })??;
        if result {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(
                io::Error::other(format!("等待代理菜单项超时：{expected_labels:?}")).into(),
            );
        }
        cx.background_executor()
            .timer(Duration::from_millis(100))
            .await;
    }
}

/// Open or reuse the original fixture's production delete confirmation and wait for the matching Root popup to mount.
///
/// @author kongweiguang
async fn open_forward_delete_confirmation(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    fixture: &ForwardFixture,
) -> Result<(), Box<dyn Error>> {
    let already_open = window
        .update(cx, |_, _, app| {
            root.update(app, |root, root_cx| {
                root.right_rail_acceptance_forward_delete_confirmation_ready(
                    &fixture.config,
                    &fixture.forward_id,
                    root_cx,
                )
            })
        })?
        .map_err(io::Error::other)?;
    if !already_open {
        poll_root(
            cx,
            root,
            window,
            "打开 fixture 隧道删除确认",
            |root, _, cx| {
                root.open_right_rail_acceptance_forward_delete(
                    &fixture.config,
                    &fixture.forward_id,
                    cx,
                )
                .map(|opened| opened.then_some(()))
            },
        )
        .await?;
    }
    poll_root(
        cx,
        root,
        window,
        "回读 fixture 隧道删除确认",
        |root, _, cx| {
            root.right_rail_acceptance_forward_delete_confirmation_ready(
                &fixture.config,
                &fixture.forward_id,
                cx,
            )
            .map(|ready| ready.then_some(()))
        },
    )
    .await
}

/// After an exception, first read back delete/running state, then stop failed or active resources by original ID and confirm delete, avoiding replaying unknown requests.
///
/// @author kongweiguang
async fn cleanup_forward(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    fixture: &ForwardFixture,
) -> Result<(), Box<dyn Error>> {
    let readback = poll_root(
        cx,
        root,
        window,
        "清理前回读 fixture 隧道状态",
        |root, _, cx| {
            if root.right_rail_acceptance_forward_deleted(
                &fixture.config,
                &fixture.forward_id,
                cx,
            )? {
                return Ok(Some(CleanupReadback::Deleted));
            }
            Ok(root
                .right_rail_acceptance_forward_state(&fixture.config, &fixture.forward_id, cx)?
                .map(CleanupReadback::State))
        },
    )
    .await?;
    let CleanupReadback::State(mut state) = readback else {
        return Ok(());
    };
    if state == ForwardState::Starting {
        state = poll_root(
            cx,
            root,
            window,
            "等待失败路径中的启动操作收敛",
            |root, _, cx| {
                Ok(root
                    .right_rail_acceptance_forward_state(&fixture.config, &fixture.forward_id, cx)?
                    .filter(|state| *state != ForwardState::Starting)
                    .map(CleanupReadback::State))
            },
        )
        .await?
        .into_state()?;
    }

    if matches!(
        state,
        ForwardState::Active | ForwardState::Failed | ForwardState::Closing
    ) {
        poll_root(
            cx,
            root,
            window,
            "失败后停止原 fixture 隧道",
            |root, _, cx| {
                root.stop_right_rail_acceptance_forward(&fixture.config, &fixture.forward_id, cx)
                    .map(|started| started.then_some(()))
            },
        )
        .await?;
        poll_root(
            cx,
            root,
            window,
            "确认失败路径中的隧道停止",
            |root, _, cx| {
                root.right_rail_acceptance_forward_state_ready(
                    &fixture.config,
                    &fixture.forward_id,
                    ForwardState::Stopped,
                    cx,
                )
                .map(|stopped| stopped.then_some(()))
            },
        )
        .await?;
    } else if state != ForwardState::Stopped {
        return Err(io::Error::other("fixture 隧道状态未知；拒绝尝试删除").into());
    }

    open_forward_delete_confirmation(cx, root, window, fixture).await?;
    poll_root(
        cx,
        root,
        window,
        "失败后删除原 fixture 隧道",
        |root, _, cx| {
            root.delete_right_rail_acceptance_forward(&fixture.config, &fixture.forward_id, cx)
                .map(|started| started.then_some(()))
        },
    )
    .await?;
    poll_root(
        cx,
        root,
        window,
        "确认失败路径中的隧道删除",
        |root, _, cx| {
            root.right_rail_acceptance_forward_deleted(&fixture.config, &fixture.forward_id, cx)
                .map(|deleted| deleted.then_some(()))
        },
    )
    .await?;
    Ok(())
}

impl CleanupReadback {
    /// Continue cleanup only after delete is confirmed or state converged; when read-back is still missing, do not guess and keep writing.
    ///
    /// @author kongweiguang
    fn into_state(self) -> Result<ForwardState, io::Error> {
        match self {
            Self::State(state) => Ok(state),
            Self::Deleted => Err(io::Error::other("fixture 隧道已删除；不应继续状态清理")),
        }
    }
}

/// Execute actual HTTP or SOCKS5 CONNECT per forwarding direction; management snapshot state cannot substitute for data-plane success.
///
/// @author kongweiguang
async fn verify_active_data_plane(
    cx: &mut AsyncApp,
    fixture: &ForwardFixture,
) -> Result<(), Box<dyn Error>> {
    match fixture.probe {
        ForwardProbe::LocalHttp { bind_port } => {
            verify_local_http(cx, bind_port, "fixture-ok").await
        }
        ForwardProbe::LocalSocks {
            bind_port,
            destination_port,
        } => verify_socks_http(cx, bind_port, destination_port, "fixture-ok").await,
        ForwardProbe::RemoteHttp {
            bind_port,
            expected_body,
        } => verify_wsl_http(cx, bind_port, expected_body).await,
        ForwardProbe::RemoteSocks {
            bind_port,
            destination_port,
            expected_body,
        } => {
            verify_wsl_listener_open(cx, bind_port).await?;
            verify_wsl_socks_http(cx, bind_port, destination_port, expected_body).await
        }
    }
}

/// First prove the local fixture works and WSL cannot directly connect to the same loopback port, avoiding shared localhost masking a wrong exit.
///
/// @author kongweiguang
async fn verify_client_only_fixture(cx: &mut AsyncApp, port: u16) -> Result<(), Box<dyn Error>> {
    cx.background_executor()
        .spawn(async move {
            read_http_at(port, "fixture-local-ok")?;
            wsl_listener_probe(port, false).map_err(|error| {
                io::Error::other(format!("本机 fixture 不能证明与 SSH 侧隔离：{error}"))
            })
        })
        .await?;
    Ok(())
}

/// After stop the local listener must reject TCP; the remote listener must disappear from the fixture WSL list and loopback.
///
/// @author kongweiguang
async fn verify_stopped_data_plane(
    cx: &mut AsyncApp,
    fixture: &ForwardFixture,
) -> Result<(), Box<dyn Error>> {
    match fixture.probe {
        ForwardProbe::LocalHttp { bind_port } | ForwardProbe::LocalSocks { bind_port, .. } => {
            verify_local_port_refused(cx, bind_port).await
        }
        ForwardProbe::RemoteHttp { bind_port, .. }
        | ForwardProbe::RemoteSocks { bind_port, .. } => {
            verify_wsl_listener_closed(cx, bind_port).await
        }
    }
}

/// On the GPUI background executor, retry the local fixed target a bounded number of times and verify HTTP 200 and fixture body.
///
/// @author kongweiguang
async fn verify_local_http(
    cx: &mut AsyncApp,
    bind_port: u16,
    expected_body: &'static str,
) -> Result<(), Box<dyn Error>> {
    cx.background_executor()
        .spawn(
            async move { retry_until_fixture_response(|| read_http_at(bind_port, expected_body)) },
        )
        .await?;
    Ok(())
}

/// Enter the remote SOCKS listener already confirmed by WSL `ss` via Windows loopback, then establish a real SOCKS5 CONNECT.
///
/// @author kongweiguang
async fn verify_socks_http(
    cx: &mut AsyncApp,
    socks_port: u16,
    destination_port: u16,
    expected_body: &'static str,
) -> Result<(), Box<dyn Error>> {
    cx.background_executor()
        .spawn(async move {
            retry_until_fixture_response(|| {
                let mut stream = connect_loopback(socks_port)?;
                socks5_connect(&mut stream, destination_port)?;
                write_http_request(&mut stream)?;
                verify_http_response(&mut stream, expected_body)
            })
        })
        .await?;
    Ok(())
}

/// Initiate SOCKS CONNECT from the SSH fixture side, ensuring data truly returns to the local target through the remote listener.
///
/// @author kongweiguang
async fn verify_wsl_socks_http(
    cx: &mut AsyncApp,
    socks_port: u16,
    destination_port: u16,
    expected_body: &'static str,
) -> Result<(), Box<dyn Error>> {
    cx.background_executor()
        .spawn(async move {
            retry_until_fixture_response(|| {
                wsl_socks_http_probe(socks_port, destination_port, expected_body)
            })
        })
        .await?;
    Ok(())
}

/// Read the actual response of the remote HTTP listener inside the isolated fixture WSL, verifying -R return targets also serve the body.
///
/// @author kongweiguang
async fn verify_wsl_http(
    cx: &mut AsyncApp,
    bind_port: u16,
    expected_body: &'static str,
) -> Result<(), Box<dyn Error>> {
    cx.background_executor()
        .spawn(async move {
            retry_until_fixture_response(|| wsl_http_probe(bind_port, expected_body))
        })
        .await?;
    Ok(())
}

/// Start protocol probing only after the fixture WSL list and loopback both confirm the remote SOCKS listener is open.
///
/// @author kongweiguang
async fn verify_wsl_listener_open(cx: &mut AsyncApp, bind_port: u16) -> Result<(), Box<dyn Error>> {
    cx.background_executor()
        .spawn(async move { retry_until_fixture_response(|| wsl_listener_probe(bind_port, true)) })
        .await?;
    Ok(())
}

/// Use the same loopback path to confirm stopped local fixed or SOCKS listeners no longer accept connections.
///
/// @author kongweiguang
async fn verify_local_port_refused(
    cx: &mut AsyncApp,
    bind_port: u16,
) -> Result<(), Box<dyn Error>> {
    cx.background_executor()
        .spawn(async move { expect_local_connection_refused(bind_port) })
        .await?;
    Ok(())
}

/// Confirm the stopped -R listener is unreachable via fixture WSL `ss` and an actual /dev/tcp attempt.
///
/// @author kongweiguang
async fn verify_wsl_listener_closed(
    cx: &mut AsyncApp,
    bind_port: u16,
) -> Result<(), Box<dyn Error>> {
    cx.background_executor()
        .spawn(async move { retry_until_listener_closed(bind_port) })
        .await?;
    Ok(())
}

/// Save an independent temporary port candidate each time and have fixture WSL `ss` confirm no remote listener occupies it.
///
/// @author kongweiguang
async fn unused_remote_loopback_port(cx: &mut AsyncApp) -> Result<u16, Box<dyn Error>> {
    for _ in 0..32 {
        let candidate = unused_loopback_port()?;
        let occupied = cx
            .background_executor()
            .spawn(async move { wsl_listener_is_open(candidate) })
            .await?;
        if !occupied {
            return Ok(candidate);
        }
    }
    Err(io::Error::other("无法在 fixture WSL 找到未占用的远端 loopback 端口").into())
}

/// Use OS temporary loopback ports; after closing the probe socket, the production tunnel or local fixture takes over.
///
/// @author kongweiguang
fn unused_loopback_port() -> Result<u16, io::Error> {
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
    Ok(listener.local_addr()?.port())
}

/// Normalize fixture endpoints for all four types into product domain config; dynamic mode carries no fixed destination.
///
/// @author kongweiguang
fn acceptance_config(
    host_id: &HostId,
    name: &str,
    kind: ForwardKind,
    bind_port: u16,
    destination_port: Option<u16>,
) -> Result<PortForwardConfig, io::Error> {
    let dynamic = matches!(kind, ForwardKind::Dynamic | ForwardKind::RemoteDynamic);
    let remote = matches!(kind, ForwardKind::Remote | ForwardKind::RemoteDynamic);
    if bind_port == 0 || dynamic == destination_port.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "fixture 隧道端口或 destination 与模式不匹配",
        ));
    }
    let destination = destination_port
        .map(|port| ForwardEndpoint::new("127.0.0.1", port))
        .transpose()
        .map_err(|error| io::Error::other(format!("{error:?}")))?;
    let config = PortForwardConfig {
        host_id: host_id.clone(),
        name: name.to_owned(),
        kind,
        bind: ForwardEndpoint::new("127.0.0.1", bind_port)
            .map_err(|error| io::Error::other(format!("{error:?}")))?,
        destination,
        proxy_protocol: dynamic.then_some(ProxyProtocol::Socks5),
        remote_access_scope: remote.then_some(RemoteAccessScope::Loopback),
        proxy_apply_scope: ProxyApplyScope::None,
    };
    config
        .validate()
        .map_err(|error| io::Error::other(format!("{error:?}")))?;
    Ok(config)
}

/// Squash output directory run ID and direction name into a stable, unique acceptance name within the product length limit.
///
/// @author kongweiguang
fn fixture_forward_name(run_id: &str, label: &str) -> Result<String, io::Error> {
    let suffix = run_id
        .chars()
        .map(|character| {
            if character.is_ascii_lowercase() || character.is_ascii_digit() {
                character
            } else {
                '-'
            }
        })
        .collect::<String>();
    let suffix = suffix.trim_matches('-');
    if suffix.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "验收输出目录名称不能生成有效隧道 ID 后缀",
        ));
    }
    let name = format!("rr-ui-{suffix}-{label}");
    if name.len() > 64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "验收隧道名称超过产品长度限制",
        ));
    }
    Ok(name)
}

/// Use fixed file names for directions and phases so JSON evidence traces stably to specific lifecycle steps.
///
/// @author kongweiguang
fn operation_name(label: &'static str, stage: &'static str) -> &'static str {
    match (label, stage) {
        ("local", "created") => "forward-local-created",
        ("local", "active") => "forward-local-active",
        ("local", "stopped") => "forward-local-stopped",
        ("local", "deleted") => "forward-local-deleted",
        ("dynamic-local", "created") => "forward-dynamic-local-created",
        ("dynamic-local", "active") => "forward-dynamic-local-active",
        ("dynamic-local", "stopped") => "forward-dynamic-local-stopped",
        ("dynamic-local", "deleted") => "forward-dynamic-local-deleted",
        ("remote", "created") => "forward-remote-created",
        ("remote", "active") => "forward-remote-active",
        ("remote", "stopped") => "forward-remote-stopped",
        ("remote", "deleted") => "forward-remote-deleted",
        ("dynamic-remote", "created") => "forward-dynamic-remote-created",
        ("dynamic-remote", "active") => "forward-dynamic-remote-active",
        ("dynamic-remote", "stopped") => "forward-dynamic-remote-stopped",
        ("dynamic-remote", "deleted") => "forward-dynamic-remote-deleted",
        _ => "forward-unknown-stage",
    }
}

/// Connect only to local IPv4 loopback; on connection error do not redirect to another address or a closed port.
///
/// @author kongweiguang
fn connect_loopback(port: u16) -> Result<TcpStream, io::Error> {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let stream = TcpStream::connect_timeout(&address, FIXTURE_CONNECT_TIMEOUT)?;
    stream.set_read_timeout(Some(FIXTURE_READ_TIMEOUT))?;
    stream.set_write_timeout(Some(FIXTURE_READ_TIMEOUT))?;
    Ok(stream)
}

/// Read a full HTTP/1.x response on the chosen loopback listener and require exact fixture body match.
///
/// @author kongweiguang
fn read_http_at(port: u16, expected_body: &str) -> Result<(), io::Error> {
    let mut stream = connect_loopback(port)?;
    write_http_request(&mut stream)?;
    verify_http_response(&mut stream, expected_body)
}

/// Send an HTTP/1.0 connection-close request so the fixed fixture service releases the whole channel after reading the body.
///
/// @author kongweiguang
fn write_http_request(stream: &mut TcpStream) -> Result<(), io::Error> {
    stream.write_all(b"GET / HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
}

/// Check the real HTTP status line, header/body separator, and fixed body; TCP connect success is not tunnel success.
///
/// @author kongweiguang
fn verify_http_response(stream: &mut TcpStream, expected_body: &str) -> Result<(), io::Error> {
    let mut response = Vec::new();
    stream.read_to_end(&mut response)?;
    let response = String::from_utf8_lossy(&response);
    let (headers, body) = response.split_once("\r\n\r\n").ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "fixture HTTP 响应缺少头部边界")
    })?;
    if !headers.lines().next().is_some_and(|status| {
        status.starts_with("HTTP/1.") && status.split_whitespace().nth(1) == Some("200")
    }) || body.trim() != expected_body
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("隧道没有返回预期的 fixture HTTP 200 {expected_body} 响应"),
        ));
    }
    Ok(())
}

/// Perform an unauthenticated SOCKS5 greeting and IPv4 CONNECT, then request the unique fixture HTTP endpoint.
///
/// @author kongweiguang
fn socks5_connect(stream: &mut TcpStream, destination_port: u16) -> Result<(), io::Error> {
    stream.write_all(&[0x05, 0x01, 0x00])?;
    let mut greeting = [0_u8; 2];
    stream.read_exact(&mut greeting)?;
    if greeting != [0x05, 0x00] {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SOCKS5 listener 未接受无认证方式",
        ));
    }

    let [port_high, port_low] = destination_port.to_be_bytes();
    stream.write_all(&[0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1, port_high, port_low])?;
    let mut reply = [0_u8; 4];
    stream.read_exact(&mut reply)?;
    if reply[0] != 0x05 || reply[1] != 0x00 || reply[2] != 0x00 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("SOCKS5 CONNECT 返回失败码 {:02x}", reply[1]),
        ));
    }
    match reply[3] {
        0x01 => {
            let mut endpoint = [0_u8; 6];
            stream.read_exact(&mut endpoint)?;
        }
        0x03 => {
            let mut length = [0_u8; 1];
            stream.read_exact(&mut length)?;
            let mut endpoint = vec![0_u8; usize::from(length[0]) + 2];
            stream.read_exact(&mut endpoint)?;
        }
        0x04 => {
            let mut endpoint = [0_u8; 18];
            stream.read_exact(&mut endpoint)?;
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "SOCKS5 CONNECT 返回未知地址类型",
            ));
        }
    }
    Ok(())
}

/// Bounded retries for transient startup delays; protocol errors, HTTP errors, and fixture body mismatch still fail eventually.
///
/// @author kongweiguang
fn retry_until_fixture_response(
    mut probe: impl FnMut() -> Result<(), io::Error>,
) -> Result<(), io::Error> {
    let deadline = Instant::now() + FIXTURE_RESPONSE_TIMEOUT;
    loop {
        let last_error = match probe() {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        if Instant::now() >= deadline {
            return Err(last_error);
        }
        thread::sleep(FIXTURE_RETRY_INTERVAL);
    }
}

/// After local listener stop, loopback connections must be explicitly refused; timeout or still connectable is not close evidence.
/// Windows may take about two seconds to report refusal for an empty loopback port; close probing keeps a separate three-second budget.
///
/// @author kongweiguang
fn expect_local_connection_refused(port: u16) -> Result<(), io::Error> {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    match TcpStream::connect_timeout(&address, STOPPED_CONNECT_TIMEOUT) {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionReset
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("停止后的本机隧道端口未明确拒绝连接：{error}"),
        )),
        Ok(_) => Err(io::Error::other("隧道停止回读后本机端口仍接受 TCP 连接")),
    }
}

/// Check the unique port listener with `ss` on the isolated fixture WSL, without scanning or returning other port info.
///
/// @author kongweiguang
fn wsl_listener_is_open(port: u16) -> Result<bool, io::Error> {
    let script = format!(
        r#"if output=$(ss -H -ltn 'sport = :{port}'); then
    if [[ -n "$output" ]]; then printf RR_PORT_USED; else printf RR_PORT_FREE; fi
else
    exit 70
fi"#
    );
    let output = run_fixture_wsl(&script)?;
    if output.contains("RR_PORT_USED") {
        Ok(true)
    } else if output.contains("RR_PORT_FREE") {
        Ok(false)
    } else {
        Err(io::Error::other("fixture WSL 没有返回远端端口占用结果"))
    }
}

/// Confirm the remote listener accepts connections on fixture WSL loopback, then close the probe socket.
///
/// @author kongweiguang
fn wsl_listener_probe(port: u16, should_be_open: bool) -> Result<(), io::Error> {
    let script = format!(
        "set -e\nif exec 3<>/dev/tcp/127.0.0.1/{port} 2>/dev/null; then printf RR_PORT_OPEN; exec 3<&-; exec 3>&-; else printf RR_PORT_CLOSED; fi"
    );
    let output = run_fixture_wsl(&script)?;
    if (should_be_open && output.contains("RR_PORT_OPEN"))
        || (!should_be_open && output.contains("RR_PORT_CLOSED"))
    {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "fixture WSL 远端端口状态错误：expected_open={should_be_open}"
        )))
    }
}

/// Confirm at both WSL `ss` and actual /dev/tcp layers that the stopped remote listener is released and refuses connections.
///
/// @author kongweiguang
fn retry_until_listener_closed(port: u16) -> Result<(), io::Error> {
    let deadline = Instant::now() + FIXTURE_RESPONSE_TIMEOUT;
    loop {
        match wsl_listener_is_open(port) {
            Ok(false) => match wsl_listener_probe(port, false) {
                Ok(()) => return Ok(()),
                Err(error) if Instant::now() < deadline => {
                    let _ = error;
                }
                Err(error) => return Err(error),
            },
            Ok(true) if Instant::now() < deadline => {}
            Ok(true) => return Err(io::Error::other("停止后 fixture WSL 仍显示远端 listener")),
            Err(error) if Instant::now() < deadline => {
                let _ = error;
            }
            Err(error) => return Err(error),
        }
        thread::sleep(FIXTURE_RETRY_INTERVAL);
    }
}

/// Request the remote listener from fixture WSL loopback, check end-to-end HTTP body, and distinguish listener existence from forwarding success.
///
/// @author kongweiguang
fn wsl_http_probe(port: u16, expected_body: &str) -> Result<(), io::Error> {
    let script = format!(
        r#"set -e
exec 3<>/dev/tcp/127.0.0.1/{port}
printf 'GET / HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n' >&3
IFS= read -r -t 4 status <&3
status=${{status%$'\r'}}
[[ "$status" == 'HTTP/1.0 200 OK' || "$status" == 'HTTP/1.1 200 OK' ]]
while IFS= read -r -t 4 header <&3; do
    header=${{header%$'\r'}}
    [[ -n "$header" ]] || break
done
IFS= read -r -t 4 body <&3
body=${{body%$'\r'}}
[[ "$body" == '{expected_body}' ]]
printf RR_HTTP_OK"#
    );
    let output = run_fixture_wsl(&script)?;
    if output.contains("RR_HTTP_OK") {
        Ok(())
    } else {
        Err(io::Error::other(
            "fixture WSL 远端 HTTP 探针没有确认预期正文",
        ))
    }
}

/// Complete SOCKS5 negotiation and HTTP body verification via WSL standard libraries, without borrowing Windows port mapping.
///
/// @author kongweiguang
fn wsl_socks_http_probe(
    socks_port: u16,
    destination_port: u16,
    expected_body: &str,
) -> Result<(), io::Error> {
    if expected_body != "fixture-local-ok" {
        return Err(io::Error::other("远端 SOCKS 只允许本轮本机 fixture 响应"));
    }
    let script = format!(
        r#"python3 - {socks_port} {destination_port} <<'PY'
import socket, struct, sys
def exact(sock, size):
    data = b''
    while len(data) < size:
        chunk = sock.recv(size - len(data))
        if not chunk:
            raise RuntimeError('SOCKS stream closed')
        data += chunk
    return data
s = socket.create_connection(('127.0.0.1', int(sys.argv[1])), timeout=4)
s.settimeout(4)
s.sendall(b'\x05\x01\x00')
if exact(s, 2) != b'\x05\x00':
    raise RuntimeError('SOCKS authentication rejected')
s.sendall(b'\x05\x01\x00\x01\x7f\x00\x00\x01' + struct.pack('!H', int(sys.argv[2])))
reply = exact(s, 4)
if reply[:3] != b'\x05\x00\x00':
    raise RuntimeError('SOCKS CONNECT failed')
if reply[3] == 1:
    exact(s, 6)
elif reply[3] == 4:
    exact(s, 18)
elif reply[3] == 3:
    exact(s, exact(s, 1)[0] + 2)
else:
    raise RuntimeError('invalid SOCKS address type')
s.sendall(b'GET / HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n')
response = bytearray()
while len(response) < 16384:
    chunk = s.recv(4096)
    if not chunk:
        break
    response.extend(chunk)
s.close()
headers, body = bytes(response).split(b'\r\n\r\n', 1)
if not headers.startswith(b'HTTP/1.0 200 ') or body.strip() != b'fixture-local-ok':
    raise RuntimeError('unexpected client fixture response')
print('RR_SOCKS_HTTP_OK')
PY"#
    );
    if run_fixture_wsl(&script)?.contains("RR_SOCKS_HTTP_OK") {
        Ok(())
    } else {
        Err(io::Error::other("fixture WSL SOCKS 探针未确认本机正文"))
    }
}

/// Run read-only Bash probes through the fixed fixture distro, forbidding new consoles and setting hard timeouts for connect and response.
///
/// @author kongweiguang
fn run_fixture_wsl(script: &str) -> Result<String, io::Error> {
    let mut command = Command::new("wsl.exe");
    command
        .args([
            "--distribution",
            FIXTURE_WSL_DISTRIBUTION,
            "--user",
            "root",
            "--exec",
            "/bin/bash",
            "-c",
            script,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn()?;
    let deadline = Instant::now() + WSL_COMMAND_TIMEOUT;
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "fixture WSL 远端端口探针超过时限",
            ));
        }
        thread::sleep(Duration::from_millis(50));
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "fixture WSL 探针退出码 {:?}",
            output.status.code()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Create a local one-off HTTP target so Remote forwarding returns unique body from fixture WSL.
///
/// @author kongweiguang
impl LocalHttpFixture {
    /// Bind before saving a Remote forward so the SSH client has a live loopback destination.
    ///
    /// @author kongweiguang
    fn start() -> Result<Self, io::Error> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let stopping = Arc::new(AtomicBool::new(false));
        let worker_stopping = Arc::clone(&stopping);
        let worker = thread::Builder::new()
            .name("kerminal-right-rail-http-fixture".to_owned())
            .spawn(move || serve_local_http_fixture(listener, worker_stopping))?;
        Ok(Self {
            port,
            stopping,
            worker: Some(worker),
        })
    }
}

/// Serve every valid GET and keep the listener alive until Remote tunnel release is confirmed, avoiding test timing races.
///
/// @author kongweiguang
fn serve_local_http_fixture(
    listener: TcpListener,
    stopping: Arc<AtomicBool>,
) -> Result<(), io::Error> {
    while !stopping.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_read_timeout(Some(FIXTURE_READ_TIMEOUT))?;
                stream.set_write_timeout(Some(FIXTURE_READ_TIMEOUT))?;
                if read_http_request(&mut stream)? {
                    stream.write_all(
                        b"HTTP/1.0 200 OK\r\nContent-Length: 17\r\nConnection: close\r\n\r\nfixture-local-ok\n",
                    )?;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(FIXTURE_RETRY_INTERVAL);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Accept only complete HTTP request headers within a bounded length, preventing arbitrary clients from occupying fixture threads.
///
/// @author kongweiguang
fn read_http_request(stream: &mut TcpStream) -> Result<bool, io::Error> {
    let mut request = Vec::with_capacity(512);
    let mut buffer = [0_u8; 256];
    while request.len() < 8_192 && !request.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            return Ok(false);
        }
        request.extend_from_slice(&buffer[..read]);
    }
    Ok(request
        .windows(b"GET / HTTP/".len())
        .any(|window| window == b"GET / HTTP/"))
}

/// Drop sends a stop signal first then waits for the sole worker to exit, avoiding the fixture server staying outside the process listening.
///
/// @author kongweiguang
impl Drop for LocalHttpFixture {
    /// Stop the accept loop before joining so failed probes cannot leak a listener thread.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
