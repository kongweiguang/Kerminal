//! Under the acceptance build, drive performance load through formal plugin services and the workspace view.
//! @author kongweiguang

use gpui_kit::{AnyWindowHandle, App, AsyncApp, Entity, Window, component::ActiveTheme as _};
use kerminal_application::{AppError, AppResult, plugin_runtime::PluginRuntimeService};
use kerminal_domain::plugins::{PluginBootPhase, PluginId};
use kerminal_ui::{AppServices, QuitIntent, RootView};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

type FixtureTelemetry = Arc<Mutex<Value>>;

/// The shared list is fixed at 515 sampling slots; the planned interval is derived from the actual sampling budget and checked by the script for both groups.
const HOST_LIST_SCHEDULE_SLOTS: u64 = 515;
/// Below this interval, one real scroll wait eats the next slot, making a fixed executable cadence impossible.
const HOST_LIST_MIN_INTERVAL_MS: u64 = 55;
/// Allow small jitter in event loop and visible-range reads; exceeding it is late and fails closed without catch-up runs.
const HOST_LIST_LATE_TOLERANCE_MS: u64 = 20;
/// Three external plugins must complete real process startup and readiness before shared-list sampling; this reserve covers handshake jitter.
const HOST_LIST_ACTIVATION_RESERVE_MS: u64 = 6_000;
/// Fixed tail for flooding after the list ends: 12 seconds of sending beyond script startup delay, up to 3 seconds ACK settlement, and 1 second margin.
const HOST_LIST_FLOOD_SETTLE_MS: u64 = 16_000;
/// Margin for event loop jitter, scroll waits, and frame report read-back.
const HOST_LIST_SCHEDULE_MARGIN_MS: u64 = 2_000;
/// The measurement floor must fit two warmups, activation reserve, 515-slot minimum interval, and flood settlement, otherwise refuse to run.
const HOST_LIST_MIN_MEASUREMENT_MS: u64 = 65_000;
/// Acceptance frame reports keep only 10,000 raw samples; at a 16ms refresh cadence that is at most about 160 seconds.
/// Cap at 120 seconds so about 7500 refresh frames plus 515 sampling slots stay under raw capacity;
/// beyond that raw frames necessarily drop first, so the budget check must reject explicitly instead of letting capacity
/// issues masquerade as "frame loss" integrity failures.
const HOST_LIST_MAX_MEASUREMENT_MS: u64 = 120_000;

/// An isolated directory must be specified explicitly, and config and report both belong to the same acceptance case, never falling into the default user data root.
pub(crate) fn enabled_in_isolated_root(config_root: &Path) -> AppResult<bool> {
    let Some(report) = std::env::var_os("KERMINAL_PLUGIN_PERFORMANCE_REPORT") else {
        return Ok(false);
    };
    let explicit = std::env::var_os("KERMINAL_CONFIG_ROOT")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| AppError::invalid("性能验收需要显式绝对配置根"))?;
    let isolation = std::env::var_os("KERMINAL_PLUGIN_PERFORMANCE_ISOLATION_ROOT")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| AppError::invalid("性能验收需要显式隔离案例根"))?;
    let report = PathBuf::from(report);
    if !report.is_absolute() || !config_root.is_absolute() {
        return Err(AppError::invalid("性能验收路径必须为绝对路径"));
    }
    let isolation = std::fs::canonicalize(isolation)
        .map_err(|_| AppError::invalid("性能验收隔离案例根不可用"))?;
    let config = std::fs::canonicalize(config_root)
        .map_err(|_| AppError::invalid("性能验收配置根不可用"))?;
    let explicit =
        std::fs::canonicalize(explicit).map_err(|_| AppError::invalid("性能验收配置根不可用"))?;
    let expected = std::fs::canonicalize(isolation.join("config"))
        .map_err(|_| AppError::invalid("性能验收隔离配置缺失"))?;
    let report_parent = report
        .parent()
        .and_then(|parent| std::fs::canonicalize(parent).ok())
        .ok_or_else(|| AppError::invalid("性能验收报告目录不可用"))?;
    let metrics = std::env::var_os("KERMINAL_ACCEPTANCE_METRICS_OUTPUT")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| AppError::invalid("性能帧报告路径无效"))?;
    let metrics_parent = metrics
        .parent()
        .and_then(|parent| std::fs::canonicalize(parent).ok())
        .ok_or_else(|| AppError::invalid("性能帧报告目录不可用"))?;
    let report_new = matches!(std::fs::symlink_metadata(&report), Err(error) if error.kind() == std::io::ErrorKind::NotFound);
    let metrics_new = matches!(std::fs::symlink_metadata(&metrics), Err(error) if error.kind() == std::io::ErrorKind::NotFound);
    if config != explicit
        || config != expected
        || !config.starts_with(&isolation)
        || report_parent != isolation
        || metrics_parent != isolation
        || report == metrics
        || !report_new
        || !metrics_new
    {
        return Err(AppError::invalid("性能验收配置或报告不属于隔离案例"));
    }
    let home = dirs::home_dir().ok_or_else(|| AppError::invalid("无法核对性能验收用户目录"))?;
    for name in [".kerminal", ".kerminal-gpui"] {
        let formal = home.join(name);
        if let Ok(formal) = std::fs::canonicalize(formal) {
            if isolation.starts_with(&formal) || formal.starts_with(&isolation) {
                return Err(AppError::invalid("性能验收不能使用用户数据目录"));
            }
        }
    }
    Ok(true)
}

