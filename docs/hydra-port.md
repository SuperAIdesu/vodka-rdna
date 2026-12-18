# The Hydra port — what was taken, what was skipped, and why

A two-lane survey of the VIctory-Hydra fork
(<https://github.com/ToLIManl/VIctory-Hydra>) mapped every candidate
onto this tree; the port landed as `e12cd5c`…`1f1f816` and was measured
(a tie on the stationary scene — the gates stand on architecture; see
the Hydra gates table and the roadmap in [strix-halo.md](strix-halo.md)).
This file keeps the durable decisions: what exists here already, and
what was deliberately skipped so a future session does not re-survey it.

## Already present here — do not re-port

- Mimalloc is the allocator (`port_heap.rs`); the win is allocation
  *reduction* in measured hot paths, not a swap-in.
- Per-Shadow mutexes, `HostHeap` dynamic slots, lock-wait tallies,
  the scan counters — Hydra's lock/structure reworks target structures
  we do not share.
- Submit-depth capping (Hydra's Reflex *concept*) exists as our
  in-flight submit knob.

## Skipped, with reasons (do not re-port blind)

| Hydra item | Why skip here |
|---|---|
| NVIDIA Reflex decouple, Streamline | no RADV path |
| `MAX_FRAME_LATENCY` waitable swapchain | WDDM/DXGI; wine's DXGI has no `GetFrameLatencyWaitableObject`. If pacing is ever needed: `VK_KHR_present_wait` |
| Borderless `WS_POPUP` shaping | wine owns the window; no DWM/HIF. Keep the invariant "never reshape a window from another thread" |
| `CARD_AWAKE` | dGPU clock churn; meaningless on an APU |
| FSR3 FG mounted by default | latency + GPU load on shared memory; the fork's `framegen.rs` stays opt-in |
| VRS Tier 2 host-side, BVH-bin skip | unverified RADV RDNA 3.5 engagement; if it silently falls back, delete rather than keep a dGPU toggle |
| Tiled-GI / `split_lds` barrier-elision halves | class-1 ideas, but they touch the shader translator — a separate session with its own measurement |
| Shadow 64-stripe locks, `kept_raw`, two-ended descriptor runs, `THIN_GATE`, `PASSES_HOT`, `Flight` dedup, `list6` QI cache | not wrong, but our structures differ and the nearby paths measured small; port only what contention shows |
| Pipeline "pieces" interception | deep game-ABI work Hydra themselves later deleted; only the 15 s `early-pipelines.txt` flush idea was kept (folded into `pipeline/known.rs`) |

## The dGPU deletion

The survey's Strix-only cleanup (delete the dGPU half outright — the
pull system, the card staging, the residency pager, the dedicated-VRAM
budgets) was carried out in `e12cd5c` and made the fork's architecture:
cached-UMA unconditional, integrated AMD GPU only. Nothing that
reintroduces those paths should be merged, from Hydra or from upstream.
