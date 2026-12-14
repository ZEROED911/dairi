use serde::Serialize;

/// Returns `true` for NVIDIA Blackwell GPUs (RTX 50-series / RTX PRO Blackwell)
/// which natively support Streamline DLSS 4 + 2x/3x/4x MFG and must not inject
/// third-party `MFGUnlocker.dll` (#1070).
pub fn is_blackwell_gpu_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if !lower.contains("nvidia") && !lower.contains("geforce") && !lower.contains("rtx") {
        return false;
    }
    lower.contains("blackwell") || lower.contains("rtx 50") || lower.contains("rtx50")
}

/// Classifies GPU architecture family from DXGI PCI IDs and adapter name.
pub fn classify_gpu_arch(vendor_id: Option<u32>, device_id: Option<u32>, name: Option<&str>) -> String {
    let lower = name.unwrap_or_default().to_ascii_lowercase();
    match vendor_id {
        Some(0x10DE) => {
            if name.is_some_and(is_blackwell_gpu_name) {
                "NVIDIA Blackwell (RTX 50)".into()
            } else if lower.contains("rtx 40") || lower.contains("ada") {
                "NVIDIA Ada (RTX 40)".into()
            } else if lower.contains("rtx 30") {
                "NVIDIA Ampere (RTX 30)".into()
            } else if lower.contains("rtx 20") || lower.contains("gtx 16") {
                "NVIDIA Turing (RTX 20)".into()
            } else {
                "NVIDIA GeForce".into()
            }
        }
        Some(0x1002) => {
            let dev = device_id.unwrap_or(0);
            if matches!(dev, 0x73A0..=0x73FF | 0x7420..=0x743F) {
                "AMD RDNA 2".into()
            } else if matches!(dev, 0x7480..=0x748F) {
                "AMD RDNA 3 (Navi 33)".into()
            } else if matches!(dev, 0x7440..=0x747F | 0x74A0..=0x74FF) {
                "AMD RDNA 3".into()
            } else if matches!(dev, 0x7500..=0x75FF) || lower.contains("rx 90") {
                "AMD RDNA 4".into()
            } else {
                "AMD Radeon".into()
            }
        }
        Some(0x8086) => "Intel Arc".into(),
        _ => "Direct3D 12 GPU".into(),
    }
}

