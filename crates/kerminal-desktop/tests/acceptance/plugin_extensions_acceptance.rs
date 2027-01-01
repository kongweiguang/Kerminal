//! Isolated native acceptance for the extension marketplace via real services, an HTTP catalog, and install confirmation UI.
//! @author kongweiguang

use crate::{
    bootstrap,
    composition::DesktopComposition,
    plugin_acceptance::{
        capture_frame, checked_isolation, click_selector, draw, viewport_evidence, wait_selector,
    },
    plugins::{arguments::PluginStartupOptions, startup::StartupPlugins},
    runtime::ApplicationRuntime,
};
use gpui::{Bounds, TitlebarOptions, WindowBounds, px, size};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, AsyncApp, Entity, Keystroke, WindowOptions,
    component::TitleBar,
};
use kerminal_application::preferences::ThemeMode;
use kerminal_ui::{AppServices, QuitIntent, RootView, RootViewEvent};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    error::Error,
    ffi::OsString,
    fmt, fs, io,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const TITLE: &str = "Kerminal Extensions Acceptance";
const WAIT: Duration = Duration::from_secs(45);
const POLL: Duration = Duration::from_millis(100);
const ACCEPTANCE_MODE: &str = "private-desktop-composition";
const FRAME_VALIDATION: &str = "png-structure-crc-and-dimensions";
// A fresh isolated root commits only these two; missing, duplicate, or extra pending entries mean install receipts cannot serve as evidence for this round.
const EXPECTED_PENDING: [&str; 2] = ["acme.market-two", "acme.file-search"];

#[derive(Clone)]
struct Options {
    output: PathBuf,
    package: PathBuf,
    theme: String,
    /// The launcher creates the sole private desktop for this round; reports and isolation snapshots must match it exactly, never guessed by prefix or empty value.
    desktop: String,
}

