//! CPU-written title descriptors are cut into immutable pages before submission.
//! The publisher owns the visible incarnations and waits for all prior readers
//! before changing either a descriptor or the metadata shaders use with it.

use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, mpsc};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::*;

use super::{DirtySlots, HostHeap};
use crate::host::fail;

const PAGE: usize = 4096;
const PENDING_PAGES: usize = 2;

pub(super) struct Publication {
    mirror: ID3D12DescriptorHeap,
    fence: ID3D12Fence,
    kind: D3D12_DESCRIPTOR_HEAP_TYPE,
    dirty: DirtySlots,
    stride: Box<[AtomicU32]>,
    shift: Box<[AtomicU32]>,
    // Updated only under the host submission lock.
    order: Mutex<Order>,
    // The worker owns these references until the last reader of the visible
    // descriptor has passed. The CPU mirror holds its own newer references.
    visible: Mutex<Vec<Option<ID3D12Resource>>>,
}

#[derive(Default)]
struct Order {
    readers: [u64; 2],
    waited: [u64; 2],
    version: u64,
}

struct Slot {
    index: u32,
    stride: u32,
    shift: u32,
    resource: Option<ID3D12Resource>,
}

struct Page {
    heap: Arc<HostHeap>,
    device: ID3D12Device,
    descriptors: ID3D12DescriptorHeap,
    slots: Vec<Slot>,
    readers: [u64; 2],
    fences: [ID3D12Fence; 2],
    version: u64,
}

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        !crate::env_var("DAIRI_DESCRIPTOR_PUBLICATION").is_ok_and(|value| {
            let value = crate::env_value_unquoted(&value);
            value == "0" || value.eq_ignore_ascii_case("off") || value.eq_ignore_ascii_case("false")
        })
    })
}

fn cpu_heap(device: &ID3D12Device, kind: D3D12_DESCRIPTOR_HEAP_TYPE, count: u32) -> ID3D12DescriptorHeap {
    unsafe {
        device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: kind,
            NumDescriptors: count,
            ..Default::default()
        })
    }.unwrap_or_else(|e| fail(format_args!("descriptor publication heap allocation failed: {e}")))
}

