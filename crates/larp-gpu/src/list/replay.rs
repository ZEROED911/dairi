// SPDX-License-Identifier: GPL-3.0-or-later
// Reuse closed direct lists only for whole-texture copies with fixed bindings.
use super::{List, This, thin};
use crate::host::HostList;
use crate::resource::HostTexture;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, ID3D12CommandAllocator,
};

const MOST_COPIES: usize = 128;
pub(super) const MAX_WORDS: usize = 4 + 4 * MOST_COPIES;
pub(super) const MIN_WORDS: usize = 3 + 3 * 8;
const MOST_IDLE: usize = 8;
const MOST_LIVE: usize = 16;
static LIVE: AtomicUsize = AtomicUsize::new(0);
struct Idle(HostList);

// SAFETY: only landed, cleared D3D12 lists are moved through this cache.
unsafe impl Send for Idle {}

static IDLE: Mutex<VecDeque<Idle>> = Mutex::new(VecDeque::new());
static SEEN: [AtomicUsize; 64] = [const { AtomicUsize::new(0) }; 64];
static COUNTS: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];

pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        if !crate::host::late() || !crate::enabled_by_default("DAIRI_CLOSED_COPY_LISTS") {
            return false;
        }
        crate::pressure::on_pressure(|pressed| {
            if pressed {
                let idle = std::mem::take(&mut *IDLE.lock().unwrap_or_else(|e| e.into_inner()));
                drop(idle);
            }
            0 // The driver owns the command allocator storage.
        });
        true
    }) && !crate::pressure::pressed()
}

#[cfg_attr(test, derive(Clone))]
struct Copy {
    dst: This,
    src: This,
    to: Arc<HostTexture>,
    from: Arc<HostTexture>,
}

fn resolve(mut words: &[u64]) -> Option<Vec<Copy>> {
    let mut copies = Vec::with_capacity(((words.len() + 1) / 3).min(MOST_COPIES));
    while !words.is_empty() {
        let [header, dst, src, ..] = words else {
            return None;
        };
        let width = match (*header & 0xffff, *header >> 16) {
            (op, 2) if op == thin::Plain::COPY_RESOURCE as u64 => 3,
            (op, 3) if op == thin::Plain::COPY_RESOURCE_X as u64 && words.get(3) == Some(&0) => 4,
            _ => return None,
        };
        let (dst, src) = (*dst as This, *src as This);
        let (to, from) = (
            crate::resource::host_copy(dst)?,
            crate::resource::host_copy(src)?,
        );
        if to.rest().is_some()
            || from.rest().is_some()
            || Arc::ptr_eq(&to, &from)
            || super::unlike(dst, src)
        {
            return None;
        }
        copies.push(Copy { dst, src, to, from });
        words = &words[width..];
    }
    (8..=MOST_COPIES).contains(&copies.len()).then_some(copies)
}

pub(crate) struct Recording {
    _allocator: ID3D12CommandAllocator,
    hash: usize,
    // Weak references preserve identity without pinning texture allocations in the idle cache.
    bindings: Box<[(Weak<HostTexture>, Weak<HostTexture>)]>,
}

impl Recording {
    fn matches(&self, hash: usize, copies: &[Copy]) -> bool {
        self.hash == hash
            && self.bindings.len() == copies.len()
            && self.bindings.iter().zip(copies).all(|((to, from), copy)| {
                to.as_ptr() == Arc::as_ptr(&copy.to) && from.as_ptr() == Arc::as_ptr(&copy.from)
            })
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, Relaxed);
    }
}

fn hash(copies: &[Copy]) -> usize {
    use std::hash::Hasher;
    let mut hash = std::hash::BuildHasher::build_hasher(&crate::host::FastHash::default());
    for copy in copies {
        hash.write_usize(Arc::as_ptr(&copy.to) as usize);
        hash.write_usize(Arc::as_ptr(&copy.from) as usize);
    }
    hash.finish() as usize
}

pub(super) fn install(words: &[u64], recording: &thin::Recording) -> bool {
    if crate::pressure::pressed() {
        return false;
    }
    #[cfg(feature = "diagnostics")]
    if crate::capture::folder().is_some() || crate::passrec::on() {
        return false;
    }
    // Front admits only a null-pipeline RESET, copy packets, and CLOSE.
    let Some(copies) = resolve(&words[2..words.len() - 1]) else {
        return false;
    };
    let key = hash(&copies);
    let hit = {
        let mut idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
        idle.iter()
            .position(|Idle(list)| list.replay.as_ref().unwrap().matches(key, &copies))
            .and_then(|index| idle.remove(index))
            .map(|Idle(list)| list)
    };
    let cached = hit.is_some();
    if !cached && SEEN[key % SEEN.len()].swap(key | 1, Relaxed) != (key | 1) {
        COUNTS[2].fetch_add(1, Relaxed);
        return false;
    }
    let host = if let Some(hit) = hit {
        hit
    } else if let Some(host) = open(key, &copies) {
        host
    } else {
        COUNTS[2].fetch_add(1, Relaxed);
        return false;
    };
    let back = recording.replay_back();
    // SAFETY: no chunks have reached this back list and the submitter owns it.
    let list = unsafe { &mut *back.cast_mut().cast::<List>() };
    if let Some(spare) = list.host.replace(host) {
        super::keep_idle(spare);
    }
    super::reset_bookkeeping(back);
    // SAFETY: the same exclusive back list, after bookkeeping reset.
    let list = unsafe { &*back.cast::<List>() };
    list.state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .reset(std::ptr::null());
    let host = list.host.as_ref().unwrap();
    if !cached {
        crate::cardzones::own(host, crate::cardzones::START);
    }
    for copy in &copies {
        super::note_texture_copy(host, copy.dst, copy.src, &copy.to, &copy.from);
        if !cached {
            // SAFETY: the new list is open and both textures are retained through execution.
            unsafe { host.list.CopyResource(&copy.to.texture, &copy.from.texture) };
        }
    }
    if !cached {
        // Close here so submission maintenance cannot append to a reusable recording.
        host.close();
    }
    recording.replay_done();
    COUNTS[usize::from(!cached)].fetch_add(1, Relaxed);
    true
}