/// Trust override may only be used with a fresh isolated root; the actual install is still executed by the composition root's ExtensionsService.
pub(super) fn run() -> Result<(), Box<dyn Error>> {
    let options = options(std::env::args_os().skip(2))?;
    fs::create_dir(&options.output)?;
    let config = options.output.join("config");
    fs::create_dir(&config)?;
    // The acceptance root uses the current format; avoids a first-migration journal race for empty roots in an isolated environment.
    fs::write(
        config.join(".kerminal-format.toml"),
        b"data_format = 4
migration_contract = 5
",
    )?;
    // Acceptance requires only a directory URL: the catalog loads as JSON and no public key or signature file is needed.
    // After the source save scenario, also verify isolated config and runtime source with the same address; pin it here first.
    let expected_source = std::env::var("KERMINAL_PLUGIN_CATALOG_URL")
        .map_err(|_| io::Error::other("缺少一次性目录配置"))?;
    // SAFETY: The entry has not created a runtime or UI thread yet; only the candidate process's own data root is modified.
    unsafe {
        std::env::set_var("KERMINAL_CONFIG_ROOT", &config);
    }
    let candidate = kerminal_infrastructure::encode_lower_hex(&Sha256::digest(fs::read(
        std::env::current_exe()?,
    )?));
    let package =
        kerminal_infrastructure::encode_lower_hex(&Sha256::digest(fs::read(&options.package)?));
    let runtime = ApplicationRuntime::new()?;
    let primary =
        match crate::acquire_single_instance(&runtime, &crate::single_instance_id(&config)?)? {
            single_application::SingleApplication::PrimaryInstance(primary) => primary,
            _ => return Err(io::Error::other("验收根已有运行实例").into()),
        };
    let startup = Arc::new(StartupPlugins::load(
        &config,
        PluginStartupOptions {
            safe_mode: false,
            dev_plugin: None,
        },
    )?);
    let catalogs = startup.catalogs("zh-CN")?;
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
    // Match the formal entry: assemble real extension services and factories first, then clone window dependencies.
    let installation = runtime.block_on(composition.install_external_plugins(startup));
    let services = composition.app_services();
    let ui: Result<_, Box<dyn Error>> = match installation {
        Ok(()) => run_window(services.clone(), &options),
        Err(error) => Err(error.into()),
    };
    // Authoritative state must be read before closing the composition root; strict pending set checks happen in the same phase.
    let pending = match &services.extensions {
        Some(service) => runtime
            .block_on(service.overview())
            .map_err(|error| -> Box<dyn Error> { error.into() })
            .and_then(|overview| {
                validate_pending_install(&overview, &EXPECTED_PENDING)
                    .map_err(|error| -> Box<dyn Error> { error.into() })
            }),
        None => Err(io::Error::other("缺少正式扩展服务").into()),
    };
    // Final source-save verification must complete before closing the composition root: settings are read back from isolated disk,
    // runtime source is read from the formal extension service, and both must equal the fixture address injected by the launcher.
    // This only proves persisted value and runtime source agree, not treating UI internal read-back counts as evidence.
    let source_check = (|| -> Result<(String, String), Box<dyn Error>> {
        let runtime_url = services
            .extensions
            .as_ref()
            .map(|service| service.source_url())
            .ok_or_else(|| io::Error::other("缺少正式扩展服务"))?;
        let config_url = runtime
            .block_on(services.preferences.load_settings())
            .map_err(|error| -> Box<dyn Error> { error.into() })?
            .settings
            .plugin_catalog_url;
        validate_source_urls(&config_url, &runtime_url, &expected_source)?;
        Ok((config_url, runtime_url))
    })();
    let deadline = ui
        .as_ref()
        .map(|(_, deadline)| *deadline)
        .unwrap_or_else(|_| Instant::now() + Duration::from_secs(12));
    let shutdown = runtime
        .block_on(composition.shutdown_until(deadline.into()))
        .map_err(|error| -> Box<dyn Error> { error.into() });
    drop(primary);
    // ApplicationRuntime::shutdown returns nothing, so runtime drain before timeout cannot be observed; the report only states composition root resources.
    runtime.shutdown();
    // The ui success value also includes the production exit deadline; the deadline was used during shutdown, and the report only snapshots it.
    let ((mut report, _quit_deadline), pending_ids) =
        combine_acceptance_results(ui, shutdown, pending)?;
    // Config and runtime source verification for the source scenario is independent of the UI snapshot; if they disagree, the whole acceptance round fails,
    // rather than treating a page that looks fine as a closed save loop.
    let (config_url, runtime_url) = source_check?;
    report["source"]["configUrl"] = json!(config_url);
    report["source"]["runtimeUrl"] = json!(runtime_url);
    report["source"]["expectedUrl"] = json!(expected_source);
    report["source"]["configMatchesRuntime"] = json!(true);
    report["candidateSha256"] = json!(candidate);
    report["localPackageSha256"] = json!(package);
    report["pendingCountReadBack"] = json!(pending_ids.len());
    report["pendingPluginIds"] = json!(pending_ids);
    // Reachable only after actually receiving the production exit deadline and a UI success receipt.
    report["quitReceipt"] = json!(true);
    report["resourcesShutdownComplete"] = json!(true);
    report["runtimeShutdownObserved"] = json!(false);
    report["shutdownScope"] = json!("composition-resources-only");
    report["isolationScope"] = json!("candidate-win32-thread-snapshot");
    fs::write(
        options.output.join("report.json"),
        serde_json::to_vec_pretty(&report)?,
    )?;
    Ok(())
}

/// Missing or extra pending entries cannot pass; return only sorted authoritative identities so equal counts cannot hide replacement.
fn validate_pending_install(
    overview: &kerminal_application::extensions::ExtensionsOverview,
    expected: &[&str],
) -> Result<Vec<String>, io::Error> {
    let mut actual = overview
        .pending
        .keys()
        .map(|id| id.as_str().to_owned())
        .collect::<Vec<_>>();
    actual.sort_unstable();
    let mut expected = expected
        .iter()
        .map(|id| (*id).to_owned())
        .collect::<Vec<_>>();
    expected.sort_unstable();
    if actual != expected {
        return Err(io::Error::other(format!(
            "安装回执没有权威 pending 集合：expected={expected:?}, actual={actual:?}"
        )));
    }
    Ok(actual)
}

