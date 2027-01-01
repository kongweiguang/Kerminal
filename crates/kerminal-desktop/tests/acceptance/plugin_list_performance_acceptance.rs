//! Formal native RPC list 100k-row sampling, retaining frame timeline and business row visibility evidence.
//! @author kongweiguang

use crate::{
    composition::DesktopComposition,
    plugins::{arguments::PluginStartupOptions, startup::StartupPlugins},
};
use gpui::{Bounds, WindowBounds, px, size};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, AsyncApp, Entity, WindowOptions,
    component::{ActiveTheme as _, TitleBar},
    profiler::{self, FrameEvent, FrameTimingCollector},
};
use kerminal_core::model::identity::TabId;
use kerminal_core::preferences::ThemeMode;
use kerminal_storage::{bootstrap, runtime::ApplicationRuntime};
use kerminal_ui::{
    AppServices, QuitIntent, RootView, RootViewEvent,
    acceptance_metrics::{FrameMetricsEnvironment, RendererKind, capture_window_frame_metrics},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    error::Error,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[cfg(windows)]
#[allow(dead_code)]
#[path = "right_rail_acceptance/isolation.rs"]
mod isolation;

const WAIT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(16);
const TOTAL_ROWS: usize = 100_000;
const CONTINUOUS_TARGETS: usize = 500;
/// Share the same frame-sample floor as the PowerShell gate; one or a few frames cannot prove the list was continuously rendered in the sampling window.
const MIN_FRAME_SAMPLES: usize = 100;
/// Each half before and after the sampling window must have independent frame evidence; frames clustered at one instant cannot stand for whole-window activity.
const MIN_FRAME_SAMPLES_PER_HALF: usize = MIN_FRAME_SAMPLES / 2;
/// Even with a tiny viewport, the observation span cannot be below eight rows, avoiding two-row reports bypassing forward-page proof.
const MIN_OBSERVED_SPAN: usize = 8;
/// Continuous phases accept only real forward progress: the observation start must not return before the request range, and need not exceed the target by much;
/// render oversampling keeps two rows of explainable slack in start and span; exceeding that is range drift, not forward progress on the same page.
const CONTINUOUS_RANGE_TOLERANCE: usize = 2;
/// Per-item observations and the report share the same input source text so the PS gate can reject physical input or other scroll channels in evidence.
const INPUT_MODE: &str = "production VirtualListScrollHandle.scroll_to_item";
/// Formal RPC list identity is pinned to the specific external plugin, view, and Sidecar runtime; host fixtures cannot impersonate by matching snapshot shape.
const LIST_CONTENT_ID: &str = "test.list-performance/records";
const LIST_PLUGIN_ID: &str = "test.list-performance";
const LIST_VIEW: &str = "records";
const LIST_RUNTIME: &str = "sidecar";
const HOST_LIST_CONTENT_ID: &str = "acceptance.host-list";
const HOST_LIST_PLUGIN_ID: &str = "fixture.host-list";
/// The immutable-copy policy is written into both report and PS gate; read-only bits and digest recomputation together cover in-place writes and same-size swaps.
const IMMUTABLE_COPY_MODE: &str = "all acceptance-copy files set read-only before startup; full-tree digest recomputed after sampling";
/// The digest rule is written into the report and checked verbatim so cross-language recomputation cannot drift to different concatenation.
const PLUGIN_DIGEST_RULE: &str = "sha256 over all regular files under plugin root, sorted by ordinal UTF-8 path bytes, each file contributing uint64-le path length, path bytes, uint64-le content length, content bytes";
/// Warmup ends at 20_000; the first sampling target must be re-derived from the actual visible range and cannot coincide with it.
const WARMUP_TARGETS: [usize; 2] = [50_000, 20_000];
/// The 15 first/middle/last targets explicitly avoid adjacent duplicates, avoiding counting an in-place scroll as a round trip.
const ROUNDTRIP_TARGETS: [usize; 15] = [
    0, 49_999, 99_999, 49_999, 0, 49_999, 0, 99_999, 0, 49_999, 0, 99_999, 49_999, 0, 49_999,
];

/// The visible range comes from the range actually built by the renderer in its latest frame, including render oversampling, not physical display bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VisibleRange {
    start: usize,
    end: usize,
}

impl VisibleRange {
    /// Judge only by half-open range; a target exactly at end is a real forward position outside the viewport.
    fn contains(self, index: usize) -> bool {
        index >= self.start && index < self.end
    }
}

/// Strongly typed evidence parsed from one list snapshot; string, numeric, and boolean fields all fail closed at parse time.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ListEvidence {
    instance: String,
    generation: u64,
    window_visible: bool,
    total: usize,
    range: VisibleRange,
    rows: Vec<(usize, String)>,
    fetch_requests: u64,
    fetch_successes: u64,
    fetch_errors: u64,
}

/// Not-ready and verifiable lists must be distinguished, avoiding treating Opening or a missing collection as a success sample.
#[derive(Debug)]
enum ListSnapshot {
    Waiting,
    Ready(ListEvidence),
}

/// Plugin instance identity and process generation pin the sample ownership; any change means a rebuild or restart occurred.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ExpectedInstance {
    instance: String,
    generation: u64,
}

#[derive(Clone)]
struct Options {
    output: PathBuf,
    plugin: PathBuf,
    theme: String,
}

