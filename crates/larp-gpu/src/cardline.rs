//! The card's line every 5 s: its busy time a frame by its own clock
//! ([`crate::cardzones::busy_take`]), the share of the frame that is, and
//! the CPU time the pieces it detiled saved: the pieces the card detiled
//! in those 5 s at the CPU's own measured time a piece
//! ([`crate::detile_gpu::cpu_us_a_piece`]).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// The card's detiled pieces at the last report.
static GPU_PIECES_THEN: AtomicU64 = AtomicU64::new(0);

/// The CPU microseconds saved since the start (the summary's
/// `card_cpu_saved_ms`).
static SAVED_US: AtomicU64 = AtomicU64::new(0);

/// Of `pieces` the card detiled, the CPU milliseconds saved at `us_a_piece`.
fn saved_ms(pieces: u64, us_a_piece: Option<f64>) -> f64 {
    us_a_piece.map_or(0.0, |us| pieces as f64 * us / 1e3)
}

/// The share of a frame the card was busy, in percent (0 without a frame
/// time).
fn busy_pct(card_ms: f64, frame_ms: f64) -> f64 {
    if frame_ms > 0.0 { card_ms / frame_ms * 100.0 } else { 0.0 }
}

/// The summary's `card_cpu_saved_ms`.
pub(crate) fn saved_ms_total() -> u64 {
    SAVED_US.load(Relaxed) / 1000
}

/// The line, at each report (every 5 s, every build).
pub(crate) fn report(busy: Option<crate::cardzones::Busy>) {
    let boost = crate::imageboost::report(busy);
    let pieces_now = crate::detile_gpu::totals()[crate::detile_gpu::GPU];
    let pieces = pieces_now.saturating_sub(GPU_PIECES_THEN.swap(pieces_now, Relaxed));
    let us_a_piece = crate::detile_gpu::cpu_us_a_piece();
    let saved = saved_ms(pieces, us_a_piece);
    SAVED_US.fetch_add((saved * 1e3) as u64, Relaxed);
    let Some(b) = busy else {
        tracing::info!(
            cpu_saved_ms = format_args!("{saved:.1}"),
            gpu_detiles = pieces,
            boost,
            "card: the last 5 s (its clock is off: DAIRI_CARD_MS=0 or no frame)"
        );
        return;
    };
    let card_ms = b.card_ms();
    tracing::info!(
        card_ms = format_args!("{card_ms:.2}"),
        frame_ms = format_args!("{:.2}", b.frame_ms),
        card_pct = format_args!("{:.0}", busy_pct(card_ms, b.frame_ms)),
        cpu_saved_ms = format_args!("{saved:.1}"),
        gpu_detiles = pieces,
        cpu_us_a_piece = format_args!("{:.2}", us_a_piece.unwrap_or(0.0)),
        boost,
        "card: the last 5 s (busy a frame by its own clock, CPU time its detiles saved, the image boost's rung)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cpu_time_saved_is_the_cards_pieces_at_the_cpus_measured_time() {
        assert_eq!(saved_ms(0, Some(1.5)), 0.0);
        assert_eq!(saved_ms(1000, None), 0.0);
        assert!((saved_ms(2000, Some(1.25)) - 2.5).abs() < 1e-9);
    }

    #[test]
    fn the_cards_share_of_a_frame() {
        assert_eq!(busy_pct(10.0, 0.0), 0.0);
        assert!((busy_pct(12.5, 50.0) - 25.0).abs() < 1e-9);
    }
}