/// Final source-save consistency compares only config read-back, runtime source, and launcher-injected address.
///
/// If any of the three is empty or different, save, read-back, or switching did not close the loop; a separate function lets unit tests
/// cover missing, mismatched, and success paths without a real window.
/// @author kongweiguang
fn validate_source_urls(
    config_url: &str,
    runtime_url: &str,
    expected_url: &str,
) -> Result<(), io::Error> {
    if config_url.is_empty() || runtime_url.is_empty() || expected_url.is_empty() {
        return Err(io::Error::other("来源地址为空，无法证明保存闭环"));
    }
    if config_url != runtime_url || runtime_url != expected_url {
        return Err(io::Error::other(format!(
            "来源保存未形成闭环：config={config_url}, runtime={runtime_url}, expected={expected_url}"
        )));
    }
    Ok(())
}

#[derive(Debug)]
struct AcceptanceFailures {
    failures: Vec<Box<dyn Error>>,
}

impl fmt::Display for AcceptanceFailures {
    /// Expose UI, resource shutdown, and state read-back failures together so no phase masks the other real causes.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let messages = self
            .failures
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        write!(formatter, "扩展验收存在多项失败：{}", messages.join("；"))
    }
}

impl Error for AcceptanceFailures {
    /// The main error chain keeps the first failure; display text still lists all remaining failures.
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.failures.first().map(|error| error.as_ref())
    }
}

/// Resolve only after all three phases finish; UI failure must not skip keeping shutdown or authoritative state errors.
fn combine_acceptance_results<T>(
    ui: Result<T, Box<dyn Error>>,
    shutdown: Result<(), Box<dyn Error>>,
    pending: Result<Vec<String>, Box<dyn Error>>,
) -> Result<(T, Vec<String>), Box<dyn Error>> {
    let mut failures = Vec::new();
    let ui = match ui {
        Ok(value) => Some(value),
        Err(error) => {
            failures.push(error);
            None
        }
    };
    let shutdown = match shutdown {
        Ok(()) => Some(()),
        Err(error) => {
            failures.push(error);
            None
        }
    };
    let pending = match pending {
        Ok(value) => Some(value),
        Err(error) => {
            failures.push(error);
            None
        }
    };
    match (ui, shutdown, pending) {
        (Some(ui), Some(()), Some(pending)) => Ok((ui, pending)),
        _ => Err(Box::new(AcceptanceFailures { failures })),
    }
}

