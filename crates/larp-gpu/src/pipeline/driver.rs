//! Cold PSO baking in disposable instances of the same executable.
//! The live device still validates every returned cache blob.

use std::io::{self, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::*;
use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, GetCurrentProcess, TerminateProcess};

mod graphics;

const MAX_INPUT: usize = 8 * 1024 * 1024;
const MAX_BLOB: usize = 16 * 1024 * 1024;
const MAX_PRIVATE: usize = 1024 * 1024 * 1024;
const JOBS_PER_PROCESS: u32 = 256;
const IDLE: Duration = Duration::from_secs(10);
const TIMEOUT: Duration = Duration::from_secs(90);
const MAGIC: u32 = 0x3353_4f50;
const COMPUTE: u32 = 0;
const GRAPHICS: u32 = 1;
static POOL: OnceLock<Vec<Mutex<Option<Worker>>>> = OnceLock::new();
static ACTIVE_HANDLES: Mutex<Vec<(u32, OwnedHandle)>> = Mutex::new(Vec::new());
static ATTEMPTS: AtomicU64 = AtomicU64::new(0);
static ACCEPTED: AtomicU64 = AtomicU64::new(0);
static WORK_US: AtomicU64 = AtomicU64::new(0);

pub(super) fn accepted() { ACCEPTED.fetch_add(1, Relaxed); }

pub(super) fn totals() -> (u64, u64, u64) {
    (ATTEMPTS.load(Relaxed), ACCEPTED.load(Relaxed), WORK_US.load(Relaxed))
}

/// Drops idle isolated driver-bake helpers without blocking on active jobs.
pub(super) fn trim_idle() -> u64 {
    let Some(pool) = POOL.get() else { return 0 };
    let mut dropped = 0u64;
    for slot in pool {
        if let Ok(mut guard) = slot.try_lock()
            && guard.take().is_some()
        {
            dropped += 1;
        }
    }
    dropped
}

/// Best-effort non-blocking termination of all driver-bake helper processes at exit.
pub(super) fn shutdown() {
    let _ = trim_idle();
    let handles = std::mem::take(&mut *ACTIVE_HANDLES.lock().unwrap_or_else(|e| e.into_inner()));
    for (_, handle) in handles {
        // SAFETY: duplicated handle to a helper child process owned by this pool.
        unsafe { TerminateProcess(handle.as_raw_handle(), 1); }
    }
}

fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("DAIRI_DRIVER_BAKE"))
}

fn eligible() -> bool { enabled() && super::make::bulk_building() }

pub(super) fn bake(device: &ID3D12Device, root: &[u8], code: &[u8]) -> Option<Vec<u8>> {
    bake_packet(device, root, code, COMPUTE)
}

/// SAFETY: descriptor pointers and strings must remain live through encoding.
pub(super) unsafe fn bake_graphics(device: &ID3D12Device, root: &[u8], desc: &D3D12_GRAPHICS_PIPELINE_STATE_DESC) -> Option<Vec<u8>> {
    if !eligible() { return None; }
    // SAFETY: the caller supplies the live native creation descriptor.
    let packet = unsafe { graphics::encode(desc) }?;
    bake_packet(device, root, &packet, GRAPHICS)
}

fn bake_packet(device: &ID3D12Device, root: &[u8], code: &[u8], kind: u32) -> Option<Vec<u8>> {
    if !eligible() || !valid_sizes(root.len(), code.len()) {
        return None;
    }
    // The live worker pool already accounts for host translation commit.
    // Leave room for at most two or four isolated driver processes.
    let pool = POOL.get_or_init(|| {
        let count = match super::total_ram_gib() {
            Some(n) if n >= 31 => 4,
            Some(n) if n >= 15 => 2,
            _ => 1,
        };
        (0..count).map(|_| Mutex::new(None)).collect()
    });
    // All other workers continue directly on the live device if the
    // isolated pool is busy. Never add a wait to each cold cache miss.
    for slot in pool {
        let Ok(mut slot) = slot.try_lock() else { continue };
        if slot.as_mut().is_some_and(|worker| !worker.ready()) {
            *slot = None;
        }
        let worker = match slot.as_mut() {
            Some(worker) => worker,
            None => slot.insert(Worker::spawn().ok()?),
        };
        // SAFETY: plain query on the live adapter's device.
        let luid = unsafe { device.GetAdapterLuid() };
        ATTEMPTS.fetch_add(1, Relaxed);
        let started = Instant::now();
        let result = worker.request_packet(luid, root, code, kind);
        WORK_US.fetch_add(started.elapsed().as_micros().min(u64::MAX as u128) as u64, Relaxed);
        if result.is_err() || worker.jobs >= JOBS_PER_PROCESS {
            *slot = None;
        }
        return result.ok().filter(|blob| !blob.is_empty());
    }
    None
}

