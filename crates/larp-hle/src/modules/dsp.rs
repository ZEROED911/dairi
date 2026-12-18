//! The console's audio DSP (`chad.dll`): streams that convolve blocks of
//! float samples with an impulse response (reverb), or run other block
//! transforms, on a coprocessor.
//!
//! A title connects once with a memory block for the DSP, activates
//! streams, and submits one command per block (gains, an input and an
//! output buffer). Activation hands back a status block whose second word is
//! the ticket of the last completed command and whose fourth is its result;
//! the title checks it one block later and treats a late command as an
//! overrun. Commands complete when submitted here.
//!
//! Mono convolutions of 1024-frame blocks are computed on the CPU ([`conv`]):
//! the only streams the title activates (one wet-only convolution on each
//! channel of its two reverb submixes; four 256-frame mixer blocks make one
//! command, gains 1 and 1, input and output apart). The impulse response is
//! the title's wave asset as stored, in the coprocessor's own layout:
//! 2048-float partitions of interleaved complex bins (a last partition
//! starting with the word 0xFFFFACE1 is a marker, not response), convolved
//! with a ring of the input blocks' spectra. The title's code computes no
//! transform, so the layout is read off the assets, not off the code.
// shortcut: stereo and 512-frame convolutions, and the other block
// transforms, are not computed (the title activates none); their outputs
// are zeros. A command is computed where it is submitted, on the title's
// mixer thread.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;
const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;

const CONVOLUTION: u32 = 1;
/// Option bits that need a stereo stream, and one convolution refuses.
const STEREO_OPTIONS: u32 = 2 | 8;
const NOT_FOR_CONVOLUTION: u32 = 4;

pub struct Dsp {
    max_streams: u32,
    active: Mutex<u32>,
}

/// What activation describes.
#[repr(C, packed)]
pub struct StreamDesc {
    kind: u32,
    options: u32,
    frames: u32,
    channels: u32,
    ir_floats: u32,
    ir: *const f32,
}

/// The status block a stream's owner polls.
#[repr(C)]
pub struct Status {
    submitted: AtomicU32,
    completed: AtomicU32,
    reserved: u32,
    result: AtomicI32,
}

pub struct Stream {
    dsp: usize,
    frames: u32,
    channels: u32,
    status: Status,
    /// Serializes ticket allocation and dispatch; closes admission before drain.
    closed: Mutex<bool>,
    id: u32,
    asynchronous: bool,
    in_flight: AtomicU32,
    /// A mono convolution of 1024-frame blocks, computed here ([`conv`]);
    /// `None` for every other stream, whose output is silence.
    conv: Mutex<Option<conv::Convolver>>,
    spare: Mutex<Vec<Vec<f32>>>,
}

/// Streams handed out by [`XDspActivate`] and not yet deactivated. A title
/// that deactivates the same stream twice (or a stream it never got) is
/// refused here instead of freeing it again and underflowing its
/// connection's live-stream count, which wrapped to `u32::MAX` and made every
/// later activation fail with `E_OUTOFMEMORY` (silent reverb for the rest of
/// the session).
fn live_streams() -> &'static Mutex<larp_core::FastMap<usize, Arc<Stream>>> {
    static LIVE: OnceLock<Mutex<larp_core::FastMap<usize, Arc<Stream>>>> = OnceLock::new();
    LIVE.get_or_init(|| Mutex::new(larp_core::FastMap::default()))
}

static REFUSED_DEACTIVATIONS: AtomicU64 = AtomicU64::new(0);

/// Transfers the registry's ownership exactly once per activation.
fn claim_for_deactivation(stream: usize) -> Option<Arc<Stream>> {
    live_streams().lock().unwrap_or_else(|e| e.into_inner()).remove(&stream)
}

const MAX_IN_FLIGHT: u32 = 2;
static LATE: AtomicU64 = AtomicU64::new(0);
static FULL: AtomicU64 = AtomicU64::new(0);
static MOST_US: AtomicU64 = AtomicU64::new(0);
static MISSED_DEADLINE: AtomicU64 = AtomicU64::new(0);
static COMPLETED: AtomicU64 = AtomicU64::new(0);

pub(super) fn report() {
    let completed = COMPLETED.load(Ordering::Relaxed);
    if completed != 0 {
        tracing::info!(
            completed,
            previous_in_flight = LATE.load(Ordering::Relaxed),
            waited_for_room = FULL.load(Ordering::Relaxed),
            deadline_misses = MISSED_DEADLINE.load(Ordering::Relaxed),
            block_most_us = MOST_US.load(Ordering::Relaxed),
            legacy_convolution = conv::legacy_convolution(),
            "audio DSP"
        );
    }
}

