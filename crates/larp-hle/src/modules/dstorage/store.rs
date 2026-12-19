//! The decoded-result store: the bytes a BCPack or zlib request with a file
//! source decoded to, kept across runs so that the same request again is a
//! read of the store and a copy, with no inflate and no BCPack decode.
//!
//! zlib alone is stored from 2.6.0 on (`DAIRI_ZLIB_STORE=0` turns that
//! off): the 2.5.1 log's workers spent 429 s inflating zlib in an 18 minute
//! session and 1 s decoding BCPack, and the RAM working set
//! ([`super::inflate_cache`]) keeps only the last GB. A zlib request is
//! stored from [`ZLIB_SMALLEST`] up: below that a read of the store saves
//! little over the inflate. Every five seconds a line says the hits, the
//! misses and the worker time they saved (each kind's hits times what its
//! misses cost a byte in the same window, less what reading the hits took).
//!
//! An entry is keyed by what decides its bytes: the file as the title
//! opened it (its path, size and modification time), the source offset and
//! size, the size between the zlib and BCPack stages (with zlib), the
//! options' decoding bits and the destination size. A request from a
//! memory source is never served, and a decode that failed is never
//! stored.
//!
//! Two files in `dstorage` of the cache: `data.bin`, records appended one
//! after another (magic, path length, key, path, decoded bytes), and
//! `index.bin`, one fixed record per entry (key, where its data record
//! starts, its lengths, the decoded bytes' CRC-32, the record's own CRC-32),
//! written after the data record. Both start with the store's identity: a
//! magic and the BLAKE3 of the store's format, the BCPack decoder's source
//! and tables, and this module's sources; another identity empties both.
//! At the start the index is read whole: a record whose CRC fails or that
//! points past the data is ignored, a torn record at the end and data no
//! record names (a run killed while writing) are cut off. A hit reads the
//! record and checks its magic, key, path and CRC before it is served; one
//! that fails is dropped from the index and decoded again.
//!
//! Entries are written by one thread from a queue of at most 64 MiB of
//! decoded bytes; a result that does not fit is not stored (counted). The
//! data cap is LARP_DSTORAGE_CACHE_GB (20 by default). At capacity a
//! repeat miss may replace the least recently used idle record of its
//! exact size. Both files reuse the same slots without compaction.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fs::OpenOptions;
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::{Acquire, Relaxed, Release}};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};

use super::{BCPACK, MEMORY_SOURCE, Request, ZLIB};

/// `LARP_DSTORAGE_CACHE_CHECK=1`, diagnostics builds: a hit is decoded
/// as well and the two compared.
pub(crate) fn check() -> bool {
    static CHECK: OnceLock<bool> = OnceLock::new();
    cfg!(feature = "diagnostics")
        && *CHECK.get_or_init(|| std::env::var_os("LARP_DSTORAGE_CACHE_CHECK").is_some_and(|v| v == "1"))
}

const MAGIC: &[u8; 16] = b"larp dstorage\0\0\0";
/// The layout of the two files.
const FORMAT: u32 = 1;
/// Magic and identity.
const HEADER: u64 = 48;
const KEY: usize = 48;
/// Key, data offset, path length, decoded length, decoded CRC, own CRC.
const INDEX_RECORD: usize = KEY + 8 + 4 + 4 + 4 + 4;
const RECORD_MAGIC: u32 = u32::from_le_bytes(*b"LDSR");
/// Magic, path length, key.
const RECORD_HEAD: usize = 4 + 4 + KEY;
/// Decoded bytes waiting for the writer.
const QUEUE_BYTES: u64 = 64 << 20;

fn queue_limit(pressed: bool, critical: bool) -> u64 {
    if critical { 0 } else if pressed { 8 << 20 } else { QUEUE_BYTES }
}

fn queue_room() -> u64 {
    queue_limit(PRESSURE.load(Acquire), larp_gpu::memory_critical())
}
const DEFAULT_CAP_GB: u64 = 20;
/// The smallest zlib-only result the store keeps or serves.
const ZLIB_SMALLEST: u32 = 16 << 10;

/// Whether zlib-only requests are stored and served: on unless
/// `DAIRI_ZLIB_STORE=0`.
fn zlib_wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        !std::env::var("DAIRI_ZLIB_STORE").is_ok_and(|v| {
            let v = v.trim().trim_matches('"');
            v == "0" || v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("false")
        })
    })
}
/// Largest thread-local read/write scratch buffer retained between requests.
const SCRATCH_RETAIN_CAP: usize = 8 << 20;
/// Payloads up to this size are merged with their record header into one write.
const WRITE_MERGE_MAX: usize = 16 << 10;
/// Records read per chunk when loading `index.bin` at startup (~1 MiB; the
/// buffer is no larger than the index). 64 KiB chunks took a read call
/// for every 910 records: some 1,100 calls for a store of a million
/// entries before it could serve one.
const INDEX_CHUNK_RECORDS: usize = (1 << 20) / INDEX_RECORD;

/// The read calls that load an index of `records` records.
#[cfg(test)]
fn index_reads(records: usize) -> usize {
    records.div_ceil(INDEX_CHUNK_RECORDS)
}

const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_WRITE: u32 = 2;

/// Not opened yet, being read, serving, or failed to open (nothing served
/// or stored).
const OFF: u8 = 0;
const LOADING: u8 = 1;
const READY: u8 = 2;
const FAILED: u8 = 3;
static STATE: AtomicU8 = AtomicU8::new(OFF);
static EVICTIONS: AtomicU64 = AtomicU64::new(0);
static PRESSURE_RELEASED: AtomicU64 = AtomicU64::new(0);
static PRESSURE: AtomicBool = AtomicBool::new(false);
/// Bound RAM even if the index contains millions of tiny records.
const MAX_RECORDS: usize = 262_144;

fn replace_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("DAIRI_STORE_LRU")
        .or_else(|_| std::env::var("LARP_STORE_LRU")).as_deref() != Ok("0"))
}

pub(super) fn pressure(pressed: bool) -> u64 {
    PRESSURE.store(pressed, Release);
    let Some(store) = STORE.get().filter(|_| pressed) else { return 0 };
    let entries = std::mem::take(&mut *store.queue.lock().unwrap_or_else(|e| e.into_inner()));
    let released = entries.iter().map(|e| e.bytes.1).sum();
    PRESSURE_RELEASED.fetch_add(released, Relaxed);
    released
}

/// Cleared after a write error.
static WRITING: AtomicBool = AtomicBool::new(true);
static FULL: AtomicBool = AtomicBool::new(false);
static PENDING: AtomicU64 = AtomicU64::new(0);

/// Bytes queued for the store's writer and not yet written.
pub(crate) fn pending_bytes() -> u64 {
    PENDING.load(Relaxed)
}

// Counts since the last report (the last two are the store's size).
static HITS: AtomicU64 = AtomicU64::new(0);
static HIT_BYTES: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);
static BAD: AtomicU64 = AtomicU64::new(0);
static MEMORY: AtomicU64 = AtomicU64::new(0);
static UNREADY: AtomicU64 = AtomicU64::new(0);
static UNKNOWN_FILE: AtomicU64 = AtomicU64::new(0);
static STORED: AtomicU64 = AtomicU64::new(0);
static STORED_BYTES: AtomicU64 = AtomicU64::new(0);
static DUPLICATES: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static OVER_CAP: AtomicU64 = AtomicU64::new(0);
static CHECKED: AtomicU64 = AtomicU64::new(0);
static DIFFERENT: AtomicU64 = AtomicU64::new(0);
static ENTRIES: AtomicU64 = AtomicU64::new(0);
static DATA_END: AtomicU64 = AtomicU64::new(0);

