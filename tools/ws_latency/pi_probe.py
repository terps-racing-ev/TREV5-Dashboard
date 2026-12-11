#!/usr/bin/env python3
"""On-dashboard probe for the WebSocket latency test.

Runs on the dashboard Pi next to `dash`. For every test frame (IDs 0x7A0/0x7A1)
it records three times on the Pi's clock:
  kernel  - SocketCAN receive timestamp (a raw socket of our own)
  read    - `timestamp` field in the WebSocket JSON (when dash's CAN thread read it)
  client  - when a local WebSocket client got it
It also samples dash's CPU use. Records for --seconds, then writes JSON.
"""

import argparse
import json
import os
import socket
import struct
import threading
import time

from websockets.sync.client import connect

TEST_IDS = {0x7A0, 0x7A1}
CAN_FRAME = struct.Struct("=IB3x8s")
SO_TIMESTAMPNS = 35


def kernel_listener(iface, out, stop):
    sock = socket.socket(socket.AF_CAN, socket.SOCK_RAW, socket.CAN_RAW)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4 << 20)
    sock.setsockopt(socket.SOL_SOCKET, SO_TIMESTAMPNS, 1)
    sock.bind((iface,))
    sock.settimeout(0.5)
    while not stop.is_set():
        try:
            frame, anc, _, _ = sock.recvmsg(16, socket.CMSG_SPACE(16))
        except socket.timeout:
            continue
        can_id, dlc, data = CAN_FRAME.unpack(frame)
        if can_id not in TEST_IDS or dlc < 5:
            continue
        t = time.time()
        for level, kind, value in anc:
            if level == socket.SOL_SOCKET and kind == SO_TIMESTAMPNS:
                sec, nsec = struct.unpack("qq", value[:16])
                t = sec + nsec / 1e9
        out[(data[0], iface, struct.unpack_from("<I", data, 1)[0])] = t


def cpu_sampler(pid, samples, stop):
    hz = os.sysconf("SC_CLK_TCK")

    def ticks():
        with open(f"/proc/{pid}/stat") as f:
            fields = f.read().rsplit(")", 1)[1].split()
        return int(fields[11]) + int(fields[12])

    last, last_t = ticks(), time.time()
    while not stop.wait(1):
        now, now_t = ticks(), time.time()
        counters = {}
        for iface in ("can0", "can1"):
            for name in ("rx_packets", "rx_dropped", "rx_over_errors", "rx_fifo_errors"):
                with open(f"/sys/class/net/{iface}/statistics/{name}") as f:
                    counters[f"{iface}_{name}"] = int(f.read())
        samples.append((now_t, round(100 * (now - last) / hz / (now_t - last_t), 1), counters))
        last, last_t = now, now_t


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--url", default="ws://127.0.0.1:8765")
    p.add_argument("--pid", type=int, required=True)
    p.add_argument("--out", default="pi_probe.json")
    p.add_argument("--seconds", type=float, required=True, help="how long to record")
    args = p.parse_args()

    stop = threading.Event()
    kernel = {}
    cpu = []
    threads = [threading.Thread(target=kernel_listener, args=(i, kernel, stop), daemon=True)
               for i in ("can0", "can1")]
    threads.append(threading.Thread(target=cpu_sampler, args=(args.pid, cpu, stop), daemon=True))
    for t in threads:
        t.start()

    ws_seen = {}
    ws = connect(args.url, max_size=None, compression=None)

    def reader():
        for text in ws:
            t = time.time()
            msg = json.loads(text)
            if msg.get("id") in TEST_IDS and not msg.get("extended"):
                data = bytes.fromhex(msg["data"])
                key = (data[0], msg["bus"], struct.unpack_from("<I", data, 1)[0])
                ws_seen[key] = (msg["timestamp"], t)

    threading.Thread(target=reader, daemon=True).start()
    time.sleep(args.seconds)
    stop.set()
    time.sleep(1)
    while True:
        try:
            kernel, ws_seen = dict(kernel), dict(ws_seen)
            break
        except RuntimeError:  # the reader thread inserted during the copy
            pass

    runs = {}
    for (run, bus, seq), k in kernel.items():
        r = runs.setdefault(f"{run}:{bus}", {"kernel": 0, "ws": 0, "kernel_to_read_ms": [],
                                              "read_to_client_ms": [], "kernel_to_client_ms": []})
        r["kernel"] += 1
        if (run, bus, seq) in ws_seen:
            read, client = ws_seen[(run, bus, seq)]
            r["ws"] += 1
            r["kernel_to_read_ms"].append(round((read - k) * 1000, 3))
            r["read_to_client_ms"].append(round((client - read) * 1000, 3))
            r["kernel_to_client_ms"].append(round((client - k) * 1000, 3))
    with open(args.out, "w") as f:
        json.dump({"runs": runs, "cpu": cpu}, f)
    print("probe wrote", args.out, {k: (v["kernel"], v["ws"]) for k, v in runs.items()}, flush=True)
    os._exit(0)  # skip waiting on the daemon threads and the WebSocket


if __name__ == "__main__":
    main()