fn wait_for_room(s: &Stream) {
    let mut watchdog = None::<crate::watchdog::StallScope>;
    let since = std::time::Instant::now();
    let mut waited = false;
    loop {
        let count = s.in_flight.load(Ordering::Acquire);
        if count < MAX_IN_FLIGHT {
            break;
        }
        waited = true;
        if since.elapsed() >= crate::watchdog::STALL_THRESHOLD {
            watchdog
                .get_or_insert_with(|| crate::watchdog::StallScope::new("Audio/DSP"))
                .note_stall("wait_for_room", since.elapsed());
        }
        wait_for_change(&s.in_flight, count, 10);
    }
    if waited {
        FULL.fetch_add(1, Ordering::Relaxed);
    }
}

fn wait_for_change(count: &AtomicU32, before: u32, timeout_ms: u32) {
    // SAFETY: both values are aligned 32-bit words and live through this wait.
    // The worker changes the predicate before waking this address.
    unsafe {
        larp_gpu::fence::wait_on_address(
            count.as_ptr().cast(),
            (&raw const before).cast(),
            std::mem::size_of::<u32>(),
            timeout_ms,
        );
    }
}

fn asynchronous() -> bool {
    super::apu::asynchronous()
}

fn threads() -> usize {
    super::apu::threads_for(std::thread::available_parallelism().map_or(2, |n| n.get()), 8, 2)
}

pub(crate) fn wait_until_none(count: &AtomicU32, what: &str) {
    let mut watchdog = crate::watchdog::StallScope::new("Audio/DSP");
    let since = std::time::Instant::now();
    let mut said = false;
    loop {
        let before = count.load(Ordering::Acquire);
        if before == 0 {
            break;
        }
        if !said && since.elapsed() >= crate::watchdog::STALL_THRESHOLD {
            said = true;
            watchdog.note_stall(what, since.elapsed());
            tracing::error!(what, left = count.load(Ordering::Relaxed), "audio: still waiting after 5 s for worker threads to drain");
        }
        wait_for_change(count, before, 10);
    }
}

struct Job {
    stream: Arc<Stream>,
    input: Option<Vec<f32>>,
    title_input: *const f32,
    gains: [f32; 2],
    output: *mut f32,
    ticket: u32,
    accepted: std::time::Instant,
}

// SAFETY: the Arc owns the stream until the job is finished, and
// `output` is the title's buffer for this block.
unsafe impl Send for Job {}

fn workers() -> &'static [Mutex<Sender<Job>>] {
    static WORKERS: OnceLock<Vec<Mutex<Sender<Job>>>> = OnceLock::new();
    WORKERS.get_or_init(|| {
        (0..threads())
            .map(|i| {
                let (tx, rx) = channel::<Job>();
                std::thread::Builder::new()
                    .name(format!("larp-dsp-{i}"))
                    .spawn(move || {
                        crate::modules::placement::console_float_mode();
                        use windows_sys::Win32::System::Threading::{
                            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
                        };
                        // Keep FFT convolution reverb at HIGHEST on all CPUs so
                        // heavy render/thin threads never preempt audio DSP.
                        // SAFETY: this thread's own pseudo handle.
                        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
                        while let Ok(job) = rx.recv() {
                            run(job);
                        }
                    })
                    .expect("audio DSP thread");
                Mutex::new(tx)
            })
            .collect()
    })
}

/// CPU convolution of mono 1024-frame blocks with a partitioned
/// frequency-domain impulse response.
pub mod conv {
    use std::sync::OnceLock;

    /// Frames in one block.
    pub const BLOCK: usize = 1024;
    /// The transform's size, and the floats in one impulse response
    /// partition (bins 0..1024, interleaved re/im).
    const N: usize = 2 * BLOCK;
    /// The first word of a trailing partition that is not response.
    const MARKER: u32 = 0xFFFF_ACE1;

    const FFT_LOG2: u32 = N.trailing_zeros();
    const IFFT_SCALE: f32 = 1.0 / N as f32;

    pub(super) fn legacy_convolution() -> bool {
        static LEGACY: OnceLock<bool> = OnceLock::new();
        *LEGACY.get_or_init(|| larp_gpu::enabled_opt_in("DAIRI_DSP_LEGACY_CONVOLUTION"))
    }

    struct FftPlan {
        bit_rev: [u16; N],
        fwd_re: Vec<f32>,
        fwd_im: Vec<f32>,
        inv_re: Vec<f32>,
        inv_im: Vec<f32>,
    }