#[cfg(windows)]
fn detect_physical_cores(logical: usize) -> usize {
    use windows::Win32::System::SystemInformation::{
        GetLogicalProcessorInformation, RelationProcessorCore,
        SYSTEM_LOGICAL_PROCESSOR_INFORMATION,
    };
    let mut bytes = 0u32;
    // SAFETY: query required buffer length first.
    let _ = unsafe { GetLogicalProcessorInformation(None, &mut bytes) };
    if bytes == 0 {
        return (logical / 2).max(1);
    }
    let count = (bytes as usize) / std::mem::size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>();
    let mut buf = vec![SYSTEM_LOGICAL_PROCESSOR_INFORMATION::default(); count];
    // SAFETY: buffer is sized to `bytes`.
    if unsafe { GetLogicalProcessorInformation(Some(buf.as_mut_ptr()), &mut bytes) }.is_err() {
        return (logical / 2).max(1);
    }
    let actual = (bytes as usize) / std::mem::size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>();
    let cores = buf[..actual]
        .iter()
        .filter(|entry| entry.Relationship == RelationProcessorCore)
        .count();
    cores.max(1)
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Hardware {
    pub gpu: Option<String>,
    pub vendor_id: Option<u32>,
    pub device_id: Option<u32>,
    pub gpu_arch: String,
    pub(crate) vram_bytes: Option<usize>,
    pub(crate) total_ram_bytes: Option<u64>,
    pub(crate) logical_cores: usize,
    pub physical_cores: usize,
    pub(crate) os: String,
    pub native_mfg: bool,
}

#[cfg(windows)]
pub fn detect() -> Hardware {
    use windows::{
        Wdk::System::SystemServices::RtlGetVersion,
        Win32::{
            Graphics::Dxgi::{
                CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
                DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE, IDXGIAdapter1, IDXGIFactory1, IDXGIFactory6,
            },
            System::SystemInformation::{
                GlobalMemoryStatusEx, MEMORYSTATUSEX, OSVERSIONINFOW,
            },
        },
        core::Interface,
    };

    let mut version = OSVERSIONINFOW {
        dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // DXGI fills the adapter descriptor and ntdll fills the sized version structure.
    let adapter = unsafe {
        CreateDXGIFactory1::<IDXGIFactory1>()
            .ok()
            .and_then(|factory| {
                let preferred = factory.cast::<IDXGIFactory6>().ok();
                (0..)
                    .map_while(|index| {
                        preferred
                            .as_ref()
                            .map_or_else(
                                || factory.EnumAdapters1(index),
                                |factory| {
                                    factory.EnumAdapterByGpuPreference::<IDXGIAdapter1>(
                                        index,
                                        DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
                                    )
                                },
                            )
                            .ok()
                    })
                    .filter_map(|adapter| adapter.GetDesc1().ok())
                    .find(|desc| desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0)
            })
    };
    let os = if unsafe { RtlGetVersion(&mut version) }.is_ok() {
        let name = if version.dwBuildNumber >= 22000 {
            "Windows 11"
        } else {
            "Windows"
        };
        format!(
            "{name} · {}.{}.{}",
            version.dwMajorVersion, version.dwMinorVersion, version.dwBuildNumber
        )
    } else {
        "Windows".into()
    };
    let gpu = adapter.as_ref().map(|desc| {
        String::from_utf16_lossy(&desc.Description)
            .trim_end_matches('\0')
            .to_owned()
    });
    let mut mem = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `mem.dwLength` is initialized to the exact struct size before querying Windows.
    let total_ram_bytes = unsafe { GlobalMemoryStatusEx(&mut mem) }
        .ok()
        .map(|()| mem.ullTotalPhys);
    let native_mfg = gpu.as_deref().is_some_and(is_blackwell_gpu_name);
    let vendor_id = adapter.as_ref().map(|d| d.VendorId);
    let device_id = adapter.as_ref().map(|d| d.DeviceId);
    let gpu_arch = classify_gpu_arch(vendor_id, device_id, gpu.as_deref());
    let logical_cores = std::thread::available_parallelism().map_or(1, usize::from);
    let physical_cores = detect_physical_cores(logical_cores);
    Hardware {
        gpu,
        vendor_id,
        device_id,
        gpu_arch,
        vram_bytes: adapter.map(|desc| desc.DedicatedVideoMemory),
        total_ram_bytes,
        logical_cores,
        physical_cores,
        os,
        native_mfg,
    }
}

#[cfg(not(windows))]
pub fn detect() -> Hardware {
    let logical_cores = std::thread::available_parallelism().map_or(1, usize::from);
    Hardware {
        gpu: None,
        vendor_id: None,
        device_id: None,
        gpu_arch: "Direct3D 12 GPU".into(),
        vram_bytes: None,
        total_ram_bytes: None,
        logical_cores,
        physical_cores: (logical_cores / 2).max(1),
        os: std::env::consts::OS.to_owned(),
        native_mfg: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_arch_classification_handles_nvidia_amd_rdna2_navi33_and_intel() {
        assert_eq!(
            classify_gpu_arch(Some(0x10DE), Some(0x2C05), Some("NVIDIA GeForce RTX 5060 Ti")),
            "NVIDIA Blackwell (RTX 50)"
        );
        assert_eq!(
            classify_gpu_arch(Some(0x10DE), Some(0x2684), Some("NVIDIA GeForce RTX 4090")),
            "NVIDIA Ada (RTX 40)"
        );
        assert_eq!(
            classify_gpu_arch(Some(0x10DE), Some(0x2206), Some("NVIDIA GeForce RTX 3080")),
            "NVIDIA Ampere (RTX 30)"
        );
        assert_eq!(
            classify_gpu_arch(Some(0x1002), Some(0x73BF), Some("AMD Radeon RX 6800 XT")),
            "AMD RDNA 2"
        );
        assert_eq!(
            classify_gpu_arch(Some(0x1002), Some(0x7480), Some("AMD Radeon RX 7600")),
            "AMD RDNA 3 (Navi 33)"
        );
        assert_eq!(
            classify_gpu_arch(Some(0x1002), Some(0x744C), Some("AMD Radeon RX 7900 XTX")),
            "AMD RDNA 3"
        );
        assert_eq!(
            classify_gpu_arch(Some(0x8086), Some(0xE20B), Some("Intel(R) Arc(TM) B580 Graphics")),
            "Intel Arc"
        );
    }
}
