//! This is a mechanism for sharing GPU detection capabilities, allowing for reuse during diagnostic processes and when accessing server resources.
//!
//! @author kongweiguang

use std::time::Duration;

use kerminal_application::{
    PublicErrorCode,
    diagnostics::{DiagnosticUnavailableReason, RuntimeGpuHealth},
    operations::{
        CommandExecutionLimits, CommandExecutionTarget, CommandInvocation,
        OperationsCommandExecutor,
    },
};
use tokio_util::sync::CancellationToken;

#[cfg(target_os = "linux")]
use std::{fs, io, path::Path};

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
const GPU_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
const GPU_PROBE_MAX_OUTPUT_BYTES: usize = 128 * 1024;

/// Retain the timeout semantics for display on resource pages, while being compatible with the more general "unavailable" classification used in diagnostic contracts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalGpuProbeFailure {
    Unavailable(DiagnosticUnavailableReason),
    TimedOut,
}

/// The removed general diagnostic module no longer has this mapping. The GPU sysfs interface still retains the original error categories, allowing callers to determine the appropriate recovery methods.
///
/// @author kongweiguang
#[cfg(target_os = "linux")]
pub(super) fn unavailable_for_io(error: io::Error) -> DiagnosticUnavailableReason {
    match error.kind() {
        io::ErrorKind::NotFound => DiagnosticUnavailableReason::NotFound,
        io::ErrorKind::PermissionDenied => DiagnosticUnavailableReason::PermissionDenied,
        io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => {
            DiagnosticUnavailableReason::InvalidData
        }
        _ => DiagnosticUnavailableReason::CollectionFailed,
    }
}

/// Allows various consumers to share the same platform for detecting and executing commands, thereby avoiding the need to launch GPU tools repeatedly or collect irrelevant metrics.
pub(crate) async fn probe_local_gpus(
    executor: &dyn OperationsCommandExecutor,
    cancellation: CancellationToken,
) -> Result<Vec<RuntimeGpuHealth>, LocalGpuProbeFailure> {
    if cancellation.is_cancelled() {
        return Err(LocalGpuProbeFailure::Unavailable(
            DiagnosticUnavailableReason::CollectionFailed,
        ));
    }

    #[cfg(target_os = "linux")]
    {
        let (mut gpus, mut failure) = match probe_sysfs_gpus() {
            Ok(gpus) => (gpus, None),
            Err(reason) => (Vec::new(), Some(LocalGpuProbeFailure::Unavailable(reason))),
        };
        match run_bounded_command(
            executor,
            "nvidia-smi",
            &[
                "--query-gpu=name,driver_version,memory.total,memory.used,utilization.gpu,temperature.gpu",
                "--format=csv,noheader,nounits",
            ],
            cancellation,
        )
        .await
        {
            Ok(output) => {
                let nvidia_gpus = parse_nvidia_smi_gpus(&output);
                if !nvidia_gpus.is_empty() {
                    gpus.retain(|gpu| gpu.vendor.as_deref() != Some("NVIDIA"));
                    gpus.extend(nvidia_gpus);
                }
            }
            Err(reason) => {
                failure.get_or_insert(reason);
            }
        };
        if gpus.is_empty() {
            Err(failure.unwrap_or(LocalGpuProbeFailure::Unavailable(
                DiagnosticUnavailableReason::NotFound,
            )))
        } else {
            Ok(gpus)
        }
    }

    #[cfg(target_os = "windows")]
    {
        probe_windows_gpus(executor, cancellation).await
    }

    #[cfg(target_os = "macos")]
    {
        probe_macos_gpus(executor, cancellation).await
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = (executor, cancellation);
        Err(LocalGpuProbeFailure::Unavailable(
            DiagnosticUnavailableReason::Unsupported,
        ))
    }
}

