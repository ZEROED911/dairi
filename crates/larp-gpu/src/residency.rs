//! Asynchronous paging for committed, read-only textures.
//! Adapted from iPixzl/larp, a0267cf.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

// Committed read-only textures can be created before paging completes.
// Submitted lists wait on the GPU. A descriptor rewritten in place may
// already be visible to an earlier list, so its writer waits on the CPU.
// Placed resources stay under their heap's existing residency policy.

/// Textures handed to the paging queue whose residency the queues may not
/// have waited for, in the order of their values on [`FENCE`].
struct Pending {
    resource: ID3D12Resource,
    value: u64,
}

struct Paging {
    pending: Vec<Pending>,
    /// Per queue (its pointer): the highest value it was told to wait for.
    waited: Vec<(usize, u64)>,
}

// VODKA owns one device for the lifetime of the process.
static DEVICE: OnceLock<Option<ID3D12Device3>> = OnceLock::new();
static PAGING: Mutex<Paging> = Mutex::new(Paging {
    pending: Vec::new(),
    waited: Vec::new(),
});

/// The one monotonic fence every enqueue signals, and the last value
/// handed out. Values are handed out and enqueued under this lock, so
/// they reach the paging queue in order and the fence reaching a value
/// means every texture up to it is resident: a queue then waits once, for
/// the highest value pending ([`gate`]). One fence per texture put one
/// `Wait` per pending texture before every `ExecuteCommandLists`.
static FENCE: Mutex<(Option<ID3D12Fence>, u64)> = Mutex::new((None, 0));

/// Entries in [`Paging::pending`]: 0 lets [`gate`] and [`settle`] go by
/// without the lock.
static PENDING: AtomicU64 = AtomicU64::new(0);

/// [`FENCE`]'s fence, for [`gate`] and [`settle`] without the enqueue lock.
static FENCE_FOR_WAITS: OnceLock<ID3D12Fence> = OnceLock::new();

/// The last value handed to the paging queue: stored before the texture it
/// pages is published, so a thread that has the texture reads this value or
/// a later one.
static HIGHEST: AtomicU64 = AtomicU64::new(0);

/// The highest value [`FENCE`] was seen to have reached. While it is at or
/// past [`HIGHEST`], every texture handed out so far is resident: [`gate`]
/// and [`settle`] go by without the paging lock, the fence query and the
/// scan of the pending table they took at every submission and every view
/// written while any entry was left in the table.
static COMPLETED: AtomicU64 = AtomicU64::new(0);

/// Textures made resident asynchronously, enqueues refused, CPU waits in
/// [`settle`], queue waits put by [`gate`], microseconds of those CPU waits,
/// the longest of them, staged views of pending textures that went by
/// ([`settle_for`]).
static ASYNC_COUNTS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

fn paging() -> std::sync::MutexGuard<'static, Paging> {
    PAGING.lock().unwrap_or_else(|e| e.into_inner())
}

/// The value `queue` must wait for before its next submission, `highest`
/// pending, and notes it as waited: `None` when it waited for that value
/// (or more) already, or nothing is pending.
fn wait_needed(waited: &mut Vec<(usize, u64)>, queue: usize, highest: Option<u64>) -> Option<u64> {
    let highest = highest?;
    match waited.iter_mut().find(|(q, _)| *q == queue) {
        Some((_, at)) if *at >= highest => None,
        Some((_, at)) => {
            *at = highest;
            Some(highest)
        }
        None => {
            waited.push((queue, highest));
            Some(highest)
        }
    }
}

/// Whether every texture handed to the paging queue up to `highest` is
/// resident by a fence value of `completed`: then nothing pending can be one
/// a list or a view waits for.
fn all_resident(completed: u64, highest: u64) -> bool {
    completed >= highest
}

