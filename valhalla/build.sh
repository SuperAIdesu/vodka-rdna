#!/bin/bash
# Builds the larp/vodka-rdna stack into LARP_HOME (default: vodka-rdna-home beside this repository).
#   valhalla/build.sh drivers    the patched RADV (Mesa 26.3.1) and vkd3d-proton (71cae091) from patches/
#                                (needs git, meson, ninja, python-mako, glslang, mingw-w64; a few minutes)
#   valhalla/build.sh            larp's diag profile (diagnostics) -> $LARP_HOME/bin/vodka.exe
#   valhalla/build.sh release    release profile -> $LARP_HOME/bin/vodka.exe
# The target package is `larp`; its [[bin]] name in apps/larp/Cargo.toml is `vodka`,
# so the built executable is vodka.exe (setup.sh/run.sh also accept larp.exe if renamed).
# The Windows build uses the Windows SDK from `setup.sh sdk` when present, else cargo-xwin.
# Build output goes under LARP_HOME, not into the source tree.
set -euo pipefail
REPO="$(cd "$(dirname "$(readlink -f "$0")")/.." && pwd)"
source "$REPO/env.sh"
H="$home"
D="$home/deps"
case "$(readlink -m "$H")/" in "$(readlink -m "$REPO")"/*) echo "LARP_HOME must be outside the source tree"; exit 1;; esac
mkdir -p "$H/bin" "$H/drivers/vkd3d" "$H/build"
H="$(cd "$H" && pwd)"

if [ "${1:-diag}" = drivers ]; then
  mkdir -p "$D"
  [ -d "$D/venv/bin" ] && export PATH="$D/venv/bin:$PATH"
  src() { # name url ref: a shallow checkout with patches/<name>.patch applied, and patches/<name>.<submodule>.patch
           # to a submodule (e.g. vkd3d.dxil-spirv.patch). When the patches change, they are applied again.
    local d="$D/$1" p="$REPO/patches/$1.patch" subs=() sub
    for sub in "$REPO/patches/$1".*.patch; do [ -f "$sub" ] && subs+=("$sub"); done
    local stamp="$3 $(cat "$p" ${subs[@]+"${subs[@]}"} | sha256sum)"
    if [ ! -d "$d/.git" ]; then mkdir -p "$d"; git init -q "$d"; git -C "$d" remote add origin "$2"; fi
    [ "$(cat "$d/.git/valhalla-stamp" 2>/dev/null)" = "$stamp" ] && return
    echo "$1 $3: applying the patches"
    git -C "$d" fetch -q --depth 1 origin "$3"
    git -C "$d" submodule -q foreach --recursive 'git reset -q --hard || true'
    git -C "$d" reset -q --hard; git -C "$d" checkout -q --detach FETCH_HEAD
    git -C "$d" submodule update -q --init --recursive --depth 1
    git -C "$d" apply --index "$p"
    for sub in ${subs[@]+"${subs[@]}"}; do
      local name="${sub##*/}"; name="${name#*.}"; name="${name%.patch}"
      local path; path=$(git -C "$d" submodule -q foreach --recursive 'echo "$displaypath"' | awk -F/ -v n="$name" '$NF == n && !f {print; f = 1}')
      [ -n "$path" ] || { echo "submodule $name for $sub not found"; exit 1; }
      git -C "$d/$path" apply --index "$sub"
    done
    echo "$stamp" > "$d/.git/valhalla-stamp"
  }
  src mesa https://gitlab.freedesktop.org/mesa/mesa.git mesa-26.3.1
  [ -f "$D/mesa/build/build.ninja" ] || meson setup "$D/mesa/build" "$D/mesa" --prefix "$H/drivers/mesa" --buildtype release -Db_ndebug=true \
      -Dvulkan-drivers=amd -Dgallium-drivers= -Dplatforms=x11,wayland -Dllvm=disabled \
      -Dgles1=disabled -Dgles2=disabled -Dopengl=false -Dgbm=disabled -Dglx=disabled -Degl=disabled \
      -Dvideo-codecs= -Dvulkan-layers= -Dtools=
  nice -n 10 meson install -C "$D/mesa/build"
  src vkd3d https://github.com/HansKristian-Work/vkd3d-proton 71cae091b06571e51446cf2a937f0b04c237c04d
  [ -f "$D/vkd3d/build/build.ninja" ] || meson setup "$D/vkd3d/build" "$D/vkd3d" --cross-file "$D/vkd3d/build-win64.txt" \
      --buildtype release -Denable_tests=false -Denable_extras=false
  nice -n 10 meson compile -C "$D/vkd3d/build"
  x86_64-w64-mingw32-strip -o "$H/drivers/vkd3d/d3d12.dll" "$D/vkd3d/build/libs/d3d12/d3d12.dll"
  x86_64-w64-mingw32-strip -o "$H/drivers/vkd3d/d3d12core.dll" "$D/vkd3d/build/libs/d3d12core/d3d12core.dll"
  echo "drivers built in $H/drivers"
  exit