/// Output roots cannot be reused and the package path must exist; theme and option typos fail directly.
fn options(arguments: impl IntoIterator<Item = OsString>) -> Result<Options, io::Error> {
    let mut arguments = arguments.into_iter();
    let mut values = std::collections::BTreeMap::new();
    while let Some(key) = arguments.next() {
        let key = key
            .into_string()
            .map_err(|_| io::Error::other("选项编码无效"))?;
        if !["--output-dir", "--local-package", "--theme"].contains(&key.as_str()) {
            return Err(io::Error::other("未知扩展验收选项"));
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
            .ok_or_else(|| io::Error::other("缺少输出目录"))?,
    );
    let package = PathBuf::from(
        values
            .remove("--local-package")
            .ok_or_else(|| io::Error::other("缺少本地包"))?,
    )
    .canonicalize()?;
    let theme = values
        .remove("--theme")
        .map(|value| {
            value
                .into_string()
                .map_err(|_| io::Error::other("主题编码无效"))
        })
        .transpose()?
        .unwrap_or_else(|| "system".into());
    let desktop = private_desktop_name()?;
    if !output.is_absolute()
        || output.exists()
        || !package.is_file()
        || !["light", "dark", "system"].contains(&theme.as_str())
    {
        return Err(io::Error::other("扩展验收目录、包或主题无效"));
    }
    Ok(Options {
        output,
        package,
        theme,
        desktop,
    })
}

/// The launcher injects this round's desktop name; accept only the fixed prefix and 32 lowercase hex digits, rejecting missing names or aliases.
#[cfg(windows)]
fn private_desktop_name() -> Result<String, io::Error> {
    let name = std::env::var("KERMINAL_PLUGIN_EXTENSIONS_DESKTOP")
        .map_err(|_| io::Error::other("缺少本轮私有桌面身份"))?;
    let valid = name
        .strip_prefix("KerminalRail-settings-")
        .is_some_and(|suffix| {
            suffix.len() == 32
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        });
    if !valid {
        return Err(io::Error::other("本轮私有桌面身份无效"));
    }
    Ok(name)
}

/// Non-Windows provides no private desktop launcher; keep the compile path without inventing desktop evidence.
#[cfg(not(windows))]
fn private_desktop_name() -> Result<String, io::Error> {
    Ok(String::new())
}

/// Map the launcher theme string to a runtime theme.
///
/// Option parsing already rejected unknown values; map centrally here so initial page open and post-source-save reapply
/// share it, avoiding drift between the two branches that silently reverts the theme to default after a receipt.
/// @author kongweiguang
fn acceptance_theme(theme: &str) -> ThemeMode {
    match theme {
        "light" => ThemeMode::Light,
        "dark" => ThemeMode::Dark,
        _ => ThemeMode::System,
    }
}

/// Ordinary Root windows draw on the private desktop; exit uses the production QuitReady deadline as the sole success gate.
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
            let completed = outcome.clone();
            let closing = deadline.clone();
            let options = options.clone();
            let open_outcome = outcome.clone();
            let open_task = gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: gpui_kit::point(px(40.), px(40.)),
                        size: size(px(1200.), px(800.)),
                    })),
                    show: false,
                    focus: false,
                    titlebar: Some(TitlebarOptions {
                        title: Some(TITLE.into()),
                        ..TitleBar::title_bar_options()
                    }),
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
                        if result.is_err() {
                            let _ = capture_frame(cx, window, &options.output.join("failure.png"))
                                .await;
                        }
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
        .ok_or_else(|| io::Error::other("扩展验收没有回执"))?
        .map_err(io::Error::other)?;
    let deadline = retained_deadline
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take()
        .ok_or_else(|| io::Error::other("缺少生产退出回执"))?;
    Ok((report, deadline))
}

