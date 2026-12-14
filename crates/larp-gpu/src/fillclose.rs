//! Fills of table constant views done at the list's close, on the thread
//! that records it, instead of by the submitting thread at submission.
//! A fill the close does not take stays a step of the submission.
//!
//! A table's constant view reads its bytes from the list's scratch memory,
//! filled from title memory (`draw.rs` `table_constants`). A fill whose
//! source lies in the transient pool, the one reservation labelled GPU
//! execute-read (`crate::regions::in_execute_read`), is done when the
//! title closes the list (`HostList::close`, at the title's Close or at a
//! cut): the GPU never writes that memory, so no title copy, shader or
//! flight changes it and no step of a submission orders against it; its
//! pages are reused only once the GPU passed the submission that released
//! them; the title's upload functions write a range before they bind it;
//! and what the title hands its callers to write is written by the
//! recording context before it closes the list (the premise; the check
//! below counts it).

#[cfg(feature = "diagnostics")]
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Since the last report: fills done at a close and their bytes, their
/// microseconds summed over threads, the closes that did any; fills left
/// to the submission with the source outside the transient pool, and the
/// bytes of those left; fills held for a
/// close that the submission did (no close came); the check's fills
/// compared, different and their bytes that differ.
#[cfg(feature = "diagnostics")]
static COUNTS: [AtomicU64; 11] = [const { AtomicU64::new(0) }; 11];

#[cfg(feature = "diagnostics")]
mod at {
    pub(super) const DONE: usize = 0;
    pub(super) const DONE_BYTES: usize = 1;
    pub(super) const DONE_US: usize = 2;
    pub(super) const CLOSES: usize = 3;
    pub(super) const LEFT_ELSEWHERE: usize = 4;
    pub(super) const LEFT: usize = 5;
    pub(super) const LEFT_BYTES: usize = 6;
    pub(super) const UNCLOSED: usize = 7;
    pub(super) const COMPARED: usize = 8;
    pub(super) const DIFFERENT: usize = 9;
    pub(super) const DIFFERENT_BYTES: usize = 10;
}

#[cfg(feature = "diagnostics")]
fn add(i: usize, n: u64) {
    COUNTS[i].fetch_add(n, Relaxed);
}

/// A list's fills held for its close: (destination in its scratch memory,
/// source in title memory, bytes); with the check, the bytes each copied
/// and where they are kept.
#[derive(Default)]
pub(crate) struct AtClose {
    fills: Vec<(usize, usize, usize)>,
    /// Scratch of [`Self::run`]: the fills not read together.
    #[cfg(not(feature = "diagnostics"))]
    left: Vec<usize>,
    #[cfg(feature = "diagnostics")]
    kept: Vec<u8>,
    /// (source, bytes, offset in `kept`).
    #[cfg(feature = "diagnostics")]
    copied: Vec<(usize, usize, usize)>,
}

impl AtClose {
    /// Whether a fill of `len` bytes from `src` (made by `from`) is held for
    /// the close, then held; else it stays a step of the submission.
    pub(crate) fn hold(&mut self, dst: usize, src: usize, len: usize, from: crate::host::StepFrom) -> bool {
        if from != crate::host::StepFrom::FillTable {
            return false;
        }
        if !crate::regions::in_execute_read(src, len) {
            #[cfg(feature = "diagnostics")]
            {
                add(at::LEFT_ELSEWHERE, 1);
                add(at::LEFT, 1);
                add(at::LEFT_BYTES, len as u64);
            }
            return false;
        }
        self.fills.push((dst, src, len));
        true
    }

    /// The held fills, done now on this thread: at the list's close, or
    /// (`closed` false) by the submission for a list that came to it
    /// without one.
    pub(crate) fn run(&mut self, closed: bool) {
        if self.fills.is_empty() {
            return;
        }
        let _zone = larp_tracy::zone!("list: fills of table constant views at the close");
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        // All the fills read at once where they can be, the guards asked
        // once for the span they lie in; the rest one by one as before.
        #[cfg(not(feature = "diagnostics"))]
        {
            let mut left = std::mem::take(&mut self.left);
            left.clear();
            if !in_place_together(&self.fills, &mut left) {
                left.clear();
                left.extend(0..self.fills.len());
            }
            for &i in &left {
                let (dst, src, len) = self.fills[i];
                let read = crate::safecopy::step();
                crate::host::copy_mapped(dst as *mut u8, src as *const u8, len, false);
                drop(read);
            }
            self.left = left;
        }
        #[cfg(feature = "diagnostics")]
        for &(dst, src, len) in &self.fills {
            // Its source in place where views the runtime mapped show it
            // (`crate::safecopy::read`), as the step at submission reads it.
            let read = crate::safecopy::step();
            // With the check, the bytes are kept for [`Self::check`].
            #[cfg(feature = "diagnostics")]
            {
                let offset = self.kept.len();
                self.kept.resize(offset + len, 0);
                crate::host::copy_mapped(self.kept[offset..].as_mut_ptr(), src as *const u8, len, false);
                // SAFETY: `dst` is `len` bytes of the list's scratch memory,
                // which it holds until its reset; `kept` is ours.
                unsafe { std::ptr::copy_nonoverlapping(self.kept[offset..].as_ptr(), dst as *mut u8, len) };
                self.copied.push((src, len, offset));
            }
            #[cfg(feature = "diagnostics")]
            crate::safecopy::count_step(crate::host::StepFrom::FillTable, read.how(), len);
            drop(read);
            #[cfg(feature = "diagnostics")]
            add(if closed { at::DONE_BYTES } else { at::LEFT_BYTES }, len as u64);
        }
        #[cfg(feature = "diagnostics")]
        {
            let n = self.fills.len() as u64;
            if closed {
                add(at::DONE, n);
                add(at::CLOSES, 1);
                add(at::DONE_US, started.elapsed().as_micros() as u64);
            } else {
                add(at::UNCLOSED, n);
                add(at::LEFT, n);
            }
        }
        #[cfg(not(feature = "diagnostics"))]
        let _ = closed;
        self.fills.clear();
    }

