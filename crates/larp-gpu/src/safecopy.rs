//! Reads of title memory in place, without a call into the system (x86_64
//! builds), where we know the pages are readable before touching them.
//!
//! A refresh reads title memory through the kernel
//! (`crate::host::copy_mapped`, `ReadProcessMemory` of our own process) so
//! that a page that is not there (the runtime remapping it, a streamed
//! texture's missing mips) makes the read fail instead of faulting. That is
//! a system call per range: 19,592 a frame in the refresh phase of one run,
//! 75.9 ms with their bytes, and under Wine each one also takes the lock
//! over the process's memory map.
//!
//! Here the bytes are copied by one `rep movsb`, only where the source is
//! known readable from our own notes, decided before the copy
//! (`crate::watch::read_only_why`): every 64 KiB block of the range is
//! view memory we made read-only ourselves and the runtime has not remapped
//! since, and the copy runs while the runtime cannot remap it
//! (`crate::watch::title_memory_reading_now`). Only into memory of ours
//! (`crate::host::read_to`). Anything else (write-watched heaps, whose
//! protection is the title's; blocks open for writing; memory that is no
//! title memory, such as the thread stack beside title memory that one run
//! read through its guard page) goes through the kernel, as before.
//!
//! Two kinds of memory are read in place with the guards not asked:
//! - a range that lies whole in one of the title's heaps committed at their
//!   reservation, the write-combined heap and the coherent heaps
//!   (`crate::regions::in_committed_heap`), with nothing asked at all: the
//!   title makes each with one call that reserves and commits it readable
//!   and writable, the runtime answers the call with plain committed memory
//!   and maps no view into it (`larp_hle`, `XMemVirtualAlloc`), the
//!   title has no call that changes a protection, and it frees them only as
//!   it ends. Buffer objects' and taken buffers' bytes are read from them
//!   at every close of a lock;
//! - a range that views the runtime mapped show whole
//!   (`crate::titleviews::shown`), asked while the mapping holds still, for
//!   every reader ([`read`] says why such a view is readable).
//!
//! A vectored handler stays as a backstop: an access violation or in-page
//! error at the routine's one copy instruction sends the thread to the
//! failure return, and the kernel then reads the range. The reads above
//! expect none; one reader relies on it ([`copy_known`] of memory that
//! may be gone). Guard pages and stack overflows are not taken.

