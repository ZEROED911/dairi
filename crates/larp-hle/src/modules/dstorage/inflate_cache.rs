//! Short-lived working set for ordinary zlib requests. Changing the camera can
//! repeatedly request the same compressed blocks, even when the file data is
//! already in the OS cache. A miss is looked up in the persistent store
//! ([`super::store`]) before it is inflated, and an inflate is handed to it.
use super::{HRESULT, MEMORY_SOURCE, Request, ZLIB};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

const SHARDS: usize = 16;
const MIB: usize = 1 << 20;
const MAX_ENTRIES: usize = 4096;

/// Decoded bytes held across every shard, for the memory line.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Decoded bytes the cache holds now.
pub(crate) fn held() -> u64 {
    HELD.load(Relaxed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Source {
    File {
        generation: u64,
        offset: u64,
        bytes: u32,
    },
    Memory([u8; 32]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Key {
    source: Source,
    size: u32,
}

#[derive(Default)]
struct Shard {
    used: usize,
    order: VecDeque<Key>,
    data: HashMap<Key, (Arc<Vec<u8>>, bool)>,
}

impl Shard {
    fn get(&mut self, key: &Key) -> Option<Arc<Vec<u8>>> {
        let (value, used) = self.data.get_mut(key)?;
        *used = true;
        Some(value.clone())
    }

    // Second chance for frequently zoomed assets. A scan of unrelated world
    // data should evict cold entries first. One order entry per live key.
    fn insert(&mut self, key: Key, value: Arc<Vec<u8>>, budget: usize) {
        let cost = value.capacity();
        if cost > budget || self.data.contains_key(&key) {
            return;
        }
        if !self.evict_to(budget - cost) {
            return;
        }
        self.order.push_back(key);
        self.used += cost;
        HELD.fetch_add(cost as u64, Relaxed);
        self.data.insert(key, (value, false));
    }

    /// Evicts (second chance first) until at most `room` bytes are held and
    /// an entry is free; false where nothing is left to evict. The bytes held
    /// before less those after are what it gave back.
    fn evict_to(&mut self, room: usize) -> bool {
        while self.used > room || self.order.len() >= MAX_ENTRIES {
            let Some(old) = self.order.pop_front() else {
                return false;
            };
            if let Some((_, referenced)) = self.data.get_mut(&old)
                && std::mem::take(referenced)
            {
                self.order.push_back(old);
                continue;
            }
            if let Some((old, _)) = self.data.remove(&old) {
                self.used -= old.capacity();
                HELD.fetch_sub(old.capacity() as u64, Relaxed);
            }
        }
        true
    }

    /// Evicts down to `room` bytes, second chances ignored: memory pressure.
    fn shrink(&mut self, room: usize) {
        while self.used > room {
            let Some(old) = self.order.pop_front() else { return };
            if let Some((old, _)) = self.data.remove(&old) {
                self.used -= old.capacity();
                HELD.fetch_sub(old.capacity() as u64, Relaxed);
            }
        }
    }
}

/// The share of the budget held under memory pressure (`larp_gpu`'s
/// `pressure`): a quarter, so that the camera's repeated asks still hit.
const PRESSED_SHARE: usize = 4;

static PRESSED: AtomicBool = AtomicBool::new(false);

/// The budget now: all of it, or [`PRESSED_SHARE`] of it under pressure.
fn budget_now(budget: usize, pressed: bool) -> usize {
    if pressed { budget / PRESSED_SHARE } else { budget }
}

/// The pressure edge can race a cache miss in flight. Check this
/// under the shard lock too, so an old limit cannot undo a drain.
fn admission(requested: usize, normal: usize, pressed: bool, critical: bool) -> usize {
    if critical { 0 } else { requested.min(budget_now(normal, pressed)) }
}

fn current_room(requested: usize) -> usize {
    admission(requested, budget(), PRESSED.load(Relaxed), larp_gpu::memory_critical())
}

/// The memory pressure's giver: under pressure the working set shrinks to
/// a quarter of its budget, at once and on every insert after; the bytes
/// it gave back.
pub(crate) fn pressure(pressed: bool) -> u64 {
    PRESSED.store(pressed, Relaxed);
    let writer = super::store::pressure(pressed);
    if !pressed {
        return 0;
    }
    let before = held();
    let room = current_room(budget());
    for shard in shards() {
        shard.lock().unwrap_or_else(|e| e.into_inner()).shrink(room);
    }
    before.saturating_sub(held()).saturating_add(writer)
}

/// Adaptive decoded zlib working-set budget (MiB) scaled by physical RAM:
/// - `>= 64 GB` (`60+ GiB`): `1,536 MB`
/// - `32 GB` (`28+ GiB`):    `1,024 MB`
/// - `16 GB` (`14+ GiB`):    `512 MB`
/// - `< 14 GiB`:             `0 MB` (disabled to protect low-RAM hosts)
fn budget_mb(ram: Option<u64>) -> usize {
    match ram {
        Some(60..) => 1536,
        Some(28..) => 1024,
        Some(14..) => 512,
        _ => 0,
    }
}

fn resolve_budget_mb(override_raw: Option<&str>, ram_gib: Option<u64>) -> usize {
    override_raw
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or_else(|| budget_mb(ram_gib))
        .min(4096)
}

fn budget() -> usize {
    static BYTES: OnceLock<usize> = OnceLock::new();
    *BYTES.get_or_init(|| {
        let override_raw = std::env::var("DAIRI_DSTORAGE_CACHE_MB")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("LARP_DSTORAGE_CACHE_MB")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            })
            .or_else(|| {
                std::env::var("LARP_INFLATE_CACHE_MB")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });
        let ram = super::total_ram_gib();
        let mb = resolve_budget_mb(override_raw.as_deref(), ram);
        tracing::info!(mb, ram_gib = ram.unwrap_or(0), "dstorage: decoded zlib working set");
        mb * MIB / SHARDS
    })
}

fn shards() -> &'static [Mutex<Shard>; SHARDS] {
    static CACHE: OnceLock<[Mutex<Shard>; SHARDS]> = OnceLock::new();
    CACHE.get_or_init(|| std::array::from_fn(|_| Mutex::default()))
}

fn shard(key: &Key) -> &'static Mutex<Shard> {
    let shards = shards();
    let seed = match key.source {
        Source::File {
            generation, offset, ..
        } => offset ^ generation.wrapping_mul(0x9e3779b97f4a7c15),
        Source::Memory(bytes) => u64::from_le_bytes(bytes[..8].try_into().unwrap()),
    };
    &shards[(seed.wrapping_mul(0x9e3779b97f4a7c15) >> 60) as usize]
}

