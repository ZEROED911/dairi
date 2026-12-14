//! A bounded queue of work shared by a few threads of ours: the mip
//! handles' textures made ahead of their drain (`crate::mips`) and the
//! texture registry's reads (`crate::texevents`). One thread per queue
//! fell behind under driving bursts, and what it had not reached was then
//! done on the submitting thread, inside the frame's preparation.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{TrySendError, sync_channel};
use std::sync::{Arc, Mutex};

/// What became of a thing given to a pool.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Given {
    Queued,
    /// The queue holds its most: the caller does the work itself.
    Full,
    /// Every thread of the pool stopped.
    Stopped,
}

pub(crate) struct WorkPool<T> {
    to: std::sync::mpsc::SyncSender<T>,
    name: &'static str,
    workers: usize,
    stop_said: AtomicBool,
}

impl<T: Send + 'static> WorkPool<T> {
    /// Starts `workers` threads (named `name`, or `name-0`, `name-1`, ...
    /// for more than one) taking from one queue of at most `most` things
    /// (at least one). A panic of `work` is counted with `panicked` and the
    /// thread goes on with the next thing. `None`: no thread started.
    pub(crate) fn start(
        name: &'static str,
        workers: usize,
        most: usize,
        work: impl Fn(T) + Send + Sync + 'static,
        panicked: fn(),
    ) -> Option<WorkPool<T>> {
        Self::start_with(name, workers, most, || {}, work, panicked)
    }

    /// [`WorkPool::start`], each thread first running `init` (its
    /// placement, say).
    pub(crate) fn start_with(
        name: &'static str,
        workers: usize,
        most: usize,
        init: fn(),
        work: impl Fn(T) + Send + Sync + 'static,
        panicked: fn(),
    ) -> Option<WorkPool<T>> {
        let (to, from) = sync_channel::<T>(most.max(1));
        let from = Arc::new(Mutex::new(from));
        let work = Arc::new(work);
        let workers = workers.max(1);
        let mut started = 0;
        for i in 0..workers {
            let from = from.clone();
            let work = work.clone();
            let run = move || {
                larp_tracy::thread_name(name);
                init();
                let mut said = false;
                loop {
                    // One thread waits in the queue at a time; the lock is
                    // given up as soon as it has its thing.
                    let next = from.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok(thing) = next else { return };
                    if catch_unwind(AssertUnwindSafe(|| work(thing))).is_err() {
                        panicked();
                        if !std::mem::replace(&mut said, true) {
                            tracing::error!("{name}: its work panicked; it goes on with the next (said once; counted)");
                        }
                    }
                }
            };
            let thread = if workers == 1 { name.to_owned() } else { format!("{name}-{i}") };
            match std::thread::Builder::new().name(thread).spawn(run) {
                Ok(_) => started += 1,
                Err(e) => tracing::warn!(error = %e, "{name}: a thread less for its work"),
            }
        }
        if started == 0 {
            tracing::warn!("{name}: no thread of its own: its work is done by the callers");
            return None;
        }
        Some(WorkPool { to, name, workers: started, stop_said: AtomicBool::new(false) })
    }

    /// The threads that started.
    pub(crate) fn workers(&self) -> usize {
        self.workers
    }

    pub(crate) fn give(&self, thing: T) -> Given {
        match self.to.try_send(thing) {
            Ok(()) => Given::Queued,
            Err(TrySendError::Full(_)) => Given::Full,
            Err(TrySendError::Disconnected(_)) => {
                if !self.stop_said.swap(true, Relaxed) {
                    let name = self.name;
                    tracing::error!("{name}: its threads stopped: its work is left to the callers from here on (said once)");
                }
                Given::Stopped
            }
        }
    }
}

/// Threads for a pool of CPU work beside the title on a CPU of `logical`
/// logical processors: a quarter of them, 2 to 4 (2 on 4-8, 3 on 12, 4 on
/// 16 and more).
pub(crate) fn workers_for(logical: usize) -> usize {
    (logical / 4).clamp(2, 4)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    #[test]
    fn workers_scale_with_the_cpu_from_two_to_four() {
        assert_eq!(workers_for(1), 2);
        assert_eq!(workers_for(8), 2);
        assert_eq!(workers_for(12), 3);
        assert_eq!(workers_for(16), 4);
        assert_eq!(workers_for(64), 4);
    }

    #[test]
    fn every_thing_given_is_done_once_and_the_threads_share_the_queue() {
        static DONE: AtomicUsize = AtomicUsize::new(0);
        static BUSY: AtomicUsize = AtomicUsize::new(0);
        static MOST_BUSY: AtomicUsize = AtomicUsize::new(0);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        let pool = WorkPool::start(
            "test-workpool",
            4,
            64,
            move |n: usize| {
                let now = BUSY.fetch_add(1, Ordering::SeqCst) + 1;
                MOST_BUSY.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(20));
                record.lock().unwrap().push(n);
                BUSY.fetch_sub(1, Ordering::SeqCst);
                DONE.fetch_add(1, Ordering::SeqCst);
            },
            || {},
        )
        .expect("threads start");
        assert_eq!(pool.workers(), 4);
        let began = Instant::now();
        for n in 0..16 {
            assert_eq!(pool.give(n), Given::Queued);
        }
        while DONE.load(Ordering::SeqCst) < 16 {
            assert!(began.elapsed() < Duration::from_secs(10), "the pool stalled");
            std::thread::yield_now();
        }
        let mut seen = seen.lock().unwrap().clone();
        seen.sort_unstable();
        assert_eq!(seen, (0..16).collect::<Vec<_>>(), "each once");
        // More than one thread worked at a time (one thread alone: 320 ms).
        assert!(MOST_BUSY.load(Ordering::SeqCst) > 1, "the threads never overlapped");
    }

    #[test]
    fn a_full_queue_says_so_and_a_panic_is_counted_not_fatal() {
        static PANICS: AtomicUsize = AtomicUsize::new(0);
        static DONE: AtomicUsize = AtomicUsize::new(0);
        let gate = Arc::new(Mutex::new(()));
        let held = gate.lock().unwrap();
        let waits = gate.clone();
        let pool = WorkPool::start(
            "test-workpool-full",
            1,
            1,
            move |n: u32| {
                drop(waits.lock().unwrap_or_else(|e| e.into_inner()));
                if n == 0 {
                    panic!("test panic");
                }
                DONE.fetch_add(1, Ordering::SeqCst);
            },
            || {
                PANICS.fetch_add(1, Ordering::SeqCst);
            },
        )
        .expect("a thread starts");
        // The thread takes the first and blocks; one more fits the queue.
        assert_eq!(pool.give(0), Given::Queued);
        let began = Instant::now();
        loop {
            match pool.give(1) {
                Given::Queued => break,
                Given::Full => {}
                Given::Stopped => panic!("stopped"),
            }
            assert!(began.elapsed() < Duration::from_secs(10));
            std::thread::yield_now();
        }
        assert_eq!(pool.give(2), Given::Full);
        drop(held);
        while DONE.load(Ordering::SeqCst) < 1 {
            assert!(began.elapsed() < Duration::from_secs(10));
            std::thread::yield_now();
        }
        assert_eq!(PANICS.load(Ordering::SeqCst), 1);
    }
}