#[cfg(target_arch = "x86_64")]
std::arch::global_asm!(
    ".section .text,\"xr\"",
    ".p2align 4",
    ".globl larp_read_in_place",
    ".def larp_read_in_place; .scl 2; .type 32; .endef",
    ".seh_proc larp_read_in_place",
    "larp_read_in_place:",
    "push rdi",
    ".seh_pushreg rdi",
    "push rsi",
    ".seh_pushreg rsi",
    ".seh_endprologue",
    "mov rdi, rcx",
    "mov rsi, rdx",
    "mov rcx, r8",
    "shr rcx, 3",
    ".globl larp_read_in_place_at",
    "larp_read_in_place_at:",
    "rep movsq",
    "mov rcx, r8",
    "and rcx, 7",
    "rep movsb",
    ".globl larp_read_in_place_end",
    "larp_read_in_place_end:",
    "xor eax, eax",
    "pop rsi",
    "pop rdi",
    "ret",
    ".globl larp_read_in_place_fault",
    "larp_read_in_place_fault:",
    "mov eax, 1",
    "pop rsi",
    "pop rdi",
    "ret",
    ".seh_endproc",
    ".p2align 4",
    ".globl larp_read_in_place_avx2",
    ".def larp_read_in_place_avx2; .scl 2; .type 32; .endef",
    ".seh_proc larp_read_in_place_avx2",
    "larp_read_in_place_avx2:",
    "push rdi",
    ".seh_pushreg rdi",
    "push rsi",
    ".seh_pushreg rsi",
    ".seh_endprologue",
    "mov rdi, rcx",
    "mov rsi, rdx",
    "mov rcx, r8",
    "shr rcx, 7",
    "jz 3f",
    ".globl larp_read_in_place_avx2_at",
    "larp_read_in_place_avx2_at:",
    "4:",
    "vmovdqu ymm0, ymmword ptr [rsi]",
    "vmovdqu ymm1, ymmword ptr [rsi + 32]",
    "vmovdqu ymm2, ymmword ptr [rsi + 64]",
    "vmovdqu ymm3, ymmword ptr [rsi + 96]",
    "vmovdqu ymmword ptr [rdi], ymm0",
    "vmovdqu ymmword ptr [rdi + 32], ymm1",
    "vmovdqu ymmword ptr [rdi + 64], ymm2",
    "vmovdqu ymmword ptr [rdi + 96], ymm3",
    "add rsi, 128",
    "add rdi, 128",
    "dec rcx",
    "jnz 4b",
    "3:",
    "mov rcx, r8",
    "and rcx, 127",
    "shr rcx, 5",
    "jz 5f",
    "1:",
    "vmovdqu ymm0, ymmword ptr [rsi]",
    "vmovdqu ymmword ptr [rdi], ymm0",
    "add rsi, 32",
    "add rdi, 32",
    "dec rcx",
    "jnz 1b",
    "5:",
    // The last 0-31 bytes: one 32-byte move ending at the range's end,
    // overlapping bytes already copied (the routine is called for more
    // than 64 bytes, so the loops above copied 64 at least and the move
    // starts inside the range), in place of two `rep` moves whose start-up
    // cost is most of the time at these sizes.
    "mov rcx, r8",
    "and rcx, 31",
    "jz 6f",
    "vmovdqu ymm0, ymmword ptr [rsi + rcx - 32]",
    "vmovdqu ymmword ptr [rdi + rcx - 32], ymm0",
    "6:",
    "vzeroupper",
    ".globl larp_read_in_place_avx2_end",
    "larp_read_in_place_avx2_end:",
    "xor eax, eax",
    "pop rsi",
    "pop rdi",
    "ret",
    ".globl larp_read_in_place_avx2_fault",
    "larp_read_in_place_avx2_fault:",
    "vzeroupper",
    "mov eax, 1",
    "pop rsi",
    "pop rdi",
    "ret",
    ".seh_endproc",
    // 0 to 64 bytes (most reads: a structure of the title's, a table's
    // constants): at most four loads that may overlap, all inside the
    // range, then the stores. A leaf: no stack, no non-volatile register,
    // so no unwind data is needed; a fault in it goes to its failure return
    // as the others' do.
    ".p2align 4",
    ".globl larp_read_small",
    ".def larp_read_small; .scl 2; .type 32; .endef",
    "larp_read_small:",
    ".globl larp_read_small_at",
    "larp_read_small_at:",
    "cmp r8, 16",
    "jb 10f",
    "cmp r8, 32",
    "ja 20f",
    "movdqu xmm0, xmmword ptr [rdx]",
    "movdqu xmm1, xmmword ptr [rdx + r8 - 16]",
    "movdqu xmmword ptr [rcx], xmm0",
    "movdqu xmmword ptr [rcx + r8 - 16], xmm1",
    "xor eax, eax",
    "ret",
    "20:",
    "movdqu xmm0, xmmword ptr [rdx]",
    "movdqu xmm1, xmmword ptr [rdx + 16]",
    "movdqu xmm2, xmmword ptr [rdx + r8 - 32]",
    "movdqu xmm3, xmmword ptr [rdx + r8 - 16]",
    "movdqu xmmword ptr [rcx], xmm0",
    "movdqu xmmword ptr [rcx + 16], xmm1",
    "movdqu xmmword ptr [rcx + r8 - 32], xmm2",
    "movdqu xmmword ptr [rcx + r8 - 16], xmm3",
    "xor eax, eax",
    "ret",
    "10:",
    "cmp r8, 8",
    "jb 11f",
    "mov rax, qword ptr [rdx]",
    "mov r9, qword ptr [rdx + r8 - 8]",
    "mov qword ptr [rcx], rax",
    "mov qword ptr [rcx + r8 - 8], r9",
    "xor eax, eax",
    "ret",
    "11:",
    "cmp r8, 4",
    "jb 12f",
    "mov eax, dword ptr [rdx]",
    "mov r9d, dword ptr [rdx + r8 - 4]",
    "mov dword ptr [rcx], eax",
    "mov dword ptr [rcx + r8 - 4], r9d",
    "xor eax, eax",
    "ret",
    "12:",
    "test r8, r8",
    "jz 13f",
    // 1 to 3 bytes: the first, the middle and the last.
    "mov r10, r8",
    "shr r10, 1",
    "movzx eax, byte ptr [rdx]",
    "movzx r9d, byte ptr [rdx + r8 - 1]",
    "movzx r11d, byte ptr [rdx + r10]",
    "mov byte ptr [rcx], al",
    "mov byte ptr [rcx + r10], r11b",
    "mov byte ptr [rcx + r8 - 1], r9b",
    "13:",
    "xor eax, eax",
    "ret",
    ".globl larp_read_small_end",
    "larp_read_small_end:",
    ".globl larp_read_small_fault",
    "larp_read_small_fault:",
    "mov eax, 1",
    "ret",
);

