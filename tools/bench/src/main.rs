//! Deterministic CPU replay. Only heap admission, texture copies and inflate
//! run production code. Queue calls and GPU memory are simulated.
use std::hint::black_box;
use std::time::Instant;

mod codecs;
mod frame;

// Compile the real admission and cut logic without the renderer. The mock
// completion clock is advanced only by this single-threaded replay.
#[rustfmt::skip]
#[allow(dead_code)]
#[path = "../../../crates/larp-gpu/src/heapfeed/direct.rs"]
mod direct;

mod host {
    use std::sync::atomic::{AtomicU64, Ordering};
    static FINISHED: AtomicU64 = AtomicU64::new(0);
    pub fn finished() -> u64 {
        FINISHED.load(Ordering::Acquire)
    }
    pub fn complete(number: u64) {
        FINISHED.store(number, Ordering::Release);
    }
}

fn pattern(len: usize) -> Vec<u8> {
    let mut seed = 0x291e_c247_u32;
    (0..len)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect()
}

fn measure<T>(label: &str, mut work: impl FnMut() -> T) {
    black_box(work());
    if std::env::args().nth(1).as_deref() == Some("--check") {
        return;
    }
    let mut samples = [0u128; 101];
    for sample in &mut samples {
        let start = Instant::now();
        black_box(work());
        *sample = start.elapsed().as_nanos();
    }
    samples.sort_unstable();
    println!(
        "{label:<33} median_us={:.3} p95_us={:.3} max_us={:.3}",
        samples[50] as f64 / 1000.,
        samples[95] as f64 / 1000.,
        samples[100] as f64 / 1000.
    );
}

const SENDS: usize = 35;
const STRIPE: usize = 64 << 10;
const BYTES: usize = SENDS * STRIPE;

struct Feed {
    src: Vec<u8>,
    staging: Vec<u8>,
    card: Vec<u8>,
}

fn cut() {
    let number = direct::cut_now() + 1;
    let epoch = direct::cut_locked(number);
    direct::wait_written(epoch);
    direct::executed(number);
}

impl Feed {
    fn new() -> Self {
        direct::start(BYTES);
        direct::sent([(0, BYTES as u64)].into_iter(), 1);
        cut();
        host::complete(1);
        Self {
            src: pattern(BYTES),
            staging: vec![0; STRIPE],
            card: vec![0; BYTES],
        }
    }

    fn run(&mut self, mapped: bool, busy: bool) -> usize {
        let mut copies = 0;
        for (i, (src, dst)) in self
            .src
            .as_chunks::<STRIPE>()
            .0
            .iter()
            .zip(self.card.as_chunks_mut::<STRIPE>().0.iter_mut())
            .enumerate()
        {
            let from = i * STRIPE;
            let to = from + STRIPE;
            if mapped && direct::may(from, to) {
                let _order = direct::write_order();
                let epoch = direct::writing(1);
                direct::wrote(from, to);
                dst.copy_from_slice(src);
                direct::written(epoch, 1);
            } else {
                if mapped {
                    direct::queued(from, to);
                }
                self.staging.copy_from_slice(src);
                // Opaque handoff keeps both copies in the generated code.
                dst.copy_from_slice(black_box(&self.staging));
                if mapped {
                    direct::sent(
                        [(from as u64, STRIPE as u64)].into_iter(),
                        direct::cut_now() + 1,
                    );
                }
                copies += 1;
            }
            cut();
            if !busy {
                host::complete(direct::cut_now());
            }
        }
        host::complete(direct::cut_now());
        black_box(&self.card);
        copies
    }

    fn check(&mut self, mapped: bool, busy: bool) {
        // Every stripe changes on each validation run. Stale output must fail.
        for byte in &mut self.src {
            *byte = !*byte;
        }
        let copies = self.run(mapped, busy);
        assert!(self.src == self.card, "heap mismatch");
        if !mapped {
            assert_eq!(copies, SENDS);
        }
        if mapped && !busy {
            assert_eq!(copies, 0);
        }
        println!(
            "heap mapped={mapped} busy={busy} staged_sends={copies} extra_copy_bytes={}",
            copies * STRIPE
        );
    }
}

fn main() {
    assert!(
        std::env::args().len() == 1
            || (std::env::args().len() == 2
                && std::env::args().nth(1).as_deref() == Some("--check")),
        "usage: dairi-replay [--check]"
    );
    println!(
        "Synthetic CPU replay, times exclude generation and validation. No GPU or rendered pixels."
    );
    let mut feed = Feed::new();
    for (label, mapped, busy) in [
        ("staged", false, false),
        ("mapped_idle", true, false),
        ("mapped_busy", true, true),
    ] {
        feed.check(mapped, busy);
        measure(&format!("heap/{label}"), || feed.run(mapped, busy));
    }
    frame::run(&mut feed);
    codecs::run();
    println!("Replay checks passed");
}
