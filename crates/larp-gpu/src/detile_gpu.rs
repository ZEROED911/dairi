//! GPU detiling of addressable, non-XOR streamed block-compressed mips.

use larp_formats::texture::{Dimension, Layout, Swizzle};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use windows::Win32::Graphics::Direct3D12::*;
use windows::core::s;

use crate::hostmem::Pool;

const PARAM_COUNT: usize = 27;

const SHADER: &str = r#"
cbuffer Params : register(b0) {
    uint width, height, row_pitch, bpe;
    uint block_w_log2, block_h_log2, blocks_per_row, block_bytes;
    uint x0, x1, x2, x3, x4, x5, x6, x7;
    uint y0, y1, y2, y3, y4, y5, y6, y7;
    uint tail_x, tail_y, source_base;
};
ByteAddressBuffer tiled : register(t0);
RWByteAddressBuffer out_bytes : register(u0);
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint x = id.x, y = id.y;
    if (x >= width || y >= height) return;
    uint ox = x, oy = y;
    x += tail_x;
    y += tail_y;
    uint src = (((y >> block_h_log2) * blocks_per_row) + (x >> block_w_log2)) * block_bytes;
    src |= ((x & 1) != 0 ? x0 : 0) | ((x & 2) != 0 ? x1 : 0);
    src |= ((x & 4) != 0 ? x2 : 0) | ((x & 8) != 0 ? x3 : 0);
    src |= ((x & 16) != 0 ? x4 : 0) | ((x & 32) != 0 ? x5 : 0);
    src |= ((x & 64) != 0 ? x6 : 0) | ((x & 128) != 0 ? x7 : 0);
    src |= ((y & 1) != 0 ? y0 : 0) | ((y & 2) != 0 ? y1 : 0);
    src |= ((y & 4) != 0 ? y2 : 0) | ((y & 8) != 0 ? y3 : 0);
    src |= ((y & 16) != 0 ? y4 : 0) | ((y & 32) != 0 ? y5 : 0);
    src |= ((y & 64) != 0 ? y6 : 0) | ((y & 128) != 0 ? y7 : 0);
    src -= source_base;
    uint dst = oy * row_pitch + ox * bpe;
    if (bpe == 8) out_bytes.Store2(dst, tiled.Load2(src));
    else out_bytes.Store4(dst, tiled.Load4(src));
}
"#;

struct Pass {
    root: ID3D12RootSignature,
    pipeline: ID3D12PipelineState,
}

static PASS: OnceLock<Option<Pass>> = OnceLock::new();

/// A scratch buffer is reused only after every command holding it finishes.
const SCRATCH_BYTES: u64 = 8 * 1024 * 1024;
struct Scratch<T> {
    buffer: T,
    used: AtomicU64,
}
// A burst of high-detail textures used to allocate an unlimited number of
// default-heap buffers on storage workers, then release them on the next
// burst. Driver work there can block command recording for hundreds of ms.
// Keep a small reusable pool. Overflow is detiled on the requesting CPU
// worker, which already has the complete source data.
//
// Two 8 MiB arenas were too few for a driving burst: the overflow went to
// CPU detiling of road and vehicle levels on the streaming workers. The
// bound now follows the card's memory ([`scratch_arenas`]): 32-64 MiB of
// scratch, made only as bursts need it and reused after.
const SCRATCH_ARENAS_LEAST: usize = 4;

/// The scratch arenas allowed with a card memory budget of `budget` bytes:
/// 4 under 11 GiB (8-10 GB cards), 6 under 14 GiB (12 GB), 8 from there
/// (16 GB and more). With no budget known yet, the least.
fn scratch_arenas(budget: Option<u64>) -> usize {
    const GIB: u64 = 1 << 30;
    match budget {
        Some(b) if b >= 14 * GIB => 8,
        Some(b) if b >= 11 * GIB => 6,
        _ => SCRATCH_ARENAS_LEAST,
    }
}

/// [`scratch_arenas`] for this card, settled at the first look that knows
/// its budget.
fn scratch_most() -> usize {
    static MOST: OnceLock<usize> = OnceLock::new();
    if let Some(most) = MOST.get() {
        return *most;
    }
    match crate::cardmem::figures() {
        Some(f) => *MOST.get_or_init(|| {
            let most = scratch_arenas(Some(f.budget));
            tracing::info!(
                arenas = most,
                mib_each = SCRATCH_BYTES >> 20,
                "GPU mip detile: scratch arenas at most"
            );
            most
        }),
        None => SCRATCH_ARENAS_LEAST,
    }
}

/// Pieces detiled by compute and on the CPU, and why a piece eligible by
/// its caller went to the CPU: [`DETILES`] indexes.
pub(crate) const GPU: usize = 0;
pub(crate) const CPU: usize = 1;
const DECLINED_OFF: usize = 2;
const DECLINED_LAYOUT: usize = 3;
const DECLINED_SCRATCH: usize = 4;
const DECLINED_UPLOAD: usize = 5;
/// Pieces the CPU detiled without compute being asked (the session
/// summary's `cpu_detiles_*`, [`cpu_reasons`]): a loaded texture's (its
/// detile keeps the upload memory for the title's level reads), a piece the
/// title also reads on the CPU, and of those asked, ones too small, in a mip
/// tail, of a format the pass has not, or whose footprint is not the mip's.
pub(crate) const CPU_LOADED: usize = 6;
pub(crate) const CPU_READ: usize = 7;
const CPU_SMALL: usize = 8;
const CPU_TAIL: usize = 9;
static WIDE_PIECES: AtomicU64 = AtomicU64::new(0);
static TAIL_BYTES_SAVED: AtomicU64 = AtomicU64::new(0);

