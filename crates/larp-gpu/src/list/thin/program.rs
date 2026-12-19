//! Reuse direct lists while their baked native bindings still address the same objects.

use super::*;
use crate::host::HostList;
use crate::pipeline::host::{HostPipeline, RectMode};
use crate::resource::HostTexture;
use std::sync::Weak;
use std::sync::atomic::AtomicUsize;
use windows::Win32::Graphics::Direct3D12::{ID3D12PipelineState, ID3D12RootSignature};
use windows::core::Interface;

use crate::descriptor::{self, host::HostHeap};
use crate::draw::{ProgramImageKey, ProgramImageTable, ReplayRoot};
use crate::pipeline::host::TablePlan;
use crate::tablefill::{self, Described};
use crate::shadow::Shadow;
use larp_shader::{ResourceType, RootType};
use larp_shader::emit::{SLOT_FAULTS, SLOT_MEMORY, SLOT_SHIFTS, SLOT_STRIDES, SLOT_TABLES, USER_VIEW_BIAS, sites};

const MAX_BINDINGS: usize = 16;

#[derive(Clone, Copy)]
enum Root {
    Table(u64, Described),
    Cbv(u64),
    View(u64, u64),
}

#[derive(Clone, Copy)]
enum Input<'a> {
    Sampler(Option<u32>),
    Table(&'a TablePlan),
    View(ReplayRoot),
}

struct View {
    root: ReplayRoot,
    address: u64,
    size: u64,
    gpu: u64,
    shadow: Arc<Shadow>,
}

#[derive(Default)]
struct Bindings {
    heaps: [Option<Arc<HostHeap>>; 2],
    view_heap: usize,
    samplers: Vec<(u32, u64, [u32; 4])>,
    views: Vec<View>,
    images: Vec<ProgramImageTable>,
    seq: u64,
}

impl Bindings {
    fn inputs(pipeline: &HostPipeline) -> Option<Vec<(u8, Input<'_>)>> {
        if pipeline.slots != 0 || pipeline.mesh || pipeline.rects != RectMode::None {
            return None;
        }
        let mut inputs = Vec::new();
        let image_tables = pipeline.stages.iter().any(|stage| stage.plan.lists);
        for s in &pipeline.stages {
            let t = s.translated();
            let plan = &s.plan;
            if plan.memory || plan.structures || s.walks_listed || s.heap_structures
                || plan.table_used.iter().any(|u| u.kind != ResourceType::Sampler && (!plan.lists || u.kind != ResourceType::Srv))
                || image_tables && !s.root_uavs.is_empty()
            {
                return None;
            }
            for u in &t.host.user_data {
                match u.root {
                    RootType::Constants => {}
                    RootType::Table if plan.lists && plan.tables.iter().any(|table| table.slot == u.slot) => {}
                    RootType::Table => inputs.push((u.slot, Input::Sampler(None))),
                    RootType::Other(USER_VIEW_BIAS) if s.root_srvs.iter().chain(&s.root_uavs)
                        .any(|&(slot, _)| slot == u.slot) => {}
                    _ => return None,
                }
            }
            if plan.lists {
                inputs.extend(plan.tables.iter().map(|table| (table.slot, Input::Table(table))));
            } else {
                inputs.extend(plan.table_used.iter().map(|u| (u.slot, Input::Sampler(Some(u.table_offset_dwords)))));
            }
            inputs.extend(s.root_cbvs.iter().map(|&(slot, _)| (slot, Input::View(ReplayRoot::Cbv))));
            for &(slot, _) in &s.root_srvs {
                if slot == SLOT_TABLES && plan.lists {
                    continue;
                }
                if matches!(slot, SLOT_MEMORY | SLOT_TABLES | SLOT_STRIDES | SLOT_SHIFTS)
                    || sites::is_rtas_slot(slot)
                {
                    return None;
                }
                inputs.push((slot, Input::View(ReplayRoot::Srv { biased: plan.biased(slot) })));
            }
            for &(slot, _) in &s.root_uavs {
                if matches!(slot, SLOT_FAULTS | sites::SLOT_RT_COUNTS) || crate::rt::is_positions_slot(slot) {
                    return None;
                }
                inputs.push((slot, Input::View(ReplayRoot::Uav { writes: t.stores })));
            }
            if inputs.len() > MAX_BINDINGS {
                return None;
            }
        }
        if !inputs.is_empty() && pipeline.stages.iter().any(|s| s.translated().replaced) {
            return None;
        }
        Some(inputs)
    }

