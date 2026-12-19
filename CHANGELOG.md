# Changelog

## 2.10.0

### Found

- The 2.9 field sessions (two runs on the primary machine and 204 five-second windows on a second 32-core / 32 GB adapter) showed long cold startup (`first_post_startup_ms` ~26.5 min), thousands of CPU-side residency waits (1,391 ms), blocked late DirectStorage reads, high submit/barrier amplification, memory pressure peaking past 36 GB private, and unmeasured gameplay-only metrics due to menu frames and unmatched vendor markers.
- No live title binary or full gameplay run was available in the build environment; all runtime behavior changes below are verified by unit tests, WARP/Agility 620 GPU-validation replays, and isolated shader/storage/audio fixtures. Gameplay FPS, cold launch wall-clock time, and live frame pacing remain field-only.

### Audio

- Ordered command acceptance and bounded result slots in `apu.rs` and `opus.rs`, with worker creation ahead of consumption and fence-owned heap-range leases in `audio.rs` (`DAIRI_DSP_LEGACY_CONVOLUTION=1` restores the legacy convolution path).
- Consumer-credit XMA scheduling prioritizes depleted playable rings before speculative decode, and partitioned convolution retains the prior input block with overlap-save.

### Graphics, Descriptors, and Residency

- Title view and sampler writes target a CPU-only mirror; `Host::submit` seals dirty slots under making stripes and publishes immutable pages via a bounded GPU publisher fenced across direct and compute readers (`DAIRI_DESCRIPTOR_PUBLICATION=0` restores the legacy path).
- Stage metadata and DXIL feature flags scope reader coverage to title heaps actually addressable by the pipeline, allowing private-table bindings to retire obsolete holds without stalling title-slot publication.
- All temporal upscaler/reconstruction contexts (SR, RR, FSR, XeSS) advance request serials before possible skips and reset history on first use or failed/skipped predecessors.

### Submission, Barriers, and CPU Wall

- `barriers::record_ordered_batches` coalesces consecutive conflict-free barrier batches into one deduplicated global group and one texture group (capped at 512 textures), preserving split/discard boundaries, overlapping subresources, and placed alias flags.
- Closed-list program replay expands to 1024 words, adds root CBV opcodes, supports compute-queue (`kind == 2`) multi-dispatch replay, and validates 16-byte sampler descriptors and image-stage sequences (`DAIRI_CLOSED_PROGRAM_LISTS=0`, `DAIRI_SUBMIT_MERGE=0`, `DAIRI_BARRIER_BATCH=0`).
- `list/thin.rs` separates rewrite observers from worker handoff batons, moves priority-loan graph updates outside the recording lock, bounds TLS submission/prep scratch under memory pressure (`DAIRI_THIN_EVENT_WAIT=0` restores 500 us/1 ms polling), and avoids unnecessary `governor::Wake` dirty writes when idle.

### Heap Feed and Memory

- `heapfeed.rs` and `staging.rs` unify direct mapped-heap route accounting, tail-join small adjacent scratch snapshots (`DAIRI_HEAP_TAIL_JOIN=0`), defer unflushed writes cleanly on staging allocation failure instead of dropping tail blocks, and reject new GPU-upload ring arenas when memory pressure is active.
- `staging::trim`, `heapfeed::trim_uploads`, `descriptor::host`, `dstorage/scratch.rs`, and `pipeline::driver::trim_idle` release idle allocations and helper processes under `pressure::pressed()` and drop released native objects outside all locks.

### Compute and Shaders

- `host.rs::compute_lists` and `Host::mips_send` scope texture-upload waits to matching host/registry resources across direct and compute queues (`DAIRI_TEXTURE_FENCES=0` restores broad mip ordering) while preserving conservative waits for indexed and unknown readers.
- The shader translator coalesces shifted raw buffer loads, lowers `movrel` via binary muxing, and schedules independent explicit-LOD texture samples within a block while preserving exact `EXEC` and quad-kill semantics.

### Streaming and DirectStorage

- `dstorage/join.rs` promotes shared decodes to blocked-read priority and staging share when a title-blocked follower joins (`DAIRI_DSTORAGE_JOIN=0`, `DAIRI_DEADLINE_LOANS=0`).
- `dstorage.rs` adds bounded 16-entry lookahead on staging refusals with fairness caps, serializes per-lane fence dispatchers, keeps cancelled mip holds in `retiring` until destination writes finish, and reports exclusive Read/Inflate/Unpack/Write/Store/MipLanding timings in `dstorage queue`.
- `texevents.rs` falls back to exact-size dedicated allocations when small shared-arena cuts fail, and `mips.rs` retains prior images on failed detiles and retries the full active level set.

### Cold Startup and Pipelines

- `pipeline/make.rs` and `pipeline.rs` schedule compilation by shared shader-stage readiness (`DAIRI_PIPELINE_DEPENDENCIES=0`), persist warm pipeline manifests v2 across compatible builds, assign startup workers to distinct physical cores before releasing them for gameplay, and shed idle/pending translated DXIL under memory budgets (`LARP_SHED_DXIL=0`).
- Clean shutdown paths (`exit`, console close, `TerminateProcess`, lifecycle `end`, and `run.rs`) terminate isolated driver-bake helpers (`shutdown_workers`), flush saves, save pipeline caches, log the session summary, and drain logs.

### Telemetry and Frame Generation

- `reflex.rs` pairs simulation start and origin tokens through `Host::present` atomically under one lock, separating non-gameplay frames (`latency_non_gameplay`), duplicates, failures, and wrap/overflow ambiguity from matched gameplay intervals (`gameplay_fps_*`, `gameplay_severe_hitches`, `gameplay_over250ms`).
- `host.rs`, `cardzones.rs`, and `busy.rs` report gameplay-scoped phase averages (`gameplay_frames`, `gameplay_prep_us_avg`, `gameplay_thin_wait_us_avg`, `gameplay_heapfeed_us_avg`, `gameplay_gpu_wait_us_avg`, `gameplay_draws_avg`, `gameplay_card_frame_us_*`, `gameplay_cpu_*`, `gameplay_dstorage_*`).
- `dlssfg.rs`, `xefg.rs`, and `tools/dairi-loganalyze.mjs` report requested vs. advertised vs. effective frame-generation multipliers (`frame_generation_requested_x`, `frame_generation_advertised_x`, `frame_generation_effective_x`) and the active gate reason (`frame_generation_gate_reason`, `fg_gate=...`) without altering player settings.

### Verification and Limits

- `scripts/check.ps1 -Scope Full` passed (runtime crates, `larp`, `tools/bench`, `tools/loganalyze.test.mjs`, `tools/release-check.mjs`, launcher frontend tests/build, and `launcher/src-tauri` tests).
- WARP Agility 620 GPU-validation replays passed for descriptor publication, closed program/compute/merged list reuse, and forward/reverse mip upload ordering with zero unexpected validation messages.
- Live gameplay FPS, cold-start wall-clock duration, and multi-hour session memory behavior remain unverified in this build environment and require field testing.

## 2.9.0

### Found

- The 2.8 field sessions showed significant shader card time, CPU submission and recording pressure, and long paging and I/O waits. Residency alone recorded thousands of CPU-side waits, with the longest exceeding 100 ms.
- Cold pipeline permutations can share the same untranslated shader, leaving otherwise available workers blocked. On hybrid systems the Windows default graphics adapter can also lack required D3D12 features, producing a gameplay cache with incompatible wave and heap limits.

### Graphics and card time

- Reuse closed whole-texture copy, draw and dispatch lists with stable, validated bindings. Root CBVs, SRVs, UAVs, sampler tables and eligible read-only image tables retain their exact resources. Rebinding and work still in flight are checked before replay. The caches are bounded and release idle recordings under memory pressure. Fallbacks are DAIRI_CLOSED_COPY_LISTS and DAIRI_CLOSED_PROGRAM_LISTS.
- Merge consecutive compatible submissions and barrier groups while preserving execution order, resource identity and fence dependencies (DAIRI_SUBMIT_MERGE).
- Preserve native compute command-list types and allocator types. Split direct-only texture transitions out of the compute queue and fence both sides. Preserved contexts are enabled on capable devices (DAIRI_PRESERVE_ASYNC).
- In Wave64 programs lowered to Wave32, each wave reads only its peer's exchange word. Related words share group barriers, and one lane per host wave publishes the pair. Lower and upper halves, partial EXEC, operand order and empty masks are preserved. The passes use LARP_SHADER_OPT bits 131072, 262144 and 524288.
- Disjoint, idle fed-heap stripes can write directly to mapped GPU memory even after an earlier staged upload. Overlapping writes keep the ordered staging path, and final overlapping snapshots are copied from the latest authoritative source.
- Private per-recording descriptor slots can publish while residency is pending. Layer-owned buffer work, explicit texture transfers and proven closed recordings use only their referenced paging fence values. Unknown title heap readers retain the full fence gate. Queue-wait failure restores the prior watermark before falling back to a CPU wait (DAIRI_PRECISE_RESIDENCY).
- If the default Windows adapter fails the required D3D12 feature probes, try compatible hardware in high-performance preference order. A compatible default is retained (DAIRI_ADAPTER_FALLBACK).

### CPU, streaming and first launch

- The submitter parks on progress from its own recording batch and on heap-writer completion, with existing ordered execution (DAIRI_THIN_BATCH_PARK, DAIRI_HEAP_WRITER_PARK).
- Short title-fence polling and CPU Sets place sustained heavy title threads on distinct eligible physical cores while respecting affinity restrictions (DAIRI_FENCE_SHORT_POLL, DAIRI_TITLE_PHYSICAL_CORES).
- Concurrent immutable compressed file requests share one decode with separate destination completion and cancellation. Urgent consumers lend priority through known producer edges (DAIRI_DSTORAGE_JOIN, DAIRI_DEADLINE_LOANS).
- Startup prepares unique shader stages ahead of eligible cold PSOs, retains burst workers across startup phases, and holds entry into gameplay through outstanding compilation. The tail queue indexes unique stages across shared permutations (DAIRI_PIPELINE_PRETRANSLATE, DAIRI_PIPELINE_COLD_INDEX).
- Cold driver PSO baking can use bounded, rotating helper processes on the selected adapter. Returned blobs must be accepted by the live device, with normal compilation available on failure (DAIRI_DRIVER_BAKE).
- Shader CFG analyses propagate changes through predecessor and reverse-use edges. Long trivial-phi chains use path compression, and successful cache misses return the translated object directly after cache publication. Gameplay-cache preparation requires a compatible host so its wave mode and descriptor limits match the device.

### Verification and remaining field work

- WARP and native Agility 620 GPU validation covered closed lists, changed bindings, exact texture and buffer outputs, ordered barriers, true compute handoffs and delayed residency. The new residency replay copied 4 KiB exactly while unrelated paging was blocked and verified distinct direct and compute fence requirements with zero validation messages.
- The paired Wave32 publisher reduced the representative eight-exchange native dispatch from 32.69 to 31.23 microseconds. WARP and native validation matched 262,144 words exactly. These are isolated shader measurements.
- The cold forwarding-phi and queue tests passed. A captured corpus of 2,589 containers was available, but a preliminary isolated debug run had no compatible host selected. A complete cold title launch and the ten-minute target remain to be verified on the game PC.
- Title heap updates reachable by computed indices still use the synchronous residency guard when earlier GPU readers may be live. Gameplay FPS, card time, actual residency wait reduction and the field device-removal sequence require a new title run.
- The next gameplay log should be compared for the card profile, preparation time, native queue settings, residency wait counts and duration, the startup translation and PSO totals, late reads, device removal and hitch tails. Player graphics settings and the exactness requirements remain in force.
- Build and packaging are handled separately.

## 2.8.0

### Original improvements

- Mixed heap sends write disjoint idle ranges directly to their final GPU addresses. The first fill uses that same mapping. In-flight readers and overlapping writes keep their ordered staging path.
- The shader translator issues independent reciprocals as soon as their operands are ready within the same block. Operands, precision, and the consumer chain stay intact. The captured 640 by 360 pass matched bit for bit on WARP.
- The GPU detiles eligible small streamed mips and mip tails from compact upload windows. Only the bytes the detiler can address are staged. CPU consumers keep the CPU path.
- A DirectStorage request that becomes urgent during pacing, file I/O, or an intermediate decode gets priority and restores its original CPU affinity before the next decode. Bulk requests can stay on efficiency cores or a secondary cache domain.
- The CPU governor estimates recent frame and recording demand from native thread samples. It parks only the number of workers needed to cover the estimated deficit and wakes them when preparation ends or a storage read becomes urgent.

### Additional changes

- Early title signals publish after their preceding CPU-visible writes and readbacks. Disjoint ranges of one texture can share a barrier call. The fenced GPU upload ring is enabled on capable adapters. Their respective fallback switches are DAIRI_EARLY_TITLE_SIGNALS, DAIRI_BARRIER_BATCH, and DAIRI_HEAP_RING.
- Ray tracing copies reserve space for the recorded source revision. Static compaction uses the available size query. Updatable results retain sufficient capacity for another refit. DRED remains enabled by default on native Windows.
- DirectStorage uses fast-bcpack with the existing decoder as a compatibility fallback. The original BC7 option still works. The disk cache identifies both decoder versions and the active settings.
- Storage prediction is disabled by default. The last playable trace matched 576 of 5,715 speculative reads. No automatic image-quality or player-setting changes were added.

### Verification and limits

- WARP and the GPU debug layer verified exact shader and detile output, heap lifetime, cross-queue texture copies, prefix readback, and ray-tracing refit and compaction.
- The preserved title compute contexts remain opt-in until the original device-removal route can be replayed. Refitting with compaction on the driver with prior hangs and direct system-memory heap access on discrete adapters also require native comparison.
- The 467 captured mesh programs emitted successfully. The SDK validator rejected one due to its declared output footprint. This release preserves the existing mesh output and does not force a fixed host wave size. Live frame time and latency on the original gameplay route remain unmeasured.

### Credits

- SergeAx and the fast-bcpack and bcpack-rs contributors for the CPU decoder.
- The upstream staging contributors and MrEikka/jaxe for the ideas credited in NOTICE.md.

## 2.7.1 (unreleased)

### Found

Several sessions lost the device just after gameplay began. A later run
completed 37,503 frames with preserved contexts off and no recorded activity
from the other four paths. The failing runs lacked debug-layer details.

### Changes

- Keep preserved compute contexts, barrier batching, early signals, the staging
  ring and wide detiles opt-in. Their respective switches are DAIRI_PRESERVE_ASYNC,
  DAIRI_BARRIER_BATCH, DAIRI_EARLY_TITLE_SIGNALS, DAIRI_HEAP_RING and
  DAIRI_GPU_DETILE_WIDE. Set one to 1 to isolate it. Batching requires merge.
- Match compute texture layouts to SDK constants and correct the sync and
  access masks for ray tracing and unordered access clears.

### What to check in the next log

Check GPU path settings before gameplay and watch for device removal.
Compare a baseline with only DAIRI_PRESERVE_ASYNC=1 under the debug layer.

### Not done and why

The synthetic compute copy passed on WARP. The original gameplay barrier
sequence is unavailable, so the cause of the field crash remains unconfirmed.

## 2.7.0

### Found

The long 2.6 session averaged 19.3 fps with 523 severe frames in 6,799 seconds.
Private memory peaked at 34,497 MB and free commit fell to 613 MB. An earlier
assertion followed 362 MB free. Neither observation proves an allocation failure.
The two worst pauses included 1,766 and 1,529 ms in submission. Worker activity,
paging and presenter waits overlapped. Their durations cannot simply be added.
The 640 by 360 list led 627 sampled rankings. Its longest draw run identifies a
candidate, not the cost of an individual shader.

### Changes of behaviour

- Retired automatic scale overrides. The player's explicit picture and plugin
  settings persist. Automatic generation requires 60 qualifying frames above
  the configured floor (at least 40 fps) for 2x. Explicit modes remain available.
- Eligible idle upload heaps use mapped writes. DAIRI_HEAP_DIRECT=0 forces staging.
  Pending copies and unfinished readers still prevent direct writes.
- DAIRI_COMMIT_RESERVE=0 restores the earlier reserve. DAIRI_STORE_LRU=0 stops
  recycling equal-size unpinned cache records. Published pipelines stay alive.
- DAIRI_BARRIER_MERGE=0 disables merge comparisons.
  DAIRI_ASYNC_COMPUTE=0 disables async compute.