fn count(hit: bool, size: usize, memory: bool) {
    static REPORT: OnceLock<bool> = OnceLock::new();
    if !*REPORT.get_or_init(|| std::env::var("LARP_INFLATE_STATS").as_deref() == Ok("1")) {
        return;
    }
    static REQUESTS: AtomicU64 = AtomicU64::new(0);
    static MEMORY: AtomicU64 = AtomicU64::new(0);
    static HITS: AtomicU64 = AtomicU64::new(0);
    static BYTES: AtomicU64 = AtomicU64::new(0);
    if hit {
        HITS.fetch_add(1, Relaxed);
        BYTES.fetch_add(size as u64, Relaxed);
    }
    if memory {
        MEMORY.fetch_add(1, Relaxed);
    }
    let requests = REQUESTS.fetch_add(1, Relaxed) + 1;
    if requests % 1024 == 0 {
        tracing::info!(
            requests,
            memory = MEMORY.load(Relaxed),
            hits = HITS.load(Relaxed),
            reused_mb = BYTES.load(Relaxed) >> 20,
            "dstorage: zlib reuse"
        );
    }
}

/// File reads are stable for the life of the open, read-only, FILE_SHARE_READ
/// handle. A new open always receives a fresh generation, even at the same
/// path and object address. Memory sources can be overwritten between reads.
///
/// `store`: the persistent store's interest in the request, if it has one.
pub(super) fn serve(
    request: &Request,
    store: Option<&super::store::Wanted<'_>>,
    refresh_demand: &mut impl FnMut(),
) -> Option<Result<Arc<Vec<u8>>, HRESULT>> {
    serve_with_limit(request, current_room(budget()), store, refresh_demand)
}