    fn resolve(pipeline: &HostPipeline, stream: &[u64], has_bindings: bool) -> Option<Self> {
        let inputs = Self::inputs(pipeline)?;
        if !has_bindings {
            return inputs.is_empty().then(Self::default);
        }
        let seq = descriptor::stage::seq();
        let mut bindings = Self { seq, ..Self::default() };
        let mut titles = [None; 2];
        let mut set_heaps = false;
        let mut roots = [None; 256];
        let mut dirty = true;
        let mut words = stream;
        while let Some((&header, rest)) = words.split_first() {
            let op = header & 0xffff;
            let (args, tail) = rest.split_at_checked((header >> 16) as usize)?;
            words = tail;
            match op {
                HEAPS if !set_heaps => {
                    set_heaps = true;
                    for &raw in args.get(1..)? {
                        if raw != 0 {
                            let heap = descriptor::heap(raw as This);
                            titles[usize::from(heap.samplers())] = Some(heap);
                            if !heap.samplers() {
                                bindings.view_heap = raw as usize;
                            }
                        }
                    }
                    for (slot, title) in bindings.heaps.iter_mut().zip(titles) {
                        if let Some(title) = title {
                            *slot = Some(title.host_shared()?.clone());
                        }
                    }
                    dirty = true;
                }
                HEAPS => return None,
                TABLE | ROOT_VIEW => {
                    if (args[0] & 1 != 0) == pipeline.compute {
                        let slot = roots.get_mut((args[0] >> 32) as usize)?;
                        *slot = Some(if op == TABLE {
                            let handle = args[1];
                            let described = if args[0] & 2 != 0 {
                                Described::Transient(args[2])
                            } else if let Some(Root::Table(old, described)) = *slot && old == handle {
                                described
                            } else {
                                tablefill::unfilled(handle)
                            };
                            Root::Table(handle, described)
                        } else {
                            Root::View(args[1], args[2])
                        });
                        dirty = true;
                    }
                }
                COMPUTE_CONSTANTS | GRAPHICS_CONSTANTS => {
                    if (op == COMPUTE_CONSTANTS) == pipeline.compute {
                        if let Some(slot) = roots.get_mut(args[0] as u32 as usize) {
                            *slot = None;
                            dirty = true;
                        }
                    }
                }
                n if n == Plain::GRAPHICS_CONSTANT as u64 || n == Plain::COMPUTE_CONSTANT as u64 => {
                    if (n == Plain::COMPUTE_CONSTANT as u64) == pipeline.compute {
                        if let Some(slot) = roots.get_mut(args[0] as u32 as usize) {
                            *slot = None;
                            dirty = true;
                        }
                    }
                }
                n if n == Plain::COMPUTE_VIEW as u64 || n == Plain::GRAPHICS_VIEW as u64 => {
                    if (n == Plain::COMPUTE_VIEW as u64) == pipeline.compute {
                        let slot = roots.get_mut(args[0] as u32 as usize)?;
                        *slot = Some(Root::Cbv(args[1]));
                        dirty = true;
                    }
                }
                n if dirty && (n == Plain::DRAW as u64 || n == Plain::DISPATCH as u64) => {
                    for &(slot, input) in &inputs {
                        bindings.add(input, roots[usize::from(slot)]?, titles)?;
                    }
                    dirty = false;
                }
                _ => {}
            }
        }
        if bindings.images.is_empty() && pipeline.stages.iter().any(|stage| stage.plan.lists) {
            return None;
        }
        (bindings.views.is_empty() && bindings.images.is_empty() || seq == descriptor::stage::seq()).then_some(bindings)
    }

