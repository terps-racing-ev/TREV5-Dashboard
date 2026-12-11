# CAN WebSocket bridge: latency and drop test

Measured December 2026 on real hardware, before and after four fixes to the
bridge, then with both directions at once. The scripts are in `tools/ws_latency/`; see the README for how to run
them.

## Setup

- **Dashboard:** Raspberry Pi Zero 2 W, Debian 13, `gs_usb` CAN adapters on
  `can0` and `can1` at 500 kbit/s. Release build of `dash` with
  `TREV_CAN_WS_HOST=0.0.0.0`.
- **Tester:** Raspberry Pi 4 with two PEAK USB CAN adapters, wired to the
  dashboard's `can0` and `can1`. It connects to the bridge over Wi-Fi.
- **Network:** both Pis on Wi-Fi, about 10 ms ping between them. Each setup ran
  twice: with Wi-Fi power save on (the default) and off, on both Pis.
- **Runs:** 10 seconds per rate.
  - **CAN → WebSocket:** the tester sends numbered frames (IDs `0x7A0` and
    `0x7A1`) on both buses at 100, 500, 1000 and 2000 frames/s per bus, then as
    fast as its adapters allow. It times when each frame comes back over the
    WebSocket.
  - **WebSocket → CAN:** the tester sends transmit requests (IDs `0x7B0` and
    `0x7B1`) over the WebSocket at 10, 100, 500 and 1000 per bus. It times when
    each frame shows up on its own CAN adapters.

Send and receive times both come from the tester's clock, so end-to-end
latency needs no clock sync. A probe on the dashboard (`pi_probe.py`) also
recorded:
- each test frame's kernel receive time and the time a local WebSocket client
  got it ("Pi-internal" latency)
- the dashboard's CPU use
- the `can0`/`can1` receive counters ("Pi kernel count")

The probe is Python and falls behind above about 1000 frames/s per bus, so its
latency numbers are only shown up to that rate.

## Changes tested

"Before" is the first version of the rewritten bridge. "After" adds:

1. **Transmit queue:** `open_bus` sets each CAN interface's `txqueuelen` to 100
   frames. The kernel default is 10.
2. **Wakeup:** the bridge writes to a socket that the CAN manager polls
   alongside the CAN buses. The CAN manager used to only read transmit
   requests after a CAN frame arrived or its 250 ms poll timed out.
3. **Handshake:** each handshake runs on its own short-lived thread with a 3 s
   timeout. Before, it ran on the bridge thread with a 1 s timeout.
4. **Close:** the bridge sends its close reply before dropping a client.

## Results

### WebSocket → CAN

Requests lost and p50 latency, both buses together:

| Rate per bus | Before, PS on | Before, PS off | After, PS on | After, PS off |
|---|--:|--:|--:|--:|
| 10/s | 22% · 154 ms | 26% · 2,055 ms | 0% · 13 ms | 0% · 2,019 ms |
| 100/s | 23% · 188 ms | 10% · 151 ms | 0% · 10 ms | 0% · 10 ms |
| 500/s | 39% · 158 ms | 45% · 154 ms | 10% · 13 ms | 0% · 10 ms |
| 1000/s | 44% · 146 ms | 47% · 150 ms | 6% · 15 ms | 0% · 10 ms |

PS is Wi-Fi power save. The 10/s runs with power save off hit a Wi-Fi stall
of about 2 s in both setups, which sets their p50.

- **Before:** the dashboard logged 12,000–14,000 `No buffer space available`
  errors per pass. The CAN manager drained requests in batches after each
  wakeup, and anything past 10 frames overflowed the transmit queue. Latency
  spread evenly from 0 to about 250 ms, the length of the poll timeout.
- **After, power save off:** no losses and no transmit errors. p50 is about
  10 ms, and p99 is 18–20 ms at 100/s and 1000/s.
