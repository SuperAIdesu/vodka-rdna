# vodka-rdna

[![Discord](https://img.shields.io/badge/Discord-join-5865F2?logo=discord&logoColor=white)](https://discord.gg/UbvZsSkxz)
[![QQ group](https://img.shields.io/badge/QQ%20group-1137057759-12B7F5?logo=tencentqq&logoColor=white)](#community)

**English** · [简体中文](README.zh-CN.md)

[VODKA](https://github.com/skuza-oss/vodka) made to run on **AMD Radeon cards**. VODKA is skuza's fast fork of `larp`, the Xbox Series compatibility layer. This tree is the **Strix Halo / Linux-Wine fork**: the supported workflow is Linux + patched RADV + vkd3d-proton + Wine, driven by the Strix scripts and `valhalla/launcher/valhalla.py`.

> **This repository contains no game files, game code, game assets, saves, caches, or proprietary SDK binaries.** You need your own copy of the game. The project is independent of the game's developer and publisher, and of VODKA's author.

## Strix Halo scope (authoritative)

The Linux/Wine workflow is the authoritative path on this branch:

- Setup and runtime prerequisites: [`docs/strix-halo-setup.md`](docs/strix-halo-setup.md)
- Architecture, memory model and current state: [`docs/strix-halo.md`](docs/strix-halo.md)
- Migration status: [`docs/migration-status.md`](docs/migration-status.md)
- Linux launcher/scripts: `setup.sh`, `run.sh`, `env.sh`, `valhalla/`

**Out of scope on this branch:** the Windows Tauri launcher's dGPU-era features (vendor driver gating, vendor upscalers/frame generation, Windows PC Setup automation and dedicated-memory presets), Windows `play.ps1`/`vodka-launcher.exe` as the primary UX, and Windows-only release packaging. Those files remain only as legacy/optional Wine-side helpers; use the Linux/Wine scripts and documentation above. FSR/FFX remains supported.

## Legacy Windows quick start (reference only)

The original Windows/AMD release flow still exists in this tree for reference: `scripts/get-runtimes.ps1`, `scripts/play.ps1`, the Tauri launcher under `launcher/`, and `scripts/build-release.ps1`. On the Strix branch the launcher has been pruned to FSR/FFX and the Linux/Wine prerequisites; vendor upscaler/frame-generation downloads and PC Setup checks are disabled and should not be expected to work. Prefer the Linux/Wine setup above.

For a portable legacy Windows build, `vodka-win64.zip`/`vodka-rdna-win64.zip` and `SHA256SUMS.txt` are built by `scripts/build-release.ps1`; the release's `play.ps1` uses `scripts/get-runtimes.ps1` for Shaders, D3D12, FSR and SDL3 only.

**If something goes wrong on Linux/Wine**, open an [issue](https://github.com/VGLALALA/vodka-rdna/issues) with your GPU, kernel/Mesa/Wine versions and the relevant log from the Strix run.

## Community

- Discord: [discord.gg/UbvZsSkxz](https://discord.gg/UbvZsSkxz)
- QQ group: **1137057759**

## Performance on AMD

RX 7900 XTX, Ryzen 7 9800X3D, 32 GB. Series X, 1920×1080 output, no upscaler set, ray tracing on, 60 fps cap, frame generation off, warm caches. Each round is 120 s in the opening scene with the camera turning, after a 30 s settle, with every frame time recorded (`LARP_FRAMETIMES`). Measured on 2026-12-11.

| Round | Avg fps | 1% low | 0.1% low | Longest frame |
| --- | ---: | ---: | ---: | ---: |
| 1 | 41.1 | 36.5 | 34.9 | 29.0 ms |
| 2 | 41.1 | 36.3 | 34.2 | 29.8 ms |
| 3 | 42.5 | 37.7 | 36.1 | 28.8 ms |
| **Mean** | **41.6** | **36.9** | **35.1** | |

No frame took longer than 30 ms in any round. These figures are not comparable with VODKA's own NVIDIA figures below, or with other forks' published ones: the card, scene and settings differ.

## What was wrong on AMD, and what changed

VODKA never checked for an AMD card, so none of the workarounds larp's AMD builds carry were in it, and one of its own changes crashed AMD's driver.

- **The shader-compile crash** (`amdxc64.dll+0xe8f875`, every start). VODKA v0.4.7 gave every loaded view's size query a handle of its own. AMD's compiler crashed on three ray tracing resolve shaders built that way. Now only a buffer's size query gets one, as larp has it.
- **AMD workarounds, on when the card is AMD's** (from larp's AMD builds and [ReVictory-RDNA3](https://github.com/VGLALALA/ReVictory-RDNA3)):
  - fences before the ray tracing structure builder's atomics (`LARP_BVH_FENCES`);
  - uniform descriptor indices read from the first lane in pixel shaders (`LARP_HEAP_FIRST_LANE`);
  - coherent UAVs across group barriers (`LARP_COHERENT_VIEWS`);
  - killed pixels leave at the kill (`LARP_NO_LIVE_QUADS`);
  - of those, every pixel goes on past the kill and the killed ones are discarded at the end, so foliage has no stepped outlines against the sky (`LARP_KILLS_GO_ON`, larp #3535; off by default on RX 6000 cards, where `all` turns it on; it also takes a list of shader hashes);
  - plain integer forms in place of bit-field and wide-multiply operations (`LARP_PLAIN_INTS`);
  - 32-lane forms for programs that do not translate for 64 lanes;
  - at most 8 pipeline workers, and the breakable-glass prepass left out (`LARP_AMD_GLASS_PREPASS=1` makes it).
  Each switch takes `0` or `1`; none changes anything on an NVIDIA card.
- **View heaps of 1,000,000 views** (`LARP_UNCAPPED_VIEWS=1` for the larger heap). The replacement shaders have that heap's slots built in; with the larger heap on AMD, larp's AMD builds found the world black.
- **Tools**: `LARP_FRAMETIMES=<file>` writes every time between presents; `LARP_PIPELINE_TRACE`, `LARP_PREPARE_ONLY` and `LARP_PREPARE_SAVE` find a shader the driver's compiler crashes on.

### Testing indirect lighting dispatches

For GPU hangs around indirect lighting work, set `$env:LARP_GUARD_RT_DISPATCH = '1'` before launch. This routes 21 selected compute programs through the existing GPU argument clamp. It adds a compute pass and can drop invalid or over-budget work. Check the log for `RT lighting dispatch guard recorded` and compare the same save with the variable unset. This diagnostic option is off by default and does not address invalid memory references.

For hangs inside indirect mesh draws (seen on RX 7900 XT), set `$env:LARP_GUARD_MESH_INDIRECT = '1'` before launch. Indirect mesh draws then go through the same clamp: a record over 65,535 groups runs empty and y and z are cut to 1. Check the log for `indirect mesh guard recorded`. Off by default.

## Requirements

- **Strix Halo (RDNA 3.5) APU/iGPU** with unified memory, using the Linux/Wine stack documented in [`docs/strix-halo-setup.md`](docs/strix-halo-setup.md) (patched RADV, vkd3d-proton, Wine, SDL3, DXC wrapper).
- An x86-64-v3 CPU with AVX2.
- Microsoft Direct3D 12 Agility SDK 1.620.2 and AMD FidelityFX for FSR/FFX beside the executable.
- Your own copy of the Xbox Series version of the game.

Legacy Windows/dGPU notes below are historical and out of scope for the Strix branch.

## Using it

The authoritative setup and launch instructions are [`docs/strix-halo-setup.md`](docs/strix-halo-setup.md). Use the Linux scripts (`setup.sh`, `run.sh`, `env.sh`, `valhalla/`).

### Legacy Windows launcher / command line (out of scope)

The Tauri launcher (`launcher/`) and Windows helper scripts (`scripts/play.ps1`, `scripts/get-runtimes.ps1`, `scripts/vodka-launcher`) are legacy Wine-side helpers on this branch. Vendor-specific launcher features and Windows PC Setup checks are disabled; FSR/FFX, shaders, D3D12 and SDL3 remain. The launcher can still be used for FSR/FFX settings and LarpCity save import when running the Windows binary under Wine, but it is not the supported Strix workflow.

### Selecting the FSR frame generation provider

Set `$env:LARP_FSR_FG_VERSION = '3.1'` before launching to try a different interpolation provider without changing the FSR upscaler. The first matching version in the FidelityFX list wins. You can also specify an exact version such as `3.1.6`. Check the frame generation context line in the log for the version actually used.

This option does not enable frame generation. Enable FSR 2× in F10 to test it. If the requested provider is unavailable or refuses creation, the runtime logs a warning and uses the SDK default. Unset the variable or set it to `default` to restore automatic selection.

### Keeping the HUD separate at 4K with FSR frame generation

If the minimap or text distorts when the camera moves at 3840×2160, try `$env:LARP_4K_UI_PLANE = '1'` before launching. Enable FSR 2× as usual. The game renders the interface separately so the presenter can draw it over both the interpolated scene and the original scene. The log reports `FSR 4K: submitted generated scene with UI composited after interpolation` on the first successful submission. If the expected plane is missing, FSR skips interpolation for that frame.

This option reserves an additional 64 MiB for the title's back buffers at 3840×2160, plus the presenter's copy of the overlay. It stays active for the session even if you toggle FG off. Unset the variable and restart to restore the stock layout. Other output sizes keep their existing layout.

### Upscaler and frame generation on Strix

Use **FSR/FFX** for both upscaling and frame generation. The Strix branch intentionally keeps only FSR/FFX; vendor upscalers, Reflex and frame-generation unlockers are removed from the launcher and runtime downloader.

`upscaler_mode` takes `native` (full-resolution AA, Series X only), `ultra quality`, `quality`, `balanced`, `performance` or `ultra performance`. FSR frame generation is 2× (`frame_generator = fsr`, `frame_generation = 2x`). The benchmark figures below count native rendered frames with frame generation disabled.

### Optional frame pacing

Set `$env:LARP_EVEN_PACING = '1'` before starting the game to try steadier frame starts after a missed tick. This keeps the selected cap. When using FSR 2×, the presentation thread also checks the first generated frame's GPU fence before scheduling the original frame. A late fence can delay the second presentation, so compare latency and displayed frame times as well as FPS.

The default is off. Remove the variable and restart to compare against the original timing.

### PC Setup (out of scope)

The Windows-era **PC Setup** page (driver version, dedicated-memory presets, shader-cache driver profile, GPU scheduling, pagefile/Defender automation) is disabled on the Strix branch and no longer opens or prompts on first start. Use the Linux/Wine setup guide and scripts instead. LarpCity save import remains available on the Setup page.

### Mods

`.dll` and `.asi` mods in a `mods` folder beside `vodka.exe` load before the game starts (ported from LarpCity). `.asi` files beside ViceHook (`vicehook.dll`) are left to it. `LARP_MODS_DIR` adds another folder, `LARP_NO_MODS=1` turns loading off. Mods run with full access to your PC: only use ones you trust.

### Ultrawide (built-in VI-Ultrawide)

Turn on **Ultrawide** in the launcher's Graphics page (or set `LARP_ULTRAWIDE=1`) to play at your monitor's own resolution: 21:9, 32:9 or any other shape, with the HUD and menus laid out for it and the loading art fitted. It is [VI-Ultrawide](https://github.com/outcome/VI-Ultrawide) by **outcome**, built into `vodka.exe` (no `dxgi.dll` needed). Its options (a fixed `res_x`/`res_y` instead of the monitor's, `fov_scale`, `hud_scale`, `disable_upscaling`, ...) are in `ultrawide\uw-options.ini` beside `vodka.exe`, created on the first start with it on. Off by default; 16:9 players need nothing.

**16:10 monitors:** pick a 16:10 size in the launcher's Resolution list (3840x2400, 2560x1600, 1920x1200, 1680x1050 or 1280x800), or set `LARP_RESOLUTION` to one. The title's own mode list is 16:9 only, so these sizes start VI-Ultrawide's resolution, aspect and UI patches at the size you picked, with or without the Ultrawide toggle. `uw-options.ini` is not used with a 16:10 Resolution; VODKA sizes the back buffers and memory pools for the 16:10 output itself. Going back to a 16:9 size or Auto later is fine: a 16:10 size the game saved is put back to the 16:9 size inside it when the patches are not on.

### Native PC Keyboard & Mouse Controls

VODKA ships with native 1:1 raw mouse aiming, context-aware per-seat driving/boat/aircraft controls, surgical native RAGE actions (`H` headlights, `G` quick throw/detonate, `X` swap camera shoulder, `Ctrl` underwater dive, `RMB` drive-by aim without braking, scroll-wheel weapon switching, 0 ms minigame right-stick detection), PC keyboard key-cap / PlayStation button prompts, and a live in-game **`F10 → Controls`** editor (ported from `CNF-Mouse-Keyboard`, `Night6767/NativeKeyboardandMouse`, `Darner`, and `larpcity/larp`, GPL-3.0-or-later).

> **In-game preset:** Set the game's in-game controller scheme (**Pause → Settings → Controls**) to **`Classic`** (the game's stock default on fresh saves) so `Shift` = Sprint, `Ctrl` = Crouch, `Space` = Jump/Handbrake, `R` = Reload, `Q` = Cover, and PC key-cap prompts match out of the box.

- **Live hotkeys:** `F5` Force On-Foot toggle · `F6` cursor lock/unlock · `F7` First-Person View · `F8` cycle vehicle camera auto-center (`auto` 1.5 s / `off` / `on`) · `[` / `]` live AimSensitivity · `F9` performance HUD · `F10` settings & live Controls · `Alt+Enter` borderless fullscreen toggle.

### Deferring upscaler changes

If changing upscaler or render scale in F10 causes a device reset during play, try `$env:LARP_DEFER_UPSCALER_RESET = '1'` before starting the game. F10 still saves both choices, but marks them for the next launch. Restart to apply them. Frame generation and unrelated live options keep their usual behavior.

Leave this variable unset for normal live switching on supported setups. This workaround only avoids the in-session resize. It cannot prevent device loss during other GPU work.

### Post-Processing & Screen Effects

In **Settings → Graphics → Post-Processing & Screen Effects** (also in `settings.ini` and the in-game `F10` menu), you can toggle:

- **Motion Blur** (`motion_blur`) — camera and object motion blur.
- **Depth of Field** (`depth_of_field` / `LARP_DEPTH_OF_FIELD=0`) — *experimental*; disables depth-of-field blur so everything stays in focus.
- **Vignette** (`vignette` / `LARP_VIGNETTE=0`) — *experimental*; disables final-pass corner darkening (re-translates only the ~13 composite shaders on next launch).
- **Aim & Speed Vignette** (`aim_vignette` / `LARP_AIM_VIGNETTE=0`) — *experimental, build 1.0.2.1*; disables the extra dark vignette and exposure shift while aiming or driving fast.
- **Dark Screen Edges** (`dark_edges` / `LARP_DARK_EDGES=0`) — *experimental, partial*; disables the dark top/bottom/side screen gradients in both the composite and local-exposure grid.
- **Heat Haze** (`heat_haze` / `LARP_HEAT_HAZE=0`) — *experimental*; takes the built-in zero-heat-haze skip path in `PS_EarlyComposite_HeatHaze_*` and `CS_*ApplyDiffusionInScattering_HeatHaze`, removing heat shimmer distortion while keeping sky and atmospheric scattering intact.

All five shader/hook toggles default to **On** (leaving the title's look and full shader cache untouched until toggled off).

## vodka's own measurements (NVIDIA)

These are vodka's figures on an RTX 3070, kept for reference. For AMD, see [Performance on AMD](#performance-on-amd).

Measured on an **RTX 3070 8 GB** + **Ryzen 5 7600 (6C/12T)**, Xbox Series S preset, **1920×1080**, **DLSS Quality (Preset K)**, **Hardware Ray Tracing ON**, **Native / Frame Generation OFF**, 8 subrender workers, warm caches:

### VODKA v0.4.0 vs LarpCity `v1.2.6-rc.2` (Back-to-Back Warm Runs, `-NoCardTimes`)

| Benchmark | **VODKA v0.4.0** | LarpCity `v1.2.6-rc.2` (`06c7b857`) | Gain |
| --- | ---: | ---: | ---: |
| **City — Median (120 s open world)** | **`30.4 fps`** (`33.0 ms`) | `25.4 fps` (`39.4 ms`) | **+19.7%** (`+5.0 fps` / `-6.4 ms`) |
| **City — Matched Draws (`8.4k–9.1k`)** | **`29.8 fps`** | `26.0 fps` | **+14.6%** (`+3.8 fps`) |
| **City — 1% Low (p99 frametime)** | **`23.4 fps`** (`42.8 ms`) | `20.4 fps` (`49.1 ms`) | **+14.7%** (`+3.0 fps`) |
| **City — CPU Frame Prep** | **`3.9 ms`** | `6.3 ms` | **-38.1%** (`-2.4 ms`) |
| **Prologue — Median (best of 2 `rc.2`)** | **`47.0 fps`** | `43.2 fps` | **+8.8%** (`+3.8 fps`) |
| **Prologue — 1% Low (p99 frametime)** | **`36.2 fps`** | `33.0 fps` | **+9.7%** (`+3.2 fps`) |
| **Prologue — Peak VRAM** | **`6,122 MB`** | `6,414 MB` | **-292 MB** |

### Deterministic Prologue Cutscene (Historical Progression, `-NoCardTimes`)

| Metric / Draw Band | Original `cnf` v2 (`ce75e9b`) | **VODKA v0.2.2** | **VODKA v0.3.0 (Fat LTO + PGO)** | Gain vs `cnf` v2 |
| --- | --- | --- | --- | --- |
| **Overall Median FPS** | `40.20 fps` (`25.60 ms`) | `49.70 fps` (`20.10 ms`) | **`49.70 fps`** (`20.10 ms`) | **+23.6%** (`-5.50 ms`) |
| **Overall Mean FPS** | `36.34 fps` | `45.59 fps` | **`47.11 fps`** | **+29.6%** |
| **500–2000 draws** (interior / close-ups) | `43.80 fps` (`23.90 ms`) | `52.50 fps` (`19.10 ms`) | **`55.20 fps`** (`18.10 ms`) | **+26.0%** (`-5.80 ms`) |
| **3000–4500 draws** (heavy outdoor / water) | `27.60 fps` (`36.20 ms`) | `35.90 fps` (`27.80 ms`) | **`38.60 fps`** | **+39.9%** |
| **4500–7000 draws** (peak complexity) | `31.50 fps` (`31.70 ms`) | `35.90 fps` (`27.80 ms`) | **`36.90 fps`** | **+17.1%** |
| **Time to World Entry** | `60.5 s` | `52.4 s` | **`42.4 s`** | **-29.9%** (`-18.1 s`) |
| **Peak VRAM** | `7511 MB` | `7428 MB` | **`6415 MB`** | **-1096 MB** |

### Apples-to-Apples Same-Path `v0.2.2` → `v0.3.0` Progression (`LARP_CARD_TIMES=1`, `-Fast`)

| Build (same binary path & warm cache) | Overall Median | Mean | 1% Low | CPU Prep Median | `500–2000` draws | `3000–4500` draws |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| **VODKA v0.2.2** baseline | `38.70 fps` (`26.00 ms`) | `39.67 fps` | `25.40 fps` | `6.20 ms` | `49.50 fps` (`22.00 ms`) | `30.20 fps` |
| **VODKA v0.3.0 (Fat LTO + PGO)** | **`50.00 fps`** (`20.00 ms`) | **`47.14 fps`** | **`33.40 fps`** | **`3.00 ms`** | **`55.70 fps`** (`18.40 ms`) | **`37.60 fps`** |
| **Net `v0.3.0` Gain vs `v0.2.2`** | **+11.30 FPS (+29.2%)** | **+7.47 FPS** | **+8.00 FPS (+31.5%)** | **-3.20 ms (>2×)** | **+6.20 FPS (-3.60 ms)** | **+7.40 FPS (+24.5%)** |

### Open-World City Stress Test (`v0.3.0`, 15 s warmup + 120 s measurement, `-NoCardTimes`, 7000+ draws)

- **Overall:** **`33.00 fps` median** (`30.30 ms`), **`32.96 fps` mean**, **`48.4 s` world entry**, **`5867 MB` peak VRAM** (with NVIDIA DXCache trimmer reclaiming up to **~3.0 GB** of system RAM working set and `sendprep` gaining up to **1.29 ms/frame** of CPU/GPU overlap).
- **By draw band:** `3000–4500`: **`37.70 fps`** · `4500–7000`: **`33.10 fps`** · `7000+`: **`32.00 fps`** (`31.30 ms`).

In addition to Sprints 1–8 (which cut D3D12 command-list submissions from **152.5 to 78 lists/frame** and stripped >28,000 static DXIL instructions while keeping bit-exact unfused `SV_Position` invariance), `v0.3.0` adds Fat LTO + Prologue/City PGO (`x86-64-v3`), `RaytraceVBuffer` release-counter removal & `RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES` across 81 compute RT shaders, VRAM `LiveSlab` + `PREFER_FAST_TRACE` DXR acceleration, lock-free descriptor & region hot paths, 8 GB VRAM size-segregated heaps + `ownedslab` + `placeline`, split `sendprep` submissions, the complete **Gimzzy v3.0.0** audio-crackling and RAM/VRAM leak fix pack, and `larp-shader` exact mesh output counts & native f16/interp fixes. See the [changelog](CHANGELOG.md) for full details.

### Offline shader prewarming

To pre-translate shaders into the active `LARP_CACHE_DIR\shaders` cache before launching (also integrated into the GUI launcher):

```powershell
.\vodka.exe prepare-shaders 'F:\Games\Xbox Series Title' --pipelines
```

After the shader cache has recorded the title's pipeline creations (`prepare-shaders` stores their containers from the game files), make their host pipelines ahead of a run with:

```powershell
.\vodka.exe warm
```

`warm` reads the recorded creation list and pipeline blob cache under `LARP_CACHE_DIR`, builds each recorded pipeline in a child process with a timeout (a driver compiler crash or hang costs one pipeline and is listed in `warm-bad.txt`), resumes from `warm-done.txt`/the warm manifest, and can prioritize pipelines drawn in earlier runs with `--used`. Add `--limit N`, `--jobs N`, or `--again` as needed.

## Diagnosing long frames

Keep the shader cache when updating. The first launch can take longer while VODKA refreshes the pipeline manifest. It loads previously used pipelines and shadow casters while there is enough free RAM and Windows commit space.

The log reports frame intervals of 65 ms or more after startup. Search for `hitch: frame interval` and `DLSS frame generation: paused`. Times are in milliseconds. The preparation, wait and presentation counters can overlap, so adding them can overstate the delay.

Optional environment variables for troubleshooting are listed below. Restart the game after changing one.

| Variable | Effect |
| --- | --- |
| `LARP_HITCH_MS=100` | Log frames of 100 ms or longer. Set to `0` to disable these reports. |
| `LARP_THIN_PRIORITY=demand` | Default. List translator threads run at normal priority and are raised only while the game waits on them. `above` keeps them raised all the time (the behavior before this change); `normal` never raises them and restores the Windows power policy. |
| `LARP_THIN_BOOST=highest` | Raise an awaited translator above the game's own threads instead of level with them. |
| `LARP_DSTORAGE_YIELD_MS=4` | While the game waits on list translators, decompression workers pause up to this many milliseconds (20 at most) between reads. Off by default. |
| `LARP_HEAP_PASS_HELPERS=0` | Remake heap buffer views on the pass's own thread only. A number sets the helper thread count (default: half the CPU cores, 2–6). |
| `LARP_VIEW_STRIPES=0` | Use one lock for all buffer views instead of striped locks. |
| `LARP_BG_ECORES=0` | Disable background efficiency-core placement on hybrid CPUs. |
| `LARP_IN_WORLD_PIPELINE_WORKERS=2` | Limit pipeline workers after startup to two, capped by the startup worker count. |
| `LARP_LAZY_PIPELINES=1` | Skip replay of the full pipeline list. Compute, bake, cull and previously used graphics pipelines still load at startup. Leave Lazy Pipeline Compilation off for the smoothest first visit to a scene. |
| `LARP_PIPELINE_BANNER=startup` | Show compilation progress only during startup. The launcher's hide option still takes precedence. |
| `LARP_KEEP_GRAPHICS_PIPELINES=base` | Keep extra base pipelines in RAM. `all` adds quad variants. Both can increase startup time and memory use. Extra retention stops below 4 GiB of physical or commit headroom. Leave unset for selective preloading. |
| `LARP_RR_PREWARM_SR=0` | Skip early creation of the fallback upscaler on high-memory GPUs. |

Scheduling, pipeline retention and long-frame diagnostics incorporate work from [recompdev/Tequila v0.1.0](https://github.com/recompdev/tequila/tree/b1bafc74a939a183e36f98b175cb277c15a50b1f) under the GNU GPL.

## Build from source

For the authoritative Strix/Linux-Wine build and setup, follow [`docs/strix-halo-setup.md`](docs/strix-halo-setup.md) and use `setup.sh`/`run.sh`. The Rust workspace builds on Linux with the patched toolchain/wrappers described there.

### Legacy Windows packaging (out of scope)

The Windows packaging/launcher scripts (`scripts/build-release.ps1`, `scripts/play.ps1`, `scripts/vodka-setup.nsi`, `launcher/`) remain for reference/Wine use but are not part of the supported Strix workflow. Their previous vendor downloader and dGPU feature set has been pruned; only FSR/FFX and Wine prerequisites are retained.

## License and credits

vodka-rdna is licensed under **GPL-3.0-or-later**, as VODKA is. Third-party source retains its upstream notices. Publish each binary release alongside equivalent access to the complete corresponding source for that exact build at no additional charge, including its build scripts, shader sources, and launcher sources when applicable. See [LICENSE](LICENSE) and [GPLv3 section 6](https://www.gnu.org/licenses/gpl-3.0.html#section6).

- **VODKA**, by skuza and contributors, is what this fork is: everything here but the AMD changes above is theirs. [skuza-oss/vodka](https://github.com/skuza-oss/vodka).
- **larpcity/larp**'s AMD builds, **iceboerg00/larp-amd** and **ReVictory-RDNA3** provided the AMD workarounds ported here. [larpcity/larp](https://github.com/larpcity/larp), [ReVictory-RDNA3](https://github.com/VGLALALA/ReVictory-RDNA3).
- **VIctory**, by Marvisak and contributors, provides the original Xbox Series compatibility layer. [VIctory](https://github.com/Marvisak/VIctory).
- **XCL**, by ivall and contributors, served as a reference for title behavior. The resulting fixes were written in VIctory's code. [XCL](https://github.com/ivall/xcl).
- **Darner**, by TrustNo1 and contributors, provided mouse and keyboard bindings, 1:1 mouse look, map and menu hooks, and post-processing shader/hook strips (`depth_of_field`, `vignette`, `aim_vignette`, `dark_edges`, originally by way of VIda and ZiZc3's VI-Patch) ported from `v2026.12.04.01`. Darner also provided the benchmark baseline.
- **larp (CNF build)** and its contributors provided the direct source base for this fork.
- **Community Enhanced larp** (`gamingwithhomie/larp`) and its contributors provided several ported correctness, stability, performance, and screen-effect toggles (save recovery, indirect-record validation, BC7 dictionary decoding, GPU buffer sync/readback, `Wait32BitValueX` mask, Chapter 1 hang fix, upload deduplication, VRAM/RT/query optimizations, and PR #591 screen-effect wiring). [gamingwithhomie/larp](https://github.com/gamingwithhomie/larp).
- **VI-Ultrawide**, by outcome, provides ultrawide and any-resolution support with a scaled HUD (v0.1.9, built in as `crates/larp-ultrawide`). [outcome/VI-Ultrawide](https://github.com/outcome/VI-Ultrawide).
- **Universal MFG-Unlocker** (`dashdogy/MFG-Unlocker`) was an upstream Windows/dGPU integration; it is no longer downloaded or used by the Strix branch. [dashdogy/MFG-Unlocker](https://github.com/dashdogy/MFG-Unlocker).
- **OceanDrive**, by SpaYco and contributors (GPL-3.0), provided async depth-tested geometry / depth-only / shadow / quad-mask PSO compilation, slow PSO stall diagnostics, and Series S native TAAU upscaler fallback. [OceanDrive](https://oceanport.site/SpaYco/OceanDrive).
- **Upstream `larpcity/larp`** contributors (GPL-3.0-or-later) provided dozens of ported CPU/GPU/DXR/shader/correctness improvements integrated across `v0.3.0`–`v0.4.0` (including `#930`, `#1017`, `#1092`, `#1127`, `#1140`, `#1400`, `#1403`, `#1418`, `#1432`, `#1436`, `#1437`, `#1444`, `#1447`, `#1459`, `#1465`, `#1477`, `#1526`, `#1549`, `#1585`, `#1640`, `#1679`, `#1684`, `#1700`, `#1712`, `#1713`, `#1716`, `#1717`, `#1719`, `#1735`, `#1755`, `#1769`, `#1774`, `#1818`, `#1820`, `#1837`, `#1860`, `#1864`, `#1874`, `#1965`, `#2458`, `#3096`, `#3121`, `#3145`, `#3251`, `#3531`). [larpcity/larp](https://github.com/larpcity/larp).
- **GIMZZY** (`GimzzyLarpSrcV3.0.0`, GPL-3.0-or-later) provided the audio crackling fix suite (MMCSS `"Pro Audio"` + `THREAD_PRIORITY_TIME_CRITICAL`, x86_64 MXCSR FTZ+DAZ denormal flushing, 60 ms XMA decoded-ahead lead buffer, pooled XMA/Opus buffers, non-blocking refill, 50 ms dry-hold), RAM/VRAM leak & settle-hitch cures (`drivercache` NVIDIA DXCache working-set trimmer, `sweepfree`, `cardwait`, placed-view shape ring & descriptor normalization), GPU overlap/RT improvements (`sendprep`, `placeline`, `cullfirst`, `LARP_RT_FAST_TRACE`), and `larp-shader` passes (`meshexact`, `interphigh`, `f16native`).
- **DropItLikeItsHot** (`RicerBoy/DropItLikeItsHot`, GPL-3.0-or-later), **MiniXS** (`Androtim/MiniXS`, GPL-3.0-or-later), and **Boxon** (`CaullenOmdahl/Boxon`, GPL-3.0-or-later) provided `LARP_FILLED_LEVELS` (`#764`), the `descriptor::remake` / `with_host_or_pending` fixes (`#469`/`#471`), 64-way address-striped `watch.rs` + 4 KiB dirty tracking + 2 MiB `cold_skip` + hybrid `frame.rs` spin-sleep + dynamic MMCSS `"Games"` worker boost (`MiniXS #482`).