#[cfg(target_arch = "x86_64")]
unsafe extern "C" {
    /// Copies `len` bytes from `src` to `dst`; 0 if done, 1 if a page
    /// faulted (part of `dst` may be written).
    fn larp_read_in_place(dst: *mut u8, src: *const u8, len: usize) -> u32;
    fn larp_read_in_place_avx2(dst: *mut u8, src: *const u8, len: usize) -> u32;
    /// [`larp_read_in_place`] for `len` of 64 at most.
    fn larp_read_small(dst: *mut u8, src: *const u8, len: usize) -> u32;
    /// The copy instruction range `[at, end)`, and where a fault in it goes on.
    static larp_read_in_place_at: u8;
    static larp_read_in_place_end: u8;
    static larp_read_in_place_fault: u8;
    static larp_read_in_place_avx2_at: u8;
    static larp_read_in_place_avx2_end: u8;
    static larp_read_in_place_avx2_fault: u8;
    static larp_read_small_at: u8;
    static larp_read_small_end: u8;
    static larp_read_small_fault: u8;
}

/// The longest copy `larp_read_small` makes: up to it, overlapping moves of
/// 16 bytes or less beat a `rep` move's start-up and the 32-byte loop.
#[cfg(target_arch = "x86_64")]
const SMALL: usize = 64;

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn read_in_place(dst: *mut u8, src: *const u8, len: usize) -> u32 {
    static HAS_AVX2: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    let avx2 = match HAS_AVX2.load(std::sync::atomic::Ordering::Relaxed) {
        2 => true,
        1 => false,
        _ => {
            let has = std::arch::is_x86_feature_detected!("avx2");
            HAS_AVX2.store(if has { 2 } else { 1 }, std::sync::atomic::Ordering::Relaxed);
            has
        }
    };
    // SAFETY: the caller guarantees `dst` is writable for `len` bytes and
    // the vectored handler is installed: a fault reading `src` in any of the
    // three routines goes to its failure return.
    if len <= SMALL {
        unsafe { larp_read_small(dst, src, len) }
    } else if avx2 {
        unsafe { larp_read_in_place_avx2(dst, src, len) }
    } else {
        unsafe { larp_read_in_place(dst, src, len) }
    }
}