/// [`all_resident`] by what was seen of the fence, then by asking it:
/// `true` when no wait and no look at the table are needed. The table's
/// entries are let go when its lock is free.
fn resident_without_lock(fence: &ID3D12Fence) -> bool {
    let highest = HIGHEST.load(Ordering::Acquire);
    let mut completed = COMPLETED.load(Ordering::Acquire);
    if !all_resident(completed, highest) {
        // SAFETY: a plain query (`u64::MAX` once the device is removed).
        completed = unsafe { fence.GetCompletedValue() };
        COMPLETED.fetch_max(completed, Ordering::AcqRel);
        if !all_resident(completed, highest) {
            return false;
        }
    }
    // The pending entries hold their textures until pruned: pruned here
    // when no one else holds the table, else by the next that takes it.
    if let Ok(mut p) = PAGING.try_lock() {
        let mut retired = Vec::new();
        prune(&mut p, &mut retired);
        drop(p);
        drop(retired);
    }
    true
}

/// Takes from `pending` (in value order) the entries `completed` covers.
fn take_completed<T>(pending: &mut Vec<T>, value: impl Fn(&T) -> u64, completed: u64) -> Vec<T> {
    let done = pending.iter().take_while(|e| value(e) <= completed).count();
    pending.drain(..done).collect()
}

/// A resource created with CREATE_NOT_RESIDENT must be enqueued before
/// publication. Older drivers keep the resident creation path.
pub(crate) fn texture_heap_flag(device: &ID3D12Device) -> D3D12_HEAP_FLAGS {
    let paging = DEVICE.get_or_init(|| {
        if !crate::perf_flags::async_resident() {
            return None;
        }
        device
            .cast::<ID3D12Device3>()
            .map_err(|err| {
                tracing::info!(%err, "ID3D12Device3 unavailable, using synchronous texture residency");
            })
            .ok()
    });
    if paging.is_some() {
        D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT
    } else {
        D3D12_HEAP_FLAG_NONE
    }
}

/// Hands `resource`, created not resident ([`texture_heap_flag`]), to the
/// paging queue. `false` where that was refused: the caller lets it go and
/// creates it resident, as before.
pub(crate) fn enqueue(device: &ID3D12Device, resource: &ID3D12Resource) -> bool {
    let Ok(pageable) = resource.cast::<ID3D12Pageable>() else {
        return false;
    };
    let Some(Some(paging_device)) = DEVICE.get() else {
        return false;
    };
    // The enqueue can enter the driver: it holds the enqueue lock, never
    // the lock queue submission takes ([`paging`]) but for the push below.
    // The caller has yet to publish the texture.
    let mut f = FENCE.lock().unwrap_or_else(|e| e.into_inner());
    if f.0.is_none() {
        // SAFETY: a plain creation.
        match unsafe { device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) } {
            Ok(fence) => {
                let _ = FENCE_FOR_WAITS.set(fence.clone());
                f.0 = Some(fence);
            }
            Err(_) => {
                ASYNC_COUNTS[1].fetch_add(1, Ordering::Relaxed);
                return false;
            }
        }
    }
    let value = f.1 + 1;
    let Some(fence) = f.0.as_ref() else { return false };
    // SAFETY: a live pageable of the device and our fence; the paging queue
    // signals `value` once it is resident, after every value before it.
    let asked = unsafe { paging_device.EnqueueMakeResident(D3D12_RESIDENCY_FLAG_NONE, &[Some(pageable)], fence, value) };
    if let Err(e) = asked {
        ASYNC_COUNTS[1].fetch_add(1, Ordering::Relaxed);
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::info!(error = %e, "residency: EnqueueMakeResident refused; that texture made resident at its creation (said once)");
        }
        return false;
    }
    f.1 = value;
    // Before the texture is published (the caller has it yet): a thread
    // that writes a view of it reads this value or a later one.
    HIGHEST.fetch_max(value, Ordering::AcqRel);
    let mut p = paging();
    p.pending.push(Pending { resource: resource.clone(), value });
    PENDING.store(p.pending.len() as u64, Ordering::Release);
    drop(p);
    drop(f);
    ASYNC_COUNTS[0].fetch_add(1, Ordering::Relaxed);
    true
}

