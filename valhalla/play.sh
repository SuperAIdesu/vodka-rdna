#!/bin/bash
# Play with vodka-rdna/larp on an AMD Strix Halo APU under Wine + patched RADV + vkd3d-proton.
#   valhalla/play.sh                       2560x1440, FSR Quality, ray tracing off (Strix defaults)
#   XOUT=1920x1080 valhalla/play.sh        1080p
#   FSR=0 valhalla/play.sh                 the title's own upscaler
#   FG=1 valhalla/play.sh                  AMD frame generation (needs FSR)
#   RT=1 valhalla/play.sh                  host ray tracing
#   CAPTURE=1 valhalla/play.sh             save the power-of-two frames and their draw lists to data/captures/
#   valhalla/play.sh shaders               translate the title's shaders ahead (and warm pipelines)
#   valhalla/play.sh warm                  same target command: prepare-shaders --pipelines
# Unattended runs: SECS=<seconds> (time limit), LOG=<file>, INPUT_SCRIPT=<larp input script>,
# SAVES=<folder> (another save folder). Target LARP_* variables can be set in front as well.
# Quit by closing the window; the script then stops the wineserver.
#
# Everything lives in LARP_HOME (default: vodka-rdna-home beside this repository), never in the
# source tree. Uses the patched RADV/vkd3d/wineserver prepared by ./setup.sh.
set -u
REPO="$(cd "$(dirname "$(readlink -f "$0")")/.." && pwd)"
source "$REPO/env.sh"
H="$home"
case "$(readlink -m "$H")/" in "$(readlink -m "$REPO")"/*) echo "LARP_HOME must be outside the source tree"; exit 1;; esac
mkdir -p "$H"
H="$(cd "$H" && pwd)"
GAME_EXE=${GAME_EXE:-game_scarlett_master.exe}
# The title's folder: GAME=..., else the first line of $H/game-dir.txt.
[ -z "${GAME:-}" ] && [ -s "$H/game-dir.txt" ] && GAME="$(head -1 "$H/game-dir.txt")"
if [ -z "${GAME:-}" ] || [ ! -f "$GAME/$GAME_EXE" ]; then
  echo "Title not found: put the path of its folder in $H/game-dir.txt (or GAME=...)"; exit 1
fi
for t in "$WINE_BIN" "$WINESERVER_BIN"; do [ -x "$t" ] || { echo "$t is missing: install Wine or set PROTON"; exit 1; }; done
EXE="${EXE:-}"
if [ -z "$EXE" ]; then
  if [ -f "$H/bin/vodka.exe" ]; then EXE="$H/bin/vodka.exe"
  elif [ -f "$H/bin/larp.exe" ]; then EXE="$H/bin/larp.exe"
  else EXE="$H/bin/vodka.exe"; fi
fi
[ -f "$H/drivers/mesa/lib/libvulkan_radeon.so" ] && [ -f "$H/drivers/vkd3d/d3d12core.dll" ] && [ -f "$EXE" ] && [ -d "$H/bin/shader-replace" ] ||
  { echo "Not built yet: ./setup.sh (or valhalla/build.sh drivers, then valhalla/build.sh)"; exit 1; }
if pgrep -f '[v]odka\.exe run' >/dev/null || pgrep -f '[l]arp\.exe run' >/dev/null; then echo "The game is running already."; exit 1; fi

# Wine and the graphics driver. The patched RADV is used by this game only (VK_DRIVER_FILES).
export WINESERVER="$WINESERVER_BIN"
export WINEPREFIX="${PREFIX:-${WINEPREFIX:-$H/prefix}}" WINEDEBUG="${WINEDEBUG:--all}" WINEFSYNC=1 GLIBC_TUNABLES=glibc.pthread.rseq=0
export WINEDLLOVERRIDES='mmdevapi=b;d3d12,d3d12core,dxgi=n;d3dcompiler_47,dxil=n,b;winemenubuilder.exe=d'
mkdir -p "$H/data/cache" "$H/data/saves" "$H/data/mesa-cache" "$H/data/vkd3d-cache" "$H/logs"
# The driver description with the path this folder is at now (the folder may move).
printf '{\n    "ICD": {\n        "api_version": "1.4.363",\n        "library_arch": "64",\n        "library_path": "%s"\n    },\n    "file_format_version": "1.0.1"\n}\n' \
  "$H/drivers/mesa/lib/libvulkan_radeon.so" > "$H/data/radeon_icd.json"
export VK_DRIVER_FILES="$H/data/radeon_icd.json"
export MESA_SHADER_CACHE_DIR="$H/data/mesa-cache" VKD3D_SHADER_CACHE_PATH="$H/data/vkd3d-cache"
export RADV_PERFTEST="${RADV_PERFTEST-}" DISABLE_LSFGVK=1

# A new prefix the first time; pads through SDL (DualSense/DualShock read as a mapped pad, not raw HID).
if [ ! -f "$WINEPREFIX/system.reg" ]; then
  echo "Making a Wine prefix (once, about a minute) ..."
  mkdir -p "$WINEPREFIX"
  WINEDLLOVERRIDES='mscoree,mshtml=d;winemenubuilder.exe=d' "$WINE_BIN" wineboot -u >/dev/null 2>&1
  "$WINE_BIN" reg add 'HKLM\System\CurrentControlSet\Services\winebus' /v DisableHidraw /t REG_DWORD /d 1 /f >/dev/null 2>&1
  "$WINESERVER_BIN" -w
fi
# vkd3d-proton and DXVK's dxgi in the prefix, Microsoft's shader compiler beside the program.
S="$WINEPREFIX/drive_c/windows/system32"
mkdir -p "$S"
for f in d3d12.dll d3d12core.dll; do
  src="$H/drivers/vkd3d/$f"
  [ -f "$src" ] && { cmp -s "$src" "$S/$f" || cp "$src" "$S/$f"; }
done
for f in dxgi.dll d3dcompiler_47.dll dxil.dll; do
  [ -f "$H/dlls/$f" ] || { echo "$H/dlls/$f is missing (run ./setup.sh dlls)"; exit 1; }
done
cmp -s "$H/dlls/dxgi.dll" "$S/dxgi.dll" || cp "$H/dlls/dxgi.dll" "$S/dxgi.dll"
cmp -s "$H/dlls/d3dcompiler_47.dll" "$S/d3dcompiler_47.dll" || cp "$H/dlls/d3dcompiler_47.dll" "$S/d3dcompiler_47.dll"
cmp -s "$H/dlls/dxil.dll" "$H/bin/dxil.dll" || cp "$H/dlls/dxil.dll" "$H/bin/dxil.dll"

# Strix defaults and the target runtime's paths.
export LARP_GAME_DIR="$(win "$GAME")" LARP_CACHE_DIR="$(win "$H/data/cache")"
export LARP_DATA_DIR="$(win "${SAVES:-$H/data/saves}")" LARP_DXIL="$(win "$H/dlls/dxil.dll")"
export LARP_SHADER_REPLACE="$(win "$H/bin/shader-replace")"
[ -f "$H/dlls/SDL3.dll" ] && export LARP_SDL_PATH="$(win "$H/dlls")"
export LARP_RESOLUTION="${XOUT:-${LARP_RESOLUTION:-2560x1440}}"
export LARP_FRAME_RATE="${LARP_FRAME_RATE:-60}"
export LARP_DISPLAY_MODE="${LARP_DISPLAY_MODE:-borderless}"
if [ -z "${LARP_RT:-}" ]; then
  if [ "${RT:-0}" = 1 ]; then export LARP_RT=hardware; else export LARP_RT=off; fi
fi
if [ -z "${LARP_UPSCALER:-}" ]; then
  if [ "${FSR:-1}" = 1 ]; then export LARP_UPSCALER=fsr; else export LARP_UPSCALER=off; fi
fi
if [ "$LARP_UPSCALER" = fsr ]; then export LARP_UPSCALER_SCALE="${LARP_UPSCALER_SCALE:-0.6667}"; fi
if [ -z "${LARP_FRAME_GENERATION:-}" ]; then
  if [ "${FG:-0}" = 1 ]; then
    export LARP_FRAME_GENERATION=2x LARP_FRAME_GENERATOR="${LARP_FRAME_GENERATOR:-fsr}"
  else
    export LARP_FRAME_GENERATION=off
  fi
fi
if [ "${FG:-0}" = 1 ] && [ "$LARP_UPSCALER" = off ]; then echo "Frame generation needs FSR=1"; exit 1; fi

# Mouse and keyboard through target's bindings.ini; raw-input thread off under Wine by default.
if [ "${KBM_PC:-1}" = 1 ]; then
  export LARP_MNK_BINDINGS="${LARP_MNK_BINDINGS:-$(win "${SAVES:-$H/data/saves}/bindings.ini")}"
else
  export LARP_MNK=0
fi
if [ "${NATIVE_INPUT:-0}" = 1 ]; then
  export LARP_MOUSE_RAW_THREAD="${LARP_MOUSE_RAW_THREAD:-1}"
else
  export LARP_MOUSE_RAW_THREAD="${LARP_MOUSE_RAW_THREAD:-0}"
fi
ONE_PAD=${ONE_PAD:-1}
[ "${SKIP_INTRO:-0}" = 1 ] && export LARP_SKIP_INTRO="${LARP_SKIP_INTRO:-1}"
[ -n "${SKIP_BINK:-}" ] && export LARP_SKIP_BINK="${LARP_SKIP_BINK:-$SKIP_BINK}"
[ -n "${INPUT_SCRIPT:-}" ] && export LARP_INPUT_SCRIPT="${LARP_INPUT_SCRIPT:-$INPUT_SCRIPT}"

if [ "$LARP_UPSCALER" != off ]; then
  # FidelityFX SDK 2.4 runtime (loader/upscaler/framegen) and AMD's FSR 4 driver DLLs from Proton.
  [ -f "$H/dlls/fsr/amd_fidelityfx_loader_dx12.dll" ] && [ -f "$H/dlls/fsr/amd_fidelityfx_upscaler_dx12.dll" ] &&
    [ -f "$H/dlls/fsr/amd_fidelityfx_framegeneration_dx12.dll" ] ||
    { echo "FSR needs $H/dlls/fsr/ (run ./setup.sh dlls); start with FSR=0 to skip"; exit 1; }
  if [ -f "$H/dlls/fsr4/amdxc64.dll" ] && [ -f "$H/dlls/fsr4/amdxcffx64.dll" ]; then
    for f in amdxc64.dll amdxcffx64.dll; do cmp -s "$H/dlls/fsr4/$f" "$S/$f" || cp "$H/dlls/fsr4/$f" "$S/$f"; done
  else
    echo "note: $H/dlls/fsr4/ is missing; FSR falls back to the SDK's own provider (run ./setup.sh fsr4 for FSR 4)" >&2
  fi
  export LARP_FSR_PATH="$(win "$H/dlls/fsr")"
fi
# CAPTURE=1: every power-of-two frame is saved with the list of its draws, for picture faults
if [ "${CAPTURE:-0}" = 1 ]; then mkdir -p "$H/data/captures"; export LARP_CAPTURE="$(win "$H/data/captures")"; fi

# shaders: translate the title's shaders ahead; same target command warms pipelines too.
if [ "${1:-}" = shaders ] || [ "${1:-}" = warm ]; then
  cd "$H/bin"
  args=(prepare-shaders "$(win "$GAME")" --pipelines)
else
  args=(run "$(win "$GAME/$GAME_EXE")" --execute --console "${CONSOLE:-series-x}")
fi

# Memory cap: leave KEEP_FREE MiB to the rest of the system (shared by GPU and CPU).
avail=$(awk '/MemAvailable/{print int($2/1024)}' /proc/meminfo)
kept=$(sudo -n cat /sys/kernel/debug/ttm/page_pool 2>/dev/null | awk '/^total/{for(i=1;i<NF;i++) if($(i+1)=="of"){print int($i/256); exit}}')
avail=$((avail+${kept:-0}))
cap=$((avail-${KEEP_FREE:-8192}))
if (( cap < 2048 )); then cap=2048; fi
prefix=()
if [ "${NO_CAP:-0}" != 1 ] && command -v systemd-run >/dev/null 2>&1; then
  prefix=(systemd-run --user --scope --collect -q -p "MemoryMax=${cap}M" -p MemorySwapMax=2G --)
fi
if command -v unshare >/dev/null 2>&1; then
  inner=(unshare -rnm --propagation private "$REPO/valhalla/play-wine.sh")
else
  inner=("$REPO/valhalla/play-wine.sh")
fi
launcher=("${prefix[@]}" "${inner[@]}")

LOG="${LOG:-$H/logs/play.log}"
cd "$H/bin"
if [ -n "${SECS:-}" ]; then
  timeout "$SECS" "${launcher[@]}" "$EXE" "${args[@]}" 2>&1 | sed -u 's/\x1b\[[0-9;]*m//g' > "$LOG"
else
  "${launcher[@]}" "$EXE" "${args[@]}" 2>&1 | sed -u 's/\x1b\[[0-9;]*m//g' > "$LOG"
fi
rc=${PIPESTATUS[0]}
# Nothing of the game is left running.
sleep 2; pkill -f '[v]odka\.exe run' 2>/dev/null; pkill -f '[l]arp\.exe run' 2>/dev/null; "$WINESERVER_BIN" -k 2>/dev/null; sleep 2
pkill -9 -f '[v]odka\.exe run' 2>/dev/null; pkill -9 -f '[l]arp\.exe run' 2>/dev/null
echo "exit $rc" >> "$LOG"
exit $rc