#[cfg(target_arch = "x86_64")]
fn install() {
    use windows_sys::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION, EXCEPTION_IN_PAGE_ERROR, NTSTATUS};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
    };
    unsafe extern "system" fn on_fault(info: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: the system passes the exception being dispatched and the
        // faulting thread's context.
        unsafe {
            let r = &*(*info).ExceptionRecord;
            let code = r.ExceptionCode;
            if code != EXCEPTION_ACCESS_VIOLATION as NTSTATUS && code != EXCEPTION_IN_PAGE_ERROR as NTSTATUS {
                return EXCEPTION_CONTINUE_SEARCH;
            }
            let context = &mut *(*info).ContextRecord;
            let rip = context.Rip as usize;
            let at = std::ptr::addr_of!(larp_read_in_place_at) as usize;
            let end = std::ptr::addr_of!(larp_read_in_place_end) as usize;
            let avx2_at = std::ptr::addr_of!(larp_read_in_place_avx2_at) as usize;
            let avx2_end = std::ptr::addr_of!(larp_read_in_place_avx2_end) as usize;
            if rip >= at && rip < end {
                context.Rip = std::ptr::addr_of!(larp_read_in_place_fault) as u64;
                return EXCEPTION_CONTINUE_EXECUTION;
            }
            if rip >= avx2_at && rip < avx2_end {
                context.Rip = std::ptr::addr_of!(larp_read_in_place_avx2_fault) as u64;
                return EXCEPTION_CONTINUE_EXECUTION;
            }
            let small_at = std::ptr::addr_of!(larp_read_small_at) as usize;
            let small_end = std::ptr::addr_of!(larp_read_small_end) as usize;
            if rip >= small_at && rip < small_end {
                context.Rip = std::ptr::addr_of!(larp_read_small_fault) as u64;
                return EXCEPTION_CONTINUE_EXECUTION;
            }
            EXCEPTION_CONTINUE_SEARCH
        }
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: the handler reads the exception and moves only a thread that
    // faulted on our copy instruction to that routine's failure return.
    ONCE.call_once(|| unsafe {
        AddVectoredExceptionHandler(1, Some(on_fault));
    });
}

/// Since the last frame-rate line, reads of title memory that went through
/// the kernel, by why, as (reads, bytes): 0 into title memory (a title
/// buffer copy), 1 unused, 2 the runtime was changing the
/// range's mapping, 3 the guards' lock was held, 4 view memory the guards
/// know but do not hold read-only now, 5 memory the guards do not keep.
pub(crate) static NOT_IN_PLACE: [[std::sync::atomic::AtomicU64; 2]; 6] =
    [const { [const { std::sync::atomic::AtomicU64::new(0) }; 2] }; 6];

/// Counts a read the kernel does, `why` as in [`NOT_IN_PLACE`].
pub(crate) fn not_in_place(why: usize, len: usize) {
    NOT_IN_PLACE[why][0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    NOT_IN_PLACE[why][1].fetch_add(len as u64, std::sync::atomic::Ordering::Relaxed);
}

/// How a copy or fill step's first read of title memory went
/// ([`step`]); the index of a row of [`STEPS`].
pub(crate) mod how {
    /// In place: views the runtime mapped show every byte ([`super::read`]).
    pub(crate) const VIEWS: u8 = 0;
    /// In place by the guards' rule (blocks read-only by our hand).
    pub(crate) const GUARDS: u8 = 1;
    /// Done on the card (`host::copy_late`, `host::fill_late`): no
    /// read on the CPU.
    #[cfg(feature = "diagnostics")]
    pub(crate) const CARD: u8 = 2;
    /// Through the kernel: the destination is title memory (a title buffer
    /// copy on the CPU), which is only written through it.
    pub(crate) const TITLE_DST: u8 = 3;
    /// Through the kernel: views do not show every byte and the guards'
    /// rule says no.
    pub(crate) const NOT_SHOWN: u8 = 4;
    /// Through the kernel: the runtime was changing the range's mapping.
    pub(crate) const CHANGING: u8 = 5;
    /// Through the kernel: the copy in place faulted (expected never).
    pub(crate) const FAULTED: u8 = 6;
    /// In place: the source lies whole in a heap of the title's committed
    /// at its reservation, for the run ([`super::read`]).
    pub(crate) const HEAPS: u8 = 7;
    /// No read of title memory (nothing to copy, or a diagnostics copy
    /// mode).
    pub(crate) const NONE: u8 = 8;
    #[cfg(feature = "diagnostics")]
    pub(crate) const N: usize = 9;
}

/// Outside a step.
const NOT_STEP: u8 = u8::MAX;

thread_local! {
    /// In a copy or fill step: [`how::NONE`] until its first read says how
    /// it went; [`NOT_STEP`] outside one.
    static STEP: std::cell::Cell<u8> = const { std::cell::Cell::new(NOT_STEP) };
}

/// While it lives, reads of title memory on this thread are a copy or
/// fill step's ([`step`]).
pub(crate) struct Step(());

impl Step {
    /// How the step's first read went ([`how`]).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn how(&self) -> u8 {
        STEP.with(|s| s.get())
    }
}

