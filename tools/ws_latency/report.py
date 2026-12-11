#!/usr/bin/env python3
"""Print Markdown tables of every run from summary.json (written by analyze.py).

usage: report.py <summary.json> [pass=title ...]
"""
import json
import sys


def fmt(value):
    return "–" if value is None else f"{value:g}" if isinstance(value, float) else str(value)


def main():
    summary = json.load(open(sys.argv[1]))
    titles = dict(arg.split("=", 1) for arg in sys.argv[2:]) or {name: name for name in summary}
    for name, title in titles.items():
        mixed = any(r.get("mixed") for r in summary[name])
        for direction, heading in (("can->ws", "CAN → WebSocket"), ("ws->can", "WebSocket → CAN")):
            print(f"#### {title}: {heading}\n")
            first = "Receive rate per bus" if mixed else "Rate per bus"
            print(f"| {first} | Bus | Sent | Received | Lost | Pi kernel count | p50 ms | p90 ms "
                  "| p99 ms | max ms | Pi-internal p50 / p99 ms | dash CPU mean / max % |")
            print("|---|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|")
            for r in summary[name]:
                if r["direction"] != direction:
                    continue
                rate = "bus max" if r["rate"] == "max" else f"{r['rate']}/s"
                for bus, b in r["buses"].items():
                    pi = b.get("kernel_to_client_ms")
                    # The Python probe falls behind above 1000/s per bus.
                    pi = f"{fmt(pi['p50'])} / {fmt(pi['p99'])}" if pi and r["rate"] in (100, 500, 1000) else "–"
                    cpu = "–" if r["dash_cpu_mean"] is None else f"{fmt(r['dash_cpu_mean'])} / {fmt(r['dash_cpu_max'])}"
                    print(f"| {rate} | {bus} | {b['sent']} | {b['received']} | {b['dropped']} "
                          f"| {fmt(b.get('pi_kernel_rx'))} | {fmt(b['p50_ms'])} | {fmt(b.get('p90_ms'))} "
                          f"| {fmt(b['p99_ms'])} | {fmt(b['max_ms'])} | {pi} | {cpu} |")
            print()


if __name__ == "__main__":
    main()