/// The five-second line's counts, by kind (0 zlib alone, 1 with BCPack):
/// hits, their bytes, the ns reading them took; misses, the bytes their
/// decodes made and the ns that took. Taken by [`line`].
const HITS_AT: usize = 0;
const HIT_BYTES_AT: usize = 1;
const HIT_NS_AT: usize = 2;
const MISSES_AT: usize = 3;
const MADE_BYTES_AT: usize = 4;
const MADE_NS_AT: usize = 5;
static LINE: [[AtomicU64; 6]; 2] = [const { [const { AtomicU64::new(0) }; 6] }; 2];
/// What a miss costs a byte over the session, by kind (bytes, ns): the
/// rate a window with no misses of its own is reckoned at.
static MADE_SESSION: [[AtomicU64; 2]; 2] = [const { [const { AtomicU64::new(0) }; 2] }; 2];
/// Bytes the writer stored since the last line.
static LINE_STORED: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct KeyHasher(u64);

impl Hasher for KeyHasher {
    #[inline]
    fn finish(&self) -> u64 {
        let mut h = self.0;
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^= h >> 33;
        h
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
    }
}

struct Slot {
    loc: Arc<Loc>,
    index_at: u64,
    age: u64,
}

#[derive(Default)]
struct IndexMap {
    slots: HashMap<Key, Slot, BuildHasherDefault<KeyHasher>>,
    ages: BTreeSet<(u64, u64, Key)>,
    serial: u64,
}

impl IndexMap {
    fn insert(&mut self, key: Key, loc: Loc, index_at: u64) {
        self.serial += 1;
        let slot = Slot { loc: Arc::new(loc), index_at, age: self.serial };
        if let Some(old) = self.slots.insert(key, slot) {
            self.ages.remove(&(old.loc.record_len(), old.age, key));
        }
        self.ages.insert((loc.record_len(), self.serial, key));
    }

    fn pin(&mut self, key: Key) -> Option<Arc<Loc>> {
        let slot = self.slots.get_mut(&key)?;
        self.ages.remove(&(slot.loc.record_len(), slot.age, key));
        self.serial += 1;
        slot.age = self.serial;
        self.ages.insert((slot.loc.record_len(), slot.age, key));
        Some(slot.loc.clone())
    }

    fn remove(&mut self, key: Key) -> Option<Slot> {
        let slot = self.slots.remove(&key)?;
        self.ages.remove(&(slot.loc.record_len(), slot.age, key));
        Some(slot)
    }

    /// Unpublish the idle slot under the index lock before overwriting.
    /// A reader owns a pin until it has a private copy and has checked it.
    /// Neither party holds a lock across file calls.
    fn recycle(&mut self, len: u64) -> Option<Slot> {
        let (_, _, key) = self.ages.range((len, 0, Key([0; KEY]))..)
            .take_while(|(bytes, _, _)| *bytes == len)
            .find(|(_, _, key)| Arc::strong_count(&self.slots[key].loc) == 1)
            .copied()?;
        self.remove(key)
    }
}

struct Store {
    data: PathBuf,
    cap: u64,
    /// By the exact 48-byte request key: where the entry's data record is.
    index: RwLock<IndexMap>,
    queue: Mutex<VecDeque<Entry>>,
    wake: Condvar,
}