/// Takes the entries the fence has passed out of the table.
fn prune(p: &mut Paging, retired: &mut Vec<ID3D12Resource>) {
    let Some(fence) = FENCE_FOR_WAITS.get() else { return };
    // SAFETY: a plain query (`u64::MAX` once the device is removed).
    let completed = unsafe { fence.GetCompletedValue() };
    COMPLETED.fetch_max(completed, Ordering::AcqRel);
    retired.extend(take_completed(&mut p.pending, |e| e.value, completed).into_iter().map(|e| e.resource));
    PENDING.store(p.pending.len() as u64, Ordering::Release);
}

/// Submit a host command list batch behind pending texture paging work.
///
/// # Safety
/// The lists must be closed, valid for this queue, and their resources
/// kept alive until the GPU completes the batch.
pub(crate) unsafe fn execute(queue: &ID3D12CommandQueue, lists: &[Option<ID3D12CommandList>]) {
    unsafe { execute_scoped(queue, lists, None) };
}

pub(crate) fn pending() -> bool {
    PENDING.load(Ordering::Acquire) != 0
}

pub(crate) fn precise_waits() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("DAIRI_PRECISE_RESIDENCY"))
}

/// The highest paging value of the explicitly named textures. A known
/// buffer-only list has value zero. Call after acquiring all its resources.
pub(crate) fn required_for<'a>(resources: impl IntoIterator<Item = &'a ID3D12Resource>) -> u64 {
    if !precise_waits() || PENDING.load(Ordering::Acquire) == 0 {
        return 0;
    }
    let Some(fence) = FENCE_FOR_WAITS.get() else { return 0 };
    if resident_without_lock(fence) {
        return 0;
    }
    let keys: crate::host::FastSet<_> = resources.into_iter().map(|r| r.as_raw() as usize).collect();
    let mut retired = Vec::new();
    let mut p = paging();
    prune(&mut p, &mut retired);
    p.pending.iter().rev().find(|e| keys.contains(&(e.resource.as_raw() as usize)))
        .map_or(0, |e| e.value)
}

/// Execute a layer-owned list with an exhaustive residency requirement.
/// The caller must keep every resource alive and include all textures used
/// by the list (including through descriptors and copies).
pub(crate) unsafe fn execute_known(queue: &ID3D12CommandQueue, lists: &[Option<ID3D12CommandList>], required: u64) {
    unsafe { execute_scoped(queue, lists, Some(required)) };
}

/// A supplied value must cover every pageable texture referenced by the lists.
/// Unknown submissions retain the full paging gate.
pub(crate) unsafe fn execute_scoped(queue: &ID3D12CommandQueue, lists: &[Option<ID3D12CommandList>], required: Option<u64>) {
    gate(queue, if precise_waits() { required } else { None });
    unsafe { queue.ExecuteCommandLists(lists) };
    crate::cardprofile::executed(lists.len());
}

fn gate(queue: &ID3D12CommandQueue, required: Option<u64>) {
    if required.is_some_and(|value| COMPLETED.load(Ordering::Acquire) >= value)
        || PENDING.load(Ordering::Acquire) == 0 {
        return;
    }
    let Some(fence) = FENCE_FOR_WAITS.get() else { return };
    if resident_without_lock(fence) {
        return;
    }
    let mut retired = Vec::new(); // Release COM references outside the paging lock.
    let key = queue.as_raw() as usize;
    let mut p = paging();
    prune(&mut p, &mut retired);
    let highest = required.or_else(|| p.pending.last().map(|e| e.value))
        .filter(|&value| value > COMPLETED.load(Ordering::Acquire));
    let previous = p.waited.iter().find(|(q, _)| *q == key).map(|(_, value)| *value);
    let Some(value) = wait_needed(&mut p.waited, key, highest) else { return };
    // SAFETY: our queue and our fence. One wait covers every texture
    // pending: the fence reaches `value` only after every value before it.
    match unsafe { queue.Wait(fence, value) } {
        Ok(()) => {
            ASYNC_COUNTS[3].fetch_add(1, Ordering::Relaxed);
        }
        Err(err) => {
            // The failed queue wait must never be visible as a successful
            // gate to another submitter while this thread waits on the CPU.
            if let Some(previous) = previous {
                p.waited.iter_mut().find(|(q, _)| *q == key).unwrap().1 = previous;
            } else {
                p.waited.retain(|(q, _)| *q != key);
            }
            drop(p);
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Ordering::Relaxed) {
                tracing::warn!(error = %err, "residency: a queue could not be told to wait for textures' residency (said once)");
            }
            wait_for(fence, value);
        }
    }
}