fn valid_sizes(root: usize, code: usize) -> bool {
    root > 0 && code > 0 && root.checked_add(code).is_some_and(|size| size <= MAX_INPUT)
}

struct Watch {
    state: Mutex<(Instant, bool)>,
    changed: Condvar,
}

struct Worker {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    watch: Arc<Watch>,
    monitor: Option<std::thread::JoinHandle<()>>,
    jobs: u32,
}

impl Worker {
    fn spawn() -> io::Result<Self> {
        Self::spawn_from(&std::env::current_exe()?)
    }

    fn spawn_from(program: &std::path::Path) -> io::Result<Self> {
        let mut child = Command::new(program)
            .arg("--driver-cache-worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;
        let result = Self::from_child(&mut child);
        match result {
            Ok((input, output, watch, monitor)) => {
                let mut dup = std::ptr::null_mut();
                // SAFETY: duplicate child handle for non-blocking process-exit cleanup.
                let registered = unsafe {
                    let current = GetCurrentProcess();
                    DuplicateHandle(current, child.as_raw_handle(), current, &mut dup, 0, 0, DUPLICATE_SAME_ACCESS) != 0
                };
                if registered {
                    // SAFETY: `dup` is a valid duplicated process handle.
                    let owned = unsafe { OwnedHandle::from_raw_handle(dup) };
                    ACTIVE_HANDLES.lock().unwrap_or_else(|e| e.into_inner()).push((child.id(), owned));
                }
                Ok(Self { child, input, output, watch, monitor: Some(monitor), jobs: 0 })
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(error)
            }
        }
    }

    fn from_child(child: &mut Child) -> io::Result<(ChildStdin, ChildStdout, Arc<Watch>, std::thread::JoinHandle<()>)> {
        let input = child.stdin.take().ok_or_else(|| io::Error::other("missing helper input"))?;
        let output = child.stdout.take().ok_or_else(|| io::Error::other("missing helper output"))?;
        let mut handle = std::ptr::null_mut();
        // SAFETY: acquire a private stable process handle for the watchdog.
        let handle = unsafe {
            let current = GetCurrentProcess();
            if DuplicateHandle(current, child.as_raw_handle(), current, &mut handle, 0, 0, DUPLICATE_SAME_ACCESS) == 0 {
                return Err(io::Error::last_os_error());
            }
            OwnedHandle::from_raw_handle(handle)
        };
        let watch = Arc::new(Watch { state: Mutex::new((Instant::now() + IDLE, false)), changed: Condvar::new() });
        let worker = watch.clone();
        let monitor = std::thread::Builder::new().name("driver-bake-watch".into()).spawn(move || {
            let mut state = worker.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if state.1 {
                    return;
                }
                let now = Instant::now();
                let mut memory = PROCESS_MEMORY_COUNTERS_EX {
                    cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
                    ..Default::default()
                };
                // SAFETY: this handle names only the helper process.
                let over = unsafe {
                    K32GetProcessMemoryInfo(handle.as_raw_handle(), (&raw mut memory).cast(), memory.cb) != 0
                        && memory.PrivateUsage > MAX_PRIVATE
                };
                if now >= state.0 || over {
                    unsafe { TerminateProcess(handle.as_raw_handle(), 1); }
                    state.1 = true;
                    return;
                }
                let delay = state.0.saturating_duration_since(now).min(Duration::from_millis(250));
                let (next, _) = worker.changed.wait_timeout(state, delay).unwrap_or_else(|e| e.into_inner());
                state = next;
            }
        })?;
        Ok((input, output, watch, monitor))
    }

    fn ready(&mut self) -> bool {
        self.child.try_wait().is_ok_and(|status| status.is_none())
            && !self.watch.state.lock().unwrap_or_else(|e| e.into_inner()).1
    }

    #[cfg(test)]
    fn request(&mut self, luid: LUID, root: &[u8], code: &[u8]) -> io::Result<Vec<u8>> {
        self.request_packet(luid, root, code, COMPUTE)
    }