/// First explicitly commit production startup's sole RegistryFrozen phase, then append host list declarations using the same startup snapshot.
/// The first-frame marker accepts only RegistryFrozen as predecessor; if the acceptance branch only builds catalogs and bypasses this commit,
/// the window's first frame conflicts forever while still Starting. This does not call catalogs(), avoiding duplicate commits to the same phase
/// and not skipping the state machine; `catalogs_for_plugins_inner` only attaches acceptance declarations.
/// The compiler rejects exposing a `pub(crate)` reference usable only in this acceptance feature in public type signatures.
pub(crate) fn acceptance_catalogs(
    startup: &crate::plugins::startup::StartupPlugins,
    locale: &str,
) -> AppResult<crate::plugin_catalogs::PluginCatalogs> {
    startup
        .store
        .mark_boot_phase(&startup.snapshot.boot_id, PluginBootPhase::RegistryFrozen)
        .map_err(|source| AppError::infrastructure_with_source("保存插件冻结标记失败", source))?;
    let mut plugins = startup
        .snapshot
        .plugins
        .iter()
        .map(|plugin| (plugin.id.clone(), Arc::new(plugin.manifest.clone())))
        .collect::<std::collections::BTreeMap<_, _>>();
    plugins.extend(
        startup
            .enabled
            .iter()
            .map(|plugin| (plugin.id.clone(), plugin.clone())),
    );
    crate::plugin_catalogs::catalogs_for_plugins_inner(
        &plugins.into_values().collect::<Vec<_>>(),
        &startup.enabled,
        locale,
        true,
    )
}

/// Complete the same factory validation as the frozen catalog before Root creation and reuse the composition root's sole executor.
pub(crate) fn prepare_services(
    mut services: AppServices,
    enabled: bool,
) -> AppResult<(AppServices, Option<FixtureTelemetry>)> {
    if !enabled {
        return Ok((services, None));
    }
    let (factory, telemetry) = RootView::host_list_performance_factory(services.executor.clone())?;
    services.content_factories.push(factory);
    crate::composition::builtin_plugins::validate_content_factories(
        &services.plugins,
        &services.content_factories,
    )?;
    Ok((services, Some(telemetry)))
}

/// Return a wall clock anchor paired with monotonic time; when the clock is unavailable, do not guess the sampling window.
fn unix_ms() -> AppResult<u64> {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| AppError::invalid("系统时间无效"))?
            .as_millis(),
    )
    .map_err(|_| AppError::invalid("系统时间超限"))
}

/// Successful activation cannot prove the process stayed alive for the whole list window; recheck the same process generation before and after sampling,
/// otherwise mid-run exit or restart is masked by later flood checks and list frames were not measured under three-plugin load.
fn verify_plugin_generations(
    runtime: &Option<Arc<PluginRuntimeService>>,
    ready: &[(PluginId, u64)],
) -> AppResult<()> {
    let Some(runtime) = runtime else {
        return Ok(());
    };
    for (plugin, generation) in ready {
        if runtime.process_generation(plugin)? != Some(*generation) {
            return Err(AppError::conflict("性能验收期间插件进程已退出或重启"));
        }
    }
    Ok(())
}