fi

cd "$REPO"
profile="${1:-diag}"
if [ "$profile" = release ]; then
  profile_args=(--release)
  out_profile=release
elif [ "$profile" = diag ]; then
  profile_args=(--profile diag --features diagnostics)
  out_profile=diag
else
  echo "usage: valhalla/build.sh [drivers|diag|release]"; exit 1
fi
export DXC="${DXC:-$D/bin/dxc}"
[ -x "$DXC" ] || unset DXC

run_cargo() {
  local ram; ram=$(awk '/MemAvailable/{print int($2/1024)}' /proc/meminfo)
  local cmd=(nice -n 12 timeout -k 8s "${BUILD_TIMEOUT:-1800}s" cargo "$@" --locked -j "${JOBS:-$(nproc)}" -p larp)
  if command -v systemd-run >/dev/null 2>&1; then
    systemd-run --user --scope --collect -q \
      -p "MemoryHigh=${MEM_HIGH:-$((ram*2/5))}M" -p "MemoryMax=${MEM_MAX:-$((ram*9/20))}M" -p MemorySwapMax=4G -- \
      "${cmd[@]}"
  else
    "${cmd[@]}"
  fi
}

if [ -d "$D/msvc/VC" ]; then
  # The SDK splatted by setup.sh: cross-compile with clang-cl + lld-link.
  sdk=$D/msvc
  if [[ "$sdk" == *[[:space:]]* ]]; then
    link="${XDG_CACHE_HOME:-$HOME/.cache}/larp-msvc-$(printf %s "$sdk" | sha1sum | cut -c1-8)"
    [[ "$link" == *[[:space:]]* ]] && { echo "path to sdk contains spaces and no space-free alias is possible: $sdk"; exit 1; }
    mkdir -p "$(dirname "$link")"
    ln -sfn "$sdk" "$link"
    sdk=$link
  fi
  export CARGO_BUILD_TARGET=x86_64-pc-windows-msvc
  export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$H/build/target}"
  export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER=lld-link
  export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUNNER="${WINE_BIN:-wine}"
  export WINESERVER="${WINESERVER:-${WINESERVER_BIN:-wineserver}}"
  export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="-C target-cpu=x86-64-v3 -Clink-arg=/winsysroot:$sdk"
  export CC_x86_64_pc_windows_msvc=clang-cl CXX_x86_64_pc_windows_msvc=clang-cl AR_x86_64_pc_windows_msvc=llvm-lib
  export CFLAGS_x86_64_pc_windows_msvc="--target=x86_64-pc-windows-msvc -Wno-unused-command-line-argument -fuse-ld=lld-link -winsysroot $sdk"
  export CXXFLAGS_x86_64_pc_windows_msvc="$CFLAGS_x86_64_pc_windows_msvc"
  run_cargo build "${profile_args[@]}"
  out="$CARGO_TARGET_DIR/x86_64-pc-windows-msvc/$out_profile/vodka.exe"
else
  export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$H/build/target}"
  command -v cargo-xwin >/dev/null 2>&1 || { echo "cargo-xwin is missing: run setup.sh sdk or cargo install cargo-xwin --locked"; exit 1; }
  run_cargo xwin build "${profile_args[@]}" --target x86_64-pc-windows-msvc
  out="$CARGO_TARGET_DIR/x86_64-pc-windows-msvc/$out_profile/vodka.exe"
fi
[ -f "$out" ] || { echo "expected build output missing: $out"; exit 1; }
cp "$out" "$H/bin/vodka.exe"
# build.rs compiles the replacement shaders into <repo>/target/shader-replace;
# keep a copy beside the executable, where LARP_SHADER_REPLACE points.
if [ -d "$REPO/target/shader-replace" ]; then
  mkdir -p "$H/bin/shader-replace"
  cp -a "$REPO/target/shader-replace/." "$H/bin/shader-replace/"
else
  echo "warning: $REPO/target/shader-replace was not produced; replacement shaders may be missing" >&2
fi
echo "$H/bin/vodka.exe built"