/// Isolated root and formal plugin scanning keep the same composition as production; ending always awaits the normal shutdown deadline.
pub(super) fn run() -> Result<(), Box<dyn Error>> {
    let mut options = options(std::env::args_os().skip(2))?;
    fs::create_dir(&options.output)?;
    // The host must read plugins from the acceptance copy under the output root: later changes or replacement of the original fixture do not affect bytes actually
    // executed this round, and PS can independently recompute the digest for the same directory declared in the report.
    let source_plugin = options.plugin.clone();
    let plugin_copy = options.output.join("plugin");
    copy_plugin_tree(&source_plugin, &plugin_copy)?;
    // Copy files are set read-only uniformly before startup; the host can only read, any runtime write fails,
    // and digest recomputation at sampling end covers same-size swap replacement scenarios.
    mark_copy_read_only(&plugin_copy)?;
    options.plugin = plugin_copy.canonicalize()?;
    let config = options.output.join("config");
    fs::create_dir(&config)?;
    // SAFETY: This entry has not created threads yet; only the current candidate's isolated data root is set.
    unsafe {
        std::env::set_var("KERMINAL_CONFIG_ROOT", &config);
    }
    let candidate_hash = digest(&fs::read(std::env::current_exe()?)?);
    let runtime = ApplicationRuntime::new()?;
    let primary =
        match crate::acquire_single_instance(&runtime, &crate::single_instance_id(&config)?)? {
            single_application::SingleApplication::PrimaryInstance(primary) => primary,
            _ => return Err(io::Error::other("验收根已有实例").into()),
        };
    let startup = Arc::new(StartupPlugins::load(
        &config,
        PluginStartupOptions {
            safe_mode: false,
            dev_plugin: Some(options.plugin.clone()),
        },
    )?);
    if !startup
        .enabled
        .iter()
        .any(|plugin| plugin.id.as_str() == "test.list-performance")
    {
        return Err(io::Error::other("十万行fixture未加载").into());
    }
    // Candidate identity must bind all package files actually executed: Sidecar binary, native views, and the manifest itself;
    // hashing only manifest/resources would let a candidate that replaced the Sidecar while reusing the old digest slip past acceptance.
    let plugin_hash = plugin_tree_digest(&options.plugin)?;
    let catalogs = startup.catalogs("en")?;
    bootstrap::run_after_migration(
        &bootstrap::migration_service(&config, catalogs.1.clone()),
        false,
        |_| (),
    )?;
    let mut composition = runtime.block_on(DesktopComposition::build_with_plugin_catalogs(
        runtime.handle(),
        &config,
        None,
        catalogs.0,
        catalogs.1,
    ))?;
    let ui: Result<_, Box<dyn Error>> =
        match runtime.block_on(composition.install_external_plugins(startup)) {
            Ok(()) => run_window(composition.app_services(), &options),
            Err(error) => Err(error.into()),
        };
    let deadline = ui
        .as_ref()
        .map(|(_, deadline)| *deadline)
        .unwrap_or_else(|_| Instant::now() + Duration::from_secs(12));
    let shutdown = runtime.block_on(composition.shutdown_until(deadline.into()));
    drop(primary);
    runtime.shutdown();
    let (mut report, _) = ui?;
    shutdown?;
    // Copies must remain byte-identical during the sampling window; PS recomputes the digest from the same path, exposing any mid-run replacement in both places.
    if plugin_tree_digest(&options.plugin)? != plugin_hash {
        return Err(io::Error::other("插件验收副本在采样期间发生变化").into());
    }
    report["candidateSha256"] = json!(candidate_hash);
    report["pluginSha256"] = json!(plugin_hash);
    report["pluginDigestRule"] = json!(PLUGIN_DIGEST_RULE);
    report["pluginSourcePath"] = json!(source_plugin.to_string_lossy().into_owned());
    report["pluginCopyPath"] = json!(options.plugin.to_string_lossy().into_owned());
    report["pluginCopyStable"] = json!(true);
    report["immutableMode"] = json!(IMMUTABLE_COPY_MODE);
    report["shutdownComplete"] = json!(true);
    fs::write(
        options.output.join("report.json"),
        serde_json::to_vec_pretty(&report)?,
    )?;
    Ok(())
}

/// Arguments must explicitly bind the candidate plugin and a fresh root, never falling back to user data directories or ignoring unknown options.
fn options(arguments: impl IntoIterator<Item = OsString>) -> Result<Options, io::Error> {
    let mut values = std::collections::BTreeMap::new();
    let mut arguments = arguments.into_iter();
    while let Some(key) = arguments.next() {
        let key = key
            .into_string()
            .map_err(|_| io::Error::other("参数编码无效"))?;
        if !["--output-dir", "--dev-plugin", "--theme"].contains(&key.as_str()) {
            return Err(io::Error::other("未知原生列表验收选项"));
        }
        let value = arguments
            .next()
            .ok_or_else(|| io::Error::other("验收选项缺少值"))?;
        if values.insert(key, value).is_some() {
            return Err(io::Error::other("验收选项重复"));
        }
    }
    let output = PathBuf::from(
        values
            .remove("--output-dir")
            .ok_or_else(|| io::Error::other("缺少输出根"))?,
    );
    let plugin = PathBuf::from(
        values
            .remove("--dev-plugin")
            .ok_or_else(|| io::Error::other("缺少插件目录"))?,
    )
    .canonicalize()?;
    let theme = values
        .remove("--theme")
        .and_then(|value| value.into_string().ok())
        .unwrap_or_else(|| "system".into());
    if !output.is_absolute()
        || output.exists()
        || !["light", "dark", "system"].contains(&theme.as_str())
    {
        return Err(io::Error::other("验收根或主题无效"));
    }
    Ok(Options {
        output,
        plugin,
        theme,
    })
}

/// Digests pin real file bytes; file names or versions cannot substitute for candidate identity.
fn digest(bytes: &[u8]) -> String {
    kerminal_storage::encode_lower_hex(&Sha256::digest(bytes))
}

/// All regular files in the package participate in the digest in path byte order; paths and contents are each length-prefixed,
/// so filename and content boundaries are unambiguous under simple concatenation and PowerShell can independently recompute the same result.
fn plugin_content_digest(files: &std::collections::BTreeMap<String, Vec<u8>>) -> String {
    let mut hash = Sha256::new();
    for (path, bytes) in files {
        hash.update((path.len() as u64).to_le_bytes());
        hash.update(path.as_bytes());
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    kerminal_storage::encode_lower_hex(&hash.finalize())
}

/// Recursively read all regular files from the acceptance copy and digest by shared rules; PS uses the same path byte order and
/// length prefixes on the same directory, so any extra injection, binary replacement, or view edit changes both digests.
fn plugin_tree_digest(directory: &Path) -> Result<String, io::Error> {
    let mut files = BTreeMap::new();
    collect_plugin_files(directory, directory, &mut files)?;
    Ok(plugin_content_digest(&files))
}

/// Recursively enumerate regular files and reject links; relative paths uniformly use `/`, matching the PowerShell recomputation rules verbatim.
fn collect_plugin_files(
    root: &Path,
    directory: &Path,
    files: &mut BTreeMap<String, Vec<u8>>,
) -> Result<(), io::Error> {
    let mut entries = fs::read_dir(directory)
        .map_err(|error| io::Error::other(format!("读取插件目录失败：{error}")))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| io::Error::other(format!("枚举插件目录失败：{error}")))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| io::Error::other(format!("读取插件项属性失败：{error}")))?;
        if metadata.file_type().is_symlink() {
            return Err(io::Error::other(format!(
                "插件副本包含链接，不能生成可重算摘要：{}",
                path.display()
            )));
        }
        if metadata.is_dir() {
            collect_plugin_files(root, &path, files)?;
        } else if metadata.is_file() {
            let relative = path
                .strip_prefix(root)
                .map_err(|_| io::Error::other("插件文件路径不在副本根内"))?
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let bytes = fs::read(&path)
                .map_err(|error| io::Error::other(format!("读取插件文件失败：{error}")))?;
            files.insert(relative, bytes);
        } else {
            return Err(io::Error::other(format!(
                "插件副本包含非普通文件：{}",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Copy the plugin package item by item and reject links; the acceptance copy must contain only regular files under this round's output root,
/// otherwise the host could still read external bytes through links, and the digest would not represent executed content.
fn copy_plugin_tree(source: &Path, target: &Path) -> Result<(), io::Error> {
    fs::create_dir(target)?;
    copy_plugin_directory(source, target)
}

/// Recursively set copied regular files read-only; directories stay traversable, and the host read-only path is unaffected.
/// The read-only bit blocks in-place overwrite, and the full-file digest at sampling end catches delete-then-same-size-swap.
fn mark_copy_read_only(directory: &Path) -> Result<(), io::Error> {
    let mut entries = fs::read_dir(directory)
        .map_err(|error| io::Error::other(format!("读取插件副本目录失败：{error}")))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| io::Error::other(format!("枚举插件副本目录失败：{error}")))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| io::Error::other(format!("读取插件副本项属性失败：{error}")))?;
        if metadata.is_dir() {
            mark_copy_read_only(&path)?;
        } else if metadata.is_file() {
            let mut permissions = metadata.permissions();
            permissions.set_readonly(true);
            fs::set_permissions(&path, permissions)
                .map_err(|error| io::Error::other(format!("设置插件副本只读失败：{error}")))?;
        }
    }
    Ok(())
}

/// Directory recursion keeps regular file and directory semantics; sorting only stabilizes failure diagnostics and does not affect digest computation.
fn copy_plugin_directory(source: &Path, target: &Path) -> Result<(), io::Error> {
    let mut entries = fs::read_dir(source)
        .map_err(|error| io::Error::other(format!("读取插件目录失败：{error}")))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| io::Error::other(format!("枚举插件目录失败：{error}")))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let from = entry.path();
        let to = target.join(entry.file_name());
        let metadata = fs::symlink_metadata(&from)
            .map_err(|error| io::Error::other(format!("读取插件项属性失败：{error}")))?;
        if metadata.file_type().is_symlink() {
            return Err(io::Error::other(format!(
                "插件包包含链接，不能复制为验收副本：{}",
                from.display()
            )));
        }
        if metadata.is_dir() {
            fs::create_dir(&to)?;
            copy_plugin_directory(&from, &to)?;
        } else if metadata.is_file() {
            let _ = fs::copy(&from, &to).map_err(|error| {
                io::Error::other(format!("复制插件文件{}失败：{error}", from.display()))
            })?;
        } else {
            return Err(io::Error::other(format!(
                "插件包包含非普通文件：{}",
                from.display()
            )));
        }
    }
    Ok(())
}