    fn add(&mut self, input: Input<'_>, root: Root, titles: [Option<&descriptor::Heap>; 2]) -> Option<()> {
        match (input, root) {
            (Input::Table(plan), Root::Table(table, described)) => {
                if let Some(heap) = titles[0].filter(|heap| heap.index(table).is_some()) {
                    let image = ProgramImageTable::capture(heap, plan, table, described)?;
                    if !self.images.iter().any(|old| old.same(&image)) {
                        self.images.push(image);
                    }
                } else {
                    self.add(Input::Sampler(None), root, titles)?;
                    for u in &plan.used {
                        if u.kind != ResourceType::Sampler {
                            return None;
                        }
                        self.add(Input::Sampler(Some(u.table_offset_dwords)), root, titles)?;
                    }
                }
            }
            (Input::Sampler(offset), Root::Table(table, _)) => {
                let heap = titles[1]?;
                if heap.index(table).is_none() || titles[0].is_some_and(|heap| heap.index(table).is_some()) {
                    return None;
                }
                let Some(offset) = offset else { return Some(()) };
                let handle = table.checked_add(u64::from(offset) * 4)?;
                let index = heap.index(handle)?;
                if heap.handle(index)? != handle || index >= self.heaps[1].as_ref()?.count() {
                    return None;
                }
                let entry = (index, handle, crate::descriptor::read_record::<4>(handle));
                if !self.samplers.contains(&entry) {
                    self.samplers.push(entry);
                }
            }
            (Input::View(ReplayRoot::Cbv), Root::Cbv(address)) => {
                if !self.views.iter().any(|view| (view.root, view.address, view.size) == (ReplayRoot::Cbv, address, 0)) {
                    let (shadow, gpu) = ReplayRoot::Cbv.resolve(address)?;
                    self.views.push(View { root: ReplayRoot::Cbv, address, size: 0, shadow, gpu });
                }
            }
            (Input::View(root), Root::View(address, size)) => {
                if matches!(root, ReplayRoot::Uav { .. }) && self.heaps[0].is_none() {
                    return None;
                }
                if !self.views.iter().any(|view| (view.root, view.address, view.size) == (root, address, size)) {
                    let (shadow, gpu) = root.resolve(address)?;
                    self.views.push(View { root, address, size, shadow, gpu });
                }
            }
            _ => return None,
        }
        (self.samplers.len() + self.views.len() + self.images.len() <= MAX_BINDINGS).then_some(())
    }

    fn apply(&self, list: &HostList, pipeline: &HostPipeline) {
        list.note_texture_scope(false);
        for (kind, heap) in self.heaps.iter().enumerate() {
            let Some(heap) = heap else { continue };
            list.keep(&heap.heap);
            let reads = kind == 1
                && !self.samplers.is_empty()
                && pipeline.stages.iter().any(|stage| stage.reads_title_heap(1));
            list.hold_title_heap(heap.clone(), reads);
        }
        #[cfg(not(feature = "diagnostics"))]
        if let Some(heap) = &self.heaps[1] {
            for &(index, handle, _) in &self.samplers {
                heap.mirror_sampler_fast(index, handle);
            }
        }
        for table in &self.images {
            table.use_textures(list);
        }
        for view in &self.views {
            view.root.refresh(list, &view.shadow, view.address, view.size);
        }
    }

    fn current(&self) -> bool {
        self.views.is_empty() && self.images.is_empty() || self.seq == descriptor::stage::seq()
    }
}

struct ViewKey {
    root: ReplayRoot,
    address: u64,
    size: u64,
    gpu: u64,
    shadow: Weak<Shadow>,
}