    fn request_packet(&mut self, luid: LUID, root: &[u8], code: &[u8], kind: u32) -> io::Result<Vec<u8>> {
        self.set_deadline(TIMEOUT);
        let result = (|| {
            for word in [MAGIC, kind, luid.LowPart, luid.HighPart as u32, root.len() as u32, code.len() as u32] {
                self.input.write_all(&word.to_le_bytes())?;
            }
            self.input.write_all(root)?;
            self.input.write_all(code)?;
            self.input.flush()?;
            let size = read_word(&mut self.output)? as usize;
            if size > MAX_BLOB {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "oversize driver blob"));
            }
            let mut blob = vec![0; size];
            self.output.read_exact(&mut blob)?;
            Ok(blob)
        })();
        self.jobs += 1;
        self.set_deadline(IDLE);
        result
    }

    fn set_deadline(&self, duration: Duration) {
        let mut state = self.watch.state.lock().unwrap_or_else(|e| e.into_inner());
        state.0 = Instant::now() + duration;
        self.watch.changed.notify_one();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let id = self.child.id();
        ACTIVE_HANDLES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(pid, _)| *pid != id);
        self.watch.state.lock().unwrap_or_else(|e| e.into_inner()).1 = true;
        self.watch.changed.notify_one();
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(monitor) = self.monitor.take() {
            let _ = monitor.join();
        }
    }
}

fn read_word(input: &mut impl Read) -> io::Result<u32> {
    let mut word = [0; 4];
    input.read_exact(&mut word)?;
    Ok(u32::from_le_bytes(word))
}

/// The executable enters here before any launcher, title or logging startup.
pub fn worker_main() -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    serve(&mut input, &mut output)
}

fn serve(input: &mut impl Read, output: &mut impl Write) -> io::Result<()> {
    let mut current: Option<(LUID, ID3D12Device)> = None;
    for _ in 0..JOBS_PER_PROCESS {
        match read_word(input) {
            Ok(MAGIC) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid driver request")),
        }
        let kind = read_word(input)?;
        if kind != COMPUTE && kind != GRAPHICS { return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown PSO kind")); }
        let luid = LUID { LowPart: read_word(input)?, HighPart: read_word(input)? as i32 };
        let root_size = read_word(input)? as usize;
        let code_size = read_word(input)? as usize;
        if !valid_sizes(root_size, code_size) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "oversize driver request"));
        }
        let mut root = vec![0; root_size];
        let mut code = vec![0; code_size];
        input.read_exact(&mut root)?;
        input.read_exact(&mut code)?;
        if current.as_ref().is_none_or(|(old, _)| old.LowPart != luid.LowPart || old.HighPart != luid.HighPart) {
            current = open_device(luid).ok().map(|device| (luid, device));
        }
        let blob = current.as_ref().and_then(|(_, device)| compile(device, &root, &code, kind).ok()).unwrap_or_default();
        output.write_all(&(blob.len() as u32).to_le_bytes())?;
        output.write_all(&blob)?;
        output.flush()?;
    }
    Ok(())
}

fn open_device(luid: LUID) -> windows::core::Result<ID3D12Device> {
    // SAFETY: create on the exact adapter requested by the parent.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
        let adapter: IDXGIAdapter = factory.EnumAdapterByLuid(luid)?;
        let mut device = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device)?;
        device.ok_or_else(windows::core::Error::empty)
    }
}