impl Store {
    fn new(dir: &Path, cap: u64) -> Self {
        Self {
            data: dir.join("data.bin"),
            cap,
            index: RwLock::new(IndexMap::default()),
            queue: Mutex::new(VecDeque::new()),
            wake: Condvar::new(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Loc {
    offset: u64,
    path_len: u32,
    len: u32,
    crc: u32,
}

impl Loc {
    fn record_len(&self) -> u64 {
        (RECORD_HEAD + self.path_len as usize + self.len as usize) as u64
    }
}

struct Entry {
    key: Key,
    path: Box<str>,
    bytes: Kept,
}

static STORE: OnceLock<Store> = OnceLock::new();

fn parse_cap_bytes(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_CAP_GB)
        .saturating_mul(1 << 30)
}

/// Keeps decoded results in `dir` (a folder of the cache) across runs. The
/// store is read on a thread of its own; until it is, nothing is served.
pub(crate) fn open(dir: PathBuf) {
    let cap = parse_cap_bytes(std::env::var("LARP_DSTORAGE_CACHE_GB").ok().as_deref());
    let store = Store::new(&dir, cap);
    if STORE.set(store).is_err() {
        return;
    }
    STATE.store(LOADING, Release);
    let started = std::thread::Builder::new()
        .name("dstorage store".into())
        .spawn(move || {
            crate::modules::placement::configure_writer_thread();
            let Some(store) = STORE.get() else { return };
            match load(store, &dir) {
                Ok(files) => {
                    STATE.store(READY, Release);
                    write(store, files);
                }
                Err(error) => {
                    STATE.store(FAILED, Release);
                    tracing::warn!(dir = %dir.display(), %error, "dstorage store: cannot be opened; nothing is stored or served");
                }
            }
        });
    if started.is_err() {
        STATE.store(FAILED, Release);
    }
}

/// The store's identity: its format and the decoder (its source and
/// tables), which fix an entry's bytes. A change to what a key means or
/// to the stages before the decoder (`super::unpacked_source`) raises
/// [`FORMAT`].
fn identity() -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(&FORMAT.to_le_bytes());
    for part in larp_formats::bcpack::IDENTITY {
        hash.update(&(part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    hash.update(&[
        u8::from(larp_formats::bcpack::old_bc7_reading()),
        u8::from(larp_formats::bcpack::fast_enabled()),
    ]);
    *hash.finalize().as_bytes()
}

/// The open data and index files and where each ends.
struct Files {
    data: std::fs::File,
    index: std::fs::File,
    data_end: u64,
    index_end: u64,
}

fn read_all_at(file: &std::fs::File, mut out: &mut [u8], mut at: u64) -> std::io::Result<()> {
    while !out.is_empty() {
        match file.seek_read(out, at)? {
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            n => {
                out = &mut out[n..];
                at += n as u64;
            }
        }
    }
    Ok(())
}

fn write_all_at(file: &std::fs::File, mut bytes: &[u8], mut at: u64) -> std::io::Result<()> {
    while !bytes.is_empty() {
        match file.seek_write(bytes, at)? {
            0 => return Err(std::io::ErrorKind::WriteZero.into()),
            n => {
                bytes = &bytes[n..];
                at += n as u64;
            }
        }
    }
    Ok(())
}

/// Opens the two files (emptied if another identity made them) and reads
/// the index.
fn load(store: &Store, dir: &Path) -> std::io::Result<Files> {
    let open = |name: &str| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            // A second process does not write the same store.
            .share_mode(FILE_SHARE_READ)
            .open(dir.join(name))
    };
    let (data, index) = (open("data.bin")?, open("index.bin")?);
    let mut header = [0u8; HEADER as usize];
    header[..16].copy_from_slice(MAGIC);
    header[16..].copy_from_slice(&identity());
    let ours = |file: &std::fs::File| {
        let mut found = [0u8; HEADER as usize];
        read_all_at(file, &mut found, 0).is_ok() && found == header
    };
    if !(ours(&data) && ours(&index)) {
        let had = data.metadata()?.len();
        data.set_len(0)?;
        index.set_len(0)?;
        write_all_at(&data, &header, 0)?;
        write_all_at(&index, &header, 0)?;
        tracing::info!(
            dir = %dir.display(),
            emptied_mb = had >> 20,
            "dstorage store: new (another decoder, format or none before)"
        );
        return Ok(Files {
            data,
            index,
            data_end: HEADER,
            index_end: HEADER,
        });
    }
    let data_len = data.metadata()?.len();
    let index_len = index.metadata()?.len();
    let whole = ((index_len - HEADER) as usize / INDEX_RECORD).min(MAX_RECORDS);
    let mut map = IndexMap::default();
    map.slots.reserve(whole);
    let (mut data_end, mut bad) = (HEADER, 0u64);
    let mut chunk = vec![0u8; INDEX_CHUNK_RECORDS.min(whole.max(1)) * INDEX_RECORD];
    let mut remaining = whole;
    let mut at = HEADER;
    while remaining > 0 {
        let take = remaining.min(INDEX_CHUNK_RECORDS);
        let bytes = take * INDEX_RECORD;
        read_all_at(&index, &mut chunk[..bytes], at)?;
        for (i, record) in chunk[..bytes].chunks_exact(INDEX_RECORD).enumerate() {
            let word = |off: usize| u32::from_le_bytes(record[off..off + 4].try_into().unwrap_or_default());
            let own = word(INDEX_RECORD - 4);
            let loc = Loc {
                offset: u64::from_le_bytes(record[KEY..KEY + 8].try_into().unwrap_or_default()),
                path_len: word(KEY + 8),
                len: word(KEY + 12),
                crc: word(KEY + 16),
            };
            if zlib_rs::crc32::crc32(0, &record[..INDEX_RECORD - 4]) != own
                || loc.offset < data_end
                || loc.offset.saturating_add(loc.record_len()) > data_len.min(store.cap.max(HEADER))
            {
                bad += 1;
                continue;
            }
            let key = Key(record[..KEY].try_into().unwrap_or([0; KEY]));
            // A later record of a key (one stored again after a bad read) wins.
            map.insert(key, loc, at + (i * INDEX_RECORD) as u64);
            data_end = data_end.max(loc.offset + loc.record_len());
        }
        remaining -= take;
        at += bytes as u64;
    }
    let index_end = HEADER + (whole * INDEX_RECORD) as u64;
    if index_len > index_end {
        index.set_len(index_end)?;
    }
    if data_len > data_end {
        data.set_len(data_end)?;
    }
    ENTRIES.store(map.slots.len() as u64, Relaxed);
    DATA_END.store(data_end, Relaxed);
    tracing::info!(
        dir = %dir.display(),
        entries = map.slots.len(),
        mb = data_end >> 20,
        cap_gb = store.cap >> 30,
        bad_records = bad,
        torn_index_bytes = index_len - index_end,
        unindexed_data_bytes = data_len - data_end,
        "dstorage store: read"
    );
    *store.index.write().unwrap_or_else(|e| e.into_inner()) = map;
    Ok(Files {
        data,
        index,
        data_end,
        index_end,
    })
}

enum WriteOutcome {
    Stored,
    Duplicate,
    OverCap,
    Oversized,
}

/// Appends one entry to `files` and publishes it into `store.index`, reusing
/// `write_buf` across calls to avoid per-entry heap allocations and extra
/// `seek_write` syscalls.
fn append_entry(
    store: &Store,
    files: &mut Files,
    entry: &Entry,
    write_buf: &mut Vec<u8>,
) -> std::io::Result<WriteOutcome> {
    if store.index.read().unwrap_or_else(|e| e.into_inner()).slots.contains_key(&entry.key) {
        return Ok(WriteOutcome::Duplicate);
    }
    let bytes = &entry.bytes.0;
    let (Ok(path_len), Ok(len)) = (u32::try_from(entry.path.len()), u32::try_from(bytes.len())) else {
        return Ok(WriteOutcome::Oversized);
    };
    let mut loc = Loc {
        offset: files.data_end,
        path_len,
        len,
        crc: zlib_rs::crc32::crc32(0, bytes),
    };
    let mut index_at = files.index_end;
    let replacing = files.data_end.saturating_add(loc.record_len()) > store.cap
        || files.index_end >= HEADER + (MAX_RECORDS * INDEX_RECORD) as u64;
    if replacing {
        FULL.store(true, Relaxed);
        if !replace_enabled() {
            return Ok(WriteOutcome::OverCap);
        }
        let Some(old) = store.index.write().unwrap_or_else(|e| e.into_inner()).recycle(loc.record_len()) else {
            return Ok(WriteOutcome::OverCap);
        };
        loc.offset = old.loc.offset;
        index_at = old.index_at;
    }
    let head_len = RECORD_HEAD + entry.path.len();
    let merge = bytes.len() <= WRITE_MERGE_MAX;
    write_buf.clear();
    write_buf.reserve(if merge { head_len + bytes.len() } else { head_len });
    write_buf.extend_from_slice(&RECORD_MAGIC.to_le_bytes());
    write_buf.extend_from_slice(&loc.path_len.to_le_bytes());
    write_buf.extend_from_slice(&entry.key.0);
    write_buf.extend_from_slice(entry.path.as_bytes());
    if merge {
        write_buf.extend_from_slice(bytes);
    }
    let mut record = [0u8; INDEX_RECORD];
    record[..KEY].copy_from_slice(&entry.key.0);
    record[KEY..KEY + 8].copy_from_slice(&loc.offset.to_le_bytes());
    record[KEY + 8..KEY + 12].copy_from_slice(&loc.path_len.to_le_bytes());
    record[KEY + 12..KEY + 16].copy_from_slice(&loc.len.to_le_bytes());
    record[KEY + 16..KEY + 20].copy_from_slice(&loc.crc.to_le_bytes());
    let own = zlib_rs::crc32::crc32(0, &record[..INDEX_RECORD - 4]);
    record[INDEX_RECORD - 4..].copy_from_slice(&own.to_le_bytes());

    if merge {
        write_all_at(&files.data, write_buf, loc.offset)?;
    } else {
        write_all_at(&files.data, write_buf, loc.offset)?;
        write_all_at(&files.data, bytes, loc.offset + head_len as u64)?;
    }
    write_all_at(&files.index, &record, index_at)?;
    if write_buf.capacity() > SCRATCH_RETAIN_CAP {
        *write_buf = Vec::new();
    }
    if replacing {
        EVICTIONS.fetch_add(1, Relaxed);
    } else {
        files.data_end += loc.record_len();
        files.index_end += INDEX_RECORD as u64;
    }
    let entries = {
        let mut index = store.index.write().unwrap_or_else(|e| e.into_inner());
        index.insert(entry.key, loc, index_at);
        index.slots.len()
    };
    STORED.fetch_add(1, Relaxed);
    STORED_BYTES.fetch_add(u64::from(loc.len), Relaxed);
    LINE_STORED.fetch_add(u64::from(loc.len), Relaxed);
    ENTRIES.store(entries as u64, Relaxed);
    DATA_END.store(files.data_end, Relaxed);
    Ok(WriteOutcome::Stored)
}

/// The writer: appends each queued entry not already stored, data record
/// first, then its index record, then makes it visible. Stops cleanly after
/// any write error so late-enqueued entries do not overwrite or spam logs.
fn write(store: &Store, mut files: Files) {
    let mut write_buf = Vec::new();
    loop {
        let entry = {
            let mut queue = store.queue.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if !WRITING.load(Acquire) {
                    queue.clear();
                    return;
                }
                match queue.pop_front() {
                    Some(entry) => break entry,
                    None => queue = store.wake.wait(queue).unwrap_or_else(|e| e.into_inner()),
                }
            }
        };
        match append_entry(store, &mut files, &entry, &mut write_buf) {
            Ok(WriteOutcome::Stored) => {}
            Ok(WriteOutcome::Duplicate) => {
                DUPLICATES.fetch_add(1, Relaxed);
            }
            Ok(WriteOutcome::OverCap) => {
                OVER_CAP.fetch_add(1, Relaxed);
            }
            Ok(WriteOutcome::Oversized) => {
                DROPPED.fetch_add(1, Relaxed);
            }
            Err(error) => {
                tracing::warn!(%error, "dstorage store: a write failed; nothing more is stored in this run");
                let mut queue = store.queue.lock().unwrap_or_else(|e| e.into_inner());
                WRITING.store(false, Release);
                queue.clear();
                return;
            }
        }
    }
}

/// A file the title opened, as the store tells it apart: its path as the
/// title gave it (lower case), its size and its modification time.
pub(crate) struct FileId {
    path: Box<str>,
    path_hash: u64,
    size: u64,
    time: u64,
}

impl FileId {
    pub(crate) fn of(path: &str, file: &std::fs::File) -> Option<FileId> {
        let meta = file.metadata().ok()?;
        let path: Box<str> = path.to_lowercase().into();
        Some(FileId {
            path_hash: fnv(path.as_bytes()),
            path,
            size: meta.file_size(),
            time: meta.last_write_time(),
        })
    }
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

/// What decides a request's decoded bytes.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Key([u8; KEY]);

impl Hash for Key {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        for chunk in self.0.chunks_exact(8) {
            state.write_u64(u64::from_le_bytes(chunk.try_into().unwrap_or_default()));
        }
    }
}

impl Key {
    fn of(file: &FileId, request: &Request) -> Key {
        let mut key = [0u8; KEY];
        let decoding = request.options & (ZLIB | BCPACK);
        let intermediate = if decoding & ZLIB != 0 { request.intermediate_size } else { 0 };
        let words = [file.path_hash, file.size, file.time, request.offset];
        for (i, w) in words.iter().enumerate() {
            key[i * 8..i * 8 + 8].copy_from_slice(&w.to_le_bytes());
        }
        let small = [request.source_size, intermediate, request.destination_size, decoding as u32];
        for (i, w) in small.iter().enumerate() {
            key[32 + i * 4..36 + i * 4].copy_from_slice(&w.to_le_bytes());
        }
        Key(key)
    }
}

/// A request the store could serve or keep.
pub(crate) struct Wanted<'a> {
    key: Key,
    file: &'a FileId,
}

/// The store's interest in a request: a BCPack request (with or without
/// zlib), or a zlib one of [`ZLIB_SMALLEST`] or more while
/// [`zlib_wanted`], from a file the store can tell apart, while the store
/// is open.
pub(crate) fn wanted<'a>(request: &Request, file: Option<&'a FileId>) -> Option<Wanted<'a>> {
    if !kept_kind(request.options, request.destination_size, zlib_wanted()) {
        return None;
    }
    match STATE.load(Acquire) {
        LOADING | READY => {}
        _ => return None,
    }
    if request.options & MEMORY_SOURCE != 0 {
        MEMORY.fetch_add(1, Relaxed);
        return None;
    }
    let Some(file) = file else {
        UNKNOWN_FILE.fetch_add(1, Relaxed);
        return None;
    };
    Some(Wanted {
        key: Key::of(file, request),
        file,
    })
}

