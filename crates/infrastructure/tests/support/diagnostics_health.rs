//! GPU telemetry parser contract tests using synthetic platform output.
//!
//! @author kongweiguang

use super::gpu::parse_macos_gpu_json;
use super::gpu::parse_windows_gpu_json;
#[cfg(target_os = "linux")]
use super::gpu::{parse_nvidia_smi_gpus, unavailable_for_io};

/// GPU sysfs 的错误分类延续原有诊断契约，不能将权限或无效数据折叠成普通采集失败。
///
/// @author kongweiguang
#[cfg(target_os = "linux")]
#[test]
fn sysfs_io_error_classification_preserves_diagnostic_reason() {
    use kerminal_application::diagnostics::DiagnosticUnavailableReason;
    use std::io::{Error, ErrorKind};

    for (kind, expected) in [
        (ErrorKind::NotFound, DiagnosticUnavailableReason::NotFound),
        (
            ErrorKind::PermissionDenied,
            DiagnosticUnavailableReason::PermissionDenied,
        ),
        (
            ErrorKind::InvalidData,
            DiagnosticUnavailableReason::InvalidData,
        ),
        (
            ErrorKind::InvalidInput,
            DiagnosticUnavailableReason::InvalidData,
        ),
        (
            ErrorKind::Other,
            DiagnosticUnavailableReason::CollectionFailed,
        ),
    ] {
        assert_eq!(unavailable_for_io(Error::from(kind)), expected);
    }
}

/// 验证 NVIDIA CLI 的 MiB、百分比和温度字段按实际单位映射。
#[cfg(target_os = "linux")]
#[test]
fn parses_nvidia_smi_metrics_and_unknown_values() {
    let gpus = parse_nvidia_smi_gpus(
        b"NVIDIA GeForce RTX 4060, 550.54, 8192, 1024, 42.56, 55\nNVIDIA GPU, N/A, N/A, N/A, N/A, N/A\n",
    );

    assert_eq!(gpus.len(), 2);
    assert_eq!(gpus[0].name, "NVIDIA GeForce RTX 4060");
    assert_eq!(gpus[0].vendor.as_deref(), Some("NVIDIA"));
    assert_eq!(gpus[0].driver_version.as_deref(), Some("550.54"));
    assert_eq!(gpus[0].memory_total_bytes, Some(8_589_934_592));
    assert_eq!(gpus[0].memory_used_bytes, Some(1_073_741_824));
    assert_eq!(gpus[0].utilization_percent, Some(42.6));
    assert_eq!(gpus[0].temperature_celsius, Some(55.0));
    assert_eq!(gpus[1].memory_total_bytes, None);
    assert_eq!(gpus[1].utilization_percent, None);
}

/// 验证 Windows 旧有 WMI 与性能计数器字段均能从数字或 JSON null 安全读取。
#[test]
fn parses_windows_gpu_metrics_and_optional_values() {
    let gpus = parse_windows_gpu_json(
        br#"[{"Name":"NVIDIA GeForce RTX 4060","AdapterCompatibility":"NVIDIA","DriverVersion":"31.0.15","AdapterRAM":8589934592,"UtilizationPercent":42.25,"DedicatedUsageBytes":2147483648},{"Name":"Basic Display Adapter","AdapterRAM":null,"UtilizationPercent":null,"DedicatedUsageBytes":null}]"#,
    )
    .expect("synthetic Windows GPU JSON is valid");

    assert_eq!(gpus.len(), 2);
    assert_eq!(gpus[0].memory_total_bytes, Some(8_589_934_592));
    assert_eq!(gpus[0].memory_used_bytes, Some(2_147_483_648));
    assert_eq!(gpus[0].utilization_percent, Some(42.3));
    assert_eq!(gpus[1].memory_total_bytes, None);
    assert_eq!(gpus[1].utilization_percent, None);
}

/// 验证 macOS Apple Silicon 与独立显卡的 `system_profiler` JSON 都能正确解析厂商与显存。
///
/// @author kongweiguang
#[test]
fn parses_macos_apple_silicon_and_discrete_gpu_json() {
    let gpus = parse_macos_gpu_json(
        br#"{"SPDisplaysDataType":[{"_name":"Apple M4","spdisplays_mtlgpufamilysupport":"spdisplays_metal4","spdisplays_vendor":"sppci_vendor_Apple","sppci_cores":"10","sppci_model":"Apple M4"},{"_name":"AMD Radeon Pro 5500M","sppci_model":"AMD Radeon Pro 5500M","sppci_vendor":"sppci_vendor_AMD","spdisplays_vram":"8 GB"},{"_name":"Intel UHD Graphics 630","sppci_vendor":"Intel","spdisplays_vram_shared":"1536 MB"}]}"#,
    )
    .expect("macOS system_profiler JSON is valid");

    assert_eq!(gpus.len(), 3);
    assert_eq!(gpus[0].name, "Apple M4");
    assert_eq!(gpus[0].vendor.as_deref(), Some("Apple"));
    assert_eq!(gpus[0].memory_total_bytes, None);
    assert_eq!(gpus[1].name, "AMD Radeon Pro 5500M");
    assert_eq!(gpus[1].vendor.as_deref(), Some("AMD"));
    assert_eq!(gpus[1].memory_total_bytes, Some(8 * 1024_u64.pow(3)));
    assert_eq!(gpus[2].name, "Intel UHD Graphics 630");
    assert_eq!(gpus[2].vendor.as_deref(), Some("Intel"));
    assert_eq!(gpus[2].memory_total_bytes, Some(1536 * 1024_u64.pow(2)));
}
