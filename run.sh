#!/bin/bash
source "$(dirname "$(readlink -f "$0")")/env.sh"
mode=$1; shift
case "$mode" in
  shaders|warm|play) ;;
  *) echo "usage: run.sh shaders|warm|play [VAR=value...]"; exit 1;;
esac
GAME_EXE=${GAME_EXE:-game_scarlett_master.exe}
if [ ! -d "${GAME:-}" ] && [ ! -f "$root/run.conf" ] && [ -t 0 ]; then
  # First run: ask where the game dump is and keep the answer in run.conf.
  echo "No run.conf yet. Where is your game folder (the one with $GAME_EXE)?"
  while read -r -e -p "Game folder: " answer; do
    answer=${answer/#\~/$HOME}
    answer=${answer%/}
    if [ -f "$answer/$GAME_EXE" ]; then
      GAME=$(cd "$answer" && pwd)
      # Based on run.conf.default.txt: its settings come commented out, so
      # nothing changes until a line is uncommented.
      {
        echo "GAME=$GAME"
        echo
        sed -E 's/^([A-Za-z0-9_]+=)/#\1/' "$root/run.conf.default.txt" 2>/dev/null
      } > "$root/run.conf"
      echo "Saved to $root/run.conf"
      break
    fi
    echo "No $GAME_EXE in '$answer'. Try again (Ctrl+C to quit)."
  done || exit 1
fi
if [ ! -d "${GAME:-}" ]; then echo "no game: write GAME=/path/to/your/dump in $root/run.conf"; exit 1; fi
if [ -z "${EXE:-}" ]; then
  if [ -f "$home/bin/vodka.exe" ]; then
    exe="$home/bin/vodka.exe"
  elif [ -f "$home/bin/larp.exe" ]; then
    exe="$home/bin/larp.exe"
  else
    exe="$home/bin/vodka.exe"
  fi
else
  exe="$EXE"
fi
if [ ! -f "$exe" ] || [ ! -f "$VK_DRIVER_FILES" ] || [ ! -d "$home/bin/shader-replace" ]; then echo "not built yet: run $root/setup.sh"; exit 1; fi
for dev in /sys/bus/pci/devices/*; do
  if [ "$(cat "$dev/vendor")" = 0x1002 ] && [[ $(cat "$dev/class") = 0x03* ]]; then
    echo on | sudo -n tee "$dev/power/control" >/dev/null 2>&1
  fi
done
for k in $(env | grep -o '^LARP_[A-Z0-9_]*'); do [ "$k" = LARP_HOME ] || unset "$k"; done
mkdir -p "$state/cache" "$state/saves" "$state/mesa-cache" "$state/vkd3d-cache" "$home/logs"
export WINEDLLOVERRIDES='mmdevapi=b;d3d12,d3d12core,dxgi=n;d3dcompiler_47=n,b;winemenubuilder.exe=d'
if [ "${MUTE:-0}" = 1 ]; then source "$root/valhalla/mute.sh"; mute; fi
# Re-apply user overrides from run.conf, then explicit CLI VAR=value arguments on top.
if [ -f "$root/run.conf" ]; then
  set -a
  source "$root/run.conf"
  set +a
fi
for kv in "$@"; do case "$kv" in *=*) export "$kv";; esac; done

# Target runtime paths and Strix defaults.
export LARP_GAME_DIR=$(win "$GAME") LARP_CACHE_DIR=$(win "$state/cache") LARP_DATA_DIR=$(win "$state/saves")
export LARP_DXIL=$(win "$home/dlls/dxil.dll")
export LARP_SHADER_REPLACE=$(win "$home/bin/shader-replace")
[ -f "$home/dlls/SDL3.dll" ] && export LARP_SDL_PATH=$(win "$home/dlls")
export LARP_RESOLUTION="${LARP_RESOLUTION:-${XOUT:-2560x1440}}"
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
if [ "$LARP_UPSCALER" != off ] && [ -f "$home/dlls/fsr/amd_fidelityfx_loader_dx12.dll" ]; then
  export LARP_FSR_PATH=$(win "$home/dlls/fsr")
fi
if [ "${KBM_PC:-1}" = 1 ]; then
  export LARP_MNK_BINDINGS="${LARP_MNK_BINDINGS:-$(win "$state/saves/bindings.ini")}"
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
if [ "${CAPTURE:-0}" = 1 ]; then mkdir -p "$state/captures"; export LARP_CAPTURE=$(win "$state/captures"); fi
sys=$WINEPREFIX/drive_c/windows/system32
if [ -d "$home/dlls/fsr4" ] && [ -d "$sys" ]; then
  for f in amdxc64.dll amdxcffx64.dll; do
    [ -f "$home/dlls/fsr4/$f" ] && { cmp -s "$home/dlls/fsr4/$f" "$sys/$f" || cp "$home/dlls/fsr4/$f" "$sys/$f"; }
  done
fi
export DISABLE_LSFGVK=1
export RADV_PERFTEST="${RADV_PERFTEST-}"

avail=$(awk '/MemAvailable/{print int($2/1024)}' /proc/meminfo)
kept=$(sudo -n cat /sys/kernel/debug/ttm/page_pool 2>/dev/null | awk '/^total/{for(i=1;i<NF;i++) if($(i+1)=="of"){print int($i/256); exit}}')
avail=$((avail+${kept:-0}))
cap=$((avail-${KEEP_FREE:-8192}))
if (( cap < 2048 )); then
  if [ "$mode" != play ]; then echo "not enough free memory: $avail MiB available"; exit 1; fi
  cap=2048
fi
log=$home/logs/$mode-$(date +%Y%m%d-%H%M%S).log
ln -sfn "$log" "$home/logs/last.log"
exec > >(tee "$log") 2>&1
echo "Runtime: ${PROTON_DIR:-$WINE_BIN} | Binary: $exe"
case "$mode" in
  shaders|warm) args=(prepare-shaders "$(win "$GAME")" --pipelines);;
  play) args=(run "$(win "$GAME/$GAME_EXE")" --execute --console "${CONSOLE:-series-x}");;
esac
mkdir -p "$home/bin"
cd "$home/bin"
systemd-run --user --scope --collect -q --wait --unit "larp-$mode-$$" -p "MemoryMax=${cap}M" -p MemorySwapMax=2G -- \
  unshare -rnm --propagation private "$root/valhalla/play-wine.sh" "$exe" "${args[@]}"
exit $?
