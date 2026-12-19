use super::*;
use crate::queues::{COMPUTE, GRAPHICS};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32_UINT, DXGI_SAMPLE_DESC};

fn reached(fence: &ID3D12Fence, value: u64) -> bool {
    let start = std::time::Instant::now();
    // SAFETY: the host owns the fence throughout the poll.
    while unsafe { fence.GetCompletedValue() } < value {
        if start.elapsed().as_secs() >= 5 {
            return false;
        }
        std::thread::yield_now();
    }
    unsafe { fence.GetCompletedValue() != u64::MAX }
}

pub(crate) fn prove<H>(
    device: ID3D12Device,
    pipeline: &mut crate::pipeline::host::HostPipeline,
    mut indexed_stage: crate::pipeline::host::Stage,
    view_heap: impl Fn() -> (crate::object::This, H),
) {
    assert!(texture_fences_enabled() && crate::queues::async_compute());
    assert!(HOST.set(Some(create_queues(device.clone(), true).unwrap())).is_ok());
    let host = host().unwrap();
    let (title, _owner) = view_heap();
    let heap = crate::descriptor::heap(title).host().unwrap();
    let mut submitted = host.submitted.lock().unwrap();
    let info: ID3D12InfoQueue = device.cast().unwrap();
    // SAFETY: resources and allocators outlive both queue fences. Each row is
    // exactly one aligned pitch and each borrowed copy location stays local.
    unsafe {
        info.ClearStoredMessages();
        let make = |heap, desc: &D3D12_RESOURCE_DESC, state| {
            let mut out: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: heap,
                        CreationNodeMask: 1,
                        VisibleNodeMask: 1,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    desc,
                    state,
                    None,
                    &mut out,
                )
                .unwrap();
            out.unwrap()
        };
        let buffer = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: 4096,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let image = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 64,
            Height: 16,
            Format: DXGI_FORMAT_R32_UINT,
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            ..buffer
        };
        #[derive(Clone, Copy, PartialEq)]
        enum Scope { Private, Indexed, Stale }
        use Scope::*;
        for (deferred, mip, scope) in [
            (false, false, Private),
            (true, false, Private),
            (false, true, Private),
            (true, true, Private),
            (false, true, Indexed),
            (true, true, Indexed),
            (false, true, Stale),
            (true, true, Stale),
        ] {
            let stale = scope == Stale;
            let broad = scope != Private;
            let gate: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let mut keep = Vec::new();
            let mut collisions = Vec::new();
            let tail_alloc: ID3D12CommandAllocator = device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .unwrap();
            let tail: ID3D12GraphicsCommandList = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &tail_alloc, None)
                .unwrap();
            tail.Close().unwrap();
            let mut inputs = Vec::new();
            let mut outputs = Vec::new();
            let mut keys = Vec::new();
            let mut reads = Vec::new();
            let mut marks = Vec::new();
            let compute = mip.then(|| host.new_list_for(true).unwrap());
            for index in 0..2 {
                // A collision intentionally serializes both uploads. Keep rejected
                // allocations alive so this independence test gets distinct slots.
                let texture = (0..16)
                    .find_map(|_| {
                        let candidate =
                            make(D3D12_HEAP_TYPE_DEFAULT, &image, D3D12_RESOURCE_STATE_COMMON);
                        if index == 1
                            && TextureFences::slot(keys[0])
                                == TextureFences::slot(candidate.as_raw() as usize)
                        {
                            collisions.push(candidate);
                            None
                        } else {
                            Some(candidate)
                        }
                    })
                    .expect("two independent texture slots");
                let upload = make(
                    D3D12_HEAP_TYPE_UPLOAD,
                    &buffer,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                );
                let output = make(
                    D3D12_HEAP_TYPE_READBACK,
                    &buffer,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                );
                let key = texture.as_raw() as usize;
                keys.push(key);
                let words: Vec<u32> = (0..1024)
                    .map(|n| n ^ (index * 0xa55a1234) ^ u32::from(deferred))
                    .collect();
                let mut ptr = std::ptr::null_mut();
                upload.Map(0, None, Some(&mut ptr)).unwrap();
                std::ptr::copy_nonoverlapping(words.as_ptr(), ptr.cast(), words.len());
                upload.Unmap(0, None);
                let record = |kind, buf: &ID3D12Resource| {
                    let alloc: ID3D12CommandAllocator =
                        device.CreateCommandAllocator(kind).unwrap();
                    let list: ID3D12GraphicsCommandList =
                        device.CreateCommandList(0, kind, &alloc, None).unwrap();
                    let tex = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(&texture),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            SubresourceIndex: 0,
                        },
                    };
                    let row = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(buf),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                                Offset: 0,
                                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                    Format: image.Format,
                                    Width: 64,
                                    Height: 16,
                                    Depth: 1,
                                    RowPitch: 256,
                                },
                            },
                        },
                    };
                    if kind == D3D12_COMMAND_LIST_TYPE_DIRECT {
                        list.CopyTextureRegion(&tex, 0, 0, 0, &row, None);
                        list.ResourceBarrier(&[transition(
                            &texture,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                            D3D12_RESOURCE_STATE_COMMON,
                        )]);
                    } else {
                        list.CopyTextureRegion(&row, 0, 0, 0, &tex, None);
                        if stale && index == 0 {
                            if let Some(run) = &compute {
                                run.note_gpu_work();
                                run.list.CopyTextureRegion(&row, 0, 0, 0, &tex, None);
                            }
                        }
                    }
                    list.Close().unwrap();
                    (alloc, Some(list.cast::<ID3D12CommandList>().unwrap()))
                };
                let write = record(D3D12_COMMAND_LIST_TYPE_DIRECT, &upload);
                let read = record(D3D12_COMMAND_LIST_TYPE_COMPUTE, &output);
                reads.push(read.1.clone());
                if index == 1 {
                    host.queues[GRAPHICS].Wait(&gate, 1).unwrap();
                }
                if mip {
                    host.mip_dependencies(std::iter::once(&texture));
                } else {
                    host.texture_fences
                        .lock()
                        .unwrap()
                        .record([key].into_iter());
                    host.graphics_send(crate::queues::SEND_EVENT_TEXTURES, |t| {
                        t.registry_textures.contains(&key)
                    });
                }
                if deferred {
                    let pending = host.tex_sends_made.swap(false, Ordering::Relaxed);
                    let (group, end) = host
                        .send_groups(
                            &mut submitted,
                            GRAPHICS,
                            &[write.1.clone(), Some(tail.cast().unwrap())],
                            &[1],
                            None,
                        )
                        .unwrap();
                    host.publish_prelude_sends(&group, end, false, pending);
                    assert!(group[0] < end);
                    marks.push(group[0]);
                } else {
                    host.send_lists(&mut submitted, GRAPHICS, &[write.1.clone()], None)
                        .unwrap();
                    host.sends_signal(&mut submitted, true);
                    marks.push(submitted[GRAPHICS]);
                }
                keep.push((texture, upload, write, read));
                inputs.push(words);
                outputs.push(output);
            }
            let staged = |resource: Option<&ID3D12Resource>| {
                let mut list = Deferred::default();
                list.registry_read(resource);
                let mut t = Touch::default();
                list.collect_registry(&mut t);
                t
            };
            let alias = keep[0].0.clone();
            let table = crate::descriptor::heap(title).handle(0).unwrap();
            let mut layout = [0u32; 8];
            layout[2] = 1 | 1 << 24;
            let result_buffer = || make(
                D3D12_HEAP_TYPE_DEFAULT,
                &D3D12_RESOURCE_DESC {
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                    ..buffer
                },
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            );
            let mut record_shader = |state: &mut crate::draw::State,
                                 list: &HostList,
                                 pipeline: &mut crate::pipeline::host::HostPipeline,
                                 indexed: bool,
                                 result: &ID3D12Resource,
                                 output: &ID3D12Resource| {
                crate::tablefill::filled(table, layout.as_ptr() as u64);
                state.set_heaps(&[title]);
                state.set_table(true, 0, table);
                if indexed { std::mem::swap(&mut pipeline.stages[0], &mut indexed_stage); }
                let bound = state.bind(list, pipeline, true);
                if indexed { std::mem::swap(&mut pipeline.stages[0], &mut indexed_stage); }
                assert!(bound);
                list.list.SetComputeRootUnorderedAccessView(2, result.GetGPUVirtualAddress());
                list.list.Dispatch(8, 2, 1);
                list.list.ResourceBarrier(&[transition(
                    result, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                list.list.CopyResource(output, result);
                list.note_gpu_work();
            };
            // Record an actual private table read while the graphics upload of B
            // is held at gate 1. The view rotates to B before A's list executes.
            let early = (mip && !broad).then(|| {
                let lists = [0, 1].map(|_| host.new_list_for(true).unwrap());
                let mut states = [0, 1].map(|_| crate::draw::State::default());
                let results = [0, 1].map(|_| result_buffer());
                let images = crate::descriptor::stage::replay_rotation(
                    [&keep[0].0, &keep[1].0],
                    table,
                    |step, _| {
                        if step < lists.len() {
                            record_shader(&mut states[step], &lists[step], pipeline, false,
                                &results[step], &outputs[step]);
                        }
                        None
                    },
                );
                for list in &lists { list.close(); }
                (lists, states, results, images)
            });
            let reader = if let Some((lists, ..)) = &early {
                let touch = Touch::of(&[&lists[0]], None, &PreludeNotes::default(), 0);
                assert!(!touch.registry_unknown && !touch.indexed_textures);
                assert!(touch.names_mip(std::iter::once(&keep[0].0)));
                assert!(!touch.names_mip(std::iter::once(&keep[1].0)));
                touch
            } else {
                staged(Some(&alias))
            };
            host.compute_lists(&reader, 0, 0, false);
            let first_read = early.as_ref().map_or_else(
                || reads[0].clone(),
                |(lists, ..)| Some(lists[0].list.cast().unwrap()),
            );
            let first = host
                .send_lists(&mut submitted, COMPUTE, &[first_read], None)
                .unwrap();
            let independent = reached(&host.fences[COMPUTE], first);
            let upload_b_blocked = host.fences[GRAPHICS].GetCompletedValue() < marks[1];
            let reader_b = if let Some((lists, ..)) = &early {
                let touch = Touch::of(&[&lists[1]], None, &PreludeNotes::default(), 0);
                assert!(!touch.registry_unknown && !touch.indexed_textures);
                assert!(!touch.names_mip(std::iter::once(&keep[0].0)));
                assert!(touch.names_mip(std::iter::once(&keep[1].0)));
                touch
            } else {
                staged(Some(&keep[1].0))
            };
            let unknown = staged(crate::draw::registry_resource(None));
            assert!(unknown.registry_unknown && unknown.registry_textures.is_empty());
            let indexed = Touch {
                indexed_textures: true,
                ..Default::default()
            };
            for t in [&unknown, &indexed] {
                assert_eq!(
                    host.texture_fences.lock().unwrap().required(t, marks[1]),
                    marks[1]
                );
            }
            let fallback = if scope == Indexed { &indexed } else { &unknown };
            host.compute_lists(if broad { fallback } else { &reader_b }, 0, 0, false);
            // Reverse direction uses the same selector as graphics_send.
            let matches = |t: &Touch| t.names_mip(std::iter::once(&keep[0].0));
            let flights = [(1, Some(&reader)), (2, Some(&reader_b))];
            assert_eq!(
                Host::texture_dependency(&flights, 0, matches),
                Some((1, true))
            );
            assert_eq!(Host::texture_dependency(&flights, 1, matches), None);
            for t in [&unknown, &indexed] {
                assert_eq!(
                    Host::texture_dependency(&[(2, Some(t))], 0, matches),
                    Some((2, false))
                );
            }
            let ordered = host.waited.lock().unwrap()[COMPUTE];
            let second_read = early.as_ref().map_or_else(
                || reads[1].clone(),
                |(lists, ..)| Some(lists[1].list.cast().unwrap()),
            );
            let last = host
                .send_lists(&mut submitted, COMPUTE, &[second_read], None)
                .unwrap();
            let matching_blocked = host.fences[COMPUTE].GetCompletedValue() < last;
            gate.Signal(1).unwrap();
            assert!(reached(&host.fences[COMPUTE], last));
            assert!(reached(&host.fences[GRAPHICS], submitted[GRAPHICS]));
            assert!(independent && upload_b_blocked && matching_blocked);
            assert_eq!(ordered, marks[1]);
            let verify = |out: &ID3D12Resource, expected: &[u32]| {
                let mut ptr = std::ptr::null_mut();
                out.Map(0, None, Some(&mut ptr)).unwrap();
                assert_eq!(
                    std::slice::from_raw_parts(ptr.cast::<u32>(), 1024),
                    expected
                );
                // Poison the readback between submissions so a missing copy fails.
                std::ptr::write_bytes(ptr.cast::<u8>(), 0xcd, 4096);
                out.Unmap(0, None);
            };
            for (out, expected) in outputs.iter().zip(&inputs) {
                verify(out, expected);
            }
            if mip {
                let run = compute.unwrap();
                let next = host.new_list_for(false).unwrap();
                let mut first = crate::draw::State::default();
                let mut second = crate::draw::State::default();
                let mut old = None;
                let results = (!stale).then(|| [0, 1].map(|_| result_buffer()));
                let images = crate::descriptor::stage::replay_rotation(
                    [&keep[0].0, &keep[1].0],
                    table,
                    |step, record| {
                        if let Some(results) = &results {
                            // Only State::bind may register these reads. A manual
                            // entry here would mask missing dependencies.
                            let (state, list) = match step {
                                0 => (&mut first, &run),
                                1 => (&mut second, &next),
                                _ => return None,
                            };
                            // The listed-stage fixture on A uses conservative scope.
                            // B still binds the private stage on the same heap.
                            record_shader(
                                state, list, pipeline, step == 0 && scope == Indexed,
                                &results[step], &outputs[step],
                            );
                            return None;
                        }
                        Some(match step {
                            0 => {
                                let slot = first.replay_table_read(
                                    &next, heap, record, false, false, None,
                                );
                                old = Some(slot);
                                slot
                            }
                            1 => second.replay_table_read(&next, heap, record, false, false, None),
                            _ => first.replay_table_read(&run, heap, record, true, false, old),
                        })
                    },
                );
                next.close();
                let current = Touch::of(&[&next], None, &PreludeNotes::default(), 0);
                assert!(!current.registry_unknown, "unresolved rotated SRV");
                assert!(!current.indexed_textures, "unexpected indexed stage");
                assert!(current.names_mip(std::iter::once(&keep[1].0)));
                assert_eq!(stale, current.names_mip(std::iter::once(&keep[0].0)));
                // Exercise both source and destination hazards.
                let (src, dst) = if deferred { (0, 1) } else { (1, 0) };
                // Delay a real read of A. Only a precise binding can exclude B.
                run.close_title();
                host.queues[COMPUTE].Wait(&gate, 2).unwrap();
                let after = *submitted;
                submitted = host.execute_late_group(
                    vec![crate::list::Detached::replay_part(run)],
                    vec![0],
                    COMPUTE,
                    after,
                    Some(submitted),
                ).unwrap();
                let pending = submitted[COMPUTE];
                assert!(pending > after[COMPUTE]);
                let before = host.waited.lock().unwrap()[GRAPHICS];
                host.mip_dependencies(std::iter::once(&keep[1].0));
                let independent_list = if stale { keep[1].2.1.clone() } else { Some(next.list.cast().unwrap()) };
                let free = host
                    .send_lists(&mut submitted, GRAPHICS, &[independent_list], None)
                    .unwrap();
                host.sends_signal(&mut submitted, true);
                let progressed = if broad {
                    host.fences[GRAPHICS].GetCompletedValue() >= free
                } else {
                    reached(&host.fences[GRAPHICS], free)
                };
                let unrelated = host.waited.lock().unwrap()[GRAPHICS];
                crate::mips::replay_copy(images[src].clone(), images[dst].clone());
                host.mips_send(submitted[GRAPHICS] + 1, None);
                let dependency = host.waited.lock().unwrap()[GRAPHICS];
                // Inspect only after the real dependency queries so the test
                // cannot prime lazy collection for the path under test.
                let observed = host.flights(COMPUTE, 0, |flights, _| {
                    let [(fence, Some(t))] = flights else { return None };
                    Some((*fence, t.indexed_textures, t.registry_unknown,
                        t.names_mip(std::iter::once(&keep[0].0)),
                        t.names_mip(std::iter::once(&keep[1].0))))
                }).flatten();
                host.sends_signal(&mut submitted, true);
                let copied = submitted[GRAPHICS];
                assert!(copied > free);
                let blocked = host.fences[GRAPHICS].GetCompletedValue() < copied;
                gate.Signal(2).unwrap();
                assert!(reached(&host.fences[GRAPHICS], submitted[GRAPHICS]));
                assert!(reached(&host.fences[COMPUTE], pending));
                host.settle(&mut submitted, WHY_READ);
                assert_eq!(line().lists, 0);
                assert_eq!(observed, Some((pending, scope == Indexed, stale, !stale, false)));
                assert_eq!(progressed, !broad);
                assert!(blocked);
                assert!(before < pending);
                assert_eq!(unrelated, if broad { pending } else { before });
                assert_eq!(dependency, pending);
                for view in [&current, &staged(Some(&alias))] {
                    assert_eq!(
                        host.texture_fences
                            .lock()
                            .unwrap()
                            .required(view, submitted[GRAPHICS]),
                        submitted[GRAPHICS]
                    );
                }
                verify(&outputs[0], &inputs[0]);
                if !stale { verify(&outputs[1], &inputs[1]); }
                let done = host
                    .send_lists(&mut submitted, COMPUTE, &reads, None)
                    .unwrap();
                assert!(reached(&host.fences[COMPUTE], done));
                for out in &outputs {
                    verify(out, &inputs[src]);
                }
            }
        }
        assert_eq!(info.GetNumStoredMessages(), 0);
    }
}
