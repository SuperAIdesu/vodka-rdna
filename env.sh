# Shared Linux/Wine environment for the Strix Halo (RADV + vkd3d-proton) stack.
#
# Sourced by setup.sh, run.sh and the scripts under valhalla/. All built and
# derived state lives outside the source tree (the target has a .larp-root
# marker: the runtime refuses game-derived data inside the checkout).

root=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
home=${LARP_HOME:-${VALHALLA_HOME:-$(dirname "$root")/vodka-rdna-home}}
case "$(readlink -m "$home")/" in
  "$(readlink -m "$root")"/*)
    echo "LARP_HOME must be outside the source tree (got $home)" >&2
    exit 1
    ;;
esac
export LARP_HOME="$home"
deps=$home/deps

[ -f "$root/run.conf" ] && source "$root/run.conf"

state=${STATE_DIR:-$home/data}
export WINEPREFIX=${PREFIX:-${WINEPREFIX:-$home/prefix}}
export WINEDEBUG=${WINEDEBUG:--all}
export WINEFSYNC=${WINEFSYNC:-1}
export GLIBC_TUNABLES=${GLIBC_TUNABLES:-glibc.pthread.rseq=0}
export VK_DRIVER_FILES=$home/drivers/mesa/share/vulkan/icd.d/radeon_icd.x86_64.json
export MESA_SHADER_CACHE_DIR=${MESA_SHADER_CACHE_DIR:-$state/mesa-cache}
export VKD3D_SHADER_CACHE_PATH=${VKD3D_SHADER_CACHE_PATH:-$state/vkd3d-cache}
export LARP_CACHE_DIR=${LARP_CACHE_DIR:-$state/cache}
export LARP_DATA_DIR=${LARP_DATA_DIR:-$state/saves}

# Auto-detect Proton (matches the tested Proton-CachyOS / GE-Proton setup) unless
# USE_SYSTEM_WINE=1 is set. Users can also set PROTON=/path/to/proton in run.conf.
PROTON_DIR=""
if [ "${USE_SYSTEM_WINE:-0}" != 1 ]; then
  if [ -n "${PROTON:-}" ] && [ -x "$PROTON/files/bin/wine" ]; then
    PROTON_DIR="$PROTON"
  else
    for cand in \
      /usr/share/steam/compatibilitytools.d/proton-cachyos-slr \
      "$HOME/.local/share/Steam/compatibilitytools.d"/GE-Proton* \
      "$HOME/.local/share/Steam/steamapps/common/Proton - Experimental" \
      "$HOME/.local/share/Steam/steamapps/common"/Proton*; do
      if [ -x "$cand/files/bin/wine" ]; then
        PROTON_DIR="$cand"
        break
      fi
    done
  fi
fi

if [ -n "$PROTON_DIR" ]; then
  export PROTON_DIR
  export WINE_BIN="$PROTON_DIR/files/bin/wine"
  export WINESERVER_BIN="${PATCHED_WINESERVER:-$PROTON_DIR/files/bin/wineserver}"
  export WINE_LIB_DIR="$PROTON_DIR/files/lib/x86_64-linux-gnu"
  if [ -d "$WINE_LIB_DIR" ]; then
    export LD_LIBRARY_PATH="$WINE_LIB_DIR${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
  fi
else
  export WINE_BIN="$(command -v wine 2>/dev/null || echo wine)"
  export WINESERVER_BIN="${PATCHED_WINESERVER:-$(command -v wineserver 2>/dev/null || echo wineserver)}"
fi

win() { printf 'Z:%s' "${1//\//\\}"; }

# The dirty state of a dependency, submodules included (a patch file may be
# `patches/<name>.<submodule>.patch`, e.g. vkd3d.dxil-spirv.patch).
patched() {
  git -C "$1" diff --full-index --ignore-submodules=dirty HEAD
  git -C "$1" submodule -q foreach --recursive 'git diff --full-index --ignore-submodules=dirty HEAD'
}

# The submodule directory a `patches/<name>.<submodule>.patch` is for.
submodule_of() {
  local name=${2##*/}
  name=${name#*.}
  git -C "$1" submodule -q foreach --recursive 'echo "$displaypath"' | awk -F/ -v name="${name%.patch}" '$NF == name && !found { print; found = 1 }'
}
