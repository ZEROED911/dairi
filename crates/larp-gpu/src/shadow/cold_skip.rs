//! Refreshes of host copies that pass over title memory nothing was written in
//! (`LARP_COLD_SKIP=0` disables, `LARP_COLD_SKIP=alt` alternates; on by default).
//!
//! A refresh walks every 64 KiB page of its range and compares the asking the
//! copy last took the page at with the asking that last found it written
//! (`crate::shadow::Shadow::copy_stale`). A large copy that many submissions
//! refresh is walked whole each time, mostly to find nothing.
//!
//! Each journal shard keeps, per 2 MiB chunk (`CHUNK_PAGES` 64 KiB pages,
//! aligned inside each 64 MiB shard), a monotonic mark of its last write note.
//! A copy keeps per chunk the mark seen when a walk of the whole chunk left
//! every page [`fresh`]. While that mark has not moved, no page of the chunk
//! can be stale, so the chunk is skipped in O(1).

use std::ops::Range;

/// Pages of a chunk: 2 MiB of 64 KiB pages.
pub(crate) const CHUNK_PAGES: usize = 32;

/// `LARP_COLD_SKIP`: 0 off, 1 on (default), 2 alternating (`alt`).
pub(crate) fn mode() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        let val = std::env::var("LARP_COLD_SKIP").ok();
        match val.as_deref().map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("0" | "false" | "off" | "no") => 0,
            Some("alt") => 2,
            _ => 1,
        }
    })
}

/// Whether a page taken at asking `taken` (0: never) holds its last write,
/// found at asking `write` (0: none).
pub(crate) fn fresh(taken: u64, write: u64) -> bool {
    taken != 0 && write <= taken
}

/// Pages of a stripe: the 64 MiB of address space a journal shard's lock
/// covers at once (`crate::watch` `JOURNAL_PAGE_STRIPE_SHIFT`).
const STRIPE_PAGES: usize = 1024;
/// Chunks of a stripe.
const STRIPE_CHUNKS: usize = STRIPE_PAGES / CHUNK_PAGES;

/// A stripe's written pages and chunk marks, flat: page `i` of the stripe at
/// `pages[i]` (0: none), chunk `c` at `marks[c]` (0: none).
struct Stripe {
    index: usize,
    pages: Box<[u64]>,
    marks: [u64; STRIPE_CHUNKS],
}

/// A journal shard's written pages (`page -> asking`) together with per-2 MiB
/// chunk write marks when `LARP_COLD_SKIP` is active.
///
/// Kept per 64 MiB stripe in flat arrays (8 KiB of pages and 256 bytes of
/// marks a stripe the title wrote in), found by a binary search of the
/// shard's few stripes, the last one used first. They were two ordered maps
/// of every page ever written, which never shrink: each note under the
/// shard's write lock walked a tree of all of them.
pub(crate) struct Written {
    stripes: Vec<Stripe>,
    /// The stripe noted last, an index of `stripes`.
    last: usize,
    notes: u64,
}

impl Written {
    /// Creates an empty journal shard.
    pub(crate) const fn new() -> Self {
        Written {
            stripes: Vec::new(),
            last: 0,
            notes: 0,
        }
    }

    /// Notes `page` found written at `asking`, returning any prior asking.
    pub(crate) fn insert(&mut self, page: usize, asking: u64) -> Option<u64> {
        self.note(page, asking, mode() != 0)
    }

    /// The asking `page` was last found written at, if any.
    #[cfg(test)]
    pub(crate) fn asking(&self, page: usize) -> Option<u64> {
        let i = self.stripes.binary_search_by_key(&(page / STRIPE_PAGES), |s| s.index).ok()?;
        let w = self.stripes[i].pages[page % STRIPE_PAGES];
        (w != 0).then_some(w)
    }

    /// Clears tracked pages and chunk marks overlapping `[first, last)` in tests.
    #[cfg(test)]
    pub(crate) fn clear_range(&mut self, first: usize, last: usize) {
        if first >= last {
            return;
        }
        let (chunk_lo, chunk_hi) = (first / CHUNK_PAGES, last.div_ceil(CHUNK_PAGES));
        for st in &mut self.stripes {
            let base = st.index * STRIPE_PAGES;
            for page in first.max(base)..last.min(base + STRIPE_PAGES) {
                st.pages[page - base] = 0;
            }
            for c in 0..STRIPE_CHUNKS {
                let chunk = base / CHUNK_PAGES + c;
                if (chunk_lo..chunk_hi).contains(&chunk) {
                    st.marks[c] = 0;
                }
            }
        }
    }