- **After, power save on:** 814 transmit errors over the pass. Wi-Fi stalls
  delivered requests in bursts of hundreds, more than the 100-frame queue holds.
  Retrying frames when the queue is full would remove this; it isn't
  implemented.

### CAN → WebSocket

The receive path didn't change, and its results stayed the same.

| Rate per bus | End-to-end p50 | End-to-end p99 | Pi-internal p50 / p99 | dash CPU mean |
|---|--:|--:|--:|--:|
| 100/s | 5.3–5.7 ms | 84–118 ms | 1.3–1.7 / 1.9–2.6 ms | 10–13% |
| 500/s | 5.2–6.8 ms | 109–155 ms | 1.2–2.2 / 5.5–7.1 ms | 38–46% |
| 1000/s | 6.9–8.3 ms | 124–141 ms | 5.2–6.2 / 14–16 ms | 54–55% |
| 2000/s | 7.2–9.8 ms | 52–165 ms | – | 57–66% |
| bus max | 44–64 ms | 63–311 ms | – | 75–81% |

Ranges cover every pass except the two runs with a long Wi-Fi stall (before, 100/s, power save on; after, 1000/s, power save on). CPU is the share of one
core.

- **No frames lost in the bridge, even at full bus load.** At bus max, the
  dashboard's kernel received 52,000–54,000 frames per bus in 10 s (about
  10,600 frames/s total). The WebSocket delivered the same number. The tester
  reports more sent because its own adapter queue overflowed at that rate.
- **Wi-Fi stalls:** the dashboard's Wi-Fi sometimes goes quiet for 1–7 seconds,
  with power save on or off. Frames queue up and arrive late, and the p99 and
  max figures come from these stalls.
  - In two runs (before, 500/s, power save on, in a first trial pass; after,
    1000/s, power save on) the stall lasted long enough to fill the client's
    256 KB buffer. The bridge then skipped 2,059 and 5,657 frames per bus.
  - The probe on the dashboard received all 10,000 frames in the second run,
    so the loss happened only at the slow client, as designed.

### Handshake and close

| | Before | After |
|---|---|---|
| Handshakes over Wi-Fi | 29 of 30, one 5 s timeout | 50 of 50 |
| Handshake time over Wi-Fi | p50 23 ms, max 1,035 ms | p50 23 ms, max 1,034 ms |
| Handshakes on the Pi itself | 30 of 30, p50 13 ms | 50 of 50, p50 14 ms |
| Server replied to close | no (client reports an error) | 50 of 50, p50 10 ms |

## Both directions at once

The runs above test one direction at a time. This pass sends WebSocket
transmit requests at a constant 100/s on `can0` only. At the same time, the
tester sends CAN frames on both buses at an equal, increasing rate. Wi-Fi power
save was off on both Pis. It ran twice:

- **Transmit ID `0x7B0`:** the default. CAN gives the bus to the lower ID, so
  the receive load (`0x7A0`/`0x7A1`) wins arbitration against the transmits.
- **Transmit ID `0x100`:** the transmits win arbitration against the receive
  load.

| Receive rate per bus | Transmits lost, `0x7B0` | Transmit p50 / p99, `0x7B0` | Transmits lost, `0x100` | Transmit p50 / p99, `0x100` | Receive lost | Receive p50 | dash CPU mean |
|---|--:|--:|--:|--:|--:|--:|--:|
| 100/s | 0 | 12.4 / 23 ms | 1 | 12.5 / 22 ms | 0 | 5.5–6.1 ms | 17% |
| 500/s | 0 | 5.6 / 31 ms | 0 | 5.4 / 37 ms | 0 | 6.3–6.8 ms | 47–48% |
| 1000/s | 0 | 5.4 / 22 ms | 0 | 5.4 / 15 ms | 0 | 7.7–8.1 ms | 62% |
| 2000/s | 0 | 6.0 / 34 ms | 1 | 5.8 / 72 ms | 0 | 8.3–8.7 ms | 63–65% |
| bus max | 82 (8%) | 393 / 1,351 ms | 0 | 8.3 / 126 ms | 0 in the bridge | 45–57 ms | 80–83% |

