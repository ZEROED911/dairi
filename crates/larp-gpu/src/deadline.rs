//! Short-lived priority loans along known wait-to-producer edges.
//! Never changes affinities, schedules work or waits on the producer itself.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::{Arc, Mutex, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::DuplicateHandle;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, GetThreadPriority, SetThreadPriority,
    THREAD_PRIORITY_ABOVE_NORMAL, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SET_INFORMATION,
};

const MAX_EDGES: usize = 128;
const MAX_HOPS: usize = 4;
static NEXT: AtomicU64 = AtomicU64::new(1);
static GRAPH: Mutex<Graph> = Mutex::new(Graph { edges: Vec::new(), raised: BTreeMap::new() });
thread_local! {
    static ID: Cell<u64> = Cell::new(NEXT.fetch_add(1, Relaxed));
    static PRODUCER: OnceLock<Producer> = const { OnceLock::new() };
    static REGISTERED: Cell<bool> = const { Cell::new(false) };
}

#[derive(Clone)]
pub struct Producer {
    id: u64,
    handle: Arc<OwnedHandle>,
}

impl Producer {
    /// Register on a thread which supplies work to other threads.
    pub fn register() -> Option<Self> {
        PRODUCER.with(|slot| {
            if let Some(producer) = slot.get() {
                return Some(producer.clone());
            }
            let mut handle = std::ptr::null_mut();
            // SAFETY: duplicate our own thread so waiting threads can query and raise it.
            unsafe {
                let process = GetCurrentProcess();
                if DuplicateHandle(
                    process, GetCurrentThread(), process, &mut handle,
                    THREAD_QUERY_LIMITED_INFORMATION | THREAD_SET_INFORMATION, 0, 0,
                ) == 0 {
                    return None;
                }
                let producer = Self { id: ID.get(), handle: Arc::new(OwnedHandle::from_raw_handle(handle)) };
                let _ = slot.set(producer.clone());
                REGISTERED.set(true);
                Some(producer)
            }
        })
    }

    pub fn registered() -> Option<Self> {
        PRODUCER.with(|slot| slot.get().cloned())
    }

    /// A title waiter supplies a deadline; a producer waiting on another
    /// producer inherits the earliest deadline that has reached it.
    pub fn waiting(&self) -> Option<Loan> {
        let root = (!enabled() || !REGISTERED.get()).then(|| Instant::now() + Duration::from_millis(16));
        self.loan(ID.get(), root)
    }

    /// The scheduler has already observed a blocked status before dispatch.
    pub fn critical(&self) -> Option<Loan> {
        self.loan(0, Some(Instant::now() + Duration::from_millis(16)))
    }

    fn loan(&self, from: u64, root: Option<Instant>) -> Option<Loan> {
        if from == self.id {
            return None;
        }
        let mut graph = GRAPH.lock().unwrap_or_else(|e| e.into_inner());
        if graph.edges.len() >= MAX_EDGES || graph.reaches(self.id, from) {
            return None;
        }
        let id = NEXT.fetch_add(1, Relaxed);
        graph.edges.push(Edge { id, from, to: self.clone(), root });
        graph.refresh();
        Some(Loan(id))
    }

    #[cfg(test)]
    pub(crate) fn priority(&self) -> i32 {
        // SAFETY: the owned handle remains valid.
        unsafe { GetThreadPriority(self.handle.as_raw_handle()) }
    }
}

pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("DAIRI_DEADLINE_LOANS"))
}

pub struct Loan(u64);

impl Drop for Loan {
    fn drop(&mut self) {
        let mut graph = GRAPH.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = graph.edges.iter().position(|e| e.id == self.0) {
            graph.edges.swap_remove(i);
            graph.refresh();
        }
    }
}

struct Edge {
    id: u64,
    from: u64,
    to: Producer,
    root: Option<Instant>,
}

struct Raised {
    producer: Producer,
    saved: i32,
}

struct Graph {
    edges: Vec<Edge>,
    raised: BTreeMap<u64, Raised>,
}