fn open(hash: usize, copies: &[Copy]) -> Option<HostList> {
    let device = crate::host::host()?;
    LIVE.fetch_update(Relaxed, Relaxed, |live| {
        (live < MOST_LIVE).then_some(live + 1)
    })
    .ok()?;
    // SAFETY: this allocator will belong to a single recording and never be reset.
    let allocator = unsafe {
        device
            .device
            .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
    };
    let Ok(allocator) = allocator else {
        LIVE.fetch_sub(1, Relaxed);
        return None;
    };
    let recording = Recording {
        _allocator: allocator,
        hash,
        bindings: copies
            .iter()
            .map(|copy| (Arc::downgrade(&copy.to), Arc::downgrade(&copy.from)))
            .collect(),
    };
    // A fresh shell carries no scratch, indirect buffers or descriptor metadata from draws.
    let mut host = device.new_closed_list().ok()?;
    // SAFETY: the list is closed and the allocator is fresh.
    unsafe { host.list.Reset(&recording._allocator, None) }.ok()?;
    host.replay = Some(recording);
    Some(host)
}

pub(super) fn landed(list: HostList) {
    // The flight has landed. Reset per-submission bookkeeping and keep the recorded commands and timestamps.
    list.clear_replay();
    let evicted = {
        let mut idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
        if crate::pressure::pressed() {
            return;
        }
        let evicted = (idle.len() == MOST_IDLE)
            .then(|| idle.pop_front())
            .flatten();
        idle.push_back(Idle(list));
        evicted
    };
    drop(evicted);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::list::{Made, PAGEABLE_IIDS};
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC};
    use windows::core::Interface;

    struct Texture(This);

    impl Texture {
        fn make(state: D3D12_RESOURCE_STATES) -> Self {
            Self::with_flags(state, D3D12_RESOURCE_FLAG_NONE)
        }

        fn with_flags(state: D3D12_RESOURCE_STATES, flags: D3D12_RESOURCE_FLAGS) -> Self {
            Self::with_clear(state, flags, None)
        }

        fn with_clear(state: D3D12_RESOURCE_STATES, flags: D3D12_RESOURCE_FLAGS, clear: Option<f32>) -> Self {
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                CreationNodeMask: 1,
                VisibleNodeMask: 1,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: 64,
                Height: 4,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R8_UNORM,
                Flags: flags,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            let clear = clear.map(|value| [DXGI_FORMAT_R8_UNORM.0 as u32, value.to_bits(), 0, 0, 1.0f32.to_bits()]);
            let mut texture = std::ptr::null();
            assert_eq!(
                crate::resource::create_committed(
                    std::ptr::null(),
                    (&raw const heap).cast(),
                    0,
                    (&raw const desc).cast(),
                    state.0 as u32,
                    clear.as_ref().map_or(std::ptr::null(), |value| std::ptr::from_ref(value).cast()),
                    &PAGEABLE_IIDS[0],
                    &mut texture,
                ),
                super::super::S_OK
            );
            Self(texture)
        }
    }

    impl Drop for Texture {
        fn drop(&mut self) {
            // SAFETY: the fixture owns one reference on a live title resource.
            let release: extern "system" fn(This) -> u32 =
                unsafe { std::mem::transmute(*(*self.0).table().add(2)) };
            release(self.0);
        }
    }

    fn prepare(
        dst: &Texture,
        src: &Texture,
        replay: bool,
    ) -> (Vec<super::super::Detached>, Vec<usize>) {
        let mut front = super::super::boxed(0, std::ptr::null(), Made::Front);
        let this: This = (&mut *front as *mut List).cast_const().cast();
        front.thin.begin(0, std::ptr::null());
        // SAFETY: slot 17 is CopyResource on both front list interfaces.
        let copy: extern "system" fn(This, This, This) =
            unsafe { std::mem::transmute(*(*this).table().add(17)) };
        for _ in 0..128 {
            copy(this, dst.0, src.0);
        }
        let lists = thin::submitted(&[this], replay);
        super::super::detach(&lists)
    }

    fn choose_device() -> ID3D12Device {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        use windows::Win32::Graphics::Dxgi::{
            CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter1, IDXGIFactory4,
        };
        use windows::core::PCSTR;
        let adapter = std::env::var("DAIRI_REPLAY_ADAPTER").ok();
        let sdk =
            std::env::var("DAIRI_REPLAY_SDK").expect("set the path to the bench Agility runtime");
        let sdk = std::ffi::CString::new(sdk).unwrap();
        // SAFETY: DXGI and Agility device creation, with the validated SDK directory from warp.ps1.
        unsafe {
            let dxgi: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
            let adapter: IDXGIAdapter1 = match adapter {
                Some(index) => dxgi.EnumAdapters1(index.parse().unwrap()).unwrap(),
                None => dxgi.EnumWarpAdapter().unwrap(),
            };
            let mut config: Option<ID3D12SDKConfiguration1> = None;
            D3D12GetInterface(&CLSID_D3D12SDKConfiguration, &mut config).unwrap();
            let factory: ID3D12DeviceFactory = config
                .unwrap()
                .CreateDeviceFactory(620, PCSTR(sdk.as_ptr().cast()))
                .unwrap();
            if std::env::var_os("DAIRI_REPLAY_VALIDATE").is_some() {
                let debug: ID3D12Debug = factory
                    .GetConfigurationInterface(&CLSID_D3D12Debug)
                    .unwrap();
                debug.EnableDebugLayer();
                debug
                    .cast::<ID3D12Debug1>()
                    .unwrap()
                    .SetEnableGPUBasedValidation(true);
            }
            let mut device: Option<ID3D12Device> = None;
            factory
                .CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device)
                .unwrap();
            device.unwrap()
        }
    }

    fn image_shader(profile: &str, hlsl: &str) -> Vec<u8> {
        let compiler = std::env::var_os("DAIRI_TEST_DXC").unwrap_or_else(|| "dxc.exe".into());
        let dir = std::env::temp_dir().join(format!("dairi-image-replay-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("image.hlsl");
        let binary = dir.join("image.dxil");
        std::fs::write(&source, hlsl).unwrap();
        assert!(std::process::Command::new(compiler).args(["-T", profile, "-E", "main", "-Fo"])
            .arg(&binary).arg(&source).status().unwrap().success());
        let bytes = std::fs::read(&binary).unwrap();
        std::fs::remove_file(binary).unwrap();
        std::fs::remove_file(source).unwrap();
        std::fs::remove_dir(dir).unwrap();
        bytes
    }

    fn image_root(device: &ID3D12Device, output: bool) -> ID3D12RootSignature {
        use windows::Win32::Graphics::Direct3D::ID3DBlob;
        let range = D3D12_DESCRIPTOR_RANGE1 { RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV, NumDescriptors: 1,
            Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE, ..Default::default() };
        let params = [
            D3D12_ROOT_PARAMETER1 { ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER1_0 { Constants: D3D12_ROOT_CONSTANTS { Num32BitValues: 1, ..Default::default() } },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL },
            D3D12_ROOT_PARAMETER1 { ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER1_0 { DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 { NumDescriptorRanges: 1, pDescriptorRanges: &range } },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL },
            D3D12_ROOT_PARAMETER1 { ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
                Anonymous: D3D12_ROOT_PARAMETER1_0 { Descriptor: D3D12_ROOT_DESCRIPTOR1::default() },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL },
        ];
        let root_desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC { Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 { Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: 2 + u32::from(output), pParameters: params.as_ptr(),
                Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED, ..Default::default() } } };
        let root: ID3D12RootSignature = unsafe {
            let mut blob: Option<ID3DBlob> = None;
            D3D12SerializeVersionedRootSignature(&root_desc, &mut blob, None).unwrap();
            let blob = blob.unwrap();
            device.CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize())).unwrap()
        };
        root
    }

    #[test]
    #[ignore = "isolated graphics and compute queues with GPU validation"]
    fn prove_texture_upload_order() {
        let device = choose_device();
        let root = image_root(&device, true);
        let cs = image_shader("cs_6_6", r#"
            cbuffer Input : register(b0) { uint offset; };
            ByteAddressBuffer words : register(t0);
            RWByteAddressBuffer result : register(u0);
            [numthreads(8, 8, 1)]
            void main(uint3 id : SV_DispatchThreadID) {
                Texture2D<uint> image = ResourceDescriptorHeap[words.Load(offset / 8)];
                result.Store(4 * (64 * id.y + id.x), image.Load(int3(id.xy, 0)));
            }"#);
        let mut desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: cs.as_ptr().cast(), BytecodeLength: cs.len() },
            ..Default::default()
        };
        // SAFETY: root and bytecode stay alive until creation returns.
        let pso: ID3D12PipelineState = unsafe {
            let result = device.CreateComputePipelineState(&desc);
            std::mem::ManuallyDrop::drop(&mut desc.pRootSignature);
            result.unwrap()
        };
        let mut pipeline = crate::pipeline::host::HostPipeline {
            compute: true, mesh: false, pso_unk: pso.cast().ok(), pso, root_unk: root.cast().ok(), root,
            stages: vec![crate::pipeline::replay_image_stage_with_metadata(true, &cs, "bench".into())], slots: 0, inputs: [].into(), input_ranges: [(0, 0); 32],
            rects: crate::pipeline::host::RectMode::None, name: "mip-read".into(), state: String::new(), samples: 1,
            sample_mask: u32::MAX, quad_stage: false, card_name: OnceLock::new(), group_base: None,
        };
        // The executable stays the image shader. A listed program identity
        // exercises the same metadata classifier used by real title pipelines.
        let listed = larp_shader::emit::sites::program_hash(0).unwrap();
        let indexed = crate::pipeline::replay_image_stage_with_metadata(true, &cs, format!("{listed:016x}"));
        assert!(!pipeline.stages[0].reads_title_heap(0));
        assert!(indexed.walks_listed && indexed.reads_title_heap(0));
        crate::host::upload_order::prove(device, &mut pipeline, indexed, || {
            let heap = Texture(crate::descriptor::replay_view_heap());
            (heap.0, heap)
        });
    }

    #[test]
    #[ignore = "isolated delayed-residency replay with GPU validation"]
    fn prove_precise_residency() {
        crate::residency::prove_precise_waits(&choose_device());
    }

    #[test]
    #[ignore = "isolated fence-ordered descriptor publication with GPU validation"]
    fn prove_descriptor_publication() {
        crate::descriptor::host::prove_publication(&choose_device());
    }

    #[test]
    #[ignore = "native D3D12 fed-heap benchmark"]
    fn bench_native_mapped_feed() {
        crate::host::wait_test_support::DEVICE.set(choose_device()).unwrap();
        crate::host::set_offline_probe(true);
        let host = crate::host::host().unwrap();
        let info = host.device.cast::<ID3D12InfoQueue>().unwrap();
        unsafe { info.ClearStoredMessages() };
        crate::heapfeed::bench_native_mapped(host);
        assert_eq!(unsafe { info.GetNumStoredMessages() }, 0);
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
    }

    #[test]
    #[ignore = "native D3D12 draw and dispatch replay benchmark"]
    fn bench_translated_program_replay() {
        program_fixture(false);
    }

    #[test]
    #[ignore = "native ordered submission and barrier benchmark"]
    fn bench_merged_program_submissions() {
        program_fixture(true);
    }

    struct ProgramBuffer(crate::resource::Memory);

    impl ProgramBuffer {
        const SIZE: u64 = 256;

        fn new() -> Self {
            let buffer = Self(crate::resource::Memory::zeroed(Self::SIZE, 256).unwrap());
            crate::shadow::register(buffer.address() as usize, buffer.address(), Self::SIZE);
            buffer
        }

        fn address(&self) -> u64 {
            self.0.address()
        }

        fn replace_shadow(&self) {
            let address = self.address();
            let old = crate::shadow::find(address, 1).unwrap();
            crate::shadow::unregister(address as usize, address);
            crate::shadow::register(address as usize, address, Self::SIZE);
            let fresh = crate::shadow::find(address, 1).unwrap();
            assert!(!Arc::ptr_eq(&old, &fresh));
            assert_ne!(old.gpu(address), fresh.gpu(address));
        }

        fn write(&self, value: u32) {
            // SAFETY: aligned, private test memory; earlier executions have landed.
            unsafe { (self.address() as *mut u32).write(value) };
        }

        fn check_output(&self, first: u32, second: u32) {
            // SAFETY: synchronous submission completed the readback to these 32 words.
            let words = unsafe { std::slice::from_raw_parts(self.address() as *const u32, 32) };
            assert_eq!(&words[..16], &[first; 16]);
            assert_eq!(&words[16..], &[second; 16]);
        }
    }

    impl Drop for ProgramBuffer {
        fn drop(&mut self) {
            crate::shadow::unregister(self.address() as usize, self.address());
        }
    }

    fn program_fixture(merge: bool) {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct3D::{ID3DBlob, Fxc::D3DCompile};
        use windows::core::s;

        crate::host::wait_test_support::DEVICE.set(choose_device()).unwrap();
        crate::host::set_offline_probe(true);
        let host = crate::host::host().unwrap();
        let device = &host.device;
        let range = D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_UAV, NumDescriptors: 1, ..Default::default()
        };
        let params = [
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_CBV,
                Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR::default() },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER_0 { DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                    NumDescriptorRanges: 1, pDescriptorRanges: &range,
                } },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER_0 { Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: 1, RegisterSpace: 0, Num32BitValues: 1,
                } },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
                Anonymous: D3D12_ROOT_PARAMETER_0 { Descriptor: D3D12_ROOT_DESCRIPTOR::default() },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
        ];
        let root_desc = if merge {
            D3D12_ROOT_SIGNATURE_DESC::default()
        } else {
            D3D12_ROOT_SIGNATURE_DESC { NumParameters: params.len() as u32, pParameters: params.as_ptr(), ..Default::default() }
        };
        let root: ID3D12RootSignature = unsafe {
            let mut blob = None;
            D3D12SerializeRootSignature(&root_desc,
                D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None).unwrap();
            let blob = blob.unwrap();
            device.CreateRootSignature(0,
                std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize())).unwrap()
        };
        let compile = |source: &[u8], profile| -> ID3DBlob {
            let mut blob = None;
            // SAFETY: shader source and profile live for the compile call.
            unsafe {
                D3DCompile(source.as_ptr().cast(), source.len(), None, None, None,
                    s!("main"), profile, 0, 0, &mut blob, None).unwrap();
            }
            blob.unwrap()
        };
        let code = |b: &ID3DBlob| unsafe {
            D3D12_SHADER_BYTECODE { pShaderBytecode: b.GetBufferPointer(), BytecodeLength: b.GetBufferSize() }
        };
        let cs = compile(if merge {
            b"[numthreads(1,1,1)] void main() {}"
        } else {
            b"cbuffer Input : register(b0) { uint value; };
              cbuffer Index : register(b1) { uint index; };
              ByteAddressBuffer raw : register(t0);
              RWByteAddressBuffer output : register(u0);
              [numthreads(1,1,1)] void main() { output.Store(4 * index, raw.Load(0) == value ? value : 0); }"
        }, s!("cs_5_0"));
        let vs = compile(b"float4 main(uint n:SV_VertexID):SV_Position { return float4(n==2?3:-1,n==1?3:-1,0,1); }", s!("vs_5_0"));
        let ps = compile(if merge {
            b"float main():SV_Target { return 1; }"
        } else {
            b"cbuffer Input : register(b0) { uint value; };
              ByteAddressBuffer raw : register(t0);
              float main():SV_Target { return raw.Load(0) == value ? value / 255.0 : 0; }"
        }, s!("ps_5_0"));
        let graphics: ID3D12PipelineState = unsafe {
            let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())),
                VS: code(&vs), PS: code(&ps),
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID, CullMode: D3D12_CULL_MODE_NONE, ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            desc.BlendState.RenderTarget[0].RenderTargetWriteMask = 15;
            desc.RTVFormats[0] = DXGI_FORMAT_R8_UNORM;
            let made = device.CreateGraphicsPipelineState(&desc);
            std::mem::ManuallyDrop::drop(&mut desc.pRootSignature);
            made.unwrap()
        };
        let compute: ID3D12PipelineState = unsafe {
            let mut desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())),
                CS: code(&cs), ..Default::default()
            };
            let made = device.CreateComputePipelineState(&desc);
            std::mem::ManuallyDrop::drop(&mut desc.pRootSignature);
            made.unwrap()
        };
        let target = Texture::with_flags(D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET);
        assert!(crate::resource::host_copy(target.0).is_some());
        let mut descriptor = [0u64; 16];
        let handle = descriptor.as_mut_ptr() as u64;
        crate::descriptor::create_rtv(std::ptr::null(), target.0, std::ptr::null(), handle);
        let info = device.cast::<ID3D12InfoQueue>().ok();
        if let Some(info) = &info {
            unsafe { info.ClearStoredMessages() };
        }
        for (compute, pso) in [(false, graphics), (true, compute)] {
            let pipeline = Texture(crate::pipeline::fixture(crate::pipeline::host::HostPipeline {
                compute, mesh: false, pso_unk: pso.cast().ok(), pso, root: root.clone(),
                root_unk: root.cast().ok(), stages: if merge { Vec::new() } else { vec![crate::pipeline::replay_stage(compute)] }, slots: 0, inputs: [].into(),
                input_ranges: [(0, 0); 32], rects: crate::pipeline::host::RectMode::None,
                name: "bench".into(), state: String::new(), samples: 1, sample_mask: u32::MAX,
                quad_stage: false, card_name: OnceLock::new(), group_base: None,
            }));
            let prepare = |eligible, handle, bindings| {
                let mut front = super::super::boxed(0, std::ptr::null(), Made::Front);
                let this: This = (&mut *front as *mut List).cast_const().cast();
                thin::Front::fixture_program(this, pipeline.0, compute, handle, RECT {
                    left: 0, top: 0, right: 64, bottom: 4,
                }, bindings);
                super::super::detach(&thin::submitted(&[this], eligible))
            };
            let execute = |(lists, order): (Vec<super::super::Detached>, Vec<usize>)| {
                let runs: Vec<_> = order.iter().map(|&i| lists[i].host()).collect();
                host.execute(&runs);
                super::super::recycle(lists, &order);
            };
            if merge {
                let other = Texture::with_flags(D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET);
                let a = crate::resource::host_copy(target.0).unwrap();
                let b = crate::resource::host_copy(other.0).unwrap();
                let mut other_descriptor = [0u64; 16];
                let other_handle = other_descriptor.as_mut_ptr() as u64;
                crate::descriptor::create_rtv(std::ptr::null(), other.0, std::ptr::null(), other_handle);
                for handle in [handle, other_handle] {
                    execute(prepare(true, handle, None));
                    execute(prepare(true, handle, None));
                }
                let (lists, order) = prepare(true, handle, None);
                let mut left = crate::queue::Ahead::fixture_head(lists, order);
                let (lists, order) = prepare(true, handle, None);
                let mut same = crate::queue::Ahead::fixture_head(lists, order);
                assert!(!left.try_append(&mut same));
                execute(same.fixture_parts());
                let (lists, order) = prepare(true, other_handle, None);
                let mut right = crate::queue::Ahead::fixture_head(lists, order);
                assert!(left.try_append(&mut right));
                let merged = left.fixture_parts();
                assert_eq!(merged.1, [0, 1]);
                let before = crate::cardprofile::totals();
                execute(merged);
                assert_eq!(crate::cardprofile::totals()[0] - before[0], 1);
                crate::barriers::verify_ordered_targets(host, [(&a.texture, 255), (&b.texture, 255)]);
                println!("two independent render target submissions merged into one");
                break;
            }
            let other = Texture::with_flags(D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET);
            let mut other_descriptor = [0u64; 16];
            let other_handle = other_descriptor.as_mut_ptr() as u64;
            crate::descriptor::create_rtv(std::ptr::null(), other.0, std::ptr::null(), other_handle);
            assert!(crate::resource::host_copy(other.0).is_some());
            let heap = Texture(crate::descriptor::replay_view_heap());
            let inputs = [ProgramBuffer::new(), ProgramBuffer::new()];
            let outputs = [ProgramBuffer::new(), ProgramBuffer::new()];
            let sample = |eligible, variant: usize, value| {
                inputs[variant].write(value);
                inputs[1 - variant].write(value + 1);
                outputs[variant].write(0);
                let bindings = (heap.0, [inputs[variant].address(), inputs[1 - variant].address()], outputs[variant].address());
                let began = std::time::Instant::now();
                let work = prepare(eligible, [handle, other_handle][variant], Some(bindings));
                let elapsed = began.elapsed();
                let native = work.0[0].host().list.as_raw();
                let cached = work.0[0].host().program_replay.is_some();
                execute(work);
                if compute {
                    outputs[variant].check_output(value, value + 1);
                }
                (native, cached, elapsed)
            };

            assert!(!sample(true, 0, 20).1);
            let (sealed, cached, _) = sample(true, 0, 21);
            assert!(cached);
            assert_eq!(sample(true, 0, 22).0, sealed);
            assert!(!sample(true, 1, 30).1);
            let (alternate, cached, _) = sample(true, 1, 31);
            assert!(cached);
            assert_ne!(alternate, sealed);
            assert_eq!(sample(true, 1, 32).0, alternate);
            assert_eq!(sample(true, 0, 23).0, sealed);

            let mut sums = [std::time::Duration::ZERO; 2];
            for i in 0..6 {
                for (offset, eligible) in [false, true, true, false].into_iter().enumerate() {
                    let (native, cached, elapsed) = sample(eligible, 0, 40 + i * 4 + offset as u32);
                    assert_eq!(cached, eligible);
                    if eligible { assert_eq!(native, sealed); }
                    sums[usize::from(eligible)] += elapsed;
                }
            }

            inputs[0].replace_shadow();
            if compute {
                outputs[0].replace_shadow();
            }
            let (replacement, cached, _) = sample(true, 0, 95);
            assert!(cached);
            assert_ne!(replacement, sealed, "the same title address now names another GPU buffer");
            assert_eq!(sample(true, 0, 96).0, replacement);
            let bindings = (heap.0, [inputs[0].address(), inputs[1].address()], outputs[0].address());
            let pending = prepare(true, handle, Some(bindings));
            assert_eq!(pending.0[0].host().list.as_raw(), replacement);
            let second = prepare(true, handle, Some(bindings));
            assert_ne!(second.0[0].host().list.as_raw(), replacement);
            execute(pending);
            execute(second);
            if compute {
                outputs[0].check_output(96, 97);
            }
            if !compute {
                let a = crate::resource::host_copy(target.0).unwrap();
                let b = crate::resource::host_copy(other.0).unwrap();
                crate::barriers::verify_ordered_targets(host, [(&a.texture, 97), (&b.texture, 33)]);
            } else {
                let prepare_compute_cbv = |kind, value| {
                    inputs[0].write(value);
                    inputs[1].write(value + 1);
                    outputs[0].write(0);
                    let mut front = super::super::boxed(kind, std::ptr::null(), Made::Front);
                    let this: This = (&mut *front as *mut List).cast_const().cast();
                    thin::Front::fixture_compute_program(
                        this, kind, pipeline.0, heap.0,
                        [inputs[0].address(), inputs[1].address()], outputs[0].address(),
                    );
                    super::super::detach(&thin::submitted(&[this], true))
                };
                let execute_compute = |(lists, order): (Vec<super::super::Detached>, Vec<usize>)| {
                    host.execute_late(lists, order, crate::queues::COMPUTE, [0; 2]);
                    crate::host::settle_for_fence();
                };
                let want_compute = crate::queues::allocator_kind(true) == crate::allocators::COMPUTE;
                let first = prepare_compute_cbv(2, 110);
                assert_eq!(first.0[0].host().compute, want_compute);
                assert!(first.0[0].host().program_replay.is_none());
                execute_compute(first);
                outputs[0].check_output(110, 111);

                let admitted = prepare_compute_cbv(2, 112);
                let cbv_sealed = admitted.0[0].host().list.as_raw();
                assert_eq!(admitted.0[0].host().compute, want_compute);
                assert!(admitted.0[0].host().program_replay.is_some());
                execute_compute(admitted);
                outputs[0].check_output(112, 113);

                let hit = prepare_compute_cbv(2, 114);
                assert_eq!(hit.0[0].host().list.as_raw(), cbv_sealed);
                execute_compute(hit);
                outputs[0].check_output(114, 115);

                inputs[0].replace_shadow();
                let replaced = prepare_compute_cbv(2, 116);
                assert_ne!(replaced.0[0].host().list.as_raw(), cbv_sealed);
                execute_compute(replaced);
                outputs[0].check_output(116, 117);
            }
            println!("program rebind compute={compute} ops=32 prep_us {:.2} -> {:.2}",
                sums[0].as_secs_f64() * 1e6 / 12.0, sums[1].as_secs_f64() * 1e6 / 12.0);
        }
        assert!(unsafe { device.GetDeviceRemovedReason() }.is_ok());
        if let Some(info) = &info { verify_program_messages(info); }
    }

    fn verify_program_messages(info: &ID3D12InfoQueue) {
        let mut unexpected = 0;
        for i in 0..unsafe { info.GetNumStoredMessages() } {
            let mut size = 0;
            unsafe { info.GetMessage(i, None, &mut size) }.unwrap();
            let mut buffer = vec![0u64; size.div_ceil(8)];
            let message = buffer.as_mut_ptr().cast::<D3D12_MESSAGE>();
            unsafe { info.GetMessage(i, Some(message), &mut size) }.unwrap();
            let message = unsafe { &*message };
            let bytes = unsafe { std::slice::from_raw_parts(message.pDescription, message.DescriptionByteLength) };
            let text = String::from_utf8_lossy(bytes);
            // The readback allocator makes a capability query. The newer
            // SDK's advisory for that query does not concern recorded work.
            if message.ID.0 == 989
                && message.Severity == D3D12_MESSAGE_SEVERITY_WARNING
                && text.starts_with("ID3D12Device::CheckFeatureSupport is superseded")
            {
                continue;
            }
            unexpected += 1;
            eprintln!("D3D12 id={} severity={} {}", message.ID.0, message.Severity.0,
                text.trim_end_matches(char::from(0)));
        }
        assert_eq!(unexpected, 0);
    }

    #[test]
    #[ignore = "native title compute queue replay with graphics handoff"]
    fn bench_translated_async_queue() {
        use windows::Win32::Graphics::Direct3D::ID3DBlob;
        use windows::core::s;
        crate::host::wait_test_support::DEVICE.set(choose_device()).unwrap();
        crate::host::set_offline_probe(true);
        assert!(crate::queues::async_compute());
        assert!(crate::preserve_async());
        let host = crate::host::host().unwrap();
        let device = &host.device;
        let root: ID3D12RootSignature = unsafe {
            let mut blob: Option<ID3DBlob> = None;
            D3D12SerializeRootSignature(&D3D12_ROOT_SIGNATURE_DESC::default(), D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None).unwrap();
            let blob = blob.unwrap();
            device.CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize())).unwrap()
        };
        let cs = crate::host::compile("[numthreads(1,1,1)] void main() {}", s!("main"), s!("cs_5_0")).unwrap();
        let mut desc = D3D12_COMPUTE_PIPELINE_STATE_DESC { pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: cs.as_ptr().cast(), BytecodeLength: cs.len() }, ..Default::default() };
        let pso: ID3D12PipelineState = unsafe { let result = device.CreateComputePipelineState(&desc);
            std::mem::ManuallyDrop::drop(&mut desc.pRootSignature); result.unwrap() };
        let pipeline = Texture(crate::pipeline::fixture(crate::pipeline::host::HostPipeline {
            compute: true, mesh: false, pso_unk: pso.cast().ok(), pso, root: root.clone(), root_unk: root.cast().ok(),
            stages: Vec::new(), slots: 0, inputs: [].into(), input_ranges: [(0, 0); 32], rects: crate::pipeline::host::RectMode::None,
            name: "bench-async".into(), state: String::new(), samples: 1, sample_mask: u32::MAX, quad_stage: false,
            card_name: OnceLock::new(), group_base: None,
        }));
        let sources = [47u8, 213].map(|value| Texture::with_clear(D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, Some(f32::from(value) / 255.)));
        let targets = [Texture::with_flags(D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET),
            Texture::with_flags(D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET)];
        let info = device.cast::<ID3D12InfoQueue>().ok();
        if let Some(info) = &info { unsafe { info.ClearStoredMessages() }; }
        let init = host.new_list().unwrap();
        for (source, value) in sources.iter().zip([47u8, 213]) {
            let copy = crate::resource::host_copy(source.0).unwrap();
            let rtv = host.rtv(0, Some(&copy.texture), None);
            unsafe { init.list.ClearRenderTargetView(rtv, &[f32::from(value) / 255., 0., 0., 1.], None); }
            crate::barriers::title_transition(&init, source.0 as usize, u32::MAX, D3D12_RESOURCE_STATE_RENDER_TARGET.0 as u32,
                D3D12_RESOURCE_STATE_COPY_SOURCE.0 as u32);
        }
        init.note_gpu_work(); init.close(); host.execute(&[&init]);
        let prepare = |kind, target: usize, handoff| {
            let mut front = super::super::boxed(kind, std::ptr::null(), Made::Front);
            let this: This = (&mut *front as *mut List).cast_const().cast();
            thin::Front::fixture_async_program(this, pipeline.0, kind, targets[target].0, sources[target].0, handoff);
            super::super::detach(&thin::submitted(&[this], true))
        };
        let started = std::time::Instant::now();
        // Same pooled wrapper moves from direct to a native compute list.
        let direct = prepare(0, 0, false);
        assert!(direct.0.iter().all(|list| !list.host().compute));
        host.execute_late(direct.0, direct.1, crate::queues::GRAPHICS, [0; 2]);
        // The following compute queue has real work on both sides of a
        // direct-only texture transition. This uses the production relay.
        for target in 0..2 {
            let (lists, order) = prepare(2, target, true);
            let kinds: Vec<_> = order.iter().map(|&i| lists[i].host().compute).collect();
            assert_eq!(kinds, [true, false, true]);
            host.execute_late(lists, order, crate::queues::COMPUTE, [0; 2]);
        }
        crate::host::settle_for_fence();
        let a = crate::resource::host_copy_made(targets[0].0).unwrap();
        let b = crate::resource::host_copy_made(targets[1].0).unwrap();
        crate::barriers::verify_ordered_targets(host, [(&a.texture, 47), (&b.texture, 213)]);
        assert!(unsafe { device.GetDeviceRemovedReason() }.is_ok());
        if let Some(info) = &info { verify_program_messages(info); }
        println!("title compute queue: two compute/direct/compute groups, exact output; wall_ms={:.2}", started.elapsed().as_secs_f64() * 1000.);
    }

    #[test]
    #[ignore = "D3D12 image table replay benchmark (requires DXC)"]
    fn bench_translated_image_replay() {
        crate::host::wait_test_support::DEVICE.set(choose_device()).unwrap();
        crate::host::set_offline_probe(true);
        let host = crate::host::host().unwrap();
        let device = &host.device;
        let ps = image_shader("ps_6_6", "cbuffer Input: register(b0) { uint offset; };\nByteAddressBuffer words:register(t0);\nfloat main():SV_Target { Texture2D<float> image = ResourceDescriptorHeap[words.Load(offset / 8)]; return image.Load(int3(0,0,0)); }");
        let vs = image_shader("vs_6_6", "float4 main(uint n:SV_VertexID):SV_Position { return float4(n==2?3:-1,n==1?3:-1,0,1); }");
        let root = image_root(device, false);
        let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() };
        let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())), VS: code(&vs), PS: code(&ps),
            SampleMask: u32::MAX, RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID, CullMode: D3D12_CULL_MODE_NONE, ..Default::default() },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE, NumRenderTargets: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, ..Default::default()
        };
        desc.BlendState.RenderTarget[0].RenderTargetWriteMask = 15;
        desc.RTVFormats[0] = DXGI_FORMAT_R8_UNORM;
        let pso: ID3D12PipelineState = unsafe {
            let result = device.CreateGraphicsPipelineState(&desc);
            std::mem::ManuallyDrop::drop(&mut desc.pRootSignature);
            if result.is_err() && let Ok(info) = device.cast::<ID3D12InfoQueue>() { verify_program_messages(&info); }
            result.unwrap()
        };
        let pipeline = Texture(crate::pipeline::fixture(crate::pipeline::host::HostPipeline {
            compute: false, mesh: false, pso_unk: pso.cast().ok(), pso, root: root.clone(), root_unk: root.cast().ok(),
            stages: vec![crate::pipeline::replay_image_stage(false)], slots: 0, inputs: [].into(), input_ranges: [(0, 0); 32],
            rects: crate::pipeline::host::RectMode::None, name: "bench-image".into(), state: String::new(), samples: 1,
            sample_mask: u32::MAX, quad_stage: false, card_name: OnceLock::new(), group_base: None,
        }));
        let texture = || Texture::with_flags(D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET);
        let sources = [31u8, 197].map(|value| Texture::with_clear(D3D12_RESOURCE_STATE_RENDER_TARGET,
            D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, Some(f32::from(value) / 255.)));
        let info = device.cast::<ID3D12InfoQueue>().ok();
        if let Some(info) = &info { unsafe { info.ClearStoredMessages() }; }
        let init = host.new_list().unwrap();
        for (source, value) in sources.iter().zip([31u8, 197]) {
            let copy = crate::resource::host_copy(source.0).unwrap();
            let rtv = host.rtv(0, Some(&copy.texture), None);
            unsafe {
                init.list.ClearRenderTargetView(rtv, &[f32::from(value) / 255., 0., 0., 1.], None);
            }
            crate::barriers::title_transition(&init, source.0 as usize, u32::MAX, D3D12_RESOURCE_STATE_RENDER_TARGET.0 as u32,
                (D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE).0 as u32);
            init.keep(&copy.texture);
        }
        init.note_gpu_work(); init.close(); host.execute(&[&init]);
        let targets = [texture(), texture()];
        let mut descriptors = [[0u64; 16]; 2];
        let handles = descriptors.each_mut().map(|r| r.as_mut_ptr() as u64);
        for (&handle, target) in handles.iter().zip(&targets) {
            assert!(crate::resource::host_copy(target.0).is_some());
            crate::descriptor::create_rtv(std::ptr::null(), target.0, std::ptr::null(), handle);
        }
        let heap = Texture(crate::descriptor::replay_view_heap());
        let table = crate::descriptor::heap(heap.0).handle(0).unwrap();
        let mut layout = [0u32; 8];
        layout[2] = 1 | 1 << 24;
        let prepare = |eligible, target| {
            let mut front = super::super::boxed(0, std::ptr::null(), Made::Front);
            let this: This = (&mut *front as *mut List).cast_const().cast();
            thin::Front::fixture_image_program(this, pipeline.0, handles[target], heap.0, table, layout.as_ptr() as u64);
            super::super::detach(&thin::submitted(&[this], eligible))
        };
        let execute = |(lists, order): (Vec<super::super::Detached>, Vec<usize>)| {
            let runs: Vec<_> = order.iter().map(|&i| lists[i].host()).collect();
            host.execute(&runs); super::super::recycle(lists, &order);
        };
        let sample = |eligible, target| {
            let start = std::time::Instant::now();
            let parts = prepare(eligible, target);
            let elapsed = start.elapsed();
            let list = parts.0[0].host();
            let native = [Some(list.list.cast().unwrap())];
            assert_eq!(crate::host::Host::closed_residency(&[list], &native).is_some(),
                list.program_replay.is_some() && crate::residency::precise_waits());
            let result = (list.list.as_raw(), list.program_replay.is_some(), elapsed);
            execute(parts); result
        };
        let write = |source: usize| crate::descriptor::create_srv(std::ptr::null(), sources[source].0, std::ptr::null(), table);
        write(0);
        let stage = crate::pipeline::replay_image_stage(false);
        assert!(crate::draw::ProgramImageTable::capture(crate::descriptor::heap(heap.0), &stage.plan.tables[0], table,
            crate::tablefill::Described::Transient(layout.as_ptr() as u64)).is_some());
        sample(true, 0);
        let (sealed, cached, _) = sample(true, 0); assert!(cached);
        assert_eq!(sample(true, 0).0, sealed);
        let mut sums = [std::time::Duration::ZERO; 2];
        for _ in 0..6 {
            for eligible in [false, true, true, false] {
                let (id, cached, elapsed) = sample(eligible, 0);
                assert_eq!(cached, eligible); if eligible { assert_eq!(id, sealed); }
                sums[usize::from(eligible)] += elapsed;
            }
        }
        // Same title table address, different image: the native recording must be replaced.
        write(1);
        let (changed, cached, _) = sample(true, 0); assert!(cached); assert_ne!(changed, sealed);
        assert_eq!(sample(true, 0).0, changed);
        write(0);
        sample(true, 1);
        sample(true, 1);
        let a = prepare(true, 1); let b = prepare(true, 1);
        assert_ne!(a.0[0].host().list.as_raw(), b.0[0].host().list.as_raw());
        write(1); // The pending lists must continue to reference their private old image.
        execute(a); execute(b);
        let a = crate::resource::host_copy_made(targets[0].0).unwrap();
        let b = crate::resource::host_copy_made(targets[1].0).unwrap();
        crate::barriers::verify_ordered_targets(host, [(&a.texture, 197), (&b.texture, 31)]);
        assert!(unsafe { device.GetDeviceRemovedReason() }.is_ok());
        if let Some(info) = &info { verify_program_messages(info); }
        println!("image table replay ops=32 prep_us {:.2} -> {:.2}", sums[0].as_secs_f64() * 1e6 / 12., sums[1].as_secs_f64() * 1e6 / 12.);
    }

    #[test]
    #[ignore = "native D3D12 runtime replay benchmark"]
    fn bench_translated_texture_copy_replay() {
        crate::host::wait_test_support::DEVICE
            .set(choose_device())
            .unwrap();
        crate::host::set_offline_probe(true);
        let host = crate::host::host().expect("an enhanced-barrier D3D12 host");
        let dst = Texture::make(D3D12_RESOURCE_STATE_COPY_DEST);
        let src = Texture::make(D3D12_RESOURCE_STATE_COPY_SOURCE);
        let rebound = Texture::make(D3D12_RESOURCE_STATE_COPY_SOURCE);
        let execute = |(lists, order): (Vec<super::super::Detached>, Vec<usize>)| {
            let runs: Vec<_> = order.iter().map(|&i| lists[i].host()).collect();
            host.execute(&runs);
            super::super::recycle(lists, &order);
        };
        let info = host.device.cast::<ID3D12InfoQueue>().ok();
        if let Some(info) = &info {
            unsafe { info.ClearStoredMessages() };
        }
        execute(prepare(&dst, &src, true)); // Admit the repeated binding.
        let original = prepare(&dst, &src, true);
        let recorded = original.0[0].host();
        let key = recorded.replay.as_ref().expect("repeat admitted to cache");
        let collision = Copy {
            dst: dst.0,
            src: rebound.0,
            to: crate::resource::host_copy(dst.0).unwrap(),
            from: crate::resource::host_copy(rebound.0).unwrap(),
        };
        let collision = std::iter::repeat_n(collision, 128).collect::<Vec<_>>();
        assert!(!key.matches(key.hash, &collision));
        let native = recorded.list.as_raw();
        let overlapping = prepare(&dst, &src, true);
        let second_native = overlapping.0[0].host().list.as_raw();
        assert_ne!(second_native, native);
        execute(overlapping);
        execute(original);
        let hit = prepare(&dst, &src, true);
        assert!([native, second_native].contains(&hit.0[0].host().list.as_raw()));
        execute(hit);
        let rebound_list = prepare(&dst, &rebound, true);
        assert!(![native, second_native].contains(&rebound_list.0[0].host().list.as_raw()));
        execute(rebound_list);
        let hits_before = COUNTS[0].load(Relaxed);
        for replay in [false, true] {
            let mut prepared = std::time::Duration::ZERO;
            let start = std::time::Instant::now();
            for _ in 0..64 {
                let before_prepare = std::time::Instant::now();
                let work = prepare(&dst, &src, replay);
                prepared += before_prepare.elapsed();
                execute(work);
            }
            println!(
                "title replay enabled={replay} prepare_us={:.2} submit_and_wait_us={:.2}",
                prepared.as_secs_f64() * 1e6 / 64.0,
                start.elapsed().as_secs_f64() * 1e6 / 64.0
            );
        }
        assert_eq!(COUNTS[0].load(Relaxed) - hits_before, 64);
        let originals = crate::resource::host_copy(src.0).unwrap();
        let newer: Vec<_> = (0..MOST_IDLE)
            .map(|_| Texture::make(D3D12_RESOURCE_STATE_COPY_SOURCE))
            .collect();
        for texture in &newer {
            execute(prepare(&dst, texture, true));
            execute(prepare(&dst, texture, true));
        }
        let idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(idle.len(), MOST_IDLE);
        assert!(idle.iter().all(
            |Idle(list)| list.replay.as_ref().unwrap().bindings[0].1.as_ptr()
                != Arc::as_ptr(&originals)
        ));
        drop(idle);
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
        if let Some(info) = &info {
            let count = |severity| {
                let mut severity = severity;
                let mut filter = D3D12_INFO_QUEUE_FILTER::default();
                filter.AllowList.NumSeverities = 1;
                filter.AllowList.pSeverityList = &mut severity;
                // SAFETY: the filter and severity live for the API call. The queue copies the filter.
                unsafe {
                    info.PushRetrievalFilter(&filter).unwrap();
                    let count = info.GetNumStoredMessagesAllowedByRetrievalFilter();
                    info.PopRetrievalFilter();
                    count
                }
            };
            assert_eq!(
                count(D3D12_MESSAGE_SEVERITY_CORRUPTION) + count(D3D12_MESSAGE_SEVERITY_ERROR),
                0
            );
        }
        println!(
            "translated texture copies: 64/64 hits, rebinding, hash collision, separate pending list and eviction passed"
        );
    }
}

pub(super) fn report() {
    let [hits, recorded, fallback] = COUNTS.each_ref().map(|n| n.swap(0, Relaxed));
    if hits + recorded + fallback != 0 {
        tracing::info!(hits, recorded, fallback, "closed texture copy lists");
    }
}