impl Publication {
    pub(super) fn new(device: &ID3D12Device, kind: D3D12_DESCRIPTOR_HEAP_TYPE, count: u32) -> Option<Self> {
        if !enabled() || count == 0 {
            return None;
        }
        let mirror = cpu_heap(device, kind, count);
        let fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }
            .unwrap_or_else(|e| fail(format_args!("descriptor publication fence creation failed: {e}")));
        let words = if kind == D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV { count } else { 0 };
        Some(Self {
            mirror, fence, kind,
            dirty: DirtySlots::new(count),
            stride: (0..words).map(|_| AtomicU32::new(0)).collect(),
            shift: (0..words).map(|_| AtomicU32::new(0)).collect(),
            order: Mutex::default(),
            visible: Mutex::new(vec![None; count as usize]),
        })
    }

    pub(super) fn cpu(&self, index: u32, step: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        at(&self.mirror, index, step)
    }

    pub(super) fn fill_null(&self, device: &ID3D12Device, kind: D3D12_DESCRIPTOR_HEAP_TYPE, count: u32, step: u32) {
        let block_size = count.min(PAGE as u32);
        let block = cpu_heap(device, kind, block_size);
        let start = at(&block, 0, step);
        if kind == D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER {
            super::null_sampler(start);
        } else {
            super::null_view(start);
        }
        unsafe {
            let mut filled = 1;
            while filled < block_size {
                let n = filled.min(block_size - filled);
                device.CopyDescriptorsSimple(n, at(&block, filled, step), start, kind);
                filled += n;
            }
            let mut done = 0;
            while done < count {
                let n = block_size.min(count - done);
                device.CopyDescriptorsSimple(n, self.cpu(done, step), start, kind);
                done += n;
            }
        }
    }

    pub(super) fn set_stride(&self, index: u32, stride: u32) {
        if let Some(word) = self.stride.get(index as usize) {
            word.store(stride, Relaxed);
        }
    }

    pub(super) fn set_shift(&self, index: u32, shift: u32) {
        if let Some(word) = self.shift.get(index as usize) {
            word.store(shift, Relaxed);
        }
    }

    pub(super) fn mark(&self, index: u32) {
        self.dirty.insert(index);
    }

    pub(super) fn read(&self, queue: usize, value: u64) {
        self.order.lock().unwrap_or_else(|e| e.into_inner()).readers[queue] = value;
    }

    pub(super) fn prepare(&self, heap: &Arc<HostHeap>, device: &ID3D12Device, consumer: &ID3D12CommandQueue,
                          fences: &[ID3D12Fence; 2], queue: usize) {
        let mut order = self.order.lock().unwrap_or_else(|e| e.into_inner());
        let mut dirty = self.dirty.take_all();
        dirty.sort_unstable();
        for indices in dirty.chunks(PAGE) {
            let descriptors = cpu_heap(device, self.kind, indices.len() as u32);
            let mut slots = Vec::with_capacity(indices.len());
            for &index in indices {
                // The writer completes the descriptor, resource hold and metadata
                // under the same stripe. Never wait for GPU work under this lock.
                let _made = heap.made.lock(index);
                unsafe { device.CopyDescriptorsSimple(
                    1, at(&descriptors, slots.len() as u32, heap.step), self.cpu(index, heap.step), self.kind
                ) };
                slots.push(Slot {
                    index,
                    stride: self.stride.get(index as usize).map_or(0, |v| v.load(Relaxed)),
                    shift: self.shift.get(index as usize).map_or(0, |v| v.load(Relaxed)),
                    resource: heap.kept[index as usize].lock().unwrap_or_else(|e| e.into_inner()).clone(),
                });
            }
            order.version += 1;
            let page = Page {
                heap: heap.clone(), device: device.clone(), descriptors, slots,
                readers: order.readers, fences: fences.clone(), version: order.version,
            };
            publisher().send(page).unwrap_or_else(|_| fail(format_args!("descriptor publisher stopped")));
        }
        if order.waited[queue] < order.version {
            // A previously queued wait also protects all later work on that queue.
            unsafe { consumer.Wait(&self.fence, order.version) }
                .unwrap_or_else(|e| fail(format_args!("descriptor publication queue wait failed: {e}")));
            order.waited[queue] = order.version;
        }
    }
}

fn at(heap: &ID3D12DescriptorHeap, index: u32, step: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
    D3D12_CPU_DESCRIPTOR_HANDLE { ptr: unsafe { heap.GetCPUDescriptorHandleForHeapStart() }.ptr + index as usize * step as usize }
}

fn wait(fence: &ID3D12Fence, value: u64) {
    if unsafe { fence.GetCompletedValue() } >= value {
        return;
    }
    unsafe { fence.SetEventOnCompletion(value, HANDLE::default()) }
        .unwrap_or_else(|e| fail(format_args!("descriptor reader fence wait failed: {e}")));
}

fn publisher() -> &'static mpsc::SyncSender<Page> {
    static SENDER: OnceLock<mpsc::SyncSender<Page>> = OnceLock::new();
    SENDER.get_or_init(|| {
        let (send, recv) = mpsc::sync_channel::<Page>(PENDING_PAGES);
        std::thread::Builder::new().name("descriptor-publication".into()).spawn(move || {
            while let Ok(page) = recv.recv() {
                page.publish();
            }
        }).unwrap_or_else(|e| fail(format_args!("descriptor publisher creation failed: {e}")));
        send
    })
}

