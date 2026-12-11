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


def open_listener(iface):
    """A CAN socket that only receives the dashboard's WebSocket transmits.

    The kernel filter keeps the tester's own high-rate frames out of Python,
    so the listener can't fall behind and miss transmits.
    """
    sock = open_can(iface)
    mask = socket.CAN_EFF_FLAG | socket.CAN_RTR_FLAG | socket.CAN_SFF_MASK
    filters = b"".join(struct.pack("=II", can_id, mask) for can_id in TX_ID.values())
    sock.setsockopt(socket.SOL_CAN_RAW, socket.CAN_RAW_FILTER, filters)
    return sock


def result_for(run, direction, rate, duration, t_start, sent, arrivals, **extra):
    result = {"run": run, "direction": direction, "rate_per_bus": rate or "max",
              "duration_s": duration, "t_start": t_start, "t_end": time.time(), **extra,
              "buses": {}}
    for bus, times in sent.items():
        lat = [arrivals[bus][s] - t0 for s, t0 in times.items() if s in arrivals[bus]]
        result["buses"][bus] = {
            "sent": len(times),
            "received": len(lat),
            "dropped": len(times) - len(lat),
            "achieved_rate": round(len(times) / duration),
            **stats(lat),
            "latency_series_ms": [round(x / 1000, 2) for x in lat[:: max(1, len(lat) // 400)]],
        }
    return result


def mixed(run, rx_rate, tx_rate, tx_bus, duration, socks, listeners, ws, receiver):
    """Both directions at once: CAN frames on both buses at rx_rate each, and
    WebSocket transmit requests on tx_bus at tx_rate. Returns two results."""
    t_start = time.time()
    rx_sent = {bus: {} for bus in socks}
    tx_sent = {tx_bus: {}}
    tx_seen = {tx_bus: {}}
    stop = threading.Event()

    def can_sender(bus):
        for seq in paced(rx_rate, duration):
            rx_sent[bus][seq] = now_us()
            write_frame(socks[bus], RX_ID[bus], bytes([run]) + struct.pack("<I", seq))

    def ws_sender():
        for seq in paced(tx_rate, duration):
            payload = (bytes([run]) + struct.pack("<I", seq)).hex()
            tx_sent[tx_bus][seq] = now_us()
            ws.send(json.dumps({"bus": tx_bus, "id": TX_ID[tx_bus], "extended": False,
                                "data": payload}))

    def listener(sock):
        sock.settimeout(0.2)
        while not stop.is_set():
            try:
                frame = sock.recv(16)
            except socket.timeout:
                continue
            t = now_us()
            can_id, dlc, data = CAN_FRAME.unpack(frame)
            if can_id == TX_ID[tx_bus] and dlc >= 5 and data[0] == run:
                tx_seen[tx_bus][struct.unpack_from("<I", data, 1)[0]] = t

    background = [threading.Thread(target=listener, args=(s,), daemon=True)
                  for s in listeners.values()]
    senders = [threading.Thread(target=can_sender, args=(bus,)) for bus in socks]
    senders.append(threading.Thread(target=ws_sender))
    for t in background + senders:
        t.start()
    for t in senders:
        t.join()
    time.sleep(2)  # let stragglers arrive
    stop.set()

    rx_arrivals = {bus: {seq: t for (r, b, seq), t in list(receiver.arrivals.items())
                         if r == run and b == bus} for bus in socks}
    common = {"mode": "mixed", "rx_rate_per_bus": rx_rate or "max", "tx_rate": tx_rate,
              "tx_bus": tx_bus}
    return [
        result_for(run, "can->ws", rx_rate, duration, t_start, rx_sent, rx_arrivals, **common),
        result_for(run, "ws->can", tx_rate, duration, t_start, tx_sent, tx_seen, **common),
    ]


def show(r):
    print(json.dumps({k: v for k, v in r.items() if k != "buses"}),
          {b: {k: v for k, v in s.items() if k != "latency_series_ms"}
           for b, s in r["buses"].items()}, flush=True)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--url", required=True, help="dashboard bridge, e.g. ws://<pi-address>:8765")
    p.add_argument("--can", nargs=2, default=["can0", "can1"],
                   help="tester interfaces wired to the dashboard's can0 and can1")
    p.add_argument("--mode", choices=["separate", "mixed"], default="separate",
                   help="separate: one direction at a time. mixed: both directions at once")
    p.add_argument("--rates", default="100,500,1000,2000,0",
                   help="CAN -> WebSocket frames/s per bus, 0 = max")
    p.add_argument("--tx-rates", default="10,100,500,1000",
                   help="separate mode: WebSocket -> CAN requests/s per bus")
    p.add_argument("--tx-rate", type=int, default=100, help="mixed mode: transmit requests/s")
    p.add_argument("--tx-bus", default="can0", help="mixed mode: bus to transmit on")
    p.add_argument("--tx-id", type=lambda s: int(s, 0),
                   help="mixed mode: transmit ID (default 0x7B0/0x7B1). CAN arbitration "
                        "favors lower IDs, so an ID below 0x7A0 wins against the receive load")
    p.add_argument("--duration", type=float, default=10)
    p.add_argument("--out", default="results.json")
    args = p.parse_args()
    if args.tx_id is not None:
        TX_ID[args.tx_bus] = args.tx_id

    socks = {"can0": open_can(args.can[0]), "can1": open_can(args.can[1])}
    results = []
    run = 0
    with connect(args.url, max_size=None, compression=None, open_timeout=5) as ws:
        receiver = WsReceiver(ws)
        receiver.start()
        time.sleep(1)
        if args.mode == "mixed":
            listeners = {"can0": open_listener(args.can[0]), "can1": open_listener(args.can[1])}
            for rate in map(int, args.rates.split(",")):
                run += 1
                for r in mixed(run, rate, args.tx_rate, args.tx_bus, args.duration, socks,
                               listeners, ws, receiver):
                    results.append(r)
                    show(r)
        else:
            for rate in map(int, args.rates.split(",")):
                run += 1
                r = can_to_ws(run, rate, args.duration, socks, receiver)
                results.append(r)
                show(r)
            for rate in map(int, args.tx_rates.split(",")):
                run += 1
                r = ws_to_can(run, rate, args.duration, socks, ws)
                results.append(r)
                show(r)
        extra = {"ws_duplicates": receiver.duplicates, "ws_other_frames": receiver.other,
                 "ws_errors": receiver.errors[:20], "ws_error_count": len(receiver.errors)}
    with open(args.out, "w") as f:
        json.dump({"results": results, **extra}, f)
    print("extra", extra, flush=True)
    os._exit(0)  # don't wait on the receiver thread at shutdown


if __name__ == "__main__":
    main()