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
  - mirrored raw/structured views (`LARP_UM_MIRROR_VIEWS`, default on;
    `0`/`off`/`false`/`no` disables)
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
- Placed-view copy twins (`LARP_PLACED_COPIED`, default on;
  `0`/`off`/`false`/`no` disables).
- Per-subresource GPU-written upload suppression (`LARP_KEEP_GPU_WRITTEN`,
  default on) wired through list/texevents.
- `texevents` direct-detile upload path (`LARP_TEXEVENTS_DIRECT`, default
  on; `0`/`off`/`false`/`no` disables): when eligible (single full-range
  upload over cached, committed unified title memory with no scattered lazy
  windows), detiles straight from title memory into upload memory/arenas,
  skipping the thread-local host staging copy; otherwise falls back to the
  existing staged read path. Validated on Strix with the gate on.
- Ported xmem `Pipes`/pipe-bank XOR/RB+ swizzle engine and `Texture::for_gpu`.
- DirectStorage staging accounting includes zlib+BCPack intermediate buffers;
  `PAGE_DESTINATION` physical-page requests implemented via unified page
  windows/bindings.
- View heap keeps target 1M portable default (`LARP_UNCAPPED_VIEWS=1` opts
  into 2M); not blindly changed.

### Launcher / Windows runtime pruning (Strix-only)
- Launcher now defaults to the Strix `High` preset; dedicated-memory/VRAM
  tier gating and hardware `maxPreset` locking were removed.
- Removed launcher UI/config support for DLSS/NGX/Streamline/Reflex, XeSS,
  MFG-Unlocker, Adrenalin version gating, NVIDIA shader profiles (`nvprofile`)
  and Windows PC Setup checks/prompts. The Setup page is now an explicit
  out-of-scope notice plus LarpCity save import.
- Removed the NVIDIA/Intel/MFG runtime packages from the launcher Runtimes
  manager and from `scripts/get-runtimes.ps1`; shaders, D3D12, FSR/FFX and
  SDL3 remain.
- `README.md` and `docs/strix-halo-setup.md` mark the Windows launcher, dGPU
  features and Windows packaging out of scope; the Linux/Wine workflow remains
  authoritative. Launcher locales were pruned of the removed vendor strings.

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

## Migration status

**Completed for the Strix Halo scope**, validated on hardware and committed on
`strix-halo` (`861a7a7`). The new migration gates are on by default; explicit
`0`/`off`/`false`/`no` values disable each one for A/B runs:

| gate | default | disable |
|---|---|---|
| `LARP_INPLACE_SHADOW` | on | `=0` |
| `LARP_TEXEVENTS_DIRECT` | on | `=0` |
| `LARP_BVH_IN_PLACE` / `VICTORY_BVH_IN_PLACE` | on | `=0` |
| `LARP_PLACED_COPIED` | on | `=0` |
| `LARP_UM_MIRROR_VIEWS` | on | `=0` |

All were enabled together in a clean Strix run with no crashes, device removal
or visible regressions.

### Deliberate scope boundaries / residual caveats
- **Software RT is not ported.** This base is hardware-RT-only or empty-TLAS
  (`LARP_RT=hardware|off`); the console `XboxBvhBuilder` pipelines are not
  built and listed traversals are always host-RayQuery substitutions. Xmem's
  `VICTORY_BVH_BUILDER=1` software-walk mode is intentionally out of scope for
  now.
- **In-place title-buffer/window shadows** (`shadow.rs`) are implemented and
  enabled by default, including placement/release/accounting/GPU-write landing.
  Long-session soak should still watch open-heap interactions with title
  `VirtualFree`/`VirtualProtect`, guarded-page write-watch coherence, and
  direct GPU-write visibility (`inplace::texture_writes` /
  `may_hold_texture` hooks remain no-ops in target).
- **Shader raw-address memory** has real in-place bookkeeping/packed-structure
  support in `memory.rs` (stretch placement, merged pages, packed headers,
  `whole`/`let_go`, deferred packed landing). Target still lacks xmem's
  buffer-shadow queries (`in_buffer`, `small_buffer_in`, `by_address`,
  `resend`, `keep_stores`), card-merge page machinery (`card::LIMIT` is forced
  to 0 locally), and shader `MEMORY_READ_ONLY` directory bit.
- **`texevents` direct-detile uploads** are enabled and validated for eligible
  single-range cached-UMA uploads; sparse/multi-run and non-cached-UMA
  uploads continue to use staged copies.
- **HW-RT structure budget/eviction** is implemented (`LARP_RT_BUDGET_MB`,
  `LARP_RT_EVICT_IDLE_FRAMES`, hold default 30) and the short hardware-RT
  run was clean; a long HW-RT soak is still recommended.
- **Windows launcher/dGPU stacks** are pruned in the launcher and scripts;
  vendor modules remaining in `larp-gpu` are gated/opt-in rather than deleted.
  Launcher compiles on Linux and Windows targets; full installer bundling was
  not run.

## Verification done
- `cargo xwin check --tests --workspace --target x86_64-pc-windows-msvc` with
  Linux `dxc`: passes.
- `cargo xwin build -p larp --bins` release: passes.
- `cargo test -p larp-formats -p larp-pe -p larp-pipeline`: 62 passed, 3 ignored benchmarks.
- Shell scripts `bash -n` and Python `py_compile`: clean.
- Strix validation runs (via `distrobox arch-dev`, Wine 11.23, patched
  RADV/vkd3d, 3440x1440 FSR Quality, ultrawide patches, SDL3 8Bitdo pad):
  - baseline/default-off gates: ~30-38 fps in-world, clean exit, no exceptions
    or device removal;
  - all new gates on: ~29-43 fps across scenes, clean exit, no gate failures;
  - hardware RT (`LARP_RT=hardware`): host RT tier 1.1, 2048 MB structure
    budget, ~25-32 fps in-world, clean exit, no exceptions or device removal.
  - Fixed lazy-page VEH handler registration/materialization exposed by the
    first hardware run.
- Launcher: frontend `npm run build` passed; Linux `cargo check` passed;
  Windows `cargo xwin check --target x86_64-pc-windows-msvc` passed.
