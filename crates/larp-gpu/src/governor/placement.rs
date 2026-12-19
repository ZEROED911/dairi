// SPDX-License-Identifier: GPL-3.0-or-later
use super::ThreadSample;
use std::collections::HashSet;
use std::mem::size_of;
use std::os::windows::io::AsRawHandle;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::SystemInformation::{
    CpuSetInformation, GROUP_AFFINITY, GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION,
};
use windows_sys::Win32::System::Threading::{
    GetActiveProcessorGroupCount, GetCurrentProcess, GetProcessAffinityMask,
    GetProcessDefaultCpuSets, GetThreadGroupAffinity, GetThreadSelectedCpuSets,
    SetThreadSelectedCpuSets,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Core {
    group: u16,
    index: u8,
}

#[derive(Clone, Copy, Debug)]
struct Processor {
    core: Core,
    id: u32,
    index: u8,
    cache: u8,
    class: u8,
}

#[derive(Default)]
pub(super) struct Thread {
    hot: u8,
    cool: u8,
    heavy: bool,
    selected: Option<Processor>,
}

impl Thread {
    pub(super) fn sample(&mut self, cpu_us: u64, wall_us: u64) {
        let load = cpu_us.saturating_mul(100) / wall_us.max(1);
        self.hot = if load >= 45 {
            self.hot.saturating_add(1)
        } else {
            0
        };
        self.cool = if load <= 20 {
            self.cool.saturating_add(1)
        } else {
            0
        };
        self.heavy = self.hot >= 3 || self.heavy && self.cool < 4;
    }
}

pub(super) struct Topology {
    processors: Vec<Processor>,
    refresh: Instant,
    occupied: HashSet<Core>,
    candidates: Vec<(usize, GROUP_AFFINITY, usize)>,
}

impl Topology {
    pub(super) fn new() -> Option<Self> {
        let free = std::env::var("LARP_CORES").is_ok_and(|mode| mode.trim() == "free");
        (!free && crate::enabled_by_default("DAIRI_TITLE_PHYSICAL_CORES")).then(|| Self {
            processors: Vec::new(),
            refresh: Instant::now(),
            occupied: HashSet::new(),
            candidates: Vec::new(),
        })
    }

    pub(super) fn place(&mut self, threads: &mut [Option<ThreadSample>], now: Instant) -> usize {
        if now >= self.refresh {
            if let Some(processors) = processors() {
                self.processors = processors;
            }
            self.refresh = now + Duration::from_secs(1);
        }
        self.occupied.clear();
        self.candidates.clear();
        // Honor existing selections before giving any new thread a core.
        for (index, thread) in threads.iter_mut().enumerate() {
            let Some(thread) = thread.as_mut().filter(|t| t.title) else {
                continue;
            };
            let state = &mut thread.placement;
            if !state.heavy && state.selected.is_none() {
                continue;
            }
            let handle = thread.handle.as_raw_handle();
            let Some((affinity, selection)) = restrictions(handle) else {
                if let Some(old) = state.selected {
                    self.occupied.insert(old.core);
                }
                continue;
            };
            if let Some(old) = state
                .selected
                .take()
                .filter(|old| selection == Some(old.id))
            {
                let valid = state.heavy
                    && allowed(old, affinity)
                    && self.processors.iter().any(|p| p.id == old.id);
                if valid || !set(handle, None) {
                    self.occupied.insert(old.core);
                    state.selected = Some(old);
                    continue;
                }
            } else if selection.is_some() {
                if state.heavy
                    && let Some(cpu) = self.processors.iter().find(|p| Some(p.id) == selection)
                {
                    self.occupied.insert(cpu.core);
                }
                continue;
            }
            if state.heavy {
                self.candidates.push((index, affinity, 0));
            }
        }
        // SMT siblings and unavailable CPU sets inflate the raw mask width.
        // Rank by real choices after accounting for existing selections.
        let mut available = HashSet::new();
        for (_, affinity, choices) in &mut self.candidates {
            *choices = core_choices(&self.processors, *affinity, &self.occupied, &mut available);
        }
        self.candidates.sort_unstable_by_key(|(index, _, choices)| (*choices, *index));
        for &(index, affinity, _) in &self.candidates {
            let thread = threads[index].as_mut().unwrap();
            if let Some(cpu) = choose(&self.processors, affinity, &self.occupied)
                && set(thread.handle.as_raw_handle(), Some(cpu.id))
            {
                self.occupied.insert(cpu.core);
                thread.placement.selected = Some(cpu);
            }
        }
        threads
            .iter()
            .flatten()
            .filter(|t| t.placement.selected.is_some())
            .count()
    }
}

fn allowed(cpu: Processor, mask: GROUP_AFFINITY) -> bool {
    cpu.core.group == mask.Group && mask.Mask & (1usize << cpu.index) != 0
}

fn core_choices(
    processors: &[Processor],
    affinity: GROUP_AFFINITY,
    occupied: &HashSet<Core>,
    available: &mut HashSet<Core>,
) -> usize {
    available.clear();
    for cpu in processors {
        if allowed(*cpu, affinity) && !occupied.contains(&cpu.core) {
            available.insert(cpu.core);
        }
    }
    available.len()
}

fn choose(
    processors: &[Processor],
    affinity: GROUP_AFFINITY,
    occupied: &HashSet<Core>,
) -> Option<Processor> {
    processors
        .iter()
        .copied()
        .find(|p| allowed(*p, affinity) && !occupied.contains(&p.core))
}

fn restrictions(thread: HANDLE) -> Option<(GROUP_AFFINITY, Option<u32>)> {
    let mut affinity = GROUP_AFFINITY::default();
    let mut id = 0;
    let mut count = 0;
    // SAFETY: all output pointers are valid and the handle is leased by the sampler.
    unsafe {
        if GetThreadGroupAffinity(thread, &mut affinity) == 0
            || GetThreadSelectedCpuSets(thread, &mut id, 1, &mut count) == 0
        {
            return None;
        }
    }
    Some((affinity, (count == 1).then_some(id)))
}

fn set(thread: HANDLE, id: Option<u32>) -> bool {
    let ptr = id.as_ref().map_or(std::ptr::null(), std::ptr::from_ref);
    // SAFETY: a live handle and either one CPU-set ID or a null pointer to clear selection.
    unsafe { SetThreadSelectedCpuSets(thread, ptr, u32::from(id.is_some())) != 0 }
}

/// Distinct eligible physical cores before siblings, interleaving the cache
/// domains of each efficiency class. Compiler threads do not change process affinity.
pub(super) fn compiler_sets() -> Vec<u32> {
    let Some(processors) = processors() else { return Vec::new() };
    let mut unique = HashSet::new();
    let mut domains = std::collections::BTreeMap::<_, std::collections::VecDeque<u32>>::new();
    let mut siblings = Vec::new();
    for p in processors {
        if unique.insert(p.core) {
            domains.entry((std::cmp::Reverse(p.class), p.core.group, p.cache)).or_default().push_back(p.id);
        } else {
            siblings.push(p.id);
        }
    }
    let mut sets = Vec::with_capacity(unique.len() + siblings.len());
    while let Some(&(class, _, _)) = domains.first_key_value().map(|(key, _)| key) {
        for (_, ids) in domains.iter_mut().take_while(|((c, _, _), _)| *c == class) {
            if let Some(id) = ids.pop_front() { sets.push(id); }
        }
        domains.retain(|_, ids| !ids.is_empty());
    }
    sets.extend(siblings);
    sets
}

pub(super) fn place_compiler(id: Option<u32>) -> bool {
    // SAFETY: the calling compiler worker owns its thread selection.
    set(unsafe { windows_sys::Win32::System::Threading::GetCurrentThread() }, id)
}

fn processors() -> Option<Vec<Processor>> {
    let mut bytes = 0;
    let mut system_mask = 0;
    let mut process_mask = usize::MAX;
    let mut default_count = 0;
    // SAFETY: the process pseudo-handle and sizing calls are valid with null buffers.
    let process = unsafe {
        let process = GetCurrentProcess();
        if GetActiveProcessorGroupCount() == 1
            && GetProcessAffinityMask(process, &mut process_mask, &mut system_mask) == 0
        {
            return None;
        }
        GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut bytes, process, 0);
        GetProcessDefaultCpuSets(process, std::ptr::null_mut(), 0, &mut default_count);
        process
    };
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(size_of::<u64>())];
    let mut defaults = vec![0; default_count as usize];
    // SAFETY: the aligned buffers have the capacities we pass to Windows.
    unsafe {
        if bytes == 0
            || GetSystemCpuSetInformation(buffer.as_mut_ptr().cast(), bytes, &mut bytes, process, 0)
                == 0
            || GetProcessDefaultCpuSets(
                process,
                defaults.as_mut_ptr(),
                default_count,
                &mut default_count,
            ) == 0
        {
            return None;
        }
    }
    defaults.truncate(default_count as usize);
    let mut at = 0;
    let mut processors = Vec::new();
    while at + 8 <= bytes as usize {
        // SAFETY: both header fields are within the returned byte count.
        let record = unsafe { buffer.as_ptr().cast::<u8>().add(at) };
        let length = unsafe { record.cast::<u32>().read_unaligned() } as usize;
        if length < 8 || at + length > bytes as usize {
            return None;
        }
        at += length;
        if length < size_of::<SYSTEM_CPU_SET_INFORMATION>() {
            continue;
        }
        // SAFETY: we checked the record size and inspect the union only for CPU-set entries.
        let record = unsafe { record.cast::<SYSTEM_CPU_SET_INFORMATION>().read_unaligned() };
        if record.Type != CpuSetInformation {
            continue;
        }
        let cpu = unsafe { record.Anonymous.CpuSet };
        let flags = unsafe { cpu.Anonymous1.AllFlags };
        let permitted = flags & 2 == 0 || flags & 4 != 0;
        let available = flags & 9 == 0;
        if permitted
            && available
            && (defaults.is_empty() || defaults.contains(&cpu.Id))
            && 1usize
                .checked_shl(u32::from(cpu.LogicalProcessorIndex))
                .is_some_and(|bit| bit & process_mask != 0)
        {
            processors.push(Processor {
                core: Core {
                    group: cpu.Group,
                    index: cpu.CoreIndex,
                },
                id: cpu.Id,
                index: cpu.LogicalProcessorIndex,
                cache: cpu.LastLevelCacheIndex,
                class: cpu.EfficiencyClass,
            });
        }
    }
    processors
        .sort_unstable_by_key(|p| (p.core.group, std::cmp::Reverse(p.class), p.cache, p.index));
    Some(processors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows_sys::Win32::System::Kernel::PROCESSOR_NUMBER;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessorNumberEx, OpenThread, THREAD_QUERY_LIMITED_INFORMATION,
        THREAD_SET_LIMITED_INFORMATION,
    };

    #[test]
    fn physical_core_assignment_respects_smt_groups_and_narrow_masks() {
        let cpu = |group, core, index, class| Processor {
            core: Core { group, index: core },
            id: u32::from(index),
            index,
            cache: 0,
            class,
        };
        let processors = [
            cpu(0, 0, 0, 1),
            cpu(0, 0, 1, 1),
            cpu(0, 1, 2, 0),
            cpu(1, 0, 0, 1),
        ];
        let mask = |group, mask| GROUP_AFFINITY {
            Group: group,
            Mask: mask,
            Reserved: [0; 3],
        };
        let mut used = HashSet::new();
        let mut scratch = HashSet::new();
        assert_eq!(super::core_choices(&processors, mask(0, 0b011), &used, &mut scratch), 1);
        assert_eq!(super::core_choices(&processors, mask(0, 0b101), &used, &mut scratch), 2);
        let first = choose(&processors, mask(0, 0b111), &used).unwrap();
        assert_eq!(first.index, 0);
        used.insert(first.core);
        assert_eq!(choose(&processors, mask(0, 0b111), &used).unwrap().index, 2);
        assert!(choose(&processors, mask(0, 0b011), &used).is_none());
        assert_eq!(
            choose(&processors, mask(1, 1), &used).unwrap().core.group,
            1
        );
    }

    #[test]
    #[ignore = "native CPU scheduling benchmark"]
    fn bench_title_physical_cores() {
        use super::super::Class;
        let mut topology = Topology::new().expect("enable title core placement");
        let stop = AtomicBool::new(false);
        let mut threads = Vec::new();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let (ready, handle) = std::sync::mpsc::sync_channel(0);
                let probe = Arc::new(std::sync::atomic::AtomicU32::new(u32::MAX));
                let sample = probe.clone();
                let stop = &stop;
                scope.spawn(move || {
                    let id = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
                    ready.send(id).unwrap();
                    for _ in 0..5000 {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let mut number = PROCESSOR_NUMBER::default();
                        unsafe { GetCurrentProcessorNumberEx(&mut number) };
                        sample.store(
                            u32::from(number.Group) << 16 | u32::from(number.Number),
                            Ordering::Relaxed,
                        );
                        std::thread::sleep(Duration::from_millis(1));
                    }
                });
                let id = handle.recv().unwrap();
                let handle = unsafe {
                    OpenThread(
                        THREAD_QUERY_LIMITED_INFORMATION | THREAD_SET_LIMITED_INFORMATION,
                        0,
                        id,
                    )
                };
                assert!(!handle.is_null());
                let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
                threads.push((
                    Some(ThreadSample::new(id, Class::FrameCritical, true, handle)),
                    probe,
                ));
            }
            let (mut samples, probes): (Vec<_>, Vec<_>) = threads.drain(..).unzip();
            for thread in samples.iter_mut().flatten() {
                for _ in 0..3 {
                    thread.placement.sample(150_000, 200_000);
                }
            }
            let assigned = topology.place(&mut samples, Instant::now());
            std::thread::sleep(Duration::from_millis(75));
            let mut used = HashSet::new();
            for (thread, probe) in samples.iter().flatten().zip(&probes) {
                if let Some(cpu) = thread.placement.selected {
                    assert!(used.insert(cpu.core));
                    assert_eq!(
                        probe.load(Ordering::Relaxed),
                        u32::from(cpu.core.group) << 16 | u32::from(cpu.index)
                    );
                }
            }
            assert_eq!(assigned, used.len());
            assert!(assigned >= 2, "need at least two eligible physical cores");
            for thread in samples.iter_mut().flatten() {
                for _ in 0..4 {
                    thread.placement.sample(0, 200_000);
                }
            }
            assert_eq!(topology.place(&mut samples, Instant::now()), 0);
            assert!(samples.iter().flatten().all(|thread| {
                restrictions(thread.handle.as_raw_handle())
                    .unwrap()
                    .1
                    .is_none()
            }));
            stop.store(true, Ordering::Relaxed);
            println!(
                "title placement: {assigned} heavy threads on {assigned} distinct physical cores, all selections cleared"
            );
        });
    }
}