/// List selection uses keyboard focus and Enter; install uses real precheck, confirmation buttons, and authoritative state read-back.
async fn exercise(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    options: &Options,
) -> Result<Value, Box<dyn Error>> {
    let isolation = window.update(cx, |_, window, _| checked_isolation(window))??;
    // Win32 sampling within candidates must also hit the unique desktop specified by the launcher, not merely a generic prefix.
    #[cfg(windows)]
    validate_private_desktop(&isolation, &options.desktop)?;
    window.update(cx, |_, _, app| {
        root.update(app, |root, cx| {
            root.enable_right_rail_acceptance_activity(cx)
        })
    })?;
    wait(cx, root, window, "工作区", |value| {
        value["workspaceReady"] == true
    })
    .await?;
    #[cfg(windows)]
    crate::settings_acceptance::prepare_capture_surface_for_title(cx, window, 1200, 800, TITLE)
        .await?;
    window.update(cx, |_, window, app| {
        root.update(app, |root, cx| {
            root.set_right_rail_acceptance_theme(acceptance_theme(&options.theme), cx);
            root.extensions_acceptance_open(window, cx)
        })
    })??;
    let market = wait(cx, root, window, "JSON 目录", |value| {
        value["page"]["catalog_entries"] == 2
            && value["page"]["busy"] == false
            && value["page"]["offline"] == false
    })
    .await?;
    capture_frame(cx, window, &options.output.join("catalog.png")).await?;
    // Once the initial catalog is ready, really click the header source entry: runtime source is already overridden to the fixture address by the acceptance env,
    // while isolated settings are still empty; clicking save with the backfilled address unchanged makes the settings panel truly run
    // save -> load_settings read-back -> switch runtime source, instead of calling set_source_url directly.
    let source_url = std::env::var("KERMINAL_PLUGIN_CATALOG_URL")
        .map_err(|_| io::Error::other("缺少一次性目录配置"))?;
    let source_before = wait(cx, root, window, "来源入口就绪", |value| {
        value["page"]["source_url"].as_str() == Some(source_url.as_str())
            && value["page"]["source_dialog_open"] == false
            && value["page"]["source_saving"] == false
            && value["page"]
                .get("source_error")
                .is_some_and(Value::is_null)
    })
    .await?;
    // The header's marketplace source and file install are consolidated into the more menu; acceptance still uses real clicks and keyboard selection,
    // no longer relying on the removed standalone source button. The first selectable item after opening the menu is "Marketplace source...";
    // Down selects the first item and Enter confirms, matching the in-app keyboard path.
    wait_selector(cx, window, "extensions-more").await?;
    click_selector(cx, window, "extensions-more", false)?;
    wait_selector(cx, window, "popup-menu").await?;
    for key in ["down", "enter"] {
        window.update(cx, |_, window, app| {
            window.dispatch_keystroke(Keystroke::parse(key).map_err(io::Error::other)?, app);
            Ok::<_, io::Error>(())
        })??;
    }
    let source_dialog = wait(cx, root, window, "商店来源弹层", |value| {
        value["page"]["source_dialog_open"] == true
            && value["page"]["source_saving"] == false
            && value["page"]
                .get("source_error")
                .is_some_and(Value::is_null)
    })
    .await?;
    // The page sets source_dialog_open before the delayed open; wait for the real save button in the render tree
    // before screenshotting, avoiding treating an undrawn empty popup as evidence.
    wait_selector(cx, window, "extensions-source-save").await?;
    capture_frame(cx, window, &options.output.join("source-dialog.png")).await?;
    click_selector(cx, window, "extensions-source-save", false)?;
    let source_saved = wait(
        cx,
        root,
        window,
        "来源保存回读与目录重载",
        |value| {
            value["page"]["source_dialog_open"] == false
                && value["page"]["source_saving"] == false
                && value["page"]
                    .get("source_error")
                    .is_some_and(Value::is_null)
                && value["page"]["source_url"].as_str() == Some(source_url.as_str())
                && value["page"]["catalog_entries"] == 2
                && value["page"]["offline"] == false
                && value["page"]["busy"] == false
        },
    )
    .await?;
    // Source save triggers settings panel read-back and applies the persisted theme, overriding this round's in-memory acceptance theme;
    // reapply after the save loop is confirmed so later install, unified list, and narrow-window screenshots still match the chosen theme,
    // rather than mistaking default dark for light theme evidence.
    window.update(cx, |_, _, app| {
        root.update(app, |root, cx| {
            root.set_right_rail_acceptance_theme(acceptance_theme(&options.theme), cx)
        })
    })?;
    wait_selector(cx, window, "extension-row-acme.market-one").await?;
    // Rows do not steal focus; clicking the first row leaves focus in the list, then real key sequences cover Home/End/arrows.
    click_selector(cx, window, "extension-row-acme.market-one", false)?;
    for key in ["end", "home", "down"] {
        window.update(cx, |_, window, app| {
            window.dispatch_keystroke(Keystroke::parse(key).map_err(io::Error::other)?, app);
            Ok::<_, io::Error>(())
        })??;
    }
    let selection = wait(cx, root, window, "键盘选择第二条目录项", |value| {
        value["page"]["selected"] == "acme.market-two"
    })
    .await?;
    capture_frame(cx, window, &options.output.join("selection.png")).await?;
    wait_selector(cx, window, "extension-action-acme.market-two").await?;
    click_selector(cx, window, "extension-action-acme.market-two", false)?;
    let catalog_confirmation = wait(cx, root, window, "目录安装确认", |value| {
        value["page"]["confirmation_kind"] == "install"
            && value["page"]["confirmation_id"] == "acme.market-two"
    })
    .await?;
    capture_frame(cx, window, &options.output.join("catalog-permissions.png")).await?;
    wait_selector(cx, window, "extensions-confirm").await?;
    click_selector(cx, window, "extensions-confirm", false)?;
    let catalog_installed = wait(cx, root, window, "目录下载与提交", |value| {
        value["page"]["pending"] == 1
            && value["page"]["busy"] == false
            && value["page"]["confirmation_visible"] == false
            && value["page"]["pending_restart"] == true
    })
    .await?;
    window.update(cx, |_, _, app| {
        root.update(app, |root, cx| {
            root.extensions_acceptance_inspect_file(options.package.clone(), cx)
        })
    })??;
    let confirmation = wait(cx, root, window, "真实包权限确认", |value| {
        value["page"]["confirmation_visible"] == true
            && value["page"]["busy"] == false
            && value["page"]["confirmation_kind"] == "file"
            && value["page"]["confirmation_id"] == "acme.file-search"
            && value["page"]["confirmation_permissions"]
                .as_array()
                .is_some_and(|permissions| {
                    permissions
                        .iter()
                        .any(|permission| permission == "full-access")
                })
    })
    .await?;
    capture_frame(cx, window, &options.output.join("permissions.png")).await?;
    wait_selector(cx, window, "extensions-confirm").await?;
    click_selector(cx, window, "extensions-confirm", false)?;
    let installed = wait(cx, root, window, "已提交待重启安装", |value| {
        value["page"]["pending"] == 2
            && value["page"]["busy"] == false
            && value["page"]["confirmation_visible"] == false
            && value["page"]["pending_restart"] == true
    })
    .await?;
    capture_frame(cx, window, &options.output.join("pending-restart.png")).await?;
    // Five standard wide-window stages are already evidenced at 1200x800; then really resize the window to capture single-column list, row-click detail,
    // and Escape back to list. The back button renders only in narrow layout; only its presence proves
    // the page truly degraded to single column. 200% DPI requires switching system scaling, which the current private desktop session cannot reliably simulate,
    // so the report truthfully marks it uncovered.
    // Calling resize on a hidden window does not update the native draw surface; reuse the hidden-window gate from settings acceptance,
    // truly change size, deliver WM_PAINT, and wait for GPU target sync before reading page width.
    crate::settings_acceptance::prepare_capture_surface_for_title(cx, window, 700, 800, TITLE)
        .await?;
    // Wide-window keyboard selection sets back_to_list true, so the list shows first after resize; wait for measured width to drop before clicking.
    let narrow_list = wait(cx, root, window, "窄窗列表", |value| {
        value["page"]["back_to_list"] == true
            && value["page"]["pending"] == 2
            && builtin_collapsed(value) == Some(true)
            && value["page"]["content_width"]
                .as_f64()
                .is_some_and(|width| width < 700.0)
    })
    .await?;
    wait_selector(cx, window, "extension-row-acme.market-one").await?;
    capture_frame(cx, window, &options.output.join("narrow-list.png")).await?;
    click_selector(cx, window, "extension-row-acme.market-one", false)?;
    let narrow_detail = wait(cx, root, window, "窄窗行点击详情", |value| {
        value["page"]["back_to_list"] == false && value["page"]["selected"] == "acme.market-one"
    })
    .await?;
    wait_selector(cx, window, "extension-back-to-list").await?;
    capture_frame(cx, window, &options.output.join("narrow-detail.png")).await?;
    // Focus was handed to detail by the row click; real Escape must return to the list, not close the settings page.
    window.update(cx, |_, window, app| {
        window.dispatch_keystroke(Keystroke::parse("escape").map_err(io::Error::other)?, app);
        Ok::<_, io::Error>(())
    })??;
    let narrow_returned = wait(cx, root, window, "窄窗 Escape 返回列表", |value| {
        value["page"]["back_to_list"] == true
    })
    .await?;
    wait_selector(cx, window, "extension-row-acme.market-one").await?;
    capture_frame(cx, window, &options.output.join("narrow-list-returned.png")).await?;
    // The recovery script's agreed 1200x800; final viewport keeps the same size as the five standard stages.
    crate::settings_acceptance::prepare_capture_surface_for_title(cx, window, 1200, 800, TITLE)
        .await?;
    wait(cx, root, window, "恢复宽窗", |value| {
        value["page"]["back_to_list"] == true
            && value["page"]["pending"] == 2
            && builtin_collapsed(value) == Some(true)
            && value["page"]["content_width"]
                .as_f64()
                // The body width of a 1200 window is about 903 (navigation and padding take the rest),
                // so being clearly above the 700 narrow-window threshold proves two columns were restored.
                .is_some_and(|width| width > 800.0)
    })
    .await?;
    // The unified list has no installed tab: after install commit wait directly for the real group snapshot. The built-in group is collapsed by default,
    // pending-restart identities appear only in the pending group, and catalog groups deduplicate by stable identity; never substitute return state or
    // pending counts for grouping facts.
    let unified = wait(cx, root, window, "统一扩展列表", |value| {
        value["page"]["pending"] == 2
            && value["page"]["busy"] == false
            && value["page"]["confirmation_visible"] == false
            && value["page"]["pending_restart"] == true
            && value["page"]["back_to_list"] == true
            && builtin_collapsed(value) == Some(true)
            && group_count(value, "installed").is_none()
            && group_count(value, "pending") == Some(2)
            && group_count(value, "market") == Some(1)
            && value["page"]["update_candidates"] == 0
    })
    .await?;
    wait_selector(cx, window, "extensions-group-builtin").await?;
    for selector in [
        "extension-row-acme.market-two",
        "extension-row-acme.file-search",
        "extension-row-acme.market-one",
    ] {
        wait_selector(cx, window, selector).await?;
    }
    capture_frame(cx, window, &options.output.join("unified-list.png")).await?;
    // The built-in group header itself is the real expand/collapse entry; collapsed in the snapshot comes from the same source as rendering,
    // and expanding must also reveal real built-in rows, avoiding changing only the header arrow.
    click_selector(cx, window, "extensions-group-builtin", false)?;
    let builtin_expanded = wait(cx, root, window, "内置组展开", |value| {
        builtin_collapsed(value) == Some(false)
            && group_count(value, "builtin").is_some()
            && value["page"]["pending"] == 2
    })
    .await?;
    wait_selector(cx, window, "extension-row-builtin-kerminal.core").await?;
    capture_frame(cx, window, &options.output.join("builtin-expanded.png")).await?;
    click_selector(cx, window, "extensions-group-builtin", false)?;
    let builtin_collapsed_again = wait(cx, root, window, "内置组收起", |value| {
        builtin_collapsed(value) == Some(true) && value["page"]["pending"] == 2
    })
    .await?;
    capture_frame(cx, window, &options.output.join("builtin-collapsed.png")).await?;
    let (viewport, scale) =
        window.update(cx, |_, window, _| viewport_evidence(window, [1200, 800]))??;
    // The current fixture has no installed external records or updatable versions; the report records only the real candidate count,
    // and batch confirm/execute did not occur in this round's native flow, so batch update cannot be claimed passed.
    let installed_group_observed = group_count(&unified, "installed").is_some();
    let update_candidates = unified["page"]["update_candidates"]
        .as_u64()
        .ok_or_else(|| io::Error::other("统一列表缺少批量更新候选数"))?;
    window.update(cx, |_, _, app| {
        root.update(app, |root, cx| root.request_quit(QuitIntent::Exit, cx))
    })?;
    wait(cx, root, window, "生产退出", |value| {
        value["quitReady"] == true
    })
    .await?;
    Ok(
        json!({"schemaVersion":1,"mode":ACCEPTANCE_MODE,"processId":std::process::id(),"theme":options.theme,"desktopName":options.desktop,"nativeIsolation":isolation,"viewport":viewport,"scaleFactor":scale,"frameEvidence":frame_evidence(),"market":market,"source":{"entry":"real header button opens the window dialog; unchanged backfilled fixture URL is saved through the settings CAS and load_settings read-back","before":source_before,"dialog":source_dialog,"saved":source_saved,"screenshot":"source-dialog.png","networkLog":"fixture catalog JSON only; no minisig request"},"selection":selection,"catalogConfirmation":catalog_confirmation,"catalogInstalled":catalog_installed,"confirmation":confirmation,"installed":installed,"unifiedList":{"collapsed":unified,"expanded":builtin_expanded,"collapsedAgain":builtin_collapsed_again,"screenshots":["unified-list.png","builtin-expanded.png","builtin-collapsed.png"],"entry":"real unified list; builtin group header click toggles expansion","installedGroupObserved":installed_group_observed,"updateCandidates":update_candidates,"batchUpdateNativeCovered":false,"batchUpdateNotCoveredReason":"fixture has no installed updatable records; update-all was not exercised"},"narrow":{"viewport":[700,800],"list":narrow_list,"detail":narrow_detail,"returned":narrow_returned,"screenshots":["narrow-list.png","narrow-detail.png","narrow-list-returned.png"],"dpi200PercentTested":false},"inputMode":"synthetic GPUI pointer dispatch to focus the extension list plus real Home/End/arrow keystrokes; production file-picker result entry","nativeImeTested":false,"dpiSwitchTested":false,"sleepResumeTested":false}),
    )
}