#[cfg(target_os = "linux")]
/// Devices are identified using the Linux DRM sysfs interface. Even when the manufacturer’s CLI is missing, the device identity can still be retained.
fn probe_sysfs_gpus() -> Result<Vec<RuntimeGpuHealth>, DiagnosticUnavailableReason> {
    let drm_root = Path::new("/sys/class/drm");
    let mut gpus = Vec::new();
    let mut probe_failure = None;

    match fs::read_dir(drm_root) {
        Ok(entries) => {
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        probe_failure = Some(unavailable_for_io(error));
                        continue;
                    }
                };
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if !name.strip_prefix("card").is_some_and(|suffix| {
                    !suffix.is_empty() && suffix.chars().all(|ch| ch.is_ascii_digit())
                }) {
                    continue;
                }

                let device = entry.path().join("device");
                let vendor_id = read_trimmed(&device.join("vendor"));
                let device_id = read_trimmed(&device.join("device"));
                let vendor = vendor_id.as_deref().and_then(vendor_name);
                let model = match (vendor_id.as_deref(), device_id.as_deref()) {
                    (Some(vendor_id), Some(device_id)) => {
                        format!("{} [{vendor_id}:{device_id}]", vendor.unwrap_or("GPU"))
                    }
                    (_, Some(device_id)) => format!("GPU [{device_id}]"),
                    _ => "GPU".to_owned(),
                };
                gpus.push(RuntimeGpuHealth {
                    name: model,
                    vendor: vendor.map(str::to_owned),
                    driver_version: None,
                    memory_total_bytes: None,
                    memory_used_bytes: None,
                    utilization_percent: None,
                    temperature_celsius: None,
                });
            }
        }
        Err(error) => probe_failure = Some(unavailable_for_io(error)),
    }

    if gpus.is_empty() {
        Err(probe_failure.unwrap_or(DiagnosticUnavailableReason::NotFound))
    } else {
        Ok(gpus)
    }
}

#[cfg(target_os = "windows")]
/// Reuses the old version of WMI and performance counter monitoring mechanisms. Does not extend these capabilities to include full process or storage diagnostics.
async fn probe_windows_gpus(
    executor: &dyn OperationsCommandExecutor,
    cancellation: CancellationToken,
) -> Result<Vec<RuntimeGpuHealth>, LocalGpuProbeFailure> {
    let script = r#"
$controllers = @(Get-CimInstance Win32_VideoController |
  Select-Object Name,AdapterCompatibility,DriverVersion,AdapterRAM)
$usageByGpu = @{}
$totalUsage = 0.0
try {
  $samples = (Get-Counter '\GPU Engine(*)\Utilization Percentage' -ErrorAction Stop).CounterSamples
  foreach ($sample in $samples) {
    $value = [double]$sample.CookedValue
    $totalUsage += $value
    if ($sample.InstanceName -match 'phys_(\d+)') {
      $index = [int]$Matches[1]
      if (-not $usageByGpu.ContainsKey($index)) { $usageByGpu[$index] = 0.0 }
      $usageByGpu[$index] += $value
    }
  }
} catch {}
$dedicatedUsageByGpu = @{}
try {
  $samples = (Get-Counter '\GPU Adapter Memory(*)\Dedicated Usage' -ErrorAction Stop).CounterSamples
  foreach ($sample in $samples) {
    if ($sample.InstanceName -match 'phys_(\d+)') {
      $index = [int]$Matches[1]
      if (-not $dedicatedUsageByGpu.ContainsKey($index)) { $dedicatedUsageByGpu[$index] = 0.0 }
      $dedicatedUsageByGpu[$index] += [double]$sample.CookedValue
    }
  }
} catch {}
$items = for ($i = 0; $i -lt $controllers.Count; $i++) {
  $controller = $controllers[$i]
  $usage = $null
  if ($usageByGpu.ContainsKey($i)) {
    $usage = [math]::Min(100.0, [math]::Round([double]$usageByGpu[$i], 1))
  } elseif ($controllers.Count -eq 1 -and $totalUsage -gt 0) {
    $usage = [math]::Min(100.0, [math]::Round($totalUsage, 1))
  }
  $dedicatedUsage = $null
  if ($dedicatedUsageByGpu.ContainsKey($i)) {
    $dedicatedUsage = [uint64][math]::Max(0.0, [math]::Round([double]$dedicatedUsageByGpu[$i], 0))
  }
  [pscustomobject]@{
    Name = $controller.Name
    AdapterCompatibility = $controller.AdapterCompatibility
    DriverVersion = $controller.DriverVersion
    AdapterRAM = $controller.AdapterRAM
    UtilizationPercent = $usage
    DedicatedUsageBytes = $dedicatedUsage
  }
}
$items | ConvertTo-Json -Compress
"#;
    let output = run_bounded_command(
        executor,
        "powershell.exe",
        &["-NoProfile", "-NonInteractive", "-Command", script],
        cancellation,
    )
    .await?;
    parse_windows_gpu_json(&output).map_err(LocalGpuProbeFailure::Unavailable)
}