    static FFT_PLAN: OnceLock<FftPlan> = OnceLock::new();

    fn fft_plan() -> &'static FftPlan {
        FFT_PLAN.get_or_init(|| {
            let mut bit_rev = [0; N];
            let shift = u16::BITS - FFT_LOG2;
            for i in 0..N {
                bit_rev[i] = (i as u16).reverse_bits() >> shift;
            }
            let mut fwd_re = Vec::with_capacity(N - 1);
            let mut fwd_im = Vec::with_capacity(N - 1);
            let mut inv_re = Vec::with_capacity(N - 1);
            let mut inv_im = Vec::with_capacity(N - 1);
            for stage in 0..FFT_LOG2 {
                let half = 1usize << stage;
                let len = (half << 1) as f64;
                for k in 0..half {
                    let angle = 2.0 * std::f64::consts::PI * (k as f64) / len;
                    let (sin, cos) = angle.sin_cos();
                    let (c, s) = (cos as f32, sin as f32);
                    fwd_re.push(c);
                    fwd_im.push(-s);
                    inv_re.push(c);
                    inv_im.push(s);
                }
            }
            FftPlan {
                bit_rev,
                fwd_re,
                fwd_im,
                inv_re,
                inv_im,
            }
        })
    }

    #[inline(always)]
    fn fft_butterfly_block(
        are: &mut [f32],
        aim: &mut [f32],
        bre: &mut [f32],
        bim: &mut [f32],
        wr: &[f32],
        wi: &[f32],
    ) {
        let len = are
            .len()
            .min(aim.len())
            .min(bre.len())
            .min(bim.len())
            .min(wr.len())
            .min(wi.len());
        let are = &mut are[..len];
        let aim = &mut aim[..len];
        let bre = &mut bre[..len];
        let bim = &mut bim[..len];
        let wr = &wr[..len];
        let wi = &wi[..len];
        for k in 0..len {
            let (ar, ai) = (are[k], aim[k]);
            let (br, bi) = (bre[k], bim[k]);
            let (cr, ci) = (wr[k], wi[k]);
            let tr = br * cr - bi * ci;
            let ti = br * ci + bi * cr;
            are[k] = ar + tr;
            aim[k] = ai + ti;
            bre[k] = ar - tr;
            bim[k] = ai - ti;
        }
    }

    /// In-place radix-2 DIT FFT over split real/imaginary arrays (unnormalized for
    /// both forward and inverse) so butterfly stages auto-vectorize cleanly.
    fn fft(re: &mut [f32; N], im: &mut [f32; N], inverse: bool) {
        let plan = fft_plan();
        for i in 0..N {
            let j = plan.bit_rev[i] as usize;
            if i < j {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        let (tw_re, tw_im) = if inverse {
            (plan.inv_re.as_slice(), plan.inv_im.as_slice())
        } else {
            (plan.fwd_re.as_slice(), plan.fwd_im.as_slice())
        };
        // Stage 0 (half = 1): twiddle is (1.0, 0.0).
        for (rc, ic) in re.chunks_exact_mut(2).zip(im.chunks_exact_mut(2)) {
            let (ar, br) = (rc[0], rc[1]);
            let (ai, bi) = (ic[0], ic[1]);
            rc[0] = ar + br;
            rc[1] = ar - br;
            ic[0] = ai + bi;
            ic[1] = ai - bi;
        }
        // Stage 1 (half = 2): two butterflies per 4-element block.
        let (c0r, c0i, c1r, c1i) = (tw_re[1], tw_im[1], tw_re[2], tw_im[2]);
        for (rc, ic) in re.chunks_exact_mut(4).zip(im.chunks_exact_mut(4)) {
            let (t0r, t0i) = (rc[2] * c0r - ic[2] * c0i, rc[2] * c0i + ic[2] * c0r);
            let (t1r, t1i) = (rc[3] * c1r - ic[3] * c1i, rc[3] * c1i + ic[3] * c1r);
            let (a0r, a0i, a1r, a1i) = (rc[0], ic[0], rc[1], ic[1]);
            rc[0] = a0r + t0r;
            ic[0] = a0i + t0i;
            rc[2] = a0r - t0r;
            ic[2] = a0i - t0i;
            rc[1] = a1r + t1r;
            ic[1] = a1i + t1i;
            rc[3] = a1r - t1r;
            ic[3] = a1i - t1i;
        }
        for stage in 2..FFT_LOG2 {
            let half = 1usize << stage;
            let step = half << 1;
            let wr = &tw_re[(half - 1)..(half - 1 + half)];
            let wi = &tw_im[(half - 1)..(half - 1 + half)];
            for (rc, ic) in re.chunks_exact_mut(step).zip(im.chunks_exact_mut(step)) {
                let (are, bre) = rc.split_at_mut(half);
                let (aim, bim) = ic.split_at_mut(half);
                fft_butterfly_block(are, aim, bre, bim, wr, wi);
            }
        }
    }

    pub struct Convolver {
        ir_re: Vec<f32>,
        ir_im: Vec<f32>,
        num_partitions: usize,
        ring_re: Vec<f32>,
        ring_im: Vec<f32>,
        ring_head: usize,
        previous: Box<[f32; BLOCK]>,
        legacy: bool,
        fft_re: Box<[f32; N]>,
        fft_im: Box<[f32; N]>,
    }

    impl Convolver {
        /// From the title's impulse response, excluding its trailing marker.
        pub fn new(ir_slice: &[f32]) -> Option<Self> {
            let mut num_partitions = ir_slice.len() / N;
            if num_partitions > 0 && ir_slice[(num_partitions - 1) * N].to_bits() == MARKER {
                num_partitions -= 1;
            }
            if num_partitions == 0 {
                return None;
            }
            let mut ir_re = Vec::with_capacity(num_partitions * BLOCK);
            let mut ir_im = Vec::with_capacity(num_partitions * BLOCK);
            for p in 0..num_partitions {
                let part = &ir_slice[p * N..(p + 1) * N];
                for b in 0..BLOCK {
                    ir_re.push(part[2 * b]);
                    ir_im.push(part[2 * b + 1]);
                }
            }
            Some(Self {
                ir_re,
                ir_im,
                num_partitions,
                ring_re: vec![0.0; num_partitions * BLOCK],
                ring_im: vec![0.0; num_partitions * BLOCK],
                ring_head: 0,
                previous: Box::new([0.0; BLOCK]),
                legacy: legacy_convolution(),
                fft_re: Box::new([0.0; N]),
                fft_im: Box::new([0.0; N]),
            })
        }

        pub fn process(&mut self, input: &[f32; BLOCK], gains: [f32; 2], output: &mut [f32]) {
            if self.legacy {
                self.fft_re[..BLOCK].copy_from_slice(&input[..BLOCK]);
                self.fft_re[BLOCK..].fill(0.0);
            } else {
                // Overlap-save needs the previous and current input blocks.
                // Zero-padding every new block and keeping only the second
                // output half discards the response to its leading samples.
                self.fft_re[..BLOCK].copy_from_slice(self.previous.as_slice());
                self.fft_re[BLOCK..].copy_from_slice(input.as_slice());
                self.previous.copy_from_slice(input.as_slice());
            }
            self.fft_im.fill(0.0);

            fft(&mut self.fft_re, &mut self.fft_im, false);

            let head = self.ring_head;
            let head_offset = head * BLOCK;
            self.ring_re[head_offset..head_offset + BLOCK].copy_from_slice(&self.fft_re[..BLOCK]);
            self.ring_im[head_offset..head_offset + BLOCK].copy_from_slice(&self.fft_im[..BLOCK]);
            if !self.legacy {
                // With N real samples, DC and Nyquist are two independent
                // real bins in the first interleaved pair of a packed spectrum.
                self.ring_im[head_offset] = self.fft_re[BLOCK];
            }

            let split = head_offset + BLOCK;
            let (ring_re_first, ring_re_second) = self.ring_re.split_at(split);
            let (ring_im_first, ring_im_second) = self.ring_im.split_at(split);
            let (ir_re_first, ir_re_second) = self.ir_re.split_at(split);
            let (ir_im_first, ir_im_second) = self.ir_im.split_at(split);

            let acc_re = &mut self.fft_re[..BLOCK];
            let acc_im = &mut self.fft_im[..BLOCK];
            acc_re.fill(0.0);
            acc_im.fill(0.0);
            for (rr, ri, ir, ii) in [
                (ring_re_first, ring_im_first, ir_re_first, ir_im_first),
                (ring_re_second, ring_im_second, ir_re_second, ir_im_second),
            ] {
                for (((xr, xi), ir_p), ii_p) in rr
                    .chunks_exact(BLOCK)
                    .rev()
                    .zip(ri.chunks_exact(BLOCK).rev())
                    .zip(ir.chunks_exact(BLOCK))
                    .zip(ii.chunks_exact(BLOCK))
                {
                    let first = if self.legacy {
                        0
                    } else {
                        acc_re[0] += xr[0] * ir_p[0];
                        acc_im[0] += xi[0] * ii_p[0];
                        1
                    };
                    for b in first..BLOCK {
                        let (xr, xi, ir_v, ii_v) = (xr[b], xi[b], ir_p[b], ii_p[b]);
                        acc_re[b] += xr * ir_v - xi * ii_v;
                        acc_im[b] += xr * ii_v + xi * ir_v;
                    }
                }
            }

            self.ring_head = if head + 1 == self.num_partitions {
                0
            } else {
                head + 1
            };

            self.fft_re[BLOCK] = if self.legacy { 0.0 } else { self.fft_im[0] };
            if !self.legacy {
                self.fft_im[0] = 0.0;
            }
            self.fft_im[BLOCK] = 0.0;
            for b in 1..BLOCK {
                self.fft_re[N - b] = self.fft_re[b];
                self.fft_im[N - b] = -self.fft_im[b];
            }

            fft(&mut self.fft_re, &mut self.fft_im, true);

            let gain_start = gains[0];
            let gain_step = (gains[1] - gains[0]) / (BLOCK as f32);
            let scale = if self.legacy { 2.0 * IFFT_SCALE } else { IFFT_SCALE };
            for (i, (dst, &re)) in output[..BLOCK]
                .iter_mut()
                .zip(&self.fft_re[BLOCK..N])
                .enumerate()
            {
                let gain = gain_start + gain_step * (i as f32);
                *dst = re * scale * gain;
            }
        }
    }

    #[cfg(test)]
    #[test]
    fn convolution_keeps_partition_order_as_ring_wraps() {
        // A known FIR with taps on both sides of consecutive block
        // boundaries. Pack its real FFT exactly as the DSP takes each IR.
        let taps = [(0, 0.5), (23, -0.25), (BLOCK - 1, 0.125),
            (BLOCK + 17, 0.25), (2 * BLOCK + 3, -0.125)];
        let mut ir = vec![0.0; N * 4];
        for partition in 0..3 {
            let mut re = [0.0; N];
            let mut im = [0.0; N];
            for &(offset, value) in &taps {
                if offset / BLOCK == partition {
                    re[offset % BLOCK] = value;
                }
            }
            fft(&mut re, &mut im, false);
            let packed = &mut ir[partition * N..(partition + 1) * N];
            packed[0] = re[0];
            packed[1] = re[BLOCK];
            for b in 1..BLOCK {
                packed[2 * b] = re[b];
                packed[2 * b + 1] = im[b];
            }
        }
        ir[3 * N] = f32::from_bits(MARKER);
        let mut convolver = Convolver::new(&ir).unwrap();
        convolver.legacy = false;
        let samples: Vec<f32> = (0..8 * BLOCK).map(|i| ((i * 13 % 31) as f32 - 15.0) / 16.0).collect();
        let mut output = [0.0; BLOCK];
        for (i, input) in samples.as_chunks::<BLOCK>().0.iter().enumerate() {
            convolver.process(input, [0.5, 1.0], &mut output);
            for (j, &sample) in output.iter().enumerate() {
                let at = i * BLOCK + j;
                let expected: f32 = taps.iter().filter_map(|&(offset, weight)| {
                    at.checked_sub(offset).map(|source| samples[source] * weight)
                }).sum();
                let gain = 0.5 + 0.5 * j as f32 / BLOCK as f32;
                assert!(
                    (sample - expected * gain).abs() < 1e-5,
                    "block {i}, sample {j}"
                );
            }
        }
    }
}

/// One block of work.
#[repr(C)]
pub struct Command {
    gains: [f32; 2],
    input: *const f32,
    output: *mut f32,
    reserved: u64,
}

pub extern "system" fn XDspConnectWithMaximumStreamLimit(
    base: *mut c_void,
    base_length: u32,
    ir_seconds: u32,
    max_streams: u32,
    max_channels: u32,
    out: *mut *mut Dsp,
) -> HRESULT {
    if base.is_null()
        || !(0x1_0000..=0x1F40_0000).contains(&base_length)
        || ir_seconds > 0x80
        || max_streams > 0x100
        || max_channels > 2
    {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return E_POINTER;
    }
    super::audio::register_telemetry();
    tracing::debug!(
        base_length,
        ir_seconds,
        max_streams,
        max_channels,
        "audio DSP: connected"
    );
    let dsp = Box::new(Dsp {
        max_streams,
        active: Mutex::new(0),
    });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(dsp)) };
    S_OK
}