/// The acceptance thread's desktop, process, and input desktop must all match this round's identity; any missing or mistyped field cannot continue.
#[cfg(windows)]
fn validate_private_desktop(isolation: &Value, expected: &str) -> Result<(), io::Error> {
    let process_id = isolation.get("processId").and_then(Value::as_u64);
    let ui_thread_id = isolation.get("uiThreadId").and_then(Value::as_u64);
    let desktop = isolation
        .get("uiThreadDesktopName")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let input = isolation
        .get("inputDesktopName")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if isolation.get("platformSupported").and_then(Value::as_bool) != Some(true)
        || isolation.get("isolationProven").and_then(Value::as_bool) != Some(true)
        || process_id != Some(u64::from(std::process::id()))
        || ui_thread_id.is_none_or(|id| id == 0)
        || desktop != expected
        || input.trim().is_empty()
        || expected.eq_ignore_ascii_case(input.trim())
    {
        return Err(io::Error::other(format!(
            "扩展验收未证明本轮私有桌面隔离：{isolation}"
        )));
    }
    Ok(())
}

/// Group counts in the unified list read directly from the page snapshot; missing or mistyped returns None so the wait runs to timeout and prints the real snapshot.
fn group_count(snapshot: &Value, kind: &str) -> Option<u64> {
    snapshot["page"]["groups"]
        .as_array()?
        .iter()
        .find(|group| group["kind"].as_str() == Some(kind))?
        .get("count")?
        .as_u64()
}