pub(crate) fn tail_bytes_saved() -> u64 {
    TAIL_BYTES_SAVED.load(Ordering::Relaxed)
}

pub(crate) fn wide_pieces() -> u64 {
    WIDE_PIECES.load(Ordering::Relaxed)
}
const CPU_FORMAT: usize = 10;
pub(crate) const CPU_FOOTPRINT: usize = 11;
static DETILES: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];

/// The CPU's detiles of streamed pieces, timed: nanoseconds and pieces
/// since the start ([`cpu_timed`]).
static CPU_TIMED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The CPU detiled `pieces` streamed pieces in `ns` nanoseconds.
pub(crate) fn cpu_timed(ns: u64, pieces: u64) {
    CPU_TIMED[0].fetch_add(ns, Ordering::Relaxed);
    CPU_TIMED[1].fetch_add(pieces, Ordering::Relaxed);
}

/// The CPU's measured microseconds a streamed piece so far (`None` before
/// the first timed one).
pub(crate) fn cpu_us_a_piece() -> Option<f64> {
    let [ns, pieces] = [0, 1].map(|i| CPU_TIMED[i].load(Ordering::Relaxed));
    (pieces > 0).then(|| ns as f64 / 1e3 / pieces as f64)
}

/// A streamed piece went to compute ([`GPU`]) or the CPU ([`CPU`]).
pub(crate) fn count(which: usize) {
    DETILES[which].fetch_add(1, Ordering::Relaxed);
}

/// Pieces detiled by compute and by the CPU since the start, and the
/// `prepare` declines for want of scratch (the session summary).
pub(crate) fn totals() -> [u64; 3] {
    [GPU, CPU, DECLINED_SCRATCH].map(|i| DETILES[i].load(Ordering::Relaxed))
}

/// Of the CPU's pieces since the start, why each went there: loaded, read
/// by the title on the CPU, small, in a tail, format, footprint, and
/// another layout (linear, pipe or bank XOR, thick, multisampled).
pub(crate) fn cpu_reasons() -> [u64; 7] {
    [
        CPU_LOADED,
        CPU_READ,
        CPU_SMALL,
        CPU_TAIL,
        CPU_FORMAT,
        CPU_FOOTPRINT,
        DECLINED_LAYOUT,
    ]
    .map(|i| DETILES[i].load(Ordering::Relaxed))
}

struct ScratchPool<T> {
    arenas: Vec<Arc<Scratch<T>>>,
    creating: bool,
}

impl<T> ScratchPool<T> {
    const fn new() -> Self {
        Self {
            arenas: Vec::new(),
            creating: false,
        }
    }
}

static SCRATCH: Mutex<ScratchPool<ID3D12Resource>> = Mutex::new(ScratchPool::new());

fn output_buffer(
    bytes: u64,
    make: impl FnOnce(u64) -> Option<ID3D12Resource>,
) -> Option<(ID3D12Resource, u64, Arc<Scratch<ID3D12Resource>>)> {
    output_buffer_in(&SCRATCH, bytes, scratch_most(), make)
}

fn output_buffer_in<T: Clone>(
    scratch: &Mutex<ScratchPool<T>>,
    bytes: u64,
    most: usize,
    make: impl FnOnce(u64) -> Option<T>,
) -> Option<(T, u64, Arc<Scratch<T>>)> {
    let len = bytes.checked_next_multiple_of(512)?;
    if len == 0 || len > SCRATCH_BYTES {
        return None;
    }
    let mut pool = scratch.lock().unwrap_or_else(|e| e.into_inner());
    for arena in &pool.arenas {
        // The pool is the only owner once all submitted work has retired.
        // Only this lock can hand out a new reservation on an idle arena.
        let at = if Arc::strong_count(arena) == 1 {
            0
        } else {
            arena.used.load(Ordering::Relaxed)
        };
        if at + len <= SCRATCH_BYTES {
            arena.used.store(at + len, Ordering::Relaxed);
            return Some((arena.buffer.clone(), at, arena.clone()));
        }
    }
    if pool.creating || pool.arenas.len() >= most {
        return None;
    }
    pool.creating = true;
    drop(pool);
    let buffer = make(SCRATCH_BYTES);
    let mut pool = scratch.lock().unwrap_or_else(|e| e.into_inner());
    pool.creating = false;
    let arena = Arc::new(Scratch {
        buffer: buffer?,
        used: AtomicU64::new(len),
    });
    pool.arenas.push(arena.clone());
    Some((arena.buffer.clone(), 0, arena))
}

fn pass() -> Option<&'static Pass> {
    PASS.get_or_init(|| {
        let made = make_pass();
        if let Err(e) = &made {
            tracing::warn!(error = %e, "GPU mip detile unavailable; using CPU detile");
        }
        made.ok()
    })
    .as_ref()
}

fn make_pass() -> windows::core::Result<Pass> {
    let host = crate::host::host().ok_or_else(windows::core::Error::empty)?;
    make_pass_for(&host.device)
}

fn make_pass_for(device: &ID3D12Device) -> windows::core::Result<Pass> {
    let params = [
        crate::host::root_param_constants(0, PARAM_COUNT as u32),
        crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, 0),
        crate::host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 0),
    ];
    let root = crate::host::root_signature_from_params(device, &params)?;
    // SAFETY: the descriptions and compiled bytes live through their calls.
    unsafe {
        let code = crate::host::compile(SHADER, s!("main"), s!("cs_5_1"))?;
        let pipeline = device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: code.as_ptr().cast(),
                BytecodeLength: code.len(),
            },
            ..Default::default()
        })?;
        Ok(Pass { root, pipeline })
    }
}

