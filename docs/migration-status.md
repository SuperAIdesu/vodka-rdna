# Strix Halo migration status (from Valhalla-xmem)

Branch `strix-halo` in this tree is the new base. The migration has moved the
Strix Halo unified-memory path onto the newer vodka-rdna/larp tree.

## Landed

### Unified memory / RADV alias runtime
- Ported xmem `um`, `um::lazy`, `um::cpu_reservation`, `inplace`, and
  cached-UMA helpers into `larp-gpu`.
- Replaced the old larp-hle `xmem.dll` backend with the unified-memory page
  table/section model and unified `XMemAlloc`/physical page binding.
- Wired `XMemVirtualAlloc`/`VirtualFree`/`VirtualProtect` hooks and target
  watch/shadow notifications (`title_memory_allocated`, `freed`, `unmapping`,
  `kernel_writing`, GPU read-only tracking).
- Zero-copy/read paths wired where safe:
  - vertex/index `um::gpu_at`
  - texture direct/freshness/resident checks and lazy-aware reads
  - host cached reads / sparse read fallback
  - lazy page `want` on shadow refresh paths
  - opt-in mirrored raw/structured views (`LARP_UM_MIRROR_VIEWS`, default off)
- Page-map planner and `CopyPageMappingsBatchX` queue slot wired with the
  `um::lazy::any_wanted` drain fast path.

### Memory accounting / pressure
- `host::unified_budget()` and `Host::unified_memory()` alongside
  `Host::card_memory()` (DXGI local group).
- Heap sizing, pager auto-throttling, alias sharing and tight-budget checks
  key on host unified memory; admission/eviction and `vram_keep` key on the
  local card heap.
- Ported xmem `compilemem` + `memguard`:
  `LARP_COMPILE_MEMORY`, `LARP_MEMORY_FLOOR_MB`, `LARP_PRESSURE_TRIM`.
- Host-copy admission/idle eviction (`resource::room`, `let_go_idle`,
  `targets_room_kept`, `vram_plan`) and shadow idle pressures.
- Staging budgets remain unified-memory keyed.

### Queue / sync / shader / RT
- Single-DIRECT-queue default; true async compute/copy queue opt-in.
- Duplicate global UAV barrier coalescing (`LARP_BARRIER_DEDUP`).
- Wine-compatible typed atomics for RT helper counters.
- Strix `0x1586` glass-prepass handling; `amdxc64` workarounds off by default
  under Wine (explicit overrides preserved).
- RT structure budget/eviction (`LARP_RT_BUDGET_MB`, default 2048 MB on AMD,
  `LARP_RT_EVICT_IDLE_FRAMES`, `LARP_RT_HOLD_FRAMES` default 30) with masked
  missing-BLAS losses and diagnostics.
- `LARP_RT=off` binds the empty TLAS cleanly; no software-walk builder is
  ported (documented behavior).
- Pipeline cache temp-collision retry (128 attempts).

### Descriptor / texture / streaming
- Descriptor stand-in at record time (`LARP_STAND_EARLY`, default on).
- Placed-view copy twins (`LARP_PLACED_COPIED`, default off).
- Per-subresource GPU-written upload suppression (`LARP_KEEP_GPU_WRITTEN`,
  default on) wired through list/texevents.
- Ported xmem `Pipes`/pipe-bank XOR/RB+ swizzle engine and `Texture::for_gpu`.
- DirectStorage staging accounting includes zlib+BCPack intermediate buffers;
  `PAGE_DESTINATION` physical-page requests implemented via unified page
  windows/bindings.
- View heap keeps target 1M portable default (`LARP_UNCAPPED_VIEWS=1` opts
  into 2M); not blindly changed.

### Game / HLE / audio / PE / warm
- Audio phone-call fix: Opus/PCM conversion, resampler, XMA2 carry/resume,
  `ApuHeapGetState`/non-cached accounting, target async/sharded audio + libopus
  preserved.
- Save-slot guard fix (slot identity before pruning).
- Local `rpcrt4` UUID/GUID module and lifecycle constrained-change hooks.
- PE raw-section bounds and robust shared-ordinal/forwarder exports.
- Offline `warm` CLI with child-process timeout/crash isolation, resume lists,
  priority ordering and target manifest/blob integration.
- Shell/Python Linux/Strix setup stack, patches, Strix defaults and docs.

## Known remaining architectural caveats
- Full in-place title-buffer shadow placement (`um::place_for`) is not wired
  into `shadow.rs`; lazy pages/want and host-copy paths are wired instead.
- Shader raw-address memory still uses the existing copy/window model rather
  than full in-place memory structs (`memory.rs` shims are no-ops).
- `texevents` uploads still stage via host buffers (no direct-detile upload
  fast path yet).
- `LARP_RT=off` is empty-TLAS, not xmem's software-walk builder; long HW-RT
  sessions rely on the new budget/eviction path and should still be validated
  on hardware.
- Strix hardware/Wine end-to-end and long-session memory/visual validation is
  still owed.

## Verification done
- `cargo xwin check --tests --workspace --target x86_64-pc-windows-msvc` with
  Linux `dxc`: passes.
- `cargo xwin build -p larp --bins`: passes.
- `cargo test -p larp-formats -p larp-pe -p larp-pipeline`: 62 passed, 3 ignored benchmarks.
- Shell scripts `bash -n` and Python `py_compile`: clean.
