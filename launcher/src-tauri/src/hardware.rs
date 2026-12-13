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

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Hardware {
    pub gpu: Option<String>,
    pub(crate) vram_bytes: Option<usize>,
    pub(crate) total_ram_bytes: Option<u64>,
    pub(crate) logical_cores: usize,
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
    Hardware {
        gpu,
        vram_bytes: adapter.map(|desc| desc.DedicatedVideoMemory),
        total_ram_bytes,
        logical_cores: std::thread::available_parallelism().map_or(1, usize::from),
        os,
        native_mfg,
    }
}

#[cfg(not(windows))]
pub fn detect() -> Hardware {
    Hardware {
        gpu: None,
        vram_bytes: None,
        total_ram_bytes: None,
        logical_cores: std::thread::available_parallelism().map_or(1, usize::from),
        os: std::env::consts::OS.to_owned(),
        native_mfg: false,
    }
}