/// Where a view of a texture is written, which decides whether its writer
/// must wait for the texture's residency ([`settle_for`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Slot {
    /// A slot of the title's own heap, rewritten in place: a list already
    /// sent may read it.
    InPlace,
    /// A staging slot (`crate::descriptor::stage`): handed out only once no
    /// list that may name it is live, that is, once every submission that
    /// could read it has run. Only lists submitted from now on can name the
    /// view, and each waits on its queue for every texture pending
    /// ([`gate`]), so no list reads it before it is resident.
    Staged,
}

/// Whether a view written at `slot` waits on the CPU for its texture's
/// residency: `LARP_STAGED_VIEWS_WAIT=1` brings back the v2.2.0 rule (every
/// view of a pending texture waits).
fn waits_on_cpu(slot: Slot, staged_wait: bool) -> bool {
    slot == Slot::InPlace || staged_wait
}

fn staged_views_wait() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        crate::env_var("LARP_STAGED_VIEWS_WAIT").is_ok_and(|value| {
            let value = crate::env_value_unquoted(&value);
            value == "1" || value.eq_ignore_ascii_case("on") || value.eq_ignore_ascii_case("true")
        })
    })
}

/// [`settle`] where a view written at `slot` needs it. A staged view of a
/// texture still pending is counted (`residency_waits_spared`): the waits
/// the v2.2.0 rule took there, at most.
pub(crate) fn settle_for(slot: Slot, resource: &ID3D12Resource) {
    if waits_on_cpu(slot, staged_views_wait()) {
        settle(resource);
        return;
    }
    if PENDING.load(Ordering::Acquire) == 0 {
        return;
    }
    if let Some(fence) = FENCE_FOR_WAITS.get()
        && !resident_without_lock(fence)
    {
        ASYNC_COUNTS[6].fetch_add(1, Ordering::Relaxed);
    }
}

/// Before a view of `resource` is written where a list already sent may
/// read it: waits (on this thread) until the resource is resident, if its
/// residency is still pending.
fn settle(resource: &ID3D12Resource) {
    if PENDING.load(Ordering::Acquire) == 0 {
        return;
    }
    let Some(fence) = FENCE_FOR_WAITS.get() else { return };
    if resident_without_lock(fence) {
        return;
    }
    let mut retired = Vec::new();
    let key = resource.as_raw() as usize;
    let wait = {
        let mut p = paging();
        prune(&mut p, &mut retired);
        p.pending.iter().find(|e| e.resource.as_raw() as usize == key).map(|e| e.value)
    };
    if let Some(value) = wait {
        ASYNC_COUNTS[2].fetch_add(1, Ordering::Relaxed);
        let _zone = larp_tracy::zone!("residency: a view waits for its texture");
        let began = std::time::Instant::now();
        wait_for(fence, value);
        let waited = u64::try_from(began.elapsed().as_micros()).unwrap_or(u64::MAX);
        ASYNC_COUNTS[4].fetch_add(waited, Ordering::Relaxed);
        ASYNC_COUNTS[5].fetch_max(waited, Ordering::Relaxed);
    }
}

fn wait_for(fence: &ID3D12Fence, value: u64) {
    // SAFETY: a null event waits synchronously. On failure, poll until
    // completion or device removal (GetCompletedValue returns u64::MAX).
    unsafe {
        if fence
            .SetEventOnCompletion(value, windows::Win32::Foundation::HANDLE::default())
            .is_err()
        {
            while fence.GetCompletedValue() < value {
                std::thread::yield_now();
            }
        }
    }
}

/// For the line of `crate::made`: textures made resident asynchronously,
/// enqueues refused, views that waited, queue waits.
pub(crate) fn async_counts() -> [u64; 4] {
    std::array::from_fn(|i| ASYNC_COUNTS[i].load(Ordering::Relaxed))
}