fn serve_with_limit(
    request: &Request,
    limit: usize,
    store: Option<&super::store::Wanted<'_>>,
    refresh_demand: &mut impl FnMut(),
) -> Option<Result<Arc<Vec<u8>>, HRESULT>> {
    if request.options != ZLIB && request.options != (ZLIB | MEMORY_SOURCE) {
        return None;
    }
    let size = request.destination_size;
    if !(4096..=4 * 1024 * 1024).contains(&size)
        || size as usize > limit
        || request.source_size == 0
        || request.source.is_null()
    {
        return None;
    }
    let memory = request.options & MEMORY_SOURCE != 0;
    let source = if memory {
        // SAFETY: request validation and lifetime are the same as read_source.
        let bytes = unsafe {
            std::slice::from_raw_parts(request.source.cast::<u8>(), request.source_size as usize)
        };
        Source::Memory(*blake3::hash(bytes).as_bytes())
    } else {
        // SAFETY: file reference is held by this worker until completion.
        let file = unsafe { &*request.source.cast::<super::Instance<super::File>>() };
        Source::File {
            generation: file.state.generation,
            offset: request.offset,
            bytes: request.source_size,
        }
    };
    let key = Key { source, size };
    let bucket = shard(&key);
    let hit = bucket.lock().unwrap_or_else(|e| e.into_inner()).get(&key);
    count(hit.is_some(), size as usize, memory);
    if let Some(data) = hit {
        return Some(Ok(data));
    }
    // No lock held during I/O, decoding or copying to the title. Cache only
    // successful results, and never remember uninitialised destination tails.
    Some((|| {
        if let Some(stored) = store.and_then(super::store::Wanted::get) {
            refresh_demand();
            let copying = std::time::Instant::now();
            let decoded = Arc::new(stored.bytes().to_vec());
            if let Some(wanted) = store {
                wanted.copied(copying.elapsed());
                if super::store::check() {
                    let mut again = vec![0; size as usize];
                    let n = super::with_unpacked_source(request, 0, refresh_demand, |compressed| super::inflate(compressed, &mut again)).ok();
                    wanted.checked(request, &decoded, n.map(|n| &again[..n]));
                }
            }
            bucket
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, decoded.clone(), current_room(limit));
            return Ok(decoded);
        }
        let decoding = std::time::Instant::now();
        let mut data = vec![0; size as usize];
        let n = super::with_unpacked_source(request, 0, refresh_demand, |compressed| {
            super::inflate(compressed, &mut data).map_err(|hr| super::fail(request, hr, "zlib"))
        })?;
        data.truncate(n);
        let decoded = Arc::new(data);
        if let Some(wanted) = store {
            wanted.made(n, decoding.elapsed());
            if let Some(kept) = wanted.keep_shared(&decoded) {
                wanted.put(kept);
            }
        }

        bucket
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, decoded.clone(), current_room(limit));
        Ok(decoded)
    })())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(i: u64) -> Key {
        Key {
            source: Source::File {
                generation: i,
                offset: 0,
                bytes: 4,
            },
            size: 8,
        }
    }
    #[test]
    fn a_decode_started_before_pressure_cannot_refill_a_drained_shard() {
        assert_eq!(admission(128, 128, true, false), 32);
        assert_eq!(admission(128, 128, true, true), 0);
        assert_eq!(admission(32, 128, false, false), 32);
    }

    #[test]
    fn pressure_shrinks_a_shard_to_its_quarter_and_inserts_stay_under_it() {
        let mut cache = Shard::default();
        for i in 0..16 {
            cache.insert(key(i), Arc::new(vec![i as u8; 8]), 128);
        }
        assert_eq!(cache.used, 128);
        // Hot or not, pressure evicts down to the room it is given.
        assert!(cache.get(&key(15)).is_some());
        cache.shrink(budget_now(128, true));
        assert_eq!(cache.used, 32);
        assert_eq!(cache.data.len(), 4);
        assert_eq!(cache.order.len(), 4);
        // Inserts under pressure keep to the quarter.
        for i in 16..24 {
            cache.insert(key(i), Arc::new(vec![i as u8; 8]), budget_now(128, true));
        }
        assert!(cache.used <= 32);
        // Pressure over: the whole budget again.
        assert_eq!(budget_now(128, false), 128);
    }

    #[test]
    fn clock_keeps_hot_entries_and_active_copies_survive_eviction() {
        let mut cache = Shard::default();
        for i in 0..2 {
            cache.insert(key(i), Arc::new(vec![i as u8; 8]), 16);
        }
        let hold = cache.get(&key(0)).unwrap();
        cache.insert(key(2), Arc::new(vec![2; 8]), 16);
        assert!(cache.get(&key(1)).is_none());
        assert!(cache.get(&key(0)).is_some());
        for i in 3..9 {
            cache.insert(key(i), Arc::new(vec![i as u8; 8]), 16);
        }
        assert_eq!(hold.as_slice(), &[0; 8]);
        assert_eq!(cache.used, 16);
    }
    #[test]
    fn concurrent_misses_cannot_double_charge_or_override_a_value() {
        let mut cache = Shard::default();
        for _ in 0..4 {
            cache.insert(key(1), Arc::new(vec![3; 8]), 8);
        }
        assert_eq!((cache.used, cache.order.len()), (8, 1));
        assert!(cache.get(&key(2)).is_none());
        assert!(cache.get(&Key { size: 7, ..key(1) }).is_none());
        cache.insert(key(3), Arc::new(vec![0; 9]), 8);
        assert!(cache.get(&key(1)).is_some());
        assert_eq!(budget_mb(Some(8)), 0);
    }

    #[test]
    fn repeated_decode_matches_bytes_and_never_reuses_a_mutated_memory_source() {
        // Two equal-size compressed streams at the same address, shorter than
        // the destination. A cache hit must not change either written length.
        let mut src: [u8; 28] = [
            120, 156, 237, 193, 1, 13, 0, 0, 0, 194, 160, 108, 239, 95, 202, 30, 14, 40, 0, 0, 0,
            160, 115, 3, 255, 173, 16, 61,
        ];
        let mut req = Request {
            options: ZLIB | MEMORY_SOURCE,
            source: src.as_ptr().cast(),
            offset: 0,
            source_size: src.len() as u32,
            destination_size: 8192,
            intermediate_size: 0,
            destination: std::ptr::null_mut(),
            _page_offset: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        let readiness_checks = std::cell::Cell::new(0);
        let mut refresh_demand = || readiness_checks.set(readiness_checks.get() + 1);
        assert!(serve_with_limit(&req, 0, None, &mut refresh_demand).is_none());
        let first = serve_with_limit(&req, MIB, None, &mut refresh_demand).unwrap().unwrap();
        let again = serve_with_limit(&req, MIB, None, &mut refresh_demand).unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(first.as_slice(), &[0x41; 4096]);
        src.copy_from_slice(&[
            120, 156, 237, 193, 1, 13, 0, 0, 0, 194, 160, 110, 239, 31, 202, 30, 14, 40, 0, 0, 0,
            160, 115, 3, 15, 60, 32, 61,
        ]);
        req.source = src.as_ptr().cast();
        let changed = serve_with_limit(&req, MIB, None, &mut refresh_demand).unwrap().unwrap();
        assert_eq!(changed.as_slice(), &[0x42; 4096]);
        assert_eq!(readiness_checks.get(), 2);
        req.options |= super::super::BCPACK;
        assert!(serve_with_limit(&req, MIB, None, &mut refresh_demand).is_none());
    }

    #[test]
    fn source_ranges_and_output_limits_distinguish_entries() {
        let original = key(1);
        let mut other = original;
        if let Source::File { ref mut offset, .. } = other.source {
            *offset = 65536;
        }
        assert_ne!(original, other);
        if let Source::File {
            ref mut offset,
            ref mut bytes,
            ..
        } = other.source
        {
            *offset = 0;
            *bytes += 1;
        }
        assert_ne!(original, other);
        assert_ne!(original, key(2));
    }

    #[test]
    fn adaptive_budget_scales_across_16_32_64_gb_and_honors_override() {
        assert_eq!(budget_mb(None), 0);
        assert_eq!(budget_mb(Some(8)), 0);
        assert_eq!(budget_mb(Some(15)), 512);
        assert_eq!(budget_mb(Some(16)), 512);
        assert_eq!(budget_mb(Some(31)), 1024);
        assert_eq!(budget_mb(Some(32)), 1024);
        assert_eq!(budget_mb(Some(63)), 1536);
        assert_eq!(budget_mb(Some(64)), 1536);
        assert_eq!(budget_mb(Some(128)), 1536);

        assert_eq!(resolve_budget_mb(None, Some(32)), 1024);
        assert_eq!(resolve_budget_mb(Some("2048"), Some(16)), 2048);
        assert_eq!(resolve_budget_mb(Some("0"), Some(64)), 0);
        assert_eq!(resolve_budget_mb(Some("99999"), Some(32)), 4096);
        assert_eq!(resolve_budget_mb(Some("bad"), Some(32)), 1024);
    }
}
