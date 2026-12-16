# The title side — a brainstorm outside the roadmap

Every lever in [strix-halo.md](strix-halo.md) attacks our own ~20 % of
in-world CPU (the scan, the map applies, the lane). This file is about the
other ~68 %: the title's own ~395 ms user + 32 ms kernel per frame across
its threads — the "hard wall". Nothing below is built or committed; it is
the architecture candidates, what evidence already exists for each, and
the cheapest experiment that would falsify each one. The roadmap's rules
apply unchanged: paired A/B runs, the 3-minute scripted baseline, no
claim above the noise band without them.

## What the 68 % actually is (the evidence base)

From the surviving in-world profile (`valhalla-xmem-home/bin/storm-profile.txt`,
4 min, ~4.6k draws/frame, 39,560 sampler rounds) and the burst censuses
(`diag-4-cardmemo.log` and later):

- **It is the worker pool.** 50 unnamed title threads, all started at the
  same image RVA (`victory-image-b99f….dll+0x2215ea0`), own 64.7 % of
  CPU. Not a main thread, not a named subsystem. During residual stalls
  ~10–12 of them accrue real CPU while everything else waits.
- **The profile is flat.** 47,890 distinct title RVAs; the hottest one is
  1.44 % of title-code samples. No single hot function exists to patch.
- **The sampler cannot see compute.** ~77 % of worker-thread samples land
  on `ntdll` wait-syscall return stubs (chiefly `NtWaitForSingleObject`-class;
  the `NtWaitForDebugEvent` mapping in the raw notes is suspicious volume —
  treat as "wait-class", identity unverified), and `VICTORY_PROFILE`
  records one frame, not a stack (`crates/victory-loader/src/profile.rs:95`).
  So "which title subsystem" is **unknown** — there is no answer on disk.
- **Copies are visible.** One recurring burst thread (`t428`) lives in
  `ucrtbase` `memcpy`/`memset`-class code between title-code samples.
- **No symbols.** The title PDB is not on disk; `.pdata` (function
  boundaries) is present in the image and unparsed. The asset policy
  allows per-build offsets we name and byte signatures — so a
  hand-curated function map is legal, bulk disassembly is not.
- **Threads and sync are not HLE'd.** `CreateThread`, waits, sleeps, CS/SRW
  resolve to Wine's kernel32 (`crates/victory-hle/src/host.rs:11-40`); the
  layer observes thread start/end (`victory-loader/src/threads.rs:249-295`)
  but never pins, priorities beyond a process-wide class, or interposes a
  wait. No `SetThreadAffinityMask` exists in the tree.
- **No huge pages anywhere.** Host backing is 4 KiB throughout
  (`xmem.rs:229`); the title's `PAGES_2M` request is used for 2 MiB
  *alignment* and then stripped before the host call (`xmem.rs:315-345`).
- **`mwaitx` is patched to a busy spin.** When a `monitorx`/`mwaitx` pair
  faults, `wait_patch` rewrites it to `pause;nop;nop`
  (`console_insn.rs:40-42`) — a wait loop becomes a spin. Pass-7 saw
  near-empty CPU at cutscene waits, which fits native `mwaitx` (a Zen 5
  host has the instruction) *not* the patched spin; which regime we are
  in on Strix Halo is unresolved and cheap to check.

## Ground rules

1. **Falsify before building.** Each candidate names its cheapest kill-shot
   experiment. Most should die in a day, not a session.
2. **The exchange rate is real but weak**: ~1.2 ms aggregate CPU ≈ +1 %
   mean fps. Title-side wins must therefore be *large* (tens of ms) or hit
   the serial path (lows) to matter.
3. **Policy**: per-build offsets and byte signatures are allowed
   ([asset-policy.md](asset-policy.md)); game code and disassembly dumps
   are not. Anything below stays inside that line.

## Candidates, ranked

### 1. The title-side observatory (prerequisite, not optional)