/// Queue waits put by [`gate`], CPU waits in [`settle`], the microseconds
/// they took and the longest of them, since the start (the session
/// summary's `residency_waits`, `residency_cpu_waits`,
/// `residency_cpu_wait_ms`, `residency_cpu_wait_most_ms`), and staged views
/// of pending textures that did not wait (`residency_waits_spared`).
pub(crate) fn waits() -> [u64; 5] {
    [3, 2, 4, 5, 6].map(|i| ASYNC_COUNTS[i].load(Ordering::Relaxed))
}

// Isolated native replay: delay the paging timeline deterministically, then
// verify independent buffer work and each queue's exact residency dependency.
#[cfg(test)]
pub(crate) fn prove_precise_waits(device: &ID3D12Device) {
    use std::time::{Duration, Instant};
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32_UINT, DXGI_SAMPLE_DESC};

    fn reached(fence: &ID3D12Fence, value: u64) -> bool {
        let start = Instant::now();
        while unsafe { fence.GetCompletedValue() } < value {
            if start.elapsed() >= Duration::from_secs(5) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }

    assert!(precise_waits());
    unsafe {
        let info: ID3D12InfoQueue = device.cast().unwrap();
        info.ClearStoredMessages();
        let make = |heap: D3D12_HEAP_TYPE, desc: &D3D12_RESOURCE_DESC, state| {
            let mut out: Option<ID3D12Resource> = None;
            device.CreateCommittedResource(&D3D12_HEAP_PROPERTIES {
                Type: heap,
                CreationNodeMask: 1,
                VisibleNodeMask: 1,
                ..Default::default()
            }, D3D12_HEAP_FLAG_NONE, desc, state, None, &mut out).unwrap();
            out.unwrap()
        };
        let image = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 32,
            Height: 32,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R32_UINT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let first = make(D3D12_HEAP_TYPE_DEFAULT, &image, D3D12_RESOURCE_STATE_COMMON);
        let second = make(D3D12_HEAP_TYPE_DEFAULT, &image, D3D12_RESOURCE_STATE_COMMON);
        let paging_fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        FENCE_FOR_WAITS.set(paging_fence.clone()).unwrap();
        {
            let mut p = paging();
            p.pending.push(Pending { resource: first.clone(), value: 1 });
            p.pending.push(Pending { resource: second.clone(), value: 2 });
        }
        HIGHEST.store(2, Ordering::Release);
        PENDING.store(2, Ordering::Release);
        assert_eq!(required_for([&first]), 1);
        assert_eq!(required_for([&first, &second]), 2);
        assert_eq!(required_for([]), 0);
        settle_for(Slot::Staged, &first);
        assert_eq!(waits()[1], 0);

        let queue = |ty| device.CreateCommandQueue::<ID3D12CommandQueue>(
            &D3D12_COMMAND_QUEUE_DESC { Type: ty, ..Default::default() }).unwrap();
        let direct = queue(D3D12_COMMAND_LIST_TYPE_DIRECT);
        let compute = queue(D3D12_COMMAND_LIST_TYPE_COMPUTE);
        let done: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let compute_done: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let buffer = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: 4096,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let upload = make(D3D12_HEAP_TYPE_UPLOAD, &buffer, D3D12_RESOURCE_STATE_GENERIC_READ);
        let readback = make(D3D12_HEAP_TYPE_READBACK, &buffer, D3D12_RESOURCE_STATE_COPY_DEST);
        let data: Vec<u8> = (0..4096).map(|i| (i * 31) as u8).collect();
        let mut mapped = std::ptr::null_mut();
        upload.Map(0, None, Some(&mut mapped)).unwrap();
        std::ptr::copy_nonoverlapping(data.as_ptr(), mapped.cast(), data.len());
        upload.Unmap(0, None);
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
        list.CopyBufferRegion(&readback, 0, &upload, 0, 4096);
        list.Close().unwrap();
        execute_known(&direct, &[Some(list.cast().unwrap())], 0);
        direct.Signal(&done, 1).unwrap();
        if !reached(&done, 1) {
            paging_fence.Signal(2).unwrap();
            panic!("independent copy was blocked by texture paging");
        }
        readback.Map(0, None, Some(&mut mapped)).unwrap();
        assert_eq!(std::slice::from_raw_parts(mapped.cast::<u8>(), data.len()), data);
        readback.Unmap(0, None);

        gate(&direct, Some(required_for([&first])));
        direct.Signal(&done, 2).unwrap();
        gate(&compute, Some(required_for([&second])));
        compute.Signal(&compute_done, 1).unwrap();
        assert_eq!(done.GetCompletedValue(), 1);
        assert_eq!(compute_done.GetCompletedValue(), 0);
        paging_fence.Signal(1).unwrap();
        if !reached(&done, 2) {
            paging_fence.Signal(2).unwrap();
            panic!("direct queue waited for unrelated texture");
        }
        assert_eq!(compute_done.GetCompletedValue(), 0);
        paging_fence.Signal(2).unwrap();
        assert!(reached(&compute_done, 1));
        assert_eq!(required_for([&first, &second]), 0);
        assert_eq!(waits()[0], 2);
        assert_eq!(info.GetNumStoredMessages(), 0);
        assert!(device.GetDeviceRemovedReason().is_ok());
    }
}