struct BindingKey {
    heaps: [Option<Weak<HostHeap>>; 2],
    samplers: Box<[(u32, u64, [u32; 4])]>,
    views: Box<[ViewKey]>,
    uavs: Vec<(u64, Weak<Shadow>)>,
    slots: Vec<u32>,
    images: Vec<ProgramImageKey>,
    image_slots: Vec<(u32, u32)>,
    image_scratch: Option<crate::host::Scratch>,
    view_heap: usize,
    seq: u64,
}

impl BindingKey {
    fn from(bindings: &Bindings) -> Self {
        let mut uavs = Vec::new();
        for view in &bindings.views {
            if matches!(view.root, ReplayRoot::Uav { .. }) && !uavs.iter().any(|&(address, _)| address == view.address) {
                uavs.push((view.address, Arc::downgrade(&view.shadow)));
            }
        }
        Self {
            heaps: bindings.heaps.each_ref().map(|heap| heap.as_ref().map(Arc::downgrade)),
            samplers: bindings.samplers.as_slice().into(),
            views: bindings.views.iter().map(|view| ViewKey {
                root: view.root, address: view.address, size: view.size, gpu: view.gpu,
                shadow: Arc::downgrade(&view.shadow),
            }).collect(),
            uavs,
            slots: Vec::new(),
            images: bindings.images.iter().map(ProgramImageTable::key).collect(),
            image_slots: Vec::new(),
            image_scratch: None,
            view_heap: bindings.view_heap,
            seq: bindings.seq,
        }
    }

    fn matches(&self, bindings: &Bindings) -> bool {
        self.heaps.iter().zip(&bindings.heaps).all(|(saved, current)| match (saved, current) {
            (Some(saved), Some(current)) => saved.as_ptr() == Arc::as_ptr(current),
            (None, None) => true,
            _ => false,
        }) && self.samplers.as_ref() == bindings.samplers.as_slice()
            && self.images.len() == bindings.images.len()
            && self.images.iter().zip(&bindings.images).all(|(key, table)| key.matches(table))
            && self.views.len() == bindings.views.len()
            && self.views.iter().zip(&bindings.views).all(|(saved, view)| {
                (saved.root, saved.address, saved.size, saved.gpu) == (view.root, view.address, view.size, view.gpu)
                    && saved.shadow.as_ptr() == Arc::as_ptr(&view.shadow)
            })
    }

    fn landed(&mut self) {
        let first_use = !self.uavs.is_empty();
        self.uavs.clear();
        if first_use && let Some(heap) = self.heaps[0].as_ref().and_then(Weak::upgrade) {
            for &slot in &self.slots {
                heap.unpin_replay_uav(slot);
            }
        }
    }

    fn seal(&mut self, state: &mut crate::draw::State) -> bool {
        if (!self.views.is_empty() || !self.images.is_empty()) && self.seq != descriptor::stage::seq() {
            return false;
        }
        if self.uavs.is_empty() {
            return true;
        }
        let Some(heap) = self.heaps[0].as_ref().and_then(Weak::upgrade) else {
            return false;
        };
        let Some(slots) = state.take_replay_uavs(self.view_heap, &self.uavs) else {
            return false;
        };
        self.slots = slots;
        drop(heap);
        true
    }
}

impl Drop for BindingKey {
    fn drop(&mut self) {
        if let Some(heap) = self.heaps[0].as_ref().and_then(Weak::upgrade) {
            for &(first, count) in &self.image_slots {
                heap.release(first, count);
            }
            for &slot in &self.slots {
                heap.release(slot, 1);
            }
        }
    }
}

pub(super) const MAX_WORDS: usize = 1024;
const MOST_IDLE: usize = 16;
const MOST_LIVE: usize = 32;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static SEEN: [AtomicU64; 128] = [const { AtomicU64::new(0) }; 128];