/// The real visible window on the private desktop assembles along the ordinary Root path; exit must receive a production shutdown receipt.
fn run_window(
    services: AppServices,
    options: &Options,
) -> Result<(Value, Instant), Box<dyn Error>> {
    let options = options.clone();
    let outcome = Arc::new(Mutex::new(None::<Result<Value, String>>));
    let retained = outcome.clone();
    let deadline = Arc::new(Mutex::new(None::<Instant>));
    let retained_deadline = deadline.clone();
    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            kerminal_ui::init(cx);
            let options = options.clone();
            let completed = outcome.clone();
            let closing = deadline.clone();
            let open_outcome = outcome.clone();
            let open_task = gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: gpui_kit::point(px(40.), px(40.)),
                        size: size(px(1024.), px(720.)),
                    })),
                    show: true,
                    focus: true,
                    ..TitleBar::window_options()
                },
                cx,
                move |window, cx| {
                    let root = cx.new(|cx| RootView::new(services, window, cx));
                    cx.subscribe(&root, move |_, event: &RootViewEvent, _| {
                        if let RootViewEvent::QuitReady { deadline, .. } = event {
                            *closing.lock().unwrap_or_else(|error| error.into_inner()) =
                                Some(*deadline);
                        }
                    })
                    .detach();
                    let owned = root.clone();
                    let window = window.window_handle();
                    cx.spawn(async move |cx| {
                        let result = exercise(cx, &owned, window, &options).await;
                        *completed.lock().unwrap_or_else(|error| error.into_inner()) =
                            Some(result.map_err(|error| error.to_string()));
                        cx.update(|cx| cx.quit());
                    })
                    .detach();
                    root
                },
            );
            cx.spawn(async move |cx| {
                if let Err(error) = open_task.await {
                    *open_outcome
                        .lock()
                        .unwrap_or_else(|error| error.into_inner()) = Some(Err(error.to_string()));
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
        });
    let report = retained
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take()
        .ok_or_else(|| io::Error::other("原生列表验收未返回"))?
        .map_err(io::Error::other)?;
    let deadline = retained_deadline
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take()
        .ok_or_else(|| io::Error::other("缺少生产退出回执"))?;
    Ok((report, deadline))
}

/// Temporary sampling state must be restored even on abnormal return, avoiding affecting other acceptance runs in the same process.
struct TraceRestore(bool);
impl Drop for TraceRestore {
    /// Restore original switches and never leave acceptance sampling as an application default.
    fn drop(&mut self) {
        profiler::set_trace_enabled(self.0);
    }
}