**Built (2026-12-04, hardware run still owed).** `VICTORY_PROFILE` now
samples a conservative stack scan instead of the bare pointer: the
innermost frame plus up to eight words above `Rsp` that fall in loaded
images' code (`stacks::scan_of` — every read checked against the suspended
thread's own stack bounds; `VICTORY_PROFILE_SCAN=0` restores the old
pointer-only profile). Each image's executable sections and `.pdata`
function bounds are parsed from where it is mapped (`images.rs`), so
title-code frames are named `module+rva@fn0x<begin>` and the file ends with
the `fn` lines — the top function buckets, as innermost (`self`) and as
caller (`caller`). Thread lines now carry user and kernel time apart.

**First hardware A/B (2026-12-04, runs obs-1a/1b)**: the profiler at 5 ms
does not perturb — the profile-on run sat at 23.25 fps mean, 1 % low
12.84, worst gap 204 ms, 2 hitches ≥100 ms (the plain control 15.06/4.26
was the first-run-of-the-day warm-up casualty; the user's eyes: same
scene, the profiled run smooth as usual). Two operational traps found:
`timeout`'s clock starts at the *wine* launch while the profile's starts
at the exe's main (~2–3 s later), so `SECS` must exceed the profile's
`to` by ~10 s or the write is killed unwritten (obs-1b lost its whole
profile that way — no file, no message); and the first run of a session
is a warm-up run, never a baseline.

**The first `fn` table (obs-1c, 30–200 s in-world, 29,794 rounds, 50
title workers, 473 k samples)** — what the 68 % actually is:

- *The waits are blocked, not spinning.* 75 % of worker samples sit on
  `NtWaitForSingleObject` returns through `WaitForSingleObjectEx` — the
  job pool blocks properly. The adaptive spin→block half of candidate 2
  is dead as written; the live lever is wake latency (a job that wakes
  late delays the frame that consumes it), and the census of *what* is
  waited on.
- *The wait callers are two functions.* `fn0x4d9d9f0` owns 50 % of the
  workers' wait-callers, `fn0x43c4140` another 31 % — the wait
  governor's target list is exactly two title functions, not a sea.
- *The compute is flat at function granularity.* Of 95 k
  innermost-in-title samples the hottest function is 3.7 %, the second
  2.2 %, then a long tail of 200–900-sample functions — the
  non-starter below is now measured, not presumed. Class levers only.
- *Copies are small in steady state.* `ucrtbase` is 0.9 % of worker
  innermost samples (the burst-census copy thread was a stall-time
  phenomenon) — candidate 4 is demoted to a rider.
- 3.5 % of worker-innermost samples sit in `victory.exe` — the workers
  calling into our layer; 13.7 % of title-compute RVAs resolve to no
  `.pdata` function (ranges `.pdata` does not cover — a loose end, not
  a lever).

Analysis tooling: `VICTORY_PROFILE=30,200,5,Z:\…\run.prof.txt` with
`SECS=210`; the file's `fn` lines plus the `stack` lines answer any
follow-up question without another run.

Nothing on disk can say "the 68 % is the animation system" or "…streaming
decompress" — and every other candidate below needs that list to be aimed.
Build it into the existing sampler, not a new tool:

- **Stacks, not RIPs**: switch `VICTORY_PROFILE` sampling to the
  `frames_of_safe` unwinder already used by `VICTORY_STACKS`
  (`stacks.rs:258-262`). Two or three return frames turn "wait-stub
  return" into "title code that is waiting on *this*" and turn flat RIPs
  into caller-attributed trees.
- **`.pdata` bucketing**: parse the image's exception directory once,
  bucket RVAs into function ranges. Flatness may be "many functions" or
  "giant functions" — different conclusions for patching.
- **Per-thread user vs kernel split** (`cpu_of` sums both today,
  `stacks.rs:139-158`): separates compute threads from syscall-storm
  threads.
- **A syscall census for the worker pool** (via `VICTORY_TIMELINE`'s
  import swap, run once diagnostically): how many
  `NtWaitForSingleObject`/`NtDelayExecution`/`VirtualProtect` per second
  per worker, and at what call sites.

