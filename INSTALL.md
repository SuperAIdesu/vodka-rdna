# Installing the Linux/Strix Halo stack

This guide covers the Linux + Wine + patched RADV/vkd3d-proton setup for
vodka-rdna on an AMD Strix Halo APU (Ryzen AI Max+ 395 / Radeon 8060S).
You need your own game dump; no game files are shipped here.

**Important:** the target package is named `larp`, but its binary target in
`apps/larp/Cargo.toml` is `vodka`, so builds produce `vodka.exe`. The scripts
also look for `larp.exe` if you rename it, and `EXE=` overrides the path.

## 1. Packages

On Arch-based systems (package names are Arch's):

```sh
sudo pacman -S --needed base-devel git wine \
    rustup clang lld llvm mingw-w64-gcc \
    meson ninja python-mako python-yaml python-packaging glslang spirv-tools \
    libdrm wayland wayland-protocols libx11 libxcb libxrandr libxshmfence libxxf86vm expat zstd libelf \
    xz unzip curl pyside6
```

`wine` 11.23+ is recommended, or point `PROTON=/path/to/Proton` at a Proton
install (`USE_SYSTEM_WINE=1` forces system Wine). `pyside6` is only needed for
the launcher.

```sh
rustup default stable
cargo install cargo-xwin --locked    # only needed if you skip ./setup.sh sdk
```

## 2. Build

All state goes outside the source checkout, in `LARP_HOME` (default:
`../vodka-rdna-home` beside the repo):

```sh
./setup.sh               # sdk dlls mesa vkd3d wine prefix larp fsr4
./run.sh shaders         # prepare-shaders + pipeline warm (once)
./run.sh play            # 2560x1440, FSR Quality, Series X, RT off
```

`setup.sh` can target individual steps (`sdk`, `dlls`, `mesa`, `vkd3d`,
`wine`, `prefix`, `larp`, `fsr4`). `fsr4` copies `amdxc64.dll` from Proton
and fetches `amdxcffx64.dll`; set `PROTON=` if auto-detection cannot find a
Proton install. `dlls` fetches the pinned FidelityFX SDK 2.4 DLLs, DXVK's
`dxgi.dll`, `d3dcompiler_47.dll`, `dxil.dll`, SDL3 and DXC.

The equivalent home-based commands are `valhalla/build.sh drivers`,
`valhalla/build.sh [diag|release]`, and `valhalla/play.sh`.

## 3. Point it at the dump

Write `GAME=/path/to/your/dump` in `run.conf` (or let `./run.sh play` ask on
first start), or for `valhalla/play.sh` put the path in
`$LARP_HOME/game-dir.txt`. The folder must contain the title executable
(`GAME_EXE=game_scarlett_master.exe` by default).

## 4. Play

```sh
./run.sh play
# or
valhalla/play.sh
XOUT=1920x1080 FSR=1 valhalla/play.sh
XOUT=2560x1440 FSR=1 FG=1 valhalla/play.sh
python3 valhalla/launcher/valhalla.py
```

Defaults: Series X, 2560x1440, FSR Quality (`LARP_UPSCALER_SCALE=0.6667`),
ray tracing off (`LARP_RT=off`), frame generation off (optional), mouse and
keyboard on via `bindings.ini`, dedicated raw-input thread off under Wine
(`LARP_MOUSE_RAW_THREAD=0`), one host pad slot.

Settings can go in `run.conf`, after `run.sh play VAR=value`, in front of
`valhalla/play.sh`, or through the launcher. See
[docs/strix-halo-setup.md](docs/strix-halo-setup.md) for the variable table
and migration notes (the target uses `LARP_*` variables; xmem `VICTORY_*`
switches are not passed).

The log of the last run is in `$LARP_HOME/logs/` (launcher/play.sh:
`play.log`; `run.sh` keeps timestamped `shaders-*.log`/`play-*.log` and
`last.log`).

## Troubleshooting

| Symptom | Cause, fix |
|---|---|
| `LARP_HOME must be outside the source tree` | the target refuses game-derived data inside the checkout; unset or move `LARP_HOME` |
| `not built yet` / missing drivers | run `./setup.sh` (or `valhalla/build.sh drivers` then `valhalla/build.sh`) |
| FSR needs DLLs | run `./setup.sh dlls` and `./setup.sh fsr4` (FSR 4 needs Proton's `amdxc64.dll`); use `FSR=0` to skip |
| FSR 4 missing | check `$LARP_HOME/dlls/fsr4/` and `PROTON`; the SDK provider can fall back to FSR 3.1 |
| mouse does not turn camera | keep `NATIVE_INPUT=0` (`LARP_MOUSE_RAW_THREAD=0`) and `KBM_PC=1` |
| long first start | shaders/pipelines are prepared once; rerun `./run.sh shaders` after an update |