impl Graph {
    fn reaches(&self, from: u64, to: u64) -> bool {
        // The graph is small and insertion is infrequent; visit each generation
        // once, so even a long dependency chain cannot introduce a cycle.
        let mut pending = vec![from];
        let mut seen = std::collections::BTreeSet::new();
        while let Some(current) = pending.pop() {
            if current == to {
                return true;
            }
            if seen.insert(current) {
                pending.extend(self.edges.iter().filter(|edge| edge.from == current).map(|edge| edge.to.id));
            }
        }
        false
    }

    fn refresh(&mut self) {
        let mut deadlines = BTreeMap::<u64, (Producer, Instant)>::new();
        for _ in 0..MAX_HOPS {
            let mut changed = false;
            // Snapshot each level to enforce the hop limit independently of edge order.
            let mut next = deadlines.clone();
            for edge in &self.edges {
                let inherited = deadlines.get(&edge.from).map(|entry| entry.1);
                let Some(deadline) = edge.root.into_iter().chain(inherited).min() else { continue };
                if next.get(&edge.to.id).is_none_or(|entry| deadline < entry.1) {
                    next.insert(edge.to.id, (edge.to.clone(), deadline));
                    changed = true;
                }
            }
            deadlines = next;
            if !changed {
                break;
            }
        }
        self.raised.retain(|id, raised| {
            if deadlines.contains_key(id) {
                return true;
            }
            // SAFETY: do not undo an independent priority change during our loan.
            unsafe {
                let handle = raised.producer.handle.as_raw_handle();
                if GetThreadPriority(handle) == THREAD_PRIORITY_ABOVE_NORMAL {
                    let _ = SetThreadPriority(handle, raised.saved);
                }
            }
            false
        });
        for (id, (producer, _)) in deadlines {
            if self.raised.contains_key(&id) {
                continue;
            }
            // SAFETY: the handle belongs to this exact thread generation.
            unsafe {
                let handle = producer.handle.as_raw_handle();
                let saved = GetThreadPriority(handle);
                if saved >= -15 && saved < THREAD_PRIORITY_ABOVE_NORMAL
                    && SetThreadPriority(handle, THREAD_PRIORITY_ABOVE_NORMAL) != 0
                {
                    self.raised.insert(id, Raised { producer, saved });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::sync_channel;
    use windows_sys::Win32::System::Threading::THREAD_PRIORITY_NORMAL;

    #[test]
    fn inherited_deadline_restores_both_producers_and_rejects_cycles() {
        let (tx, rx) = sync_channel(0);
        let (end, stop) = sync_channel(0);
        let leaf = std::thread::spawn(move || {
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL); }
            tx.send(Producer::register().unwrap()).unwrap();
            stop.recv().unwrap();
        });
        let second = rx.recv().unwrap();
        let (ready, start) = sync_channel(0);
        let (finish, done) = sync_channel(0);
        let target = second.clone();
        let first = std::thread::spawn(move || {
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL); }
            let producer = Producer::register().unwrap();
            let edge = target.waiting().unwrap();
            ready.send(producer).unwrap();
            done.recv().unwrap();
            drop(edge);
        });
        let first_producer = start.recv().unwrap();
        assert_eq!(second.priority(), THREAD_PRIORITY_NORMAL);
        let now = Instant::now();
        let loan = first_producer.waiting().unwrap();
        assert_eq!(first_producer.priority(), THREAD_PRIORITY_ABOVE_NORMAL);
        assert_eq!(second.priority(), THREAD_PRIORITY_ABOVE_NORMAL);
        assert!(first_producer.loan(second.id, None).is_none());
        let loan2 = first_producer.waiting().unwrap();
        drop(loan);
        assert_eq!(second.priority(), THREAD_PRIORITY_ABOVE_NORMAL);
        drop(loan2);
        assert_eq!(first_producer.priority(), THREAD_PRIORITY_NORMAL);
        assert_eq!(second.priority(), THREAD_PRIORITY_NORMAL);
        println!("two producer priority lending and restoration: {:.1} us", now.elapsed().as_secs_f64() * 1e6);
        finish.send(()).unwrap();
        first.join().unwrap();
        end.send(()).unwrap();
        leaf.join().unwrap();
    }
}