/// After sampling visible pages, finish content teardown in a single production exit transaction, avoiding races between extra async closes and workspace saves.
/// Polling only proves business row construction is observable and cannot be treated as display latency.
async fn exercise(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    options: &Options,
) -> Result<Value, Box<dyn Error>> {
    window.update(cx, |_, _, app| {
        root.update(app, |root, cx| {
            root.enable_right_rail_acceptance_activity(cx)
        })
    })?;
    wait_workspace(cx, root, window).await?;
    // Tab identity is the anchor for source binding this round: every later snapshot requires it to still be the active external content tab,
    // never sampling whichever list the active scope scrolls to.
    let tab = window.update(cx, |_, window, app| {
        root.update(app, |root, cx| {
            root.set_right_rail_acceptance_theme(
                match options.theme.as_str() {
                    "light" => ThemeMode::Light,
                    "dark" => ThemeMode::Dark,
                    _ => ThemeMode::System,
                },
                cx,
            );
            root.plugin_list_performance_open(window, cx)
        })
    })??;
    // The first screen establishes instance and generation baselines; each later target must be built by the same instance, never filled in by substitute ranges.
    let (first, first_evidence) = wait_target(cx, root, window, &tab, 0, None, None).await?;
    let source = inspect_source(&first, &tab)?
        .ok_or_else(|| io::Error::other("首屏就绪后仍缺少来源证据"))?;
    let expected = ExpectedInstance {
        instance: first_evidence.instance.clone(),
        generation: first_evidence.generation,
    };
    // The first screen range is the sole anchor of the evidence chain: each later pre-request range must equal the previous actually observed range,
    // so PS can replay item by item and cannot fake skipped steps or round trips by deleting or editing intermediate observations.
    let mut previous_visible = first_evidence.range;
    // Complete warmup far from 0 first, then derive the first sampling target from the actual visible range to avoid coinciding with warmup.
    let mut warmup_targets = Vec::with_capacity(WARMUP_TARGETS.len());
    let mut warmup_observations = Vec::with_capacity(WARMUP_TARGETS.len());
    for (step, index) in WARMUP_TARGETS.into_iter().enumerate() {
        let baseline = current_range(cx, root, window, &tab)?;
        require_contiguous_baseline(baseline, previous_visible)?;
        validate_request_target(baseline, index, TOTAL_ROWS)?;
        request_scroll(cx, root, window, index)?;
        let (snapshot, observed) = wait_target(
            cx,
            root,
            window,
            &tab,
            index,
            Some(baseline),
            Some(&expected),
        )
        .await?;
        warmup_observations.push(warmup_observation(
            step,
            index,
            baseline,
            observed.range,
            &snapshot,
        ));
        previous_visible = observed.range;
        warmup_targets.push(index);
    }
    let sampling_started_unix_ms = unix_ms()?;
    // Read the cumulative page count at the sampling window start; re-read the same field at end, and a positive net gain proves target rows were newly built this round.
    let fetch_start = current_evidence(cx, root, window, &tab)?;
    let origin = Instant::now();
    let old_trace = profiler::trace_enabled();
    let _trace = TraceRestore(old_trace);
    profiler::set_trace_enabled(true);
    let mut collector = FrameTimingCollector::new();
    let isolation = isolation_evidence()?;
    let (frame_baseline, window_id, metadata) = window.update(cx, |_, window, app| {
        let theme = app.theme();
        let viewport = window.viewport_size();
        (
            window.frame_duration_snapshot(),
            window.window_handle().window_id(),
            // visible is read once at sampling start; it is OS window visibility, while list content visibility is recorded separately per-frame snapshots.
            json!({"viewport":[viewport.width.as_f32(),viewport.height.as_f32()],"scaleFactor":window.scale_factor(),"fontFamily":theme.font_family.to_string(),"fontSize":theme.font_size.as_f32(),"darkMode":theme.is_dark(),"themeScope":"darkMode read from the live GPUI Theme at sampling start; system mode is not forced to a specific appearance","debugAssertions":cfg!(debug_assertions),"targetOs":std::env::consts::OS,"targetArch":std::env::consts::ARCH,"visible":window.is_visible(),"visibleScope":"OS window visibility sampled once at sampling start; list.visible is renderer content visibility, not OS window visibility","visibleSampledAt":"sampling-start","active":window.is_window_active(),"activeScope":"OS window active state sampled once at sampling start in a private desktop; not proof the window remained focused or received user input","nativeIsolation":isolation}),
        )
    })?;
    let minimum_observed_span = minimum_observed_span(&metadata)?;
    let mut raw = Vec::new();
    let mut observations = Vec::new();
    let mut previous_target = warmup_targets
        .last()
        .copied()
        .ok_or_else(|| io::Error::other("缺少预暖目标"))?;
    // Continuous phases use the actual visible span as step size, with the target at least one full page ahead; explicitly fail when a huge viewport cannot advance.
    for step in 0..CONTINUOUS_TARGETS {
        let baseline = current_range(cx, root, window, &tab)?;
        require_contiguous_baseline(baseline, previous_visible)?;
        let target = continuous_target(baseline, Some(previous_target), TOTAL_ROWS)?;
        validate_request_target(baseline, target, TOTAL_ROWS)?;
        let requested = Instant::now();
        request_scroll(cx, root, window, target)?;
        let (snapshot, observed) = wait_target(
            cx,
            root,
            window,
            &tab,
            target,
            Some(baseline),
            Some(&expected),
        )
        .await?;
        // Continuous phases must move truly forward: "range changed" alone could return to row 0 or jump to an unrelated area,
        // so start, target proximity, and span are all constrained here, matching PS replay of the same observation item by item.
        validate_continuous_forward(baseline, target, observed.range, minimum_observed_span)?;
        drain_frames(&mut collector, window_id, origin, &mut raw);
        observations.push(observation(
            "continuous",
            step,
            target,
            baseline,
            observed.range,
            requested,
            origin,
            &snapshot,
        ));
        previous_visible = observed.range;
        previous_target = target;
    }
    // The 15 first/middle/last targets are verified by an explicit sequence; adjacent targets differ and each must fall in the new post-request range.
    if ROUNDTRIP_TARGETS.windows(2).any(|pair| pair[0] == pair[1])
        || ROUNDTRIP_TARGETS[0] == previous_target
    {
        return Err(io::Error::other("往返目标序列存在相邻重复").into());
    }
    for (step, target) in ROUNDTRIP_TARGETS.into_iter().enumerate() {
        let baseline = current_range(cx, root, window, &tab)?;
        require_contiguous_baseline(baseline, previous_visible)?;
        validate_request_target(baseline, target, TOTAL_ROWS)?;
        let requested = Instant::now();
        request_scroll(cx, root, window, target)?;
        let (snapshot, observed) = wait_target(
            cx,
            root,
            window,
            &tab,
            target,
            Some(baseline),
            Some(&expected),
        )
        .await?;
        // Round-trip phases also require a full viewport span; a two-row fragment cannot prove the target page.
        validate_observed_span(observed.range, minimum_observed_span)?;
        drain_frames(&mut collector, window_id, origin, &mut raw);
        observations.push(observation(
            "roundtrip",
            step,
            target,
            baseline,
            observed.range,
            requested,
            origin,
            &snapshot,
        ));
        previous_visible = observed.range;
    }
    // Wait for already-queued native presentation to finish; do not draw actively to manufacture performance samples. The time window closes after the final frame,
    // so every raw-frames record falls within the report-declared sampling window, and PS does not misjudge the final frame as out-of-window data.
    cx.background_executor()
        .timer(Duration::from_millis(120))
        .await;
    drain_frames(&mut collector, window_id, origin, &mut raw);
    let sampling_finished_unix_ms = unix_ms()?;
    let sampling_elapsed_ms = u64::try_from(origin.elapsed().as_millis())
        .map_err(|_| io::Error::other("列表采样时长超出u64"))?;
    if sampling_finished_unix_ms < sampling_started_unix_ms
        || sampling_finished_unix_ms
            .saturating_sub(sampling_started_unix_ms)
            .abs_diff(sampling_elapsed_ms)
            > 10
    {
        return Err(io::Error::other("列表采样墙钟与单调时钟不一致").into());
    }
    // Success page counts must grow net within the sampling window; reading cache or repeating old rows is not evidence of this round's target rows.
    let fetch_end = current_evidence(cx, root, window, &tab)?;
    if fetch_end.fetch_successes <= fetch_start.fetch_successes || fetch_end.fetch_errors > 0 {
        return Err(io::Error::other(format!(
            "列表采样窗内未产生新的成功分页：起点{}次成功/{}次错误，终点{}次成功/{}次错误",
            fetch_start.fetch_successes,
            fetch_start.fetch_errors,
            fetch_end.fetch_successes,
            fetch_end.fetch_errors
        ))
        .into());
    }
    let metrics = window.update(cx, |_, window, _| {
        capture_window_frame_metrics(
            window,
            Some(&frame_baseline),
            FrameMetricsEnvironment::new(
                "private-desktop",
                "native-rpc-list-100000",
                RendererKind::Unknown,
            ),
        )
        .map_err(io::Error::other)
    })??;
    let half_limit_ns = sampling_elapsed_ms.saturating_mul(1_000_000) / 2;
    let count_frames = |kind: &str, second_half: bool| {
        raw.iter()
            .filter(|event| {
                event["kind"] == kind
                    && event["startNs"]
                        .as_u64()
                        .is_some_and(|start| (start >= half_limit_ns) == second_half)
            })
            .count()
    };
    let draw = count_frames("draw", false) + count_frames("draw", true);
    let present = count_frames("present", false) + count_frames("present", true);
    if draw < MIN_FRAME_SAMPLES || present < MIN_FRAME_SAMPLES {
        return Err(io::Error::other(format!(
            "真实帧样本不足：draw {draw}，present {present}，下限 {MIN_FRAME_SAMPLES}"
        ))
        .into());
    }
    // Both the first and second halves must each reach half the floor, preventing frames from clustering at one instant of the sampling window.
    for (kind, first, second) in [
        (
            "draw",
            count_frames("draw", false),
            count_frames("draw", true),
        ),
        (
            "present",
            count_frames("present", false),
            count_frames("present", true),
        ),
    ] {
        if first < MIN_FRAME_SAMPLES_PER_HALF || second < MIN_FRAME_SAMPLES_PER_HALF {
            return Err(io::Error::other(format!(
                "采样窗前后两半{kind}帧不足：前半{first}，后半{second}，每半下限{MIN_FRAME_SAMPLES_PER_HALF}"
            ))
            .into());
        }
    }
    fs::write(
        options.output.join("raw-frames.json"),
        serde_json::to_vec_pretty(&raw)?,
    )?;
    fs::write(
        options.output.join("row-observations.json"),
        serde_json::to_vec_pretty(&observations)?,
    )?;
    // Close content and save the workspace in the same production exit transaction; do not send async tab close then exit immediately, creating a Busy race.
    window.update(cx, |_, _, app| {
        root.update(app, |root, cx| root.request_quit(QuitIntent::Exit, cx))
    })?;
    let deadline = Instant::now() + WAIT;
    loop {
        let quit = window.update(cx, |_, _, app| {
            root.read(app)
                .transfer_workspace_acceptance_quit_ready()
                .map_err(io::Error::other)
        })??;
        if quit {
            break;
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other("生产关闭超时").into());
        }
        cx.background_executor().timer(POLL).await;
    }
    Ok(
        json!({"schemaVersion":3,"processId":std::process::id(),"theme":options.theme,"mode":"private-desktop-native-list","totalRows":TOTAL_ROWS,"source":source,"minimumObservedSpan":minimum_observed_span,"fetchWindow":json!({"start":{"requests":fetch_start.fetch_requests,"successes":fetch_start.fetch_successes,"errors":fetch_start.fetch_errors},"end":{"requests":fetch_end.fetch_requests,"successes":fetch_end.fetch_successes,"errors":fetch_end.fetch_errors}}),"samplingStartedUnixMs":sampling_started_unix_ms,"samplingFinishedUnixMs":sampling_finished_unix_ms,"samplingElapsedMs":sampling_elapsed_ms,"continuousTargets":CONTINUOUS_TARGETS,"roundtripTargets":ROUNDTRIP_TARGETS.len(),"warmupTargets":warmup_targets,"warmupObservations":warmup_observations,"continuousStepRule":"index = baselineVisibleEnd + (baselineVisibleEnd - baselineVisibleStart)","roundtripSequence":ROUNDTRIP_TARGETS.to_vec(),"firstScreen":first,"metadata":metadata,"frameMetrics":metrics,"rawFrames":"raw-frames.json","rowObservations":"row-observations.json","observationMeaning":"Each target row was constructed by the production native renderer inside a visible range that changed after the scroll request; OS window visibility was sampled once at sampling start and list.visible is renderer content visibility, not OS window visibility; this is not a frame count, system compositing proof, physical display timing, or input-to-display latency.","inputMode":INPUT_MODE,"physicalInputTested":false,"rendererBackend":"unknown; hardware inventory is recorded separately"}),
    )
}