    /// Diagnostics builds, at the list's submission: each fill's bytes, kept
    /// at the close, against its source now, which the fill at submission
    /// would copy.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn check(&mut self) {
        if self.copied.is_empty() {
            return;
        }
        static SAID: AtomicU64 = AtomicU64::new(0);
        let mut now: Vec<u8> = Vec::new();
        for &(src, len, offset) in &self.copied {
            now.clear();
            now.resize(len, 0);
            // Read as the fill at submission reads it.
            let read = crate::safecopy::step();
            crate::host::copy_mapped(now.as_mut_ptr(), src as *const u8, len, false);
            drop(read);
            add(at::COMPARED, 1);
            let then = &self.kept[offset..offset + len];
            if then != now.as_slice() {
                let differ = then.iter().zip(&now).filter(|(a, b)| a != b).count();
                let first = then.iter().zip(&now).position(|(a, b)| a != b).unwrap_or(0);
                add(at::DIFFERENT, 1);
                add(at::DIFFERENT_BYTES, differ as u64);
                if SAID.fetch_add(1, Relaxed) < 16 {
                    tracing::warn!(
                        "fills of table constant views: one filled at its list's close differs from its source at \
                         submission: {src:#x}+{len:#x}, {differ} bytes, the first at +{first:#x} ({}) (the first 16)",
                        crate::regions::describe(crate::regions::base_of(src))
                    );
                }
            }
        }
        self.kept.clear();
        self.copied.clear();
    }

    /// Whether no fill is held.
    pub(crate) fn is_empty(&self) -> bool {
        self.fills.is_empty()
    }

    /// At the list's reset.
    pub(crate) fn reuse(&mut self) {
        use crate::host::Reuse;
        self.fills.reuse();
        #[cfg(not(feature = "diagnostics"))]
        self.left.reuse();
        #[cfg(feature = "diagnostics")]
        {
            self.kept.reuse();
            self.copied.reuse();
        }
    }
}

/// The widest span of title memory the fills of one close are read in
/// together: past it they are read one by one, so a read does not hold
/// the runtime's remapping of a wide range (`crate::watch`) for long.
#[cfg(any(test, not(feature = "diagnostics")))]
const SPAN_MOST: usize = 32 << 20;

/// The span `[first, end)` of title memory the fills read, if it is not
/// empty and no wider than [`SPAN_MOST`].
#[cfg(any(test, not(feature = "diagnostics")))]
fn span(fills: &[(usize, usize, usize)]) -> Option<(usize, usize)> {
    let (first, end) = fills
        .iter()
        .filter(|f| f.2 != 0)
        .fold((usize::MAX, 0), |(a, b), &(_, src, len)| (a.min(src), b.max(src.saturating_add(len))));
    (first < end && end - first <= SPAN_MOST).then_some((first, end))
}

/// Reads the fills in place together: the span they lie in asked once, as
/// a fill alone asks for its own range in `crate::safecopy::read` (three
/// locks taken a fill: the runtime's mapping spans twice and the views
/// once, which all recording threads share), then each copied with no
/// lock. True if the span could be read so; the fills whose copy faulted
/// (expected never) are put in `left`, read through the kernel after the
/// span is given back. False, with `left` as it was, to read them one by
/// one.
///
/// The span is readable where a fill's own range is: a heap committed at
/// its reservation holding the span holds each range, and views showing
/// the span whole show each range whole. A span touching a taken buffer
/// (`crate::regions::touches_taken`) goes one by one, so a fill there is
/// counted as it was.
#[cfg(not(feature = "diagnostics"))]
fn in_place_together(fills: &[(usize, usize, usize)], left: &mut Vec<usize>) -> bool {
    let Some((first, end)) = span(fills) else {
        return false;
    };
    let len = end - first;
    if crate::regions::touches_taken(first, len) {
        return false;
    }
    let committed = crate::regions::in_committed_heap(first, len);
    let _held = if committed {
        None
    } else {
        // While the runtime cannot change what the span shows; if it is
        // changing it now, each fill goes on its own way.
        let Some(held) = crate::watch::title_memory_reading_now(first, len) else {
            return false;
        };
        if !crate::titleviews::shown(first, len) {
            return false;
        }
        Some(held)
    };
    copy_each(fills, left);
    true
}

