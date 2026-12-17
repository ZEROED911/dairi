use super::{Feed, black_box, measure};

const DRAWS: usize = 5270;
const LISTS: usize = 512;
const BARRIERS: usize = 4000;
const CUTS: usize = 56;
const TABLE: usize = 8;
type Descriptor = [u64; 4];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Op {
    Transition {
        resource: u16,
        before: bool,
        after: bool,
    },
    Draw {
        pipeline: usize,
        table: usize,
    },
    Close(usize),
}

struct Frame {
    events: Vec<Op>,
    // A queue change or fence terminates the batch after this list.
    sync: Vec<bool>,
    descriptors: Vec<Descriptor>,
}

impl Frame {
    fn new(lists: usize, interleaved: bool) -> Self {
        let mut events = Vec::with_capacity(DRAWS + BARRIERS + lists);
        let mut sync = Vec::with_capacity(lists);
        let mut state = [false; 256];
        for list in 0..lists {
            let partition = |count| (list * count / lists)..((list + 1) * count / lists);
            let mut draws = partition(DRAWS).map(|id| Op::Draw {
                pipeline: (id / 7) % 117,
                table: (id * 73) % 1024,
            });
            for index in partition(BARRIERS) {
                let resource = index % state.len();
                let before = state[resource];
                state[resource] = !before;
                events.push(Op::Transition {
                    resource: resource as u16,
                    before,
                    after: !before,
                });
                if interleaved {
                    events.extend(draws.next());
                }
            }
            events.extend(draws);
            events.push(Op::Close(list));
            sync.push((list + 1) * CUTS / lists != list * CUTS / lists);
        }
        Self {
            events,
            sync,
            descriptors: (0..1024 * TABLE).map(|i| [i as u64; 4]).collect(),
        }
    }

    // Only consecutive distinct transitions issued together may form a
    // batch in this workload (the longest run is 10 of 256 resources).
    fn translate(&self, batch: bool, mut emit: impl FnMut(&[Op])) -> usize {
        let mut barriers = 0;
        let mut pending = self.events.as_slice();
        while let Some(op) = pending.first() {
            let mut len = 1;
            if matches!(op, Op::Transition { .. }) {
                barriers += 1;
                if batch {
                    while matches!(pending.get(len), Some(Op::Transition { .. })) {
                        len += 1;
                    }
                }
            }
            emit(&pending[..len]);
            pending = &pending[len..];
        }
        barriers
    }

    fn submit(&self, batch: bool, mut emit: impl FnMut(std::ops::Range<usize>, bool)) -> usize {
        let mut calls = 0;
        let mut start = 0;
        for (index, &sync) in self.sync.iter().enumerate() {
            if sync || !batch {
                emit(start..index + 1, sync);
                start = index + 1;
                calls += 1;
            }
        }
        assert_eq!(start, self.sync.len());
        calls
    }

    fn tables(&self, block: bool, out: &mut [Descriptor]) {
        let mut dst = out.as_chunks_mut::<TABLE>().0.iter_mut();
        for op in &self.events {
            if let Op::Draw { table, .. } = op {
                let src = &self.descriptors[table * TABLE..(table + 1) * TABLE];
                let table = dst.next().unwrap();
                if block {
                    table.copy_from_slice(src);
                } else {
                    for (slot, desc) in table.iter_mut().zip(src) {
                        *slot = *desc;
                    }
                }
            }
        }
        assert!(dst.next().is_none());
        black_box(out);
    }

    fn check(&self) {
        let mut expected = Vec::new();
        let mut actual = Vec::new();
        let before = self.translate(false, |ops| expected.extend_from_slice(ops));
        let after = self.translate(true, |ops| {
            let mut seen = [false; 256];
            for op in ops {
                if let Op::Transition { resource, .. } = op {
                    assert!(!std::mem::replace(&mut seen[*resource as usize], true));
                } else {
                    assert_eq!(ops.len(), 1);
                }
            }
            actual.extend_from_slice(ops);
        });
        assert_eq!(before, BARRIERS);
        assert_eq!(expected, self.events);
        assert_eq!(actual, expected);
        let order = |batch| {
            let mut lists = Vec::new();
            let mut ends = Vec::new();
            let calls = self.submit(batch, |range, sync| {
                lists.extend(range);
                if sync {
                    ends.push(lists.len());
                }
            });
            (calls, (lists, ends))
        };
        let (single, a) = order(false);
        let (merged, b) = order(true);
        assert_eq!(a, b);
        assert_eq!(a.0.len(), self.sync.len());
        assert_eq!(merged, CUTS);
        let mut tables = vec![[0; 4]; DRAWS * TABLE];
        let mut other = vec![[1; 4]; DRAWS * TABLE];
        self.tables(false, &mut tables);
        self.tables(true, &mut other);
        assert!(tables == other, "descriptor mismatch");
        println!(
            "draws={DRAWS} lists={single} execute_groups={merged} barrier_groups={before}->{after} descriptor_bytes={}",
            std::mem::size_of_val(&*tables)
        );
    }
}

pub(super) fn run(feed: &mut Feed) {
    let mut tables = vec![[0; 4]; DRAWS * TABLE];
    for interleaved in [false, true] {
        let shape = if interleaved {
            "interleaved"
        } else {
            "clustered"
        };
        let frame = Frame::new(LISTS, interleaved);
        println!("shape={shape}");
        frame.check();
        for batch in [false, true] {
            let variant = if batch { "grouped" } else { "single" };
            let barriers = || {
                frame.translate(batch, |ops| {
                    black_box(ops);
                })
            };
            let lists = || {
                frame.submit(batch, |range, sync| {
                    black_box((range, sync));
                })
            };
            measure(&format!("barriers/{variant}"), barriers);
            if !interleaved {
                measure(&format!("lists/{variant}"), lists);
                measure(&format!("descriptors/{variant}"), || {
                    frame.tables(batch, &mut tables)
                });
            }
            measure(&format!("prep/{shape}/{variant}"), || {
                let copies = feed.run(batch, false);
                frame.tables(batch, &mut tables);
                (copies, barriers(), lists())
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserve_every_draw_transition_table_and_sync() {
        for count in [400, 512, 760] {
            for mixed in [false, true] {
                let frame = Frame::new(count, mixed);
                frame.check();
                let calls = frame.translate(true, |_| {});
                if mixed {
                    assert!(calls > 3000);
                } else {
                    assert_eq!(calls, count);
                }
            }
        }
    }
}