/// Built-in group collapse facts come from the same snapshot as rendering; never infer from returned list or pending-restart counts.
fn builtin_collapsed(snapshot: &Value) -> Option<bool> {
    snapshot["page"]["groups"]
        .as_array()?
        .iter()
        .find(|group| group["kind"].as_str() == Some("builtin"))?
        .get("collapsed")?
        .as_bool()
}

/// Screenshots only prove image structure, CRC, and size; without same-frame pixel checks do not claim theme or system composition was observed.
fn frame_evidence() -> Value {
    json!({
        "source": "gpui-render-to-image",
        "validation": FRAME_VALIDATION,
        "featurePixelsChecked": false,
        "systemComposition": "not-observed",
    })
}

/// Snapshots read only the formal page; all waits advance drawing and continuously verify private desktop identity.
async fn wait(
    cx: &mut AsyncApp,
    root: &Entity<RootView>,
    window: AnyWindowHandle,
    stage: &str,
    predicate: impl Fn(&Value) -> bool,
) -> Result<Value, Box<dyn Error>> {
    let deadline = Instant::now() + WAIT;
    loop {
        let snapshot = window.update(cx, |_, window, app| {
            checked_isolation(window)?;
            draw(window, app);
            root.update(app, |root, cx| {
                let mut value = root.plugin_acceptance_snapshot(cx);
                value["page"] = serde_json::to_value(root.extensions_acceptance_snapshot(cx))
                    .map_err(io::Error::other)?;
                value["quitReady"] = json!(
                    root.transfer_workspace_acceptance_quit_ready()
                        .map_err(io::Error::other)?
                );
                Ok::<_, Box<dyn Error>>(value)
            })
        })??;
        if predicate(&snapshot) {
            return Ok(snapshot);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!("等待{stage}超时：{snapshot}")).into());
        }
        cx.background_executor().timer(POLL).await;
    }
}

#[cfg(test)]
#[path = "../support/plugin_extensions_acceptance_unit.rs"]
mod tests;
