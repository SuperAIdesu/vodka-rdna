# Strix Halo (APU) status and roadmap

Where the Strix Halo retarget stands, and what is left. This fork targets
the APU only — Ryzen AI Max+ 395 / Radeon 8060S, unified memory, Linux +
wine + vkd3d + RADV. The dGPU half of the runtime was deleted outright
(`e12cd5c`): the cached-UMA policy is unconditional, the device-local
("card") machinery is gone, and the driver accepts only the integrated
AMD GPU. Nothing here is kept working on discrete cards.

## The design in one paragraph

The console shares one memory between CPU and GPU; this layer reproduces
that on the APU. Title pools come from the RAM (GTT) memory type — cached
for the CPU, reached by the GPU through the alias ABI of the patched RADV
— with a budget of total host RAM − 8 GiB (`um::unified_budget`). Nothing
is copied back and forth: the zero-copy path runs throughout, and the
GPU addresses title memory where the title has it through 128 MiB in-place
mirrors.

## What works (measured)

The title runs end to end: world load, the prologue, in-world play, ray
tracing (software and hardware), frame generation, the in-game menu.

| configuration | result |
|---|---|
| cold caches, native 1080p | ~5 fps |
| warm caches, native 1080p | median 12 → 20 fps (rises per run) |
| warm caches, FSR 4 Quality (720p → 1080p) | **39–46 fps sustained** between hitches |
| warm caches, 2560x1440 + FSR 4 Quality, free roam | ~34.7 fps sustained (6-min unattended) |
| boat driving (the streaming scenario) | **~30–36 fps tail median, 10–34 hitches ≥100 ms** (was ~25 fps, ~1000 before `59ae23a`) |
| standard prologue | cutscene 39.8 mean fps, 4 gaps ≥100 ms in 120 s; in-world 31.7 mean, 16 gaps; 1 % low ~11.6 |
| hardware RT vs software walk (2026-12-04) | same picture (user-verified), smoother feel, every HW-RT loss counter 0 |
| open world free roam, RT off, 34 min (2026-12-03, post-mission save) | mean 22.9 fps presented, p5 17.1, worst 5-s window 12.7; 115 hitches, worst 242 ms; FG generating only 5–65 % of presents; clean exit, no amdgpu errors |
| scripted 3-min open-world runs ×3 (2026-12-04, the baseline recipe) | **pooled mean 24.8, p5 21.2, zero hitches ≥100 ms, worst gap 96 ms**; per-run means 26.0/25.0/23.4 tracking draws 4.2k/5.8k/7.7k |

The paired A/B of the December upstream sync (3 boat pairs,
pre-sync `e6a751d` vs post-sync): **no material fps regression**
(pairs 30.10/29.77 vs 28.56/28.77 — within the noise band; the
baselines themselves spread 20 % across runs), hitches slightly
better. A ≤4 % mean shift is beyond this sample size to call.

## How runs are measured (read this before trusting a number)

- **The graphical session is required.** No `DISPLAY`/`WAYLAND_DISPLAY`
  → the title dies to a deterministic breakpoint (0x80000003, its own
  display-dependent init) that looks exactly like a regression and is
  not one. Run from the desktop session.