/// Observations store pre-request range, post-request range, and raw entity snapshot side by side; frame rate or physical display latency is not derived from samples.
fn observation(
    phase: &str,
    step: usize,
    index: usize,
    baseline: VisibleRange,
    visible: VisibleRange,
    requested: Instant,
    origin: Instant,
    snapshot: &Value,
) -> Value {
    json!({
        "phase": phase,
        "step": step,
        "index": index,
        "baselineVisibleStart": baseline.start,
        "baselineVisibleEnd": baseline.end,
        "visibleStart": visible.start,
        "visibleEnd": visible.end,
        "requestedNs": ns(requested.saturating_duration_since(origin)),
        "observedNs": ns(Instant::now().saturating_duration_since(origin)),
        "inputMode": INPUT_MODE,
        "list": snapshot["list"].clone()
    })
}

/// Warmup also leaves replayable pre/post-request ranges; only actually observing the target row keeps warmup from being a verbal report claim.
fn warmup_observation(
    step: usize,
    index: usize,
    baseline: VisibleRange,
    visible: VisibleRange,
    snapshot: &Value,
) -> Value {
    json!({
        "phase": "warmup",
        "step": step,
        "index": index,
        "baselineVisibleStart": baseline.start,
        "baselineVisibleEnd": baseline.end,
        "visibleStart": visible.start,
        "visibleEnd": visible.end,
        "inputMode": INPUT_MODE,
        "list": snapshot["list"].clone()
    })
}

/// The pre-request range must equal the previously observed range; discontinuity means unrecorded scrolling in between and the evidence chain cannot replay.
fn require_contiguous_baseline(
    baseline: VisibleRange,
    previous_visible: VisibleRange,
) -> Result<(), io::Error> {
    if baseline != previous_visible {
        return Err(io::Error::other(format!(
            "请求前可视范围{}..{}与上一观测范围{}..{}不连续",
            baseline.start, baseline.end, previous_visible.start, previous_visible.end
        )));
    }
    Ok(())
}

/// The pre-request range must come from a ready list; not ready fails explicitly immediately and never defaults to an empty viewport to keep sampling.
fn current_range(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    tab: &TabId,
) -> Result<VisibleRange, Box<dyn Error>> {
    Ok(current_evidence(cx, root, window, tab)?.range)
}

/// Read the current ready evidence for the same tab; sampling window start/end and pre-request range share this path,
/// avoiding separate parsing causing count or instance binding drift.
fn current_evidence(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    tab: &TabId,
) -> Result<ListEvidence, Box<dyn Error>> {
    let snapshot = window.update(cx, |_, _, app| {
        root.update(app, |root, cx| {
            root.plugin_list_performance_snapshot_for_tab(tab, cx)
        })
    })?;
    inspect_source(&snapshot, tab)?;
    match inspect_list(&snapshot)? {
        ListSnapshot::Ready(evidence) => {
            if evidence.total != TOTAL_ROWS {
                return Err(io::Error::other(format!(
                    "列表总行数{}与验收目标{TOTAL_ROWS}不符",
                    evidence.total
                ))
                .into());
            }
            Ok(evidence)
        }
        ListSnapshot::Waiting => {
            Err(io::Error::other(format!("列表在滚动请求前未就绪：{snapshot}")).into())
        }
    }
}