Receive p50 ranges cover both buses and both passes.

- **No loss below bus max:** with transmits and receive load together, nothing
  was lost in either direction up to 2000 frames/s per bus.
- **Small cost:** receive p50 is about 1 ms higher than in the receive-only
  runs (5.3–7.5 ms), and dashboard CPU is up to 7 points higher at the same
  rate.
- **Transmit latency at low load:** 12 ms at 100/s receive, about 5.5 ms at
  500/s and above. When no CAN frames arrive, the bridge thread waits up to
  10 ms before it reads client messages again, and receive traffic wakes it
  sooner. Polling the client sockets instead of waiting on a timer would remove
  this delay.
- **Bus max with `0x7B0`:** the tester sends nonstop and wins every
  arbitration. The dashboard's transmits wait, fill the 100-frame transmit
  queue and get dropped. The Pi logged 82 `No buffer space available` errors,
  one per lost frame. With `0x100`, all 1,000 transmits arrived and the Pi
  logged no errors.
- **Single losses with `0x100`:** two runs each lost one frame, with no
  transmit errors logged. The Pi's `can0` driver counter shows 2 TX frames
  dropped after the bridge's write succeeded, so the CAN adapter driver
  probably lost them. The counter covers the time since the interface came up,
  so it can't tie the drops to these runs.
- **No receive loss in the bridge at bus max:** the Pi's kernel count on
  `can0` minus the dashboard's own transmits equals what the WebSocket
  delivered. The tester reports frames lost on `can0` because its own adapter
  queue overflowed.

A first attempt at this pass hit a 6.9 s Wi-Fi stall during the 1000/s run. It
lost 444 transmits, plus about 5,650 received frames per bus at the slow
client, and was re-run. Power save on was not tested in this mode.

Run it with:

```sh
python3 trevie_test.py --url ws://<pi-address>:8765 --mode mixed --tx-rate 100 --tx-bus can0 [--tx-id 0x100]
```

## Every run

All numbers per bus. "Lost" is sent minus received by the tester. "Pi kernel
count" is the change in the dashboard's receive counter for that bus during
the run. It also counts the tester's own WebSocket transmits echoed back, and
other traffic on the bus, so it can be higher than "sent". The first pass has
no kernel counts or CPU because the probe didn't record them yet. Generated
with `tools/ws_latency/report.py`.

#### Before, power save on: CAN → WebSocket

| Rate per bus | Bus | Sent | Received | Lost | Pi kernel count | p50 ms | p90 ms | p99 ms | max ms | Pi-internal p50 / p99 ms | dash CPU mean / max % |
|---|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| 100/s | can0 | 1000 | 1000 | 0 | – | 1808.04 | 5659.13 | 6518.82 | 6606.99 | 1.144 / 2.106 | – |
| 100/s | can1 | 1000 | 1000 | 0 | – | 1807.84 | 5658.94 | 6518.62 | 6606.96 | 1.324 / 2.512 | – |
| 500/s | can0 | 5000 | 5000 | 0 | – | 6.632 | 34.087 | 154.266 | 201.921 | 1.33 / 5.511 | – |
| 500/s | can1 | 5000 | 5000 | 0 | – | 6.849 | 34.268 | 155.248 | 201.583 | 1.543 / 5.916 | – |
| 1000/s | can0 | 10000 | 10000 | 0 | – | 8.152 | 34.863 | 141.395 | 221.819 | 5.171 / 14.096 | – |
| 1000/s | can1 | 10000 | 10000 | 0 | – | 8.264 | 35.161 | 140.104 | 220.46 | 5.316 / 14.669 | – |
| 2000/s | can0 | 20000 | 20000 | 0 | – | 9.406 | 55.429 | 115.785 | 127.675 | – | – |
| 2000/s | can1 | 20000 | 20000 | 0 | – | 9.578 | 55.558 | 115.903 | 127.698 | – | – |
| bus max | can0 | 94663 | 52458 | 42205 | – | 63.678 | 93.363 | 173.536 | 199.424 | – | – |
| bus max | can1 | 52242 | 52242 | 0 | – | 47.698 | 72.781 | 155.641 | 167.928 | – | – |