- Unattended runs: `valhalla/play.sh` with `SECS=<s> KEYS=... 
  VICTORY_TITLE_WATCHDOG=off LOG=...` (watchdog off is standard — the
  title's stall watchdog otherwise trips during slow cold loading).
- Numbers come from the `stats: frame` line the diag build prints every
  5 s. Compare medians of the stabilized tail; the hitch profile is the
  count of ≥100 ms gaps and the worst gap.
- Run-to-run spread on the same scene is a few percent — **single runs
  cannot resolve differences smaller than that**; paired runs (alternate
  A/B, same session) are the minimum evidence for a claim.
- **The save has moved on** (2026-12-03: the mission that crashed twice
  is behind it; the save now sits in the open world, and each boot
  spawns the character somewhere else — the scene is not reproducible,
  only the input is). The boat recipe and the prologue numbers are
  historical. The canonical scenario is now a **scripted 3-minute
  open-world run** (several per session, averaged):

```sh
GAME_EXE=game_scarlett_master.exe XOUT=2560x1440 FSR=1 FG=1 SECS=180 \
  VICTORY_TITLE_WATCHDOG=off KEYS="10-11:Enter" \
  VICTORY_KEYS_WORLD="6-10:W,12-13:L,18-19:J,...(1-s L/J pans every 6 s to t=150)" \
  VICTORY_KEYS_WORLD_DRAWS=3500:8000 LOG=<log> valhalla/play.sh
```

   through `distrobox enter arch-dev --` (the host is immutable; wine
   lives in the container) and with `GAME_EXE` set (the dump's exe is
   `game_scarlett_master.exe`, not the script's `game.exe` default).
   One Enter at ~10 s enters the game; the save auto-continues to the
   world (~15 s). Leave the machine untouched: a desktop interaction
   steals focus and the title silently stops taking scripted keys (a
   run lost its pans that way). The baseline (2026-12-04, runs
   `baseline-openworld-3{a,b,c}`): pooled mean 24.8 fps presented,
   p5 21.2, zero hitches ≥100 ms, worst gap 96 ms; per-run means
   26.0/25.0/23.4 tracking draw counts 4.2k/5.8k/7.7k — the spawn
   variance shows up as draw count, so compare averages of several runs
   or normalize by draws. The 1 % low is sustained variance, not
   stalls. A/B: paired, same session.
- **The boat recipe** (historical; kept for the export trap and the
  key-schedule pattern): a save at open water, cutscenes skipped, then
  ~5.6 min of scripted driving. The key schedule must be *exported* —
  a plain shell variable does not reach the game (a session was spent
  discovering this):

```sh
python3 - <<'EOF' > /tmp/boat-keys.env
title = ["10:Enter"] + [f"{t}-{t+4}:Enter" for t in range(16, 281, 6)]
weave, turn = [], "A"
for t in range(5, 330, 12):
    weave.append(f"{t}-{min(t+12,330)}:{turn}"); turn = "D" if turn == "A" else "A"
cam, look = [], "J"
for t in range(7, 332, 12):
    cam.append(f"{t}-{min(t+12,332)}:{look}"); look = "L" if look == "J" else "J"
print("export KEYS=\"" + ",".join(title) + "\"")
print("export VICTORY_KEYS_WORLD=\"" + ",".join(["5-330:C"] + weave + cam) + "\"")
EOF
set -a; source /tmp/boat-keys.env; set +a
XOUT=2560x1440 FSR=1 SECS=600 VICTORY_TITLE_WATCHDOG=off \
  VICTORY_KEYS_WORLD_DRAWS=3500:4500 LOG=<log> valhalla/play.sh
```

  World-clock keys start when mean draws sit in the 3500:4500 window.
  The static schedule misses a menu prompt in ~1 of 6 boots (known);
  a manual Enter recovers it.
- **Cache-warm gotchas**: a translator bump (`TRANSLATOR_VERSION`)
  invalidates the shader AND pipeline caches — run
  `valhalla/play.sh shaders` then `valhalla/play.sh warm` after an
  update, or the first run spends ~20 min warming in-run (and dies
  inside `SECS`). `VICTORY_HW_RT=1` changes the translated RT shaders
  → its own one-time full re-warm on the first RT-on run.
- `VICTORY_HITCH_WATCH=1` unwinding crashed runs — stay off; use
  `VICTORY_HITCH_RIPS=1` (RIP-only) or the burst form
  `=<after>,<every>,<count>`. Also: `VICTORY_PROFILE=<from>,<to>,<ms>,<file>`
  (RIP sampling), `VICTORY_STACKS=<t,...>`, `VICTORY_DSTORAGE_LOG/TRACE`.

## Mechanisms found and fixed (the durable knowledge)

1. **Uncached title memory** (`9cbb714`): device-local pools spill by
   RADV to uncached write-combined GTT; the title read its whole memory
   uncached (IPC 0.014) and its watchdog crashed it. RAM-type pools.
2. **Per-page bitmap atomics** (`84d9bc5`): `um::mark` sets whole words.
3. **Syscall batching** (lazy path): runs of up to 256 pages per fault;
   one Win32 call per Wine region, not per page. Escape hatches:
   `VICTORY_MADE_AT_ONCE`, `VICTORY_FREE_RUNS`, `VICTORY_PROTECT_RUNS`.
4. **Cached-UMA policy** (`aecae23`, unconditional in `e12cd5c`): the
   old `um::touches_card` conflated "GPU-visible" with "uncached
   device-local", sending every APU range down discrete-VRAM paths
   (MOVNTDQA, forced copy+hash+detile). The ordinary cached copy beats
   MOVNTDQA at every size but 4 MiB. Direct-mirror shader addressing
   measured a tie and was reverted; the rtbench node-chase (1.83×) is
   the reason a full-mirror design may return.
5. **The driving-stall storm** (`59ae23a` + `11f4a4c`): map jobs'
   `apply()` re-marked the CARD bitmap for every place of the pool on
   every new view — 54 k places live, half a million maps a run, ~100 %
   redundant. A pool now remembers whether its marks already say what
   `card()` would assert. Boat hitches ≥100 ms: 993 → 34; tail median
   25 → 36.4 fps. The residual ~16 in-world gaps a run are title
   threads genuinely busy (burst census: 36–57 threads, 50 ms+ each).
6. **The layer's share of hitch time is small**: pipeline waits ~800 ms
   per 3-min run, none over 100 ms; hitches are the title's own frame
   production.
7. **Scan economics** (`VICTORY_SCAN_MEMO`, default off): re-inserts
   4252 → 0 a frame, view loops −2.2 ms, but the paired boat gain was
   +1.8 % — under the 2 % bar. The cross-list cache (~4–5 ms ceiling)
   is unbuilt; remeasure its ceiling first.
8. **The local heap is real** (2026-12-03, the mission crash): the APU
   port (`3ad77a1`) called DXGI's local group "a small fake pool" and
   keyed every pool heuristic on the unified RAM budget. A mission that
   streams past ~14 GB of filled host copies pinned the local group
   (its budget itself had grown 12.6 → 18.2 GB with demand) at 100 %
   while the unified view showed 32 GB of 55 GB — so admissions never
   closed (`no_room_passes=0`), the idle sweep let nothing go
   (`let_go=0` the whole run; under 80 % of unified its idle line is
   10 minutes), fps fell 20 → 1–2 with ~10 s stalls, amdgpu then
   refused even the compositor (`Not enough memory for command
   submission`, scanout `bind failed: -ENOSPC`, kwin graphics resets),
   and the device was removed (0x887A0005; log `play.log` 2026-12-04
   01:20–01:29Z, kernel journal the same minutes). The local figures
   are real: 203 MB in use at the first frame beside 12 GB of title
   pools in the shared group, and every DEFAULT-heap block after showed
   in them. `Host::card_memory()` (the local group) now feeds
   `resource::room` (the queue's admission), `resource::let_go_idle`
   (the sweep's plan) and `pool::room` (spare-block trim); staging
   budgets stay keyed to unified — they are RAM. The `stats: textures`
   line's `card_*` fields follow the local group, so a regressing run
   shows it pinning at its budget. Verified in the field the next day:
   the same mission ran four minutes further, the pool held at 7 GB of
   blocks with 260,967 idle copies let go and remade on demand, fps
   16–21 throughout — until the run died of the *next* unbounded
   consumer, the HW-RT BLAS leak (known issue 6 below), with the pool
   innocent.

## The Hydra gates (frame-stability switches)

| gate | default | what it switches |
|---|---|---|
| `VICTORY_RASTER_WAIT_MS` | 4 | raster PSO wait cap (0 = the old 500 ms) |
| `VICTORY_TEXSPK_PASS_MS` | 8 | per-frame cumulative texture-pass cap (0 = off) |
| `VICTORY_GPU_RO_SKIP` | off | skip GPU-write tracking on shader-read-only memory |
| `VICTORY_GPU_RO_CHECK` | off | verify that skip against today's tracking |
| `VICTORY_BCPACK_CACHE` | off | decoded-BCPack disk cache (`_MB` = 8192 cap) |
| `VICTORY_COMPILE_MEMORY` | on | compile admission control (`_FLOOR_MB` = 1024) |
| `VICTORY_PRESSURE_TRIM` | on | pressure-triggered idle releases + residency tightening |
| `VICTORY_BARRIER_DEDUP` | on | global-UAV-barrier coalescing (0 = off) |
| `VICTORY_SUBMIT_CORE` | off | pin `victory-submit` to a logical CPU (value = cpu) |
| `VICTORY_BUFFER_POOL` | on | per-list scratch suballocation (0 = committed buffers) |
| `VICTORY_ALLOCATOR_TRIM_S` | 30 | staggered allocator-trim period (0 = no trim) |

Defaults vs all-gates-off measured a tie on the stationary scene (the
gates stand on architecture); the raster cap observably cuts waits.
Still owed: `VICTORY_GPU_RO_CHECK` before `GPU_RO_SKIP` defaults on.

## The upstream syncs (2026-12-03/04)

The December update of Skrills68/Valhalla-xmem (merge `201fec2` of
lobomfz/VIctory main + ten xmem commits) was analyzed commit by commit
(per-commit verdicts in the gitignored `docs/upstream-2026-12/` notes
on disk) and taken in three passes — the sync itself, the leftovers,
and the feature waves — all hardware-verified the day after.

**In, and on by default**: the shader per-dword constant clamp (torn
faces), the BC7 32-index dictionary read (2.1M of 2.87M blocks were
wrong), the `(n,1,1)` mesh dispatch (black sand), the relocation
overflow skip, the indoor ambient bound (`VICTORY_AMBIENT_ALPHA`), the
descriptor stand-in flicker fix (`VICTORY_STAND_EARLY`), the confetti
chain (`VICTORY_KEEP_GPU_WRITTEN`), the stand-in remake (vkd3d
`0xc0000005` faults), warm refusals by name, async/bounded pipeline
cache writes, the 1M-view heap, Wine-safe stack walks, HID pads +
one-pad, shadow-card-cap leak, net-occupancy eviction, unwatched
rechecks, phone-photo copy-back, the measured HUD panel, the F1
in-game menu (`VICTORY_MENU`, `run.conf.default.txt`), the
`valhalla/build.sh` sha256 stamp, and the host-toolchain fixes.

**In, opt-in**: `VICTORY_PLACED_COPIED` (clothing prints),
`VICTORY_QUAD_GUARD`, `VICTORY_JOIN_BARRIERS`, `VICTORY_LATE_FENCE`,
`VICTORY_SKIP_BINK`/`VICTORY_SKIP_INTRO`, `VICTORY_PILLARBOX` (with
`VICTORY_FULLSCREEN`), `VICTORY_UI_PLANE` (4K interface plane; sites
byte-verified against this build), `VICTORY_NATIVE_GRAPHICS` (per
target-layout pipelines), `VICTORY_HW_RT` (hardware ray tracing; with
`VICTORY_BVH_BUILDER`), frame generation keeping the UI plane and
bars through generated frames.

**Rejected, deliberately**: the 16 GB-card paging, the pull system,
the residency/pager machinery (deleted in `e12cd5c`, meaningless on
64 GB UMA), and upstream's README overwrite. Do not re-import these
through future merges.

Verification (2026-12-04, the user's eyes, logs
`verify-{1-defaults,2-4-features,5a-hwrt-on,5b-hwrt-off}`): all five
rounds clean — including the maximal stack (3440x1440 ultrawide
fullscreen + pillarbox + 4K interface plane + native variants + FSR +
FG) and hardware RT (every loss counter 0, memory flat, same picture
as the software walk, smoother feel). Pixel-for-pixel capture parity
for HW-RT was not measured.

## Known issues (ranked)

1. **The residual stalls are the title's own work**: ~16 in-world gaps
   a run where dozens of title threads are genuinely busy — the 68 %
   CPU wall's share, and the honest floor of the 1 % low (~11.6).
2. Title's own code is ~68 % of in-world CPU (RIP profile) — the hard
   wall, same on every VIctory fork. Our layer ~20 %, wine/vkd3d ~6.5 %.
3. 195 shaders don't translate (converter limit; cosmetic) and black
   distant buildings — pre-existing fork issues. (Texture flickering
   and torn faces are fixed and verified.)
4. A rare title crash (~1 in 10 runs, `ntdll` heap class, no layers of
   ours on the stack).
5. The launcher-preset half of the cgroup unification is still open
   (usability and pressure safety, not fps — not in the ranked
   roadmap).
6. Small, ranked by risk: the `net` HLE wrappers for
   `WSAConnectByList`/`GetAddrInfoExA` forward through `host!` — an
   allowed call panics on a host lacking the export instead of an HLE
   fallback; the loader-probe skip is broader than it should be (a
   genuine fixture compile failure is also skipped); textures with
   >64 subresources keep whole-texture uploads, and a view placed
   after the last copy is not back-seeded by `VICTORY_PLACED_COPIED`;
   `views_die_with_their_resource` is skipped on Windows (rebuild it
   on a real resource — test bug, not code); the ~50
   `victory-shader` device tests need a full graphics session;
   `RAW_ALIGN=4` is right for UMA only — never carry it to non-UMA
   hosts; native-variant retention is unbounded per
   target-layout tuple (watch first-use hitches). **HW-RT has no BLAS
   budget or eviction, and it is now a confirmed crash, not a watch
   item** (2026-12-03, `VICTORY_HW_RT=1`, 17 min in): BLAS live grew
   9,936 → 14,548 (31,589 built, under half ever released), their
   memory 2.9 → 4.7 GB still climbing ~200 MB/min, until the local
   group pinned at 100 % and the device went exactly as in mechanism
   8 — with the texture pool innocent (bounded at 7 GB). The port left
   the NVIDIA PR #3706 budget/deferral/masking machinery out by design
   ("every request built in the frame and order the title asks for
   it"); an instance naming a BLAS with no host one is masked
   (`address 0, mask 0`) and counted as a loss, so a naive
   drop-idle-BLASes eviction would show missing RT geometry. Until the
   budget is built (roadmap C), long sessions need
   `VICTORY_HW_RT=0` — the software walk is the same picture (the
   2026-12-04 A/B) and HW-RT still owes pixel parity.

## Roadmap (re-ranked from the 34-min open-world run of 2026-12-03;
## numbers re-based on the scripted 3-min baseline of 2026-12-04)

The December survey of `gamingwithhomie/larp` — what applies to this APU,
what is already here, and what was rejected — is kept in
[larp-2026-12.md](larp-2026-12.md). Its performance candidates are the
sweep-without-settle tail fix, the FG swapchain buffer count, the
compact-hash view index, the hot-guard rest knob and the pipeline worker
count; the rest of the list is correctness or already present.

The arithmetic: 30 fps is 33 ms a frame; a real critical-path saving of
0.5/1/2 ms is worth ~+0.5/+1/+2 fps. Standing caution: aggregate CPU ms
are not frame-critical-path ms — the measured exchange rate is ~1.2 ms
of aggregate translation CPU ≈ +1 % mean fps (the scan memo: 2.2 ms →
+1.8 %). The open-world frame is CPU-bound: the worst windows are
7,894 draws with `gpu_wait` down at 0.6 ms; the GPU waits ~3 ms a frame
in all.

The baseline (scripted 3-min runs ×3, mean 24.8 fps presented, p5 21.2,
min 19.7) has **zero hitches ≥100 ms and no gap over 96 ms** — the
1 % low is sustained variance, not stalls, so the levers for lows are
the same as for mean. Per-run means 26.0/25.0/23.4 track draw counts
4.2k/5.8k/7.7k: the spawn variance is a draw-count effect, so compare
averages of several runs or normalize by draws.

Measured per frame: the title's own CPU ~395 ms user + 32 ms kernel
across threads (the 68 % wall, not ours; 34-min run); our translation
41–45k list calls in 85 ms aggregate over ten workers in that run, and
47–64k in 83–112 ms in the scripted runs, of which the scan is 26–35 ms
(view loops ~15, tail ~8.6, `table_readable` ~10). Dropped draws (226 a
frame) are the off-by-design BVH builder, pipeline waits 629 ms in 34
minutes — both non-issues, do not spend time there.

### A. Measured (2026-12-04; the section is closed — its answers below)

1. **The lane's work, split by job kind** (built: `queue/behind.rs`
   counts `busy_run_ms`, `busy_present_ms`, `busy_map_ms`,
   `busy_other_ms` beside `busy_ms` in the `stats: sender` line):
   busy 39.2 ms a frame = **map applies 17.8** + submissions 13.1 +
   presents 8.4 + other ~0. The **map applies — the title's page
   mapping work run under the host queue lock (`queue.rs`'s map
   method → `queue_drained`) — are the largest serial cost of the
   busiest thread**, a cost the old single counter never even named.
   Halving them is worth roughly +20 % of frame time.
2. **The per-frame log, in use** (`VICTORY_FRAME_LOG=<file>` +
   `valhalla/frametimes.py`): the scripted world's true numbers are
   mean 23.55 fps, **1 % low 12.53**, p99 13.48, median 41.9 ms,
   worst gap 97.6 ms, zero stalls ≥100 ms. The window p5 of 21.2 was
   hiding the lows: they are ~80 ms frames, not stalls — so the levers
   for lows are the same serial costs as for the mean. Every baseline
   and A/B run should set the log.
3. **Frame generation, closed — no lever**: FG already generates on
   **100 % of world presents** (3a/3b/3c: `generated_for` equals every
   present after the first upscale; the shown rate is ~2× the
   presented 23.5). The low percentages in the play session were the
   title's own menu/map/loading screens, which run no FSR dispatch
   and are never eligible; `upscales_overwritten` is 0 throughout,
   proving nothing was lost on our side. Left on the table, small:
   the per-menu-present `disable()`/`SWAPCHAIN_WAIT` churn, and a
   one-line `upscales_recorded` counter to make the split explicit.

### B. Build — mean fps and lows

1. **The map-apply path — DONE (2026-12-04, with instrumentation)**:
   the chain is `CopyPageMappingsBatchX` → gather → `xmem::plan_aliases`
   → `Job::Map` on the lane → `Host::queue_drained`'s vkd3d interop
   drain (`acquire_serialized`) → `bind::apply` → `um::lazy::bind`.
   Measured: `busy_map_ms` 17.8 ms a frame, of which the planned body
   (`VICTORY_DSTORAGE_LOG`'s `M` line) is only ~0.5 ms a job — the rest
   is the vkd3d **acquire-side drain wait**, 19.0 of 19.7 ms a frame;
   the unlock's empty submit + driver flush is only 0.1 ms, so RADV's
   per-submit flush was never the cost. Built: `queue/behind.rs`
   splits `busy_ms` by job kind; `Host::queue_drained` prints
   `map_drain_ms` / `map_empty_ms`; `um::lazy::any_wanted` answers
   whether a bind can be card-visible (wanted bits are sticky).
   **The lever: no vkd3d drain for a job with no card-visible bind** —
   hidden-first binds change nothing on the card, RADV's `keep` leaves
   unmaps alone, wanted pages are forever forced to drain, and
   `lazy::reveal`'s off-lane GPU PTE changes already accept that
   order precedent. On the scripted 3-min run, 55 % of map applies
   took the fast path: map cost 19.7 → 10.4 ms a frame, lane busy
   39.2 → 30.5; frames mean 23.55 → 23.70, **1 % low 12.53 → 13.42**,
   worst gap 97.6 → 86.7 ms. The deterministic win is lane headroom
   (~9 ms a frame back), not mean fps — see the standing caution
   about serial costs. Remaining (not worth a session alone):
   coalescing consecutive map jobs into one lane entry to divide the
   drain among bursts of card-visible remaps.
2. **The scan program** (fresh ceilings from the 34-min run; the
   scripted baseline confirms the regime, its walks at 26–35 ms a
   frame):
   - re-key `scanned` by content — **attempted and rejected**
     (2026-12-04/05, the B.2 pass). Canonical records embed the view
     registry index and a per-slot generation, and those change on
     a rebind too, so ~82 % of first-for-their-key misses are real
     content differences, not address-key misses. A per-list
     content-keyed secondary cache was built, then removed: it hit
     only the small class of generation-stable tables, while the
     pre-hash costs every once-able table extra reads. Worse, it is
     unsound by construction — skipping `table_readable`'s per-view
     refresh for another texture region the same records newly name
     is exactly the work that must run. Numbers with it on, same
     scripted 3-min run: scan 27.4 → 34.8 ms a frame, first-for-key
     16,838 → 17,272 (no gain). The pre-B.2 assumption that titles
     rebind *identical* descriptor bytes at new addresses was measured
     wrong — canonical generations are unique per allocation cycle.
   - The whole-table re-key could only ever cache the discovery pass,
     not the per-view application (list-local `table_readable`, which
     `ready` dedups per-record already — a global content→resolved-
     views cache would be smaller than it looks).
   - The repeat-`OMSetRenderTargets` Vec-allocation fast path
     (per-State scratch, keys/descs compared before building)
     **crashed the title's watchdog in boot**; dropped after a
     hardware A/B isolate (cache off → still crashed; after revert →
     clean 180 s). Do not re-land that optimization in this shape.
   - **Kept (the only piece left standing)**: the dead UAV `ready`
     insert is skipped (`draw.rs:2937`) — `ready` never answers for
     UAVs by design, so the insert was hashing and memory nobody
     reads. Measured: 5,526 → 0 dead UAV inserts per frame, on the
     same scripted run; no fps claim above the noise band.
   - Still unfounded (not attempted): generation-stamped preallocated
     tables for `scanned`/`ready` (2–4 ms), the per-view `VIEWS`
     RwLock snapshot (~100 k reads/frame), the cross-list content-
     validated cache (its ceiling would need a *semantically correct*
     content identity, which the previous item showed is not the
     descriptor bytes), the per-list memo (default off).
3. **Guard churn — there's no run to batch** (`watch.rs:2517`, tested
   2026-12-04): the guarded blocks the title's protection churn keeps
   are **never contiguous** — the measured build of contiguous runs
   from `g.protected`'s sorted set had ratio **131,073 blocks : 131,072
   calls** on the scripted run, i.e. exactly one `VirtualProtect` per
   block regardless of the helper. Nothing to gain by grouping; per-
   block `VirtualProtect` is already the floor. A memo of frequently
   kernel-written blocks is the only untested part of the idea, but it
   changes guard semantics (a guard is what tells us the title rewrote
   content), so it would need a measurement and a correctness case
   before being built — not this time either.
4. **The next levers (oracle-informed, falsify-before-building)**:
   - **Recording-wait instrumentation → scheduling: measured, no
     lever** (2026-12-04, `list::thin.rs` now prints them with the
     translation stats): first handover-to-start max **0.19 ms**,
     recording creation-to-close max **0.50 ms**,
     `Recording::wait` **~0 ms** on the scripted baseline. A late
     recording is not the limiter: workers keep up and consumers
     never stand for one. No urgency scheduler, no two-phase
     intra-list planning — there is no latency component tyranny here,
     only per-call aggregate CPU cost. If that changes somewhere else
     these same numbers tell you first.
   - **`VICTORY_FG_FENCE_WAIT`: ON by default now** (measured win,
     2026-12-04; `0` restores spinning at the same CPU cost). The
     proxy's fence spinning was about a core under Wine, and event
     waits turned it off: all-thread `user_ms` **427.8 → 386.4
     ms/frame (−9.7 %)** on the scripted baseline with FG coverage
     still 300/300 world presents, same smooth pacing, no crash on
     the repeat. FPS doesn't cheaply double from it — production is
     the wall — this is budget returned to the CPU-heavy paths, e.g.
     a shorter mean frame in expectation once other work gains.
   - **Presenter-tail split, only with backpressure kept**: 8.4 ms
     of presents a frame on the lane. Split record/execute_own /
     `swap_chain.Present` / accounting before moving anything;
     offload only the tail to a dedicated presenter with
     `FRAMES_MOST` tied to *actual presenter completion*, not
     hand-off. Expect more lows than mean.
   - **Generation-stamped open tables for `State::scanned`/`ready`**
     (storage only — nothing about contents changes), measured on
     `ready` alone first; `VIEWS` immutable entries after a
     lock/lookup/clone split (`descriptor.rs:594-638`), not a
     whole-registry snapshot.
   - **Not ranked**: native-packet ingestion (big, ABI-specific),
     pipeline removal/creation, more FG, GPU-side descriptor work
     (already does raw buffer SRVs), native variants. Factory-lever
     research only after real numbers point there.

### C. Demoted (do not spend a session here first)

- **L2 lazy-writeback A/B**: the GPU is not the constraint.
- **Submit-core pin**: one env var, expected ~0.
- `GPU_RO_CHECK` before `GPU_RO_SKIP` defaults on (unchanged, still
  owed); cache rescaling (`memory.rs` `MOST`, RT-correctness first) and
  `ram_idle_for`, only on observed pressure (unchanged).
- Native-variants A/B (`VICTORY_NATIVE_GRAPHICS`): owes a perf number
  and a first-use-hitch count (unchanged).
- **HW-RT pixel parity and the BLAS budget** (the PR #3706
  deferral/masking machinery — known issue 6): long sessions run
  `VICTORY_HW_RT=0` until it is built.

## Environment (arch-dev distrobox)

- Builds and cargo go through `distrobox enter arch-dev --` (the host
  has no clang-cl/wine). `valhalla/build.sh` sets `CARGO_TARGET_DIR`;
  a bare `cargo xwin build` writes `./target` — copying a stale exe
  from the other tree has bitten once.
- Check with `cargo xwin check -p victory-gpu --target
  x86_64-pc-windows-msvc --tests` (without `--target` it checks the
  Linux host and the `cfg(windows)` modules configure out — always
  fails). **`cargo fmt --all` is banned** (rustfmt drift rewrites
  untouched files).
- The Wine test suite runs: `CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUNNER=wine
  cargo xwin test -p victory-gpu -p victory-hle -p victory-loader
  --target x86_64-pc-windows-msvc --profile diag` — green except the
  ~50 shader device tests (need a graphics session).
- wine 11.23 + prefix in `VALHALLA_HOME`; `python-packaging` after
  `pacman -Syu`; `perf` stat works, `perf record` cannot attach from
  the rootless container.
- Game dump and DLLs in `valhalla-xmem-home` beside the repo;
  `game-dir.txt` points at the dump, `GAME_EXE=game_scarlett_master.exe`.
- Drivers: `valhalla/build.sh drivers` — the sha256 stamp re-applies
  changed patches (mesa, vkd3d, and per-submodule
  `patches/<name>.<submodule>.patch` like `vkd3d.dxil-spirv.patch`).