impl Drop for Step {
    fn drop(&mut self) {
        STEP.with(|s| s.set(NOT_STEP));
    }
}

/// Reads of title memory on this thread are a copy or fill step's until
/// what it returns is dropped.
pub(crate) fn step() -> Step {
    STEP.with(|s| s.set(how::NONE));
    Step(())
}

/// Notes how a read went, if it is a step's first.
pub(crate) fn step_read(how: u8) {
    STEP.with(|s| {
        if s.get() == how::NONE {
            s.set(how);
        }
    });
}

/// Diagnostics: copy and fill steps since the last line, by producer
/// (`crate::host::StepFrom`) and [`how`] their first read went, as
/// (steps, bytes).
#[cfg(feature = "diagnostics")]
static STEPS: [[[std::sync::atomic::AtomicU64; 2]; how::N]; crate::host::StepFrom::N] =
    [const { [const { [const { std::sync::atomic::AtomicU64::new(0) }; 2] }; how::N] }; crate::host::StepFrom::N];

/// Diagnostics: counts a step of `from` of `len` bytes that went `how`.
#[cfg(feature = "diagnostics")]
pub(crate) fn count_step(from: crate::host::StepFrom, how: u8, len: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    let row = &STEPS[from as usize][usize::from(how).min(how::N - 1)];
    row[0].fetch_add(1, Relaxed);
    row[1].fetch_add(len as u64, Relaxed);
}

/// Diagnostics: the steps' lines, one per producer that made steps, per
/// frame.
#[cfg(feature = "diagnostics")]
pub(crate) fn steps_line(frames: f64) {
    use std::sync::atomic::Ordering::Relaxed;
    for from in crate::host::StepFrom::ALL {
        let r: Vec<[f64; 2]> = STEPS[from as usize]
            .iter()
            .map(|r| [r[0].swap(0, Relaxed) as f64 / frames, r[1].swap(0, Relaxed) as f64 / 1e6 / frames])
            .collect();
        let (steps, mb) = r.iter().fold((0.0, 0.0), |(n, b), r| (n + r[0], b + r[1]));
        if steps == 0.0 {
            continue;
        }
        let kernel: f64 = [how::TITLE_DST, how::NOT_SHOWN, how::CHANGING, how::FAULTED]
            .iter()
            .map(|&h| r[usize::from(h)][0])
            .sum();
        let f = |h: u8| {
            let r = r[usize::from(h)];
            format!("{:.0} ({:.2} MB)", r[0], r[1])
        };
        tracing::debug!(
            "  copy and fill steps per frame, {}: {steps:.0} steps, {mb:.2} MB; in place by the runtime's views {}, \
             by the guards' rule {}, in a heap committed at its reservation {}; on the card {}; through the kernel {kernel:.0}: the destination title memory {}, \
             views not showing every byte {}, the runtime changing the mapping {}, the copy in place faulted {}; \
             no read {}",
            from.name(),
            f(how::VIEWS),
            f(how::GUARDS),
            f(how::HEAPS),
            f(how::CARD),
            f(how::TITLE_DST),
            f(how::NOT_SHOWN),
            f(how::CHANGING),
            f(how::FAULTED),
            f(how::NONE),
        );
    }
}