#### Before, power save on: WebSocket → CAN

| Rate per bus | Bus | Sent | Received | Lost | Pi kernel count | p50 ms | p90 ms | p99 ms | max ms | Pi-internal p50 / p99 ms | dash CPU mean / max % |
|---|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| 10/s | can0 | 100 | 78 | 22 | – | 154.606 | 253.893 | 260.588 | 260.588 | – | – |
| 10/s | can1 | 100 | 78 | 22 | – | 153.7 | 253.652 | 260.273 | 260.273 | – | – |
| 100/s | can0 | 1000 | 768 | 232 | – | 188.268 | 1925.45 | 3082.6 | 3181.24 | – | – |
| 100/s | can1 | 1000 | 775 | 225 | – | 188.678 | 1965.36 | 3062.29 | 3220.97 | – | – |
| 500/s | can0 | 5000 | 3052 | 1948 | – | 156.656 | 253.609 | 318.905 | 349.235 | – | – |
| 500/s | can1 | 5000 | 3056 | 1944 | – | 159.843 | 253.163 | 319.2 | 351.057 | – | – |
| 1000/s | can0 | 10000 | 5534 | 4466 | – | 146.273 | 252.69 | 269.419 | 308.441 | – | – |
| 1000/s | can1 | 10000 | 5602 | 4398 | – | 146.576 | 252.042 | 268.205 | 308.433 | – | – |

#### Before, power save off: CAN → WebSocket

| Rate per bus | Bus | Sent | Received | Lost | Pi kernel count | p50 ms | p90 ms | p99 ms | max ms | Pi-internal p50 / p99 ms | dash CPU mean / max % |
|---|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| 100/s | can0 | 1000 | 1000 | 0 | 1074 | 5.431 | 9.598 | 114.538 | 129.264 | 1.278 / 2.394 | 11.1 / 17.9 |
| 100/s | can1 | 1000 | 1000 | 0 | 1074 | 5.526 | 10.332 | 115.535 | 138.636 | 1.529 / 2.562 | 11.1 / 17.9 |
| 500/s | can0 | 5000 | 5000 | 0 | 5397 | 6.207 | 52.29 | 119.138 | 193.994 | 2.035 / 6.865 | 45.6 / 61.3 |
| 500/s | can1 | 5000 | 5000 | 0 | 5441 | 6.348 | 51.953 | 119.022 | 193.543 | 2.165 / 6.824 | 45.6 / 61.3 |
| 1000/s | can0 | 10000 | 10000 | 0 | 10229 | 7.642 | 56.19 | 124.638 | 197.195 | 5.837 / 15.079 | 55.1 / 68.9 |
| 1000/s | can1 | 10000 | 10000 | 0 | 10352 | 7.711 | 56.46 | 124.946 | 197.815 | 6.082 / 15.32 | 55.1 / 68.9 |
| 2000/s | can0 | 20000 | 20000 | 0 | 22917 | 9.637 | 93.74 | 164.664 | 210.128 | – | 56.8 / 77.8 |
| 2000/s | can1 | 20000 | 20000 | 0 | 23210 | 9.798 | 93.924 | 164.611 | 210.089 | – | 56.8 / 77.8 |
| bus max | can0 | 87556 | 52128 | 35428 | 52128 | 61.007 | 77.211 | 172.637 | 192.947 | – | 81.1 / 96.6 |
| bus max | can1 | 53831 | 53831 | 0 | 53831 | 45.371 | 61.723 | 153.378 | 169.212 | – | 81.1 / 96.6 |

#### Before, power save off: WebSocket → CAN