#[cfg(test)]
mod tests {
    use super::{Slot, take_completed, wait_needed, waits_on_cpu};

    #[test]
    fn only_a_view_written_in_place_waits_on_the_cpu_for_its_texture() {
        // The title's heap, rewritten in place: a list already sent may read
        // the slot, so the writer waits.
        assert!(waits_on_cpu(Slot::InPlace, false));
        // A staging slot comes back only after every list that may name it
        // has run; the lists that name it from now on wait on their queues.
        assert!(!waits_on_cpu(Slot::Staged, false));
        // The v2.2.0 rule, on request.
        assert!(waits_on_cpu(Slot::Staged, true));
        assert!(waits_on_cpu(Slot::InPlace, true));
    }

    #[test]
    fn a_queue_waits_once_for_the_highest_value_however_many_textures_pend() {
        let mut waited = Vec::new();
        // 300 textures enqueued (values 1..=300): one wait, for 300.
        assert_eq!(wait_needed(&mut waited, 1, Some(300)), Some(300));
        // The next submissions on that queue wait no more.
        assert_eq!(wait_needed(&mut waited, 1, Some(300)), None);
        assert_eq!(wait_needed(&mut waited, 1, Some(250)), None);
        // Another queue waits once for itself.
        assert_eq!(wait_needed(&mut waited, 2, Some(300)), Some(300));
        // A texture enqueued later: one more wait on each queue.
        assert_eq!(wait_needed(&mut waited, 1, Some(301)), Some(301));
        assert_eq!(wait_needed(&mut waited, 2, Some(305)), Some(305));
        // Nothing pending: no wait.
        assert_eq!(wait_needed(&mut waited, 3, None), None);
        assert_eq!(waited.len(), 2);
    }

    #[test]
    fn nothing_waits_once_the_fence_is_at_or_past_the_last_value_handed_out() {
        use super::all_resident;
        // Nothing handed out yet.
        assert!(all_resident(0, 0));
        // Values 1..=300 handed out: one short of the last still pages.
        assert!(!all_resident(0, 300));
        assert!(!all_resident(299, 300));
        assert!(all_resident(300, 300));
        // A removed device reports u64::MAX: nothing waits on it.
        assert!(all_resident(u64::MAX, 300));
        assert!(all_resident(u64::MAX, u64::MAX));
        // A value handed out after the fence was seen: a wait again.
        assert!(!all_resident(300, 301));
    }

    #[test]
    fn the_fence_passing_a_value_retires_every_texture_up_to_it_in_order() {
        let mut pending: Vec<(char, u64)> = vec![('a', 1), ('b', 2), ('c', 3), ('d', 4)];
        assert!(take_completed(&mut pending, |e| e.1, 0).is_empty());
        assert_eq!(take_completed(&mut pending, |e| e.1, 2), vec![('a', 1), ('b', 2)]);
        assert_eq!(pending, vec![('c', 3), ('d', 4)]);
        // A removed device reports u64::MAX: everything goes.
        assert_eq!(take_completed(&mut pending, |e| e.1, u64::MAX).len(), 2);
        assert!(pending.is_empty());
    }
}
