#!/usr/bin/env python3
"""Combine tester results and on-Pi probe data into summary.json.

usage: analyze.py <out dir> <pass name>...   (reads results_<name>.json, probe_<name>.json)
"""
import json
import sys
from pathlib import Path


def pct(values, q):
    if not values:
        return None
    s = sorted(values)
    return round(s[min(len(s) - 1, int(q * len(s)))], 3)


def summarize(out, name):
    results = json.loads((out / f"results_{name}.json").read_text())
    probe = json.loads((out / f"probe_{name}.json").read_text())
    # Older probe files have no interface counters; older results have no run times.
    samples = [s for s in probe["cpu"] if len(s) == 3]
    runs = []
    for r in results["results"]:
        r.setdefault("t_start", 0)
        r.setdefault("t_end", 0)
        inside = [s for s in samples if r["t_start"] <= s[0] <= r["t_end"]]
        cpu = [s[1] for s in inside]
        # Kernel interface counters around the run (first sample before, first after).
        before = [s for s in samples if s[0] <= r["t_start"]]
        after = [s for s in samples if s[0] >= r["t_end"]]
        counters = {}
        if before and after:
            a, b = before[-1][2], after[0][2]
            counters = {k: b[k] - a[k] for k in a}
        row = {
            "pass": name,
            "run": r["run"],
            "direction": r["direction"],
            # Mixed runs are labeled by their receive rate; the transmit rate is fixed.
            "rate": r.get("rx_rate_per_bus", r["rate_per_bus"]),
            "mixed": r.get("mode") == "mixed",
            "dash_cpu_mean": round(sum(cpu) / len(cpu), 1) if cpu else None,
            "dash_cpu_max": max(cpu) if cpu else None,
            "buses": {},
        }
        for bus, b in r["buses"].items():
            entry = {k: b.get(k) for k in ("sent", "received", "dropped", "achieved_rate",
                                           "p50_ms", "p90_ms", "p99_ms", "max_ms", "mean_ms")}
            entry["series"] = b["latency_series_ms"]
            if counters:
                entry["pi_kernel_rx"] = counters[f"{bus}_rx_packets"]
                entry["pi_kernel_rx_dropped"] = counters[f"{bus}_rx_dropped"] + counters[f"{bus}_rx_over_errors"]
            p = probe["runs"].get(f"{r['run']}:{bus}")
            if p and r["direction"] == "can->ws":
                entry["probe_frames"] = p["kernel"]
                entry["probe_ws_frames"] = p["ws"]
                for key in ("kernel_to_read_ms", "read_to_client_ms", "kernel_to_client_ms"):
                    entry[key] = {"p50": pct(p[key], 0.5), "p99": pct(p[key], 0.99),
                                  "max": pct(p[key], 1.0)}
            row["buses"][bus] = entry
        runs.append(row)
    return runs


def main():
    out = Path(sys.argv[1])
    summary = {name: summarize(out, name) for name in sys.argv[2:]}
    (out / "summary.json").write_text(json.dumps(summary))
    for name, runs in summary.items():
        print(f"== {name}")
        for r in runs:
            for bus, b in r["buses"].items():
                probe = b.get("kernel_to_client_ms") or {}
                print(f"{r['run']} {r['direction']:7} {str(r['rate']):>4} {bus} sent {b['sent']:6} "
                      f"recv {b['received']:6} drop {b['dropped']:6} "
                      f"kern {b.get('pi_kernel_rx', '-'):>6} kdrop {b.get('pi_kernel_rx_dropped', '-')} "
                      f"p50 {b['p50_ms']} p99 {b['p99_ms']} max {b['max_ms']} | "
                      f"pi k2c p50 {probe.get('p50')} p99 {probe.get('p99')} max {probe.get('max')} "
                      f"probe {b.get('probe_frames', '-')}/{b.get('probe_ws_frames', '-')} "
                      f"cpu {r['dash_cpu_mean']}/{r['dash_cpu_max']}")


if __name__ == "__main__":
    main()
