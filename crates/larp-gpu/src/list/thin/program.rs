//! Reuse native direct lists with immutable shader bindings. Mutable views,
//! root addresses, uploads, and ordered steps go through ordinary recording.

use super::*;
use crate::host::HostList;
use crate::pipeline::host::{HostPipeline, RectMode};
use crate::resource::HostTexture;
use std::sync::Weak;
use std::sync::atomic::AtomicUsize;
use windows::Win32::Graphics::Direct3D12::{ID3D12PipelineState, ID3D12RootSignature};
use windows::core::Interface;

pub(super) const MAX_WORDS: usize = 384;
const MOST_IDLE: usize = 8;
const MOST_LIVE: usize = 16;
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
        | TARGETS | COMPUTE_CONSTANTS | GRAPHICS_CONSTANTS)
        || matches!(op,
            n if n == Plain::SET_PIPELINE as u64 || n == Plain::DRAW as u64
                || n == Plain::DISPATCH as u64 || n == Plain::TOPOLOGY as u64
                || n == Plain::STENCIL_REF as u64 || n == Plain::DEPTH_BOUNDS as u64
                || n == Plain::GRAPHICS_CONSTANT as u64 || n == Plain::COMPUTE_CONSTANT as u64)
}

pub(crate) struct Key {
    hash: u64,
    words: Box<[u64]>,
    pso: ID3D12PipelineState,
    root: ID3D12RootSignature,
    targets: Box<[Weak<HostTexture>]>,
    separate_targets: bool,
}

impl Key {
    pub(crate) fn independent_of(&self, other: &Self) -> bool {
        self.separate_targets && other.separate_targets && self.targets.iter().all(|a| {
            other.targets.iter().all(|b| !Weak::ptr_eq(a, b))
        })
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, Relaxed);
    }
}

pub(super) struct Probe<'a> {
    hash: u64,
    words: &'a [u64],
    pipeline: &'a HostPipeline,
    targets: Vec<(This, Arc<HostTexture>)>,
    draws: u64,
    dispatches: u64,
}

fn stable(pipeline: &HostPipeline) -> bool {
    pipeline.slots == 0 && !pipeline.mesh && pipeline.rects == RectMode::None
        && pipeline.stages.iter().all(|s| {
            let plan = &s.plan;
            !plan.lists && !plan.memory && !plan.structures && plan.table_used.is_empty()
                && !s.walks_listed && !s.heap_structures
                && s.root_cbvs.is_empty() && s.root_srvs.is_empty() && s.root_uavs.is_empty()
                && s.translated().host.user_data.iter().all(|u| u.root == larp_shader::RootType::Constants)
        })
}

impl<'a> Probe<'a> {
    pub(super) fn resolve(kind: u32, stream: &'a [u64]) -> Option<Self> {
        if kind != 0 || !enabled() || crate::rr::ready() || crate::rr::gbuffer::active() {
            return None;
        }
        let mut words = stream;
        let mut title_pipeline = 0;
        let mut targets = Vec::new();
        let mut draws = 0;
        let mut dispatches = 0;
        while let Some((&header, rest)) = words.split_first() {
            let op = header & 0xffff;
            let (args, tail) = rest.split_at_checked((header >> 16) as usize)?;
            words = tail;
            match op {
                RESET => title_pipeline = args[0],
                CLOSE => break,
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
            || crate::pipeline::is_builder(this) || !stable(pipeline)
        {
            return None;
        }
        use std::hash::{BuildHasher, Hash, Hasher};
        let mut hash = crate::host::FastHash::default().build_hasher();
        stream.hash(&mut hash);
        pipeline.pso.as_raw().hash(&mut hash);
        Some(Self { hash: hash.finish(), words: stream, pipeline, targets, draws, dispatches })
    }

    pub(super) fn take(&self) -> Option<HostList> {
        let mut idle = held(&IDLE);
        let at = idle.iter().position(|Idle(host)| {
            let key = host.program_replay.as_ref().unwrap();
            key.hash == self.hash && key.words.as_ref() == self.words
                && key.pso == self.pipeline.pso && key.root == self.pipeline.root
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
        Some(Key {
            hash: self.hash,
            words: self.words.into(),
            pso: self.pipeline.pso.clone(),
            root: self.pipeline.root.clone(),
            targets: self.targets.iter().map(|(_, copy)| Arc::downgrade(copy)).collect(),
            separate_targets: self.targets.iter().all(|(title, _)| crate::resource::committed_texture(*title)),
        })
    }
}

pub(super) fn seal(back: This, key: Box<Key>) {
    // SAFETY: the drain completed this recording. The submitter owns its back.
    let list = unsafe { &mut *back.cast_mut().cast::<List>() };
    if let Some(host) = &mut list.host && host.has_gpu_work() {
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
    for (title, copy) in &probe.targets {
        host.uses(*title, copy, 0x4); // RENDER_TARGET, as for a translated draw.
    }
    host.note_gpu_work();
    host.used_pipeline(&probe.pipeline.name);
    super::super::replayed(probe.draws, probe.dispatches);
    recording.replay_done();
}

pub(crate) fn landed(host: HostList) {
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