    /// The stripe of index `index`, made if new.
    fn stripe(&mut self, index: usize) -> &mut Stripe {
        if self.stripes.get(self.last).is_none_or(|s| s.index != index) {
            self.last = match self.stripes.binary_search_by_key(&index, |s| s.index) {
                Ok(i) => i,
                Err(i) => {
                    self.stripes.insert(
                        i,
                        Stripe {
                            index,
                            pages: vec![0; STRIPE_PAGES].into_boxed_slice(),
                            marks: [0; STRIPE_CHUNKS],
                        },
                    );
                    i
                }
            };
        }
        &mut self.stripes[self.last]
    }

    fn note(&mut self, page: usize, asking: u64, mark: bool) -> Option<u64> {
        let notes = if mark {
            self.notes += 1;
            Some(self.notes)
        } else {
            None
        };
        let st = self.stripe(page / STRIPE_PAGES);
        let i = page % STRIPE_PAGES;
        if let Some(n) = notes {
            st.marks[i / CHUNK_PAGES] = n;
        }
        let prior = std::mem::replace(&mut st.pages[i], asking);
        (prior != 0).then_some(prior)
    }

    /// Whether a page of `[first, last)` written `(page, asking)` meets
    /// `pred`, asked in page order until one does.
    pub(crate) fn any_in(&self, first: usize, last: usize, mut pred: impl FnMut(usize, u64) -> bool) -> bool {
        if first >= last {
            return false;
        }
        let (lo, hi) = (first / STRIPE_PAGES, (last - 1) / STRIPE_PAGES);
        let from = self.stripes.partition_point(|s| s.index < lo);
        self.stripes[from..].iter().take_while(|s| s.index <= hi).any(|st| {
            let base = st.index * STRIPE_PAGES;
            let (a, b) = (first.max(base) - base, last.min(base + STRIPE_PAGES) - base);
            st.pages[a..b].iter().enumerate().any(|(i, &w)| w != 0 && pred(base + a + i, w))
        })
    }

    /// Appends `[first, last)` written `(page, asking)` entries into `out` and,
    /// when `marks` is `Some`, appends the covering `(chunk, mark)` pairs, both
    /// in order.
    pub(crate) fn extend_noted(
        &self,
        first: usize,
        last: usize,
        mut marks: Option<&mut Vec<(usize, u64)>>,
        out: &mut Vec<(usize, u64)>,
    ) {
        if first >= last {
            return;
        }
        let (lo, hi) = (first / STRIPE_PAGES, (last - 1) / STRIPE_PAGES);
        let (chunk_lo, chunk_hi) = (first / CHUNK_PAGES, last.div_ceil(CHUNK_PAGES));
        let from = self.stripes.partition_point(|s| s.index < lo);
        for st in self.stripes[from..].iter().take_while(|s| s.index <= hi) {
            let base = st.index * STRIPE_PAGES;
            if let Some(marks) = marks.as_deref_mut() {
                let first_chunk = base / CHUNK_PAGES;
                let (a, b) = (chunk_lo.max(first_chunk), chunk_hi.min(first_chunk + STRIPE_CHUNKS));
                marks.extend(
                    (a..b)
                        .map(|chunk| (chunk, st.marks[chunk - first_chunk]))
                        .filter(|&(_, m)| m != 0),
                );
            }
            let (a, b) = (first.max(base) - base, last.min(base + STRIPE_PAGES) - base);
            out.extend(
                st.pages[a..b]
                    .iter()
                    .enumerate()
                    .filter(|&(_, &w)| w != 0)
                    .map(|(i, &w)| (base + a + i, w)),
            );
        }
    }
}

/// A map of pages to `T` kept as [`Written`] keeps its pages: flat 64 MiB
/// stripes found by a binary search, the last one used first. A page holds
/// a value when its slot is not `T::default()` (the values put in never
/// are).
pub(crate) struct Striped<T> {
    stripes: Vec<(usize, Box<[T]>)>,
    last: usize,
}