Deliverable: a top-20 "function-bucket × thread-class" table per scripted
run, normalized by draws. Cost: small, all seams exist. Perf claim: none —
it is the targeting scope for everything else.

### 2. A wait governor for the title's job system (the big new architecture)

**Falsified as an fps lever (2026-12-04, the obs-2a timeline census:
117,527 waits and 49,051 wake links in a 4.2 s in-world window, zero
events lost).** The workers' waits already block
(`WaitForSingleObjectEx` → `NtWaitForSingleObject`, 75 % of samples) and
the wakes are fast — **median 11 µs, p99 754 µs**. The two big wait
callers from the observatory dissolve on contact: `fn0x4d9d9f0`'s waits
never complete inside a 4 s window (multi-second parks — the surplus of
the 50-worker pool idling correctly, free, not a problem), and
`fn0x43c4140` is five threads polling five objects on ~30 ms timeouts
(small, cosmetic). A spin governor, an adaptive policy, a wake-herd fix:
all dead — there is nothing to govern.

**What the census found instead — and it is ours**: the eight slowest
wakes in the window (≥5 ms: 15 total) are one *batch*: a title worker
signalling a submit burst wakes the whole `victory-list-*` translation
pool **~25–27 ms late**, about once per four seconds. The first guess —
scheduler starvation, the translators running at
`THREAD_PRIORITY_BELOW_NORMAL` (`list/thin.rs`) — is **falsified**: at
priority 0 the fps was a wash (two A/B pairs, opposite signs, means
23.36 vs 23.23, 1 % low 13.18 vs 12.69), and at `+1` (ABOVE_NORMAL,
obs-2b) the ~25 ms batches still occur, unchanged. The batch is real,
reproducible, and priority-independent; its mechanism is unknown (the
wake wrapper records *before* the syscall, so the delay sits somewhere
between the waker's call, the futex/wineserver delivery, and the
waiters' return path — wine's `WaitOnAddress` re-check loop and the
READY mutex the woken translators must re-take are the unexamined
suspects), and its cost to frames, if any, is unproven. The
`VICTORY_LIST_PRIORITY` env gate stays (harmless, and the way to test
any future idea); the default remains `-1` as it always was.