/// Copies `len` bytes of title memory at `src` to `dst` with the routine's
/// one instruction and nothing asked first: for a source the caller knows
/// committed (the fed heap's memory, `crate::heapfeed`, shown whole by the
/// runtime's views when its card buffer was made, and reserved for the
/// run), or for one that may be gone, where a failed read is the answer
/// (a piece's system copy in the streaming allocator's arena, read by the
/// rectangle expansion at submission: `crate::draw`). False if a page
/// faulted (the vectored handler's backstop; part of `dst` may be
/// written): the caller then reads through the kernel or gives up. `dst`
/// is mapped writable memory of ours of `len` bytes.
pub(crate) fn copy_known(src: *const u8, dst: *mut u8, len: usize) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        install();
        // SAFETY: `dst` is the caller's mapped writable memory of `len`
        // bytes; a fault reading the source goes to the failure return.
        unsafe { read_in_place(dst, src, len) == 0 }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (src, dst, len);
        false
    }
}

/// Copies `len` bytes of title memory at `src` to `dst` in place; false if
/// it did not (the source is not known readable, the runtime is changing
/// the range's mapping, or reads in place are off): the caller then reads
/// through the kernel. `dst` is mapped writable memory of ours of `len`
/// bytes.
///
/// A source that views the runtime mapped show whole is read in place,
/// whoever reads it. The guards' rule
/// ([`crate::watch::read_only_why`]) knows readable only what they made
/// read-only themselves; memory nothing guards would go to the kernel. A
/// view the runtime mapped and told of (`crate::titleviews::title_memory_view`) is
/// committed (`xmem` commits a reserved section's pages before it tells;
/// under Wine the section is committed whole) and read-write, or read-only
/// by the guards' hand; it stays so until the runtime changes the mapping,
/// which it does only under [`crate::watch::title_memory_remapping`] and
/// after taking the view out of the table
/// ([`crate::watch::title_memory_remapped`]). The read holds
/// [`crate::watch::title_memory_reading_now`] across the question and the
/// copy, so a view found there stays mapped until the bytes are read.
///
/// What it assumes, as the guards do: the title changes view memory's
/// mapping and protection only through the runtime. If not, the copy
/// faults, the vectored handler sends it to the failure return, and the
/// kernel reads the range (counted as "the copy faulted").
pub(crate) fn read(src: *const u8, dst: *mut u8, len: usize) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        install();
        // A heap the title committed at its reservation: no view of the
        // runtime's, so nothing there is remapped or guarded and neither is
        // asked.
        if crate::regions::in_committed_heap(src as usize, len) {
            // SAFETY: `dst` is the caller's mapped writable memory of `len`
            // bytes; the source is committed readable memory of the
            // title's for the run (a fault goes to the failure return).
            let done = crate::vmcalls::timed(
                || unsafe { read_in_place(dst, src, len) } == 0,
                |_| crate::vmcalls::Vm::ReadInPlace,
            );
            step_read(if done { how::HEAPS } else { how::FAULTED });
            return done;
        }
        // While the runtime cannot change what the range shows; if it is
        // changing it now, the kernel reads it (and waits for it there).
        let Some(_held) = crate::watch::title_memory_reading_now(src as usize, len) else {
            not_in_place(2, len);
            step_read(how::CHANGING);
            return false;
        };
        // A source that views the runtime mapped show whole, asked while
        // the mapping holds still: a step's or any other reader's.
        let shown = crate::titleviews::shown(src as usize, len);
        let taken = if shown {
            how::VIEWS
        } else {
            // Known readable (0 = read-only by us, 4 = committed non-absent title view
            // memory open for writing; guaranteed never a thread stack guard page).
            let why = crate::watch::read_only_why(src as usize, len);
            if why != 0 && why != 4 {
                not_in_place(2 + usize::from(why), len);
                step_read(how::NOT_SHOWN);
                return false;
            }
            how::GUARDS
        };
        // SAFETY: `dst` is the caller's mapped writable memory of `len`
        // bytes; the source's pages are committed title view memory (never a stack
        // guard page), stay mapped while `_held` is held, and any unexpected page
        // fault is caught by the VEH backstop.
        let done = crate::vmcalls::timed(
            || unsafe { read_in_place(dst, src, len) } == 0,
            |_| crate::vmcalls::Vm::ReadInPlace,
        );
        step_read(if done { taken } else { how::FAULTED });
        done
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (src, dst, len);
        false
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;

    // The AVX2 copy as it was before this release, its last 0-31 bytes
    // moved by `rep` moves: the timing's baseline.
    std::arch::global_asm!(
        ".section .text,\"xr\"",
        ".p2align 4",
        ".globl larp_read_in_place_avx2_rep_tail",
        ".def larp_read_in_place_avx2_rep_tail; .scl 2; .type 32; .endef",
        ".seh_proc larp_read_in_place_avx2_rep_tail",
        "larp_read_in_place_avx2_rep_tail:",
        "push rdi",
        ".seh_pushreg rdi",
        "push rsi",
        ".seh_pushreg rsi",
        ".seh_endprologue",
        "mov rdi, rcx",
        "mov rsi, rdx",
        "mov rcx, r8",
        "shr rcx, 7",
        "jz 3f",
        "4:",
        "vmovdqu ymm0, ymmword ptr [rsi]",
        "vmovdqu ymm1, ymmword ptr [rsi + 32]",
        "vmovdqu ymm2, ymmword ptr [rsi + 64]",
        "vmovdqu ymm3, ymmword ptr [rsi + 96]",
        "vmovdqu ymmword ptr [rdi], ymm0",
        "vmovdqu ymmword ptr [rdi + 32], ymm1",
        "vmovdqu ymmword ptr [rdi + 64], ymm2",
        "vmovdqu ymmword ptr [rdi + 96], ymm3",
        "add rsi, 128",
        "add rdi, 128",
        "dec rcx",
        "jnz 4b",
        "3:",
        "mov rcx, r8",
        "and rcx, 127",
        "shr rcx, 5",
        "jz 5f",
        "1:",
        "vmovdqu ymm0, ymmword ptr [rsi]",
        "vmovdqu ymmword ptr [rdi], ymm0",
        "add rsi, 32",
        "add rdi, 32",
        "dec rcx",
        "jnz 1b",
        "5:",
        "vzeroupper",
        "mov rcx, r8",
        "and rcx, 31",
        "shr rcx, 3",
        "rep movsq",
        "mov rcx, r8",
        "and rcx, 7",
        "rep movsb",
        "xor eax, eax",
        "pop rsi",
        "pop rdi",
        "ret",
        ".seh_endproc",
    );

    unsafe extern "C" {
        fn larp_read_in_place_avx2_rep_tail(dst: *mut u8, src: *const u8, len: usize) -> u32;
    }

    /// Bytes that differ at every offset.
    fn pattern(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i.wrapping_mul(131) ^ (i >> 8)) as u8).collect()
    }

    #[test]
    fn every_length_and_alignment_copies_exactly_its_bytes() {
        let src = pattern(4096);
        for len in (0..=300).chain([511, 512, 513, 1000, 1023, 1024, 1025, 2047, 4000]) {
            for skew in [0usize, 1, 3, 7, 15, 31] {
                if skew + len > src.len() {
                    continue;
                }
                let mut dst = vec![0xa5u8; len + 64];
                assert!(copy_known(src[skew..].as_ptr(), dst[32..].as_mut_ptr(), len));
                assert_eq!(&dst[32..32 + len], &src[skew..skew + len], "len {len} skew {skew}");
                // Nothing written before or after the destination.
                assert!(dst[..32].iter().all(|&b| b == 0xa5), "len {len} skew {skew}: written before");
                assert!(dst[32 + len..].iter().all(|&b| b == 0xa5), "len {len} skew {skew}: written after");
            }
        }
    }

    /// A page of readable memory followed by one that is not.
    struct Edge {
        base: *mut u8,
    }

    impl Edge {
        const PAGE: usize = 4096;

        fn new() -> Self {
            use windows_sys::Win32::System::Memory::{
                MEM_COMMIT, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualProtect,
            };
            // SAFETY: a fresh reservation of two pages of ours; the second is
            // then made unreadable.
            unsafe {
                let base = VirtualAlloc(std::ptr::null(), 2 * Self::PAGE, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE).cast::<u8>();
                assert!(!base.is_null());
                std::ptr::write_bytes(base, 0x5a, Self::PAGE);
                let mut old = 0;
                assert_ne!(VirtualProtect(base.add(Self::PAGE).cast(), Self::PAGE, PAGE_NOACCESS, &mut old), 0);
                Self { base }
            }
        }

        /// `back` bytes before the unreadable page.
        fn before_end(&self, back: usize) -> *const u8 {
            // SAFETY: within the first page of the reservation.
            unsafe { self.base.add(Self::PAGE - back) }
        }
    }

    impl Drop for Edge {
        fn drop(&mut self) {
            use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
            // SAFETY: the reservation made in `new`.
            unsafe { VirtualFree(self.base.cast(), 0, MEM_RELEASE) };
        }
    }

    #[test]
    fn a_range_running_into_an_unreadable_page_fails_in_every_routine() {
        let edge = Edge::new();
        let mut dst = vec![0u8; 8192];
        // Each routine (small, scalar or AVX2 by length) meets the
        // unreadable page at its first, middle or last move.
        for len in [1usize, 2, 3, 4, 7, 8, 15, 16, 31, 32, 33, 63, 64, 65, 127, 128, 129, 1000, 5000] {
            for inside in [0usize, 1, len / 2, len.saturating_sub(1)] {
                if inside >= len || inside > Edge::PAGE {
                    continue;
                }
                assert!(
                    !copy_known(edge.before_end(inside), dst.as_mut_ptr(), len),
                    "len {len} with {inside} readable bytes"
                );
            }
            // The same lengths ending at the page's end read whole.
            assert!(copy_known(edge.before_end(len.min(Edge::PAGE)), dst.as_mut_ptr(), len.min(Edge::PAGE)));
            assert!(dst[..len.min(Edge::PAGE)].iter().all(|&b| b == 0x5a), "len {len}");
        }
    }

    /// `cargo test --release -p larp-gpu --lib safecopy -- --ignored --nocapture`:
    /// nanoseconds a copy by length, the routines before this release
    /// (`rep` moves below 64 bytes, `rep` moves for the AVX2 copy's tail)
    /// against now.
    #[test]
    #[ignore = "a timing, not a check"]
    fn timing_of_small_and_tail_copies() {
        let src = pattern(4096);
        let mut dst = vec![0u8; 4096];
        let avx2 = std::arch::is_x86_feature_detected!("avx2");
        let before = |d: *mut u8, s: *const u8, n: usize| {
            // SAFETY: both buffers hold 4096 bytes; the handler is installed.
            unsafe {
                if avx2 && n >= 64 {
                    larp_read_in_place_avx2_rep_tail(d, s, n)
                } else {
                    larp_read_in_place(d, s, n)
                }
            }
        };
        install();
        for len in [8usize, 16, 24, 40, 48, 64, 72, 100, 200, 500, 1000, 1024] {
            let rounds = 2_000_000u32;
            let time = |f: &dyn Fn(*mut u8, *const u8, usize) -> u32, dst: &mut [u8]| {
                let started = std::time::Instant::now();
                for i in 0..rounds {
                    let skew = (i & 7) as usize;
                    std::hint::black_box(f(dst.as_mut_ptr(), src[skew..].as_ptr(), std::hint::black_box(len)));
                }
                started.elapsed().as_nanos() as f64 / f64::from(rounds)
            };
            // SAFETY: as above.
            let now = |d: *mut u8, s: *const u8, n: usize| unsafe { read_in_place(d, s, n) };
            let (a, b) = (time(&before, &mut dst), time(&now, &mut dst));
            println!("{len:5} bytes: before {a:6.2} ns, now {b:6.2} ns ({:+.0}%)", (b / a - 1.0) * 100.0);
        }
    }
}