impl<T: Copy + Default + PartialEq> Striped<T> {
    pub(crate) const fn new() -> Self {
        Striped { stripes: Vec::new(), last: 0 }
    }

    fn find(&self, index: usize) -> Option<usize> {
        if self.stripes.get(self.last).is_some_and(|s| s.0 == index) {
            return Some(self.last);
        }
        self.stripes.binary_search_by_key(&index, |s| s.0).ok()
    }

    /// The value at `page`, to change in place, if it holds one.
    pub(crate) fn get_mut(&mut self, page: usize) -> Option<&mut T> {
        let i = self.find(page / STRIPE_PAGES)?;
        self.last = i;
        let v = &mut self.stripes[i].1[page % STRIPE_PAGES];
        (*v != T::default()).then_some(v)
    }

    /// Puts `value` at `page`.
    pub(crate) fn insert(&mut self, page: usize, value: T) {
        let index = page / STRIPE_PAGES;
        let i = match self.find(index) {
            Some(i) => i,
            None => {
                let i = self.stripes.partition_point(|s| s.0 < index);
                self.stripes.insert(i, (index, vec![T::default(); STRIPE_PAGES].into_boxed_slice()));
                i
            }
        };
        self.last = i;
        self.stripes[i].1[page % STRIPE_PAGES] = value;
    }

    /// Forgets the values of `[first, last)`.
    #[cfg(test)]
    pub(crate) fn clear_range(&mut self, first: usize, last: usize) {
        for (index, slots) in &mut self.stripes {
            let base = *index * STRIPE_PAGES;
            for page in first.max(base)..last.min(base + STRIPE_PAGES) {
                slots[page - base] = T::default();
            }
        }
    }

    /// The pages of `[first, last)` holding values, in order.
    pub(crate) fn range(&self, first: usize, last: usize) -> impl Iterator<Item = (usize, &T)> {
        let (lo, hi) = (first / STRIPE_PAGES, last.saturating_sub(1) / STRIPE_PAGES);
        let from = if first < last { self.stripes.partition_point(|s| s.0 < lo) } else { self.stripes.len() };
        self.stripes[from..].iter().take_while(move |s| s.0 <= hi).flat_map(move |(index, slots)| {
            let base = index * STRIPE_PAGES;
            let (a, b) = (first.max(base) - base, last.min(base + STRIPE_PAGES) - base);
            slots[a..b]
                .iter()
                .enumerate()
                .filter(|(_, v)| **v != T::default())
                .map(move |(i, v)| (base + a + i, v))
        })
    }
}

/// Pages `[first, last]` split at 2 MiB chunk boundaries.
pub(crate) fn spans(first: usize, last: usize) -> impl Iterator<Item = Range<usize>> {
    (first / CHUNK_PAGES..=last / CHUNK_PAGES).map(move |chunk| {
        (chunk * CHUNK_PAGES).max(first)..((chunk + 1) * CHUNK_PAGES).min(last + 1)
    })
}

/// Per-chunk verification cursor for a single `copy_stale` pass.
pub(crate) struct Chunks<'a> {
    pages: Range<usize>,
    verified: &'a mut Vec<u64>,
    marks: &'a [(usize, u64)],
}

impl<'a> Chunks<'a> {
    /// Initializes a chunk cursor over `pages` using `verified` and journal `marks`.
    pub(crate) fn new(
        verified: &'a mut Vec<u64>,
        pages: Range<usize>,
        marks: &'a [(usize, u64)],
    ) -> Self {
        let count = pages
            .end
            .div_ceil(CHUNK_PAGES)
            .saturating_sub(pages.start / CHUNK_PAGES);
        verified.resize(count, 0);
        Chunks {
            pages,
            verified,
            marks,
        }
    }

    fn of(&self, page: usize) -> (usize, u64) {
        let chunk = page / CHUNK_PAGES;
        let mark = self
            .marks
            .binary_search_by_key(&chunk, |m| m.0)
            .map_or(0, |i| self.marks[i].1);
        (chunk.saturating_sub(self.pages.start / CHUNK_PAGES), mark)
    }