/// Workspace and settings readiness are only open preconditions; list content is still verified frame by frame by wait_target and cannot substitute.
async fn wait_workspace(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + WAIT;
    loop {
        let isolation = isolation_evidence()?;
        if isolation["isolationProven"] != true {
            return Err(io::Error::other("原生列表验收不在独立桌面").into());
        }
        let snapshot = window.update(cx, |_, _, app| {
            root.update(app, |root, cx| root.plugin_list_performance_snapshot(cx))
        })?;
        if snapshot["workspaceReady"] == true && snapshot["settingsReady"] == true {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!("等待工作区或设置就绪超时：{snapshot}")).into());
        }
        cx.background_executor().timer(POLL).await;
    }
}

/// Complete only when the target is outside the pre-request range, falls in the new post-request range, and maps to a real constructed business key;
/// old frames keep waiting, empty actions eventually time out, and type errors fail closed immediately at snapshot parse.
async fn wait_target(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    tab: &TabId,
    target: usize,
    baseline: Option<VisibleRange>,
    expected: Option<&ExpectedInstance>,
) -> Result<(Value, ListEvidence), Box<dyn Error>> {
    let deadline = Instant::now() + WAIT;
    loop {
        let isolation = isolation_evidence()?;
        if isolation["isolationProven"] != true {
            return Err(io::Error::other("原生列表验收不在独立桌面").into());
        }
        let snapshot = window.update(cx, |_, _, app| {
            root.update(app, |root, cx| {
                root.plugin_list_performance_snapshot_for_tab(tab, cx)
            })
        })?;
        // Source binding precedes list parsing: fail immediately if the active tab switches away or the content provider mismatches,
        // rather than waiting for timeout and treating "cannot sample target row" as the sole diagnostic.
        inspect_source(&snapshot, tab)?;
        match inspect_list(&snapshot)? {
            ListSnapshot::Waiting => {}
            ListSnapshot::Ready(evidence) => {
                if evidence.total != TOTAL_ROWS {
                    return Err(io::Error::other(format!(
                        "列表总行数{}与验收目标{TOTAL_ROWS}不符",
                        evidence.total
                    ))
                    .into());
                }
                if let Some(expected) = expected
                    && !same_instance(expected, &evidence)
                {
                    return Err(io::Error::other(format!(
                        "列表实例或代次发生变化：期望{}@{}，实际{}@{}",
                        expected.instance,
                        expected.generation,
                        evidence.instance,
                        evidence.generation
                    ))
                    .into());
                }
                let ready = evidence.window_visible
                    && (match baseline {
                        Some(baseline) => target_observed(&evidence, target, baseline),
                        None => {
                            evidence.range.contains(target)
                                && evidence.rows.iter().any(|(index, key)| {
                                    *index == target && key == &format!("record-{target}")
                                })
                        }
                    });
                if ready {
                    return Ok((snapshot, evidence));
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "等待目标业务行{target}在请求后新可视范围内构造超时：{snapshot}"
            ))
            .into());
        }
        cx.background_executor().timer(POLL).await;
    }
}

/// All scrolling goes through the production acceptance entry; errors return with original types, never disguising an invalid index as an empty scroll.
fn request_scroll(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    index: usize,
) -> Result<(), Box<dyn Error>> {
    window.update(cx, |_, _, app| {
        root.update(app, |root, cx| {
            root.plugin_list_performance_scroll(index, cx)
        })
    })??;
    Ok(())
}

/// Continuous step size uses the actual visible span: the target is at least one full page ahead of the current range, failing explicitly when a huge viewport cannot advance.
fn continuous_target(
    baseline: VisibleRange,
    previous_target: Option<usize>,
    total: usize,
) -> Result<usize, io::Error> {
    let span = baseline
        .end
        .checked_sub(baseline.start)
        .filter(|span| *span > 0)
        .ok_or_else(|| io::Error::other("连续递进需要非空可视范围"))?;
    let target = baseline
        .end
        .checked_add(span)
        .ok_or_else(|| io::Error::other("连续递进目标索引溢出"))?;
    if target >= total {
        return Err(io::Error::other(format!(
            "连续递进目标{target}超出{total}行上限；当前可视跨度{span}行，无法产生可验证的下一页目标"
        )));
    }
    if previous_target.is_some_and(|previous| target <= previous) {
        return Err(io::Error::other(format!(
            "连续递进目标{target}未超过上一目标{previous_target:?}"
        )));
    }
    Ok(target)
}

/// Reject already-visible or out-of-bounds targets before requesting, avoiding treating in-place scroll or invalid index as real movement.
fn validate_request_target(
    baseline: VisibleRange,
    target: usize,
    total: usize,
) -> Result<(), io::Error> {
    if target >= total {
        return Err(io::Error::other(format!("目标{target}超出{total}行列表")));
    }
    if baseline.contains(target) {
        return Err(io::Error::other(format!(
            "目标{target}已在请求前可视范围{}..{}内，无法证明真实位移",
            baseline.start, baseline.end
        )));
    }
    Ok(())
}

/// Require new range, target containment, and a real business key together; missing any one cannot prove the target row was constructed.
fn target_observed(evidence: &ListEvidence, target: usize, baseline: VisibleRange) -> bool {
    let expected_key = format!("record-{target}");
    evidence.range != baseline
        && !baseline.contains(target)
        && evidence.range.contains(target)
        && evidence
            .rows
            .iter()
            .any(|(index, key)| *index == target && key == &expected_key)
}

/// Instance and generation must match exactly; comparing only one mistakes a rebuilt plugin's new instance for the same sampling round.
fn same_instance(expected: &ExpectedInstance, evidence: &ListEvidence) -> bool {
    expected.instance == evidence.instance && expected.generation == evidence.generation
}

/// Continuous phase ranges must stay forward with a stable span: start must not return to or before the pre-request range,
/// render oversampling two rows before the target is allowed; a span below half the reasonable viewport floor or a difference over two rows fails.
fn validate_continuous_forward(
    baseline: VisibleRange,
    _target: usize,
    visible: VisibleRange,
    minimum_span: usize,
) -> Result<(), io::Error> {
    if visible.start < baseline.end {
        return Err(io::Error::other(format!(
            "连续观测范围{}..{}未越过请求前范围{}..{}，属于回退而非前向",
            visible.start, visible.end, baseline.start, baseline.end
        )));
    }
    // Virtual lists normally place the target some distance past the new viewport start; proximity to start is not a forward criterion.
    validate_observed_span(visible, minimum_span)?;
    let baseline_span = baseline.end.saturating_sub(baseline.start);
    let visible_span = visible.end.saturating_sub(visible.start);
    if baseline_span.abs_diff(visible_span) > CONTINUOUS_RANGE_TOLERANCE {
        return Err(io::Error::other(format!(
            "连续观测跨度{visible_span}与请求前跨度{baseline_span}相差超过{CONTINUOUS_RANGE_TOLERANCE}行"
        )));
    }
    Ok(())
}