impl Page {
    fn publish(self) {
        for (fence, value) in self.fences.iter().zip(self.readers) {
            wait(fence, value);
        }
        let heap = &self.heap;
        let publication = heap.publication.as_ref().expect("page owns its publication");
        let mut visible = publication.visible.lock().unwrap_or_else(|e| e.into_inner());
        let mut i = 0;
        while i < self.slots.len() {
            let first = self.slots[i].index;
            let mut end = i + 1;
            while end < self.slots.len() && self.slots[end].index == first + (end - i) as u32 {
                end += 1;
            }
            unsafe { self.device.CopyDescriptorsSimple(
                (end - i) as u32, heap.cpu(first), at(&self.descriptors, i as u32, heap.step), publication.kind
            ) };
            i = end;
        }
        for slot in self.slots {
            let index = slot.index as usize;
            if let Some((_, _, data)) = &heap.strides
                && slot.index < larp_shader::emit::SLOT_STRIDES_COUNT
            {
                unsafe { (*data as *mut u32).add(index).write_volatile(slot.stride) };
            }
            super::write_shift(heap.shifts.as_ref().map(|s| &*s.1), slot.index, slot.shift);
            visible[index] = slot.resource;
        }
        drop(visible);
        unsafe { publication.fence.Signal(self.version) }
            .unwrap_or_else(|e| fail(format_args!("descriptor publication signal failed: {e}")));
    }
}


#[cfg(test)]
pub(crate) fn prove_publication(device: &ID3D12Device) {
    use windows::core::Interface;
    let kind = D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER;
    let publication = Publication::new(device, kind, 2).unwrap();
    let heap: ID3D12DescriptorHeap = unsafe { device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
        Type: kind, NumDescriptors: 2, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, NodeMask: 0,
    }) }.unwrap();
    let step = unsafe { device.GetDescriptorHandleIncrementSize(kind) };
    let (cpu, gpu) = unsafe { (heap.GetCPUDescriptorHandleForHeapStart().ptr, heap.GetGPUDescriptorHandleForHeapStart().ptr) };
    let heap = Arc::new(HostHeap {
        heap, cpu, gpu, step, count: 2, dynamic: 0, dynamic_base: 2, sampler: true,
        publication: Some(publication), heap_view: Default::default(),
        made: crate::renderopt::Made::new(2), made_ready: Default::default(), mirror: None,
        sampler_made: Default::default(), kept: (0..2).map(|_| Mutex::new(None)).collect(),
        next: Mutex::new(super::DynamicSlots::new(0, 0)), kept_dynamic: Default::default(),
        free: Default::default(), too_long: Default::default(), strides: None, shifts: None,
        buffers: super::SlotBitset::new(0), changed: DirtySlots::new(0),
        #[cfg(feature = "diagnostics")]
        null_why: Vec::new(),
    });
    let publication = heap.publication.as_ref().unwrap();
    let queues: [ID3D12CommandQueue; 2] = [D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_LIST_TYPE_COMPUTE].map(|Type|
        unsafe { device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type, ..Default::default() }) }.unwrap());
    let fences: [ID3D12Fence; 2] = std::array::from_fn(|_| unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.unwrap());
    let gates: [ID3D12Fence; 2] = std::array::from_fn(|_| unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.unwrap());
    let sampler = D3D12_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP, AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP, MaxAnisotropy: 1,
        ComparisonFunc: D3D12_COMPARISON_FUNC_ALWAYS, MaxLOD: f32::MAX, ..Default::default()
    };
    let info: ID3D12InfoQueue = device.cast().unwrap();
    unsafe {
        info.ClearStoredMessages();
        device.CreateSampler(&sampler, publication.cpu(0, step));
        device.CreateSampler(&sampler, heap.cpu(0));
        for queue in 0..2 {
            queues[queue].Wait(&gates[queue], 1).unwrap();
            queues[queue].Signal(&fences[queue], 1).unwrap();
            publication.read(queue, 1);
        }
        let replacement = D3D12_SAMPLER_DESC { Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR, ..sampler };
        device.CreateSampler(&replacement, publication.cpu(0, step));
        publication.mark(0);
        publication.prepare(&heap, device, &queues[0], &fences, 0);
        queues[0].Signal(&fences[0], 2).unwrap();
        assert_eq!(publication.fence.GetCompletedValue(), 0);
        gates[0].Signal(1).unwrap();
        wait(&fences[0], 1);
        assert_eq!(publication.fence.GetCompletedValue(), 0);
        gates[1].Signal(1).unwrap();
        wait(&fences[0], 2);
        assert_eq!(publication.fence.GetCompletedValue(), 1);
        assert_eq!(info.GetNumStoredMessages(), 0);
    }
}