    /// True if every page of `span` was verified fresh and its chunk mark has
    /// not advanced since.
    pub(crate) fn unchanged(&self, span: &Range<usize>) -> bool {
        let (at, mark) = self.of(span.start);
        self.verified.get(at).is_some_and(|&v| v != 0 && mark < v)
    }

    /// Records completion of `span`: stores `mark + 1` if all pages in the
    /// copy's slice of this chunk were walked and left fresh.
    pub(crate) fn walked(&mut self, span: &Range<usize>, all_fresh: bool) {
        let chunk = span.start / CHUNK_PAGES;
        let whole = span.start <= (chunk * CHUNK_PAGES).max(self.pages.start)
            && span.end >= ((chunk + 1) * CHUNK_PAGES).min(self.pages.end);
        if all_fresh && whole {
            let (at, mark) = self.of(span.start);
            if let Some(slot) = self.verified.get_mut(at) {
                *slot = mark + 1;
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::single_range_in_vec_init)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct Rig {
        pages: Range<usize>,
        copied: Vec<u64>,
        verified: Vec<u64>,
        written: Written,
        asked: u64,
    }

    type Walk = (Vec<Range<usize>>, usize);

    impl Rig {
        fn new(base: usize, pages: usize) -> Self {
            Rig {
                pages: base..base + pages,
                copied: vec![0; pages],
                verified: Vec::new(),
                written: Written::new(),
                asked: 0,
            }
        }

        fn ask(&mut self) -> u64 {
            self.asked += 1;
            self.asked
        }

        fn write(&mut self, page: usize) {
            let asking = self.ask();
            self.written.note(page, asking, true);
        }

        fn refresh(&mut self, first: usize, last: usize, skip: bool) -> Walk {
            let now = self.ask();
            self.refresh_at(now, first, last, skip, |_| true)
        }

        fn refresh_at(
            &mut self,
            now: u64,
            first: usize,
            last: usize,
            skip: bool,
            whole: impl Fn(usize) -> bool,
        ) -> Walk {
            let mut marks = Vec::new();
            let mut noted = Vec::new();
            self.written
                .extend_noted(first, last + 1, skip.then_some(&mut marks), &mut noted);
            let written: BTreeMap<_, _> = noted.into_iter().collect();
            let mut chunks =
                skip.then(|| Chunks::new(&mut self.verified, self.pages.clone(), &marks));
            let (mut runs, mut run, mut passed) = (Vec::new(), None, 0);
            for span in spans(first, last) {
                if chunks.as_ref().is_some_and(|c| c.unchanged(&span)) {
                    runs.extend(run.take().map(|a| a..span.start));
                    passed += span.len();
                    continue;
                }
                let mut all_fresh = true;
                for page in span.clone() {
                    let write = written.get(&page).copied().unwrap_or(0);
                    let at = &mut self.copied[page - self.pages.start];
                    if !fresh(*at, write) {
                        if whole(page) {
                            *at = now;
                        }
                        all_fresh &= fresh(*at, write);
                        run.get_or_insert(page);
                    } else {
                        runs.extend(run.take().map(|a| a..page));
                    }
                }
                if let Some(chunks) = chunks.as_mut() {
                    chunks.walked(&span, all_fresh);
                }
            }
            runs.extend(run.map(|a| a..last + 1));
            (runs, passed)
        }
    }

    #[test]
    fn spans_are_cut_where_chunks_begin() {
        assert_eq!(spans(5, 5).collect::<Vec<_>>(), [5..6]);
        assert_eq!(
            spans(31, 64).collect::<Vec<_>>(),
            [31..32, 32..64, 64..65]
        );
    }

    #[test]
    fn the_first_walk_takes_all_and_the_next_passes_over_all() {
        let mut r = Rig::new(40, 100);
        assert_eq!(r.refresh(40, 139, true), (vec![40..140], 0));
        assert_eq!(r.refresh(40, 139, true), (vec![], 100));
    }

    #[test]
    fn a_write_has_its_chunk_walked_and_no_other() {
        let mut r = Rig::new(0, 128);
        r.refresh(0, 127, true);
        r.write(70);
        assert_eq!(r.refresh(0, 127, true), (vec![70..71], 96));
        assert_eq!(r.refresh(0, 127, true), (vec![], 128));
    }

    #[test]
    fn a_chunk_walked_in_part_is_not_remembered() {
        let mut r = Rig::new(0, 64);
        r.refresh(0, 39, true);
        assert_eq!(r.refresh(0, 63, true), (vec![40..64], 32));
    }

    #[test]
    fn a_page_taken_in_part_keeps_its_chunk_walked() {
        let mut r = Rig::new(0, 32);
        let now = r.ask();
        r.refresh_at(now, 0, 31, true, |p| p != 5);
        assert_eq!(r.refresh(0, 31, true), (vec![5..6], 0));
    }

    #[test]
    fn a_write_numbered_after_the_standing_asking_keeps_its_chunk_walked() {
        let mut r = Rig::new(0, 32);
        r.refresh(0, 31, true);
        let standing = r.ask();
        r.write(3);
        for _ in 0..2 {
            assert_eq!(
                r.refresh_at(standing, 0, 31, true, |_| true),
                (vec![3..4], 0)
            );
        }
        assert_eq!(r.refresh(0, 31, true), (vec![3..4], 0));
        assert_eq!(r.refresh(0, 31, true), (vec![], 32));
    }

    #[test]
    fn a_passed_over_chunk_ends_a_run_where_it_starts() {
        let mut r = Rig::new(0, 96);
        r.refresh(32, 63, true);
        assert_eq!(r.refresh(0, 95, true), (vec![0..32, 64..96], 32));
    }

    #[test]
    fn the_same_runs_with_and_without_the_skip() {
        let (mut on, mut off) = (Rig::new(17, 300), Rig::new(17, 300));
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = move |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n as u64) as usize
        };
        let (mut standing, mut passed) = (None, 0);
        for _ in 0..20_000 {
            match next(8) {
                0 | 1 => {
                    let p = 17 + next(300);
                    on.write(p);
                    off.write(p);
                }
                2 => {
                    let asking = on.ask();
                    assert_eq!(asking, off.ask());
                    standing = Some(asking);
                }
                3 => standing = None,
                _ => {
                    let a = 17 + next(300);
                    let b = (a + next(200)).min(316);
                    let new = on.ask();
                    assert_eq!(new, off.ask());
                    let now = standing.unwrap_or(new);
                    let (head, tail) = (next(2) == 0, next(2) == 0);
                    let whole = move |p| !(p == a && head || p == b && tail);
                    let (runs_on, skipped) = on.refresh_at(now, a, b, true, whole);
                    let (runs_off, none) = off.refresh_at(now, a, b, false, whole);
                    assert_eq!(runs_on, runs_off);
                    assert_eq!(on.copied, off.copied);
                    assert_eq!(none, 0);
                    passed += skipped;
                }
            }
        }
        assert!(passed > 0);
    }

