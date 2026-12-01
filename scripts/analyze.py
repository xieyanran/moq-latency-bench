#!/usr/bin/env python3
"""Summarise results/<condition>/<mapping>/r<k>/ into tables and plots.

Latency is measured per frame in two ways:
- arrival latency: send time to full receipt of that frame.
- decodable latency: send time to the moment that frame AND every earlier
  frame of its GOP have arrived. A decoder needs the key frame and all
  deltas before a frame, so this is when the frame could be shown. With one
  stream per GOP, frames arrive in order and both values are equal. With one
  stream per frame they can arrive out of order, and decodable >= arrival.

Two phases are reported separately:
- join: the first seconds after the subscriber connects. The relay replays
  part of the track from its cache, and the mappings differ a lot here.
  We report when the first key frame arrived (relative to the first byte of
  media), how stale it was, and when decodable latency first fell under the
  200 ms target.
- steady state: frames sent from STEADY_FROM_S after the first frame until
  TAIL_S before the subscriber stopped.

Tables report the mean over repeats, with min-max in brackets.

Usage: python scripts/analyze.py [results_dir]
"""
import json
import sys
from pathlib import Path

import matplotlib
import matplotlib.ticker

matplotlib.use("Agg")
import matplotlib.pyplot as plt  # noqa: E402
import numpy as np  # noqa: E402
import pandas as pd  # noqa: E402

STEADY_FROM_S = 10.0
TAIL_S = 3.0
DEADLINE_MS = 200.0
CONDITION_ORDER = ["baseline", "lossy", "congested", "severe"]
MAPPING_ORDER = ["group", "frame"]


def with_decodable(recv: pd.DataFrame) -> pd.DataFrame:
    """Add arrival and decodable latency (ms) to each received frame."""
    r = recv.drop_duplicates(["group", "object"]).sort_values(["group", "object"]).copy()
    r["ready_us"] = r.groupby("group")["recv_us"].cummax()
    # A frame whose GOP has a gap before it is never decodable.
    r["gapless"] = r.groupby("group")["object"].transform(
        lambda o: o.to_numpy() == np.arange(o.iloc[0], o.iloc[0] + len(o))
    )
    starts_at_key = r.groupby("group")["object"].transform("min") == 0
    r["decodable"] = r.gapless & starts_at_key
    r["arrival_ms"] = (r.recv_us - r.send_us) / 1000.0
    r["decodable_ms"] = (r.ready_us - r.send_us) / 1000.0
    return r


def load_run(run_dir: Path):
    sent = pd.read_csv(run_dir / "sent.csv")
    recv = pd.read_csv(run_dir / "recv.csv")
    if recv.empty:
        return None
    r = with_decodable(recv)
    t0, t1 = r.recv_us.min(), r.recv_us.max()

    # Join phase.
    first_key = r[(r.kind == "I") & r.decodable].sort_values("ready_us").iloc[0]
    dec = r[r.decodable].sort_values("ready_us")
    live = dec[dec.decodable_ms <= DEADLINE_MS]
    join = {
        "key_after_ms": (first_key.ready_us - t0) / 1000.0,
        "key_stale_ms": first_key.decodable_ms,
        "live_after_ms": (live.ready_us.iloc[0] - t0) / 1000.0 if len(live) else np.nan,
    }

    # Steady state.
    window = sent[(sent.send_us >= t0 + STEADY_FROM_S * 1e6) & (sent.send_us <= t1 - TAIL_S * 1e6)]
    got = r.merge(window[["group", "object"]], on=["group", "object"])
    n = len(window)
    ok = got[got.decodable]
    lat = ok.decodable_ms
    stats = json.loads((run_dir / "impair.json").read_text())
    return {
        **join,
        "delivered": len(got) / n,
        "p50": lat.quantile(0.50),
        "p95": lat.quantile(0.95),
        "p99": lat.quantile(0.99),
        "on_time": (lat <= DEADLINE_MS).sum() / n,
        "key_p50": ok.loc[ok.kind == "I", "decodable_ms"].median(),
        "arrival_p95": got.arrival_ms.quantile(0.95),
        "packets": stats["down_forwarded"] + stats["down_lost"] + stats["down_queue_dropped"],
        "lat": lat.to_numpy(),
        "frames": r,
        "t0": t0,
    }


def fmt(values, scale=1.0, digits=0, pct=False):
    v = np.asarray(values, dtype=float) * scale
    f = f"{{:.{digits}f}}"
    s = f.format(np.nanmean(v))
    if len(v) > 1:
        s += f" ({f.format(np.nanmin(v))}–{f.format(np.nanmax(v))})"
    return s + ("%" if pct else "")


