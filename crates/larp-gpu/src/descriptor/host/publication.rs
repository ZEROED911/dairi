//! CPU-written title descriptors are cut into immutable pages before submission.
//! The publisher owns the visible incarnations and waits for all prior readers
//! before changing either a descriptor or the metadata shaders use with it.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, mpsc};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::*;

use super::{DirtySlots, HostHeap};
use crate::host::fail;

const PAGE: usize = 4096;
const PENDING_PAGES: usize = 2;
static COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

pub(super) fn counts() -> [u64; 4] {
    std::array::from_fn(|i| COUNTS[i].load(Relaxed))
}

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
    spare: Mutex<Vec<ID3D12DescriptorHeap>>,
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

pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        !crate::env_var("DAIRI_DESCRIPTOR_PUBLICATION").is_ok_and(|value| {
            let value = crate::env_value_unquoted(&value);
            value == "0" || value.eq_ignore_ascii_case("off") || value.eq_ignore_ascii_case("false")
        })
    })
}

fn cpu_heap(
    device: &ID3D12Device,
    kind: D3D12_DESCRIPTOR_HEAP_TYPE,
    count: u32,
) -> ID3D12DescriptorHeap {
    unsafe {
        device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: kind,
            NumDescriptors: count,
            ..Default::default()
        })
    }
    .unwrap_or_else(|e| {
        fail(format_args!(
            "descriptor publication heap allocation failed: {e}"
        ))
    })
}

impl Publication {
    pub(super) fn new(
        device: &ID3D12Device,
        kind: D3D12_DESCRIPTOR_HEAP_TYPE,
        count: u32,
    ) -> Option<Self> {
        if !enabled() || count == 0 {
            return None;
        }
        let mirror = cpu_heap(device, kind, count);
        let fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.unwrap_or_else(|e| {
            fail(format_args!(
                "descriptor publication fence creation failed: {e}"
            ))
        });
        let words = if kind == D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV {
            count
        } else {
            0
        };
        Some(Self {
            mirror,
            fence,
            kind,
            dirty: DirtySlots::new(count),
            stride: (0..words).map(|_| AtomicU32::new(0)).collect(),
            shift: (0..words).map(|_| AtomicU32::new(0)).collect(),
            order: Mutex::default(),
            visible: Mutex::new(vec![None; count as usize]),
            spare: Mutex::default(),
        })
    }

    pub(super) fn cpu(&self, index: u32, step: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        at(&self.mirror, index, step)
    }

    pub(super) fn fill_null(
        &self,
        device: &ID3D12Device,
        kind: D3D12_DESCRIPTOR_HEAP_TYPE,
        count: u32,
        step: u32,
    ) {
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

    pub(super) fn prepare(
        &self,
        heap: &Arc<HostHeap>,
        device: &ID3D12Device,
        consumer: &ID3D12CommandQueue,
        fences: &[ID3D12Fence; 2],
        queue: usize,
        reads: bool,
    ) {
        if crate::pressure::pressed() {
            self.spare.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        let mut order = self.order.lock().unwrap_or_else(|e| e.into_inner());
        let mut dirty = self.dirty.take_all();
        dirty.sort_unstable();
        for indices in dirty.chunks(PAGE) {
            let spare = self.spare.lock().unwrap_or_else(|e| e.into_inner()).pop();
            let descriptors =
                spare.unwrap_or_else(|| cpu_heap(device, self.kind, heap.count.min(PAGE as u32)));
            let mut slots = Vec::with_capacity(indices.len());
            for &index in indices {
                // The writer completes the descriptor, resource hold and metadata
                // under the same stripe. Never wait for GPU work under this lock.
                let _made = heap.made.lock(index);
                unsafe {
                    device.CopyDescriptorsSimple(
                        1,
                        at(&descriptors, slots.len() as u32, heap.step),
                        self.cpu(index, heap.step),
                        self.kind,
                    )
                };
                slots.push(Slot {
                    index,
                    stride: self
                        .stride
                        .get(index as usize)
                        .map_or(0, |v| v.load(Relaxed)),
                    shift: self
                        .shift
                        .get(index as usize)
                        .map_or(0, |v| v.load(Relaxed)),
                    resource: heap.kept[index as usize]
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone(),
                });
            }
            order.version += 1;
            let page = Page {
                heap: heap.clone(),
                device: device.clone(),
                descriptors,
                slots,
                readers: order.readers,
                fences: fences.clone(),
                version: order.version,
            };
            COUNTS[0].fetch_add(1, Relaxed);
            COUNTS[1].fetch_add(indices.len() as u64, Relaxed);
            publisher()
                .send(page)
                .unwrap_or_else(|_| fail(format_args!("descriptor publisher stopped")));
        }
        if reads && order.waited[queue] < order.version {
            // A previously queued wait also protects all later work on that queue.
            unsafe { consumer.Wait(&self.fence, order.version) }.unwrap_or_else(|e| {
                fail(format_args!(
                    "descriptor publication queue wait failed: {e}"
                ))
            });
            order.waited[queue] = order.version;
            COUNTS[2].fetch_add(1, Relaxed);
        }
    }
}

fn at(heap: &ID3D12DescriptorHeap, index: u32, step: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
    D3D12_CPU_DESCRIPTOR_HANDLE {
        ptr: unsafe { heap.GetCPUDescriptorHandleForHeapStart() }.ptr
            + index as usize * step as usize,
    }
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
        std::thread::Builder::new()
            .name("descriptor-publication".into())
            .spawn(move || {
                while let Ok(page) = recv.recv() {
                    page.publish();
                }
            })
            .unwrap_or_else(|e| fail(format_args!("descriptor publisher creation failed: {e}")));
        send
    })
}

