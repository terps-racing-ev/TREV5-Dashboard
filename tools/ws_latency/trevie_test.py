#!/usr/bin/env python3
"""WebSocket bridge latency and drop test, run on the tester (Trevie).

CAN -> WebSocket: the tester transmits numbered frames on its CAN dongles,
which are wired to the dashboard's can0/can1, and watches the dashboard's
WebSocket for them. Send and receive times come from the same clock.

WebSocket -> CAN: the tester sends transmit requests over the WebSocket and
watches its own CAN dongles for the frames.

Payload: byte 0 = run number, bytes 1-4 = sequence number (little endian).
"""

import argparse
import json
import os
import socket
import struct
import threading
import time

from websockets.sync.client import connect

RX_ID = {"can0": 0x7A0, "can1": 0x7A1}  # tester -> dashboard
TX_ID = {"can0": 0x7B0, "can1": 0x7B1}  # dashboard -> tester (via WebSocket)
CAN_FRAME = struct.Struct("=IB3x8s")


def now_us():
    return time.monotonic_ns() / 1000


def open_can(iface):
    sock = socket.socket(socket.AF_CAN, socket.SOCK_RAW, socket.CAN_RAW)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4 << 20)
    sock.bind((iface,))
    return sock


def paced(rate, duration):
    """Yields send slots at a fixed rate. rate=0 means as fast as possible."""
    start = time.perf_counter()
    i = 0
    while True:
        if rate:
            target = start + i / rate
            if target - start >= duration:
                return
            while (delay := target - time.perf_counter()) > 0:
                time.sleep(delay if delay > 0.002 else 0)
        elif time.perf_counter() - start >= duration:
            return
        yield i
        i += 1


def write_frame(sock, can_id, data):
    frame = CAN_FRAME.pack(can_id, len(data), data.ljust(8, b"\0"))
    while True:
        try:
            sock.send(frame)
            return
        except OSError as err:  # ENOBUFS: the dongle's TX queue is full
            if err.errno != 105:
                raise
            time.sleep(0.0002)


def stats(latencies_us):
    if not latencies_us:
        return {}
    s = sorted(latencies_us)
    pick = lambda q: round(s[min(len(s) - 1, int(q * len(s)))] / 1000, 3)
    return {
        "min_ms": round(s[0] / 1000, 3),
        "p50_ms": pick(0.50),
        "p90_ms": pick(0.90),
        "p99_ms": pick(0.99),
        "max_ms": round(s[-1] / 1000, 3),
        "mean_ms": round(sum(s) / len(s) / 1000, 3),
    }


class WsReceiver(threading.Thread):
    """Records arrival time of every test frame seen on the WebSocket."""

    def __init__(self, ws):
        super().__init__(daemon=True)
        self.ws = ws
        self.arrivals = {}  # (run, bus, seq) -> arrival time
        self.duplicates = 0
        self.other = 0
        self.errors = []

    def run(self):
        try:
            self.receive()
        except Exception:
            import traceback
            traceback.print_exc()

    def receive(self):
        ids = {v: k for k, v in RX_ID.items()}
        for text in self.ws:
            t = now_us()
            msg = json.loads(text)
            if "error" in msg and "id" not in msg:
                self.errors.append(msg["error"])
                continue
            if msg.get("id") not in ids or msg.get("extended"):
                self.other += 1
                continue
            data = bytes.fromhex(msg["data"])
            run, seq = data[0], struct.unpack_from("<I", data, 1)[0]
            key = (run, msg["bus"], seq)
            if key in self.arrivals:
                self.duplicates += 1
            else:
                self.arrivals[key] = t


