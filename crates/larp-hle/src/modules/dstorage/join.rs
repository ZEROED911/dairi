//! A bounded single-flight table for immutable file decodes. No destination
//! pointers, file ownership or scheduler status entries are stored here.
use super::{E_ABORT, E_FAIL, HRESULT, Served};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

const MAX_GROUPS: usize = 64;
const MAX_MEMBERS: usize = 16;
const MAX_BYTES: u64 = 64 << 20;
static BYTES: AtomicU64 = AtomicU64::new(0);
static PRESSED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Key {
    pub(super) generation: u64,
    pub(super) offset: u64,
    pub(super) source_size: u32,
    pub(super) destination_size: u32,
    pub(super) intermediate_size: u32,
    pub(super) options: u64,
}

pub(super) type Decoded = Result<(Arc<Vec<u8>>, Served), HRESULT>;

#[derive(Default)]
pub(super) struct Cancellation(AtomicU8);
impl Cancellation {
    pub(super) fn cancel(&self) { let _ = self.0.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire); }
    pub(super) fn cancelled(&self) -> bool { self.0.load(Ordering::Acquire) == 1 }
    pub(super) fn begin_write(&self) -> bool { self.0.compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire).is_ok() }
}
struct Flight {
    reserved: u64,
    members: AtomicUsize,
    producer: Option<larp_gpu::deadline::Producer>,
    result: Mutex<Option<Decoded>>,
    complete: Condvar,
}

impl Drop for Flight {
    fn drop(&mut self) { BYTES.fetch_sub(self.reserved, Ordering::Relaxed); }
}

pub(super) fn held() -> u64 { BYTES.load(Ordering::Relaxed) }
pub(super) fn pressure(pressed: bool) { PRESSED.store(pressed, Ordering::Relaxed); }

struct Member(Arc<Flight>);

pub(super) struct SharedBytes {
    bytes: Arc<Vec<u8>>,
    served: Served,
    _member: Member,
}
impl SharedBytes {
    pub(super) fn bytes(&self) -> &[u8] { &self.bytes }
    pub(super) fn served(&self) -> Served { self.served }
}
impl Drop for Member {
    fn drop(&mut self) { self.0.members.fetch_sub(1, Ordering::AcqRel); }
}

/// The leader also publishes an error if its decoder unwinds.
struct Publish(Arc<Flight>);
impl Publish {
    fn result(&self, result: Decoded) {
        *self.0.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
        self.0.complete.notify_all();
    }
}
impl Drop for Publish {
    fn drop(&mut self) {
        let mut result = self.0.result.lock().unwrap_or_else(|e| e.into_inner());
        if result.is_none() {
            *result = Some(Err(E_FAIL));
            self.0.complete.notify_all();
        }
    }
}

static FLIGHTS: OnceLock<Mutex<HashMap<Key, Weak<Flight>>>> = OnceLock::new();

#[cfg(test)]
pub(super) fn member_count(key: Key) -> usize {
    FLIGHTS.get().and_then(|table| {
        table.lock().unwrap().get(&key).and_then(Weak::upgrade)
    }).map_or(0, |flight| flight.members.load(Ordering::Acquire))
}

fn find(key: Key) -> Option<(Member, bool)> {
    let mut table = FLIGHTS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some(flight) = table.get(&key).and_then(Weak::upgrade) {
        flight.members.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n|
            (n < MAX_MEMBERS).then_some(n + 1)).ok()?;
        return Some((Member(flight), false));
    }
    if table.len() >= MAX_GROUPS { table.retain(|_, flight| flight.strong_count() != 0); }
    if table.len() >= MAX_GROUPS { return None; }
    let reserved = u64::from(key.source_size) + u64::from(key.destination_size) + u64::from(key.intermediate_size);
    let budget = if PRESSED.load(Ordering::Relaxed) { MAX_BYTES / 4 } else { MAX_BYTES };
    BYTES.fetch_update(Ordering::AcqRel, Ordering::Acquire, |used|
        (used.saturating_add(reserved) <= budget).then_some(used + reserved)).ok()?;
    let flight = Arc::new(Flight { reserved, members: AtomicUsize::new(1),
        producer: larp_gpu::deadline::Producer::registered(),
        result: Mutex::new(None), complete: Condvar::new() });
    table.insert(key, Arc::downgrade(&flight));
    Some((Member(flight), true))
}