    #[test]
    fn every_note_moves_its_chunks_mark_and_none_while_off() {
        let mut w = Written::new();
        w.note(3, 9, false);
        let mut marks = Vec::new();
        let mut noted = Vec::new();
        w.extend_noted(0, 64, Some(&mut marks), &mut noted);
        assert_eq!(noted, [(3, 9)]);
        assert!(marks.is_empty());
        w.note(3, 9, true);
        w.note(33, 9, true);
        noted.clear();
        w.extend_noted(0, 64, Some(&mut marks), &mut noted);
        assert_eq!(marks, [(0, 1), (1, 2)]);
        w.note(3, 9, true);
        marks.clear();
        noted.clear();
        w.extend_noted(0, 32, Some(&mut marks), &mut noted);
        assert_eq!(marks, [(0, 3)]);
        assert_eq!(w.asking(33), Some(9));
        assert_eq!(w.asking(34), None);
    }

    /// Pages across stripes, notes out of order, ranges cut anywhere: the
    /// flat stripes give what an ordered map of every note gives.
    #[test]
    fn the_stripes_answer_as_an_ordered_map_does() {
        let mut w = Written::new();
        let mut pages: BTreeMap<usize, u64> = BTreeMap::new();
        let mut marks: BTreeMap<usize, u64> = BTreeMap::new();
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n as u64) as usize
        };
        let mut notes = 0;
        for asking in 1..20_000u64 {
            // Five stripes far apart, as a shard's are (64 shards apart).
            let page = [3usize, 67, 131, 4096, 70_000][next(5)] * STRIPE_PAGES + next(STRIPE_PAGES);
            let mark = next(4) != 0;
            assert_eq!(w.note(page, asking, mark), pages.insert(page, asking));
            if mark {
                notes += 1;
                marks.insert(page / CHUNK_PAGES, notes);
            }
            if asking % 97 == 0 {
                let a = page.saturating_sub(next(3000));
                let b = page + next(3000);
                let (mut got_marks, mut got) = (Vec::new(), Vec::new());
                w.extend_noted(a, b, Some(&mut got_marks), &mut got);
                let want: Vec<_> = pages.range(a..b).map(|(&p, &v)| (p, v)).collect();
                let want_marks: Vec<_> =
                    marks.range(a / CHUNK_PAGES..b.div_ceil(CHUNK_PAGES)).map(|(&c, &m)| (c, m)).collect();
                assert_eq!(got, want);
                assert_eq!(got_marks, want_marks);
                let past = asking.saturating_sub(500);
                assert_eq!(w.any_in(a, b, |_, v| v > past), want.iter().any(|&(_, v)| v > past));
            }
        }
    }

    /// The paged map answers as an ordered map of the same values.
    #[test]
    fn a_striped_map_answers_as_an_ordered_map_does() {
        let mut striped: Striped<(u64, u64, u16)> = Striped::new();
        let mut map: BTreeMap<usize, (u64, u64, u16)> = BTreeMap::new();
        let mut x: u64 = 0x1234_5678_9abc_def1;
        let mut next = move |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n as u64) as usize
        };
        for now in 1..10_000u64 {
            let page = [5usize, 69, 2000][next(3)] * STRIPE_PAGES + next(STRIPE_PAGES);
            match next(3) {
                0 => {
                    if let (Some(a), Some(b)) = (striped.get_mut(page), map.get_mut(&page)) {
                        assert_eq!(*a, *b);
                        a.2 |= 1 << (now % 16);
                        b.2 |= 1 << (now % 16);
                    } else {
                        assert_eq!(striped.get_mut(page).is_none(), !map.contains_key(&page));
                    }
                }
                _ => {
                    let v = (now, now / 2, (now % 16) as u16);
                    striped.insert(page, v);
                    map.insert(page, v);
                }
            }
            if now % 50 == 0 {
                let (a, b) = (page.saturating_sub(next(2500)), page + next(2500));
                let got: Vec<_> = striped.range(a, b).map(|(p, v)| (p, *v)).collect();
                let want: Vec<_> = map.range(a..b).map(|(&p, &v)| (p, v)).collect();
                assert_eq!(got, want);
            }
        }
        assert_eq!(striped.range(7, 7).count(), 0);
        let before = striped.range(0, usize::MAX).count();
        striped.clear_range(5 * STRIPE_PAGES, 6 * STRIPE_PAGES);
        let removed: Vec<usize> = map.range(5 * STRIPE_PAGES..6 * STRIPE_PAGES).map(|(&p, _)| p).collect();
        assert_eq!(striped.range(0, usize::MAX).count(), before - removed.len());
    }

    /// `cargo test --release -p larp-gpu --lib cold_skip -- --ignored --nocapture`:
    /// nanoseconds a note, the ordered map of every page written against the
    /// flat stripes, with the pages of 4 GiB of title memory written.
    #[test]
    #[ignore = "a timing, not a check"]
    fn timing_of_notes() {
        let pages = 65_536usize;
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        let order: Vec<usize> = (0..1_000_000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x % pages as u64) as usize
            })
            .collect();
        let started = std::time::Instant::now();
        let (mut map, mut map_marks) = (BTreeMap::new(), BTreeMap::new());
        for (n, &p) in order.iter().enumerate() {
            map_marks.insert(p / CHUNK_PAGES, n as u64);
            std::hint::black_box(map.insert(p, n as u64 + 1));
        }
        let before = started.elapsed().as_nanos() as f64 / order.len() as f64;
        let started = std::time::Instant::now();
        let mut w = Written::new();
        for (n, &p) in order.iter().enumerate() {
            std::hint::black_box(w.note(p, n as u64 + 1, true));
        }
        let now = started.elapsed().as_nanos() as f64 / order.len() as f64;
        println!("a note: ordered maps {before:.1} ns, flat stripes {now:.1} ns");
    }
}