- DAIRI_GOVERNOR_WAKE=1 selects condition waiting instead of a yield.
  DAIRI_HIGH_RES_TIMER=0 disables the focus timer. DAIRI_BG_IO=1 requests
  background writer scheduling. DAIRI_PAD_FAST=0 restores normal pad polling.
- DAIRI_LOG_ASYNC=1 queues ordinary short lines. Direct output can overtake
  them and a forced exit can lose the tail. Warnings stay synchronous.
- DAIRI_CARD_SPANS=1 adds first-span samples. DAIRI_AIM_TRACE=0,
  DAIRI_PAD_TRACE=0, DAIRI_MAP_TRACE=0 and DAIRI_FRAME_HISTORY=0 disable
  individual traces. Existing card timing controls still apply.

- Async compute keeps native title contexts by default. Surplus CPU workers use
  independent host translation slots. DAIRI_PRESERVE_ASYNC=0 restores title
  worker expansion. DAIRI_HEAP_RING=0 selects the normal busy staging allocator.
- DAIRI_STREAM_PREDICT=0 disables learned read-ahead. DAIRI_AIM_PREFETCH=0 turns
  off the tighter admission interval on aim. DAIRI_GPU_DETILE_WIDE=0 restores
  the old GPU detile size restrictions.
- DAIRI_WAITABLE_PRESENT=0 removes the native flip-chain latency wait.
  DAIRI_UI_DISPLAY_CAP=0 removes menu and map synchronization to the display.
  DAIRI_REFLEX_PRESENT_EXACT=0 restores the previous Present marker placement.
  DAIRI_EARLY_TITLE_SIGNALS=0 restores the previous landing batch boundaries.

### Launcher

Reports thread count, RAM, adapter count, vendor code and VRAM. Small custom
pagefiles get a size recommendation. The next launch checks for an assertion
note. No automatic settings repair or pagefile change.

### What to look at in the next log

Compare matched routes and toggle one switch per run. Check these summary keys.

| Area | Check |
|---|---|
| Picture and pacing | image_boost_ups and image_boost_downs stay zero. Check frame_generation_auto_held below 40 fps. |
| Heap | heap_mapped=1 on eligible hardware, heap_direct_bytes rising, combined heap time below 3 ms and prep below 5 ms |
| Memory | commit_sweeps under pressure, private below 18 GB and free commit above the configured reserve |
| Submission | barrier_calls_saved, queue_executes, compute_submissions and card profile first_spans_us. Compare GPU time and verify the same pixels. |
| CPU | governor_over_4ms and thin_timeouts toward zero. Compare thin_park_us to total submission time. Check timer_acquires and timer_releases across focus changes. |
| Aim and map | aim_windows_dropped=0, aim_over_50ms=0 and map_pan_over_25ms=0. Compare pad_camera_age_avg_us and pad_fast_polls. |
| Hitches | over_250ms=0, falling over_100ms and frame_variance_us2. Preserve the assertion note on failure. |
| Pipelines | Compare cold and warm first_post_startup_ms, pso_post_built, pso_post_loaded, pso_post_waits and pso_post_wait_us. Target zero waits. |
| Logging | Compare log_writer_us per log_writes with log_async=0 and 1. Formatting is outside this measurement. |

### Not done, and why

No live game, image comparisons, travel markers or cross-adapter traces were
available. The CPU replay measures synthetic work. It cannot certify GPU time,
memory, input latency or frame rate. Request-history prefetch is available. Scope pipeline warmup still needs
a reliable shader identity. The ranked shader replacements need captured inputs.
Signals now land at an eligible prefix. Further advancement requires a verified dependency trace. The disk pipeline cache can still
miss and the first post-startup interval may be a menu. See docs/v2.7-plan.md.

## 2.6.0

Full power: more frames from the same PC without touching the picture.
Aimed at what the 2.5.1 playtest showed: 20.7 fps on average (median
16.7, 1% low 8.2) at a render of 1968x1104, the card busy 40 ms a frame,
the processor busy 90% of the time and saturated 75%, 16.3 ms to prepare
a frame, 429 s of worker time inflating zlib, and governor waits of up to
65 ms. The title is not installed on the machine this was built on, so
**no in-game effect below is measured**: each is UNMEASURED until the
next log. What is tested is the policy each change follows (unit tests)
and that the build and its checks pass. Nothing lowers the picture: no
resolution, detail, distance, shadow, texture, effect, ray tracing or
upscaler setting changes, and no draw is skipped.

### Found (from the 2.5.1 playtest log)
- **The card is the first limit in play.** `card_frame_us_avg=40017`
  (most 54,107) for frames of 41 to 83 ms; in play the card was busy 38
  to 54 ms of each frame. The card line's busy share was
  50 to 90% in most reports and over 90% in 29 of 205.
- **The title's own async compute is off.** The recording threads added
  over the title's 5 (7 in all here, `DAIRI_SUBRENDER_WORKERS`) reuse the
  slots of the title's async compute contexts, so the patch turns its switch off ("recording threads:
  7 ... async compute off"). The card line's "compute 0.00 ms in 0.0
  lists" is that, not a fault of the host queue.
- **Preparing a frame is mostly small sends and preludes.** Of 16.3 ms:
  small sends 166.5 ms a second (about 0.73 ms a submission, 11
  submissions a frame), preludes 95.6, texture sends 45.5, execute 41.6,
  begin 35.4, after 25.7.
- **Inflating zlib cost 429,391 ms of worker time**, BCPack 1,188 ms. The
  result store kept the BCPack part only.
- **The governor's longest wait was 65,054 us** against a 4 ms budget:
  waiters slept 1 ms at a time at below-normal priority on a busy PC.
- **Memory pressure began at 251 s and never ended** (free commit 2.2 to
  5 GB). From then on the arena gave every free page back, so every page
  it handed out was fresh: 6,767 MB warm against 89,038 MB fresh.
- **The latency was 108 ms on average, 970 ms at the 99th percentile.**
- **The image boost stayed at the player's scale, as it should.** The
  next rung (native) would need about 1.69 times the card's time; in play
  that was 64 to 91 ms against a 75% room of 31 to 62 ms. Only the menus,
  in the first two minutes, had room.
- **Mips held back are made where their bytes land.** 6,491 held back,
  6,722 made at landing, off the frame's thread; 2,492 made inside a
  frame's preparation in 17.6 minutes.
- **Detiles were still mostly on the processor**: 2,064,892 against
  78,027 on the card, 70% of them tails.

### Changes of behaviour
- **Profiles every 5 s** (Phase 0). The card's ten longest host lists by
  its own clock with their draws, dispatches, ray-tracing builds,
  barriers, targets and longest pipeline (`card profile`,
  `DAIRI_CARD_PROFILE=0` turns it off); the parts of preparing, with small
  sends split by kind (`prep parts`, `DAIRI_PREP_PARTS=0`); and processor
  time by thread name (`cpu profile`, `DAIRI_CPU_PROFILE=0`). Costs are in
  each commit; all well under 0.1 ms a frame.
- **The governor wakes its waiters as the preparing ends** (C3). A waiter
  waits on a signal the submitting thread gives, for at most what is left
  of its 4 ms, at normal priority for the wait. The 5 s line counts
  `woken_by_prep_end`. `DAIRI_GOVERNOR_WAKE=0` sleeps 1 ms at a time as
  before.
- **Inflated zlib results are kept on disk** (C2). The result store also
  keeps zlib results of 16 KiB and up, byte for byte what the inflate
  gave; a later run reads them back instead of inflating again. Its cap
  goes from 256 GB to 20 GB (`LARP_DSTORAGE_CACHE_GB` and the launcher's
  cap still win). A 5 s `dstorage store` line and `dstorage_store_hits` /
  `dstorage_store_saved_ms`. `DAIRI_ZLIB_STORE=0` keeps zlib out.
- **The arena keeps a quarter of its free pages under pressure** (own
  idea). 64 MB on a 32 GB PC, the lowest pages, which are handed out
  next; the rest still go back. In the allocator's simulation 60% of
  hand-outs are fresh instead of 100%. `DAIRI_ARENA_KEEP_UNDER_PRESSURE=0`
  keeps none as before.
- **Frame generation "Auto" steps aside while frames are late** (F, off
  by default). Besides the 40 fps floor it pauses while the latency stays
  over 80 ms for 30 frames, resumes under 70 ms for 60, and asks for 3x
  once the base holds 60 (back to 2x under 55). Logged as `frame
  generation auto: ...`; `frame_generation_late_pauses`,
  `frame_generation_count_switches`.
- **`larp nvprofile --power max`** sets "Prefer maximum performance" in
  dairi.exe's own NVIDIA profile and prints the value it had
  (`power_before=`); `--power <value>` puts it back.

### Launcher
- **"Maximum performance"** (M), a switch beside "Performance over
  quality", off by default. Turning it on asks once, in plain words.
  While the game runs: the fastest power plan (Ultimate, else High
  performance, else the active one), minimum processor state and cores
  kept unparked at 100%, the game above normal priority, and on an NVIDIA
  card the game's own profile prefers maximum performance. Every change
  is a line in the launcher's log. What to put back is written to
  `maximum-performance-undo.json` before the first change and put back
  when the game closes, or at the next start of the launcher if it or the
  PC stopped first. Hardware-accelerated GPU scheduling, Game Mode and
  Memory Integrity are only reported, each with how to change it; programs
  taking 2% or more of the processor are named, never closed.
- **"Clear DirectStorage Cache"** in the storage panel removes the result
  store while the game is not running.

### What to look at in the next log
| Change | Log line or key | Value to hope for |
|---|---|---|
| Card profile | `card profile: the last 5 s` | names the lists that hold the 40 ms; barriers a frame |
| Prep parts | `prep parts: the last 5 s` | says which part of small sends to batch; `prep_ms` ≤ 9 |
| CPU profile | `cpu profile: the last 5 s` | which threads take the processor; busy ≤ 75%, saturated ≤ 40% |
| Governor wake | `governor: the last 5 s` `woken_by_prep_end`, `governor_yield_most_us` | most ≤ 6000 us (from 65,054) |
| zlib store | `dstorage store: the last 5 s`, `dstorage_store_hits`, `dstorage_store_saved_ms` | second run: `dstorage_inflate_cpu_ms` −70% (from 429,391) |
| Arena under pressure | `arena_warm_mb` / `arena_fresh_mb` | warm keeps growing after `memory pressure began` |
| Frame generation auto | `frame generation auto:`, `frame_generation_late_pauses` / `_count_switches` | off while latency > 80 ms; no flapping |
| Maximum performance | launcher log `Maximum performance:` and `... undone:` lines | each change has its undo line; plan back after close |
| Image boost | card line `boost="rung ..."`, `image_boost_ups` | climbs only when `card_pct` is low |
| Hitches and latency | `severe_hitches`, `latency_avg_ms`, `latency_p99_ms` | ≤ 1/min; ≤ 80 / ≤ 250 ms |

### Not done, and why
- **Card to 28 ms (G1)**: the card profile comes first; without it no
  list or barrier can be named. The title's async compute is off because
  of the added recording threads; whether 5 threads with async compute
  beats 7 without it can only be measured in play
  (`DAIRI_SUBRENDER_WORKERS=5` gives that comparison).
- **Preparing on several cores, batched small sends (C1)**: the order of
  sends is the order the card must see; batching without the prep-parts
  split could reorder copies the title waits on. The split is in this
  build. ExecuteIndirect has no proof of the same picture.
- **Detile cache and GDeflate (C2)**: detiles on the processor cost
  about 6 s a session (2.06 M at a few us); GDeflate needs the
  DirectStorage runtime's card decompression, which the layer does not
  have.
- **Image boost thresholds and mips (Q)**: checked against the log above;
  both did what they should, so neither changed.
- **More pipelines kept ahead**: 4,229 stopped at the commit ceiling
  (19,617 MB) while memory was already pressed; raising the ceiling would
  feed the pressure.
- **The NVIDIA power mode is put back at the first start after the
  switch is turned off, not at every close**: the setting lives in the
  game's own profile, which acts only while the game runs, and putting it
  back at every close would ask for administrator approval twice a
  session.
- **The targets** cannot be checked without the game; the table above
  gives the line for each.

## 2.5.1

A fix for the freezes the 2.5.0 playtest showed: 90 freezes of 2.5 to
6.4 s, one every 37 s, each ending as the memory line was written.

### Fixed
- **The memory line froze the game.** 2.5.0 added `host_heaps_mb`, read
  with `HeapSummary` once a walk (every 30 s). That call holds each Windows
  heap's lock while it walks the heap, so every thread that allocates from
  it, the title's and the driver's, waited. With 6 GB in the heaps the
  waits grew from 2.5 s to 6.4 s over the session. The figure is gone from
  the line; the walk of the address space stays (it was in 2.4.0 too,
  without freezes).
- **The CPU governor's waits ran far past 4 ms.** A wait slept half a
  millisecond at a time, and a sleep lasts at least a timer tick, longer
  for a below-normal thread on a busy PC: waits reached 28 ms in ordinary
  play and 99 ms at most. Now no sleep begins that could end past the 4 ms
  budget.

### To check in the next playtest
- No `frame interval exceeded threshold` of a second or more lined up
  with a `memory:` line; `severe_hitches` back near 2.4.0's (23).
- `governor: the last 5 s` `longest_yield_ms` at 4 or so;
  `governor_yield_most_us` in the summary near 4000 (a thread's late wake
  on a full PC can still add a little).

## 2.5.0

Nine fronts aimed at what the 2.4.0 playtest showed: the 10.5 s freeze
after the menus, a PC 92% busy at 20 fps, reads the title waited on for
two seconds, an input lag of 183 ms, and a card that sat idle with no
number to say so. The title is not installed on the machine this was
built on, so **no in-game effect below is measured**: each is marked
UNMEASURED. What is tested is the policy each change follows (unit
tests), and that the build and its checks pass. Nothing lowers the
picture by default. The few frames the early upscaler features may skip
are counted and logged, and the only lowering of quality is in the
launcher, behind a box that is off.

### Found (from the playtest log)
- **The freeze after the menus was the upscaler being made.** Its Ray
  Reconstruction feature was created inside a frame in play (8,765 ms,
  `dlss_feature_make_most_ms`), and the standby Super Resolution copy
  right after it (822 ms). Together they made one 10.5 s freeze. The
  title creates its upscaler context about 84 s before the world.
- **The processor is the limit, not the card.** 20.2 fps on average with
  a 1% low of 8.1, the processor 92% busy, and hitch lines that found up
  to 25 threads ready with none running. Preparing a frame's submissions
  took 16.1 ms at 5,729 draws, as one figure with no stage named.
- **Blocked reads waited for each other.** 1,105,139 of 1,729,475 reads
  were ones the title was blocked on, and 43,270 of them were late. One
  read waited 2,069 ms for a worker and 2,081 ms in all. The weighted
  round robin among blocked reads moved every waited status forward a
  little, so each waited the longest. Reads ahead could also start past
  a blocked read that did not fit the staging buffer.
- **The card's time was not measured.** The frame line's "ms on the GPU"
  was the processor's wait for the card. It read 0.0 when nothing waited.
- **Memory held 4 GB free at best.** `private_mb_most=30409` and
  `commit_free_least_mb=3010`, with a 14 GB working-set floor that
  stepped down only under 1 GB free. 5.3 GB of the host's private bytes
  were `host_other_mb`, with nothing to say what they were.
- **Detiling was still mostly on the processor.** 2,126,733 detiles ran
  on the processor and 77,095 on the card.
- **Input lag 183 ms on average, 330 ms at the 99th percentile.** The
  pad's state could be up to 8 ms old when the title read it.

### Changes of behaviour
- **The upscaler features are made early** (F4). When the title creates
  its upscaler context, both features are made on a thread of their
  own: Super Resolution first, then Ray Reconstruction. They are run on
  a list of the layer's own and waited for on the graphics queue. If a
  frame would upscale while one is still being made, it keeps the
  picture from before instead of waiting, for at most 30 frames. Those
  frames are counted, and the first is logged. Past that it waits at
  most 3 s, and says so. `DAIRI_DLSS_EARLY=0` turns it off. Tested: the
  order of the two and the bound on skipped frames. UNMEASURED.