/// Whether a request of `options` and `destination_size` is of a kind the
/// store keeps.
fn kept_kind(options: u64, destination_size: u32, zlib: bool) -> bool {
    if options & BCPACK != 0 {
        return true;
    }
    zlib && options & ZLIB != 0 && destination_size >= ZLIB_SMALLEST
}

/// The line's kind of a key: 0 zlib alone, 1 with BCPack.
fn kind_of(key: &Key) -> usize {
    let decoding = u32::from_le_bytes(key.0[44..48].try_into().unwrap_or_default());
    usize::from(u64::from(decoding) & BCPACK != 0)
}

/// The worker time a window's hits saved, in ns: their bytes at what a
/// byte of a miss cost (`made`: bytes, ns; the session's when the window
/// had none), less what reading them took.
fn saved_ns(hit_bytes: u64, hit_ns: u64, made: (u64, u64), session: (u64, u64)) -> u64 {
    let (bytes, ns) = if made.0 > 0 { made } else { session };
    if bytes == 0 {
        return 0;
    }
    let would = (u128::from(hit_bytes) * u128::from(ns) / u128::from(bytes)) as u64;
    would.saturating_sub(hit_ns)
}

/// The store's five-second line, in every build (`larp_gpu::on_every_report`);
/// none while nothing was looked up. Cost: a few atomic swaps.
pub(crate) fn line() {
    let take = |kind: usize, at: usize| LINE[kind][at].swap(0, Relaxed);
    let mut hits = [0u64; 2];
    let (mut misses, mut served, mut saved) = (0u64, 0u64, 0u64);
    for kind in 0..2 {
        hits[kind] = take(kind, HITS_AT);
        let hit_bytes = take(kind, HIT_BYTES_AT);
        let hit_ns = take(kind, HIT_NS_AT);
        misses += take(kind, MISSES_AT);
        let made = (take(kind, MADE_BYTES_AT), take(kind, MADE_NS_AT));
        let session = (MADE_SESSION[kind][0].load(Relaxed), MADE_SESSION[kind][1].load(Relaxed));
        served += hit_bytes;
        saved += saved_ns(hit_bytes, hit_ns, made, session);
    }
    let stored = LINE_STORED.swap(0, Relaxed);
    let looked = hits[0] + hits[1] + misses;
    if looked == 0 && stored == 0 {
        return;
    }
    larp_gpu::note_dstorage_store(hits[0] + hits[1], saved);
    tracing::info!(
        hits = hits[0] + hits[1],
        zlib_hits = hits[0],
        bcpack_hits = hits[1],
        misses,
        hit_pct = format_args!("{:.0}", (hits[0] + hits[1]) as f64 * 100.0 / looked.max(1) as f64),
        served_mb = served >> 20,
        worker_ms_saved = saved / 1_000_000,
        stored_mb = stored >> 20,
        entries = ENTRIES.load(Relaxed),
        store_gb = format_args!("{:.1}", DATA_END.load(Relaxed) as f64 / f64::from(1u32 << 30)),
        full = FULL.load(Relaxed),
        evictions = EVICTIONS.load(Relaxed),
        pressure_released_mb = PRESSURE_RELEASED.load(Relaxed) >> 20,
        zlib = zlib_wanted(),
        "dstorage store: the last 5 s (results read from the disk store instead of decoded; worker_ms_saved \
         is the hits' bytes at what a byte of a miss cost less reading and copying the hits; \
         DAIRI_ZLIB_STORE=0 keeps zlib out)"
    );
}

/// Per-thread reader handle and reusable scratch buffer for cache hits.
struct Reader {
    open: Option<(PathBuf, std::fs::File)>,
    scratch: Vec<u8>,
}

impl Reader {
    const fn new() -> Self {
        Self {
            open: None,
            scratch: Vec::new(),
        }
    }

    fn file_for(&mut self, path: &Path) -> Option<&std::fs::File> {
        let matches = self.open.as_ref().is_some_and(|(p, _)| p == path);
        if !matches {
            self.open = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .open(path)
                .ok()
                .map(|file| (path.to_path_buf(), file));
        }
        self.open.as_ref().map(|(_, file)| file)
    }