#[cfg(any(target_os = "windows", test))]
/// Convert the JSON mapping that combines Windows WMI and performance counters into stable GPU data.
pub(super) fn parse_windows_gpu_json(
    output: &[u8],
) -> Result<Vec<RuntimeGpuHealth>, DiagnosticUnavailableReason> {
    let value: serde_json::Value =
        serde_json::from_slice(output).map_err(|_| DiagnosticUnavailableReason::InvalidData)?;
    let records = match &value {
        serde_json::Value::Array(records) => records.iter().collect::<Vec<_>>(),
        serde_json::Value::Object(_) => vec![&value],
        serde_json::Value::Null => Vec::new(),
        _ => return Err(DiagnosticUnavailableReason::InvalidData),
    };
    let gpus = records
        .into_iter()
        .filter_map(|record| {
            let name = json_string(record, "Name")?;
            Some(RuntimeGpuHealth {
                name,
                vendor: json_string(record, "AdapterCompatibility"),
                driver_version: json_string(record, "DriverVersion"),
                memory_total_bytes: json_u64(record, "AdapterRAM"),
                memory_used_bytes: json_u64(record, "DedicatedUsageBytes"),
                utilization_percent: json_f32(record, "UtilizationPercent")
                    .map(|value| (value.clamp(0.0, 100.0) * 10.0).round() / 10.0),
                temperature_celsius: None,
            })
        })
        .collect::<Vec<_>>();
    if gpus.is_empty() {
        Err(DiagnosticUnavailableReason::NotFound)
    } else {
        Ok(gpus)
    }
}

#[cfg(target_os = "macos")]
/// By using the system reports, we can retrieve the summary information of macOS display devices. Any missing data is represented as empty values.
async fn probe_macos_gpus(
    executor: &dyn OperationsCommandExecutor,
    cancellation: CancellationToken,
) -> Result<Vec<RuntimeGpuHealth>, LocalGpuProbeFailure> {
    let output = run_bounded_command(
        executor,
        "/usr/sbin/system_profiler",
        &["-json", "SPDisplaysDataType"],
        cancellation,
    )
    .await?;
    parse_macos_gpu_json(&output).map_err(LocalGpuProbeFailure::Unavailable)
}

#[cfg(any(target_os = "macos", test))]
/// Parsing `system_profiler -json SPDisplaysDataType` output; compatible with
/// `spdisplays_vendor`/`spdisplays_vram_shared` when using Apple Silicon, as well as
/// `sppci_vendor`/`spdisplays_vram` when using dedicated graphics cards.
///
/// @author kongweiguang
pub(super) fn parse_macos_gpu_json(
    output: &[u8],
) -> Result<Vec<RuntimeGpuHealth>, DiagnosticUnavailableReason> {
    let value: serde_json::Value =
        serde_json::from_slice(output).map_err(|_| DiagnosticUnavailableReason::InvalidData)?;
    let records = value
        .get("SPDisplaysDataType")
        .and_then(serde_json::Value::as_array)
        .ok_or(DiagnosticUnavailableReason::InvalidData)?;
    let gpus = records
        .iter()
        .filter_map(|record| {
            let name =
                json_string(record, "sppci_model").or_else(|| json_string(record, "_name"))?;
            let vendor = json_string(record, "spdisplays_vendor")
                .or_else(|| json_string(record, "sppci_vendor"))
                .map(|raw| normalize_macos_gpu_vendor(&raw));
            let memory_total_bytes = record
                .get("spdisplays_vram")
                .and_then(value_to_bytes)
                .or_else(|| {
                    record
                        .get("spdisplays_vram_shared")
                        .and_then(value_to_bytes)
                });
            Some(RuntimeGpuHealth {
                name,
                vendor,
                driver_version: None,
                memory_total_bytes,
                memory_used_bytes: None,
                utilization_percent: None,
                temperature_celsius: None,
            })
        })
        .collect::<Vec<_>>();
    if gpus.is_empty() {
        Err(DiagnosticUnavailableReason::NotFound)
    } else {
        Ok(gpus)
    }
}

