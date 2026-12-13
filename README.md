# DAIRI

**Standalone Windows x64 Direct3D 12 Compatibility Layer**  
Repository: [https://github.com/ZEROED911/dairi](https://github.com/ZEROED911/dairi)

**DAIRI** is a standalone, performance-hardened Windows x64 Xbox Series compatibility layer engineered for universal modern PC hardware — from **6 GB to 32 GB NVIDIA RTX GPUs** (ReBAR ON and OFF), **Intel Hybrid 12th–15th Gen & AMD Zen 2–5 / X3D** (`x86-64-v3`) CPUs, and **16–64 GB RAM** systems.

> **Important:** This repository and its release archives contain **no original game files, game code, game assets, saves, caches, or proprietary SDK binaries**. Supply your own copy of the Xbox Series title. DAIRI is an independent open-source project unaffiliated with the game's developer or publisher. Replacement HLSL shaders live under `shaders/replace/`.

---

## Key Capabilities

- **Universal VRAM & ReBAR Adaptive Tiering (6 GB – 32 GB RTX):**
  - **6–8 GB VRAM:** Strict `AliasPool` sharing, compact texture heap blocks, high residency priority, and sustained VRAM overflow protection with hysteresis & cooldown (preventing permanent 5 FPS eviction lockups).
  - **10–12 GB VRAM:** Balanced residency, bounded kept-mip / staged caps, and leak-free `AliasPool` teardown across upscaler switches.
  - **16–32 GB VRAM (ReBAR ON & OFF):** Elevated placement caps (`86%` on `>= 13 GiB` budgets) with `>= 2 GiB` reserved for NVIDIA driver/NGX headroom, eliminating PCIe spill thrashing.
- **Architecture-Aware Frame Generation:**
  - **RTX 50-Series (Blackwell):** Automatically detected at runtime; uses native NVIDIA Streamline DLSS 4 + 2×/3×/4× Multi-Frame Generation and automatically skips `MFGUnlocker.dll`.
  - **RTX 20 / 30 / 40 Series:** Native Streamline DLSS + optional built-in `MFG-Unlocker` support alongside FSR and Intel XeSS 3.
- **Stutter & Memory Discipline:**
  - **Mesh Pipeline Residency (`DAIRI_KEEP_MESH_PIPELINES`):** Auto-enabled on `>= 32 GB` RAM Windows hosts to eliminate 250–1,100 ms in-play material stutters while keeping `16 GB` hosts OOM-safe.
  - **Commit-Bounded Shader Compilation:** Tracks real process `PrivateUsage` (`GetProcessMemoryInfo`) with a 60% physical RAM compile ceiling, automatic offline D3D12 device recycling, and a startup progress watchdog.
  - **Dynamic CPU Scaling:** Scales deferred command-list translator workers dynamically across high-core Intel Hybrid and AMD Zen CPUs, with full `CLZERO`/`SSE4a`/`MCOMMIT` emulation.
- **Native PC Controls, DualSense & Mod Interop:**
  - 1:1 raw mouse aiming, context-aware driving/boat/aircraft (NumPad pitch/roll) controls, live `F10` Controls editor (softlock-free), PlayStation/Xbox/PC key-cap prompts, 4-motor impulse trigger rumble, DualSense adaptive triggers, and 5.1/7.1 surround-safe DualSense haptics.
  - **Seamless Mod & `NightHAWK v15 OMEGA` Interop:** Preserves `larp-image-{hash16}.dll` title image naming, `mods\` `.dll`/`.asi` loading, `%LOCALAPPDATA%\larp` save/cache compatibility, and automatic shared-page trainer input handoff (`0x5A52_4F58_0000`, controllable via `DAIRI_TRAINER=0|1`).
  - **Built-in VI-Ultrawide:** Native 21:9, 32:9, and 16:10 display support without external proxy DLLs.

---

## Requirements

- **GPU:** NVIDIA GeForce RTX 20 / 30 / 40 / 50 series (6 GB – 32 GB VRAM) with Direct3D 12 Shader Model 6.6, Resource Binding Tier 3, 32-lane wave ops, and DXR for hardware ray tracing.
- **OS & CPU:** Windows 10 or Windows 11 x64 with an `x86-64-v3` (AVX2) processor.
- **RAM:** 16 GB minimum (32 GB+ recommended for automatic mesh pipeline residency).
- **Runtimes:** Microsoft Direct3D 12 Agility SDK 1.620.2 beside `dairi.exe` (installed in one click via the launcher's **Runtimes** tab or `scripts\get-runtimes.ps1`). The GUI launcher uses Microsoft Edge WebView2.

---

## Quick Start

### Option 1 — Windows Installer (`DAIRI-Setup.exe`)
1. Download `DAIRI-Setup.exe` and `SHA256SUMS.txt` from [GitHub Releases](https://github.com/ZEROED911/dairi/releases).
2. Verify the digest:
   ```powershell
   Get-FileHash -Algorithm SHA256 .\DAIRI-Setup.exe
   ```
3. Run `DAIRI-Setup.exe` (installs per-user into `%LOCALAPPDATA%\DAIRI`, no admin prompt required) and launch **DAIRI** from the Start Menu or Desktop shortcut.

### Option 2 — Portable Archive (`dairi-win64.zip`)
1. Download `dairi-win64.zip` and `SHA256SUMS.txt` from [GitHub Releases](https://github.com/ZEROED911/dairi/releases) and verify its SHA-256 hash.
2. Extract to a writable folder outside your game directory.
3. *(Optional Portable Config)* Create an empty file named `dairi-portable.txt` next to `dairi-launcher.exe` before first launch to keep launcher configuration beside the executable.
4. Run `dairi-launcher.exe`, select your game folder (`game_scarlett_master.exe`), install required files under **Runtimes**, pick a hardware preset on **Play**, and click **LAUNCH DAIRI**.

### Option 3 — Command Line (`dairi.exe`)
```powershell
.\scripts\get-runtimes.ps1 -Components D3D12,DLSS,Streamline,FSR,SDL3
$env:DAIRI_GAME_DIR = 'F:\Games\Xbox Series Title'
$env:DAIRI_RESOLUTION = '2560x1440'
$env:DAIRI_FRAME_RATE = '60'
.\dairi.exe run 'F:\Games\Xbox Series Title\game_scarlett_master.exe' --execute --console series-x
```
*(Add `MFG` to `-Components` on RTX 20/30/40 GPUs for DLSS Frame Generation; RTX 50 Blackwell GPUs use native Streamline MFG automatically.)*

Run `.\dairi.exe config` to inspect active data and cache paths (`%LOCALAPPDATA%\larp\data` and `%LOCALAPPDATA%\larp\cache` by default so existing saves and shader caches carry over seamlessly). Every `DAIRI_*` environment variable silently falls back to its legacy `LARP_*` equivalent if unset.

### Offline Shader Prewarming
```powershell
.\dairi.exe prepare-shaders 'F:\Games\Xbox Series Title' --pipelines
```

---

## Mods & `NightHAWK` Interop

Place `.dll` or `.asi` mods inside a `mods\` folder next to `dairi.exe` (or point `DAIRI_MODS_DIR` to a custom directory; set `DAIRI_NO_MODS=1` to disable mod loading). When any mod loads, DAIRI automatically enables `NightHAWK v15 OMEGA` shared-page input arbitration (`0x5A52_4F58_0000`) so mouse/keyboard input cleanly hands off whenever the trainer menu opens. Override manually with `DAIRI_TRAINER=1` or `DAIRI_TRAINER=0`.

---

## Useful Environment Variables

| Variable | Effect |
| :--- | :--- |
| `DAIRI_GAME_DIR` / `DAIRI_DATA_DIR` / `DAIRI_CACHE_DIR` | Override game, save/settings, or shader cache folders. |
| `DAIRI_KEEP_MESH_PIPELINES=auto\|1\|0` | Keep compiled mesh-stage pipelines resident (`auto` = ON for `>= 32 GB` RAM). |
| `DAIRI_UPSCALER_SCALE=33..100` | Custom upscaler internal render scale percentage. |
| `DAIRI_TRAINER=1\|0` | Force-enable or disable `NightHAWK` shared-page input arbitration. |
| `DAIRI_HIDE_PAD_CURSOR=1\|0` | Hide mouse cursor automatically during controller activity (default `1`). |
| `DAIRI_HIDE_PIPELINE_BANNER=1` | Hide the top shader compilation progress banner. |
| `DAIRI_PERF_OVERLAY=1\|simple\|0` | Start with the F9 Crimson Carbon performance HUD open. |
| `DAIRI_OVERLAY_THEME=<preset>` | Override F9/F10 overlay theme (`crimson-carbon`, `ember`, `obsidian`, `paper`, `zinc`, `chalk`, `ink`). |
| `DAIRI_HITCH_MS=100` | Log frames of 100 ms or longer (`0` disables hitch logging). |

- **In-game hotkeys:** `F5` Force On-Foot · `F6` cursor lock · `F7` First-Person View · `F8` cycle vehicle auto-center · `[` / `]` live AimSensitivity · `F9` performance HUD · `F10` DAIRI Settings & live Controls · `Alt+Enter` borderless fullscreen.

---

## Build from Source

Requires Rust (per `rust-toolchain.toml`), Visual Studio Build Tools (C++ x64 + Windows SDK with `dxc.exe`), Node.js 24+, pnpm 10+, WebView2, and optionally NSIS (`makensis.exe`) for `DAIRI-Setup.exe`.

```powershell
# Verify runtime & launcher
.\scripts\check.ps1 -Scope Runtime
.\scripts\check.ps1 -Scope Launcher
.\scripts\tests\build-release.ps1

# Build full release package (portable universal x86-64-v3 + launcher + ZIP)
.\scripts\build-release.ps1 -AllowDirty

# Optional CPU-tuned or PGO builds
.\scripts\build-release.ps1 -TargetCpu znver4 -AllowDirty
.\scripts\build-release.ps1 -TargetCpu raptorlake -PgoGenerate F:\pgo -AllowDirty
.\scripts\build-release.ps1 -TargetCpu raptorlake -PgoUse F:\pgo\dairi.profdata -AllowDirty
```

Pass `-SkipInstaller` if NSIS is not installed locally. Outputs are written to `dist\` (`dairi-win64\`, `dairi-win64.zip`, `SHA256SUMS.txt`, and `DAIRI-Setup.exe` when NSIS is available).

---

## License & Upstream Credits

DAIRI is licensed under **GNU General Public License v3.0 or later (`GPL-3.0-or-later`)**. See [LICENSE](LICENSE). Complete corresponding source code (including build scripts, replacement shader sources, and launcher sources) must accompany any distributed binary release per GPLv3 Section 6.

DAIRI builds upon and gratefully acknowledges open-source work from **skuza-oss/vodka**, **VIctory** (Marvisak & contributors), **XCL** (ivall & contributors), **CNF-larp-GTA-6**, **larpcity/larp**, **gamingwithhomie/larp**, **VI-Ultrawide** (outcome), **Universal MFG-Unlocker** (dashdogy), **OceanDrive** (SpaYco & contributors), **Tequila** (recompdev), **GIMZZY**, **DropItLikeItsHot**, **MiniXS**, and **Boxon**.