/// Copies each fill with no question asked, the faulted ones put in
/// `left` (`crate::safecopy::copy_known`): for fills whose sources the
/// caller knows readable.
#[cfg(any(test, not(feature = "diagnostics")))]
fn copy_each(fills: &[(usize, usize, usize)], left: &mut Vec<usize>) {
    for (i, &(dst, src, len)) in fills.iter().enumerate() {
        // `dst` is `len` bytes of the list's scratch memory, which it holds
        // until its reset.
        if len != 0 && !crate::safecopy::copy_known(src as *const u8, dst as *mut u8, len) {
            left.push(i);
        }
    }
}

/// Diagnostics: the report's line, per frame.
#[cfg(feature = "diagnostics")]
pub(crate) fn line(frames: f64) {
    let c: Vec<f64> = COUNTS.iter().map(|c| c.swap(0, Relaxed) as f64).collect();
    let f = |i: usize| c[i] / frames;
    if f(at::DONE) + f(at::LEFT) == 0.0 {
        return;
    }
    let check = format!(
        "; check: {:.0} compared with their source at submission, {:.1} different ({:.0} bytes)",
        f(at::COMPARED),
        f(at::DIFFERENT),
        f(at::DIFFERENT_BYTES)
    );
    tracing::debug!(
        "  fills of table constant views per frame: {:.0} done at their list's close ({:.2} MB, {:.2} ms summed over the \
         recording threads, at {:.0} closes); {:.0} left to the submission ({:.2} MB): {:.0} with the source \
         outside the transient pool, {:.0} held for a close that did not come{check}",
        f(at::DONE),
        f(at::DONE_BYTES) / 1e6,
        f(at::DONE_US) / 1e3,
        f(at::CLOSES),
        f(at::LEFT),
        f(at::LEFT_BYTES) / 1e6,
        f(at::LEFT_ELSEWHERE),
        f(at::UNCLOSED),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_span_bounds_every_fill_and_skips_empty_ones() {
        assert_eq!(span(&[]), None);
        assert_eq!(span(&[(0, 0x1000, 0)]), None);
        assert_eq!(span(&[(0, 0x2000, 0x40), (0, 0x1000, 0x10), (0, 0x9000, 0)]), Some((0x1000, 0x2040)));
        assert_eq!(span(&[(0, usize::MAX - 4, 16)]), Some((usize::MAX - 4, usize::MAX)));
    }

    #[test]
    fn a_span_too_wide_is_read_fill_by_fill() {
        assert_eq!(span(&[(0, 0, 1), (0, SPAN_MOST - 1, 1)]), Some((0, SPAN_MOST)));
        assert_eq!(span(&[(0, 0, 1), (0, SPAN_MOST, 1)]), None);
    }

    /// Fills from memory of ours (no view, no committed heap): every fill is
    /// copied, by the way one by one, and nothing else is written.
    #[test]
    fn fills_outside_title_memory_are_all_done() {
        let src: Vec<u8> = (0..4096u32).map(|i| (i * 7) as u8).collect();
        let mut dst = vec![0u8; 4096];
        let base = src.as_ptr() as usize;
        let to = dst.as_mut_ptr() as usize;
        let mut at = AtClose {
            fills: vec![(to, base + 100, 50), (to + 1000, base + 3000, 600), (to + 2000, base, 0), (to + 3000, base + 7, 1)],
            ..AtClose::default()
        };
        at.run(true);
        assert!(at.is_empty());
        assert_eq!(&dst[..50], &src[100..150]);
        assert_eq!(&dst[1000..1600], &src[3000..3600]);
        assert_eq!(dst[3000], src[7]);
        assert!(dst[50..1000].iter().chain(&dst[1600..3000]).chain(&dst[3001..]).all(|&b| b == 0));
    }

    /// A fill whose source faults is left for the kernel; the others are
    /// copied.
    #[test]
    fn a_fill_that_faults_is_left_and_the_rest_copied() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, VirtualAlloc, VirtualFree};
        // SAFETY: a fresh page of ours that cannot be read, freed below.
        let gone = unsafe { VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_NOACCESS) } as usize;
        assert_ne!(gone, 0);
        let src = [9u8; 64];
        let mut dst = [0u8; 192];
        let to = dst.as_mut_ptr() as usize;
        let mut left = Vec::new();
        copy_each(&[(to, src.as_ptr() as usize, 64), (to + 64, gone, 64), (to + 128, src.as_ptr() as usize, 64)], &mut left);
        assert_eq!(left, [1]);
        assert!(dst[..64].iter().chain(&dst[128..]).all(|&b| b == 9));
        // SAFETY: the page allocated above.
        unsafe { VirtualFree(gone as *mut _, 0, MEM_RELEASE) };
    }
}
