# Strix Halo Linux/Wine setup (vodka-rdna)

> This Linux/Wine workflow is the authoritative setup for the Strix branch. The
> legacy Windows Tauri launcher, dGPU vendor features and Windows PC Setup
> automation are out of scope; see `docs/migration-status.md`.

Linux integration for the Strix Halo APU (Ryzen AI Max+ / Radeon 8060S,
unified memory) using the patched RADV, vkd3d-proton and Wine flow carried
over from the xmem tree. Nothing game-derived is written inside the checkout:
the target has a `.larp-root` marker and the runtime enforces that policy.

All built and derived state lives in `LARP_HOME` (also accepts
`VALHALLA_HOME` for compatibility), defaulting to
`../vodka-rdna-home` beside this repository:

```
vodka-rdna-home/
├── bin/          vodka.exe + shader-replace/
├── drivers/      patched Mesa RADV + vkd3d-proton DLLs
├── dlls/         dxgi, d3dcompiler_47, dxil, SDL3, fsr/, fsr4/
├── deps/         fetched sources/builds (mesa, vkd3d, wine, msvc, dxc)
├── prefix/       Wine prefix (winebus DisableHidraw=1 for SDL pads)
├── data/         cache/, saves/, mesa-cache/, vkd3d-cache/, captures/
└── logs/         run/play logs
```

## Build

```sh
./setup.sh                  # sdk dlls mesa vkd3d wine prefix larp fsr4
./run.sh shaders            # larp prepare-shaders <game> --pipelines
./run.sh play               # 2560x1440, FSR Quality, Series X, RT off
```

`setup.sh` steps can be run alone: `setup.sh mesa`, `vkd3d`, `wine`,
`prefix`, `larp`, `fsr4`, `dlls`, `sdk`. `larp` drives
`valhalla/build.sh` (target package `larp`; its `[[bin]]` is named `vodka`,
so the built file is `bin/vodka.exe` — the scripts also accept `larp.exe` if
renamed, and `EXE=` overrides the path). `PROFILE=diag` selects the
diagnostics profile; default is release.

The older/home-based workflow is also available:

```sh
valhalla/build.sh drivers    # patched RADV 26.3.1 + vkd3d-proton
valhalla/build.sh            # diag profile -> $LARP_HOME/bin/vodka.exe
valhalla/build.sh release    # release profile
valhalla/play.sh
valhalla/play.sh shaders     # prepare-shaders --pipelines
```

If `setup.sh sdk` has run, the build uses `deps/msvc` with clang-cl/lld-link;
otherwise `valhalla/build.sh` requires cargo-xwin. `setup.sh dlls` also
fetches the pinned FidelityFX SDK 2.4 loader/upscaler/framegeneration DLLs
and SDL3, and creates a `deps/bin/dxc` Wine wrapper so `apps/larp/build.rs`
can compile the replacement shaders on Linux.

FSR 4 needs AMD's `amdxcffx64.dll` and Proton's `amdxc64.dll`;
`setup.sh fsr4` fetches/installs them into `dlls/fsr4/` and the prefix
system32 (set `PROTON=/path/to/Proton` if auto-detection misses it). Without
`fsr4/`, the runtime can still fall back to the SDK's own FSR provider.

## Run

`valhalla/play.sh` (and the launcher) use the patched driver through
`VK_DRIVER_FILES`, `mmdevapi=b;d3d12,d3d12core,dxgi=n;...` overrides,
the same Wine prefix/SDL hidraw setup, and a systemd user scope memory cap
(`KEEP_FREE`, default 8192 MiB). Strix defaults:

| Setting | Default | Notes |
|---|---|---|
| `CONSOLE` | `series-x` | `series-s` also accepted |
| `LARP_RESOLUTION` / `XOUT` | `2560x1440` | `1920x1080` for 1080p |
| `LARP_UPSCALER` / `FSR` | `fsr` (quality `0.6667`) | `FSR=0` uses the title's own |
| `LARP_FRAME_GENERATION` / `FG` | `off` | `FG=1` -> `2x` with `LARP_FRAME_GENERATOR=fsr` |
| `LARP_RT` / `RT` | `off` | `RT=1` -> `LARP_RT=hardware` |
| `LARP_FRAME_RATE` | `60` | target choices 20/30/40/60 |
| `KBM_PC` | `1` | maps to `LARP_MNK` / `bindings.ini` in data dir |
| `NATIVE_INPUT` | `0` | maps to `LARP_MOUSE_RAW_THREAD=0` (raw-input thread off) |
| `ONE_PAD` | `1` | target already merges pad + keyboard/mouse |
| `KEEP_FREE` | `8192` | MiB left for the rest of the system |

`run.conf` (created on first `run.sh` from `run.conf.default.txt`) can set
any of these and `LARP_*` runtime options (`LARP_4K_UI_PLANE=1`,
`LARP_SKIP_INTRO=1`, `LARP_SKIP_BINK=1`, `LARP_FRAMETIMES=<file>`, ...).
`INPUT_SCRIPT=<path>` maps to the target's `LARP_INPUT_SCRIPT` scripted-input
file; `CAPTURE=1` saves frames under `data/captures/`.

Launcher:

```sh
python3 valhalla/launcher/valhalla.py
python3 valhalla/launcher/valhalla.py --dry-run
python3 valhalla/launcher/valhalla.py --selftest
```

Frame-time analysis for `LARP_FRAMETIMES=<file>` (one gap in microseconds
per present):

```sh
python3 valhalla/frametimes.py <log> [--from S] [--to S]
```

Patches live in `patches/`; edit under `LARP_HOME/deps/<name>`, rebuild with
`./setup.sh <name>`, and save with `valhalla/patch.sh <name>`.

Migration notes: xmem-only switches (`VICTORY_*`, the F1 menu and its
`run.conf.default.txt` menu entries, `VICTORY_NATIVE_COMPUTE`, old
`VICTORY_KEYS` schedules) are not passed to the target. The target uses its
own `LARP_*` variables and `prepare-shaders --pipelines` CLI; its old
`shaders` / `warm` modes are both mapped to that command.