/// Whether GPU detiling is on: `LARP_GPU_DETILE=0` (or `off`) is the
/// kill-switch and keeps every mip on the CPU detile path. Read once; the
/// switch is runtime-only and never enters a shader-cache key (the shader
/// here is an internal FXC `cs_5_1` helper, not a title pipeline).
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("LARP_GPU_DETILE"))
}

/// The source upload and scratch output must live until the mip send finishes.
#[derive(Clone)]
pub(crate) struct Prepared {
    pub raw: ID3D12Resource,
    pub raw_at: u64,
    pub output: ID3D12Resource,
    output_at: u64,
    _scratch: Arc<Scratch<ID3D12Resource>>,
    pub footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    params: [u32; PARAM_COUNT],
}

impl Prepared {
    pub(crate) fn scratch_hold(&self) -> impl Send + 'static {
        self._scratch.clone()
    }
}

// SAFETY: D3D12 resources are free-threaded; the source mapping is copied before publication.
unsafe impl Send for Prepared {}

pub(crate) fn prepare(
    layout: &Layout,
    mip: u32,
    source: &[u8],
    mut footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    output_bytes: u64,
) -> Option<Prepared> {
    let declined = |why: usize| {
        DETILES[why].fetch_add(1, Ordering::Relaxed);
        None
    };
    if !enabled() {
        return declined(DECLINED_OFF);
    }
    if let Some(why) = unsupported(layout, mip) {
        return declined(why);
    }
    if pass().is_none() {
        return declined(DECLINED_OFF);
    }
    let host = crate::host::host()?;
    let mut params = parameters(layout, mip, footprint.Footprint.RowPitch)?;
    let row_bytes = u64::from(params[0]) * u64::from(params[3]);
    let last_row = u64::from(params[1].checked_sub(1)?) * u64::from(params[2]);
    if row_bytes > u64::from(params[2]) || last_row.checked_add(row_bytes)? > output_bytes {
        return declined(CPU_FOOTPRINT);
    }
    let extent = source.len();
    let source = select_source(layout, mip, source, &mut params, tail_window_enabled())?;
    let Some((output, output_at, scratch)) =
        output_buffer(output_bytes, |size| host.uav_buffer(Pool::Streamed, size))
    else {
        return declined(DECLINED_SCRATCH);
    };
    let Some((raw, raw_at, data)) = crate::texevents::upload_memory(source.len() as u64) else {
        return declined(DECLINED_UPLOAD);
    };
    // SAFETY: upload_memory maps at least source.len() writable bytes at data.
    unsafe { std::ptr::copy_nonoverlapping(source.as_ptr(), data, source.len()) };
    if layout.mips[mip as usize].tail.is_some() {
        TAIL_BYTES_SAVED.fetch_add((extent - source.len()) as u64, Ordering::Relaxed);
    }
    footprint.Offset = output_at;
    if unsupported_for(layout, mip, false).is_some() {
        WIDE_PIECES.fetch_add(1, Ordering::Relaxed);
    }
    Some(Prepared {
        raw,
        raw_at,
        output,
        output_at,
        _scratch: scratch,
        footprint,
        params,
    })
}

fn tail_window_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("DAIRI_DETILE_TAIL_WINDOW"))
}

/// The fixed and possible output bits of one coordinate interval. Each
/// coordinate's low bits can change up to its first differing prefix bit.
fn address_bits(start: u32, end: u32, terms: &[u32]) -> (u32, u32) {
    let variable = u32::MAX.checked_shr((start ^ end).leading_zeros()).unwrap_or(0);
    let fixed = start & !variable;
    let possible = fixed | variable;
    let mut low = 0;
    let mut high = 0;
    for (bit, &term) in terms.iter().enumerate() {
        let mask = 1 << bit;
        if fixed & mask != 0 {
            low |= term;
        }
        if possible & mask != 0 {
            high |= term;
        }
    }
    (low, high)
}

/// The mip tail lies in one tile. Upload only the byte interval that can
/// be addressed by this rectangle and pass its base to the shader.
fn select_source<'a>(
    layout: &Layout,
    mip: u32,
    source: &'a [u8],
    params: &mut [u32; PARAM_COUNT],
    compact: bool,
) -> Option<&'a [u8]> {
    let m = layout.mips.get(mip as usize)?;
    let extent = if m.tail.is_some() {
        layout.alignment
    } else {
        u64::from(m.pitch).checked_mul(u64::from(m.rows))?.checked_mul(u64::from(params[3]))?
    };
    let source = source.get(..usize::try_from(extent).ok()?)?;
    if extent > u64::from(u32::MAX) {
        return None;
    }
    if !compact || m.tail.is_none() {
        return Some(source);
    }
    let x_end = params[24].checked_add(params[0].checked_sub(1)?)?;
    let y_end = params[25].checked_add(params[1].checked_sub(1)?)?;
    let (x_lo, x_hi) = address_bits(params[24], x_end, &params[8..16]);
    let (y_lo, y_hi) = address_bits(params[25], y_end, &params[16..24]);
    let start = x_lo | y_lo;
    let end = (x_hi | y_hi).checked_add(params[3])?;
    let compact = source.get(start as usize..end as usize)?;
    params[26] = start;
    Some(compact)
}