struct Idle(HostList);
// SAFETY: only closed, completed host lists are shared through the cache.
unsafe impl Send for Idle {}
static IDLE: Mutex<Vec<Idle>> = Mutex::new(Vec::new());

pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        if cfg!(feature = "diagnostics") || !crate::host::late()
            || !crate::enabled_by_default("DAIRI_CLOSED_PROGRAM_LISTS")
        {
            return false;
        }
        crate::pressure::on_pressure(|pressed| {
            if pressed {
                let idle = std::mem::take(&mut *held(&IDLE));
                drop(idle);
            }
            0
        });
        true
    }) && !crate::pressure::pressed()
}

pub(super) fn packet(op: u64) -> bool {
    matches!(op, RESET | CLOSE | VIEWPORTS | SCISSORS | BLEND_FACTOR
        | TARGETS | COMPUTE_CONSTANTS | GRAPHICS_CONSTANTS | HEAPS | TABLE | ROOT_VIEW)
        || matches!(op,
            n if n == Plain::SET_PIPELINE as u64 || n == Plain::DRAW as u64
                || n == Plain::DISPATCH as u64 || n == Plain::TOPOLOGY as u64
                || n == Plain::STENCIL_REF as u64 || n == Plain::DEPTH_BOUNDS as u64
                || n == Plain::GRAPHICS_CONSTANT as u64 || n == Plain::COMPUTE_CONSTANT as u64
                || n == Plain::GRAPHICS_VIEW as u64 || n == Plain::COMPUTE_VIEW as u64)
}

pub(crate) struct Key {
    kind: u32,
    hash: u64,
    words: Box<[u64]>,
    pso: ID3D12PipelineState,
    root: ID3D12RootSignature,
    targets: Box<[Weak<HostTexture>]>,
    bindings: BindingKey,
    separate_targets: bool,
}

impl Key {
    pub(crate) fn independent_of(&self, other: &Self) -> bool {
        self.separate_targets && other.separate_targets
            && self.targets.iter().all(|a| {
                other.targets.iter().all(|b| !Weak::ptr_eq(a, b))
                    && other.bindings.images.iter().all(|img| !img.references_texture(a))
            })
            && other.targets.iter().all(|b| {
                self.bindings.images.iter().all(|img| !img.references_texture(b))
            })
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, Relaxed);
    }
}

pub(super) struct Probe<'a> {
    kind: u32,
    hash: u64,
    words: &'a [u64],
    pipeline: &'a HostPipeline,
    targets: Vec<(This, Arc<HostTexture>)>,
    bindings: Bindings,
    draws: u64,
    dispatches: u64,
}

