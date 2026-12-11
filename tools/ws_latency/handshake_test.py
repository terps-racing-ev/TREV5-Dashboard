#!/usr/bin/env python3
"""Open and close many WebSocket connections.

Reports handshake times and failures, and whether the server answered each
close with its own close frame.
"""
import sys
import time

from websockets.sync.client import connect

if len(sys.argv) < 2:
    sys.exit("usage: handshake_test.py ws://<pi-address>:<port> [tries]")
url = sys.argv[1]
tries = int(sys.argv[2]) if len(sys.argv) > 2 else 30
times, failures, close_replied, close_ms = [], [], 0, []
for i in range(tries):
    t0 = time.monotonic()
    try:
        ws = connect(url, open_timeout=5, close_timeout=2)
    except Exception as err:
        failures.append(f"{type(err).__name__}: {err} after {(time.monotonic() - t0) * 1000:.0f} ms")
        time.sleep(0.2)
        continue
    times.append((time.monotonic() - t0) * 1000)
    t1 = time.monotonic()
    ws.close()
    close_ms.append((time.monotonic() - t1) * 1000)
    close_replied += ws.protocol.close_rcvd is not None
    time.sleep(0.2)
times.sort()
close_ms.sort()
print(f"handshakes ok {len(times)}/{tries}",
      f"p50 {times[len(times) // 2]:.1f} ms max {times[-1]:.1f} ms" if times else "")
print(f"server replied to close {close_replied}/{len(times)}",
      f"close p50 {close_ms[len(close_ms) // 2]:.1f} ms max {close_ms[-1]:.1f} ms" if close_ms else "")
for f in failures:
    print(" ", f)