| Rate per bus | Bus | Sent | Received | Lost | Pi kernel count | p50 ms | p90 ms | p99 ms | max ms | Pi-internal p50 / p99 ms | dash CPU mean / max % |
|---|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| 10/s | can0 | 100 | 73 | 27 | 111 | 1855.28 | 6649.6 | 7348.02 | 7348.02 | – | 2.7 / 5 |
| 10/s | can1 | 100 | 75 | 25 | 114 | 2254.62 | 6749.21 | 7447.94 | 7447.94 | – | 2.7 / 5 |
| 100/s | can0 | 1000 | 890 | 110 | 1094 | 151.325 | 239.28 | 262.826 | 290.986 | – | 5.2 / 6 |
| 100/s | can1 | 1000 | 905 | 95 | 1108 | 150.252 | 239.446 | 264.322 | 290.629 | – | 5.2 / 6 |
| 500/s | can0 | 5000 | 2717 | 2283 | 2978 | 153.809 | 249.671 | 262.135 | 266.913 | – | 7.2 / 9 |
| 500/s | can1 | 5000 | 2740 | 2260 | 3001 | 154.276 | 249.747 | 262.395 | 266.82 | – | 7.2 / 9 |
| 1000/s | can0 | 10000 | 5244 | 4756 | 5244 | 149.825 | 253.919 | 270.856 | 330.866 | – | 11 / 14 |
| 1000/s | can1 | 10000 | 5269 | 4731 | 5269 | 150.415 | 253.736 | 270.372 | 330.875 | – | 11 / 14 |

#### After, power save on: CAN → WebSocket

| Rate per bus | Bus | Sent | Received | Lost | Pi kernel count | p50 ms | p90 ms | p99 ms | max ms | Pi-internal p50 / p99 ms | dash CPU mean / max % |
|---|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| 100/s | can0 | 1000 | 1000 | 0 | 1162 | 5.386 | 10.782 | 118.258 | 182.97 | 1.387 / 2.364 | 13.3 / 17.9 |
| 100/s | can1 | 1000 | 1000 | 0 | 1164 | 5.688 | 11.71 | 118.155 | 192.505 | 1.719 / 2.647 | 13.3 / 17.9 |
| 500/s | can0 | 5000 | 5000 | 0 | 5528 | 5.318 | 30.615 | 109.04 | 121.919 | 1.183 / 5.823 | 38.2 / 55.9 |
| 500/s | can1 | 5000 | 5000 | 0 | 5538 | 5.214 | 30.269 | 108.673 | 121.639 | 1.403 / 6.003 | 38.2 / 55.9 |
| 1000/s | can0 | 10000 | 4343 | 5657 | 10000 | 7.487 | 6528.93 | 6828.17 | 6858.85 | 1.895 / 42.601 | 54.7 / 79.1 |
| 1000/s | can1 | 10000 | 4341 | 5659 | 10000 | 7.575 | 6528.81 | 6828.07 | 6859.45 | 2.077 / 29.032 | 54.7 / 79.1 |
| 2000/s | can0 | 20000 | 20000 | 0 | 21538 | 7.215 | 11.638 | 123.497 | 198.493 | – | 59.8 / 77.4 |
| 2000/s | can1 | 20000 | 20000 | 0 | 21914 | 7.359 | 11.81 | 123.785 | 198.318 | – | 59.8 / 77.4 |
| bus max | can0 | 86028 | 54007 | 32021 | 54007 | 60.11 | 71.154 | 79.656 | 99.438 | – | 81.4 / 96 |
| bus max | can1 | 54242 | 54242 | 0 | 54242 | 44.019 | 54.167 | 62.977 | 82.64 | – | 81.4 / 96 |

#### After, power save on: WebSocket → CAN