/// Estimate visible rows as viewport height divided by 2.5 line heights, take half as the reasonable observation span floor,
/// then take the max with the eight-row absolute floor so a two-row range is not treated as a full page.
fn minimum_observed_span(metadata: &Value) -> Result<usize, io::Error> {
    let height = metadata
        .get("viewport")
        .and_then(|viewport| viewport.get(1))
        .and_then(Value::as_f64)
        .filter(|height| height.is_finite() && *height > 0.0)
        .ok_or_else(|| io::Error::other("列表视口高度无效"))?;
    let font_size = metadata
        .get("fontSize")
        .and_then(Value::as_f64)
        .filter(|font| font.is_finite() && *font > 0.0)
        .ok_or_else(|| io::Error::other("列表字体大小无效"))?;
    let ideal_rows = (height / (font_size * 2.5)).floor().clamp(0.0, 1_000_000.0) as usize;
    let half = ideal_rows / 2;
    Ok(MIN_OBSERVED_SPAN.max(half))
}

/// A single observation span must not fall below this round's viewport floor; continuous and round-trip phases share the same check.
fn validate_observed_span(visible: VisibleRange, minimum_span: usize) -> Result<(), io::Error> {
    let span = visible.end.saturating_sub(visible.start);
    if span < minimum_span {
        return Err(io::Error::other(format!(
            "观测跨度{span}小于本轮视口合理下限{minimum_span}行"
        )));
    }
    Ok(())
}

/// Source snapshots precede list parsing: active tab, content registry, and renderer identity jointly bind the same external plugin;
/// host fixtures or other plugin lists cannot enter the evidence chain even with the same shape. Return None while the list is absent,
/// leaving it to existing wait logic rather than misreporting not-ready as source forgery.
fn inspect_source(snapshot: &Value, expected_tab: &TabId) -> Result<Option<Value>, io::Error> {
    if let Some(error) = snapshot.get("bindingError").and_then(Value::as_str) {
        return Err(io::Error::other(format!("列表标签来源绑定失败：{error}")));
    }
    let content = snapshot
        .get("content")
        .filter(|value| value.is_object())
        .ok_or_else(|| io::Error::other("列表快照缺少content来源对象"))?;
    let tab = required_str(content, "tabId", "列表来源")?;
    if tab != expected_tab.as_str() {
        return Err(io::Error::other(format!(
            "列表快照标签{tab}与本轮打开标签{}不符",
            expected_tab.as_str()
        )));
    }
    let active_tab = required_str(content, "activeTabId", "列表来源")?;
    if active_tab != expected_tab.as_str() {
        return Err(io::Error::other(format!(
            "活动标签{active_tab}不是本轮外部内容标签{}",
            expected_tab.as_str()
        )));
    }
    if !required_bool(content, "activeBinding", "列表来源")? {
        return Err(io::Error::other("活动内容作用域未绑定本轮外部内容标签"));
    }
    let content_id = required_str(content, "id", "列表来源")?;
    if content_id == HOST_LIST_CONTENT_ID {
        return Err(io::Error::other("宿主列表fixture不能作为外部插件列表来源"));
    }
    if content_id != LIST_CONTENT_ID {
        return Err(io::Error::other(format!(
            "列表内容{content_id}不是外部插件列表{LIST_CONTENT_ID}"
        )));
    }
    let provider = required_str(content, "provider", "列表来源")?;
    if provider == HOST_LIST_PLUGIN_ID {
        return Err(io::Error::other("宿主列表fixture不能作为外部插件来源"));
    }
    if provider != LIST_PLUGIN_ID {
        return Err(io::Error::other(format!(
            "列表提供方{provider}不是外部插件{LIST_PLUGIN_ID}"
        )));
    }
    let Some(list) = snapshot.get("list") else {
        return Ok(None);
    };
    if list.is_null() {
        return Ok(None);
    }
    if !list.is_object() {
        return Err(io::Error::other("列表快照list字段不是JSON对象"));
    }
    let plugin = required_str(list, "plugin", "列表快照")?;
    let view = required_str(list, "view", "列表快照")?;
    let runtime = required_str(list, "runtime", "列表快照")?;
    if plugin != LIST_PLUGIN_ID || plugin != provider {
        return Err(io::Error::other(format!(
            "列表renderer插件{plugin}与内容提供方{provider}或目标插件{LIST_PLUGIN_ID}不符"
        )));
    }
    if view != LIST_VIEW {
        return Err(io::Error::other(format!(
            "列表renderer视图{view}不是目标视图{LIST_VIEW}"
        )));
    }
    if runtime != LIST_RUNTIME {
        return Err(io::Error::other(format!(
            "列表renderer运行时{runtime}不是外部 Sidecar 运行时{LIST_RUNTIME}"
        )));
    }
    if !required_bool(list, "external", "列表快照")?
        || !required_bool(content, "externalPlugin", "列表来源")?
    {
        return Err(io::Error::other("列表来源未证明来自外部插件"));
    }
    Ok(Some(json!({
        "tabId": tab,
        "activeTabId": active_tab,
        "contentId": content_id,
        "plugin": plugin,
        "view": view,
        "runtime": runtime,
        "externalPlugin": true,
        "activeBindingVerified": true,
    })))
}