    fn return_scratch(&mut self, buf: Vec<u8>) {
        if PRESSURE.load(Acquire) {
            self.scratch = Vec::new();
        } else if buf.capacity() <= SCRATCH_RETAIN_CAP && buf.capacity() > self.scratch.capacity() {
            self.scratch = buf;
        }
    }
}

thread_local! {
    static READER: RefCell<Reader> = const { RefCell::new(Reader::new()) };
}

/// A stored result read back: the thread-local scratch buffer returned on
/// drop, and the slice of decoded bytes inside it.
pub(crate) struct Stored {
    record: Vec<u8>,
    start: usize,
    end: usize,
}

impl Stored {
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.record[self.start..self.end]
    }
}

impl Drop for Stored {
    fn drop(&mut self) {
        let buf = std::mem::take(&mut self.record);
        if buf.capacity() <= SCRATCH_RETAIN_CAP && !buf.is_empty() {
            let _ = READER.try_with(|cell| {
                if let Ok(mut reader) = cell.try_borrow_mut() {
                    reader.return_scratch(buf);
                }
            });
        }
    }
}

/// Why a stored result was not served: this thread has no handle on the
/// data file, or the record did not check (dropped from the index).
enum Unread {
    NoReader,
    Bad,
}

/// Decoded bytes held for the writer; their room in its queue is given
/// back when they are dropped.
pub(crate) struct Kept(Arc<Vec<u8>>, u64);

impl Drop for Kept {
    fn drop(&mut self) {
        PENDING.fetch_sub(self.1, Relaxed);
    }
}

/// One traversal must not rewrite the entire store. This bounded
/// fingerprint filter affects admission only, never byte validation.
fn repeated_miss(key: Key) -> bool {
    static SEEN: [AtomicU64; 65536] = [const { AtomicU64::new(0) }; 65536];
    let mut h = KeyHasher::default();
    key.hash(&mut h);
    let value = h.finish().max(1);
    SEEN[value as u16 as usize].swap(value, Relaxed) == value
}

impl Wanted<'_> {
    /// The stored result, checked, if there is one.
    pub(crate) fn get(&self) -> Option<Stored> {
        if STATE.load(Acquire) != READY {
            UNREADY.fetch_add(1, Relaxed);
            return None;
        }
        let store = STORE.get()?;
        let started = std::time::Instant::now();
        let stored = self.get_from(store);
        let kind = kind_of(&self.key);
        match &stored {
            Some(stored) => {
                LINE[kind][HITS_AT].fetch_add(1, Relaxed);
                LINE[kind][HIT_BYTES_AT].fetch_add(stored.bytes().len() as u64, Relaxed);
                LINE[kind][HIT_NS_AT].fetch_add(started.elapsed().as_nanos() as u64, Relaxed);
            }
            None => {
                LINE[kind][MISSES_AT].fetch_add(1, Relaxed);
            }
        }
        stored
    }

    /// A hit's bytes took `took` to copy to the title: part of what the
    /// hit cost, beside reading it.
    pub(crate) fn copied(&self, took: std::time::Duration) {
        LINE[kind_of(&self.key)][HIT_NS_AT].fetch_add(took.as_nanos() as u64, Relaxed);
    }

    /// A miss decoded `bytes` in `took` (reading the source included): what
    /// the line reckons a hit of this kind saves.
    pub(crate) fn made(&self, bytes: usize, took: std::time::Duration) {
        let kind = kind_of(&self.key);
        let ns = took.as_nanos() as u64;
        LINE[kind][MADE_BYTES_AT].fetch_add(bytes as u64, Relaxed);
        LINE[kind][MADE_NS_AT].fetch_add(ns, Relaxed);
        MADE_SESSION[kind][0].fetch_add(bytes as u64, Relaxed);
        MADE_SESSION[kind][1].fetch_add(ns, Relaxed);
    }

    fn get_from(&self, store: &Store) -> Option<Stored> {
        let Some(loc) = store.index.write().unwrap_or_else(|e| e.into_inner()).pin(self.key) else {
            MISSES.fetch_add(1, Relaxed);
            return None;
        };
        match self.read(store, *loc) {
            Ok(stored) => {
                HITS.fetch_add(1, Relaxed);
                HIT_BYTES.fetch_add(u64::from(loc.len), Relaxed);
                Some(stored)
            }
            Err(Unread::NoReader) => {
                UNREADY.fetch_add(1, Relaxed);
                None
            }
            Err(Unread::Bad) => {
                BAD.fetch_add(1, Relaxed);
                let mut index = store.index.write().unwrap_or_else(|e| e.into_inner());
                if index.slots.get(&self.key).is_some_and(|s| Arc::ptr_eq(&s.loc, &loc)) {
                    index.remove(self.key);
                }
                None
            }
        }
    }

    /// Reads and checks the record at `loc`, through this thread's own
    /// handle on the data file and reusable scratch buffer.
    fn read(&self, store: &Store, loc: Loc) -> Result<Stored, Unread> {
        let need = loc.record_len() as usize;
        let (mut record, read) = READER.with(|cell| {
            let mut reader = cell.borrow_mut();
            let mut record = std::mem::take(&mut reader.scratch);
            let Some(file) = reader.file_for(&store.data) else {
                reader.return_scratch(record);
                return (Vec::new(), None);
            };
            if record.len() < need {
                record.resize(need, 0);
            }
            let ok = read_all_at(file, &mut record[..need], loc.offset).is_ok();
            (record, Some(ok))
        });
        let Some(read) = read else {
            return Err(Unread::NoReader);
        };
        let start = RECORD_HEAD + loc.path_len as usize;
        let slice = &record[..need];
        let ok = read
            && slice[..4] == RECORD_MAGIC.to_le_bytes()
            && slice[4..8] == loc.path_len.to_le_bytes()
            && slice[8..RECORD_HEAD] == self.key.0
            && slice[RECORD_HEAD..start] == *self.file.path.as_bytes()
            && zlib_rs::crc32::crc32(0, &slice[start..]) == loc.crc;
        if ok {
            Ok(Stored { record, start, end: need })
        } else {
            READER.with(|cell| cell.borrow_mut().return_scratch(std::mem::take(&mut record)));
            Err(Unread::Bad)
        }
    }

    fn reserve_writer(&self, n: u64) -> bool {
        if !WRITING.load(Acquire) || STATE.load(Acquire) == FAILED {
            return false;
        }
        if FULL.load(Relaxed) && (!replace_enabled() || !repeated_miss(self.key)) {
            OVER_CAP.fetch_add(1, Relaxed);
            return false;
        }
        if PENDING.fetch_add(n, Relaxed) + n > queue_room() {
            PENDING.fetch_sub(n, Relaxed);
            DROPPED.fetch_add(1, Relaxed);
            return false;
        }
        true
    }

    /// A copy of bytes for the writer, if its queue has room for them.
    pub(crate) fn keep(&self, bytes: &[u8]) -> Option<Kept> {
        let n = bytes.len() as u64;
        self.reserve_writer(n).then(|| Kept(Arc::new(bytes.to_vec()), n))
    }

    /// Shared decode already owns immutable bytes. Keep that allocation
    /// for the writer without copying it or undercounting spare capacity.
    pub(crate) fn keep_shared(&self, bytes: &Arc<Vec<u8>>) -> Option<Kept> {
        let n = bytes.capacity() as u64;
        self.reserve_writer(n).then(|| Kept(bytes.clone(), n))
    }

    /// Hands a request's decoded bytes (its decode and destination done) to
    /// the writer.
    pub(crate) fn put(&self, bytes: Kept) {
        let Some(store) = STORE.get() else { return };
        let entry = Entry {
            key: self.key,
            path: self.file.path.clone(),
            bytes,
        };
        let mut queue = store.queue.lock().unwrap_or_else(|e| e.into_inner());
        if !WRITING.load(Acquire) || PENDING.load(Relaxed) > queue_room() {
            return;
        }
        queue.push_back(entry);
        drop(queue);
        store.wake.notify_one();
    }

    /// The check's result: the stored bytes against a decode of the same
    /// request (`None`: the decode failed). The first mismatches are said.
    pub(crate) fn checked(&self, request: &Request, stored: &[u8], decoded: Option<&[u8]>) {
        CHECKED.fetch_add(1, Relaxed);
        if decoded == Some(stored) {
            return;
        }
        let n = DIFFERENT.fetch_add(1, Relaxed) + 1;
        if n <= 8 || n.is_power_of_two() {
            let first = decoded.map(|d| d.iter().zip(stored).position(|(a, b)| a != b));
            tracing::warn!(
                mismatches = n,
                path = &*self.file.path,
                offset = request.offset,
                source_size = request.source_size,
                destination_size = request.destination_size,
                options = format_args!("{:#x}", request.options),
                stored = stored.len(),
                decoded = ?decoded.map(<[u8]>::len),
                first_difference = ?first,
                "dstorage store: a stored result differs from its decode"
            );
        }
    }
}