| Rate per bus | Bus | Sent | Received | Lost | Pi kernel count | p50 ms | p90 ms | p99 ms | max ms | Pi-internal p50 / p99 ms | dash CPU mean / max % |
|---|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| 10/s | can0 | 100 | 100 | 0 | 194 | 12.787 | 16.784 | 19.615 | 19.615 | – | 3.2 / 4.1 |
| 10/s | can1 | 100 | 100 | 0 | 194 | 13.017 | 17.48 | 19.556 | 19.556 | – | 3.2 / 4.1 |
| 100/s | can0 | 1000 | 1000 | 0 | 1000 | 9.566 | 13.913 | 106.653 | 194.265 | – | 7.2 / 9 |
| 100/s | can1 | 1000 | 1000 | 0 | 1000 | 10.188 | 14.773 | 105.821 | 194.102 | – | 7.2 / 9 |
| 500/s | can0 | 5000 | 4517 | 483 | 4517 | 12.56 | 91.18 | 129.879 | 143.836 | – | 7.5 / 11 |
| 500/s | can1 | 5000 | 4517 | 483 | 4517 | 12.925 | 91.004 | 130.256 | 145.479 | – | 7.5 / 11 |
| 1000/s | can0 | 10000 | 9436 | 564 | 9919 | 15.142 | 42.011 | 4207.39 | 4300.81 | – | 8.2 / 25.9 |
| 1000/s | can1 | 10000 | 9449 | 551 | 9931 | 14.699 | 35.768 | 4223.86 | 4303.89 | – | 8.2 / 25.9 |

#### After, power save off: CAN → WebSocket

| Rate per bus | Bus | Sent | Received | Lost | Pi kernel count | p50 ms | p90 ms | p99 ms | max ms | Pi-internal p50 / p99 ms | dash CPU mean / max % |
|---|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| 100/s | can0 | 1000 | 1000 | 0 | 1114 | 5.339 | 6.278 | 84.255 | 125.702 | 1.292 / 1.906 | 10.1 / 14 |
| 100/s | can1 | 1000 | 1000 | 0 | 1117 | 5.356 | 6.365 | 84.005 | 125.588 | 1.546 / 2.239 | 10.1 / 14 |
| 500/s | can0 | 5000 | 5000 | 0 | 5537 | 5.949 | 10.272 | 123.259 | 210.171 | 1.718 / 7.123 | 43.6 / 66.2 |
| 500/s | can1 | 5000 | 5000 | 0 | 5585 | 5.993 | 10.206 | 123 | 209.874 | 1.885 / 7.084 | 43.6 / 66.2 |
| 1000/s | can0 | 10000 | 10000 | 0 | 10858 | 6.876 | 11.393 | 127.756 | 198.993 | 6.074 / 15.653 | 53.8 / 68.8 |
| 1000/s | can1 | 10000 | 10000 | 0 | 10987 | 6.955 | 11.428 | 127.418 | 199.391 | 6.197 / 15.701 | 53.8 / 68.8 |
| 2000/s | can0 | 20000 | 20000 | 0 | 20000 | 7.45 | 10.385 | 52.673 | 126.769 | – | 66 / 80.6 |
| 2000/s | can1 | 20000 | 20000 | 0 | 20199 | 7.565 | 10.551 | 51.912 | 126.471 | – | 66 / 80.6 |
| bus max | can0 | 87202 | 52712 | 34490 | 52717 | 60.39 | 73.411 | 310.705 | 349.341 | – | 75.4 / 100.7 |
| bus max | can1 | 53921 | 53921 | 0 | 53926 | 44.383 | 56.849 | 282.635 | 326.959 | – | 75.4 / 100.7 |

#### After, power save off: WebSocket → CAN

