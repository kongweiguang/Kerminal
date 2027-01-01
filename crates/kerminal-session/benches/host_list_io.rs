//! Repeatable file I/O benchmark for host list reads.
//!
//! Sidebar host navigation reads the host directory in a serial chain: remote, extension and local lists share the same config root,
//! and may keep reading groups and profiles afterwards. Here host files of a fixed size are synthesized in an isolated temporary root,
//! excluding initialization, directory creation and file write time, so only repository and use-case layer list reads are measured.
//!
//! Run directly with `harness = false` and build with the dev profile, so results stay at the same optimization level as existing debug
//! test binaries; release/bench profile numbers cannot be compared directly with the baseline.
//!
//! How to run (manual only):
//! `cargo bench -p kerminal-session --bench host_list_io --profile dev`
//!
//! @author kongweiguang

use std::{
    fs,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use kerminal_application::connections::management::{
    HostManagementRepository, HostManagementService,
};
use kerminal_application::preferences::{ProfileRepository, SettingsRepository};
use kerminal_session::connections::management::HostConfigurationRepository;
use kerminal_storage::{
    configuration::ConfigurationStore, configuration_changes::ConfigurationChangeWatcher,
};
use tempfile::tempdir;

/// Benchmark iteration count; samples are kept after warmup so first-time file caching and runtime startup are excluded.
const ITERATIONS: usize = 5;

/// Synthesize schema v3 SSH hosts accepted by the production validator, so the benchmark does not only measure invalid-file parsing.
fn host_source(id: &str, index: usize) -> String {
    format!(
        "schema_version = 3\n\
         protocol = \"ssh\"\n\
         id = \"{id}\"\n\
         name = \"Synthetic host {index}\"\n\
         host = \"198.51.100.1\"\n\
         port = 22\n\
         username = \"bench\"\n\
         auth_type = \"agent\"\n\
         sort_order = {index}\n\
         created_at = \"1\"\n\
         updated_at = \"1\"\n"
    )
}

/// Write valid host documents directly to simulate an existing data directory; warmup reads once so the file system cache is accounted for.
fn seed_hosts(root: &Path, count: usize) {
    let directory = root.join("hosts");
    fs::create_dir_all(&directory).expect("创建基准主机目录");
    for index in 0..count {
        let id = format!("bench-host-{index:04}");
        fs::write(
            directory.join(format!("{id}.toml")),
            host_source(&id, index),
        )
        .expect("写入基准主机");
    }
}

/// Record wall-clock time per operation; returns all samples for reporting minimum and median.
fn timed(samples: &mut Vec<Duration>, started: Instant) {
    samples.push(started.elapsed());
}

/// Time the current remote host list alone, so samples can be compared with the same public entry point of older versions.
async fn measure_remote(
    repository: &HostConfigurationRepository,
    expected: usize,
    iterations: usize,
) -> Vec<Duration> {
    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let started = Instant::now();
        let hosts = repository.list_hosts().await.expect("读取远程主机列表");
        assert_eq!(hosts.len(), expected, "远程列表条数必须保持完整");
        timed(&mut samples, started);
    }
    samples
}

/// Read the local host list on each pass; synthesized data is all SSH, so the correct result is empty but must not error.
async fn measure_local(
    repository: &HostConfigurationRepository,
    iterations: usize,
) -> Vec<Duration> {
    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let started = Instant::now();
        let hosts = repository
            .list_local_hosts()
            .await
            .expect("读取本地主机列表");
        assert!(hosts.is_empty(), "SSH 主机不能混入本地列表");
        timed(&mut samples, started);
    }
    samples
}

/// Run the three current bulk list entries in the sidebar's original call order, isolating the gain of merged scanning itself.
async fn measure_serial_chain(
    service: &HostManagementService,
    expected: usize,
    iterations: usize,
) -> Vec<Duration> {
    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let started = Instant::now();
        let remote = service.list_hosts().await.expect("串行读取远程列表");
        let plugins = service.list_plugin_hosts().await.expect("串行读取扩展列表");
        let local = service.list_local_hosts().await.expect("串行读取本地列表");
        assert_eq!(remote.len(), expected, "远程列表条数必须保持完整");
        assert!(plugins.is_empty(), "SSH 主机不能混入扩展列表");
        assert!(local.is_empty(), "SSH 主机不能混入本地列表");
        timed(&mut samples, started);
    }
    samples
}

