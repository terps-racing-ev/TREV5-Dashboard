# Dashboard

## Runtime dashboard

```bash
python -m app.main
```

Runtime configuration now lives in `config/config.json`; DBC files live in `config/`.
Per-bus DBC selection now lives in `config/dbc_catalog.json`. The editor can upload multiple DBC files for each CAN bus, enable or disable them individually, and assign numeric priorities. Higher priority files win when the same frame exists in more than one active DBC.
Simulation is off by default. To force the old demo behavior, start the app with `TREV_SIM_MODE=1 python -m app.main`.

### CAN WebSocket stream

Set `TREV_CAN_WS_PORT` to enable the read-only stream. Set `TREV_CAN_WS_HOST` to the dashboard's address on the trusted network used by the client. It defaults to `127.0.0.1`. Clients on the bound network can read the stream without credentials.

```bash
TREV_CAN_WS_HOST=<dashboard-ip> TREV_CAN_WS_PORT=8765 python -m app.main
```

Connect to `ws://<dashboard-ip>:8765/ws/can`. The stream carries classic CAN data frames. Each `can.frame` JSON object includes the bus, receive timestamp in Unix seconds, numeric arbitration `id`, `dlc`, hex `data`, and an `extended` flag for 29-bit identifiers. When the active DBC for the bus can decode the frame, `decoded` contains the DBC message `name`, scaled `signals`, and enum `choices`. Otherwise `decoded` is `null` and the raw frame is still available.

Connections without query parameters start with new frames. To resume after a disconnect, save the `stream_id` and `seq` of the last processed `can.frame`, then reconnect to `ws://<dashboard-ip>:8765/ws/can?stream_id=<stream_id>&after=<seq>`. The dashboard replays retained frames with higher sequence numbers in order and continues with live traffic. One history is shared across all connections and keeps five seconds of raw and decoded events, capped at 16,384 frames. If the client falls behind the available history, `can.dropped` reports the number of unavailable frames before replay continues. If the dashboard restarted or the requested sequence is ahead of the stream, `can.reset` includes a `reason` and the current `stream_id`, followed by the available history. Take the next resume cursor from a `can.frame` in that stream.

## Browser editor

Install Python and web dependencies, build the frontend once, then start the editor:

```bash
pip install -r requirements.txt
cd web
npm install
npm run build
cd ..
python web/dash_editor.py
```

Open `http://<raspberry-pi-ip>:8000` from a laptop on the car network. The editor keeps changes in a draft until `Save` is pressed and renders previews through the real Pygame gauge code.