| Rate per bus | Bus | Sent | Received | Lost | Pi kernel count | p50 ms | p90 ms | p99 ms | max ms | Pi-internal p50 / p99 ms | dash CPU mean / max % |
|---|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| 10/s | can0 | 100 | 100 | 0 | 112 | 2019.4 | 6004.29 | 6881.31 | 6881.31 | – | 2.8 / 5 |
| 10/s | can1 | 100 | 100 | 0 | 113 | 2019.04 | 6003.72 | 6881.24 | 6881.24 | – | 2.8 / 5 |
| 100/s | can0 | 1000 | 1000 | 0 | 1088 | 9.396 | 13.726 | 18.678 | 74.671 | – | 7 / 9 |
| 100/s | can1 | 1000 | 1000 | 0 | 1088 | 10.083 | 14.396 | 18.46 | 74.586 | – | 7 / 9 |
| 500/s | can0 | 5000 | 5000 | 0 | 5194 | 10.279 | 14.042 | 98.364 | 166.774 | – | 9.1 / 11.9 |
| 500/s | can1 | 5000 | 5000 | 0 | 5194 | 10.383 | 14.858 | 99.61 | 168.752 | – | 9.1 / 11.9 |
| 1000/s | can0 | 10000 | 10000 | 0 | 10000 | 10 | 13.513 | 20.384 | 87.542 | – | 9.6 / 13 |
| 1000/s | can1 | 10000 | 10000 | 0 | 10000 | 10.005 | 13.632 | 20.319 | 87.444 | – | 9.6 / 13 |

#### Mixed, transmit ID 0x7B0: CAN → WebSocket

| Receive rate per bus | Bus | Sent | Received | Lost | Pi kernel count | p50 ms | p90 ms | p99 ms | max ms | Pi-internal p50 / p99 ms | dash CPU mean / max % |
|---|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| 100/s | can0 | 1000 | 1000 | 0 | 2288 | 5.521 | 8.556 | 99.947 | 120.631 | 1.636 / 3.18 | 17.1 / 21.9 |
| 100/s | can1 | 1000 | 1000 | 0 | 1247 | 5.709 | 8.831 | 96.922 | 119.231 | 1.777 / 3.088 | 17.1 / 21.9 |
| 500/s | can0 | 5000 | 5000 | 0 | 6812 | 6.654 | 26.584 | 105.587 | 120.313 | 1.754 / 6.396 | 48.1 / 64.7 |
| 500/s | can1 | 5000 | 5000 | 0 | 5778 | 6.84 | 26.513 | 106.387 | 121.838 | 1.895 / 6.583 | 48.1 / 64.7 |
| 1000/s | can0 | 10000 | 10000 | 0 | 11757 | 7.996 | 68.141 | 140.169 | 220.911 | 6.211 / 16.649 | 62.3 / 76 |
| 1000/s | can1 | 10000 | 10000 | 0 | 10915 | 8.06 | 68.019 | 140.316 | 220.465 | 6.244 / 16.706 | 62.3 / 76 |
| 2000/s | can0 | 20000 | 20000 | 0 | 25689 | 8.628 | 48.099 | 112.192 | 124.236 | – | 62.6 / 83.8 |
| 2000/s | can1 | 20000 | 20000 | 0 | 25145 | 8.715 | 48.459 | 112.464 | 124.788 | – | 62.6 / 83.8 |
| bus max | can0 | 73133 | 52101 | 21032 | 53019 | 53.523 | 80.249 | 167.279 | 199.976 | – | 83.1 / 95 |
| bus max | can1 | 52726 | 52726 | 0 | 52726 | 45.609 | 59.738 | 158.411 | 178.952 | – | 83.1 / 95 |

#### Mixed, transmit ID 0x7B0: WebSocket → CAN