/// Fetch all three sidebar host kinds in one directory snapshot, measuring the gain of the new entry over the original serial chain.
async fn measure_catalog(
    service: &HostManagementService,
    expected: usize,
    iterations: usize,
) -> Vec<Duration> {
    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let started = Instant::now();
        let catalog = service.list_catalog().await.expect("一次读取主机目录");
        assert_eq!(catalog.hosts.len(), expected, "远程列表条数必须保持完整");
        assert!(catalog.plugin_hosts.is_empty(), "SSH 主机不能混入扩展列表");
        assert!(catalog.local_hosts.is_empty(), "SSH 主机不能混入本地列表");
        timed(&mut samples, started);
    }
    samples
}

/// Print raw samples and medians in microseconds, so reports compare directly before and after changes without cross-machine normalization.
fn report(scale: usize, label: &str, samples: &[Duration]) {
    let mut micros: Vec<u128> = samples.iter().map(Duration::as_micros).collect();
    micros.sort_unstable();
    let median = micros[micros.len() / 2];
    let min = micros[0];
    let max = micros[micros.len() - 1];
    eprintln!(
        "HOST_LIST_BENCH hosts={scale} {label} min_us={min} median_us={median} max_us={max} samples_us={micros:?}"
    );
}

/// Time group reads separately, verifying the in-memory index also covers `load_groups`.
async fn measure_groups(
    repository: &HostConfigurationRepository,
    iterations: usize,
) -> Vec<Duration> {
    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let started = Instant::now();
        let groups = repository.load_groups().await.expect("读取主机分组");
        assert!(groups.groups.is_empty(), "基准根默认无分组");
        timed(&mut samples, started);
    }
    samples
}

/// Time profile list reads separately, verifying the in-memory index covers `list_profiles`.
async fn measure_profiles(store: &ConfigurationStore, iterations: usize) -> Vec<Duration> {
    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let started = Instant::now();
        let profiles = store.list_profiles().await.expect("读取 profile 列表");
        assert!(profiles.is_empty(), "基准根默认无 profile");
        timed(&mut samples, started);
    }
    samples
}

/// Time settings reads separately, verifying the in-memory index covers `load_settings`.
async fn measure_settings(store: &ConfigurationStore, iterations: usize) -> Vec<Duration> {
    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let started = Instant::now();
        let settings = store.load_settings().await.expect("读取设置");
        assert!(settings.revision.is_none(), "基准根默认无 settings.toml");
        timed(&mut samples, started);
    }
    samples
}

/// Comparison benchmark of cold directory scans vs hot in-memory index (including watcher-active mode) for 10/100/500/5,000 hosts.
///
/// Assertions are kept so the benchmark never reports pretty numbers on wrong results; any list classification or count anomaly
/// terminates the run instead of silently producing incomparable samples.
#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    for scale in [10usize, 100, 500, 5_000] {
        let root = tempdir().expect("创建隔离配置根");
        seed_hosts(root.path(), scale);
        let store = ConfigurationStore::initialize(root.path()).expect("初始化隔离配置仓储");
        let mut watcher = ConfigurationChangeWatcher::start(store.clone()).expect("启动配置监听");
        let repository = HostConfigurationRepository::new(store.clone());
        let service = HostManagementService::new(Arc::new(repository.clone()));

        // Cold-start first directory scan plus single-round decode time, as the comparison baseline for the index hot path.
        let cold_started = Instant::now();
        let cold_catalog = service.list_catalog().await.expect("冷启动读取主机目录");
        assert_eq!(
            cold_catalog.hosts.len(),
            scale,
            "冷启动远程列表条数必须保持完整"
        );
        report(scale, "cold_catalog", &[cold_started.elapsed()]);

        // Warm up the remaining slots.
        let _ = repository.load_groups().await.expect("预热分组");
        let _ = store.list_profiles().await.expect("预热 profile");
        let _ = store.load_settings().await.expect("预热设置");

        let remote = measure_remote(&repository, scale, ITERATIONS).await;
        report(scale, "remote", &remote);
        let local = measure_local(&repository, ITERATIONS).await;
        report(scale, "local", &local);
        let chain = measure_serial_chain(&service, scale, ITERATIONS).await;
        report(scale, "serial_remote_plugin_local", &chain);
        let catalog = measure_catalog(&service, scale, ITERATIONS).await;
        report(scale, "catalog", &catalog);
        let groups = measure_groups(&repository, ITERATIONS).await;
        report(scale, "groups", &groups);
        let profiles = measure_profiles(&store, ITERATIONS).await;
        report(scale, "profiles", &profiles);
        let settings = measure_settings(&store, ITERATIONS).await;
        report(scale, "settings", &settings);

        let deadline = Instant::now() + Duration::from_secs(5);
        watcher
            .shutdown_until(deadline)
            .await
            .expect("关闭基准配置监听");
    }
}