/// The store's line of the diagnostics report.
#[cfg(feature = "diagnostics")]
pub(crate) fn report() {
    let take = |a: &AtomicU64| a.swap(0, Relaxed);
    let state = match STATE.load(Acquire) {
        OFF => "off",
        LOADING => "being read",
        READY if FULL.load(Relaxed) => "full",
        READY if !WRITING.load(Acquire) => "on, not writing",
        READY => "on",
        _ => "failed",
    };
    let mb = |b: u64| b as f64 / 1e6;
    tracing::debug!(
        "dstorage store ({state}): requests served {} ({:.1} MB), not found {}, bad entries {}, \
         not looked up: memory source {}, store not read yet {}, file not known {}; stored {} ({:.1} MB), \
         already stored {}, not stored: writer's queue full {}, over the cap {}; in the store {} entries, \
         {:.2} GB; checked {}, different {}",
        take(&HITS),
        mb(take(&HIT_BYTES)),
        take(&MISSES),
        take(&BAD),
        take(&MEMORY),
        take(&UNREADY),
        take(&UNKNOWN_FILE),
        take(&STORED),
        mb(take(&STORED_BYTES)),
        take(&DUPLICATES),
        take(&DROPPED),
        take(&OVER_CAP),
        ENTRIES.load(Relaxed),
        DATA_END.load(Relaxed) as f64 / 1e9,
        take(&CHECKED),
        take(&DIFFERENT),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Relaxed);
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir().join(format!(
                "larp-dstorage-store-{label}-{}-{stamp}-{n}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = READER.try_with(|cell| {
                if let Ok(mut reader) = cell.try_borrow_mut()
                    && reader.open.as_ref().is_some_and(|(p, _)| p.starts_with(&self.0))
                {
                    reader.open = None;
                }
            });
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn fake_file(path: &str) -> FileId {
        let lower: Box<str> = path.to_lowercase().into();
        FileId {
            path_hash: fnv(lower.as_bytes()),
            path: lower,
            size: 123_456,
            time: 789_012,
        }
    }

    fn fake_key(file: &FileId, offset: u64, len: u32) -> Key {
        let req = Request {
            options: BCPACK,
            destination: std::ptr::null_mut(),
            _page_offset: 0,
            destination_size: len,
            source: std::ptr::null(),
            offset,
            source_size: len / 2,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        Key::of(file, &req)
    }

    fn make_entry(file: &FileId, offset: u64, payload: Vec<u8>) -> Entry {
        let key = fake_key(file, offset, payload.len() as u32);
        let n = payload.len() as u64;
        PENDING.fetch_add(n, Relaxed);
        Entry {
            key,
            path: file.path.clone(),
            bytes: Kept(Arc::new(payload), n),
        }
    }

    #[test]
    fn zlib_alone_is_kept_from_its_smallest_size_and_only_while_wanted() {
        assert!(kept_kind(BCPACK, 1, false));
        assert!(kept_kind(BCPACK | ZLIB, 1, false));
        assert!(kept_kind(ZLIB, ZLIB_SMALLEST, true));
        assert!(!kept_kind(ZLIB, ZLIB_SMALLEST - 1, true));
        assert!(!kept_kind(ZLIB, 1 << 20, false));
        assert!(!kept_kind(0, 1 << 20, true));
    }

    #[test]
    fn a_zlib_key_is_its_own_kind_and_differs_from_the_bcpack_one() {
        let file = fake_file("G:\\data\\streamed.bin");
        let mut req = Request {
            options: ZLIB,
            destination: std::ptr::null_mut(),
            _page_offset: 0,
            destination_size: 1 << 16,
            source: std::ptr::null(),
            offset: 4096,
            source_size: 1 << 14,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        let zlib = Key::of(&file, &req);
        assert_eq!(kind_of(&zlib), 0);
        req.options = ZLIB | BCPACK;
        let both = Key::of(&file, &req);
        assert_eq!(kind_of(&both), 1);
        assert!(zlib != both);
    }

    #[test]
    fn saved_time_is_the_hits_bytes_at_a_misses_rate_less_their_reading() {
        // Misses: 4 MB in 4 ms, 1 ns a byte; hits: 2 MB read in 0.5 ms.
        assert_eq!(saved_ns(2_000_000, 500_000, (4_000_000, 4_000_000), (0, 0)), 1_500_000);
        // No miss in the window: the session's rate.
        assert_eq!(saved_ns(2_000_000, 500_000, (0, 0), (1_000_000, 2_000_000)), 3_500_000);
        // Reading cost more than the decode would have: nothing saved.
        assert_eq!(saved_ns(1_000, 9_000, (1_000, 1_000), (0, 0)), 0);
        // Nothing to reckon at.
        assert_eq!(saved_ns(1_000, 0, (0, 0), (0, 0)), 0);
    }

    #[test]
    fn a_zlib_result_comes_back_bit_exact_from_the_store() {
        let dir = TempDir::new("zlib");
        let store = Store::new(&dir.0, 64 << 20);
        let mut files = load(&store, &dir.0).expect("load new store");
        let file = fake_file("G:\\data\\zlib.bin");
        let plain: Vec<u8> = (0..(96u32 << 10)).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        let mut room = vec![0u8; zlib_rs::compress_bound(plain.len())];
        let (packed, code) = zlib_rs::compress_slice(&mut room, &plain, zlib_rs::DeflateConfig::default());
        assert_eq!(code, zlib_rs::ReturnCode::Ok);
        let packed = packed.to_vec();
        let mut inflated = vec![0u8; plain.len()];
        let n = super::super::inflate(&packed, &mut inflated).expect("inflate");
        assert_eq!(&inflated[..n], plain.as_slice());
        let req = Request {
            options: ZLIB,
            destination: std::ptr::null_mut(),
            _page_offset: 0,
            destination_size: plain.len() as u32,
            source: std::ptr::null(),
            offset: 0x40_0000,
            source_size: packed.len() as u32,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        };
        let key = Key::of(&file, &req);
        PENDING.fetch_add(n as u64, Relaxed);
        let entry = Entry { key, path: file.path.clone(), bytes: Kept(Arc::new(inflated[..n].to_vec()), n as u64) };
        let mut buf = Vec::new();
        assert!(matches!(append_entry(&store, &mut files, &entry, &mut buf), Ok(WriteOutcome::Stored)));
        let wanted = Wanted { key, file: &file };
        assert_eq!(wanted.get_from(&store).expect("hit").bytes(), plain.as_slice());
    }

    #[test]
    fn pressure_bounds_the_writer_and_critical_refuses_new_copies() {
        assert_eq!(queue_limit(false, false), 64 << 20);
        assert_eq!(queue_limit(true, false), 8 << 20);
        assert_eq!(queue_limit(true, true), 0);
        assert_eq!(queue_limit(false, true), 0);
    }

    #[test]
    fn full_store_recycles_idle_lru_without_growing_or_serving_torn_data() {
        let dir = TempDir::new("lru");
        let file = fake_file("assets");
        let cap = HEADER + 2 * (RECORD_HEAD + file.path.len() + 4096) as u64;
        let store = Store::new(&dir.0, cap);
        let mut files = load(&store, &dir.0).unwrap();
        let [a, b, c, d] = [1u8, 2, 3, 4].map(|i| make_entry(&file, i.into(), vec![i; 4096]));
        let mut buf = Vec::new();
        for e in [&a, &b] {
            assert!(matches!(append_entry(&store, &mut files, e, &mut buf), Ok(WriteOutcome::Stored)));
        }
        let index_end = files.index_end;
        let pin = store.index.write().unwrap().pin(a.key).unwrap();
        let wb = Wanted { key: b.key, file: &file };
        let wa = Wanted { key: a.key, file: &file };
        let wc = Wanted { key: c.key, file: &file };
        assert!(wb.get_from(&store).is_some());
        assert!(matches!(append_entry(&store, &mut files, &c, &mut buf), Ok(WriteOutcome::Stored)));
        assert_eq!(wa.read(&store, *pin).ok().unwrap().bytes(), a.bytes.0.as_slice());
        assert!(wb.get_from(&store).is_none());
        drop(pin);
        assert!(wa.get_from(&store).is_some());
        assert!(matches!(append_entry(&store, &mut files, &d, &mut buf), Ok(WriteOutcome::Stored)));
        assert!(wc.get_from(&store).is_none());
        assert_eq!(files.index.metadata().unwrap().len(), index_end);
        assert_eq!(files.data.metadata().unwrap().len(), cap);
        // A crash between the data and index writes must produce a miss.
        write_all_at(&files.data, &[0; 4], HEADER).unwrap();
        drop(files);
        READER.with(|c| c.borrow_mut().open = None);
        let reloaded = Store::new(&dir.0, cap);
        let _files = load(&reloaded, &dir.0).unwrap();
        assert!(wa.get_from(&reloaded).is_none());
        let wd = Wanted { key: d.key, file: &file };
        assert_eq!(wd.get_from(&reloaded).unwrap().bytes(), d.bytes.0.as_slice());
    }

    #[test]
    fn cap_parsing_saturates_without_overflow() {
        assert_eq!(parse_cap_bytes(None), DEFAULT_CAP_GB << 30);
        assert_eq!(parse_cap_bytes(Some("0")), 0);
        assert_eq!(parse_cap_bytes(Some(" 64 ")), 64 << 30);
        assert_eq!(parse_cap_bytes(Some("not-a-number")), DEFAULT_CAP_GB << 30);
        assert_eq!(parse_cap_bytes(Some("18446744073709551615")), u64::MAX);
    }

    #[test]
    fn roundtrip_write_reload_and_read_small_and_large_entries() {
        let dir = TempDir::new("roundtrip");
        let store = Store::new(&dir.0, 64 << 20);
        let mut files = load(&store, &dir.0).expect("load new store");
        let file = fake_file("G:\\data\\textures.rpf");

        let small: Vec<u8> = (0..4096u32).map(|i| (i.wrapping_mul(31) & 0xff) as u8).collect();
        let large: Vec<u8> = (0..(WRITE_MERGE_MAX + 8192))
            .map(|i| ((i * 17 + 3) & 0xff) as u8)
            .collect();

        let e_small = make_entry(&file, 0x1000, small.clone());
        let e_large = make_entry(&file, 0x2000, large.clone());
        let mut write_buf = Vec::new();
        assert!(matches!(
            append_entry(&store, &mut files, &e_small, &mut write_buf).expect("write small"),
            WriteOutcome::Stored
        ));
        assert!(matches!(
            append_entry(&store, &mut files, &e_small, &mut write_buf).expect("dup small"),
            WriteOutcome::Duplicate
        ));
        assert!(matches!(
            append_entry(&store, &mut files, &e_large, &mut write_buf).expect("write large"),
            WriteOutcome::Stored
        ));

        let w_small = Wanted { key: e_small.key, file: &file };
        let w_large = Wanted { key: e_large.key, file: &file };
        assert_eq!(w_small.get_from(&store).expect("hit small").bytes(), small.as_slice());
        assert_eq!(w_large.get_from(&store).expect("hit large").bytes(), large.as_slice());

        // Append torn trailing bytes to both files and verify reload truncates cleanly.
        write_all_at(&files.index, &[0xAB; 13], files.index_end).expect("torn index");
        write_all_at(&files.data, &[0xCD; 77], files.data_end).expect("unindexed data");
        let expected_index_end = files.index_end;
        let expected_data_end = files.data_end;
        drop(files);
        READER.with(|c| c.borrow_mut().open = None);

        let reloaded = Store::new(&dir.0, 64 << 20);
        let reloaded_files = load(&reloaded, &dir.0).expect("reload store");
        assert_eq!(reloaded_files.index_end, expected_index_end);
        assert_eq!(reloaded_files.data_end, expected_data_end);
        assert_eq!(w_small.get_from(&reloaded).expect("reloaded small").bytes(), small.as_slice());
        assert_eq!(w_large.get_from(&reloaded).expect("reloaded large").bytes(), large.as_slice());
    }

    /// The entries the killed writer stores: offset and a payload of its own.
    fn kill_payload(i: u64) -> Vec<u8> {
        let len = if i % 4 == 0 { WRITE_MERGE_MAX + 4096 } else { 3000 + i as usize };
        (0..len).map(|b| ((b as u64 * 7 + i * 13) & 0xff) as u8).collect()
    }

    const KILL_ENTRIES: u64 = 40;
    const KILL_CHILD: &str = "LARP_TEST_STORE_KILLED_WRITER";

    #[test]
    fn entries_written_before_the_process_is_terminated_survive_it() {
        let file = fake_file("G:\\data\\streamed.bin");
        if let Ok(dir) = std::env::var(KILL_CHILD) {
            // The child: stores the entries, says so, and waits to be killed
            // with its files open and nothing closed or flushed by it.
            let dir = PathBuf::from(dir);
            let store = Store::new(&dir, 64 << 20);
            let mut files = load(&store, &dir).expect("load new store");
            let mut buf = Vec::new();
            for i in 0..KILL_ENTRIES {
                let entry = make_entry(&file, i << 20, kill_payload(i));
                assert!(matches!(append_entry(&store, &mut files, &entry, &mut buf), Ok(WriteOutcome::Stored)));
            }
            std::fs::write(dir.join("written"), b"").expect("marker");
            loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        }
        let dir = TempDir::new("killed");
        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", "modules::dstorage::store::tests::entries_written_before_the_process_is_terminated_survive_it"])
            .args(["--nocapture", "--test-threads=1"])
            .env(KILL_CHILD, &dir.0)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn the writer");
        let waited = std::time::Instant::now();
        while !dir.0.join("written").exists() {
            assert!(waited.elapsed().as_secs() < 60, "the writer never finished");
            assert!(child.try_wait().expect("child state").is_none(), "the writer exited before it was killed");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // `kill` is TerminateProcess: no destructor, flush or close runs.
        child.kill().expect("terminate the writer");
        child.wait().expect("reap the writer");
        let store = Store::new(&dir.0, 64 << 20);
        let files = load(&store, &dir.0).expect("reload after the kill");
        assert_eq!(store.index.read().unwrap().slots.len() as u64, KILL_ENTRIES);
        for i in 0..KILL_ENTRIES {
            let payload = kill_payload(i);
            let wanted = Wanted { key: fake_key(&file, i << 20, payload.len() as u32), file: &file };
            assert_eq!(wanted.get_from(&store).expect("stored before the kill").bytes(), payload.as_slice(), "entry {i}");
        }
        drop(files);
        READER.with(|c| c.borrow_mut().open = None);
    }

    #[test]
    fn reader_scratch_buffer_reused_and_outlier_not_retained() {
        let dir = TempDir::new("scratch");
        let store = Store::new(&dir.0, 64 << 20);
        let mut files = load(&store, &dir.0).expect("load store");
        let file = fake_file("G:\\data\\mips.rpf");

        let normal = vec![0x5Au8; 256 << 10];
        let outlier = vec![0xA5u8; SCRATCH_RETAIN_CAP + 4096];
        let e_normal = make_entry(&file, 0x100, normal.clone());
        let e_outlier = make_entry(&file, 0x200, outlier.clone());
        let mut write_buf = Vec::new();
        append_entry(&store, &mut files, &e_normal, &mut write_buf).expect("write normal");
        append_entry(&store, &mut files, &e_outlier, &mut write_buf).expect("write outlier");

        READER.with(|c| c.borrow_mut().scratch.clear());
        READER.with(|c| c.borrow_mut().scratch.shrink_to_fit());

        let w_normal = Wanted { key: e_normal.key, file: &file };
        let first_ptr = {
            let s = w_normal.get_from(&store).expect("first read");
            assert_eq!(s.bytes(), normal.as_slice());
            s.record.as_ptr() as usize
        };
        let second_ptr = {
            let s = w_normal.get_from(&store).expect("second read");
            assert_eq!(s.bytes(), normal.as_slice());
            s.record.as_ptr() as usize
        };
        assert_eq!(first_ptr, second_ptr, "steady-state cache hits must reuse the scratch buffer");

        let w_outlier = Wanted { key: e_outlier.key, file: &file };
        {
            let s = w_outlier.get_from(&store).expect("outlier read");
            assert_eq!(s.bytes(), outlier.as_slice());
            assert!(s.record.capacity() > SCRATCH_RETAIN_CAP);
        }
        let retained_cap = READER.with(|c| c.borrow().scratch.capacity());
        assert!(
            retained_cap <= SCRATCH_RETAIN_CAP,
            "oversized buffer ({retained_cap}) must not be retained in TLS"
        );
    }

    #[test]
    fn reader_recovers_after_transient_open_failure() {
        let dir = TempDir::new("recover");
        let store = Store::new(&dir.0, 16 << 20);
        let file = fake_file("G:\\data\\transient.rpf");
        let payload = vec![0x33u8; 4096];
        let entry = make_entry(&file, 0x400, payload.clone());
        let wanted = Wanted { key: entry.key, file: &file };

        // Before `data.bin` exists, `read` returns `NoReader` without permanently
        // poisoning the thread-local reader handle.
        let dummy_loc = Loc {
            offset: HEADER,
            path_len: file.path.len() as u32,
            len: payload.len() as u32,
            crc: zlib_rs::crc32::crc32(0, &payload),
        };
        assert!(matches!(wanted.read(&store, dummy_loc), Err(Unread::NoReader)));

        // Once the store is created, the same thread immediately succeeds.
        let mut files = load(&store, &dir.0).expect("load store");
        let mut write_buf = Vec::new();
        append_entry(&store, &mut files, &entry, &mut write_buf).expect("write entry");
        let stored = wanted.get_from(&store).expect("reader must recover and hit");
        assert_eq!(stored.bytes(), payload.as_slice());
    }

    #[test]
    fn corrupt_record_evicted_without_affecting_other_keys() {
        let dir = TempDir::new("corrupt");
        let store = Store::new(&dir.0, 16 << 20);
        let mut files = load(&store, &dir.0).expect("load store");
        let file = fake_file("G:\\data\\crc.rpf");

        let a = vec![0x11u8; 1024];
        let b = vec![0x22u8; 1024];
        let e_a = make_entry(&file, 0x10, a);
        let e_b = make_entry(&file, 0x20, b.clone());
        let mut write_buf = Vec::new();
        append_entry(&store, &mut files, &e_a, &mut write_buf).expect("write a");
        append_entry(&store, &mut files, &e_b, &mut write_buf).expect("write b");

        // Flip one byte inside `a`'s payload.
        let loc_a = *store.index.read().unwrap().slots[&e_a.key].loc;
        let payload_at = loc_a.offset + (RECORD_HEAD + loc_a.path_len as usize) as u64;
        write_all_at(&files.data, &[0xFF], payload_at).expect("corrupt a");

        let w_a = Wanted { key: e_a.key, file: &file };
        let w_b = Wanted { key: e_b.key, file: &file };
        assert!(w_a.get_from(&store).is_none());
        assert!(!store.index.read().unwrap().slots.contains_key(&e_a.key));
        assert_eq!(w_b.get_from(&store).expect("b intact").bytes(), b.as_slice());
    }

    #[test]
    fn a_large_index_loads_in_few_reads_with_a_bounded_buffer() {
        assert_eq!(index_reads(0), 0);
        assert_eq!(index_reads(1), 1);
        // A million-entry store: 69 reads, not 1,100.
        assert!(index_reads(1_000_000) <= 70, "{}", index_reads(1_000_000));
        // The chunk buffer stays at about 1 MiB.
        assert!(INDEX_CHUNK_RECORDS * INDEX_RECORD <= 1 << 20);
        assert!(INDEX_CHUNK_RECORDS * INDEX_RECORD > (1 << 20) - INDEX_RECORD);
        // The record layout (the store's format) is unchanged.
        assert_eq!(INDEX_RECORD, 72);
    }

    #[test]
    fn streaming_index_load_spans_multiple_chunks() {
        let dir = TempDir::new("chunks");
        let count = INDEX_CHUNK_RECORDS + 37;
        let store = Store::new(&dir.0, 64 << 20);
        let mut files = load(&store, &dir.0).expect("load store");
        let file = fake_file("G:\\data\\many.rpf");
        let mut write_buf = Vec::new();
        let mut keys = Vec::with_capacity(count);
        for i in 0..count {
            let payload = vec![(i & 0xff) as u8; 64];
            let entry = make_entry(&file, (i as u64) * 64, payload);
            keys.push(entry.key);
            append_entry(&store, &mut files, &entry, &mut write_buf).expect("write");
        }
        drop(files);
        READER.with(|c| c.borrow_mut().open = None);

        let reloaded = Store::new(&dir.0, 64 << 20);
        let _files = load(&reloaded, &dir.0).expect("reload store");
        assert_eq!(reloaded.index.read().unwrap().slots.len(), count);
        for &idx in &[0, INDEX_CHUNK_RECORDS - 1, INDEX_CHUNK_RECORDS, count - 1] {
            let w = Wanted { key: keys[idx], file: &file };
            let got = w.get_from(&reloaded).expect("entry present");
            assert_eq!(got.bytes(), vec![(idx & 0xff) as u8; 64].as_slice());
        }
    }

}
