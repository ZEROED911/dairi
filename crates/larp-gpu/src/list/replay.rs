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
        if !crate::enabled_by_default("DAIRI_CLOSED_COPY_LISTS") {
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
    let back = recording.replay_back();
    // SAFETY: no chunks have reached this back list and the submitter owns it.
    let list = unsafe { &mut *back.cast_mut().cast::<List>() };
    if let Some(hit) = hit {
        if let Some(spare) = list.host.replace(hit) {
            super::keep_idle(spare);
        }
    } else if !list
        .host
        .as_mut()
        .is_some_and(|host| open(host, key, &copies))
    {
        COUNTS[2].fetch_add(1, Relaxed);
        return false;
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

fn open(host: &mut HostList, hash: usize, copies: &[Copy]) -> bool {
    let Some(device) = crate::host::host().map(|h| &h.device) else {
        return false;
    };
    if host.compute
        || LIVE
            .fetch_update(Relaxed, Relaxed, |live| {
                (live < MOST_LIVE).then_some(live + 1)
            })
            .is_err()
    {
        return false;
    }
    // SAFETY: this allocator will belong to a single recording and never be reset.
    let allocator = unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) };
    let Ok(allocator) = allocator else {
        LIVE.fetch_sub(1, Relaxed);
        return false;
    };
    let recording = Recording {
        _allocator: allocator,
        hash,
        bindings: copies
            .iter()
            .map(|copy| (Arc::downgrade(&copy.to), Arc::downgrade(&copy.from)))
            .collect(),
    };
    host.release();
    // SAFETY: the back list is closed, detached from previous work, and the allocator is fresh.
    if unsafe { host.list.Reset(&recording._allocator, None) }.is_err() {
        return false;
    }
    host.replay = Some(recording);
    true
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
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            let mut texture = std::ptr::null();
            assert_eq!(
                crate::resource::create_committed(
                    std::ptr::null(),
                    (&raw const heap).cast(),
                    0,
                    (&raw const desc).cast(),
                    state.0 as u32,
                    std::ptr::null(),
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
