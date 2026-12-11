# TREV5 Dashboard

A Rust and Slint dashboard for the TREV Raspberry Pi. The Pi working checkout is
`~/TREV5-Dashboard`.

## Usage

From the repository root, run the dashboard with the default configuration:

```sh
cargo run --release --locked
```

Run the dashboard from the repository root so it can find `config/config.json`
and its sibling `dbc_catalog.json`. Pass a different configuration with
`cargo run --release --locked -- path/to/config.json`.

On Linux, the dashboard uses Slint's LinuxKMS software renderer and configures
`can0` and `can1` at 500 kbit/s, with a transmit queue of 100 frames, on
startup. Both interfaces must exist, `ip` (iproute2) must be installed, and the
process needs permission to configure them.

### CAN WebSocket bridge

Set `TREV_CAN_WS_PORT` (for example `8765`) to start the bridge, then connect to
`ws://<dashboard-address>:<port>`. `TREV_CAN_WS_HOST` sets the bind address and
defaults to `127.0.0.1`. Set it to `0.0.0.0` or the dashboard's IP address to
accept connections from other machines.

Any client that can connect can transmit on both buses, and there is no
authentication. Only expose the bridge on a network you trust.

The bridge is one `can-websocket` thread with three channels to the CAN manager
(`can-rx`). The CAN manager sends every received frame to the bridge, and the
bridge sends transmit requests and new dashboards back. A wakeup socket makes
the CAN manager handle them right away. The CAN manager owns both CAN sockets
and does all CAN I/O.

Each received frame reaches every client as one text message:

```json
{"bus":"can0","timestamp":1796964176.37,"id":291,"extended":false,"remote":false,
 "error":false,"data":"0102","decoded":{"name":"Msg","signals":{"Sig":1.0}}}
```

`timestamp` is Unix time in seconds, from when the CAN manager read the frame.
`decoded` is `null` when no DBC describes the ID.

To transmit a data frame, send:

```json
{"bus":"can0","id":291,"extended":false,"data":"0102"}
```

`data` is up to 8 bytes in hex. A request the bridge can't accept gets a reply
`{"error":"..."}`:
- `invalid_request`: not this JSON shape
- `invalid_id`: the ID doesn't fit a standard or extended ID
- `invalid_data`: bad hex, or more than 8 bytes
- `busy`: the bridge's 1024-request queue to the CAN manager is full
- `can_stopped`: the CAN manager isn't running

Accepted requests get no reply. If the CAN transmit queue is full, the frame is
dropped and logged as `WebSocket transmit failed`.

Limits:
- **Clients:** up to 16. Each one has 3 seconds to finish the WebSocket handshake.
- **Message size:** incoming messages are limited to 1 KB.
- **Slow clients:** a client that falls more than 256 KB behind skips frames
  until it catches up. Other clients aren't affected.
- **CAN manager to bridge:** frames are queued up to 1024 deep. If the bridge
  falls behind, newer frames are dropped.

The CAN stream answers on `/` and `/can`. Other paths get HTTP 404, except
`/config`.

### Live config and dashboard switching

Clients on `ws://<dashboard-address>:<port>/config` can read the config, upload
a new one, and switch the active dashboard without restarting the dashboard.
They share the port and the 16-client limit with the CAN stream, but don't
receive CAN frames.

Every request is a JSON text message with a `type`. `req` is optional, and any
JSON value in it comes back in the reply.

```json
{"type":"get_config","req":1}
{"type":"put_config","req":2,"base_revision":7,"config":{"active_dashboard_id":"...","dashboards":[...]}}
{"type":"set_active_dashboard","req":3,"id":"dash-1779601525114-84301"}
```

- `get_config` replies `{"type":"config","req":1,"revision":7,"config":{...}}`.
- `put_config` replaces the whole config file. `base_revision` is optional.
  When set, the upload is refused if another change landed since that revision.
- `set_active_dashboard` changes `active_dashboard_id` and saves it.

Changes reply once they are saved and handed to the CAN manager:

```json
{"type":"result","req":2,"ok":true,"revision":8}
{"type":"result","req":2,"ok":false,"error":"invalid_config","detail":"active_dashboard_id does not match a dashboard"}
```

Every config client, including the sender, then gets
`{"type":"config_changed","revision":8,"active_dashboard_id":"..."}`.
`revision` counts changes since the dashboard started.

Errors:
- `invalid_request`: not JSON, or not one of the requests above
- `invalid_config`: the config doesn't parse, `active_dashboard_id` matches no
  dashboard, dashboard IDs repeat, a display size isn't positive, or a gauge
  `type` isn't `SimpleGauge`, `UnsignedLinearGauge` or `SignedLinearGauge`
- `unknown_dashboard`: `set_active_dashboard` named a dashboard that isn't in
  the config
- `conflict`: `base_revision` isn't the current revision
- `dbc_change_unsupported`: the upload changes `can_dbcs`. DBCs only load at
  startup.
- `busy`: another change is still being applied
- `save_failed`: the config file couldn't be written
- `can_stopped`: the file was saved, but the CAN manager isn't running to show it

The config is written to a temporary file next to it, synced, and renamed over
the original, so a power cut leaves either the old or the new file. Fields the
dashboard doesn't use, such as `brightness` and dashboard names, are kept as
uploaded. Messages on `/config` can be up to 1 MB.

After a switch or upload, every gauge on the new dashboard starts stale and
shows its value once its signal arrives again. The CAN manager swaps its signal
map and the UI together, so values never land on the wrong gauge.