/// The visible range comes from this frame's actual draw callback; empty ranges or stale-frame overrides cannot count as new visibility evidence.
fn visible_range(snapshot: &Value) -> Option<(u64, u64)> {
    let collection = &snapshot["list"]["collection"];
    let start = collection["visible_start"].as_u64()?;
    let end = collection["visible_end"].as_u64()?;
    (end > start).then_some((start, end))
}

/// Poll the real business keys constructed by the renderer; scroll waits also require the visible range to actually change after the request.
async fn wait_list(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    target: Option<usize>,
    baseline: Option<(u64, u64)>,
    deadline: Instant,
) -> AppResult<Value> {
    loop {
        let snapshot = window
            .update(cx, |_, _, app| {
                root.update(app, |root, cx| root.host_list_performance_snapshot(cx))
            })
            .map_err(|_| AppError::conflict("性能验收窗口已关闭"))?;
        let ready = match target {
            None => snapshot["workspaceReady"] == true && snapshot["settingsReady"] == true,
            Some(index) => {
                let range = visible_range(&snapshot);
                snapshot["list"]["visible"] == true
                    && snapshot["list"]["status"] == "Ready"
                    && snapshot["list"]["collection"]["total"] == 100_000
                    && range.is_some_and(|(start, end)| {
                        let target = index as u64;
                        target >= start
                            && target < end
                            && baseline.is_none_or(|previous| previous != (start, end))
                    })
                    && snapshot["list"]["collection"]["visible_rows"]
                        .as_array()
                        .is_some_and(|rows| {
                            rows.iter().any(|row| {
                                row["index"] == index && row["key"] == format!("record-{index}")
                            })
                        })
            }
        };
        if ready {
            return Ok(snapshot);
        }
        if Instant::now() >= deadline {
            return Err(AppError::timeout("等待宿主列表实际业务行"));
        }
        cx.background_executor()
            .timer(Duration::from_millis(8))
            .await;
    }
}

/// Pin the current actual visible range before initiating a scroll; only observing a different range afterwards counts as a new scroll.
fn current_visible_range(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
) -> AppResult<(u64, u64)> {
    window
        .update(cx, |_, _, app| {
            root.update(app, |root, cx| root.host_list_performance_snapshot(cx))
        })
        .map_err(|_| AppError::conflict("性能验收窗口已关闭"))
        .and_then(|snapshot| {
            visible_range(&snapshot).ok_or_else(|| AppError::conflict("宿主列表实际可视范围缺失"))
        })
}

/// The content host sends show/hide notifications asynchronously after the open receipt; the private desktop may report the window inactive,
/// so only require this round's instance to be truly visible. Focus/active state is recorded but not gated; content evidence still stands on
/// list visible and actually rendered target rows separately.
async fn wait_host_visibility(
    cx: &mut AsyncApp,
    telemetry: &FixtureTelemetry,
    deadline: Instant,
) -> AppResult<Value> {
    loop {
        let snapshot = telemetry
            .lock()
            .map_err(|_| AppError::conflict("宿主列表遥测不可用"))?
            .clone();
        if snapshot["phase"] == "open" && snapshot["visibility"]["visible"] == true {
            return Ok(snapshot["visibility"].clone());
        }
        if Instant::now() >= deadline {
            return Err(AppError::timeout("等待宿主列表真实显隐通知"));
        }
        cx.background_executor()
            .timer(Duration::from_millis(8))
            .await;
    }
}