pub extern "system" fn XDspDisconnect(dsp: *mut Dsp) -> HRESULT {
    if dsp.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspConnectWithMaximumStreamLimit`; disconnected once.
    let active = *unsafe { &*dsp }.active.lock().unwrap_or_else(|e| e.into_inner());
    if active != 0 {
        tracing::warn!(active, "audio DSP: disconnected with streams still active; keeping connection alive for them");
        return S_OK;
    }
    drop(unsafe { Box::from_raw(dsp) });
    S_OK
}

fn valid(desc: &StreamDesc) -> bool {
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    let shape = if kind == CONVOLUTION {
        (1..=2).contains(&channels)
            && matches!(frames, 0x200 | 0x400)
            && options & NOT_FOR_CONVOLUTION == 0
    } else {
        channels == 1 && matches!(frames, 0x200 | 0x400 | 0x800)
    };
    shape && (options & STEREO_OPTIONS == 0 || channels == 2)
}

pub extern "system" fn XDspActivate(
    dsp: *mut Dsp,
    desc: *const StreamDesc,
    status: *mut *const Status,
    stream: *mut *mut Stream,
) -> HRESULT {
    if status.is_null() || stream.is_null() {
        return E_POINTER;
    }
    if dsp.is_null() || desc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes its description.
    let desc = unsafe { &*desc };
    if !valid(desc) {
        return E_INVALIDARG;
    }
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    tracing::trace!(
        kind,
        options,
        frames,
        channels,
        "audio DSP stream: activated"
    );
    {
        // SAFETY: a connection from `XDspConnectWithMaximumStreamLimit`.
        let dsp = unsafe { &*dsp };
        let mut active = dsp.active.lock().unwrap_or_else(|e| e.into_inner());
        if *active >= dsp.max_streams {
            return E_OUTOFMEMORY;
        }
        *active += 1;
    }
    let conv = if kind == CONVOLUTION && channels == 1 && frames == conv::BLOCK as u32 {
        let (ir, ir_floats) = (desc.ir, desc.ir_floats);
        // SAFETY: the title's impulse response, `ir_floats` floats, read
        // (copied) here at activation as the hardware takes it.
        let ir = (!ir.is_null() && ir_floats != 0)
            .then(|| unsafe { std::slice::from_raw_parts(ir, ir_floats as usize) });
        ir.and_then(conv::Convolver::new)
    } else {
        None
    };
    static IDS: AtomicU32 = AtomicU32::new(0);
    let async_mode = conv.is_some() && asynchronous();
    if async_mode {
        let _ = workers();
    }
    let new = Arc::new(Stream {
        dsp: dsp as usize,
        frames: desc.frames,
        channels: desc.channels,
        status: Status {
            submitted: AtomicU32::new(0),
            completed: AtomicU32::new(0),
            reserved: 0,
            result: AtomicI32::new(S_OK),
        },
        closed: Mutex::new(false),
        id: IDS.fetch_add(1, Ordering::Relaxed),
        asynchronous: async_mode,
        in_flight: AtomicU32::new(0),
        conv: Mutex::new(conv),
        spare: Mutex::new(if async_mode {
            (0..MAX_IN_FLIGHT).map(|_| Vec::with_capacity(conv::BLOCK)).collect()
        } else {
            Vec::new()
        }),
    });
    // SAFETY: checked non-null.
    unsafe {
        status.write(&new.status);
        let raw = Arc::as_ptr(&new).cast_mut();
        live_streams().lock().unwrap_or_else(|e| e.into_inner()).insert(raw as usize, new);
        stream.write(raw);
    }
    S_OK
}

pub extern "system" fn XDspDeactivate(stream: *mut Stream) -> HRESULT {
    if stream.is_null() {
        return E_INVALIDARG;
    }
    let Some(stream) = claim_for_deactivation(stream as usize) else {
        if REFUSED_DEACTIVATIONS.fetch_add(1, Ordering::Relaxed) == 0 {
            tracing::warn!(
                stream = format_args!("{stream:p}"),
                "audio DSP: refused to deactivate a stream that is not live (double deactivate; said once, counted)"
            );
        }
        return E_INVALIDARG;
    };
    // Wait for any in-flight worker block before freeing the stream.
    *stream.closed.lock().unwrap_or_else(|e| e.into_inner()) = true;
    wait_until_none(&stream.in_flight, "audio DSP: deactivate");
    // SAFETY: the connection outlives its streams.
    let dsp = unsafe { &*(stream.dsp as *const Dsp) };
    let mut active = dsp.active.lock().unwrap_or_else(|e| e.into_inner());
    *active = active.saturating_sub(1);
    S_OK
}

/// Submits one block: mono 1024-frame convolution runs asynchronously on
/// high-priority DSP workers (`LARP_AUDIO_ASYNC`, default on) off the title's
/// mixer thread; other modes write silence and complete at once.
pub extern "system" fn XDspSubmitCommand(
    stream: *mut Stream,
    command: *const Command,
    ticket: *mut u32,
) -> HRESULT {
    if stream.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    let Some(s) = live_streams().lock().unwrap_or_else(|e| e.into_inner()).get(&(stream as usize)).cloned() else {
        return E_INVALIDARG;
    };
    let closed = s.closed.lock().unwrap_or_else(|e| e.into_inner());
    if *closed {
        return E_INVALIDARG;
    }
    // SAFETY: the title's command stays live during the call.
    let command = unsafe { &*command };
    let next = s.status.submitted.load(Ordering::Relaxed).wrapping_add(1);
    if s.asynchronous {
        wait_for_room(&s);
    }
    let input = (s.asynchronous && !command.output.is_null() && !command.input.is_null()).then(|| {
        // SAFETY: mono 1024-frame convolution input block.
        let raw = unsafe { std::slice::from_raw_parts(command.input, conv::BLOCK) };
        let mut block = s.spare.lock().unwrap_or_else(|e| e.into_inner()).pop()
            .expect("DSP admission reserves one preallocated block per in-flight command");
        block.clear();
        block.extend_from_slice(raw);
        block
    });
    let job = Job {
        stream: Arc::clone(&s),
        input,
        title_input: command.input,
        gains: command.gains,
        output: command.output,
        ticket: next,
        accepted: std::time::Instant::now(),
    };
    s.status.submitted.store(next, Ordering::Release);
    if !ticket.is_null() {
        // SAFETY: optional out parameter.
        unsafe { ticket.write(next) };
    }
    if s.asynchronous {
        let before = s.in_flight.fetch_add(1, Ordering::AcqRel);
        if before != 0 {
            LATE.fetch_add(1, Ordering::Relaxed);
        }
        let workers = workers();
        let sent = workers[s.id as usize % workers.len()]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(job);
        if let Err(back) = sent {
            run(back.0);
        }
    } else {
        run(job);
    }
    S_OK
}

fn run(job: Job) {
    let Job { stream: s, input, title_input, gains, output, ticket, accepted } = job;
    let mut result = S_OK;
    if !output.is_null() {
        let mut conv = s.conv.lock().unwrap_or_else(|e| e.into_inner());
        let local;
        let given = match input.as_deref() {
            Some(copied) => Some(copied),
            // SAFETY: synchronous path on title's thread; input block is live.
            None if !title_input.is_null() && conv.is_some() => {
                // Copy before borrowing output: the title may submit in-place.
                local = unsafe { title_input.cast::<[f32; conv::BLOCK]>().read_unaligned() };
                Some(local.as_slice())
            }
            None => None,
        };
        match (conv.as_mut(), given) {
            (Some(c), Some(in_slice)) => {
                // SAFETY: `in_slice` has `conv::BLOCK` floats, `output` holds one block.
                let (in_arr, out_slice) = unsafe {
                    (
                        &*in_slice.as_ptr().cast::<[f32; conv::BLOCK]>(),
                        std::slice::from_raw_parts_mut(output, conv::BLOCK),
                    )
                };
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    c.process(in_arr, gains, out_slice);
                }));
                if ran.is_err() {
                    tracing::error!("audio DSP: convolution panicked; outputting silence and disabling stream reverb");
                    out_slice.fill(0.0);
                    *conv = None;
                    result = E_FAIL;
                }
            }
            _ => {
                let samples = (s.frames * s.channels) as usize;
                // SAFETY: title's output buffer holds one block of the stream.
                unsafe { std::ptr::write_bytes(output, 0, samples) };
            }
        }
    }
    if let Some(block) = input {
        let mut spare = s.spare.lock().unwrap_or_else(|e| e.into_inner());
        spare.push(block);
    }
    s.status.result.store(result, Ordering::Relaxed);
    s.status.completed.store(ticket, Ordering::Release);
    let elapsed = accepted.elapsed().as_micros() as u64;
    COMPLETED.fetch_add(1, Ordering::Relaxed);
    MOST_US.fetch_max(elapsed, Ordering::Relaxed);
    // The title checks a 48 kHz convolution ticket one block later.
    if elapsed > u64::from(s.frames) * 1_000_000 / 48_000 {
        MISSED_DEADLINE.fetch_add(1, Ordering::Relaxed);
    }
    if s.asynchronous {
        s.in_flight.fetch_sub(1, Ordering::Release);
        larp_gpu::fence::wake_address(s.in_flight.as_ptr().cast());
    }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dsp",
        dlls: &["chad.dll"],
        exports: vec![
            hle_export!(XDspConnectWithMaximumStreamLimit),
            hle_export!(XDspDisconnect),
            hle_export!(XDspActivate),
            hle_export!(XDspDeactivate),
            hle_export!(XDspSubmitCommand),
        ],
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    fn connect() -> *mut Dsp {
        let mut base = [0u8; 16];
        let mut dsp = std::ptr::null_mut();
        let hr = XDspConnectWithMaximumStreamLimit(base.as_mut_ptr().cast(), 0x1_0000, 1, 2, 1, &mut dsp);
        assert_eq!(hr, S_OK);
        dsp
    }

    fn activate(dsp: *mut Dsp) -> (HRESULT, *mut Stream) {
        // A 1024-frame mono stream of a non-convolution kind: no worker thread.
        let desc = StreamDesc { kind: 2, options: 0, frames: 0x400, channels: 1, ir_floats: 0, ir: std::ptr::null() };
        let mut status = std::ptr::null();
        let mut stream = std::ptr::null_mut();
        (XDspActivate(dsp, &desc, &mut status, &mut stream), stream)
    }

    fn active(dsp: *mut Dsp) -> u32 {
        // SAFETY: a live connection from `connect`.
        *unsafe { &*dsp }.active.lock().unwrap()
    }

    #[test]
    fn double_deactivate_is_refused_and_keeps_the_live_count() {
        let dsp = connect();
        let (hr, stream) = activate(dsp);
        assert_eq!(hr, S_OK);
        assert_eq!(active(dsp), 1);
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(active(dsp), 0);
        // The second deactivation must neither free again nor wrap the count.
        assert_eq!(XDspDeactivate(stream), E_INVALIDARG);
        assert_eq!(active(dsp), 0);
        // The connection still hands out its full stream limit afterwards.
        let (a, first) = activate(dsp);
        let (b, second) = activate(dsp);
        assert_eq!((a, b), (S_OK, S_OK));
        assert_eq!(activate(dsp).0, E_OUTOFMEMORY);
        assert_eq!(XDspDeactivate(first), S_OK);
        assert_eq!(XDspDeactivate(second), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn asynchronous_in_place_blocks_finish_before_deactivation_returns() {
        let dsp = connect();
        let mut ir = [0.0; 2 * conv::BLOCK];
        ir[0] = 1.0;
        ir[1] = 1.0;
        for bin in ir[2..].as_chunks_mut::<2>().0 {
            bin[0] = 1.0;
        }
        let desc = StreamDesc {
            kind: CONVOLUTION, options: 0, frames: conv::BLOCK as u32, channels: 1,
            ir_floats: ir.len() as u32, ir: ir.as_ptr(),
        };
        let mut stream = std::ptr::null_mut();
        let mut status = std::ptr::null();
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        let owned = {
            let mut live = live_streams().lock().unwrap();
            let entry = live.get_mut(&(stream as usize)).unwrap();
            let s = Arc::get_mut(entry).unwrap();
            s.asynchronous = true;
            *s.spare.get_mut().unwrap() = (0..MAX_IN_FLIGHT)
                .map(|_| Vec::with_capacity(conv::BLOCK)).collect();
            Arc::clone(entry)
        };
        let mut blocks = [[1.0; conv::BLOCK], [-0.5; conv::BLOCK]];
        for (i, block) in blocks.iter_mut().enumerate() {
            let command = Command {
                gains: [1.0; 2], input: block.as_ptr(), output: block.as_mut_ptr(), reserved: 0,
            };
            let mut ticket = 0;
            assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
            assert_eq!(ticket, i as u32 + 1);
        }
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(owned.status.completed.load(Ordering::Acquire), 2);
        for (block, expected) in blocks.iter().zip([1.0, -0.5]) {
            assert!(block.iter().all(|&v| (v - expected).abs() < 1e-5));
        }
        let command = Command { gains: [1.0; 2], input: std::ptr::null(), output: std::ptr::null_mut(), reserved: 0 };
        assert_eq!(XDspSubmitCommand(stream, &command, std::ptr::null_mut()), E_INVALIDARG);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn deactivating_a_stream_never_activated_is_refused() {
        let bogus = 0x10usize as *mut Stream;
        assert_eq!(XDspDeactivate(bogus), E_INVALIDARG);
        assert_eq!(XDspDeactivate(std::ptr::null_mut()), E_INVALIDARG);
    }
}