def can_to_ws(run, rate, duration, socks, receiver):
    t_start = time.time()
    sent = {bus: {} for bus in socks}

    def sender(bus):
        for seq in paced(rate, duration):
            sent[bus][seq] = now_us()
            write_frame(socks[bus], RX_ID[bus], bytes([run]) + struct.pack("<I", seq))

    threads = [threading.Thread(target=sender, args=(bus,)) for bus in socks]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    time.sleep(2)  # let stragglers arrive

    result = {"run": run, "direction": "can->ws", "rate_per_bus": rate or "max",
              "duration_s": duration, "t_start": t_start, "t_end": time.time(), "buses": {}}
    for bus, times in sent.items():
        lat = []
        for seq, t0 in times.items():
            t1 = receiver.arrivals.get((run, bus, seq))
            if t1 is not None:
                lat.append(t1 - t0)
        result["buses"][bus] = {
            "sent": len(times),
            "received": len(lat),
            "dropped": len(times) - len(lat),
            "achieved_rate": round(len(times) / duration),
            **stats(lat),
            "latency_series_ms": [round(x / 1000, 2) for x in lat[:: max(1, len(lat) // 400)]],
        }
    return result


def ws_to_can(run, rate, duration, socks, ws):
    t_start = time.time()
    seen = {bus: {} for bus in socks}
    stop = threading.Event()

    def listener(bus):
        sock = socks[bus]
        sock.settimeout(0.2)
        while not stop.is_set():
            try:
                frame = sock.recv(16)
            except socket.timeout:
                continue
            t = now_us()
            can_id, dlc, data = CAN_FRAME.unpack(frame)
            if can_id in TX_ID.values() and dlc >= 5 and data[0] == run:
                origin = "can0" if can_id == TX_ID["can0"] else "can1"
                seen[bus].setdefault(origin, {})[struct.unpack_from("<I", data, 1)[0]] = t

    listeners = [threading.Thread(target=listener, args=(bus,), daemon=True) for bus in socks]
    for t in listeners:
        t.start()

    sent = {bus: {} for bus in TX_ID}
    for seq in paced(rate, duration):
        for bus in TX_ID:
            payload = (bytes([run]) + struct.pack("<I", seq)).hex()
            sent[bus][seq] = now_us()
            ws.send(json.dumps({"bus": bus, "id": TX_ID[bus], "extended": False, "data": payload}))
    time.sleep(2)
    stop.set()

    result = {"run": run, "direction": "ws->can", "rate_per_bus": rate or "max",
              "duration_s": duration, "t_start": t_start, "t_end": time.time(), "buses": {}}
    for bus, times in sent.items():
        # The frame for the dashboard's `bus` shows up on whichever tester dongle is wired to it.
        arrivals = {}
        for tester_bus in seen.values():
            arrivals.update(tester_bus.get(bus, {}))
        lat = [arrivals[s] - t0 for s, t0 in times.items() if s in arrivals]
        result["buses"][bus] = {
            "sent": len(times),
            "received": len(lat),
            "dropped": len(times) - len(lat),
            "achieved_rate": round(len(times) / duration),
            **stats(lat),
            "latency_series_ms": [round(x / 1000, 2) for x in lat[:: max(1, len(lat) // 400)]],
        }
    return result


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--url", required=True, help="dashboard bridge, e.g. ws://<pi-address>:8765")
    p.add_argument("--can", nargs=2, default=["can0", "can1"],
                   help="tester interfaces wired to the dashboard's can0 and can1")
    p.add_argument("--rates", default="100,500,1000,2000,0", help="frames/s per bus, 0 = max")
    p.add_argument("--tx-rates", default="10,100,500,1000")
    p.add_argument("--duration", type=float, default=10)
    p.add_argument("--out", default="results.json")
    args = p.parse_args()

    socks = {"can0": open_can(args.can[0]), "can1": open_can(args.can[1])}
    results = []
    run = 0
    with connect(args.url, max_size=None, compression=None, open_timeout=5) as ws:
        receiver = WsReceiver(ws)
        receiver.start()
        time.sleep(1)
        for rate in map(int, args.rates.split(",")):
            run += 1
            r = can_to_ws(run, rate, args.duration, socks, receiver)
            results.append(r)
            print(json.dumps({k: v for k, v in r.items() if k != "buses"}),
                  {b: {k: v for k, v in s.items() if k != "latency_series_ms"}
                   for b, s in r["buses"].items()}, flush=True)
        for rate in map(int, args.tx_rates.split(",")):
            run += 1
            r = ws_to_can(run, rate, args.duration, socks, ws)
            results.append(r)
            print(json.dumps({k: v for k, v in r.items() if k != "buses"}),
                  {b: {k: v for k, v in s.items() if k != "latency_series_ms"}
                   for b, s in r["buses"].items()}, flush=True)
        extra = {"ws_duplicates": receiver.duplicates, "ws_other_frames": receiver.other,
                 "ws_errors": receiver.errors[:20], "ws_error_count": len(receiver.errors)}
    with open(args.out, "w") as f:
        json.dump({"results": results, **extra}, f)
    print("extra", extra, flush=True)
    os._exit(0)  # don't wait on the receiver thread at shutdown


if __name__ == "__main__":
    main()