/// Snapshots parse field by field with strong types; missing fields mean not ready, while type errors fail closed immediately.
fn inspect_list(snapshot: &Value) -> Result<ListSnapshot, io::Error> {
    let Some(list) = snapshot.get("list") else {
        return Ok(ListSnapshot::Waiting);
    };
    if list.is_null() {
        return Ok(ListSnapshot::Waiting);
    }
    if !list.is_object() {
        return Err(io::Error::other("列表快照list字段不是JSON对象"));
    }
    let status = required_str(list, "status", "列表快照")?;
    // The renderer outputs Failed("reason") in Debug format; recognize by prefix and carry the reason into the error,
    // otherwise real failures are misreported as unknown state and diagnostics are lost.
    if status.starts_with("Failed") {
        return Err(io::Error::other(format!(
            "列表renderer进入失败状态：{status}"
        )));
    }
    match status {
        "Ready" => {}
        "Opening" | "Recovering" => return Ok(ListSnapshot::Waiting),
        other => return Err(io::Error::other(format!("未知列表renderer状态：{other}"))),
    }
    // Ready only describes the open flow; show/hide notifications or other async errors may still remain on the entity,
    // and any error must fail with its original text instead of continuing to treat the list as a success sample.
    if let Some(error) = list.get("error").filter(|value| !value.is_null()) {
        let message = error
            .as_str()
            .filter(|text| !text.is_empty())
            .ok_or_else(|| io::Error::other("列表renderer错误字段类型无效"))?;
        return Err(io::Error::other(format!("列表renderer错误：{message}")));
    }
    let instance = required_str(list, "instance", "列表快照")?.to_owned();
    let generation = required_u64(list, "generation", "列表快照")?;
    let window_visible = required_bool(list, "visible", "列表快照")?;
    let Some(collection) = list.get("collection") else {
        return Ok(ListSnapshot::Waiting);
    };
    if collection.is_null() {
        return Ok(ListSnapshot::Waiting);
    }
    if !collection.is_object() {
        return Err(io::Error::other("列表collection字段不是JSON对象"));
    }
    // Pagination errors must enter the snapshot gate; keep the original string, and missing or non-string/non-null types fail closed.
    let Some(collection_error) = collection.get("error") else {
        return Err(io::Error::other("列表集合error字段缺失"));
    };
    if !collection_error.is_null() {
        let message = collection_error
            .as_str()
            .filter(|text| !text.is_empty())
            .ok_or_else(|| io::Error::other("列表集合error字段类型无效"))?;
        return Err(io::Error::other(format!("列表集合分页错误：{message}")));
    }
    let total = usize::try_from(required_u64(collection, "total", "列表集合")?)
        .map_err(|_| io::Error::other("列表总行数超出平台范围"))?;
    let fetch_requests = required_u64(collection, "fetch_requests", "列表集合")?;
    let fetch_successes = required_u64(collection, "fetch_successes", "列表集合")?;
    let fetch_errors = required_u64(collection, "fetch_errors", "列表集合")?;
    // A success page clears visible error text but not the cumulative error count; any failure must keep diagnostics and stop sampling.
    if fetch_errors > 0 {
        return Err(io::Error::other(format!(
            "列表集合累计{fetch_errors}次分页错误"
        )));
    }
    if fetch_successes > fetch_requests {
        return Err(io::Error::other(format!(
            "列表集合成功{fetch_successes}次多于请求{fetch_requests}次"
        )));
    }
    let start = usize::try_from(required_u64(collection, "visible_start", "列表集合")?)
        .map_err(|_| io::Error::other("可视起始索引超出平台范围"))?;
    let end = usize::try_from(required_u64(collection, "visible_end", "列表集合")?)
        .map_err(|_| io::Error::other("可视结束索引超出平台范围"))?;
    let rows = collection
        .get("visible_rows")
        .and_then(Value::as_array)
        .ok_or_else(|| io::Error::other("列表集合visible_rows缺失或类型错误"))?;
    let mut rendered = Vec::with_capacity(rows.len());
    for row in rows {
        if !row.is_object() {
            return Err(io::Error::other("可视行业务键不是JSON对象"));
        }
        let index = usize::try_from(required_u64(row, "index", "可视行")?)
            .map_err(|_| io::Error::other("可视行索引超出平台范围"))?;
        let key = required_str(row, "key", "可视行")?.to_owned();
        rendered.push((index, key));
    }
    // When the first screen becomes Ready before pagination returns, the collection is still the placeholder shape total=0, 0..40;
    // that is not an error and cannot be target evidence; keep waiting for the real total and first batch of business rows.
    if total == 0 && rendered.is_empty() {
        return Ok(ListSnapshot::Waiting);
    }
    if total == 0 {
        return Err(io::Error::other("列表总行数为零却已构造可视业务行"));
    }
    if start >= end {
        return Ok(ListSnapshot::Waiting);
    }
    if end > total {
        return Err(io::Error::other(format!(
            "可视范围{start}..{end}超出列表总行数{total}"
        )));
    }
    Ok(ListSnapshot::Ready(ListEvidence {
        instance,
        generation,
        window_visible,
        total,
        range: VisibleRange { start, end },
        rows: rendered,
        fetch_requests,
        fetch_successes,
        fetch_errors,
    }))
}

/// Missing or mistyped fields return errors; the PowerShell side gets a nonzero exit and stderr, not silent zeros.
fn required_u64(value: &Value, key: &str, context: &str) -> Result<u64, io::Error> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| io::Error::other(format!("{context}字段{key}缺失或类型错误")))
}

/// Accept only non-empty strings; empty instances or business keys cannot serve as identity evidence.
fn required_str<'a>(value: &'a Value, key: &str, context: &str) -> Result<&'a str, io::Error> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| io::Error::other(format!("{context}字段{key}缺失或类型错误")))
}

/// Boolean fields must stay JSON booleans; the string "true" cannot impersonate visible state.
fn required_bool(value: &Value, key: &str, context: &str) -> Result<bool, io::Error> {
    value
        .get(key)
        .and_then(Value::as_bool)
        .ok_or_else(|| io::Error::other(format!("{context}字段{key}缺失或类型错误")))
}

/// Read the system wall clock once at each end of the sampling window, only cross-checked against monotonic clock length; not used to derive physical display time.
fn unix_ms() -> Result<u64, io::Error> {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| io::Error::other(format!("系统时钟早于Unix纪元：{error}")))?
        .as_millis();
    u64::try_from(millis).map_err(|_| io::Error::other("Unix毫秒超出u64"))
}

/// Raw events keep only the current window, timestamps use the same monotonic clock origin, and are not mapped to physical display time.
fn drain_frames(
    collector: &mut FrameTimingCollector,
    window_id: gpui_kit::WindowId,
    origin: Instant,
    raw: &mut Vec<Value>,
) {
    for event in collector.collect_unseen() {
        match event {
            FrameEvent::Draw(timing) if timing.window_id==window_id => raw.push(json!({"kind":"draw","startNs":ns(timing.draw_start.saturating_duration_since(origin)),"endNs":ns(timing.draw_end.saturating_duration_since(origin)),"durationNs":ns(timing.draw_duration()),"dirtyAtNs":timing.dirty_at.map(|at|ns(at.saturating_duration_since(origin))),"signalAtNs":timing.signal_at.map(|at|ns(at.saturating_duration_since(origin))),"invalidations":timing.invalidations,"refreshIntervalNs":timing.refresh_interval.map(ns),"requestLayoutNs":ns(timing.phases.request_layout),"prepaintNs":ns(timing.phases.prepaint),"paintNs":ns(timing.phases.paint)})),
            FrameEvent::Present(timing) if timing.window_id==window_id => raw.push(json!({"kind":"present","startNs":ns(timing.present_start.saturating_duration_since(origin)),"endNs":ns(timing.present_end.saturating_duration_since(origin)),"durationNs":ns(timing.present_duration()),"animationIntervalNs":timing.animation_interval.map(ns)})),
            _=>{}
        }
    }
}

/// Fixed units with explicit saturation, avoiding platform usize width changing the raw data format.
fn ns(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// Private desktop evidence comes from real Win32 thread ownership; other platforms do not fake a pass.
fn isolation_evidence() -> Result<Value, io::Error> {
    #[cfg(windows)]
    {
        serde_json::to_value(isolation::capture()?).map_err(io::Error::other)
    }
    #[cfg(not(windows))]
    {
        Err(io::Error::other("当前原生列表采样启动器只支持Windows"))
    }
}

#[cfg(test)]
#[path = "../support/plugin_list_performance_acceptance_unit.rs"]
mod tests;