The original design (a production HLE of the Win32 sync family behind
the `timeline/hooks.rs` import seam, with an adaptive spin→block policy
and wake targeting) is dead with the census above — the title's waits
already block and already wake fast. One residual from it: the
`mwaitx` regime of *cutscenes* (pass-7's wait storms) was never
re-measured on Strix Halo; the in-world regime needs nothing there.

### 3. Worker-pool topology shaping

50 workers on a 16-core, no-SMT APU, all spawned from one RVA. The title
was built for Scarlett (8c/16t, its job sizes tuned for that shape).

- **Lie about the topology** (HLE the processor-count queries the title
  makes at boot): report 8 cores / 16 threads and see whether the pool
  sizes itself down to ~16-32 workers with better cache behavior and less
  scheduler thrash — or whether we simply lose parallelism. Pure A/B, one
  env-gated HLE change, no risk to correctness beyond the title's own
  assumptions.
- **Affinity classes** (needs the `CreateThread` seam from 2): keep the
  render-critical title thread and `victory-submit`/`victory-list-*` off
  shared cores; park streaming/mapping work away from the worker pool's
  cores. `VICTORY_SUBMIT_CORE` measured ~0 as a single pin — this is the
  same idea with a full map instead of one knob, and it is only worth
  building after the observatory says which threads contend.

### 4. Copy-path import detours (cheap, bounded)

**Demoted (obs-1c)**: `ucrtbase` is 0.9 % of steady-state worker samples —
the burst-census copy thread was a stall-time phenomenon, not a steady
cost. Keep as a rider only; do not spend a session.

`t428`-class threads live in `ucrtbase` copy loops. The import resolver
already rebinds title imports; bind the title's `memcpy`/`memmove`/
`memset` (and `__C_memcp`y-style private variants found by signature) to
our own AVX-512/ERMS-tuned routines compiled for Zen 5. The title's CRT
was built for 2020 console toolchains; a host-tuned copy can win on the
large streaming copies that dominate its samples.

Falsification first: log the *sizes* of title copy calls for one run
(wrap `ucrtbase` exports once, diagnostically). If the distribution is
millions of 64-byte copies, the detour dies (call overhead dominates); if
it is thousands of multi-MiB copies, it is real. Expected shape: a few ms
aggregate — worth it only as a rider on another session.

### 5. Huge-page backing for the stable bulk (TLB + kernel-time attack)

**The kill-shot passed (2026-12-04, the thp-chase bench on this host):**
a 64-byte node chase, 12 threads (the busy pool's size), 90 %-near /
10 %-random jumps (a tree walk's shape), plain anonymous memory vs
`MADV_HUGEPAGE`, THP engagement verified per run through
`/proc/self/smaps` (note: `/proc/self/status` lost its `AnonHugePages`
line on this kernel — smaps is the truth):

| working set | 4 KiB ns/node | THP ns/node | gain |
|---|---|---|---|
| 4 GiB | 22.6 | 20.9 | 7.7 % |
| 8 GiB | 24.9 | 20.4 | 18.2 % |
| **16 GiB** | **27.6** | **20.9** | **24.4 %** |
| 32 GiB | 29.5 | 22.9 | 22.2 % |

Well above the 15 % bar — on a pure walk. The title's real mix dilutes
it (the chase bounds the best case), so the in-game A/B is still the
judge. **But a host gate stands in the build's way**: the host's THP
mode is `madvise` (anonymous memory can be THP'd without root — the
bench proves it), while `shmem_enabled` is `never`, and the title's main
mass is the **pagefile-backed sections** the alias/mirror ABI is built
on (shmem/memfd under Wine — those mappings cannot take THP at all
while `shmem_enabled=never`). The pools cannot be re-based on private
memory: multiple views of the same physical pages is exactly what
sections are for. So the build needs, first:
`echo advise | sudo tee /sys/kernel/mm/transparent_hugepage/shmem_enabled`
(per boot, or a boot unit — set 2026-12-04), then the seam: **built
(2026-12-04, `VICTORY_THP=1`, default off)** — `um::map` calls
`huge_pages(at, len)` (`um.rs`) after every pool view the alias ABI
maps: a raw `madvise(MADV_HUGEPAGE)` syscall from inside Wine's
process (the host kernel is the process's own; the instruction is ours
to use, as the chase bench proved). Small binds stay 4 KiB whatever
the flag: only 2 MiB-aligned parts of 2 MiB or more can hold a huge
page — exactly the stable bulk. Write-watch regions
(`MEM_WRITE_WATCH`) are untouched on purpose: `GetWriteWatch`
granularity. The open question the first hardware run answers from
`/proc/<pid>/smaps`: whether the alias-mapped VMAs accept shmem THP at
all (they are the driver's mappings; `AnonHugePages` vs
`ShmemHugePages` says which kind took).

**Round 0, the census (obs-5b, 2026-12-04)** — three corrections and a
narrowed question. (1) Every earlier `/proc` reading was taken from
the *wrong process*: `pgrep | head -1` matches the `timeout` wrapper,
whose smaps is trivial — all prior "zero THP" conclusions are retracted;
the correct pid is the largest-RSS match. (2) The pools are **not**
64 KiB-fragmented: the alias space (`0x20…`) holds large VMAs — 414,
96, 70, 69, 66 … MiB, mostly 2 MiB-aligned starts, 64 KiB-granular
lengths. The fragmentation theory is dead; the granularity is fine.
(3) The layer-side seam cannot work at all: **Wine intercepts the raw
`syscall` instruction from PE code** — the madvise returned
`0xC0000002`, a Windows STATUS code (obs-5c; the chase bench could
syscall because it is a native Linux binary). The only place the
advice can be given is inside the patched Mesa, right after the alias
`mmap` (`patches/mesa.patch`, native code, the VMA's creator).

**The Mesa-side madvise is written, debugged to the end, and the road
is closed (2026-12-04, obs-5d..8a).** The final form (`um->thp`, set
beside the audit flag's own `getenv` in `radv_amdgpu_um_acquire`,
madvise after the alias mmap, gated by `VICTORY_THP`) is saved at
`/tmp/opencode/mesa.patch.umthp`. The full debug arc:

- **The startup deadlock is a pre-existing, layout-fragile race, not
  the THP code**: any change to that translation unit's layout — down
  to a single emitted `nop` — deadlocks device creation (pristine
  5/5+, perturbed 7/7, deterministic per binary). The hung state: the
  PE main thread blocked reading a 16-byte wait-alert record from its
  in-process pipe (wine's alert protocol, the writer on the
  wineserver side), all other threads in futex/condvar waits, zero
  CPU. Dodged by `LD_BIND_NOW=1` (the workaround — with it the THP
  build runs the full game at normal fps) and by strace's slowdown;
  *not* dodged by `WINEFSYNC=0`. **Every future `mesa.patch` edit
  risks this race** — fix it before the next driver change (the
  alert-pipe writer is the thread to instrument; gdb catchpoints on
  the write, since strace dodges).
- **The madvise road itself is closed**: with the workaround running
  the whole game and the gate on (obs-8a: 35 stats, 23–25 fps), THP
  engagement is still exactly zero — `Anon`, `ShmemHuge`,
  `ShmemPmdMapped` all 0. The alias mmap maps a **dma-buf fd**
  (`MAP_SHARED` of the BO's export), and `MADV_HUGEPAGE` applies only
  to anon and shmem VMAs: the pools are structurally outside THP's
  reach in this architecture. The census's "anon-looking" pool VMAs
  were dma-buf mappings all along.

**What remains for huge pages**: the architecture flip of the original
Road B — pools as real host shmem/anon (THP-able, one large VMA) with
the GPU reaching them through host-memory adoption (the
`OpenExistingHeapFromAddress1` mechanism the RT mirrors already
prove), or kernel-level PMD faults for dma-buf mmaps (TTM — check
this kernel's support first).

**The Road B spike ran (2026-12-04, `bench_imported_host` in
`host/rtbench.rs`, with `import-chase.hlsl` and the `thp-preload`
LD_PRELOAD shim in `/tmp/opencode/`): the GPU axis is a decisive
YES.** 1 GiB of host memory, imported through
`OpenExistingHeapFromAddress1` and a placed buffer, chased by the
same node-walk shader as an identical ordinary (GTT) buffer:
**397.1 ms vs 402.1 ms median of 7** (third consecutive run in the
393–402 band both sides) — imported host memory is chased at full
cached speed, no uncached penalty, and the chase results match byte
for byte. The flip costs the GPU nothing. The THP axis is *not yet
proven end-to-end*: Wine's `VirtualAlloc` commits through raw
syscalls that bypass glibc, so neither the mmap hook nor an
`mprotect` hook in the preload shim can reach the buffer's VMA — the
remaining verification needs either THP mode `always`
(`/sys/kernel/mm/transparent_hugepage/enabled`, a system-wide
latency tradeoff) or an advice seam inside Wine itself. The flip's
design work, if it proceeds: pools as layer-allocated host memory
(VirtualAlloc, one large VMA per pool span), the GPU side through the
import this spike proves, and the CPU-side THP through whichever
advice lever lands.

The title walks a 12–32 GB heap on 4 KiB pages: every dTLB miss on a
cold 4 KiB page is a page walk, and 50 threads do it. `PAGES_2M` is
already *requested* by the title and stripped by us (`xmem.rs:315-345`).

Mechanism: transparent 2 MiB backing where semantics allow —

- `MEM_WRITE_WATCH` regions must stay 4 KiB (`GetWriteWatch` granularity),
  but the **physical-page pools guarded at 64 KiB blocks** and the
  unified cell bulk (`um::CELL` = 4 MiB) have no 4 KiB contract with the
  title. Wine must be patched to `madvise(MADV_HUGEPAGE)` (or map
  `MAP_HUGETLB` where pinned) on those commits — we already carry Wine
  patches (`patches/`, `tools/patch.sh`).
- The alias/mirror remapping churn splits transparent huge pages in the
  remapped window; the stable bulk outside it keeps them. Measure the
  split rate, don't assume.

Falsification: extend `host/rtbench.rs` (the node-chase that measured
1.83× against uncached memory) with a 2 MiB-backed variant at realistic
heap scale. If the chase gains <5 %, the TLB thesis dies for ~free. If it
gains 15 %+ across 12 GB, this is the largest single title-side lever on
the table. Also watch `majflt`/kernel time in `stats` — 32 ms/frame of
kernel is partly fault servicing.

### 6. PKU write-tracking (kills the mprotect storm, title-visible)

`watch.rs`'s 64 KiB guard blocks cost **one `VirtualProtect` per block,
131,072 calls per scripted run** — measured, no batching possible
(strix-halo B.3). Every `mprotect` is a kernel call *plus a TLB
shootdown IPI across all 16 cores* — i.e. it interrupts title threads
mid-flight, thrashes their TLBs, and shows up inside the title's own
"kernel time". That is a title-side cost we cause.

Mechanism: x86 protection keys (PKU — present on Zen 5). Assign one pkey
to tracked pool memory, keep `PKRU` write-disable for the key in every
thread (set at thread start via the TLS seam, `threads.rs:249-295`), and
take the write in the existing VEH as a `SEGV_PKUERR` — the same
`on_write` path with `si_pkey` identifying the region. Protection flips
become a userspace `WRPKRU` instead of a syscall+shootdown: ~zero cost,
no cross-core interruption. The heavy `VirtualProtect` churn (ours and
the 131 k) collapses.

Prereqs/risks: `pkey_alloc` from inside Wine (raw syscall via the same
plumbing as the RADV alias ABI, or a Wine patch); XSAVE state for PKRU
in every context switch (cheap); guard semantics where *other* threads
must briefly write (the `lazy::reveal` precedent for off-lane GPU PTEs
shows the ordering question is solvable).

Falsification: count shootdown-visible cost first — run the baseline
with guards off vs on (the watch is already toggleable for measurement)
and compare title-side kernel time; if the delta is <2 ms/frame, this is
bookkeeping beauty, not perf.

### 7. Background-work suppression (cheap, small)

Bink already has `VICTORY_SKIP_BINK` (1.4 % measured share); the same
treatment for the title's idle online/telemetry loops (`net.rs` HLE can
make beacons fail fast and quietly) and any `timeBeginPeriod`-style
tick farming. Each is a one-liner in HLE; expect low single-digit ms
aggregate. Riders only.

## Non-starters (do not spend a session)

- **Hand-patching hot title functions**: the RVA profile is flat — 47,890
  distinct sites, hottest 1.44 %. There is no hot function to patch; a
  patch table only pays for *classes* (waits, copies, clock reads), which
  candidates 2 and 4 already cover through imports.
- **GPU offload of title compute**: the frame is CPU-bound at
  `gpu_wait` ≈ 0.6 ms in the worst windows — the GPU has no spare
  bandwidth-hungry headroom on shared LPDDR5X, and the layer would have
  to re-implement title semantics. Not our layer's contract.
- **Recompilation / translated recompiles of the title image**: policy
  (no derived code in the repo) and engineering cost, for a title that
  already runs native x86-64.
- **A Xenia-style community patch database**: solves correctness bugs in
  other people's titles, not this workload's compute; our patch table
  (`descriptor_sites.rs` et al.) already covers the sites we need.

## What a first session should build

The observatory (1) — **built and fielded** (obs-1c: the first `fn`
table; the census above is what it decided). The `mwaitx` regime check
(2) is moot for the in-world frame (waits block and wake fast); the
rtbench 2 MiB variant (5) is still the open kill-shot for the huge-page
candidate, and the ~25 ms list-pool batch wake (above) is the one
unexplained artifact worth a session if the lows ever become the
target — start inside wine's `WaitOnAddress`/futex path, not in
priorities.