impl<'a> Probe<'a> {
    pub(super) fn resolve(kind: u32, stream: &'a [u64]) -> Option<Self> {
        if (kind != 0 && kind != 2) || !enabled() || crate::rr::ready() || crate::rr::gbuffer::active() {
            return None;
        }
        let mut words = stream;
        let mut title_pipeline = 0;
        let mut targets = Vec::new();
        let mut draws = 0;
        let mut has_bindings = false;
        let mut dispatches = 0;
        while let Some((&header, rest)) = words.split_first() {
            let op = header & 0xffff;
            let (args, tail) = rest.split_at_checked((header >> 16) as usize)?;
            words = tail;
            match op {
                RESET => title_pipeline = args[0],
                CLOSE => break,
                VIEWPORTS | SCISSORS | BLEND_FACTOR | TARGETS | GRAPHICS_CONSTANTS if kind == 2 => {
                    return None;
                }
                n if kind == 2 && (n == Plain::DRAW as u64
                    || n == Plain::TOPOLOGY as u64
                    || n == Plain::STENCIL_REF as u64
                    || n == Plain::DEPTH_BOUNDS as u64
                    || n == Plain::GRAPHICS_CONSTANT as u64
                    || n == Plain::GRAPHICS_VIEW as u64) =>
                {
                    return None;
                }
                n if n == Plain::SET_PIPELINE as u64 => {
                    if title_pipeline != 0 && title_pipeline != args[0] {
                        return None;
                    }
                    title_pipeline = args[0];
                }
                TARGETS => {
                    if !targets.is_empty() || draws != 0 || args[2] != 0 {
                        return None;
                    }
                    let count = args[0] as usize;
                    for i in 0..count {
                        if args[1] & (1 << i) == 0 {
                            return None;
                        }
                        let record = crate::descriptor::rtv_record(args[3 + i * RECORD..].as_ptr() as u64)?;
                        let texture = crate::resource::host_copy_made(record.resource)?;
                        if texture.rest().is_some() {
                            return None;
                        }
                        targets.push((record.resource, texture));
                    }
                }
                n if n == Plain::TOPOLOGY as u64 => {
                    // Console-only topologies may depend on CPU-expanded vertices.
                    if !(1..=5).contains(&args[0]) {
                        return None;
                    }
                }
                n if n == Plain::DRAW as u64 => {
                    if title_pipeline == 0 || targets.is_empty() {
                        return None;
                    }
                    draws += 1;
                }
                n if n == Plain::DISPATCH as u64 => {
                    if title_pipeline == 0 {
                        return None;
                    }
                    dispatches += 1;
                }
                TABLE | ROOT_VIEW => {
                    if kind == 2 && args[0] & 1 == 0 {
                        return None;
                    }
                    has_bindings = true;
                }
                HEAPS => has_bindings = true,
                n if n == Plain::COMPUTE_VIEW as u64 || n == Plain::GRAPHICS_VIEW as u64 => {
                    has_bindings = true;
                }
                _ if packet(op) => {}
                _ => return None,
            }
        }
        if draws + dispatches < 2 || (draws != 0 && dispatches != 0)
            || (dispatches != 0 && !targets.is_empty())
        {
            return None;
        }
        let this = title_pipeline as This;
        let pipeline = crate::pipeline::peek_host_pipeline(this)?;
        if pipeline.compute != (dispatches != 0) || crate::pipeline::is_skipped(this)
            || crate::pipeline::is_builder(this)
        {
            return None;
        }
        use std::hash::{BuildHasher, Hash, Hasher};
        let mut hash = crate::host::FastHash::default().build_hasher();
        kind.hash(&mut hash);
        stream.hash(&mut hash);
        pipeline.pso.as_raw().hash(&mut hash);
        let bindings = Bindings::resolve(pipeline, stream, has_bindings)?;
        Some(Self { kind, hash: hash.finish(), words: stream, pipeline, targets, bindings, draws, dispatches })
    }

    pub(super) fn take(&self, recording: &Recording) -> Option<HostList> {
        if !self.bindings.current() {
            return None;
        }
        // SAFETY: this recording has not handed over a chunk yet; submitter owns its back.
        let back = unsafe { &*recording.replay_back().cast::<List>() };
        let want_compute = back.host.as_ref()?.compute;
        let mut idle = held(&IDLE);
        let at = idle.iter().position(|Idle(host)| {
            let key = host.program_replay.as_ref().unwrap();
            host.compute == want_compute && key.kind == self.kind
                && key.hash == self.hash && key.words.as_ref() == self.words
                && key.pso == self.pipeline.pso && key.root == self.pipeline.root
                && key.bindings.matches(&self.bindings)
                && key.targets.len() == self.targets.len()
                && key.targets.iter().zip(&self.targets).all(|(saved, (_, current))| {
                    saved.as_ptr() == Arc::as_ptr(current)
                })
        })?;
        Some(idle.swap_remove(at).0)
    }