/// Both groups run the same target sequence; on completion keep each actually constructed row and monotonic time, never fabricating missing rows.
async fn exercise_host_list(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    telemetry: &FixtureTelemetry,
    started: Instant,
    warmup: Duration,
    deadline: Instant,
    schedule_interval_ms: u64,
    schedule_late_tolerance_ms: u64,
    activation_elapsed_ms: u64,
) -> AppResult<Value> {
    window
        .update(cx, |_, _, app| {
            root.update(app, |root, cx| {
                root.enable_right_rail_acceptance_activity(cx)
            })
        })
        .map_err(|_| AppError::conflict("性能验收窗口已关闭"))?;
    wait_list(cx, root, window, None, None, deadline).await?;
    window
        .update(cx, |_, window, app| {
            root.update(app, |root, cx| root.host_list_performance_open(window, cx))
        })
        .map_err(|_| AppError::conflict("性能验收窗口已关闭"))??;
    // First obtain the content host's real show/hide notification for this round's instance, then trust pagination and scroll evidence.
    wait_host_visibility(cx, telemetry, deadline).await?;
    let first = wait_list(cx, root, window, Some(0), None, deadline).await?;
    // Warmup ends at 20_000, ensuring the first sampling target 0 is a real move rather than an in-place empty scroll.
    for index in [50_000, 20_000] {
        let baseline = current_visible_range(cx, root, window)?;
        window
            .update(cx, |_, _, app| {
                root.update(app, |root, cx| {
                    root.plugin_list_performance_scroll(index, cx)
                })
            })
            .map_err(|_| AppError::conflict("性能验收窗口已关闭"))??;
        wait_list(cx, root, window, Some(index), Some(baseline), deadline).await?;
    }
    let earliest = started + warmup + Duration::from_secs(1);
    if Instant::now() < earliest {
        cx.background_executor()
            .timer(earliest.saturating_duration_since(Instant::now()))
            .await;
    }
    let metadata = window
        .update(cx, |_, window, app| {
            let viewport = window.viewport_size();
            let theme = app.theme();
            let theme_mode = if theme.is_dark() { "dark" } else { "light" };
            json!({"viewport":[viewport.width.as_f32(),viewport.height.as_f32()],
            "scaleFactor":window.scale_factor(),"fontFamily":theme.font_family.to_string(),
            "fontSize":theme.font_size.as_f32(),"themeMode":theme_mode,
            "windowVisible":window.is_visible(),"windowActive":window.is_window_active()})
        })
        .map_err(|_| AppError::conflict("性能验收窗口已关闭"))?;
    let fetch_start = telemetry
        .lock()
        .map_err(|_| AppError::conflict("宿主列表遥测不可用"))?["fetches"]
        .as_array()
        .ok_or_else(|| AppError::conflict("宿主列表分页遥测无效"))?
        .len();
    // The slot 0 baseline read itself costs one event loop round trip; read the baseline first, then anchor the planned start,
    // so the first slot has full scheduling margin. Otherwise a slightly slow first snapshot exceeds the late tolerance and is misjudged,
    // inconsistent with later slots' "read baseline, then wait for planned time" rhythm. The wall clock anchor must be adjacent to
    // the monotonic start, otherwise the baseline read enters their alignment error.
    let mut pending_baseline = Some(current_visible_range(cx, root, window)?);
    let origin_unix_ms = unix_ms()?;
    let origin = Instant::now();
    let mut observations = Vec::new();
    // 500 large-span sweeps: the step is far larger than any window's visible rows and the target is outside the current viewport,
    // so each must produce a real scroll range change, avoiding an empty scroll where the target is already visible in a large viewport.
    let sweep = (0..500).map(|step| ("sweep", (step * 4096) % 100_000));
    // Each step's target differs from the previous one, avoiding disguising an in-place scroll as real movement;
    // three five-step round trips cover 0, the middle, and the end, keeping adjacent targets distinct across round boundaries.
    let roundtrips = [
        0, 49_999, 99_999, 49_999, 0, 49_999, 0, 99_999, 0, 49_999, 0, 99_999, 49_999, 0, 49_999,
    ]
    .into_iter()
    .map(|index| ("roundtrip", index));
    for (slot, (phase, index)) in sweep.chain(roundtrips).enumerate() {
        if Instant::now() >= deadline {
            return Err(AppError::timeout("宿主列表滚动采样"));
        }
        // The plan is absolutely anchored at the sampling start. Read the pre-scroll range first, then wait for the planned time to send the request;
        // this keeps baseline read cost out of the next slot and avoids a catch-up burst after busy-waiting.
        // Slot 0's baseline was read before the anchor; later slots read before waiting for the planned time.
        let baseline = match pending_baseline.take() {
            Some(baseline) => baseline,
            None => current_visible_range(cx, root, window)?,
        };
        let planned = origin + Duration::from_millis(slot as u64 * schedule_interval_ms);
        let now = Instant::now();
        if now < planned {
            cx.background_executor()
                .timer(planned.saturating_duration_since(now))
                .await;
        }
        let requested = Instant::now();
        let late_ms = u64::try_from(requested.saturating_duration_since(planned).as_millis())
            .unwrap_or(u64::MAX);
        // On late frames keep the original time and fail closed at sampling, never sending catch-up requests after waiting to fake a fixed rate.
        if late_ms > schedule_late_tolerance_ms {
            return Err(AppError::conflict("宿主列表固定节奏采样迟到超过容差"));
        }
        window
            .update(cx, |_, _, app| {
                root.update(app, |root, cx| {
                    root.plugin_list_performance_scroll(index, cx)
                })
            })
            .map_err(|_| AppError::conflict("性能验收窗口已关闭"))??;
        let snapshot = wait_list(cx, root, window, Some(index), Some(baseline), deadline).await?;
        let (visible_start, visible_end) = visible_range(&snapshot)
            .ok_or_else(|| AppError::conflict("宿主列表滚动后可视范围缺失"))?;
        observations.push(json!({"phase":phase,"index":index,"slot":slot,
            "plannedNs":(slot as u64) * schedule_interval_ms * 1_000_000,
            "lateMs":late_ms,
            "baselineVisibleStart":baseline.0,"baselineVisibleEnd":baseline.1,
            "visibleStart":visible_start,"visibleEnd":visible_end,
            "requestedNs":u64::try_from(requested.duration_since(origin).as_nanos()).unwrap_or(u64::MAX),
            "observedNs":u64::try_from(origin.elapsed().as_nanos()).unwrap_or(u64::MAX),
            "list":snapshot["list"].clone()}));
    }
    let elapsed = origin.elapsed();
    let ended_unix_ms = unix_ms()?;
    let elapsed_ms = u64::try_from(elapsed.as_millis())
        .map_err(|_| AppError::invalid("宿主列表采样时长超限"))?;
    if ended_unix_ms < origin_unix_ms || (ended_unix_ms - origin_unix_ms).abs_diff(elapsed_ms) > 10
    {
        return Err(AppError::conflict("宿主列表墙钟与单调时钟不一致"));
    }
    let fixture = telemetry
        .lock()
        .map_err(|_| AppError::conflict("宿主列表遥测不可用"))?
        .clone();
    Ok(
        json!({"fixture":fixture,"fixtureFetchStart":fetch_start,"firstScreen":first,"metadata":metadata,
        "activation":{"elapsedMs":activation_elapsed_ms,"reserveMs":HOST_LIST_ACTIVATION_RESERVE_MS,
            "scope":"real plugin activation completed before the host list window; the zero plugin case has no external process"},
        "startedUnixMs":origin_unix_ms,"finishedUnixMs":ended_unix_ms,"elapsedMs":elapsed_ms,
        "scheduleIntervalMs":schedule_interval_ms,"scheduleLateToleranceMs":schedule_late_tolerance_ms,
        "scheduleSlots":HOST_LIST_SCHEDULE_SLOTS,
        "scheduleScope":"absolute monotonic plan anchored at the sampling origin; late slots fail closed instead of catching up",
        "sweepTargets":500,"roundtripTargets":15,"observations":observations,
        "scope":"host-in-process data; production NativeRenderer and NativeCollection; no external plugin factory or IPC",
        "observationMeaning":"target row was constructed by the renderer in a visible range that changed after the scroll request; not physical display or a frame count",
        "windowActiveScope":"windowVisible and windowActive are sampled at the interval start; activity may be false and is not a gate",
        "windowStateScope":"windowVisible is recorded for the private desktop, while windowActive/focused may be false; content visibility and rendered target rows remain the hard evidence",
        "themeScope":"themeMode is sampled once at the list interval start; this is not a light/dark/system sweep",
        "comparisonScope":"single-case app observation; the 0/3 comparison is decided by the acceptance script"}),
    )
}