fn parameters(layout: &Layout, mip: u32, row_pitch: u32) -> Option<[u32; PARAM_COUNT]> {
    if !supports(layout, mip) {
        return None;
    }
    let m = &layout.mips[mip as usize];
    let [xs, ys] = layout.thin_tile_terms()?;
    let mut params = [0u32; PARAM_COUNT];
    params[..8].copy_from_slice(&[
        m.width,
        m.height,
        row_pitch,
        layout.desc.element_bytes,
        layout.block[0].trailing_zeros(),
        layout.block[1].trailing_zeros(),
        m.pitch / layout.block[0],
        layout.alignment.try_into().ok()?,
    ]);
    params[8..16].copy_from_slice(&xs);
    params[16..24].copy_from_slice(&ys);
    if let Some(tail) = m.tail {
        if tail.z != 0
            || tail.x.checked_add(m.width)? > layout.block[0]
            || tail.y.checked_add(m.height)? > layout.block[1]
        {
            return None;
        }
        params[24] = tail.x;
        params[25] = tail.y;
    }
    Some(params)
}

/// Records the detiles of a wave of `prepared` together, for copies from
/// their outputs that follow in the list: each output buffer taken to
/// unordered access once, the pass bound once, the dispatches one after
/// another, then each buffer taken to copy source once. [`record`] for
/// each took three barrier calls, a root signature and a pipeline bind,
/// and its dispatch waited on the one before (each buffer's transitions
/// lay between them). The dispatches write disjoint ranges of their
/// buffers (each prepared holds its own range of its arena until its
/// submission has finished: `output_buffer_in`), so none needs to wait on
/// another. The outputs go back to common with [`all_to_common`] after the
/// copies.
///
/// # Safety
/// The list is open, and every prepared's resources live until its
/// execution has finished.
pub(crate) unsafe fn record_all(list: &ID3D12GraphicsCommandList, prepared: &[&Prepared]) {
    if prepared.is_empty() {
        return;
    }
    let Some(pass) = pass() else { return };
    // SAFETY: the caller's.
    unsafe { record_all_with(pass, list, prepared) };
}

/// [`record_all`] with `pass`.
///
/// # Safety
/// As [`record_all`].
unsafe fn record_all_with(pass: &Pass, list: &ID3D12GraphicsCommandList, prepared: &[&Prepared]) {
    let outputs = unique_by(prepared, |p| {
        windows::core::Interface::as_raw(&p.output) as usize
    });
    // SAFETY: the caller's open list and live resources; prepare
    // established each dispatch's row, source and output bounds.
    unsafe {
        transitions(
            list,
            &outputs,
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        );
        list.SetComputeRootSignature(&pass.root);
        list.SetPipelineState(&pass.pipeline);
        for p in prepared {
            list.SetComputeRoot32BitConstants(0, PARAM_COUNT as u32, p.params.as_ptr().cast(), 0);
            list.SetComputeRootShaderResourceView(1, p.raw.GetGPUVirtualAddress() + p.raw_at);
            list.SetComputeRootUnorderedAccessView(
                2,
                p.output.GetGPUVirtualAddress() + p.output_at,
            );
            list.Dispatch(p.params[0].div_ceil(64), p.params[1], 1);
        }
        transitions(
            list,
            &outputs,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        );
    }
}

/// After the copies of a wave recorded with [`record_all`]: each output
/// buffer back to common once, as every arena segment starts there.
///
/// # Safety
/// As [`record_all`].
pub(crate) unsafe fn all_to_common(list: &ID3D12GraphicsCommandList, prepared: &[&Prepared]) {
    let outputs = unique_by(prepared, |p| {
        windows::core::Interface::as_raw(&p.output) as usize
    });
    // SAFETY: the caller's open list and live resources.
    unsafe {
        transitions(
            list,
            &outputs,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_COMMON,
        );
    }
}

/// One barrier call taking every resource of `of` from `before` to
/// `after`.
///
/// # Safety
/// An open list and live resources.
unsafe fn transitions(
    list: &ID3D12GraphicsCommandList,
    of: &[&Prepared],
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) {
    if of.is_empty() {
        return;
    }
    let barriers: Vec<D3D12_RESOURCE_BARRIER> = of
        .iter()
        .map(|p| crate::host::transition(&p.output, before, after))
        .collect();
    // SAFETY: the caller's open list; the barriers name live resources.
    unsafe { list.ResourceBarrier(&barriers) };
}

/// The first of `items` for each key, in order.
fn unique_by<'a, T>(items: &[&'a T], key: impl Fn(&T) -> usize) -> Vec<&'a T> {
    let mut seen = Vec::with_capacity(items.len());
    let mut out = Vec::with_capacity(items.len());
    for &item in items {
        let k = key(item);
        if !seen.contains(&k) {
            seen.push(k);
            out.push(item);
        }
    }
    out
}

/// Only layouts whose addresses the format library can calculate are eligible.
/// The caller retains the CPU detile path for every other layout.
pub(crate) fn supports(layout: &Layout, mip: u32) -> bool {
    unsupported(layout, mip).is_none()
}

/// Why compute does not detile mip `mip` of `layout` (a [`DETILES`] index),
/// none when it does ([`supports`]).
fn unsupported(layout: &Layout, mip: u32) -> Option<usize> {
    unsupported_for(layout, mip, wide_enabled())
}

pub(crate) fn wide_enabled() -> bool {
    static WIDE: OnceLock<bool> = OnceLock::new();
    *WIDE.get_or_init(|| crate::enabled_by_default("DAIRI_GPU_DETILE_WIDE"))
}

