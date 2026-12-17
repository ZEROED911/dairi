//! The buffers a DirectStorage worker keeps for the stages before the last
//! one: a compressed source read from its file, and the BCPack data a zlib
//! stage inflated.
//!
//! Each request made them anew (`vec![0; n]`): zeroed, then written over by
//! the read or the inflate, then freed. Past the allocator's small sizes a
//! freed block's pages go back to the system shortly after, so the next
//! request's buffer was fresh memory again: a page fault on each of its
//! pages, taken by twelve workers at once (the hitch watcher's long frames
//! found the `dstorage` workers the threads most held by paging, 17 threads
//! waiting for memory at one look). Each worker now keeps one buffer of
//! each kind up to [`KEPT_MOST`] and writes into it again; larger ones are
//! made per request as before. What a stage reads is what was written into
//! it this request: the bytes are the same.

use std::cell::RefCell;

/// The largest buffer a worker keeps, of each kind: twelve workers keep 96
/// MiB at most.
pub(super) const KEPT_MOST: usize = 4 << 20;

/// Which buffer.
#[derive(Clone, Copy)]
pub(super) enum Kind {
    /// The compressed source, read from its file.
    Source = 0,
    /// BCPack data inflated from a zlib stream.
    Packed = 1,
}

thread_local! {
    static KEPT: [RefCell<Vec<u8>>; 2] = const { [RefCell::new(Vec::new()), RefCell::new(Vec::new())] };
}

/// `f` of a buffer of `len` bytes of kind `kind`: this thread's own, grown
/// to the next power of two if it is shorter, when `len` is at most
/// [`KEPT_MOST`]; else one made for this call. Its bytes are whatever was
/// there: `f` writes what it reads. A call inside `f` for the same kind
/// gets a buffer of its own.
pub(super) fn with<R>(kind: Kind, len: usize, f: impl FnOnce(&mut [u8]) -> R) -> R {
    if len > KEPT_MOST {
        let mut made = vec![0; len];
        return f(&mut made);
    }
    let mut buffer = KEPT.with(|k| std::mem::take(&mut *k[kind as usize].borrow_mut()));
    if buffer.len() < len {
        buffer.resize(len.next_power_of_two().min(KEPT_MOST), 0);
    }
    let result = f(&mut buffer[..len]);
    // An active lane releases its spare as soon as commit is tight.
    if !larp_gpu::memory_critical() {
        KEPT.with(|k| *k[kind as usize].borrow_mut() = buffer);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{KEPT_MOST, Kind, with};

    #[test]
    fn a_worker_writes_into_the_same_buffer_again_up_to_the_limit() {
        let first = with(Kind::Source, 3000, |b| {
            b.fill(7);
            b.as_ptr() as usize
        });
        // Shorter or as long as the power of two it grew to: the same memory.
        assert_eq!(with(Kind::Source, 4096, |b| b.as_ptr() as usize), first);
        assert_eq!(with(Kind::Source, 10, |b| (b.as_ptr() as usize, b.len())), (first, 10));
        // The other kind is a buffer of its own.
        assert_ne!(with(Kind::Packed, 100, |b| b.as_ptr() as usize), first);
        // Longer: grown, then kept.
        let grown = with(Kind::Source, 5000, |b| b.as_ptr() as usize);
        assert_eq!(with(Kind::Source, 8192, |b| b.as_ptr() as usize), grown);
        // Past the limit: made for the call, the kept one left as it was.
        with(Kind::Source, KEPT_MOST + 1, |b| assert_eq!(b.len(), KEPT_MOST + 1));
        assert_eq!(with(Kind::Source, 8192, |b| b.as_ptr() as usize), grown);
        // Nested, same kind: a buffer of its own, not the one in use.
        with(Kind::Source, 64, |outer| {
            let at = outer.as_ptr() as usize;
            with(Kind::Source, 64, |inner| assert_ne!(inner.as_ptr() as usize, at));
        });
    }
}