    pub(super) fn admit(&self) -> Option<Key> {
        let hash = self.hash | 1;
        if SEEN[hash as usize % SEEN.len()].swap(hash, Relaxed) != hash {
            return None;
        }
        LIVE.fetch_update(Relaxed, Relaxed, |n| (n < MOST_LIVE).then_some(n + 1)).ok()?;
        let bindings = BindingKey::from(&self.bindings);
        let separate_targets = self.kind == 0
            && !self.targets.is_empty()
            && self.bindings.views.iter().all(|v| !matches!(v.root, ReplayRoot::Uav { .. }))
            && bindings.uavs.is_empty()
            && self.targets.iter().all(|(title, _)| crate::resource::committed_texture(*title));
        Some(Key {
            kind: self.kind,
            hash: self.hash,
            words: self.words.into(),
            pso: self.pipeline.pso.clone(),
            root: self.pipeline.root.clone(),
            targets: self.targets.iter().map(|(_, copy)| Arc::downgrade(copy)).collect(),
            bindings,
            separate_targets,
        })
    }
}

pub(super) fn prepare(recording: &Recording, key: &Key) {
    if key.bindings.images.is_empty() {
        return;
    }
    let back = recording.replay_back();
    // SAFETY: the front has kept the whole stream and has not queued it yet.
    let list = unsafe { &*back.cast::<List>() };
    held(&list.state).record_program_images();
}

pub(super) fn seal(back: This, mut key: Box<Key>) {
    // SAFETY: the drain completed this recording. The submitter owns its back.
    let list = unsafe { &mut *back.cast_mut().cast::<List>() };
    if let Some(host) = &mut list.host && host.has_gpu_work()
    {
        let mut state = held(&list.state);
        if !key.bindings.seal(&mut state) {
            return;
        }
        if !key.bindings.images.is_empty() {
            if host.scratch_kept() > 4 << 20 {
                return;
            }
            let Some(slots) = state.take_program_images(key.bindings.view_heap, &key.bindings.images) else { return };
            key.bindings.image_slots = slots;
            key.bindings.image_scratch = Some(host.take_program_scratch());
        }
        // Keep native commands separate from maintenance appended by submit.
        host.finish_pending_close();
        host.program_replay = Some(key);
    }
}

pub(super) fn install(recording: &Recording, host: HostList, probe: &Probe<'_>) {
    let back = recording.replay_back();
    // SAFETY: this recording has not handed over a chunk.
    let list = unsafe { &mut *back.cast_mut().cast::<List>() };
    if let Some(spare) = list.host.replace(host) {
        super::super::keep_idle(spare);
    }
    super::super::reset_bookkeeping(back);
    let list = unsafe { &*back.cast::<List>() };
    list.state.lock().unwrap_or_else(|e| e.into_inner()).reset(std::ptr::null());
    let host = list.host.as_ref().unwrap();
    probe.bindings.apply(host, &probe.pipeline);
    for (title, copy) in &probe.targets {
        host.uses(*title, copy, 0x4); // RENDER_TARGET, as for a translated draw.
    }
    host.note_gpu_work();
    host.used_pipeline(&probe.pipeline.name);
    super::super::replayed(probe.draws, probe.dispatches);
    recording.replay_done();
}

pub(crate) fn landed(mut host: HostList) {
    host.program_replay.as_mut().unwrap().bindings.landed();
    host.clear_replay();
    let evicted = {
        let mut idle = held(&IDLE);
        if crate::pressure::pressed() {
            return;
        }
        let evicted = (idle.len() == MOST_IDLE).then(|| idle.remove(0));
        idle.push(Idle(host));
        evicted
    };
    drop(evicted);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_admits_root_cbv_opcodes() {
        assert!(packet(Plain::COMPUTE_VIEW as u64));
        assert!(packet(Plain::GRAPHICS_VIEW as u64));
    }

    #[test]
    fn binding_key_rejects_mutated_sampler_descriptor_words() {
        let mut current = Bindings::default();
        current.samplers.push((3, 0x1000, [1, 2, 3, 4]));
        let saved = BindingKey::from(&current);
        assert!(saved.matches(&current));

        current.samplers[0].2[2] ^= 1;
        assert!(!saved.matches(&current));
    }
}

