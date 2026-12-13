# Changelog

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