| Receive rate per bus | Bus | Sent | Received | Lost | Pi kernel count | p50 ms | p90 ms | p99 ms | max ms | Pi-internal p50 / p99 ms | dash CPU mean / max % |
|---|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| 100/s | can0 | 1000 | 1000 | 0 | 2288 | 12.408 | 21.788 | 23.411 | 33.5 | – | 17.1 / 21.9 |
| 500/s | can0 | 1000 | 1000 | 0 | 6812 | 5.574 | 9.905 | 31.478 | 58.105 | – | 48.1 / 64.7 |
| 1000/s | can0 | 1000 | 1000 | 0 | 11757 | 5.407 | 7.726 | 22.092 | 53.359 | – | 62.3 / 76 |
| 2000/s | can0 | 1000 | 1000 | 0 | 25689 | 5.997 | 8.822 | 34.378 | 87.744 | – | 62.6 / 83.8 |
| bus max | can0 | 1000 | 918 | 82 | 53019 | 392.942 | 1096.28 | 1350.94 | 1745.34 | – | 83.1 / 95 |

#### Mixed, transmit ID 0x100: CAN → WebSocket

| Receive rate per bus | Bus | Sent | Received | Lost | Pi kernel count | p50 ms | p90 ms | p99 ms | max ms | Pi-internal p50 / p99 ms | dash CPU mean / max % |
|---|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| 100/s | can0 | 1000 | 1000 | 0 | 2377 | 5.681 | 11.248 | 134.879 | 223.487 | 1.565 / 2.942 | 17.1 / 21.9 |
| 100/s | can1 | 1000 | 1000 | 0 | 1321 | 6.094 | 11.453 | 144.515 | 232.914 | 1.821 / 3.029 | 17.1 / 21.9 |
| 500/s | can0 | 5000 | 5000 | 0 | 7061 | 6.289 | 55.175 | 162.899 | 218.875 | 1.928 / 7.371 | 47.3 / 64.2 |
| 500/s | can1 | 5000 | 5000 | 0 | 5989 | 6.429 | 55.494 | 164.501 | 220.538 | 2.018 / 7.389 | 47.3 / 64.2 |
| 1000/s | can0 | 10000 | 10000 | 0 | 12483 | 7.685 | 55.859 | 142.399 | 219.398 | 7.083 / 17.842 | 62.2 / 75.9 |
| 1000/s | can1 | 10000 | 10000 | 0 | 11560 | 7.706 | 55.993 | 142.201 | 219.352 | 7.117 / 17.881 | 62.2 / 75.9 |
| 2000/s | can0 | 20000 | 20000 | 0 | 25954 | 8.271 | 49.992 | 171.574 | 217.09 | – | 64.9 / 83.6 |
| 2000/s | can1 | 20000 | 20000 | 0 | 25746 | 8.361 | 50.435 | 172.211 | 217.299 | – | 64.9 / 83.6 |
| bus max | can0 | 75963 | 51283 | 24680 | 52283 | 57.31 | 77.866 | 224.455 | 251.485 | – | 80.1 / 95.6 |
| bus max | can1 | 52753 | 52753 | 0 | 52753 | 45.057 | 60.07 | 196.096 | 231.787 | – | 80.1 / 95.6 |

#### Mixed, transmit ID 0x100: WebSocket → CAN

| Receive rate per bus | Bus | Sent | Received | Lost | Pi kernel count | p50 ms | p90 ms | p99 ms | max ms | Pi-internal p50 / p99 ms | dash CPU mean / max % |
|---|---|--:|--:|--:|--:|--:|--:|--:|--:|--:|--:|
| 100/s | can0 | 1000 | 999 | 1 | 2377 | 12.534 | 12.899 | 22.403 | 72.934 | – | 17.1 / 21.9 |
| 500/s | can0 | 1000 | 1000 | 0 | 7061 | 5.417 | 7.628 | 37.368 | 80.659 | – | 47.3 / 64.2 |
| 1000/s | can0 | 1000 | 1000 | 0 | 12483 | 5.445 | 7.582 | 14.929 | 37.431 | – | 62.2 / 75.9 |
| 2000/s | can0 | 1000 | 999 | 1 | 25954 | 5.839 | 9.025 | 72.18 | 95.614 | – | 64.9 / 83.6 |
| bus max | can0 | 1000 | 1000 | 0 | 52283 | 8.265 | 13.019 | 126.156 | 214.301 | – | 80.1 / 95.6 |