impl Page {
    fn publish(self) {
        let began = std::time::Instant::now();
        for (fence, value) in self.fences.iter().zip(self.readers) {
            wait(fence, value);
        }
        COUNTS[3].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
        let heap = &self.heap;
        let publication = heap
            .publication
            .as_ref()
            .expect("page owns its publication");
        let mut visible = publication
            .visible
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut i = 0;
        while i < self.slots.len() {
            let first = self.slots[i].index;
            let mut end = i + 1;
            while end < self.slots.len() && self.slots[end].index == first + (end - i) as u32 {
                end += 1;
            }
            unsafe {
                self.device.CopyDescriptorsSimple(
                    (end - i) as u32,
                    heap.cpu(first),
                    at(&self.descriptors, i as u32, heap.step),
                    publication.kind,
                )
            };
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
        {
            let mut spare = publication.spare.lock().unwrap_or_else(|e| e.into_inner());
            if !crate::pressure::pressed() && spare.len() < PENDING_PAGES {
                spare.push(self.descriptors);
            }
        }
        unsafe { publication.fence.Signal(self.version) }
            .unwrap_or_else(|e| fail(format_args!("descriptor publication signal failed: {e}")));
    }
}

#[cfg(test)]
pub(crate) fn prove_publication(device: &ID3D12Device) {
    use windows::core::Interface;

    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32_UINT, DXGI_SAMPLE_DESC};
    let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
    let publication = Publication::new(device, kind, 2).unwrap();
    let heap: ID3D12DescriptorHeap = unsafe {
        device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: kind,
            NumDescriptors: 2,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            NodeMask: 0,
        })
    }
    .unwrap();
    let step = unsafe { device.GetDescriptorHandleIncrementSize(kind) };
    let (cpu, gpu) = unsafe {
        (
            heap.GetCPUDescriptorHandleForHeapStart().ptr,
            heap.GetGPUDescriptorHandleForHeapStart().ptr,
        )
    };
    let heap = Arc::new(HostHeap {
        heap,
        cpu,
        gpu,
        step,
        count: 2,
        dynamic: 0,
        dynamic_base: 2,
        sampler: false,
        publication: Some(publication),
        heap_view: Default::default(),
        made: crate::renderopt::Made::new(2),
        made_ready: Default::default(),
        mirror: None,
        sampler_made: Default::default(),
        kept: (0..2).map(|_| Mutex::new(None)).collect(),
        next: Mutex::new(super::DynamicSlots::new(0, 0)),
        kept_dynamic: Default::default(),
        free: Default::default(),
        too_long: Default::default(),
        strides: None,
        shifts: None,
        buffers: super::SlotBitset::new(0),
        changed: DirtySlots::new(0),
        #[cfg(feature = "diagnostics")]
        null_why: Vec::new(),
    });
    let publication = heap.publication.as_ref().unwrap();
    let queues: [ID3D12CommandQueue; 2] = [
        D3D12_COMMAND_LIST_TYPE_DIRECT,
        D3D12_COMMAND_LIST_TYPE_COMPUTE,
    ]
    .map(|kind| {
        unsafe {
            device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: kind,
                ..Default::default()
            })
        }
        .unwrap()
    });
    let fences: [ID3D12Fence; 2] =
        std::array::from_fn(|_| unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.unwrap());
    let gates: [ID3D12Fence; 2] =
        std::array::from_fn(|_| unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.unwrap());
    let buffer = |kind, state, flags| {
        let mut resource: Option<ID3D12Resource> = None;
        unsafe {
            device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: kind,
                    CreationNodeMask: 1,
                    VisibleNodeMask: 1,
                    ..Default::default()
                },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: 4,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    Flags: flags,
                    ..Default::default()
                },
                state,
                None,
                &mut resource,
            )
        }
        .unwrap();
        resource.unwrap()
    };
    let resources = [0, 1].map(|_| {
        buffer(
            D3D12_HEAP_TYPE_DEFAULT,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        )
    });
    let outputs = [0, 1].map(|_| {
        buffer(
            D3D12_HEAP_TYPE_READBACK,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_FLAG_NONE,
        )
    });
    let handles = cpu_heap(device, kind, 2);
    let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R32_UINT,
        ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_UAV {
                NumElements: 1,
                ..Default::default()
            },
        },
    };
    let info: ID3D12InfoQueue = device.cast().unwrap();
    let record = |n: usize, value: u32| {
        let allocator: ID3D12CommandAllocator =
            unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.unwrap();
        let list: ID3D12GraphicsCommandList = unsafe {
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
        }
        .unwrap();
        unsafe {
            list.SetDescriptorHeaps(&[Some(heap.heap.clone())]);
            list.ClearUnorderedAccessViewUint(
                heap.gpu_handle(0),
                at(&handles, n as u32, step),
                &resources[n],
                &[value; 4],
                &[],
            );
            list.ResourceBarrier(&[crate::host::transition(
                &resources[n],
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.CopyBufferRegion(&outputs[n], 0, &resources[n], 0, 4);
            list.Close().unwrap();
            queues[0].ExecuteCommandLists(&[Some(list.cast().unwrap())]);
        }
        (allocator, list)
    };
    unsafe {
        info.ClearStoredMessages();
        for (n, resource) in resources.iter().enumerate() {
            device.CreateUnorderedAccessView(
                resource,
                None::<&ID3D12Resource>,
                Some(&desc),
                at(&handles, n as u32, step),
            );
        }
        device.CopyDescriptorsSimple(1, heap.cpu(0), at(&handles, 0, step), kind);
        queues[0].Wait(&gates[0], 1).unwrap();
        let _old = record(0, 37);
        for queue in 0..2 {
            if queue == 1 {
                queues[queue].Wait(&gates[queue], 1).unwrap();
            }
            queues[queue].Signal(&fences[queue], 1).unwrap();
            publication.read(queue, 1);
        }
        device.CopyDescriptorsSimple(1, publication.cpu(0, step), at(&handles, 1, step), kind);
        *heap.kept[0].lock().unwrap() = Some(resources[1].clone());
        publication.mark(0);
        publication.prepare(&heap, device, &queues[0], &fences, 0, true);
        queues[0].Signal(&fences[0], 2).unwrap();
        assert_eq!(publication.fence.GetCompletedValue(), 0);
        gates[0].Signal(1).unwrap();
        wait(&fences[0], 1);
        assert_eq!(publication.fence.GetCompletedValue(), 0);
        gates[1].Signal(1).unwrap();
        wait(&fences[0], 2);
        assert_eq!(publication.fence.GetCompletedValue(), 1);
        let _new = record(1, 73);
        queues[0].Signal(&fences[0], 3).unwrap();
        wait(&fences[0], 3);
        for (output, expected) in outputs.iter().zip([37u32, 73]) {
            let mut mapped = std::ptr::null_mut();
            output.Map(0, None, Some(&mut mapped)).unwrap();
            assert_eq!(mapped.cast::<u32>().read(), expected);
            output.Unmap(0, None);
        }
        assert_eq!(info.GetNumStoredMessages(), 0);
    }
}