fn unsupported_for(layout: &Layout, mip: u32, wide: bool) -> Option<usize> {
    let d = &layout.desc;
    let Some(m) = layout.mips.get(mip as usize) else {
        return Some(DECLINED_LAYOUT);
    };
    if d.dimension != Dimension::Tex2d || d.depth != 1 || layout.thick || d.samples != 1 {
        return Some(DECLINED_LAYOUT);
    }
    if d.block != 4 || !matches!(d.element_bytes, 8 | 16) {
        return Some(CPU_FORMAT);
    }
    if d.swizzle == Swizzle::LINEAR || d.swizzle.xor() || !layout.addressable() {
        return Some(DECLINED_LAYOUT);
    }
    if wide && layout.thin_tile_terms().is_some() {
        return None;
    }
    if m.tail.is_some() {
        return Some(CPU_TAIL);
    }
    let bytes = |w: u32, h: u32| u64::from(w) * u64::from(h) * u64::from(d.element_bytes);
    if bytes(m.width, m.height) < 64 * 1024 || bytes(m.pitch, m.rows) < 64 * 1024 {
        return Some(CPU_SMALL);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use larp_formats::texture::Desc;

    #[test]
    fn each_output_buffer_is_taken_once_in_order() {
        let items = [3usize, 1, 3, 2, 1, 3];
        let refs: Vec<&usize> = items.iter().collect();
        let unique: Vec<usize> = unique_by(&refs, |&k| k).into_iter().copied().collect();
        assert_eq!(unique, [3, 1, 2]);
        assert!(unique_by::<usize>(&[], |&k| k).is_empty());
    }

    #[test]
    fn scratch_pool_bounds_bursts_and_reuses_only_retired_space() {
        let pool = Mutex::new(ScratchPool::new());
        let make = |size| pool.try_lock().ok().map(|_| size);
        let reserve = |size| output_buffer_in(&pool, size, 2, make);
        let first = reserve(1).unwrap();
        let rest = reserve(SCRATCH_BYTES - 512).unwrap();
        assert_eq!(rest.1, 512);
        assert!(Arc::ptr_eq(&first.2, &rest.2));
        let second = reserve(SCRATCH_BYTES).unwrap();
        assert!(!Arc::ptr_eq(&first.2, &second.2));
        drop(first);
        assert!(reserve(512).is_none());
        drop(rest);
        let reused = output_buffer_in(&pool, 512, 2, |_| panic!("should reuse")).unwrap();
        assert_eq!(reused.1, 0);
        assert!(!Arc::ptr_eq(&second.2, &reused.2));
        assert!(reserve(SCRATCH_BYTES + 1).is_none());
        assert!(reserve(u64::MAX).is_none());
    }

    #[test]
    fn scratch_arenas_follow_the_card_and_a_burst_uses_them_all() {
        const GIB: u64 = 1 << 30;
        assert_eq!(scratch_arenas(None), 4);
        assert_eq!(scratch_arenas(Some(7 * GIB)), 4);
        assert_eq!(scratch_arenas(Some(10 * GIB)), 4);
        assert_eq!(scratch_arenas(Some(11 * GIB)), 6);
        // The field's 16 GB card: a 15,284 MB budget.
        assert_eq!(scratch_arenas(Some(15284 << 20)), 8);
        assert_eq!(scratch_arenas(Some(24 * GIB)), 8);
        // A burst of eight full arenas held at once: all made with a bound
        // of 8, where a bound of 2 sent six of them to the CPU.
        for (most, made) in [(2usize, 2usize), (4, 4), (8, 8)] {
            let pool = Mutex::new(ScratchPool::new());
            let held: Vec<_> = (0..8)
                .filter_map(|_| output_buffer_in(&pool, SCRATCH_BYTES, most, Some))
                .collect();
            assert_eq!(held.len(), made, "bound {most}");
        }
    }

    #[test]
    fn scratch_allocation_is_unlocked_and_failure_allows_retry() {
        let pool = Mutex::new(ScratchPool::<u64>::new());
        assert!(
            output_buffer_in(&pool, 512, 2, |_| {
                assert!(
                    output_buffer_in(&pool, 512, 2, |_| panic!("concurrent allocation")).is_none()
                );
                None
            })
            .is_none()
        );
        assert!(output_buffer_in(&pool, 512, 2, Some).is_some());
    }

    fn layout(
        swizzle: Swizzle,
        dimension: Dimension,
        width: u32,
        height: u32,
        depth: u32,
    ) -> Layout {
        layout_with(swizzle, dimension, width, height, depth, 16, 1)
    }

    fn layout_with(
        swizzle: Swizzle,
        dimension: Dimension,
        width: u32,
        height: u32,
        depth: u32,
        element_bytes: u32,
        mips: u32,
    ) -> Layout {
        Layout::new(&Desc {
            dimension,
            width,
            height,
            depth,
            mips,
            element_bytes,
            block: 4,
            samples: 1,
            swizzle,
        })
        .expect("valid test layout")
    }

    #[test]
    fn each_cpu_piece_names_one_reason_and_supported_ones_none() {
        use Dimension::{Tex2d, Tex3d};
        // A 2048 BC1 chain in 64 KiB blocks: the big levels are compute's;
        // below 64 KiB a level is small until the tail takes the rest.
        let bc1 = layout_with(Swizzle::SW_64KB_S, Tex2d, 2048, 2048, 1, 8, 12);
        let reasons: Vec<Option<usize>> = (0..12)
            .map(|mip| unsupported_for(&bc1, mip, false))
            .collect();
        let first_tail = bc1
            .mips
            .iter()
            .position(|m| m.tail.is_some())
            .expect("a tail");
        for (mip, why) in reasons.iter().enumerate() {
            let m = &bc1.mips[mip];
            let expected = if m.tail.is_some() {
                Some(CPU_TAIL)
            } else if u64::from(m.width) * u64::from(m.height) * 8 < 64 * 1024 {
                Some(CPU_SMALL)
            } else {
                None
            };
            assert_eq!(*why, expected, "mip {mip}");
            assert!(supports(&bc1, mip as u32), "wide path mip {mip}");
        }
        assert!(reasons[0].is_none() && reasons[first_tail] == Some(CPU_TAIL));
        // A mip past the chain is no mip of compute's.
        assert_eq!(unsupported(&bc1, 12), Some(DECLINED_LAYOUT));
        assert_eq!(unsupported(&bc1, u32::MAX), Some(DECLINED_LAYOUT));
        // Uncompressed: the pass reads 8- or 16-byte blocks only.
        let rgba8 = Layout::new(&Desc {
            dimension: Tex2d,
            width: 1024,
            height: 1024,
            depth: 1,
            mips: 1,
            element_bytes: 4,
            block: 1,
            samples: 1,
            swizzle: Swizzle::SW_64KB_S,
        })
        .expect("valid layout");
        assert_eq!(unsupported(&rgba8, 0), Some(CPU_FORMAT));
        // Pipe or bank XOR, linear, a volume: another layout.
        for (swizzle, dimension, depth) in [
            (Swizzle::SW_64KB_S_X, Tex2d, 1),
            (Swizzle::LINEAR, Tex2d, 1),
            (Swizzle::SW_64KB_S, Tex3d, 8),
        ] {
            let l = layout_with(swizzle, dimension, 1024, 1024, depth, 16, 1);
            assert_eq!(
                unsupported(&l, 0),
                Some(DECLINED_LAYOUT),
                "{swizzle:?} {dimension:?}"
            );
        }
        // The reasons are distinct counters, none of them compute's or the total.
        let all = [
            CPU_LOADED,
            CPU_READ,
            CPU_SMALL,
            CPU_TAIL,
            CPU_FORMAT,
            CPU_FOOTPRINT,
            DECLINED_LAYOUT,
        ];
        for (i, a) in all.iter().enumerate() {
            assert!(*a != GPU && *a != CPU && *a < DETILES.len());
            assert!(all[i + 1..].iter().all(|b| b != a));
        }
    }

    #[test]
    fn prior_gate_only_supports_large_addressable_2d_bc_mips() {
        use Dimension::{Tex2d, Tex3d};
        assert!(supports(&layout(Swizzle::SW_64KB_S, Tex2d, 512, 512, 1), 0));
        for (swizzle, dimension, width, depth, mip) in [
            (Swizzle::SW_64KB_S_X, Tex2d, 512, 1, 0),
            (Swizzle::LINEAR, Tex2d, 512, 1, 0),
            (Swizzle::SW_64KB_S, Tex3d, 512, 8, 0),
            (Swizzle::SW_64KB_S, Tex2d, 64, 1, 0),
            (Swizzle::SW_64KB_S, Tex2d, 512, 1, 1),
        ] {
            assert!(
                unsupported_for(&layout(swizzle, dimension, width, width, depth), mip, false)
                    .is_some()
            );
        }
    }

    #[test]
    fn prepare_falls_back_without_touching_a_device_for_ineligible_mips() {
        // LINEAR and XOR-swizzled layouts are CPU-detiled: prepare must
        // decline before it needs a pass, a scratch buffer or an upload.
        for swizzle in [Swizzle::LINEAR, Swizzle::SW_64KB_S_X] {
            let layout = layout(swizzle, Dimension::Tex2d, 512, 512, 1);
            let source = vec![0u8; 1024];
            let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
            assert!(prepare(&layout, 0, &source, footprint, 1024).is_none());
        }
        // A mip the layout does not have declines the same way.
        let layout = layout(Swizzle::SW_64KB_S, Dimension::Tex2d, 512, 512, 1);
        let source = vec![0u8; 1024];
        let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        assert!(prepare(&layout, 9, &source, footprint, 1024).is_none());
    }

    #[test]
    fn shader_addresses_match_layout_across_swizzles_and_mips() {
        for swizzle in [
            Swizzle::SW_256B_S,
            Swizzle::SW_256B_D,
            Swizzle::SW_4KB_S,
            Swizzle::SW_4KB_D,
            Swizzle::SW_64KB_S,
            Swizzle::SW_64KB_D,
        ] {
            for bpe in [8, 16] {
                let layout = layout_with(swizzle, Dimension::Tex2d, 2048, 1536, 1, bpe, 12);
                for mip in 0..layout.desc.mips {
                    if !supports(&layout, mip) {
                        continue;
                    }
                    let m = &layout.mips[mip as usize];
                    let p = parameters(&layout, mip, 0).expect("shader parameters");
                    let base = m.offset;
                    for y in 0..m.height {
                        for x in 0..m.width {
                            let (x, y) = (x + p[24], y + p[25]);
                            let mut offset = ((y >> p[5]) * p[6] + (x >> p[4])) * p[7];
                            for bit in 0..8 {
                                if x & (1 << bit) != 0 {
                                    offset |= p[8 + bit]
                                }
                                if y & (1 << bit) != 0 {
                                    offset |= p[16 + bit]
                                }
                            }
                            assert_eq!(
                                u64::from(offset),
                                layout.offset(mip, x - p[24], y - p[25], 0).unwrap() - base,
                                "swizzle {:?} {bpe}B mip {mip} ({x},{y})",
                                swizzle
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "requires a D3D12 device"]
    fn gpu_matches_cpu_detile_byte_for_byte() {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_BC1_UNORM, DXGI_FORMAT_BC3_UNORM, DXGI_FORMAT_BC4_UNORM,
            DXGI_FORMAT_BC5_UNORM, DXGI_FORMAT_BC6H_UF16, DXGI_FORMAT_BC7_UNORM, DXGI_SAMPLE_DESC,
        };
        use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
        use windows::core::Interface;

        // SAFETY: the device, queue, buffers and list live until the fence completes.
        unsafe {
            use windows::Win32::Graphics::Dxgi::{
                CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter, IDXGIFactory4,
            };
            let mut debug = None;
            D3D12GetDebugInterface(&mut debug).expect("D3D12 debug layer");
            let debug: ID3D12Debug1 = debug.expect("D3D12 debug layer");
            debug.EnableDebugLayer();
            debug.SetEnableGPUBasedValidation(true);
            debug.SetEnableSynchronizedCommandQueueValidation(true);
            let factory: IDXGIFactory4 =
                CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).expect("factory");
            let warp: IDXGIAdapter = factory.EnumWarpAdapter().expect("WARP adapter");
            let mut device = None;
            D3D12CreateDevice(&warp, D3D_FEATURE_LEVEL_12_0, &mut device).expect("WARP device");
            let device: ID3D12Device = device.expect("D3D12 device");
            let messages: ID3D12InfoQueue = device.cast().expect("debug messages");
            messages.ClearStoredMessages();
            let pass = make_pass_for(&device).expect("detile shader");
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .expect("queue");

            fn resource(
                device: &ID3D12Device,
                heap_type: D3D12_HEAP_TYPE,
                desc: &D3D12_RESOURCE_DESC,
                state: D3D12_RESOURCE_STATES,
            ) -> ID3D12Resource {
                let heap = D3D12_HEAP_PROPERTIES {
                    Type: heap_type,
                    ..Default::default()
                };
                let mut out = None;
                // SAFETY: heap and resource descriptions are valid and out holds the returned COM pointer.
                unsafe {
                    device.CreateCommittedResource(
                        &heap,
                        D3D12_HEAP_FLAG_NONE,
                        desc,
                        state,
                        None,
                        &mut out,
                    )
                }
                .expect("resource");
                out.expect("created resource")
            }

            fn buffer(
                device: &ID3D12Device,
                heap_type: D3D12_HEAP_TYPE,
                size: u64,
                flags: D3D12_RESOURCE_FLAGS,
                state: D3D12_RESOURCE_STATES,
            ) -> ID3D12Resource {
                let desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: size,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    Flags: flags,
                    ..Default::default()
                };
                resource(device, heap_type, &desc, state)
            }

            fn copy_location(
                resource: &ID3D12Resource,
                footprint: Option<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>,
            ) -> D3D12_TEXTURE_COPY_LOCATION {
                let (kind, location) = match footprint {
                    Some(footprint) => (
                        D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        D3D12_TEXTURE_COPY_LOCATION_0 {
                            PlacedFootprint: footprint,
                        },
                    ),
                    None => (
                        D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        D3D12_TEXTURE_COPY_LOCATION_0 {
                            SubresourceIndex: 0,
                        },
                    ),
                };
                D3D12_TEXTURE_COPY_LOCATION {
                    // SAFETY: the union borrows this live COM resource through command recording.
                    pResource: unsafe { std::mem::transmute_copy(resource) },
                    Type: kind,
                    Anonymous: location,
                }
            }

            for (width, height, bpe, swizzle, format) in [
                (512, 512, 8, Swizzle::SW_256B_S, DXGI_FORMAT_BC1_UNORM),
                (512, 512, 16, Swizzle::SW_256B_D, DXGI_FORMAT_BC3_UNORM),
                (512, 512, 8, Swizzle::SW_64KB_S, DXGI_FORMAT_BC4_UNORM),
                (512, 512, 16, Swizzle::SW_64KB_S, DXGI_FORMAT_BC5_UNORM),
                (1024, 1024, 8, Swizzle::SW_64KB_D, DXGI_FORMAT_BC1_UNORM),
                (1024, 1024, 16, Swizzle::SW_64KB_S, DXGI_FORMAT_BC7_UNORM),
                (384, 256, 16, Swizzle::SW_4KB_S, DXGI_FORMAT_BC6H_UF16),
                (512, 512, 8, Swizzle::SW_4KB_D, DXGI_FORMAT_BC4_UNORM),
                (32, 32, 8, Swizzle::SW_4KB_D, DXGI_FORMAT_BC1_UNORM),
                (128, 128, 16, Swizzle::SW_64KB_D, DXGI_FORMAT_BC3_UNORM),
            ] {
                let layout = layout_with(swizzle, Dimension::Tex2d, width, height, 1, bpe, 6);
                for mip in [0, 3, 5] {
                    assert!(supports(&layout, mip));
                    let m = &layout.mips[mip as usize];
                    let (width, height) = (m.width * 4, m.height * 4);
                    let row_bytes = m.width as usize * bpe as usize;
                    let row_pitch = row_bytes.next_multiple_of(256);
                    let output_bytes = row_pitch * m.height as usize;
                    let texture_desc = D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                        Width: width as u64,
                        Height: height,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        Format: format,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                        ..Default::default()
                    };
                    let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
                    device.GetCopyableFootprints(
                        &texture_desc,
                        0,
                        1,
                        0,
                        Some(&mut footprint),
                        None,
                        None,
                        None,
                    );
                    assert_eq!(footprint.Footprint.RowPitch as usize, row_pitch);
                    let texture = resource(
                        &device,
                        D3D12_HEAP_TYPE_DEFAULT,
                        &texture_desc,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    );
                    let make_output = |size| {
                        Some(buffer(
                            &device,
                            D3D12_HEAP_TYPE_DEFAULT,
                            size,
                            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                            D3D12_RESOURCE_STATE_COMMON,
                        ))
                    };
                    let _dummy = output_buffer(512, make_output).expect("scratch reservation");
                    let (output, output_at, scratch) =
                        output_buffer(output_bytes as u64, make_output).expect("scratch output");
                    assert_ne!(output_at, 0, "test a nonzero scratch offset");
                    assert!(Arc::ptr_eq(&_dummy.2, &scratch));
                    let readback = buffer(
                        &device,
                        D3D12_HEAP_TYPE_READBACK,
                        output_bytes as u64,
                        D3D12_RESOURCE_FLAG_NONE,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    );
                    let mut tiled = vec![0u8; layout.size as usize];
                    let mut seed = 0x9e37_79b9u32;
                    for byte in &mut tiled {
                        seed ^= seed << 13;
                        seed ^= seed >> 17;
                        seed ^= seed << 5;
                        *byte = seed as u8;
                    }
                    let mut params = parameters(&layout, mip, row_pitch as u32).expect("parameters");
                    let input = select_source(&layout, mip, &tiled[m.offset as usize..], &mut params, true)
                        .expect("input window");
                    if m.tail.is_some() && m.width * m.height <= 4 {
                        assert!(input.len() < layout.alignment as usize);
                    }
                    let raw = buffer(
                        &device, D3D12_HEAP_TYPE_UPLOAD, input.len() as u64,
                        D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ,
                    );
                    let mut ptr = std::ptr::null_mut();
                    raw.Map(0, None, Some(&mut ptr)).expect("map upload");
                    std::ptr::copy_nonoverlapping(input.as_ptr(), ptr.cast::<u8>(), input.len());
                    raw.Unmap(0, None);
                    let prepared = Prepared {
                        raw,
                        raw_at: 0,
                        output,
                        output_at,
                        _scratch: scratch,
                        footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: output_at,
                            ..footprint
                        },
                        params,
                    };
                    let alloc: ID3D12CommandAllocator = device
                        .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                        .expect("allocator");
                    let list: ID3D12GraphicsCommandList = device
                        .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)
                        .expect("list");
                    let texture_location = copy_location(&texture, None);
                    let output_location = copy_location(&prepared.output, Some(prepared.footprint));
                    let readback_location = copy_location(&readback, Some(footprint));
                    record_all_with(&pass, &list, &[&prepared]);
                    list.CopyTextureRegion(&texture_location, 0, 0, 0, &output_location, None);
                    all_to_common(&list, &[&prepared]);
                    list.ResourceBarrier(&[crate::host::transition(
                        &texture,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    )]);
                    list.CopyTextureRegion(&readback_location, 0, 0, 0, &texture_location, None);
                    list.Close().expect("close");
                    queue.ExecuteCommandLists(&[Some(list.cast().expect("command list"))]);
                    let fence: ID3D12Fence =
                        device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("fence");
                    let event = CreateEventW(None, false, false, None).expect("event");
                    queue.Signal(&fence, 1).expect("signal");
                    fence.SetEventOnCompletion(1, event).expect("fence event");
                    assert_eq!(
                        WaitForSingleObject(event, 30_000).0,
                        0,
                        "WARP fence timed out"
                    );
                    let _ = CloseHandle(event);

                    let mut expected = vec![0u8; row_bytes * m.height as usize];
                    layout
                        .detile(&tiled, mip, 0, &mut expected, row_bytes, 0)
                        .expect("CPU detile");
                    let mut ptr = std::ptr::null_mut();
                    readback.Map(0, None, Some(&mut ptr)).expect("map readback");
                    let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), output_bytes);
                    for y in 0..m.height as usize {
                        assert_eq!(
                            &bytes[y * row_pitch..y * row_pitch + row_bytes],
                            &expected[y * row_bytes..(y + 1) * row_bytes],
                            "{width}x{height} {bpe}B swizzle {:?}, row {y}",
                            swizzle
                        );
                    }
                    readback.Unmap(0, None);
                    let mut errors = Vec::new();
                    for i in 0..messages.GetNumStoredMessages() {
                        let mut size = 0;
                        if messages.GetMessage(i, None, &mut size).is_err() || size == 0 {
                            continue;
                        }
                        let mut storage = vec![0u64; size.div_ceil(8)];
                        let message = storage.as_mut_ptr().cast::<D3D12_MESSAGE>();
                        if messages.GetMessage(i, Some(message), &mut size).is_ok()
                            && (*message).Severity.0 <= D3D12_MESSAGE_SEVERITY_WARNING.0
                        {
                            let text = std::slice::from_raw_parts(
                                (*message).pDescription,
                                (*message).DescriptionByteLength,
                            );
                            errors.push(String::from_utf8_lossy(text).into_owned());
                        }
                    }
                    assert!(
                        errors.is_empty(),
                        "D3D12 debug errors for {width}x{height} {bpe}B {:?}: {errors:?}",
                        swizzle
                    );
                    messages.ClearStoredMessages();
                }
            }
        }
    }
}