/// Returns None when joining is disabled or the byte/member bound is reached.
/// The caller can then use its ordinary decode path without reserving shared
/// storage. A joined result retains its reservation through destination fanout.
pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("DAIRI_DSTORAGE_JOIN").as_deref() != Ok("0"))
}

pub(super) fn decode(
    key: Key, refresh: &mut impl FnMut(), cancelled: impl Fn() -> bool,
    decode: impl FnOnce(&mut dyn FnMut()) -> Decoded,
) -> Option<Result<SharedBytes, HRESULT>> {
    if !enabled() { return None; }
    let (member, first) = find(key)?;
    let flight = &member.0;
    let result = if first {
        let publish = Publish(flight.clone());
        // A cancelled leader still serves attached followers. It never writes
        // their destinations, and the caller owns each destination's status.
        let result = if cancelled() && flight.members.compare_exchange(1, MAX_MEMBERS + 1, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            Err(E_ABORT)
        } else {
            decode(refresh).and_then(|(bytes, served)| {
                if bytes.len() <= key.destination_size as usize { Ok((bytes, served)) } else { Err(E_FAIL) }
            })
        };
        publish.result(result.clone());
        result
    } else {
        let _loan = flight.producer.as_ref().and_then(|producer| producer.waiting());
        let mut result = flight.result.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if cancelled() { return Some(Err(E_ABORT)); }
            if let Some(result) = result.as_ref() { break result.clone(); }
            let (guard, _) = flight.complete.wait_timeout(result, Duration::from_millis(2)).unwrap_or_else(|e| e.into_inner());
            drop(guard);
            refresh();
            result = flight.result.lock().unwrap_or_else(|e| e.into_inner());
        }
    };
    if cancelled() {
        return Some(Err(E_ABORT));
    }
    Some(result.map(|(bytes, served)| SharedBytes { bytes, served, _member: member }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn immutable_file_concurrent_decode_has_one_leader_and_exact_result() {
        let key = Key { generation: 41, offset: 512, source_size: 128, destination_size: 4096, intermediate_size: 0, options: 1 };
        let calls = Arc::new(AtomicUsize::new(0));
        let ready = Arc::new(std::sync::Barrier::new(8));
        let (found, first) = find(key).unwrap(); assert!(first);
        let publish = Publish(found.0.clone());
        let result = Arc::new(vec![37u8; 4096]);
        calls.fetch_add(1, Ordering::Relaxed);
        std::thread::scope(|threads| {
            for _ in 0..8 {
                let calls = calls.clone(); let ready = ready.clone(); let result = result.clone();
                threads.spawn(move || {
                    ready.wait();
                    let decoded = decode(key, &mut || {}, || false, |_| { calls.fetch_add(1, Ordering::Relaxed); Ok((Arc::new(vec![0; 4096]), Served::Decoded)) }).unwrap().unwrap();
                    assert!(Arc::ptr_eq(&decoded.bytes, &result));
                    assert_eq!(decoded.bytes(), &[37; 4096]);
                });
            }
            while found.0.members.load(Ordering::Acquire) != 9 { std::thread::yield_now(); }
            publish.result(Ok((result.clone(), Served::Decoded)));
        });
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        // An independently cancelled follower leaves the successful group intact.
        let cancelled = decode(key, &mut || {}, || true, |_| panic!("cancelled follower must not decode")).unwrap();
        assert!(matches!(cancelled, Err(E_ABORT)));
        let retained = decode(key, &mut || {}, || false, |_| panic!("ready group must not decode")).unwrap().unwrap();
        drop(publish);
        drop(found);
        assert!(held() >= 4096);
        assert_eq!(retained.bytes(), &result[..]);
        println!("immutable decode: 9 destinations, one decode, 4096 exact bytes each");
    }
}