fn compile(device: &ID3D12Device, root: &[u8], code: &[u8], kind: u32) -> windows::core::Result<Vec<u8>> {
    // SAFETY: both immutable input arrays and root signature stay alive through creation.
    unsafe {
        let signature: ID3D12RootSignature = device.CreateRootSignature(0, root)?;
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&signature),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
            ..Default::default()
        };
        let state: ID3D12PipelineState = if kind == GRAPHICS {
            graphics::compile(device, &signature, code).ok_or_else(windows::core::Error::empty)?
        } else {
            device.CreateComputePipelineState(&desc)?
        };
        let blob = state.GetCachedBlob()?;
        let size = blob.GetBufferSize();
        if size > MAX_BLOB || size == 0 {
            return Ok(Vec::new());
        }
        Ok(std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), size).to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_protocol_rejects_unbounded_requests() {
        let mut request = Vec::new();
        for word in [MAGIC, COMPUTE, 0, 0, MAX_INPUT as u32, 1] {
            request.extend_from_slice(&word.to_le_bytes());
        }
        let mut response = Vec::new();
        assert_eq!(serve(&mut &request[..], &mut response).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(response.is_empty());
    }

    #[test]
    #[ignore = "native driver helper requires the application executable and DXC"]
    fn native_driver_helper_restarts_and_returns_accepted_blob() {
        use windows::Win32::Graphics::Direct3D::ID3DBlob;
        let exe = std::path::PathBuf::from(std::env::var_os("DAIRI_TEST_DRIVER_EXE").unwrap());
        let dxc = std::env::var_os("DAIRI_TEST_DXC").unwrap_or_else(|| "dxc.exe".into());
        let dir = std::env::temp_dir().join(format!("dairi-driver-proof-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("shader.hlsl");
        let binary = dir.join("shader.dxil");
        std::fs::write(&source, "[numthreads(1,1,1)] void main(uint3 n:SV_DispatchThreadID) {}").unwrap();
        assert!(Command::new(&dxc).args(["-T", "cs_6_0", "-E", "main", "-Fo"]).arg(&binary).arg(&source).status().unwrap().success());
        let code = std::fs::read(&binary).unwrap();
        std::fs::write(&source, "float4 vs(float2 p:POSITION):SV_Position { return float4(p,0,1); } float4 ps():SV_Target { return float4(1,0,0,1); }").unwrap();
        let mut graphics_code = Vec::new();
        for (target, entry) in [("vs_6_0", "vs"), ("ps_6_0", "ps")] {
            assert!(Command::new(&dxc).args(["-T", target, "-E", entry, "-Fo"]).arg(&binary).arg(&source).status().unwrap().success());
            graphics_code.push(std::fs::read(&binary).unwrap());
        }
        std::fs::remove_file(source).unwrap();
        std::fs::remove_file(binary).unwrap();
        std::fs::remove_dir(dir).unwrap();

        unsafe {
            use windows::Win32::Graphics::Dxgi::Common::*;
            use windows::core::{Interface, PCSTR};
            let mut device: Option<ID3D12Device> = None;
            let dxgi: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
            let adapter: IDXGIAdapter1 = dxgi.EnumAdapters1(std::env::var("DAIRI_REPLAY_ADAPTER").unwrap_or_else(|_| "1".into()).parse().unwrap()).unwrap();
            if let Ok(sdk) = std::env::var("DAIRI_REPLAY_SDK") {
                let sdk = std::ffi::CString::new(sdk).unwrap();
                let mut config: Option<ID3D12SDKConfiguration1> = None;
                D3D12GetInterface(&CLSID_D3D12SDKConfiguration, &mut config).unwrap();
                let factory: ID3D12DeviceFactory = config.unwrap().CreateDeviceFactory(620, PCSTR(sdk.as_ptr().cast())).unwrap();
                let debug: ID3D12Debug = factory.GetConfigurationInterface(&CLSID_D3D12Debug).unwrap();
                debug.EnableDebugLayer();
                debug.cast::<ID3D12Debug1>().unwrap().SetEnableGPUBasedValidation(true);
                factory.CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).unwrap();
            } else {
                D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).unwrap();
            }
            let device = device.unwrap();
            // The SDK reports its enabled startup options at device creation.
            // All messages after this point concern the proof itself.
            if let Ok(info) = device.cast::<ID3D12InfoQueue>() { info.ClearStoredMessages(); }
            let luid = device.GetAdapterLuid();
            let mut serialized: Option<ID3DBlob> = None;
            D3D12SerializeRootSignature(&D3D12_ROOT_SIGNATURE_DESC { Flags: D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT, ..Default::default() }, D3D_ROOT_SIGNATURE_VERSION_1, &mut serialized, None).unwrap();
            let serialized = serialized.unwrap();
            let root = std::slice::from_raw_parts(serialized.GetBufferPointer().cast::<u8>(), serialized.GetBufferSize());
            let signature: ID3D12RootSignature = device.CreateRootSignature(0, root).unwrap();
            let descriptor = |blob: &[u8]| D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&signature),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                CachedPSO: D3D12_CACHED_PIPELINE_STATE { pCachedBlob: blob.as_ptr().cast(), CachedBlobSizeInBytes: blob.len() },
                ..Default::default()
            };
            let started = Instant::now();
            let mut worker = Worker::spawn_from(&exe).unwrap();
            let first = worker.request(luid, root, &code).unwrap();
            assert!(!first.is_empty());
            let _: ID3D12PipelineState = device.CreateComputePipelineState(&descriptor(&first)).unwrap();
            let elapsed = started.elapsed();
            let second = worker.request(luid, root, &code).unwrap();
            let _: ID3D12PipelineState = device.CreateComputePipelineState(&descriptor(&second)).unwrap();
            assert_eq!(worker.jobs, 2);
            worker.child.kill().unwrap();
            worker.child.wait().unwrap();
            assert!(!worker.ready());
            assert!(worker.request(luid, root, &code).is_err());
            drop(worker);
            let mut worker = Worker::spawn_from(&exe).unwrap();
            let third = worker.request(luid, root, &code).unwrap();
            let _: ID3D12PipelineState = device.CreateComputePipelineState(&descriptor(&third)).unwrap();
            let bytecode = |bytes: &[u8]| D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() };
            let input = [D3D12_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(c"POSITION".as_ptr().cast()),
                Format: DXGI_FORMAT_R32G32_FLOAT,
                ..Default::default()
            }];
            let target = D3D12_RENDER_TARGET_BLEND_DESC {
                SrcBlend: D3D12_BLEND_ONE, DestBlend: D3D12_BLEND_ZERO,
                BlendOp: D3D12_BLEND_OP_ADD, SrcBlendAlpha: D3D12_BLEND_ONE,
                DestBlendAlpha: D3D12_BLEND_ZERO, BlendOpAlpha: D3D12_BLEND_OP_ADD,
                LogicOp: D3D12_LOGIC_OP_NOOP, RenderTargetWriteMask: 15,
                ..Default::default()
            };
            let mut graphics = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&signature),
                VS: bytecode(&graphics_code[0]),
                PS: bytecode(&graphics_code[1]),
                BlendState: D3D12_BLEND_DESC { RenderTarget: [target; 8], ..Default::default() },
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID, CullMode: D3D12_CULL_MODE_BACK,
                    DepthClipEnable: true.into(), ..Default::default()
                },
                DepthStencilState: D3D12_DEPTH_STENCIL_DESC {
                    DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS, ..Default::default()
                },
                InputLayout: D3D12_INPUT_LAYOUT_DESC { pInputElementDescs: input.as_ptr(), NumElements: 1 },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                RTVFormats: [DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_UNKNOWN],
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            let packet = graphics::encode(&graphics).unwrap();
            let graphics_started = Instant::now();
            let blob = worker.request_packet(luid, root, &packet, GRAPHICS).unwrap();
            assert!(!blob.is_empty());
            graphics.CachedPSO = D3D12_CACHED_PIPELINE_STATE { pCachedBlob: blob.as_ptr().cast(), CachedBlobSizeInBytes: blob.len() };
            let _: ID3D12PipelineState = device.CreateGraphicsPipelineState(&graphics).unwrap();
            let graphics_elapsed = graphics_started.elapsed();
            assert!(worker.request_packet(luid, root, &packet[..packet.len()-1], GRAPHICS).unwrap().is_empty());
            assert!(device.GetDeviceRemovedReason().is_ok());
            if let Ok(info) = device.cast::<ID3D12InfoQueue>() {
                let mut unexpected = 0;
                for i in 0..info.GetNumStoredMessages() {
                    let mut size = 0;
                    info.GetMessage(i, None, &mut size).unwrap();
                    let mut buffer = vec![0u64; size.div_ceil(8)];
                    let message = buffer.as_mut_ptr().cast::<D3D12_MESSAGE>();
                    info.GetMessage(i, Some(message), &mut size).unwrap();
                    let message = &*message;
                    let text = String::from_utf8_lossy(std::slice::from_raw_parts(message.pDescription, message.DescriptionByteLength));
                    if message.ID.0 == 989 && message.Severity == D3D12_MESSAGE_SEVERITY_WARNING
                        && text.starts_with("ID3D12Device::CheckFeatureSupport is superseded") { continue; }
                    unexpected += 1;
                    eprintln!("D3D12 id={} severity={} {}", message.ID.0, message.Severity.0, text.trim_end_matches(char::from(0)));
                }
                assert_eq!(unexpected, 0);
            }
            println!("native isolated graphics PSO: accepted {} bytes in {:.1} ms; truncated packet rejected", blob.len(), graphics_elapsed.as_secs_f64()*1000.);
            println!("native isolated compute PSO: accepted {} bytes in {:.1} ms including first process startup; death and restart passed", first.len(), elapsed.as_secs_f64() * 1000.);
        }
    }

    #[test]
    fn trim_idle_and_shutdown_are_non_blocking_when_pool_uninitialized_or_empty() {
        assert_eq!(trim_idle(), 0);
        shutdown();
    }
}