#[cfg(any(target_os = "macos", test))]
/// Remove the `sppci_vendor_`/`spdisplays_vendor_` prefixes from the `system_profiler` JSON format, so that the manufacturer names become readable.
///
/// @author kongweiguang
fn normalize_macos_gpu_vendor(raw: &str) -> String {
    raw.strip_prefix("sppci_vendor_")
        .or_else(|| raw.strip_prefix("spdisplays_vendor_"))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(raw)
        .to_owned()
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
/// Run fixed argv through the shared operation executor, and let its lifecycle policy handle processes that have timed out or been canceled.
async fn run_bounded_command(
    executor: &dyn OperationsCommandExecutor,
    program: &str,
    arguments: &[&str],
    cancellation: CancellationToken,
) -> Result<Vec<u8>, LocalGpuProbeFailure> {
    let invocation = CommandInvocation::new(
        program,
        arguments
            .iter()
            .map(|argument| (*argument).to_owned())
            .collect(),
    );
    let result = executor
        .execute(
            CommandExecutionTarget::Local,
            invocation,
            CommandExecutionLimits {
                timeout: GPU_PROBE_TIMEOUT,
                max_output_bytes: GPU_PROBE_MAX_OUTPUT_BYTES,
            },
            cancellation,
        )
        .await
        .map_err(|error| match error.public_code() {
            PublicErrorCode::NotFound => {
                LocalGpuProbeFailure::Unavailable(DiagnosticUnavailableReason::NotFound)
            }
            PublicErrorCode::Unsupported | PublicErrorCode::CapabilityNotSupported => {
                LocalGpuProbeFailure::Unavailable(DiagnosticUnavailableReason::Unsupported)
            }
            PublicErrorCode::Timeout => LocalGpuProbeFailure::TimedOut,
            _ => LocalGpuProbeFailure::Unavailable(DiagnosticUnavailableReason::CollectionFailed),
        })?;

    if result.exit_code != Some(0) || result.truncated {
        return Err(LocalGpuProbeFailure::Unavailable(
            DiagnosticUnavailableReason::CollectionFailed,
        ));
    }
    Ok(result.stdout)
}

#[cfg(target_os = "linux")]
/// Read the short identifier field from the sysfs system. If this field is missing, leave it empty instead of recording the device path.
fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

#[cfg(target_os = "linux")]
/// Map PCI vendor IDs to stable vendor names. For unknown vendors, do not assign any default brands.
fn vendor_name(vendor_id: &str) -> Option<&'static str> {
    match vendor_id.to_ascii_lowercase().as_str() {
        "0x1002" => Some("AMD"),
        "0x10de" => Some("NVIDIA"),
        "0x8086" => Some("Intel"),
        "0x106b" => Some("Apple"),
        "0x1af4" => Some("Virtio"),
        "0x15ad" => Some("VMware"),
        "0x80ee" => Some("VirtualBox"),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
/// Filter out empty values and markers indicating “N/A” from the NVIDIA query results. Only those metrics that are not supported should be retained, denoted as “None”.
fn optional_command_text(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("N/A") || value.eq_ignore_ascii_case("[N/A]")
    {
        return None;
    }
    Some(value.to_owned())
}

#[cfg(target_os = "linux")]
/// Parses fixed-length CSV formats using NVIDIA CLI, maintaining the ability to diagnose existing fields and units of measurement.
pub(super) fn parse_nvidia_smi_gpus(output: &[u8]) -> Vec<RuntimeGpuHealth> {
    String::from_utf8_lossy(output)
        .lines()
        .filter_map(parse_nvidia_smi_gpu_line)
        .collect()
}

#[cfg(target_os = "linux")]
/// Convert the unlabeled NVIDIA query result rows into summaries. Values that are unknown will remain unmarked.
fn parse_nvidia_smi_gpu_line(line: &str) -> Option<RuntimeGpuHealth> {
    let parts = line.split(',').map(str::trim).collect::<Vec<_>>();
    if parts.len() < 6 {
        return None;
    }

    Some(RuntimeGpuHealth {
        name: optional_command_text(parts[0])?,
        vendor: Some("NVIDIA".to_owned()),
        driver_version: optional_command_text(parts[1]),
        memory_total_bytes: parse_mib_to_bytes(parts[2]),
        memory_used_bytes: parse_mib_to_bytes(parts[3]),
        utilization_percent: parse_optional_f32(parts[4])
            .map(|value| (value.clamp(0.0, 100.0) * 10.0).round() / 10.0),
        temperature_celsius: parse_optional_f32(parts[5]),
    })
}

#[cfg(target_os = "linux")]
/// Parsing of real finite floating-point values is not supported. Any NVIDIA sampling items that cannot be processed will remain unknown.
fn parse_optional_f32(value: &str) -> Option<f32> {
    let value = optional_command_text(value)?.parse::<f32>().ok()?;
    value.is_finite().then_some(value)
}

#[cfg(target_os = "linux")]
/// Convert MiB text into the number of bytes. Negative values, non-finite values, and overflow cases are represented as “unknown”.
fn parse_mib_to_bytes(value: &str) -> Option<u64> {
    let mib = optional_command_text(value)?.parse::<f64>().ok()?;
    if !mib.is_finite() || mib < 0.0 {
        return None;
    }
    let bytes = (mib * 1_048_576.0).round();
    (bytes < u64::MAX as f64).then_some(bytes as u64)
}

#[cfg(any(target_os = "windows", target_os = "macos", test))]
/// Only non-empty string fields in the JSON format are accepted. This ensures that incorrect data
/// is not mixed into the device names. The Linux GPU detection mechanism does not process JSON data
/// at all. However, the test build still supports parsing paths for Windows/macOS systems.
fn json_string(value: &serde_json::Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

#[cfg(any(target_os = "windows", test))]
/// It can simultaneously handle JSON formatted integer values from WMI, as well as PowerShell serialized numerical data.
fn json_u64(value: &serde_json::Value, key: &str) -> Option<u64> {
    let value = value.get(key)?;
    if let Some(value) = value.as_u64() {
        return Some(value);
    }
    if let Some(value) = value.as_i64() {
        return u64::try_from(value).ok();
    }
    value.as_str()?.trim().parse().ok()
}

#[cfg(any(target_os = "windows", test))]
/// Only a limited percentage of GPUs are allowed, to prevent invalid floating-point numbers from being processed in the response.
fn json_f32(value: &serde_json::Value, key: &str) -> Option<f32> {
    let value = value.get(key)?;
    let parsed = value
        .as_f64()
        .map(|number| number as f32)
        .or_else(|| value.as_str()?.trim().parse::<f32>().ok())?;
    parsed.is_finite().then_some(parsed)
}

#[cfg(any(target_os = "macos", test))]
/// Parse integers or common unit sizes like MB/GB mentioned in system reports. Do not display capacity values if the unit is unclear.
fn value_to_bytes(value: &serde_json::Value) -> Option<u64> {
    if let Some(value) = value.as_u64() {
        return Some(value);
    }
    let text = value.as_str()?.trim();
    let lower = text.to_ascii_lowercase();
    let (number, multiplier) = if let Some(value) = lower.strip_suffix(" gb") {
        (value.trim(), 1024_u64.pow(3))
    } else if let Some(value) = lower.strip_suffix(" mb") {
        (value.trim(), 1024_u64.pow(2))
    } else {
        let value = lower.strip_suffix(" kb")?;
        (value.trim(), 1024_u64)
    };
    let number = number.parse::<f64>().ok()?;
    (number.is_finite() && number >= 0.0).then(|| (number * multiplier as f64).round() as u64)
}
