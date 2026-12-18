#!/usr/bin/env python3
"""Read a LARP_FRAMETIMES file and report what an A/B is judged on.

  valhalla/frametimes.py LOG [--from S] [--to S]

The target runtime (`crates/larp-gpu/src/frametimes.rs`) appends one
microsecond gap per present, one number per line. This reader also accepts
the older two-column `<micros since start> <gap micros>` form. `#` lines are
markers and cut the sections.
With no --from/--to, every section is reported and the whole run.

The figures that matter, whole and by section:
  mean fps  = frames over the sum of the gaps (NOT the mean of windowed
              fps; a stall is a long gap, not a low window average)
  1% low    = 1000 / mean(ms of the slowest ceil(N/100) frames)
Also the reciprocal-p99 fps, the median and worst gap, the census counts
(>=100 ms, >=200 ms) and the total time stalled over 100 ms.
"""
import argparse
import math
import sys


def read(path):
    sections = [("run", [])]  # (name, [(at_us, gap_us)])
    marks = []
    clock = 0
    with open(path, errors="replace") as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            if line.startswith("#"):
                parts = line[1:].split(None, 2)
                if len(parts) >= 2:
                    try:
                        at = int(parts[0])
                    except ValueError:
                        continue
                    marks.append((at, " ".join(parts[1:])))
                    sections.append((" ".join(parts[1:]), []))
                continue
            fields = line.split()
            try:
                if len(fields) >= 2:
                    at, gap = int(fields[0]), int(fields[1])
                    clock = max(clock, at)
                else:
                    gap = int(fields[0])
                    clock += gap
                    at = clock
            except ValueError:
                continue
            sections[-1][1].append((at, gap))
    return sections, marks


def report(name, frames, from_s=None, to_s=None):
    rows = [
        (at, gap)
        for at, gap in frames
        if (from_s is None or at >= from_s * 1_000_000)
        and (to_s is None or at <= to_s * 1_000_000)
    ]
    if len(rows) < 2:
        print(f"{name}: {len(rows)} frame(s) — nothing to report")
        return
    gaps_ms = sorted(g / 1000.0 for _, g in rows)
    n = len(gaps_ms)
    span_s = sum(gaps_ms) / 1000.0
    slowest = gaps_ms[n - math.ceil(n / 100) :]
    one_low = 1000.0 / (sum(slowest) / len(slowest)) if slowest else 0.0
    p99 = 1000.0 / gaps_ms[min(n - 1, math.ceil(n * 0.99) - 1)]
    median = gaps_ms[n // 2]
    stalled = sum(g for g in gaps_ms if g >= 100.0)
    print(
        f"{name}: {n} frames in {span_s:.1f} s\n"
        f"  mean fps {n / span_s if span_s else 0.0:7.2f}   1% low {one_low:7.2f}"
        f"   p99 {p99:7.2f}   median {median:6.2f} ms   worst {gaps_ms[-1]:8.1f} ms\n"
        f"  >=100 ms {sum(1 for g in gaps_ms if g >= 100.0):4d}"
        f"   >=200 ms {sum(1 for g in gaps_ms if g >= 200.0):4d}"
        f"   stalled over 100 ms {stalled / 1000.0:6.2f} s"
    )


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("log")
    ap.add_argument("--from", dest="frm", type=float)
    ap.add_argument("--to", dest="to", type=float)
    args = ap.parse_args()
    sections, marks = read(args.log)
    if not marks:
        print("(no markers; one section)")
    for name, frames in sections:
        if not frames and name == "run":
            continue
        report(name, frames, args.frm, args.to)
    whole = [(at, gap) for _, frames in sections for at, gap in frames]
    report("whole run", whole, args.frm, args.to)


if __name__ == "__main__":
    sys.exit(main())