def md_table(rows):
    header = list(rows[0].keys())
    lines = ["| " + " | ".join(header) + " |", "|" + "---|" * len(header)]
    lines += ["| " + " | ".join(str(r[h]) for h in header) + " |" for r in rows]
    return "\n".join(lines)


def main():
    root = Path(sys.argv[1] if len(sys.argv) > 1 else "results")
    runs = {}
    for run_dir in sorted(root.glob("*/*/r*")):
        cond, mapping = run_dir.parts[-3], run_dir.parts[-2]
        if cond not in CONDITION_ORDER or not (run_dir / "recv.csv").exists():
            continue
        r = load_run(run_dir)
        if r is not None:
            runs.setdefault((cond, mapping), []).append(r)

    steady, join = [], []
    for cond in CONDITION_ORDER:
        for mapping in MAPPING_ORDER:
            rs = runs.get((cond, mapping))
            if not rs:
                continue
            col = lambda k: [r[k] for r in rs]  # noqa: E731
            steady.append({
                "condition": cond,
                "stream per": mapping,
                "runs": len(rs),
                "delivered": fmt(col("delivered"), 100, 1, pct=True),
                "p50 ms": fmt(col("p50")),
                "p95 ms": fmt(col("p95")),
                "p99 ms": fmt(col("p99")),
                "on time (≤200 ms)": fmt(col("on_time"), 100, 1, pct=True),
                "key frame p50 ms": fmt(col("key_p50")),
                "arrival p95 ms": fmt(col("arrival_p95")),
                "packets/run": fmt(col("packets")),
            })
            join.append({
                "condition": cond,
                "stream per": mapping,
                "first key frame after ms": fmt(col("key_after_ms")),
                "its staleness ms": fmt(col("key_stale_ms")),
                "decodable ≤200 ms after ms": fmt(col("live_after_ms")),
            })

    text = (
        "## Steady state (decodable latency, frames sent from "
        f"{STEADY_FROM_S:.0f} s after the first frame)\n\n"
        + md_table(steady)
        + "\n\n## Join phase\n\n"
        + md_table(join)
        + "\n"
    )
    (root / "summary.md").write_text(text)
    print(text)

    # Steady-state CDF of decodable latency, pooled over repeats.
    conds = [c for c in CONDITION_ORDER if any((c, m) in runs for m in MAPPING_ORDER)]
    fig, axes = plt.subplots(1, len(conds), figsize=(4 * len(conds), 3.4), sharey=True)
    axes = np.atleast_1d(axes)
    for ax, cond in zip(axes, conds):
        for mapping, style in zip(MAPPING_ORDER, ["-", "--"]):
            rs = runs.get((cond, mapping))
            if not rs:
                continue
            lat = np.sort(np.concatenate([r["lat"] for r in rs]))
            ax.plot(lat, np.arange(1, len(lat) + 1) / len(lat), style, label=f"stream per {mapping}")
        ax.axvline(DEADLINE_MS, color="grey", lw=0.8, ls=":")
        ax.set_title(cond)
        ax.set_xlabel("decodable latency (ms)")
        ax.set_xscale("log")
        ticks = [50, 100, 200, 500, 1000]
        ax.set_xticks(ticks)
        ax.set_xticklabels([str(t) for t in ticks])
        ax.xaxis.set_minor_formatter(matplotlib.ticker.NullFormatter())
        ax.grid(alpha=0.3)
    axes[0].set_ylabel("CDF (steady state)")
    axes[0].legend(loc="lower right", fontsize=8)
    fig.tight_layout()
    fig.savefig(root / "latency_cdf.png", dpi=150)

    # Join phase: decodable latency over the first 12 s of repeat 1.
    for cond in ["congested", "severe"]:
        if (cond, "group") not in runs or (cond, "frame") not in runs:
            continue
        fig, ax = plt.subplots(figsize=(9, 3.2))
        for mapping, color in zip(MAPPING_ORDER, ["C0", "C1"]):
            run = runs[(cond, mapping)][0]
            f = run["frames"]
            f = f[f.decodable].sort_values("ready_us")
            t = (f.ready_us - run["t0"]) / 1e6
            ax.plot(t, f.decodable_ms, lw=0.8, color=color, label=f"stream per {mapping}")
        ax.axhline(DEADLINE_MS, color="grey", lw=0.8, ls=":")
        ax.set_xlim(0, 12)
        ax.set_xlabel("time since first media byte (s)")
        ax.set_ylabel("decodable latency (ms)")
        ax.set_title(f"{cond}: joining a live track (repeat 1)")
        ax.legend(fontsize=8)
        ax.grid(alpha=0.3)
        fig.tight_layout()
        fig.savefig(root / f"join_{cond}.png", dpi=150)


if __name__ == "__main__":
    main()