/// Runs only in explicit isolated acceptance; after report persistence and plugin liveness checks complete, hand resources to the formal exit transaction.
pub(crate) fn install(
    services: AppServices,
    root: Entity<RootView>,
    fixture: Option<FixtureTelemetry>,
    window: &mut Window,
    cx: &mut App,
) -> AppResult<bool> {
    let Some(output) = std::env::var_os("KERMINAL_PLUGIN_PERFORMANCE_REPORT") else {
        return Ok(false);
    };
    let output = PathBuf::from(output);
    let metrics_output = std::env::var_os("KERMINAL_ACCEPTANCE_METRICS_OUTPUT")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| AppError::invalid("插件性能帧报告路径必须为绝对路径"))?;
    if !output.is_absolute() {
        return Err(AppError::invalid("插件性能报告路径必须为绝对路径"));
    }
    let milliseconds = |key: &str| {
        std::env::var(key)
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
    };
    let fixture = fixture.ok_or_else(|| AppError::conflict("性能验收宿主列表未装配"))?;
    let measurement_ms = milliseconds("KERMINAL_ACCEPTANCE_METRICS_DURATION_MS")
        .filter(|duration| {
            *duration >= HOST_LIST_MIN_MEASUREMENT_MS
                && *duration <= HOST_LIST_MAX_MEASUREMENT_MS
        })
        .ok_or_else(|| {
            AppError::invalid(
                "插件性能采样时长必须在 65 到 120 秒之间；更长时间超过 raw 帧容量，会先丢帧再报完整性失败",
            )
        })?;
    let warmup_ms = milliseconds("KERMINAL_ACCEPTANCE_METRICS_WARMUP_MS").unwrap_or(5_000);
    let minimum_ms = measurement_ms
        .checked_add(warmup_ms)
        .filter(|duration| *duration <= 7_500_000)
        .ok_or_else(|| AppError::invalid("插件性能采样时长无效"))?;
    let timeout = Duration::from_millis(minimum_ms + 30_000);
    // Three plugins activate before the list; the budget must fit pre-list activation reserve, the two warmups inside the list and before the frame window,
    // 515 slots, and the post-list 13 seconds of flood plus ACK settlement. Both groups use the same formula,
    // and the script checks the same constants; insufficient interval refuses to run rather than catching up late.
    let schedule_available_ms = measurement_ms
        .saturating_sub(warmup_ms.saturating_mul(2))
        .saturating_sub(1_000)
        .saturating_sub(HOST_LIST_FLOOD_SETTLE_MS)
        .saturating_sub(HOST_LIST_ACTIVATION_RESERVE_MS)
        .saturating_sub(HOST_LIST_SCHEDULE_MARGIN_MS);
    let schedule_interval_ms = schedule_available_ms / HOST_LIST_SCHEDULE_SLOTS;
    if schedule_interval_ms < HOST_LIST_MIN_INTERVAL_MS {
        return Err(AppError::invalid(
            "插件性能采样时长不足以完成固定节奏的宿主列表负载",
        ));
    }
    let refresh_window = window.window_handle();
    // Both groups use the same redraw cadence; keep a wait budget until the real report is persisted, without stopping early and leaving the tail idle.
    cx.spawn(async move |cx| {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            cx.background_executor()
                .timer(Duration::from_millis(16))
                .await;
            if refresh_window
                .update(cx, |_, window, _| window.refresh())
                .is_err()
            {
                break;
            }
        }
    })
    .detach();
    let plugins = services
        .external_plugins
        .iter()
        .map(|plugin| plugin.id.clone())
        .collect::<Vec<_>>();
    let runtime = services.external_plugin_runtime.clone();
    // The script declares expected counts per case; 0 and 3 cannot stand in for each other by "actually zero".
    let expected = std::env::var("KERMINAL_PLUGIN_PERFORMANCE_EXPECTED_PLUGINS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| matches!(*value, 0 | 3))
        .ok_or_else(|| AppError::invalid("性能验收缺少明确的插件数量期望"))?;
    if plugins.len() != expected
        || (expected == 3
            && (!plugins.iter().any(|plugin| plugin.as_str() == "acme.notes") || runtime.is_none()))
    {
        return Err(AppError::invalid(
            "实际外部插件数量或负载身份与验收期望不一致",
        ));
    }
    let executor = services.executor.clone();
    let task_executor = executor.clone();
    let window = window.window_handle();
    cx.spawn(async move |cx| {
        let outcome: AppResult<Value> = async {
            let started = Instant::now();
            let deadline = started + timeout;
            // The plugin flood tail remains after the list ends; timeout fails closed under the same budget and late samples are not complete coverage.
            let list_tail_ms = warmup_ms
                .saturating_add(HOST_LIST_FLOOD_SETTLE_MS)
                .saturating_add(HOST_LIST_SCHEDULE_MARGIN_MS);
            let list_deadline =
                started + Duration::from_millis(minimum_ms.saturating_sub(list_tail_ms));
            // Three plugins must truly start and be ready first so shared-list frames are collected under three-plugin process load;
            // activation failure fails closed, while group 0 has no process load but still uses the same list and time budget.
            let activation_runtime = runtime.clone();
            let activation_plugins = plugins.clone();
            // Activation duration is an unavoidable offset of the list window relative to the frame start; record the actual value first, then compare
            // with the fixed reserve. Over budget fails closed explicitly and never misreports the offset as "incomparable sampling windows".
            let activation_started = Instant::now();
            let ready = task_executor.run(move |_| async move {
                let mut ready = Vec::new();
                if let Some(runtime) = activation_runtime {
                    for plugin in activation_plugins {
                        let generation = runtime.activate_plugin(plugin.clone(), Instant::now() + Duration::from_secs(20)).await?;
                        if generation == 0 || runtime.process_generation(&plugin)? != Some(generation) {
                            return Err(AppError::conflict("性能验收插件没有就绪进程"));
                        }
                        ready.push((plugin, generation));
                    }
                }
                Ok(ready)
            }).await?;
            let activation_elapsed_ms = u64::try_from(activation_started.elapsed().as_millis())
                .unwrap_or(u64::MAX);
            if activation_elapsed_ms > HOST_LIST_ACTIVATION_RESERVE_MS {
                return Err(AppError::infrastructure_with_source(
                    "插件激活超预算",
                    std::io::Error::other(format!(
                        "激活 {} ms 超过预留 {} ms",
                        activation_elapsed_ms, HOST_LIST_ACTIVATION_RESERVE_MS
                    )),
                ));
            }
            // Check the same generation before sampling, then let the script verify the process tree sample intersects the list window; both are required.
            verify_plugin_generations(&runtime, &ready)?;
            let liveness_before_unix_ms = unix_ms()?;
            let list = exercise_host_list(
                cx,
                &root,
                window,
                &fixture,
                started,
                Duration::from_millis(warmup_ms),
                list_deadline,
                schedule_interval_ms,
                HOST_LIST_LATE_TOLERANCE_MS,
                activation_elapsed_ms,
            )
            .await?;
            let liveness_after_unix_ms = unix_ms()?;
            verify_plugin_generations(&runtime, &ready)?;
            let notes_tab = if !plugins.is_empty() {
                Some(window.update(cx, |_, window, app| root.update(app, |root, cx| root.external_plugin_acceptance_open_notes(window, cx)))
                    .map_err(|_| AppError::conflict("性能验收窗口已关闭"))??.as_str().to_owned())
            } else { None };
            let mut renderer = None;
            let mut metrics_observed = false;
            loop {
                cx.background_executor().timer(Duration::from_millis(100)).await;
                // Keep verifying after done to cover the second half of the sampling window; failure cannot be masked by the startup state file.
                if let Some(runtime) = &runtime {
                    for (plugin, generation) in &ready {
                        if runtime.process_generation(plugin)? != Some(*generation) {
                            return Err(AppError::conflict("性能验收期间插件进程已退出或重启"));
                        }
                    }
                }
                if !plugins.is_empty() && renderer.is_none() {
                    let snapshot = window.update(cx, |_, window, app| root.update(app, |root, cx| root.external_plugin_acceptance_snapshot(window, cx)))
                        .map_err(|_| AppError::conflict("性能验收窗口已关闭"))?;
                    let current = snapshot["tabs"].as_array().and_then(|tabs| tabs.iter().find(|tab| tab["tabId"].as_str() == notes_tab.as_deref())).map(|tab| &tab["renderer"]);
                    if let Some(current) = current && current["status"] == "Ready" && current["data"]["done"] == true {
                        if current["data"]["completed"] != true || current["data"]["failed"] != 0 {
                            return Err(AppError::conflict("插件性能负载未全部确认成功"));
                        }
                        renderer = Some(current.clone());
                    }
                }
                if !metrics_observed && started.elapsed() >= Duration::from_millis(minimum_ms) {
                    let path = metrics_output.clone();
                    let list_start = list["startedUnixMs"].as_u64().ok_or_else(|| AppError::conflict("宿主列表采样起点缺失"))?;
                    let list_end = list["finishedUnixMs"].as_u64().ok_or_else(|| AppError::conflict("宿主列表采样终点缺失"))?;
                    metrics_observed = task_executor.run(move |_| async move {
                        let bytes = match tokio::fs::read(path).await {
                            Ok(bytes) => bytes,
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                            Err(error) => return Err(AppError::infrastructure_with_source("读取插件性能帧报告失败", error)),
                        };
                        let report: Value = serde_json::from_slice(&bytes).map_err(|error| AppError::infrastructure_with_source("解析插件性能帧报告失败", error))?;
                        if report["targetMeasurementDurationMs"].as_u64() != Some(measurement_ms) || !report["framePhases"]["rawFrames"]["samples"].as_array().is_some_and(|samples| !samples.is_empty()) {
                            return Err(AppError::conflict("插件性能帧报告没有本轮实际采样"));
                        }
                        let raw = &report["framePhases"]["rawFrames"];
                        let frame_start = raw["originUnixMs"].as_u64().ok_or_else(|| AppError::conflict("性能帧采样起点缺失"))?;
                        let frame_end = raw["measurementEndUnixMs"].as_u64().ok_or_else(|| AppError::conflict("性能帧采样终点缺失"))?;
                        if list_start < frame_start.saturating_add(10) || list_end > frame_end.saturating_sub(10) {
                            return Err(AppError::conflict("宿主列表滚动未完整落入实际帧采样窗"));
                        }
                        Ok(true)
                    }).await?;
                }
                if metrics_observed && (plugins.is_empty() || renderer.is_some()) {
                    return Ok(json!({"pluginsReady": ready.iter().map(|(plugin, generation)| json!({"plugin": plugin.as_str(), "generation": generation})).collect::<Vec<_>>(), "expectedExternalPlugins": expected,
                        "loadedExternalPlugins": plugins.iter().map(|plugin| plugin.as_str()).collect::<Vec<_>>(),
                        "pluginLiveness": {"beforeListUnixMs": liveness_before_unix_ms, "afterListUnixMs": liveness_after_unix_ms,
                            "scope":"process generation rechecked immediately before and after the host list sampling; intersecting process tree samples are gated by the acceptance script"},
                        "renderer": renderer, "notesTabId":notes_tab, "hostList":list, "metricsObserved": true,
                        "comparisonScope":"single-case app observation only; cross-case acceptance requires the script comparison",
                        "observedElapsedMs": started.elapsed().as_millis()}));
                }
                if Instant::now() >= deadline { return Err(AppError::timeout("插件性能视图、洪泛与实际帧报告")); }
            }
        }.await;
        let report = match outcome { Ok(data) => json!({"status":"observed", "data":data}), Err(error) => json!({"status":"failed", "message":error.public_message()}) };
        if let Err(error) = executor.run(move |_| async move {
            let bytes = serde_json::to_vec_pretty(&report).map_err(|error| AppError::infrastructure_with_source("序列化插件性能报告失败", error))?;
            tokio::fs::write(output, bytes).await.map_err(|error| AppError::infrastructure_with_source("写入插件性能报告失败", error))?;
            Ok(())
        }).await {
            tracing::error!(event = "PLUGIN_PERFORMANCE_REPORT_FAILED", error = %error);
        }
        // Do not send an async tab close first, avoiding competing with the formal exit workspace Busy gate; the script waits for exit code and Job zero.
        if let Err(error) = window.update(cx, |_, _, app| root.update(app, |root, cx| root.request_quit(QuitIntent::Exit, cx))) {
            tracing::error!(event = "PLUGIN_PERFORMANCE_QUIT_FAILED", error = %error);
        }
    }).detach();
    Ok(true)
}