## Cross-build in WSL

From Ubuntu under WSL, open your checkout of this repository. Install the
AArch64 GNU linker and add Rust's target for the 64-bit Raspberry Pi OS.

```sh
sudo apt-get install gcc-aarch64-linux-gnu pkg-config
rustup target add aarch64-unknown-linux-gnu
```

The build links against fontconfig. The Pi keeps its own `libfontconfig.so.1`
in `target/aarch64-unknown-linux-gnu/release/lib/` of the Pi checkout. Copy that
file into a small sysroot, and add a `pkg-config` file for it:

```sh
SYSROOT=~/pi-sysroot
LIBDIR=$SYSROOT/usr/lib/aarch64-linux-gnu
mkdir -p $LIBDIR/pkgconfig
scp trevor@<pi-address>:TREV5-Dashboard/target/aarch64-unknown-linux-gnu/release/lib/libfontconfig.so.1 $LIBDIR/
ln -sf libfontconfig.so.1 $LIBDIR/libfontconfig.so
cat > $LIBDIR/pkgconfig/fontconfig.pc <<'EOF'
prefix=/usr
libdir=${prefix}/lib/aarch64-linux-gnu
includedir=${prefix}/include
Name: Fontconfig
Description: Font configuration
Version: 2.15.0
Libs: -L${libdir} -lfontconfig
Cflags: -I${includedir}
EOF
```

Then build. The `rpath` makes the binary find `lib/libfontconfig.so.1` next to
itself on the Pi.

```sh
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
export PKG_CONFIG_ALLOW_CROSS=1
export PKG_CONFIG_SYSROOT_DIR_aarch64_unknown_linux_gnu=$HOME/pi-sysroot
export PKG_CONFIG_LIBDIR_aarch64_unknown_linux_gnu=$HOME/pi-sysroot/usr/lib/aarch64-linux-gnu/pkgconfig
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS='-C link-arg=-Wl,--allow-shlib-undefined -C link-arg=-Wl,-rpath,$ORIGIN/lib'
cargo build --release --locked --target aarch64-unknown-linux-gnu --bin dash
```

If you change the `.pc` file after a failed build, run
`cargo clean -p yeslogic-fontconfig-sys --release --target aarch64-unknown-linux-gnu`
first. Cargo caches the old `pkg-config` result.

## Deploy to the Pi

Copy the binary next to the Pi's bundled `lib/` directory, then run it from the
checkout so it can find `config/`. Replace `<pi-address>` with the Pi's hostname
or IP address on your network.

```sh
scp target/aarch64-unknown-linux-gnu/release/dash \
  trevor@<pi-address>:TREV5-Dashboard/target/aarch64-unknown-linux-gnu/release/dash
ssh trevor@<pi-address>
cd ~/TREV5-Dashboard
sudo SLINT_BACKEND=linuxkms-software SLINT_DRM_MODE=800x600 \
  FONTCONFIG_FILE=$PWD/target/aarch64-unknown-linux-gnu/release/fonts.conf \
  TREV_CAN_WS_PORT=8765 TREV_CAN_WS_HOST=0.0.0.0 \
  target/aarch64-unknown-linux-gnu/release/dash
```

Stop any dashboard that is already running first. Only one process can
configure the CAN interfaces.

## WebSocket latency test

`tools/ws_latency/` measures latency and dropped frames through the bridge. It
needs a second Linux machine (the tester) with two CAN interfaces wired to the
dashboard's `can0` and `can1`. Both machines need Python 3 with `websockets`
(`python3-websockets` on Debian).

On the tester, bring both interfaces up at 500 kbit/s:

```sh
sudo ip link set can0 type can bitrate 500000
sudo ip link set can0 txqueuelen 1000 up
sudo ip link set can1 type can bitrate 500000
sudo ip link set can1 txqueuelen 1000 up
```

Start the dashboard with the bridge on `0.0.0.0`, then optionally start the
probe on the Pi. The probe measures time spent inside the Pi, and records the
dashboard's CPU use and CAN counters:

```sh
sudo python3 pi_probe.py --pid "$(pgrep -x dash)" --seconds 200 --out probe.json
```

On the tester, run the suite. It sends numbered frames on both buses at
100/500/1000/2000 frames/s and at the bus maximum, watching for them on the
WebSocket. Then it sends transmit requests over the WebSocket at 10/100/500/1000
per bus and watches for them on CAN.

```sh
python3 trevie_test.py --url ws://<pi-address>:8765 --out results.json
```

Add `--mode mixed` to test both directions at once: transmit requests at a
constant `--tx-rate` on `--tx-bus`, while the receive rates scale up on both
buses. `--tx-id` sets the transmit ID. CAN arbitration favors lower IDs, so at
bus max an ID below `0x7A0` keeps the transmits from being starved.

Rename the files to `results_<name>.json` and `probe_<name>.json` in one folder.
Then summarize the runs and print Markdown tables of every run:

```sh
python3 analyze.py out <name>...
python3 report.py out/summary.json <name>="Title"...
```

`out/` is ignored by Git. The latest results are in
[`docs/websocket-latency.md`](docs/websocket-latency.md).

`handshake_test.py ws://<pi-address>:8765 50` checks handshakes and close
replies. `peek.py` prints messages as they arrive. Run on the Pi, it also shows
the delay inside the bridge.

The Python probe falls behind above about 1000 frames/s per bus. Above that,
trust the tester's numbers and the Pi's kernel counters instead.
