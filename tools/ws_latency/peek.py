#!/usr/bin/env python3
"""Print WebSocket messages from the dashboard with their bridge delay.

The delay is local receive time minus the frame's `timestamp`, which only
means something when this runs on the dashboard itself.
"""
import json
import sys
import time

from websockets.sync.client import connect

url = sys.argv[1] if len(sys.argv) > 1 else "ws://127.0.0.1:8765"
count = int(sys.argv[2]) if len(sys.argv) > 2 else 5
with connect(url, max_size=None, compression=None) as ws:
    for _ in range(count):
        try:
            msg = json.loads(ws.recv(timeout=15))
        except TimeoutError:
            print("timeout", flush=True)
            continue
        delay = (time.time() - msg.get("timestamp", time.time())) * 1000
        print(f"{delay:8.2f} ms", msg.get("bus"), hex(msg.get("id", 0)), msg.get("data"), flush=True)