- **A governor for the layer's background threads** (F1). Every thread
  says what it is: frame-critical, near-frame or background. A
  background worker between two pieces of work waits, 4 ms at most,
  while a frame is being prepared and fewer processors are idle than the
  frame uses. Only reads ahead and blob writes are paced. Pools that run
  inline on the title's thread when full are measured but never held.
  `DAIRI_GOVERNOR=0` turns the waits off. Tested: the waiting rule.
  UNMEASURED.
- **A hitch names the maker of a thread that has no name** (F1).
  "(title)" means the title's image made it; otherwise it is
  "(started in <module>)", with no folders.
- **Blocked reads go first in every way they can wait** (F3):
  - Among blocked reads, the queue whose waited status lands soonest
    goes first. Any read past 250 ms goes before those, oldest first.
  - Reads ahead no longer pass a blocked read, and they hold at most
    half the staging buffer.
  - A read ahead the title starts to wait on is promoted in place.
  - A blocked read's decode takes the next free decode slot.

  Tested: each order. UNMEASURED.
- **Preparing a frame is timed by stage, in every build** (F2). This
  adds one clock read a stage. **The refresh batch answers a run of
  refreshes on one copy from its last lookup**, about 14,000 a frame.
  What is gathered stays the same, and that is tested. Starting
  preparation earlier was not done (see below). UNMEASURED.
- **The host pad is read just before the title's next read** (F5). The
  poll thread learns the title's rhythm from the median interval of its
  last reads. It then also reads the host 1 ms before the next read is
  due, and no sooner than 2 ms after its last poll. The image is not
  warped, and the mouse path is not touched. `DAIRI_PAD_LATE=0` turns it
  off. Tested: the rhythm and when the next read falls. UNMEASURED.
- **The working-set floor steps down early** (F6). Under 4 GB of free RAM
  it no longer rises, and it steps down an eighth a line. Under 1 GB it
  steps down a quarter, as before. Tested. UNMEASURED.
- **The card's busy time comes from its own clock, in every build**
  (F9.1). Each list takes a timestamp at its start and at its close; the
  copy queue's lists take none. The old figure is now named for what it
  is: waiting for the card. `DAIRI_CARD_MS=0` turns the timestamps off.
- **Image boost** (F9.5), a setting: `image_boost` (`LARP_IMAGE_BOOST`),
  on by default. It renders more, never less. While the processor is the
  limit and the card idles, it asks the title for a larger render than
  the player's mode, one rung at a time (0.77, then 1.0). It climbs only
  while the next rung's estimate stays under 75% of the frame for 30 s,
  never in the first 2 minutes, 2 minutes apart, and at most 3 times a
  session. It steps down after two reports over 90%. The player's scale
  is the floor. Each step is one frame reset of the title's. Tested: the
  rungs and their timing. UNMEASURED.
- **Frame generation "auto"** (F9.6), a new `frame_generation` choice
  that is off by default. It gives 2x while the title's own rate is over
  40 fps, or over the player's floor where that is higher, through the
  existing base-pace hysteresis. At 20 fps it stays paused, which is why
  it is not the default. Tested. UNMEASURED.
- **Frame-rate match** (F7), a setting: `frame_rate_match`
  (`LARP_FRAME_RATE_MATCH`), off by default. Every 5 s it measures the
  rate of the slowest tenth of frames (p10) and caps the pacing clock
  there:
  - Two reports in a row under 90% of the cap bring the cap down to that
    rate.
  - Two reports at 97% or more raise it by 2 fps.
  - The cap stays between 20 fps and the player's own cap, and it only
    lowers that cap.

  Tested: the p10 and the steps. UNMEASURED.

### Fixes
- **The frame-rate cap is set again when the title's interval crossed
  it** (F8). Between the title's read of the cap and its set of the
  clock, a cap that the settings stored was left under the title's
  60 Hz. It stayed there until the next reset. Tested.

### Measurements added
- `prep stages: the last 5 s (ms, all submissions)`: the ms of each
  stage of a submission, plus `batch_lookups` and `batch_last_hits`.
- `governor: the last 5 s`: `background_cpu_ms`, `frame_cpu_ms`,
  `yields`, `longest_yield_ms`, `demand_cpus` and `free_cpus`.
- `dstorage queue: the last 5 s`: queue wait p50, p99 and max for
  blocked reads and for reads ahead, promotions, and staging refusals.
- `pad: the last 5 s`: the right stick's reach in five bins, its step
  against the time between polls, the distinct values its x axis took,
  and `poll_to_use_p50_ms` and `_p99_ms`.
- `card: the last 5 s`: `card_ms`, `frame_ms`, `card_pct`,
  `cpu_saved_ms` (the pieces the card detiled, at the processor's own
  `cpu_us_a_piece`), and the image boost's rung.
- The memory line adds `host_modules_mb`, `host_heaps_mb`,
  `host_large_mb` and `host_large_count`. These are facts of the host's
  share; `host_other_mb` is as before.
- New summary keys:
  - `dlss_early_made`, `dlss_early_used`, `dlss_early_skipped_frames`,
    `dlss_early_waited_ms`
  - `governor_yields`, `governor_yield_most_us`,
    `governor_background_cpu_ms`, `governor_frame_cpu_ms`
  - `card_frame_us_avg`, `card_frame_us_most`, `card_cpu_saved_ms`
  - `image_boost_ups`, `image_boost_downs`
  - `frame_match_changes`, `frame_match_cap_least`
  - `dstorage_inflate_cpu_ms`, `dstorage_bcpack_cpu_ms`, which are timed
    in every build

### Launcher
- **Auto-Tune no longer lowers the picture.** A new box, "Performance
  over quality", is off by default. Without it, Auto-Tune keeps the
  player's own console profile and ray tracing, and its reasons say
  that it did.
- **Tune from Last Session** reads the last session's summary and GOALS
  lines and gives its reason in one line. It changes only what leaves
  the picture as it is:
  - frame-rate match goes on for uneven frames (1% low under half the
    average, or more than 0.5 severe hitches a minute)
  - Reflex goes on over 90 ms of input lag
  - frame generation goes to auto over a steady 45 fps base
  - image boost goes on when the processor held the frames

  Only with the box ticked does a slow session also get fewer crowds
  (processor-bound) or the next upscaler mode (card-bound). Tested.
- **Presets: Steady, Balanced (the default) and Max fps.** They set
  frame-rate match, frame generation, Reflex and image boost, and never
  a picture setting. A test holds that, and that an untouched
  settings.ini reads as Balanced.
- The upscaling card and tab add controls for image boost, frame-rate
  match and frame generation Auto.
- **The diagnostic bundle** adds the processor's name, the graphics
  driver's version, the power plan by name and GUID, Game Mode, and
  settings.ini. It removes the user's name, the PC's name (`<PC>`) and
  the folders the player chose, replaced by their role (`<GAME>`,
  `<DATA>`, `<CACHE>`, `<SHADERS>`, `<RUNTIME>`, `<LAUNCHER>`). Tested.
- **Every `LARP_` variable of the settings table is read.** A new test
  reads each one through both names and fails on a row nothing parses
  or a name two rows share. The variables the brief flagged (HDR,
  upscaler, Reflex, texture detail, crowd density) were all already
  read, through the table.
- All new text is in every locale, Arabic included.

### Old audit items, checked again (F8)
- The frame.rs lines 425-447 the audit cited are now a test. A real
  race between the title's interval and the cap was found and fixed
  (above).
- Frame generation reset loops: none. The hysteresis holds, and the
  hitch and focus resets are counted.
- The host.rs thread the audit cited (6836-6851) is the lander. It
  never takes the submission lock, so it cannot deadlock against it.
- The submission lock across relay_wait: its waits are already measured
  (`LATE_STATS`, `LATE_WAITED`, hitch GPU wait). The lock's own wait now
  shows as a stage on the prep line.
- The heapfeed FEED lock: the copy already runs after the lock is
  dropped, and `HELD_US` counts it.
- The 10 GiB share threshold is for the other vendors' memory tiers. The
  playtest card's budget was 15,284 MB on the one it does not apply to.
- The residency queue is pruned at the paging fence, so it is bounded.
- The English locale: English is the source text, so there is no file to
  fill.
- The 234 ms poll gap: the 2.4 log shows `input_poll_gap_most_ms=34`,
  and the late pad read above aims at what is left.
- "LARP_ variables read nowhere": disproved by the new test (above).

### What to look at in the next log
| Change | Log line or key | Value to hope for |
|---|---|---|
| Early upscaler features | `DLSS: feature made early`, `dlss_early_made` / `dlss_early_used` / `dlss_early_skipped_frames` | 2 made, used; skipped ≤ 30; `dlss_feature_make_most_ms` not inside play; no freeze over 1 s after the menus |
| Governor | `governor: the last 5 s`, `governor_yields`, `governor_yield_most_us` | yields > 0 at busy times; most ≤ 4000 us; severe hitches ≤ 0.5/min |
| Unnamed threads | hitch "who held it" lines | no `""` names |
| Blocked reads first | `dstorage queue: the last 5 s`, `dstorage_queue_most_ms`, `dstorage_read_most_ms`, `dstorage_blocked_reads_late` | most ≤ 300 ms (from 2069/2081); late −80% (from 43,270) |
| Prep stages and batch | `prep stages: the last 5 s`, `batch_last_hits` / `batch_lookups`, `prep_ms` | the stage that holds it named; hits a large share; prep ≤ 10 ms at 10k draws |
| Late pad read | `pad: the last 5 s`, `timed_polls`, `poll_to_use_p50_ms` | timed_polls > 0; p50 ≤ 2 ms; latency avg ≤ 90 ms, p99 ≤ 160 ms |
| Working-set floor | `working-set floor` lines with `was_mb`, `commit_free_least_mb` | early steps under 4 GB free; least free never under 6000 MB |
| Memory line | `host_modules_mb`, `host_heaps_mb`, `host_large_mb` | names most of the 5.3 GB of `host_other_mb`; `private_mb_most` −25% |
| Card clock | 5-s frame line "card busy (its clock)", `card_frame_us_avg` / `_most` | a real figure, no longer 0.0 |
| Card line | `card: the last 5 s`, `card_pct`, `cpu_saved_ms`, `card_cpu_saved_ms` | card_pct says how idle the card is; detiles on the processor ≤ 10% |
| Image boost | `image boost: a step up` / `a step down`, `image_boost_ups` / `_downs` | steps up only when card_pct is low; no step down loop |
| Frame generation auto | `frame generation: auto`, `frame_generation_slow_pauses` | paused under 40 fps |
| Frame-rate match | `frame-rate match: the cap follows what the PC held the last 5 s`, `frame_match_changes`, `frame_match_cap_least` | few changes; median frame-to-frame change ≤ 4 ms |
| Cap fix | `frame interval: the cap was set again after a title's interval crossed it` | the player's cap holds after a reset |
| BCPack timing | `dstorage_inflate_cpu_ms`, `dstorage_bcpack_cpu_ms` | decides whether BCPack on the card pays |

### Not done, and why
- **Detile on the card (F9.2)**: the processor's detile time a piece is
  now measured (`cpu_us_a_piece`, `card_cpu_saved_ms`) instead of moved.
  2.3.0 measured the small and tail pieces at 1.23 us on average. Moving
  more without the new figure could cost the card more than it saves
  the processor.
- **BCPack on the card (F9.3)**: its processor time was never measured.
  The measure is in this build. The processor path already uses AVX2.
- **ExecuteIndirect batching (F9.4)**: indirect.rs only clamps
  arguments today. Batching draws changes what reaches the card, and
  that cannot be shown to give the same picture without playing.
- **Starting preparation earlier (F2)**: the stage line comes first, so
  the next log can say which stage to move.
- **Dropping kept pipelines under memory pressure (F6)**: make.rs holds
  borrows of them with no bound, so a drop could free one in use. The
  heap caches behind `heap_mb` were not audited.
- **Frame generation auto and frame-rate match are off by default**: at
  the playtest's 20 fps auto stays paused, and the match lowers the cap.
  Both are for the player to choose; the Steady and Max fps presets turn
  them on.
- **Image boost is on by default, with a risk**: each step is one of the
  title's frame resets, which can hitch. It steps at most 3 times a
  session, 2 minutes apart, and never in the first 2 minutes.
- **The targets** (fps +30%, a 1% low of 12 or more, the latency, the
  memory and the read times) cannot be checked without the game. The
  table above gives the line for each.
- Names already in code comments from earlier releases were left as
  they are. Nothing new adds one.

## 2.4.0

Three changes of behaviour aimed at the freezes and the paging the last
playtest showed, and two launcher checks. The title is not installed on
the machine this was built on, so **no in-game effect below is
measured**: each is marked UNMEASURED; what is tested is the policy each
change follows (unit tests) and that the build and its checks pass.

### Found (from the last playtest's log)
- **The freezes wait on streaming, and streaming waits for a CPU.** The
  longest DirectStorage read the title was blocked on took 575 ms, and
  573 ms of that was waiting for a worker to start it
  (`dstorage_queue_most_ms`); of 809,101 reads the title was waiting on,
  581,297 found it already blocked. The reads were not slow; their
  workers, at NORMAL priority, took turns with up to 37 ready threads of
  the process.
- **The faults are not disk reads.** 16,000 to 72,000 page faults a
  second with `hard_faults_per_s=0` while 4 to 5.6 GB of RAM stayed free.
  They are either pages Windows took out of the game's working set and
  handed back on the next touch, or fresh pages being zeroed; no counter
  in the log tells the two apart. The working-set floor below aims at the
  first only. The 6.8 s freeze at load-in faulted 483,743 pages (cause
  `Paging`).
- Long frames are mostly the title's own time (`unaccounted` 100 to
  150 ms of 150 to 300 ms frames), held by starvation (39), the
  presenting thread (51) and paging (9).

### Changes of behaviour
- **Reads the title is blocked on run above the title's threads.** A
  DirectStorage worker serving a read that a title thread sleeps on now
  runs at ABOVE_NORMAL instead of NORMAL, so it starts and decodes ahead
  of the busy render and translator threads. At most a quarter of the
  logical processors (two at least; four on 16 threads) are raised at
  once, so a burst of blocked reads cannot take every core from the
  frame; past that a blocked read runs at NORMAL as before. A worker
  that runs out of work gives its place back. Background reads stay
  BELOW_NORMAL. `DAIRI_BLOCKED_READS=normal` keeps 2.3.0's priorities
  for blocked reads (NORMAL).
- **The workers kept for blocked reads wait above the title's threads.**
  The one worker in six that starts only blocked reads (since 2.2) used
  to sleep at BELOW_NORMAL like the rest. Woken for a blocked read, it
  first queued at that priority behind the title's NORMAL threads (up to
  37 ready) before it could raise itself, which is most likely where
  the 573 ms waits for a worker went. It now takes its place above the
  title's threads when it starts and keeps it while idle. That place
  counts against the same bound, so on a PC with few places the other
  workers' blocked reads may run at NORMAL. A kept worker that finds no
  place free waits at NORMAL and tries again with each read.
- **A read wakes one worker, not all of them.** Every submit and every
  first ask of a pending status woke the whole pool (12 workers on both
  playtest PCs). Most found nothing to do and went back to sleep, after
  taking a turn on an already crowded processor. Now each such event
  wakes at most one worker, plus one kept for blocked reads when a
  blocked read waits. A worker that starts a read wakes the next one
  when more are waiting, so a burst still spreads over the pool.
  Tested: the priorities, the bound across kept and other workers
  together (10,000 random starts, reads and idles), that a kept worker
  stays above while idle, and which workers each state of the queues
  wakes. In-game effect on the late reads and the freezes: UNMEASURED.
- **A working-set floor.** With each memory line (every 5 s) the process
  asks Windows to keep seven eighths of its working set in RAM before
  others' pages: a soft minimum (Windows still trims below it when the PC
  itself runs short), at most half the RAM and never more than leaves
  10 GB to the rest of the PC (16 GB on a 32 GB PC, 6 GB on a 16 GB PC,
  none on 8 GB). While less than 1 GB of RAM is free the floor steps down by a
  quarter a line. It commits no memory. New summary count
  `ws_floor_mb_most`. `DAIRI_WS_FLOOR=0` turns it off. Dropping the
  floor lowers only the minimum: on the build machine, lowering the
  maximum back to Windows' default trimmed a 155 MB working set to 18 MB
  at once, while lowering only the minimum trimmed nothing (both
  measured with the same calls the runtime makes). Tested: the floor's
  sizes, caps and step-down, and that it never asks for an empty working
  set. In-game effect on the soft faults and the paging hitches:
  UNMEASURED.
- **The allocator waits a second before giving back freed pages on PCs
  with 24 GB or more** (200 ms below, as in 2.3.0). A page given back and
  used again is committed and zeroed again, a fault each time; with RAM
  to spare the page now waits 1000 ms (the allocator's own default). When
  free commit runs short the pressure governor of 2.3.0 still gives every
  free page back at once. Tested: the delay by RAM. In-game effect:
  UNMEASURED.

### Launcher
- **Windows power plan** check: Power saver holds the processor's clocks
  down, and the game's frames wait on the processor; the check warns and
  offers to switch to Balanced (no administrator prompt). The plan is
  read by its GUID, so it works in every Windows language.
- **Windows Game Mode** check: warns when it is turned off and offers to
  turn it back on (no administrator prompt).
- Both checks have Arabic text.

### Not done, and why
- **A lighter hitch watcher**: 2.3.0 already spaces its looks out as a
  long frame goes on; nothing new in the log to act on.
- **A general CPU gate for the layer's helper threads**: the texture and
  mip pools do the work inline on the caller when their queue is full, so
  a gate there would move the work onto the frame instead of removing it.
- **A different way of translating and submitting the title's commands**:
  output equality cannot be shown without playing, and image quality must
  not change.
- GPU decompression: the data is zlib; DirectStorage's GPU path decodes
  GDeflate only (as in 2.3.0).

## 2.3.0

A build release: seven changes of behaviour in the runtime, each with a
test and a number, two fixes of what the logs said, two measurements the
hitch lines lacked, and two launcher changes (one of them a fix: Stop no
longer kills the game). The title is not installed on the machine this
was built on, so **no in-game effect below is measured**: each is marked
UNMEASURED, and the numbers given are from tests and timings on that
machine (an 8-core laptop CPU, 16 GB, release build without LTO, one
thread unless said).

### Found
- **Card memory is in the private bytes.** On NVIDIA every buffer, heap
  and texture on the card raises the process's private bytes and shows
  in the address space as committed private memory (probe on this
  machine's driver). The v2.2.0 memory line's `host_other_mb` (about
  22 GB in the 32 GB session) therefore held the card's own memory in
  use (11 to 13 GB); what no line named on the CPU side was 8 to 9 GB.
  The commit ceiling (60% of RAM) compared RAM with bytes that included
  card memory.
- **The latency 99th percentile was the longest latency.** The histogram
  ended at 250 ms; a session with more than 1% of its frames past it
  said its longest as its 99th (`latency_p99_ms=1386` =
  `latency_most_ms=1386`). Fixed below; the earlier p99 values are not
  percentiles.
- **Moving the small and tail texture pieces to the GPU is not worth
  it** (measured): their CPU detile costs 0.02 to 11.5 us each, 1.23 us
  on average; the 5.2 million pieces of the 118-minute session are 6 to
  16 CPU-seconds, about 0.01% of the PC. Not done.
- **Late DirectStorage reads follow the hitches.** In the last session
  65,371 of 3,323,371 reads the title waited on (1.97%) landed late,
  about 108 per severe hitch: reads in flight while the whole process is
  held land late whatever the queue order. Reads the title waits on
  already go first. The queue order is not changed; the memory changes
  below aim at the hitches.
- **From the first playtest of this release's early build** (stopped
  from the launcher, so without a summary): about 18 fps, 58 ms a frame,
  22 ms of it preparing submissions; its 98 severe frames averaged
  173 ms, of which 118 ms were spent before the frame reached the layer
  and 43 ms waiting for the list translators. The watcher put them down
  to starvation (39), the presenting thread busy (26) or waiting (25),
  and paging (9); up to 32 threads stood ready with no CPU. Free commit
  stayed at 3 to 4 GB with the pressure governor on from minute three.
- **The memory line's `heap_mb` was always 0** and the layer's own heap
  sat in `host_other_mb` (8.3 GB in that playtest). Fixed below.

### Changes of behaviour
- **The streamed arena keeps its lowest free pages committed** and hands
  them out first: the buddy hands out lowest first, so a kept page is
  the next one used; past the keep limit the highest kept pages are
  decommitted first. Same addresses as before. A fresh 64 KiB page costs
  17.9 us against 6.4 us for a kept one; in the simulated arena the
  pages handed out fresh fall from 57.5 / 55.4 / 56.9% to 28.9 / 27.7 /
  28.3% (3 seeds). New summary counts `arena_warm_mb`, `arena_fresh_mb`.
  `LARP_ARENA_KEEP_LOWEST=0` restores 2.2.0. In-game effect on the page
  fault storms of the severe hitches (100k to 270k faults each):
  UNMEASURED.
- **A memory pressure governor.** With each memory line: pressure begins
  when free commit is under 3 GB, or when CPU-side private bytes
  (private less card memory in use on NVIDIA; the private bytes whole on
  other vendors, where no probe has shown card memory in them) pass the
  ceiling; it ends only at
  5 GB free and 90% of the ceiling. Under pressure the arena keeps no
  free page, the DirectStorage zlib cache shrinks to a quarter of its
  budget, and the allocator returns its free memory. Each begin and end
  is logged with what was given back. The memory line now names
  `heap_mb` (the layer's allocator) and `card_mb`. New summary counts
  `pressure_lines`, `pressure_given_mb`, `cpu_private_mb_most`. Effect:
  UNMEASURED (the last session spent most of its time with 0.6 to 2 GB
  of free commit, where it would have been on).
- **A view written into a staging slot no longer waits on the CPU for
  its texture's residency.** A staging slot is handed out only after
  every list that could name it has run, and every list sent later
  waits on its queue for the textures pending, so only a view rewritten
  in place in the title's own heap needs that wait. New summary count
  `residency_waits_spared`. `LARP_STAGED_VIEWS_WAIT=1` restores 2.2.0.
  The last session waited 3 s on the CPU in all (123 ms at most); the
  share this removes: UNMEASURED.
- **The XMA IMDCT runs its AVX2 build where the CPU has it**, bit for bit
  the same: 333 -> 261 ns (n=128), 1,556 -> 1,073 ns (n=512). In-game:
  UNMEASURED.
- **Card-memory buffers find room through an index of their free runs**
  instead of walking them: the same placement (tested against the walk),
  482,636 -> 3,505 ns for a take and give past 100k runs, 269,894 ->
  196 ns for a search that finds no room. In-game: UNMEASURED.
- **A DirectStorage worker reads and inflates into buffers it keeps**
  (one of each kind up to 4 MiB; 96 MiB at most over twelve workers)
  instead of a zeroed new one per request; the bytes are the same. With
  the layer's allocator settings: 1 MiB 45.1 -> 32.6 us, 3 MiB 551.5 ->
  428.7 us a read back to back; 3 MiB 888.5 -> 562.7 us and 19.2 -> 0
  page faults a read when reads are 250 ms apart. In-game: UNMEASURED.
- **A long frame is looked at less often as it goes on**: past 100 ms
  the next look comes as long after as the frame has been watched, plus
  16 ms, at most 256 ms apart. A look reads the whole system's process
  list, 4.6 to 12.4 ms of a CPU here (393 processes); in the playtest
  the watcher was the second-busiest thread of the longest frame. Looks:
  173 ms frame 5 -> 3, a frame of 2 s or more 119 -> 11. In-game:
  UNMEASURED.

### Fixes
- **The memory line finds the layer's allocator.** It asked the
  allocator's test at each reservation's base, where a mimalloc v3 arena
  keeps its bookkeeping, so it found none: 0 of 4,681 MB in a test with
  4,329 MB allocated; asked at each region, 4,466 MB.
- **The launcher's Stop closes the game as its close button does**
  instead of ending the process: the title suspends, queued saves are
  written, the pipelines compiled since the list's last write are kept
  and the summary is logged; ended outright only if still running 15 s
  later. Closing the launcher still ends the game at once.

### Measurement
- **Long frames are looked at while they last.** Once a frame runs past
  100 ms, a thread looks every 16 ms at every thread of the process
  (scheduler state, wait reason, CPU used), at other programs' CPU, and
  at the waits the layer's own threads noted. At the present, a
  `hitch: who held it` line names the cause (`OurWait`, `Paging`,
  `Starved`, `PresenterBusy`, `PresenterWaits`), the presenting and the
  first thread's states, the three busiest threads by name, the thread
  most held by paging or a kernel lock, and the layer's longest wait.
  Summary counts `hitches_watched`, `hitch_our_wait`, `hitch_paging`,
  `hitch_starved`, `hitch_presenter_busy`, `hitch_presenter_waits`,
  `hitches_unattributed`. `LARP_HITCH_WATCH=0` turns it off.
- **The latency histogram runs to 4 s** (10 ms buckets past 250 ms), so
  `latency_p99_ms` is a percentile again.
- **The session so far, every minute** (`SESSION SO FAR:`, the summary's
  keys as they stand), so a session that ends without its summary still
  says how it went, and a **`GOALS:` line** after it and after the
  summary: `smooth` (severe hitches a minute, 0.1% low), `on_time` (late
  reads the title was blocked on, longest read, longest wait for a
  worker), `fast` (average fps, 1% low), `instant` (latency average and
  p99), `light` (most private MB, least free commit, CPU busy share).

### Launcher
- The last-session analysis reads the session summary: when at least
  three in ten of the long frames it looked at waited for memory, or had
  no CPU free, or were held by the runtime's own waits, it says so with
  one thing to do; and it says when memory ran low and how much the
  runtime gave back. It reads only the last session (an earlier one's
  summary no longer stands in for a session without one), and that
  session's last `SESSION SO FAR:` line when it has no summary.
- Settings audit: all 31 launch options reach the runtime (each sets a
  variable the runtime reads). Nothing removed.

### Not done, and why
- **The DSP convolution in AVX2, with the half of the last inverse FFT
  stage whose output is thrown away skipped** (bit for bit the same):
  measured 152.9 -> 150.5 us per block (1.6%, within noise). Dropped: no
  gain to show for code that needs `unsafe`.
- **Judging the pipeline compiler's ceiling on CPU-side bytes.** Card
  memory in the private bytes is also in the system's commit charge, and
  the last session ran with 0.6 to 2 GB of commit free; pipeline
  retention has no commit check of its own, so taking card memory out of
  its measure could let the commit run out. Left as in 2.2.0.
- A calibration run and a continuous auto-tuner: nothing here can
  measure the title, and a tuner that moves settings without data would
  claim gains it cannot show. The pressure governor is the one adaptive
  control this release has evidence for.
- A whole-build AVX2 target: an older CPU would crash; the two hot
  decoders dispatch per function instead.
- GPU decompression: the title's data is zlib; DirectStorage's GPU path
  decodes GDeflate only.
- GPU-driven submission: the draws are translated call by call with the
  title's per-draw state; output equality cannot be shown without
  playing.

## 2.2.0

A release of tools and a measurement, and one default put back. The
v2.1.0 changes have still not been played: neither machine has sent a
v2.1.0 log, so nothing in 2.1.0 is confirmed, and this release changes
none of it except the frame generation default below.

### What a CPU trace of v2.1.0 says (measured, one machine, one trace)
A 73 s recording of the city and the highway on the user's game PC, with
a build that carries line tables (so every name below is the layer's own).
- The PC's 16 logical processors were 95.2% busy. The title was 69.9% of
  that and averaged 11.5 cores; other programs took about 10% (a
  vendor's lighting service 2.6, a chat client 2.5, a web view 2.3, a
  browser host 1.3, the desktop manager 1.3, a task manager 0.75).
- Inside the title's process, as shares of the whole PC: the title's own
  code 32.3%, the layer 17.65%, the kernel 10.0% (mostly the profiler's
  own stack walking), the graphics driver 3.9%, memory copies 2.55%.
- The layer's 17.65%: graphics layer 8.3%, audio decode 3.9%, other 1.8%,
  reading title memory in place 1.4%, DirectStorage decompression 1.2%,
  allocator 1.0%. No function is above 1.4%: the cost is spread, so no
  single fix moves the frame rate.
- The title's main thread is busy 80% of the time and is not starved of
  CPU (it is preempted 68 times a second for 41 microseconds each). It
  waits 19% of the time, in about 900 waits of 1.7 ms. A second look at
  the part from 30 s to 34 s names who woke it from those waits: two of
  the title's own threads (369 and 109 of 495 wake-ups), not a thread of
  the layer. What they wake it for, and so whether the layer can shorten
  it, is **not known**: that trace recorded no stacks at the moments of
  waiting. The new recording profile does (see below).
- Earlier suspects from a trace with public symbols only (a free-size
  getter at 5.7%, `AddRef` at 4.2%, number formatting at 1.5%) were
  mis-named by the missing symbols and are gone with real ones. They
  were not changed.

### Tools (run on a real trace; no effect on the title)
- **`scripts/profile-city.ps1` records 30 s, not 60 s, with a narrow
  profile** (`scripts/dairi-city.wprp`: CPU samples and context switches,
  both with stacks; no disk, network or GPU providers). It also writes
  `<trace>.threads.csv`, the id and name of every thread of the title at
  the end of the recording, because the trace holds no thread names. A
  stale recording no longer stops the script with a `NativeCommandError`.
- **`scripts/analyze-profile.ps1` was rewritten.** The old one failed on
  the first report (`xperf -o` raised "Parameter out of range" and wrote
  0 bytes). It now reads the event dump as it is produced (nothing is
  written to disk), groups threads by name, and prints, per group, the
  leaf functions, the hottest stacks and the samples inside lock waits;
  and, for the busiest thread, what it waited for, for how long, and who
  woke it. Symbols are read from a local folder by default; the Microsoft
  symbol server is used only with `-Download`, and for at most
  `-DownloadMinutes` (the old script hung 48 minutes on it). It compares
  `dairi.pdb` with the debug id of the recording and says when they
  differ. A PC without the Windows Performance Toolkit is told to copy
  the trace elsewhere. On the 4.4 GB trace above, a 4 s slice took about
  half an hour: use a short recording and `-FromSecond`/`-ToSecond`.
- **`scripts/report-log.ps1`** turns `launcher.log` into one page:
  sessions, build, summary values, hitches by their longest step, and
  warnings by kind with counts. It hides user names and folders.
  On both v2.0.0 logs it finds the sessions, the 46 / 6 / 44 severe
  hitches and the 257 kinds of warning without a reading by hand.
- **Every thread of the layer now has its name in the system**
  (`SetThreadDescription`); only a profiler build did before, so a trace
  could not tell the layer's threads apart.

### What limits a session, said in one line (unit-tested)
- **The session summary says `limit=`**: `cpu`, `cpu_shared` (the CPU,
  on a PC whose processors other programs take a good part of), `gpu`,
  `vram`, `memory`, `streaming` or `unclear`, from the waits the meter
  already counts, the card's emergency passes and the PC's free commit.
  The F9 panel shows the same word, live, in a `Limit` row.
- **Other programs' processor use is sampled every 10 s** (one read of
  the system's process list, on the memory line's thread). When the PC is
  at least 90% busy and the programs other than the title take 10% or
  more, the F9 panel names the three biggest, on screen only. The log
  holds shares and never names: `cpu_readings`, `cpu_busy_avg_pct`,
  `cpu_busy_most_pct`, `cpu_others_avg_pct`, `cpu_others_most_pct`,
  `cpu_saturated_pct`, and `commit_free_least_mb`.
- **The diagnostic bundle carries the last eight session summaries of the
  whole log**, not only those in the last 48 KB of it. Names and folders
  are removed as before.

### One default put back
- **`frame_generation_min_base_fps` defaults to off again** (2.1.0: 40).
  Both machines play the city at about 20 fps, so a floor of 40 turns
  generation off where they play and shows them half the frames, on a
  guess no playtest has checked, and there is no latency figure in any
  log to support it (`latency_*` first appears in the v2.1.0 summary).
  Generation now runs at any frame rate, as in 2.0.0. The floor is still
  a choice (30, 40, 50, 60) in the F10 menu and the launcher. *Needs a
  playtest:* compare `latency_avg_ms` and `latency_p99_ms` with the floor
  off and at 40, and read `frame_generation_slow_pauses`.

### Looked at and left alone
- **Layer threads at a lower priority, or fewer of them.** The main
  thread is not starved (see above); lowering them cannot free the CPU
  that the work itself needs.
- **`BTreeMap<u32,u32>` in the buffer piece allocator** (14% of one
  thread, about 0.25% of the PC): a scan of free runs, cheap to leave.
- **Audio decode** (3.9% of the PC, spread over several functions): no
  change to audio output was made.
- **The null buffer view** (`launcher.log:1513`) occurs once, in a
  session of an earlier build (2026-12-14); all six v2.0.0 summaries read `byteview_null=0`.
- **Residency CPU waits, upscaler-mode change hitches, the three
  Streamline warnings:** no new data; still only measured. The Streamline
  SDK header is not in this tree.

## 2.1.0

A last pass on freezes, late textures and controller lag, from two
v2.0.0 playtests: Machine A (launcher.log) and Machine B (launcher1.log),
both with 16 logical processors and 32 GB of RAM. Several of their
problems had no cause the logs could name. This release fixes the ones
the logs explain and measures the rest, so the next playtest can tell.

**Unit-tested only:** every change below. None has been checked in a
playtest yet. "Needs a playtest" marks what a unit test cannot show.

### Freezes and memory
- **Near the commit ceiling, no pipeline is kept ahead of its first
  ask.** Private bytes reached 24,997 MB against a ceiling of 19,581 MB
  on B and 31,110 MB against 19,617 MB on A. Preloaded, mesh-stage and
  extra retention now stop at 80% of the ceiling and resume under 70%.
  Tested at 16 and 32 GB. *Needs a playtest:* how far private bytes then
  stay under the ceiling. A kept pipeline is still never evicted: draws
  and lists in flight hold it.
- **A fallen card budget sheds at once.** B's budget fell from 11,345 MB
  to 8,145 MB, and later to 8,217 MB with 8,256 MB in use, while the
  rescue and emergency passes waited 12 to 30 frames. A fall of 5% or
  more with use at 80% of the new budget now sheds in the same frame.
  Every pass sheds in one order: idle shadow copies and their uploads,
  upload scratch, idle spare heaps, then far mips, last and only at the
  tier's mip share. *Needs a playtest:* `vram_emergency_passes` and the
  driver's video-memory warnings.

### Late textures (road and cars)
- **Reads the title waits on go first, the rest newest first.** On both
  machines every late read was an urgent one, so urgency by class ordered
  nothing. B's reads waited up to 5,780 ms for a worker. Reads ahead of a
  status entry the title waits on now go before every other queue's. Each
  queue otherwise offers its newest read, unless its oldest has waited
  100 ms. One worker in six starts only blocked reads. Decode slots stay
  one per worker, and workers stay BELOW_NORMAL unless a read blocks the
  title. *Needs a playtest:* `dstorage_queue_most_ms` and
  `dstorage_blocked_reads_late`.
- **Store entries survive a killed process.** This was already the case;
  a test now kills a writer child with TerminateProcess and reads back
  all 40 of its entries.
- **A texture whose bytes landed is made where they land.** Textures
  were made in the order their reads were enqueued, so one that had
  landed waited behind reads that were seconds late. The reading thread
  now makes it if the makers have not. A texture made ahead counts
  against the limit of 1,024 for two seconds only, so late drains stop
  holding the others back. `take()` stays unpaced and the limit stays
  1,024. *Needs a playtest:* `mips_inline_queued` (A 6,788, B 3,243) and
  `held_back` (A 21,308, B 13,080).

### Controller lag and frame generation
- **Frame generation pauses under a base frame rate floor.** A new
  option, `frame_generation_min_base_fps`, takes off, 30, 40, 50 or 60
  and **defaults to 40**. Under 40 fps, each base frame held back for the
  generated pictures adds 25 ms or more before a press shows on screen.
  Streamline reset its frame timer for frames over 100 ms 204 times on B
  and 128 times on A. Generation pauses after 30 frames under the floor
  (a moving average with each interval counted at most 100 ms, so one
  hitch does not count as a slow scene). It resumes after 60 frames at
  15% over the floor. The option is in the F10 menu and the launcher's
  upscaling tab. *Needs a playtest:* whether 40 suits both machines.

### Startup
- **The held title compiles on all logical processors but two.** B's
  first start held the title for 1,913,178 ms while 80,583 pipelines
  were made on 8 workers of 16 logical processors. It now uses 14 at
  32 GB, capped at 4 at 16 GB, 8 up to 24 GB, 24 up to 64 GB and 30
  above. The commit-ceiling throttle still applies. *Needs a playtest:*
  the cold-start time on B.
- **The list of creations is saved every 2 s while the title is held**
  (it was 20 s), so a start that is closed or killed keeps nearly all of
  them. A test kills a writer child and finds every append it made.
- **The launcher shows the held title's progress and time left.** It
  reads "Building pipelines N% · mm:ss left" from a PROGRESS line the
  game prints each second. The time left is the rate so far, once 5 s
  have passed.

### Settings
- **One list of retired keys.** `neural_rendering` warned as unknown on
  every start on B. The layer and the launcher now share one list
  (language, exposure, nvapi_cvv, neural_rendering). The layer passes
  over these keys quietly, and the launcher drops them when it rewrites
  settings.ini.

### Diagnostics
New in the session summary: `hitches_unaccounted`,
`unaccounted_ms_most`, `private_mb_most`, `pipelines_unkept_at_ceiling`,
`dstorage_reads`, `dstorage_urgent_reads`, `dstorage_blocked_reads`,
`dstorage_blocked_reads_late`, `residency_cpu_wait_most_ms`,
`vram_emergency_passes`, `vram_rescue_passes`, `vram_budget_drops`,
`mips_made_at_landing`, `mips_early_undrained_most`,
`input_poll_most_ms`, `input_poll_lock_wait_most_ms`,
`input_callbacks_most_ms`, `latency_avg_ms`, `latency_p99_ms`,
`latency_most_ms`, `frame_generation_slow_pauses` and
`dlss_feature_make_most_ms`.
- The hitch line gains `unaccounted_ms`. Of the severe hitches, 18 of 37
  on B and 10 of 39 on A had no measured step of at least 40% of the
  frame.
- A 5-second memory line gives private bytes, working set, available
  commit and physical memory, and page and hard faults. Every 30 s it
  splits private bytes by owner. A hitch of 500 ms or more logs its
  faults.
- The DLSS feature's line says how long the driver took to make it. On
  B, each change of upscaler mode came with a hitch of 1.2-1.6 s.
- `scripts\profile-city.ps1` records a 60-s CPU and GPU trace with WPR.
  `scripts\analyze-profile.ps1` summarizes it with xperf.

### Not changed, with the reason
- **Residency CPU waits** (B averaged 4.6 ms) are not moved to the GPU.
  `residency_cpu_wait_most_ms` will say whether a few long waits or many
  short ones make that average.
- **No lock is taken out of the input poll.** The new poll figures will
  say whether a lock ever delays it. SDL already wakes the poll on every
  pad change.
- **Streamline warnings.** "Invalid backbuffer resource extent" (2 on B,
  3 on A) and "cloneResource ... unsupported alignment" (2 on B, 3 on A)
  each come once as frame generation arms. Streamline then uses the full
  backbuffer and the default 64 KiB alignment, which are what the layer
  gives. "Couldn't lock the mutex on sync present" came once on B, as
  frame generation came back after focus returned, and skipped one
  present. None is changed here.

## 2.0.0

A latency and evidence release, from the v1.9.0 playtest's dense-city
driving (RTX 5060 Ti, Ryzen 7 3700X, 1440p, DLSS Quality + RR + frame
generation; about 20 fps average, entirely CPU-bound: 0.0 ms waiting for
the GPU). Controller input reaches the title sooner and is no longer at
the mercy of busy threads. Two waits on the frame's path end sooner. The
session summary now says why each streaming fallback happened. Timings
are from release builds on a Ryzen 7 4800H.

**Not fixed here:** the city's low frame rate itself. Its time goes to
translating 5,000-20,000 draws a frame and to the title's own threads.
These changes take milliseconds off the waits around that work, not the
work itself.

**Unit-tested only:** every change below. None has been checked in a
playtest yet. The summary keys listed under Diagnostics are there so the
next playtest can check them.

### Input
- **A pad change wakes the poll thread.** The hub read the host pads
  every 8 ms, so a press or a steer waited up to 8 ms (4 ms on average)
  after SDL or the PlayStation HID reader had it. Now both readers wake
  the poll thread when a pad's state changes, and it reads the pad at
  most 2 ms after its last poll (at most 500 reads a second while a
  stick moves). With no change it still polls every 8 ms, for the
  keyboard and connections.
- **The input threads run at high priority.** The poll thread, SDL's
  thread and the PlayStation readers now run at `HIGHEST`. Each wake is
  microseconds of work. At normal priority, on a CPU kept busy by the
  title and the translators, a wake could wait for other threads' time
  slices first.

### Frame Preparation
- **The fed heap's wait ends when the last writer finishes.** A
  submission waiting for title threads still copying descriptors slept
  1 ms at a time once it had spun for 250 us. Now the writer that
  finishes last wakes it. From a writer's finish to the submission going
  on: 1 ms sleeps took 559 us median (2,089 us p99); the wake takes
  16 us (49 us p99). `heapfeed_ms` averaged 2.8 ms a frame in the
  playtest.
- **Residency checks skip the paging lock once everything is resident.**
  While any entry was left in the pending table, every view written and
  every host submission took the paging lock and asked the fence for its
  value; writing a view also scanned the table. Now the last value
  handed out and the fence's value as last seen are kept: at or past it,
  both go on with no lock, no scan and no wait. Placed textures, which
  are never paged asynchronously, no longer look at the table at all.
  The CPU waits that remain are for a title texture still paging, which
  a list already sent may read.

### Diagnostics
New keys in the session summary:
- **Why CPU detiles happen:** `cpu_detiles_loaded`, `_cpu_read`,
  `_small`, `_tail`, `_format`, `_footprint`, `_layout`. Most of
  v1.9.0's 1.8 million CPU pieces are not refusals. Loaded textures are
  detiled whole by the CPU by design, and every chain's small levels and
  tail are CPU pieces too. Each piece is cheap: a whole BC1 1024x1024
  chain in 64 KiB blocks detiles in 37 us.
- **Why textures are made inline:** `mips_inline_queued` (still with
  the makers ahead), `mips_early_held_back` and `mips_early_full`.
- **What residency costs:** `residency_cpu_wait_ms`, the time the
  remaining residency CPU waits took.
- **How late DirectStorage reads land:** `dstorage_reads_late` and
  `dstorage_urgent_reads_late` (more than 250 ms from submission to
  landing), `dstorage_read_most_ms` and `dstorage_queue_most_ms`.
- **Whether the input poll is held up:** `input_polls_late` and
  `input_poll_gap_most_ms`.

## 1.9.0

A systems release: less locking and fewer kernel calls on the threads
that record and submit, a faster title zeroing path on CPUs without
`CLZERO`, HDR taken from the display the game is on, and a fuller F9
panel. Timings are from release builds on a Ryzen 7 4800H. No field run
is in these notes yet.

### Title Memory
- **Reads of title memory in place take no lock while no remap is
  pending.** Every in-place read used to register in one global mutex
  and take it again on release. Now each thread publishes its read in a
  slot of its own, and a change of mapping counts itself pending before
  it scans the slots, so one side always sees the other. With 8 threads,
  holding and releasing a read went from 253-256 ns to 15-18 ns. Reads
  during a remap, a second read on one thread, and threads past 256
  still take the old locked path.
- **Small in-place reads use an overlapping-move routine.** Reads of
  0-64 bytes went from about 12 ns to 1.9-2.7 ns. The AVX2 routine's
  last 0-31 bytes are now one 32-byte move ending at the range's end.
  Faults still fall back to the kernel read.
- **A close's table fills are read under one guarded span.** Each fill
  took three process-wide locks; now the span is checked once and the
  fills are copied with no lock. A span that is too wide or not fully
  shown goes fill by fill as before.
- **Write journals in flat 64 MiB stripes.** The page journal and the
  4 KiB sub-page journal were ordered maps that never shrank. They are
  now flat per-stripe arrays: a journal note went from 145.2 ns to
  13.6 ns.

### Title Code
- **Patched `CLZERO` loops zero large aligned runs with `rep stosb`.**
  This applies on hosts without `CLZERO` (Intel and older AMD). The
  native thunk wrote each 64-byte line with eight 8-byte stores. From
  2 KiB it now uses one fast-string store, which writes whole lines as
  `CLZERO` does, and leaves the same registers and flags as the loop:
  2 KiB 60.8 to 35.4 ns, 64 KiB 1.92 to 0.50 us, 1 MiB 31.0 to
  13.3 us. Clears that run at DRAM speed are unchanged on this CPU.
  Shorter, unaligned and wrapping runs keep the old loops.

### Frame Preparation
- **Copy heaps are made off the lock, and the next one ahead.** Threads
  no longer wait on the slab lock during a 1-3 ms `CreateHeap`. Once a
  heap is half full, the next is made on a thread of its own, within
  the same budget.
- **A wave's GPU detiles are recorded together.** The barriers are now
  one call before the wave's dispatches, one to copy source and one
  back to common, and the pass is bound once, instead of three barrier
  calls and a pass bind per level.
- **The heap pass no longer looks at a slot twice.** Making a written
  slot's view used to name the slot again for the next pass.

### Display
- **HDR follows the display the game is on.** The HDR10 decision and the
  display's luminance range came from the first HDR display found. On a
  PC with an HDR display beside an SDR one, the game could get HDR10 on
  the SDR display, or another display's peak nits. They now come from
  the display that holds the game's window (or the primary before any
  window), then the old rule.

### Overlay
- **F9 panel groups, pacing evenness, upscaler and commit rows.** New:
  - thin rules between the panel's groups;
  - "pacing N% even": frames within 8% of their median, green from 90%,
    amber under 75%;
  - the upscaler and frame generator in use;
  - the process's commit charge beside its resident memory.

## 1.8.0

A correctness release for descriptors the layer made wrong or left null,
plus frame-time lows in the session summary. No field run is in these
notes yet: the new counters and lows are there so the next A/B run can
show what changed.

### Descriptors
- **A refused byte-offset view never keeps the old descriptor.** When the
  driver refused a byte-offset buffer SRV, the slot kept whatever view was
  there before (another buffer, or a released one). It now gets the
  element-based view when the range ends at or below 0xFFFFFFC0, else a
  null view that reads zeros.
- **Typed UAVs off their buffer's element grid are made.** They were left
  null, and the title's writes through them were lost. They are now made on
  the copy's 64 KiB alias lines, as shader-resource views already were. A
  view that no line puts on an element is still left null.
- **Texture views that count past their texture are cut to it.** A view
  whose mip or array count reaches past the texture was left null. It now
  keeps what the texture has from its first mip or slice. A view that
  starts past the end, or counts nothing, is still left null. Cube views
  need six faces, and cube arrays get the whole cubes that are left.
  Multisampled arrays are checked too. Render-target views stay strict.

### Diagnostics
- **`fps_low1` and `fps_low01` in `SESSION SUMMARY`.** These are the frame
  rates of the slowest 1% and 0.1% of frames after start-up, from per-frame
  times in 0.1 ms buckets. The per-second rates average a hitch away: a
  130 ms frame in a second of 20 frames still reads 18 fps.
- **New `SESSION SUMMARY` counters:**
  - `byteview_by_element` and `byteview_null`: refused byte-offset views
    and the fallback each got;
  - `uav_on_grid`: typed UAVs made on an alias line;
  - `views_clamped`: texture views cut to their texture.

## 1.7.0

The v1.6.0 field run (901 s): 18.2 fps average, prep 19.5 ms, 26 severe
hitches, against 21.6 fps, prep 15.4 ms and 10 hitches at the build
before it. Prep spikes of 61-130 ms came with 5.4 GB of the card's memory
unused. This release reverts the experiment that cost the most and moves
texture creation, texture reads and memory scans off the submitting
thread.

### Frame Preparation
- **CPU-bound send bypass is opt-in again.** `DAIRI_EXP_SENDPREP_CPU_BOUND`
  is off by default; the A/B run had it at 18.2 fps against 21.6 fps
  without it. `LARP_SEND_AS_PREPARED` is unchanged, and
  `DAIRI_EXP_THIN_SHARDS8` and `DAIRI_EXP_THIN_FAST_PROMOTE` stay on
  (thin_wait_ms 6.6 to 3.6 ms).
- **Mip textures made by a pool.** The host textures of streamed mip
  handles are made ahead by 2-4 `larp-mips-textures` threads (a quarter of
  the logical processors) sharing one queue, now 1,024 deep (was one
  thread, 512). The submitting thread makes far fewer itself.
- **Texture reads by a pool.** Registry textures are read and detiled by
  2-4 `larp-textures` threads (was one). The drain on the submitting
  thread reads only what none of them reached, and starts from the newest
  end, so it no longer waits behind the threads at every texture.
- **Memory scans off the submitting thread.** The every-8-frames look at
  textures with levels still missing (up to 256 textures, `VirtualQuery`
  per 64 KiB block) runs on its own `larp-textures-watch` thread instead
  of inside the frame's preparation.

### Memory & Residency
- **Kept textures scale with the card.**
  - Under 10 GiB of budget: 128-512 MiB, as before.
  - 10-14 GiB: up to 1 GiB.
  - 14 GiB and more: up to 2 GiB, halved at memory pressure 1 and back
    to 512 MiB above it.
  - `LARP_KEPT_MIPS_MB` still wins.
- **GPU detile scratch scales with the card.** 4 arenas of 8 MiB under
  11 GiB, 6 up to 14 GiB, 8 from there (was 2). Bursts of block-compressed
  mips no longer fall back to CPU detiling after the second piece.
- **One paging fence.** Textures made resident in the background share
  one monotonic fence. Each submission waits on it at most once per queue
  (was one wait per pending texture).

### Scheduling
- **Translators at normal priority** on CPUs with fewer than 20 logical
  processors (above normal from 20). `LARP_DEFER_LISTS_PRIORITY` still
  overrides.
- **Urgent DirectStorage reads at normal priority.** Reads from high and
  real-time priority queues run at NORMAL, so world and vehicle streaming
  is not starved. Other reads stay at BELOW_NORMAL.

### Diagnostics
- **New `SESSION SUMMARY` counters:**
  - `mips_inline`: mip textures the submitting thread made itself;
  - `tex_inline`: textures the drain read itself;
  - `gpu_detiles` and `cpu_detiles`;
  - `detile_no_scratch`;
  - `residency_waits` and `residency_cpu_waits`.

## 1.6.0

### Texture & World Streaming
- **Mip Uploads Unpaced by Default (`mips.rs`):** Every drain now sends all queued mip uploads and texture exchanges at once, as up to 1.4.0. A field session (475 s) showed 233,462 ops pushed to later frames, while a drain's copies cost 0.1–0.2 ms a frame. Pacing to a per-frame budget remains available with `DAIRI_EXP_MIPS_PACE=1`. When on, uploads of 4 MiB or less (base and road levels) go ahead of large top levels, with each texture's and handle's order kept, and frames over 33 ms get a 128–256 MiB budget.
- **BCn Upload Size Fix (`mips.rs`):** Upload bytes for BC1–BC7 footprints were counted from pixel rows instead of 4×4 block rows, which made every block-compressed level count at four times its size. They are now counted from block rows.
- **Kept-Mip Grace Cut to 3 Frames (`mips.rs`):** A texture just kept is spared by the kept ceiling for 3 frames, down from 30 (about 1.6 s at 18 fps). Textures behind the camera no longer hold the ceiling while those ahead of it wait.
- **DirectStorage Decodes Uncapped (`dstorage.rs`):** Every started streaming worker may decode at once, instead of a quarter of the logical processors. The workers run at BELOW_NORMAL priority (or on E-cores), so render and translator threads still come first. The field session recorded 1,300 waits for a decode slot (733 ms) with 8 slots. `DAIRI_EXP_DSTORAGE_SLOTS=<1..16>` caps the count for A/B runs.
- **Upload Arena Wait 2 s → 50 ms (`texevents.rs`):** A texture cut that finds no free upload arena waits at most 50 ms for one being made in the background, then makes its own. 4 spare arenas (32 MiB each) are kept when idle, up to 8 under a burst.
- **No Refusal Parking on the Title's Thread (`pager.rs`):** Refused pool allocations no longer park the title's streaming thread on a timed wait. Past a streak of 16 they yield up to 8 times, ending early when memory is freed. Past 64 refusals in a row with nothing freed, each refusal also sleeps 1 ms, so a stuck loop cannot keep a core busy and starve simulation threads.
- **Heap-Feed Regression Fixed (`watch.rs`, `heapfeed.rs`):** Kernel writes forwarded to the fed heap in 1.5.0 are now sent in 256 KiB pieces. Sending them whole raised the worst `heapfeed_ms` from 6.9 ms (1.3.0) to 10.8 ms (1.5.0).

### CPU & Submission
- **List Translators Above Normal (`list/thin.rs`):** The `larp-list-*` translator threads now start at above-normal priority, so streaming and pipeline bursts no longer delay the frame's list translation (field `thin_wait_ms` spikes of 62–795 ms). `LARP_DEFER_LISTS_PRIORITY=normal` restores normal priority.
- **Three Experiments On by Default:** The CPU-bound send bypass (`DAIRI_EXP_SENDPREP_CPU_BOUND`) sends calls whole while the last second was CPU-bound. 8 ready-queue shards (`DAIRI_EXP_THIN_SHARDS8`) and the lock-free fast promotion (`DAIRI_EXP_THIN_FAST_PROMOTE`) are also on. Set any of them to `0` to turn it off.
- **Driver Cache Scan Stops Early (`drivercache.rs`):** The NVIDIA DXCache working-set trimmer ends after two looks in a row find no mapped cache views, instead of walking the address space five times during play (3.5 s per look in the field). Shader cache files, keys and formats are unchanged.

### Frame Generation & Overlay
- **Frame Generation Paused in the F10 Menu (`dlssfg.rs`, `xefg.rs`):** DLSS-G, FSR-FG and XeSS-FG step aside while the F10 settings menu is open, and resume with a history reset.
- **DLSS-G Reset After Long Hitches (`dlssfg.rs`):** A frame interval over 90 ms resets DLSS-G's history, so frames generated after a hitch do not blend across it.
- **F9 HUD in the UI Layer (`dlssfg.rs`):** With UI recomposition active, the F9 HUD is composed into the `UIColorAndAlpha` layer, so frame generation does not smear it.
- **F9 HUD Rows:** `ThinWait` and `HeapFeed` rows, and the GPU wait line labelled `Prep/GWt` accurately.

### Diagnostics & A/B Testing
- **Session Summary (`host.rs`):** One `SESSION SUMMARY` line at exit with seconds, frames, FPS average/median/10th percentile, per-frame prep, thin wait, heap feed and GPU wait, average draws, severe hitches, `mips_paced`, `dstorage_waits`, `dstorage_wait_ms`, and every `DAIRI_EXP_*` variable set (`exp_flags=[...]`, explicit offs included).
- **Quoted Values Accepted:** `KEY="1"` and `KEY='1'` in the launcher's Custom Env, and quoted `DAIRI_EXP_*` values read by the game, now mean the same as `KEY=1`. Before, a quoted value turned an experiment off.
- **Launcher Logs Experiments:** `DAIRI_EXP_*` variables from the launcher's environment and Custom Env pass to the game unchanged. The ones in effect are written to `launcher.log` at launch (`Experiment overrides active: ...`).

## 1.5.0

### Correctness, Crash & GPU-Safety Fixes
- **`XDspDeactivate` Double-Free Guard (`dsp.rs`):** Streams handed out by `XDspActivate` are now tracked in a live-stream registry and claimed exactly once on deactivation. A repeated (or bogus) `XDspDeactivate` is refused with `E_INVALIDARG` instead of freeing the stream a second time, and the connection's live-stream count now saturates instead of wrapping to `u32::MAX` (which made every later activation fail with `E_OUTOFMEMORY` and silenced reverb for the rest of the session).
- **Bounds-Checked `ExecuteIndirect` Arguments (`list.rs`):** Indirect executions now clamp `MaxCommandCount` to the argument records that lie wholly inside the title's argument buffer (the last record needs only its argument bytes) and refuse a count that lies outside its count buffer, so out-of-range offsets can no longer make the GPU read past a buffer's end (page faults / `0x887A0006` device removal). Logged 4 times, counted.
- **No More Dropped Shader-Cache Writes (`pipeline/blobs.rs`):** When the background writers' byte-bounded queue stays full, a pipeline worker now writes its blob itself instead of discarding it, and a title thread queues into a bounded overflow allowance (a quarter of the cap) instead of dropping it — so a large first session no longer needs several warm restarts to settle the cache. Same on-disk format, names and keys: **0% shader cache invalidation**.
- **DLSS Ultra Quality → NGX `PerfQualityValue = 4` (`dlss.rs`):** Ultra Quality (0.77) and custom scales between Quality and DLAA now ask NGX for `UltraQuality` (4) instead of `MaxQuality` (2). If a driver refuses it, the creation is retried once with MaxQuality and every later request in the session asks for MaxQuality directly (no re-creation loop, no extra failure count).

- **GPU Fence Stalls in `[HLE-WATCHDOG]` (`apps/larp/src/hooks.rs`):** A title fence wait still unsignalled after 3 s is now reported to the watchdog (log + F9 HUD `HLE Watchdog`) as a `GPU fence` stall with the expected and observed values, and clears when the fence signals — a hung GPU queue no longer looks like a silent freeze.
- **DLSS-G Activation Diagnostics (`streamline.rs`):** When DLSS-G first arms, one `INFO` line now says whether HUD recomposition (`kBufferTypeUIColorAndAlpha`) is active or fell back to HUDLessColor only.

- **Buffer-View Host Slot Lifetime (`slotfree.rs`, `descriptor/host.rs`):** A view slot the title frees while it showed a buffer view now keeps that view on the host until `slotfree` hands the slot back to the title's pool (3 frames and every submission started by then finished), exactly as registry textures already were. Lists in flight that still pick the slot by an index from before the free no longer read a null descriptor; the slot is made null just before the push, so a recycled slot never aliases a live read.
- **Kernel Writes Reach the Fed Heap (`watch.rs` → `heapfeed::layer_wrote`):** Title copies carried out in memory (`copy_mapped`) and file / DirectStorage reads into title memory now forward their range to `heapfeed::layer_wrote`, as the layer's own writes already did. Kernel writes bypass the page guards, so before this the card copy of the fed graphics heap kept the bytes from before them.
- **RT Builds Bounded by the Title's Vertex Range (`rt.rs`):** Destination, scratch, instance and vertex/index byte ranges were already bounded and packed (format 53) indices were clamped on the GPU. Plain 16-/32-bit index buffers were not: an index past the vertex buffer's host copy (or past the vertex count for decoded positions) made the build read outside the copy, which can page-fault the GPU (NVIDIA Xid 13/109). Such a build is now refused and counted (`index past its vertices`); 16-bit indices against 65,536+ readable vertices are not scanned at all.

### CPU Hot-Path & Streaming
- **Mip Upload Frame Budget & Priority (`mips.rs`):** The mip handles' uploads are paced to a per-frame budget (a quarter of the backlog, 64–192 MB a frame; ordinary frames send everything as before). The rest stays queued in order for the next frames, and every texture keeps its upload → card copy → exchange order. Changes whose levels already went (card copy + exchange) go ahead of the backlog, so a driving upload burst no longer lands in one frame's lists, and already-streamed textures are not held behind it.
- **Kept-Mip Eviction Grace (`mips.rs`):** A mip texture just kept is spared by the kept-texture ceiling for 30 frames, so road and street levels released as the camera passes are not dropped and re-read, detiled and uploaded moments later. The grace is a hysteresis band: it ends past twice the ceiling, at streaming pressure level 2+ (paging), with no budget reported, and for emergency purges and compaction.
- **Upload Arenas Scale With Bursts (`texevents.rs`):** The background-refilled spare upload arenas now follow the burst rate (2 when idle, +1 per arena a frame recently took up, at most 6 × 32 MiB). The target eases back one spare every 8 quiet frames and surplus spares are released, so sustained streaming no longer falls back to making arenas synchronously in the upload path.
- **Audio Underrun Shield (`audio.rs`):** XMA decoding now keeps up to 120 ms more audio decoded ahead after a slow decoding pass (≥4 ms) or after the title found a ring empty while its voice still had input, and catches up two more frames a round while it holds; quiet passes give the extra back 5 ms at a time. CPU spikes no longer crackle. `LARP_AUDIO_BUFFER_MS=off` still turns decode-ahead off.
- **Faster Cold Boot (`run.rs`, `dstorage/store.rs`):** The DirectStorage store's index is now opened first and read on its own thread while the title's executable is read and prepared, and in 1 MiB reads (69 for a million-entry store, from ~1,100). The store's files and format are unchanged.
- **DirectStorage Decode Concurrency (`dstorage.rs`):** zlib/libdeflate inflates and BCPack unpacks now take one of a quarter of the logical processors' decode slots (at least 1; every worker on dedicated E-cores or with `LARP_DSTORAGE_WORKERS`). Workers keep reading while they wait, so on 16–32-thread CPUs a streaming burst no longer runs up to 12 decodes beside the render and translator threads.
- **Warm Pipeline Manifest Across Runtime Switches (`pipeline/manifest.rs`):** `LARP_VIEW_STRIPES`, `LARP_OPT_*` (view-mirror memo, unlocked feed, held releases, fence wait), `LARP_COALESCE_SENDS`, `LARP_SEND_AS_PREPARED*` and `LARP_RECORD_COPIES` no longer enter the manifest identity: flipping one used to discard every warm entry. Default runs (none set) keep the same identity.
- **Texture-Drain Accounting Gated (`host.rs`, `texevents.rs`):** The drain's due-slot pass no longer reads the clock in release builds; its timing exists only with `diagnostics`.
- **Per-Draw False-Sharing Removal (`list.rs`):** The recorded draw/dispatch counters every recording thread bumped on every draw are now 16 cache-line-aligned (128-byte) per-thread shards summed once per frame.
- **`mips.rs` SipHash Removal:** The kept-texture store (`by_name`) and the compaction grouping maps now use `FastMap` / `FastSet`.

### Long Sessions, Low-VRAM Cards & Vendor Budgets
- **Long-Run Growth Audit (`poolheap.rs`, `descriptor/host.rs`, `pager.rs`, `cardmem.rs`):** `poolheap`'s laid-out placement set kept one entry per alias-pool placement for the whole run; it now keeps only placements a layout, member or live object still names. The host descriptor heaps' GPU ranges (read by device-removed reports) kept every heap ever made; a heap's range now goes with the heap. `pager` (bitset and settle list bounded by the arena) and `cardmem` (fixed counters) hold nothing that grows.
- **Draw-Storm Root Constants (`draw.rs`):** A root slot moved between a table and constants, and every list reset, allocated a new constants buffer. Up to 64 buffers are now kept per recording state and handed back, so 10,000+ draw combat and particle passes record without per-draw allocation.
- **8 GB & 10 GB Level-2 Anti-Stall Guard (`cardmem.rs`):** On cards with a budget under 11 GB the auto rescue (cold kept-mip demotion, idle heap and scratch compaction) now fires at 86% for 20 frames, or from 80% while streaming pressure is at level 1, with a 300-frame cooldown. It runs before level 2, where the system pages card memory over PCIe and frames stall 15–38 ms. Cards of 11 GB and up keep the 90% / 30-frame / 600-frame guard.
- **Paced Resource Retirement (`host.rs`):** Retired objects whose submissions finished are dropped at most 96 per pass (or an eighth of a larger backlog, so a burst drains within 8 passes), oldest first. At streaming pressure level 2+ or in overflow everything due is dropped at once. Hundreds of combat or streaming resources let go together no longer hold the submitting thread ~100 ms in the driver.
- **16 GB RAM Self-Tuning (`pager.rs`, `pipeline/make.rs`):** `LARP_ARENA_KEEP` now defaults by RAM (64 MB at ≤8 GB, 128 MB at ≤16 GB, 256 MB above; an explicit value still wins). The pipeline compile commit ceiling is 55% of RAM on ≤16 GB PCs (60% above, 6 GB minimum unchanged).
- **Title Wait Fairness (`placement.rs`, `dsp.rs`):** New bounded `Backoff` (64 spins, 32 yields, then 1 ms sleeps). The audio DSP's `wait_for_room`, which spun and yielded without bound while below-normal APU workers freed its room, now uses it. Title fence waits (`hooks.rs`) already ended in a kernel wait; a test now pins that bound.
- **AMD 8 GB Headroom (`cardmem.rs`, vendor `0x1002` only):** AMD cards with a budget under 10 GB keep 256 MB more margin under the budget and place title-memory copies to 76% (from 80%).
- **Intel Arc Budgets (`host.rs`, `cardmem.rs`, vendor `0x8086` only):** With device-removed data on, a list takes at most 2,048 markers (their notes kept in step). Arc cards keep 256 MB (under 10 GB) or 128 MB more margin, and place copies to 78% under 13 GB.
- NVIDIA (`0x10de`) and unknown vendors keep exactly the previous margins, caps and markers (tested). No shader or pipeline cache key is read or changed.

### Display, Upscalers & Frame Generation
- **DLSS-G Stays Disarmed on Shallow GPU Queues (`larp#6644`, `dlssfg.rs`):** The stuck-frame recovery that re-arms DLSS-G after 90 presents of one frame each no longer re-arms while fewer than 2 submissions are in flight: there the GPU waits on the CPU, there is no frame to generate between, and re-arming only toggled DLSS-G on and off. Held re-arms are counted and logged once.
- **DLSS-G Activation Diagnostics (`vodka#1882`, `dlssfg.rs`):** When DLSS-G cannot arm, the reason given (Settings status and log) is now the root cause, checked in order: `sl.dlss_g.dll` missing from `streamline\`, Hardware-accelerated GPU scheduling off (`HwSchMode` 1), another swap-chain hook loaded (ReShade / Special K / a `dxgi.dll` from outside System32), then Streamline's status bits (HDR format, resolution, Reflex, constants, back-buffer index).
- **Letterboxed Pictures at Full Resolution (`larp#5603`, `planes.rs`, `dlssfg.rs`, `host.rs`):** A title picture whose aspect differs from the window's (21:9 window with a 16:9 picture, or the reverse) was stretched across the whole back buffer: soft, squeezed, its own black bars widened. It is now drawn at its own aspect, centred, with black bars (the same fit, including the ≤1% sliver rule, as borderless window placement). Same-aspect pictures are drawn exactly as before.
- **FSR 3.1 / XeSS 2.0 Anti-Ghosting Parity (`fsr.rs`, `xess.rs`, `dlss.rs`):** FSR is now handed the same sanitized `FrameTimeDeltaInMsec` as DLSS (never 0, NaN, a spike or seconds), and its reactive (`0xD8`) and transparency (`0x108`) masks get a concrete view format where the host copy is typeless. XeSS now takes both masks, combined and boosted as DLSS's bias mask, as its responsive mask (`XESS_INIT_FLAG_RESPONSIVE_PIXEL_MASK`; zeros on a dispatch without them). XeSS SR has no frame-time input.
- **Swapchain Occlusion & Mode Changes (`host.rs`):** A present answered `DXGI_STATUS_OCCLUDED` (Alt-Tab, display sleep, lock screen) now throttles to ~60 Hz and is no longer logged as a fault; `DXGI_STATUS_MODE_CHANGED` (resolution or DPI change) refits the borderless window to the monitor.

### Input
- **No Duplicate Dialogue Key Caps (`vodka#1893`, `prompts.rs`, `gameinput.rs`):** Two dialogue options on screen at once can no longer show the same key: each option control shows a key no earlier option already shows. Prompt-device switching now holds a switch for 600 ms before switching back, so the glyphs settle within about a second.
- **Context-Aware `Esc` & Menu Cursor (`larp#2148`, `mnk.rs`):** `Esc` is B (back) on menus, the map, the phone and with the weapon wheel open, and the pause button in the world. The arrow cursor shows only where the title's screen takes a pointer; mouselook keeps it hidden in the world.
- **Alt-Tab Without Stuck Keys (`gameinput.rs`):** Keys held when the game loses focus (Alt, Tab, Shift, Ctrl…) are not reported as pressed when it comes back until they are released and pressed again: no stuck modifiers, no stray presses on return.
- **DualShock 4 / DualSense Bluetooth Detection (`gameinput/playstation.rs`):** A pad now counts as Bluetooth when its path carries the Bluetooth HID service, the Bluetooth-source vendor id form (`vid&0002054c`), or an input **or output** report longer than USB's 64 bytes — so a DS4 whose stack lists short input reports gets Bluetooth rumble / light-bar reports instead of ignored USB ones.

### F9 HUD, Launcher & Quality of Life
- **F9 Full HUD Streaming Rows (`overlay/perf.rs`):** Added `VRAM level` (`0 OK` / `1 trim` / `2+ paging`, colour-coded) and `UI recomp` (`ON` / `OFF` / `- (no DLSS-G)`) rows.
- **Frame Warp in Launcher Graphics:** **Reflex 2 Frame Warp** is now on the Graphics tab as `Off` / `On (Experimental)`, writing the same `frame_warp` key the runtime, `settings.ini` and `F10` already use.
- **Restore Last Good Config:** After every clean play session of 2+ minutes (clean exit, no panic, no fault, not Safe Mode) the launcher snapshots launcher preferences, `settings.ini` and `bindings.ini` to `last-good-config.json` (same OpSec-clean bundle as profile export). One click under **Quick Actions** or **Profile Backup & Transfer** restores it, backing up the files it replaces and keeping this PC's paths.
- **Vendor-Scoped Auto-Tune:** Auto-Tune now also sets the upscaler on non-NVIDIA cards — **XeSS Quality on Intel Arc (`0x8086`)**, **FSR Quality on AMD (`0x1002`)** — and still leaves every NVIDIA `settings.ini` value untouched.
- **Storage & Streaming Health (`power.rs`, `pcsetup.rs`, `main.ts`):** One click under **Cache & Storage Inspector** checks Hardware GPU scheduling, Resizable BAR (D3D12 GPU upload heaps), the pagefile, the DirectStorage store (headers and every index record's CRC, read as the runtime reads them, never written) and the shader-replace file count.
- **Copy Sanitized Diagnostic Bundle:** One click copies the launcher version, PC summary, the health summary, Setup checks and the end of the launcher and crash logs, with `C:\Users\<name>\` (any drive or slash), `/home/<name>/`, the profile folder wherever it is, and the user name itself removed (tested).
- **13-Locale Coverage:** Every new launcher string is localized in all 13 languages, including RTL Arabic.
- **Version:** `DAIRI v1.5.0` across the runtime, launcher, Tauri config and lockfiles.

### Verification
- New regression tests: DSP double-deactivate + stream-limit recovery, DLSS UltraQuality mapping + fallback, indirect argument/count bounds, writer-queue overflow/no-drop policy, sharded draw counters, DS4/DualSense Bluetooth detection, F9 streaming rows, last-good snapshot/restore, vendor-scoped Auto-Tune, launcher Frame Warp control, buffer-view slot hold, kernel-write heap forwarding, RT index range, warm-manifest switch stability, release drain accounting, mip upload pacing/priority, kept-mip grace, burst-scaled upload arenas, DirectStorage decode gate, long-run placement/heap-range bounds, draw-storm constants reuse, 8/10 GB pre-level-2 rescue, paced retirement, RAM-scaled arena keep and compile ceiling, bounded title wait backoff, AMD/Intel vendor budgets, distinct dialogue key caps and prompt-switch hold, `Esc` / cursor screen rules, Alt-Tab key swallowing, present occlusion/mode-change recovery, shallow-queue DLSS-G re-arm, DLSS-G root-cause reasons, aspect-kept picture draw, FSR/XeSS mask and frame-time parity, audio underrun shield, store index read count, Storage & Streaming Health, sanitized diagnostic bundle.
- **Cheaper Diagnostics Maps:** `copystat`, `made`, `nullviews`, `pickwatch`, `skinstat` and `object` name maps use the layer's `FastMap` in place of SipHash `HashMap`.
- **0% Shader Cache Invalidation:** `crates/larp-shader/` and `shaders/replace/` remain untouched; the pipeline blob format and keys are unchanged.

---

## 1.4.0

### Mission Softlock Forensic Fixes & Live Rescue Engine
- **True Background Async Saves & Missing Blocking Vtable Slots (`xgamesave.rs`):** Moved autosave serialization and atomic disk flushes off the calling title thread onto a dedicated background save worker thread (flushed cleanly on shutdown via `lifecycle.rs` / `kernel.rs`), and implemented the 4 missing synchronous blocking `XGameSave` vtable slots (`initialize`, `remaining_quota`, `delete`, `submit`) so mission checkpoint saves never stall or reject script calls.
- **Sharded Lock-Free `XAsync`, Audio EOS & DirectStorage Hardening (`xasync.rs`, `audio.rs`, `apu.rs`, `dsp.rs`, `media.rs`, `dstorage.rs`):** Sharded `CALLS` into 16 shards with `Arc<DeferredState>` lifecycle protection, hardened voice/media end-of-stream and auto-reset event completion callbacks, and implemented missing `IDStorageQueueX` / `IDStorageStatusArrayX` fence signaling and `E_ABORT` close semantics so dialogue, video, and asset-streaming mission scripts cannot deadlock.
- **Offline `rpcrt4.dll` UUID HLE & Stuck-Input / Net Timeout Fixes (`rpcrt4.rs`, `net.rs`, `xstore.rs`, `mnk.rs`, `mouselook.rs`):** Added clean offline RFC 4122 v4 UUID generation (`rpcrt4.dll`) eliminating startup policy refusals, cleared `Seat::BoatDriver` Shift/A collision and focus-loss key/mouselook latches, and hardened Xbox Live / Store stubs so network-gated checks never hang gameplay.
- **30 FPS Mission Unstick & Live `[HLE-WATCHDOG]` (`frame.rs`, `menu.rs`, `watchdog.rs`):** Added live **Mission Unstick (30 FPS Script Tick)** continuous toggle + 10-second burst (`F10 → Quick` and hotkey `Ctrl+Shift+F10`) to unstick console 30 FPS physics/cutscene triggers without restarting, paired with a >5s background stall monitor (`[HLE-WATCHDOG]`) reporting directly to the log and F9 HUD.

### Universal 4C–32T CPU Scheduler, Hot-Path Lock Elimination & Streamline Hygiene
- **Smart Auto Submit-Ahead & FIFO Backpressure (`submitahead.rs`, `placement.rs`, `subrender.rs`, `list/thin.rs`):** Fixed single-thread `larp-submit-ahead` saturation on 6–8 core CPUs by making `DAIRI_SUBMIT_AHEAD=auto` enable automatically only on `>=12P / >=20T` hosts, adding a low-watermark `4`/`8ms` FIFO coalesce/backpressure valve, MMCSS + `ABOVE_NORMAL` priority, and unified dynamic `ThreadBudget` coordination between `subrender` recording threads and deferred list translators.
- **EMA Adaptive Frame-Pacer & `heapfeed` Spin Backoff (`list/thin.rs`, `host.rs`, `heapfeed.rs`):** Added dynamic chunk-split EMA tuning (`PACER_CHUNK`) and 2-way associative `Front::seen_refs` deduplication, plus an exponential `PAUSE` + 250 us `yield_now` backoff before `Sleep(1)` on unlocked-copy waits.
- **Global `Mutex<BTreeMap>` & SipHash Eradication (`larp-core/src/fast_map.rs`, `larp-gpu`, `apps/larp`):** Migrated verified hot-path lookup tables (`texevents`, `wcheap`, `wcdemand`, `regions`, `finals`, `bufobj`, `pieces`, `barriers`, `memory`, `texture`, `texlevels`, `writers`, `pipeline`, `mips`, `heap_events`) to `FastMap` / `FastSet` and read-first `RwLock` fast paths while keeping ordered `BTreeMap` range structures intact.
- **Zero-Warning Streamline, RR & Descriptor Hygiene (`streamline.rs`, `dlssfg.rs`, `rr.rs`, `descriptor/host.rs`):** Remapped strict depth DXGI copy descriptors to same-family non-DSV formats (`Alignment = 0`, `Flags = NONE`), zeroed `sl::Resource::flags`, deferred post-present `sl_rearm` onto the next frame with per-frame `slDLSSGSetOptions` deduplication and resize extent resets, and demoted benign non-world Ray Reconstruction and descriptor null-slot startup logs to `debug`/`info`.
- **DLSS / RR Anti-Ghosting & Zero-Smear 2D HUD Recomposition (`dlss.rs`, `rr/convert.rs`, `streamline.rs`, `dlssfg.rs`, `planes.rs`, `host.rs`):** Fixed ~2s 3D phone (`RydeMe`) / emissive ghosting by transitioning title reactive (`0xD8`) and transparency (`0x108`) masks cleanly to `NON_PIXEL_SHADER_RESOURCE`, merging both into `DLSS.Input.Bias.Current.Color.Mask` (with `Subrect.Base.X/Y = 0` and opt-in `DAIRI_DLSS_REACTIVE_BOOST`), unifying them with HDR luma reactivity in Ray Reconstruction, and sanitizing `FrameTimeDeltaInMsec` against `0`/NaN/seconds-as-ms stalls. Eliminated 2×/3×/4× MFG 2D HUD/subtitle smearing by tagging `kBufferTypeUIColorAndAlpha` (`23`) with `enableUserInterfaceRecomposition` (supporting SDR copy/stretch, multi-plane clear+composite, HDR10 PQ `RGBA16F`, and clean runtime fallback), plus async present COM pinning and HDR edge alpha guards.

### First-Person FOV, AMD RDNA 2/3 Safety, Auto-VRAM Rescue & DAIRI v1.4.0 Launcher Suite
- **First-Person FOV Setting (`larp-hle`, `larp-game`, `larp-ultrawide`, `apps/larp`):** Added live `first_person_fov` (`Default`, `70–110`) accessible in `settings.ini`, `F10`, and Launcher Graphics, composing atomically with ultrawide FOV scaling with zero shader modifications.
- **Vendor-Scoped AMD RDNA 2 / Navi 33 Safety & Auto-VRAM >=90% Rescue (`host.rs`, `ownedslab.rs`, `pipeline/make.rs`, `cardmem.rs`):** Added strictly `0x1002`-scoped RDNA 2 / Navi 33 copy-slab and pipeline worker safety guards (leaving NVIDIA caches and worker scheduling untouched), plus automatic `>=90%` budget `PreOverflowGuard` hysteresis frame-boundary VRAM reclamation (`DAIRI_AUTO_VRAM_RESCUE`).
- **Next-Gen Launcher & F9 HUD (`overlay/perf.rs`, `launcher/`):** Added **Auto-Tune for My PC**, **Session Log Analyzer**, expanded root proxy DLL conflict detection with one-click **Quarantine** and **Open DAIRI Folder**, Crash Doctor `culpritModule` attribution, live `Stutters (>50ms)` + `HLE Watchdog` + `30FPS UNSTICK` badge on the F9 HUD, and full 13-locale coverage.
- **0% Shader Cache Invalidation:** `crates/larp-shader/` and `shaders/replace/` remain completely untouched.

---

## 1.3.0

### Core CPU & Frame-Pacing Breakthroughs
- **Multi-Queue Work-Stealing & Adaptive Chunk Splitting (`list/thin.rs`):** Replaced the single global `READY` mutex with a cache-line-aligned 4-shard + urgent work-stealing scheduler (`ReadyQueues`), dynamic chunk splitting (`384 -> 256 -> 192` words under backlog/waiters), and cross-queue single-chunk work-stealing from waiting relay/submit threads to crush worst-case `thin_wait_ms` spikes.
- **Title Fence Wait Tuning (`apps/larp/src/hooks.rs`):** Added adaptive spin-before-sleep (`FenceWaitPolicy`) with automatic sleep-trimming and escalating `WaitOnAddress` safety-net timeout (`50 -> 100 -> 200 ms`) to eliminate fence wait timeout spikes (`DAIRI_OPT_FENCE_WAIT`).
- **Windows 1 ms High-Res Timer & MMCSS `"Games"` Scheduling (`placement.rs`, `apps/larp/src/run.rs`):** Acquired `timeBeginPeriod(1)` with RAII `timeEndPeriod(1)` cleanup (`DAIRI_HIGH_RES_TIMER=0` opt-out) and registered latency-critical GPU relay/present threads with Windows MMCSS (`AvSetMmThreadCharacteristicsW("Games")`, `DAIRI_MMCSS=0` opt-out) so frame-wait loops never overshoot Windows 15.6 ms timer ticks.
- **Thread-Local Staging Ring, Zero-Alloc `tablefill` & `sendprep` Fast Path (`staging.rs`, `host.rs`, `list.rs`, `tablefill.rs`, `host/sendprep.rs`):** Added O(1) ring-cursor arena scanning, bounded `TlsChunkRing` epoch-synced with VRAM trims, `HostList::upload_aligned()` sub-allocation (`<= 256 KiB`), direct spare-capacity zero-alloc `tablefill::with_tls_entries()`, and a zero-alloc `sendprep` fast path for trivial single-group submissions (`order_violations = 0`).
- **Lock, Hash & Allocator Churn Elimination (`texevents.rs`, `shadow.rs`, `rt.rs`, `draw.rs`):** Replaced global `SHAPES` `Mutex<BTreeMap>` with `RwLock<FastMap>` + 16-entry thread-local cache, replaced `shadow.rs` SipHash `HashMap` with `FastMap` + reused thread-local scratch vectors, migrated `rt.rs` `SLOTS`/`OFF_SLOTS` to `RwLock<FastMap/FastSet>` with `DAIRI_RT` + `LARP_RT`, and switched `draw.rs` `reuse_built_vec` from `Vec::new()` to bounded `clear()`/`shrink_to()`.
- **One-Click PGO Build Helper (`scripts/pgo-build.ps1`):** Automates `-PgoGenerate`, `llvm-profdata merge`, and `-PgoUse` release builds on top of `scripts/build-release.ps1`.

### Zero-Warning Hygiene, Smart Diagnostics & Live Rescue
- **Zero Frame-0 Streamline Warnings (`streamline.rs`, `dlssfg.rs`, `host.rs`):** Deferred Frame-0 `slDLSSGSetOptions(On)` until after the first completed present with real swapchain/buffer DXGI formats, and sanitized DLSS-G copy descriptors (`Alignment = 0`, stripping invalid `ALLOW_DEPTH_STENCIL` on non-`D*` copies) to eliminate `0x0` extent and `cloneResource` alignment warnings.
- **Zero-Count UAV & Indirect Execution Hygiene (`descriptor/host.rs`, `list.rs`):** Fast-pathed `count == 0` unordered buffer views silently to the null slot at `debug`, short-circuited `max == 0` indirect executions, and separated transient skipped-PSO single-arg indirect drops from unsupported signatures.
- **Proxy-DLL & Mod-Aware Crash Doctor + Pre-Launch Mod Conflict Guard (`launcher/src-tauri/src/process.rs`, `power.rs`):** Detects external proxy DLLs (`dxgi.dll`, `version.dll`, `dinput8.dll`, `winmm.dll`) and `mods\` frames in crash stacks (never falsely blaming MFG-Unlocker), adds pre-launch amber warnings for `dxgi.dll` proxies and multi-trainer setups on Play & Mods, and adds one-click **Launch Safe Mode** (`DAIRI_NO_MODS=1`, `DAIRI_SUBMIT_AHEAD=0`) without modifying user mods or settings.
- **Live Emergency VRAM Purge & F10 Quick Profiles (`cardmem.rs`, `gameinput.rs`, `settings/menu.rs`):** Added safe frame-boundary VRAM reclamation triggered via `Ctrl+Shift+F9` or the new **F10 → Quick** page alongside live **Competitive / Balanced / Ultra** quick profiles and one-click 30-second F11 benchmark trigger.

### Open Showcase Hero, Launcher Power Suite, F9 Sparkline & Build-Time OpSec Gate
- **Unobstructed Showcase Hero Banner & Multi-Backdrop Switcher:** Redesigned the Play tab `.stealth-hero` into an open `min-height: 245px` zero-blur showcase banner framing the subject cleanly in the center-right (mirrored for RTL) with text-edge directional scrim and Quick Hardware Presets cleanly below; added **DAIRI Classic 16:9 / Pure Crimson Carbon / Custom Image** switcher + opacity slider across all 13 locales.
- **Elite Graphics Controls, Benchmark History, Quick Actions & Storage Inspector:** Promoted **Ray Tracing (`Hardware` / `Off — Max FPS`)**, **DLSS Preset (`Auto` / `J` / `K` / legacy)**, **NVIDIA Reflex**, and **Upscaler Sharpener (`Auto` / `RCAS` / `CAS`)** to the Graphics tab; added F11 Benchmark History (latest 10 runs + deltas vs previous run + **Copy Benchmark Card** + sanitized **Copy PortWatch Report**), Play **Quick Actions** (`Logs`, `Saves`, `Shader Cache`, `.dairi-profile.json` Export/Import with backups), and **Cache & Storage Inspector** with safe **Clear Stale Temp**.
- **Live F9 120-Frame Frametime Sparkline (`overlay.rs`, `overlay/perf.rs`):** Added a crisp 120-frame Crimson Carbon `#e11d48` live frametime sparkline with `16.7 ms` (60 FPS) and `33.3 ms` (30 FPS) horizontal dashed reference guides to the Full F9 HUD.
- **Hard Build-Time OpSec Gate (`scripts/build-release.ps1`):** Automatically scans packaged `dairi.exe` and `dairi-launcher.exe` (both ASCII/UTF-8 and even/odd-aligned UTF-16LE) for local usernames and checkout paths, failing the build if any leak is detected.
- **0% Shader Cache Invalidation:** `crates/larp-shader/` and `shaders/replace/` remain completely untouched.

---

## 1.2.0 - Work-Stealing Relay, L3 Topology Isolation, F11 Benchmark, Crash Doctor & Signature Hero Backdrop

### CPU & Frame-Time Breakthroughs
- **Inline Work-Stealing on Deferred Command Lists (`list/thin.rs`):** When the relay/submitting thread waits on an unfinished deferred list, it now steals and executes pending chunks inline (with cooperative chunk-level worker handoff and RAII zero-strand guarantees) instead of sleeping passively in `Condvar::wait`, cutting `max_thin_wait_ms` spikes under heavy Ray Reconstruction + 4× MFG load. Scales default translator workers for 8C/16T CPUs to `7` at `normal` priority (`DAIRI_DEFER_PRIORITY` overrideable).
- **L3-Cache-Domain Hinting & Background Worker Isolation (`placement.rs`, `dstorage.rs`):** Detects multi-CCX / multi-L3 topologies even on uniform-core CPUs (Zen 2/3/4/5 & Intel Hybrid), softly hints GPU relay/submit threads to preferred L3 cores via `SetThreadIdealProcessorEx`, and lowers bulk background workers (DirectStorage inflation & offline pipelines) to `THREAD_PRIORITY_BELOW_NORMAL` (`DAIRI_BG_PRIORITY=normal` opt-out) so they never preempt render/relay threads.
- **Zero-Allocation Enhanced Barrier Batching (`barriers.rs`, `host.rs`, `dlssfg.rs`, `copyback.rs`, `capture.rs`):** Replaced per-draw `Vec<Texture>` heap allocations in `barriers::bracket()` with stack-inline `BracketBuf` (`bracket_into`), thread-local scratch reuse, order-safe texture barrier coalescing, and combined texture+global barrier emission (`record_textures_and_global`).
- **Lock-Free Descriptor Heap Tracking (`descriptor/host.rs`):** Replaced `Mutex<BTreeSet<u32>>` and SipHash `Mutex<HashSet<u32>>` with lock-free atomic `SlotBitset` and `DirtySlots` bitmaps, eliminating SipHash and mutex contention across high-draw frames.
- **Async Submit-Ahead & Adaptive DirectStorage Cache (`submitahead.rs`, `inflate_cache.rs`):** Migrated `DAIRI_SUBMIT_AHEAD` (with silent `LARP_SUBMIT_AHEAD` fallback) and exposed an opt-in **"Async Submit-Ahead (CPU Boost)"** toggle in Launcher Settings. Scaled decoded zlib working-set budgets dynamically with system RAM (`512 MB` on 16 GB, `1,024 MB` on 32 GB, `1,536 MB` on 64 GB+, overrideable via `DAIRI_DSTORAGE_CACHE_MB`).

### Visual Polish, HUD & Rendering Stability
- **Live-Auto Prompt Debounce & Glyph Bounds Clamping (`gameinput.rs`, `prompts.rs`, `prompts/playstation.rs`, `prompts/font.rs`):** Added a 400 ms sustained-input hysteresis filter before flipping live-auto KBM/Controller prompts (preventing incidental mouse jitter or stick drift from triggering Scaleform layout shifts) and clamped redrawn key-cap & PlayStation lettering coordinates strictly inside their glyph bounds.
- **Streamline Frame-1 Extent Guard & 4B-Aligned 8-Byte Views (`streamline.rs`, `byteviews.rs`):** Blocked premature Frame-1 `slDLSSGSetOptions(Off)` calls before DLSS-G is ever armed and guarded `On` calls against `0×0` extents; extended `ID3D12Device15` byte-offset SRV fallback to cover 4-byte-aligned 8-byte views (`offset=4476 element=8`) cleanly.
- **0% Shader Cache Invalidation:** `crates/larp-shader/` and `shaders/replace/` remain completely untouched.

### Pro Ecosystem & Signature Stealth Hero Redesign
- **Built-In 30-Second Benchmark (`F11` in `overlay/perf.rs`):** Toggle a live 30-second capture with a Crimson Carbon top banner (`BENCHMARK 14.2s / 30s`), automatic 10-second on-screen summary card (`Avg FPS`, `1% / 0.1% Low`, `Avg prep / Max thin`, `VRAM Peak MB`, GPU/CPU tier), and privacy-clean JSON export (`logs/dairi-bench-<timestamp>.json`).
- **Launcher Crash Doctor (`launcher/src-tauri/src/process.rs`):** Automatically inspects `launcher.log` and crash records on non-zero exits, classifies faults (`GPU TDR`, `VRAM Pressure`, `Mod Crash`, `Missing Runtime`, `Driver Reset`), renders a Crimson Carbon diagnostic card, and provides one-click **"Copy Sanitized Bug Report"** scrubbing local usernames and `C:\Users\<name>\` paths across all 13 locales.
- **Signature 16:9 Hero Backdrop & Appearance Controls:** Integrated the widescreen DAIRI hero backdrop full-bleed behind the Play stage with RTL-mirroring cinematic carbon vignette, crimson glow, frosted-glass floating cards, and persisted **Settings → Appearance** controls (`Hero Backdrop` On/Off + `Backdrop Opacity` 35%–85%) across all 13 locales.

---

## 1.1.0 - CPU Frame-Time Breakthrough, Clean Streamline Sync & Mods Manager

### Performance & Frame Pacing
- **Deferred Command-List CPU Scaling (`list/thin.rs`):** Fixed CPU oversubscription on 8C/16T processors by scaling translator workers cleanly (`<=4T -> 2`, `<=8T -> 4`, `<=12T -> 5`, `<=16T -> 6`, `<=20T -> 8`, `<=24T -> 10`, `>24T -> 12`), lowering default translator worker priority from `above_normal` to `normal` (`DAIRI_DEFER_PRIORITY=normal|above_normal`), waking blocked submitters before cleanup/COM `Release` runs, deduplicating alternating COM refs via a 64-slot inline cache, and eliminating per-submission `Vec` allocations.
- **Zero-Storm Hitch Telemetry (`host.rs`):** Replaced per-frame hitch log spam (35,061 lines in a 5-hour run) with in-memory aggregation: logs immediate `WARN` only for severe hitches (`>= 150 ms`, rate-limited to 1/s) plus a compact 5-second hitch summary (`count`, `max_dt_ms`, `max_prep_ms`, `max_thin_wait_ms`, `max_pso_wait_ms`); full per-frame logging remains opt-in via `DAIRI_HITCH_LOG_ALL=1`.
- **Submission Prep & Fed-Heap Hot-Path Cuts (`host.rs`, `heapfeed.rs`):** Switched `Batch::index` from SipHash to `FastMap` with thread-local reuse across submissions, hoisted empty-`PLANNED` checks outside the 14,000-step `run_deferred` loop, reused `declared_writes` maps, scanned only active shards (`8` vs `32` cache lines) in `writers_done`, removed per-submission heap allocations in `take_all`, and replaced `O(Q * W)` overlap scans in `partition_overlapping_small_writes` with `O((Q + W) log Q)` sorted interval binary search.
- **Mesh-Pipeline Residency Hysteresis (`pipeline/make.rs`):** Raised mesh residency pause threshold from `75%` to `88%` of the process commit ceiling (eliminating premature 8-minute shutoffs on 32 GB PCs) and replaced the permanent one-way shutoff latch with hysteresis auto-recovery (auto-resumes below `78%` commit once `>= 3 GiB` headroom recovers).

### Rendering, Frame Generation & Queue Safety
- **Streamline DLSS-G Sync & Warning Elimination (`streamline.rs`, `dlssfg.rs`, `reflex.rs`):** Sanitized all tagged resource extents against live texture dimensions (preventing `0 x 0` backbuffer extents), serialized `slDLSSGGetState` strictly on the present thread **after** `Present` returns (removing off-thread init queries and sync-present mutex contention), enforced `Alignment = 0` + minimal flags on host Streamline resources, and enforced strictly monotonic Reflex present frame tokens so out-of-order presents cannot occur.
- **Present Queue Grace Drain (`queue.rs`):** Added a bounded 8 ms present-boundary grace poll before force-draining held memory-value waits and fences, allowing late CPU write-back jobs and GPU fences to land in order without risking TDR cascades.
- **Native Byte-Offset SRV Fallback (`byteviews.rs`, `descriptor/host.rs`):** Enabled `ID3D12Device15::TryCreateShaderResourceView` (`D3D12_SRV_DIMENSION_BUFFER_BYTE_OFFSET`) fallback for 4-byte-aligned non-power-of-two views (such as 12-byte `R32G32B32` views at `offset % 12 != 0`) instead of leaving descriptors null.
- **0% Shader Cache Invalidation:** `crates/larp-shader/` and `shaders/replace/` remain completely untouched; existing shader caches stay 100% valid.

### Pro HUD, Launcher Mods Tab & Polish
- **Upgraded F9 Crimson Carbon HUD (`overlay/perf.rs`):** Added live `1% low` / `0.1% low` FPS and `CPU prep ms` vs `GPU wait ms` bottleneck indicator (`CPU-lim` / `GPU-lim` / `even`) to both Simple and Full F9 HUD modes, and fixed `DAIRI_PERF_OVERLAY` env lookup.
- **Launcher Mods Manager:** Added a dedicated **Mods** tab across all 13 locales listing active `.dll`/`.asi` and `.disabled` mods in `mods\` with one-click Enable/Disable toggles, live **NightHAWK** detection badge, and one-click `mods\` folder access.
- **Cleaner CLI & Logs:** Updated remaining `--help` environment descriptions to `DAIRI_*` (preserving silent `LARP_*` fallback), silenced legacy `settings.ini` keys (`language`, `exposure`, `nvapi_cvv`) to `debug`, and synced version `1.1.0` across all runtime, launcher, and packaging manifests.

---

## 1.0.0 - Initial Standalone DAIRI Release

- **Standalone Identity & `Stealth Hero` + `Crimson Carbon` Redesign:** Rebranded runtime (`dairi.exe`), Tauri launcher (`dairi-launcher.exe`, Top Glass Navbar + geometric DAIRI `D` SVG logo & icon set + wide radial Hero Play stage + 2-column hardware tier cards across all 13 locales including RTL Arabic), and in-game `F9`/`F10` Crimson Carbon overlays, targeting `https://github.com/ZEROED911/dairi`.
- **Universal Modern PC Support (6–32 GB RTX, Intel Hybrid & AMD Zen 2–5, 16–64 GB RAM):** Adaptive VRAM tiering (`6–8 GB` / `10–12 GB` / `16–32 GB` ReBAR ON & OFF), automatic RTX 50 Blackwell native Streamline 4x MFG detection (skipping `MFGUnlocker.dll`), commit-bounded shader compilation with `PrivateUsage` tracking and offline D3D12 device recycling, and automatic mesh-pipeline residency on `>= 32 GB` RAM hosts.
- **Stability, Input & Ecosystem Compatibility:** Fixed `0.6.x` descriptor-remake and tiled-alias races, `AliasPool` DLSS-switch leaks, 80-min VRAM overflow lockups, F10 input softlocks, Focus+Aim camera cancellation, 4-motor impulse triggers & DualSense 5.1/7.1 haptics, and added native `NightHAWK v15 OMEGA` shared-page interop (`0x5A52_4F58_0000`) while preserving `larp-image-{hash16}.dll`, `mods\`, `%LOCALAPPDATA%\larp`, and `LICENSE` (GPL-3.0-or-later).
