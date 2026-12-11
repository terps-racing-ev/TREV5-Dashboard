//! WebSocket bridge on a Linux virtual CAN bus.
//!
//! ```sh
//! sudo modprobe vcan
//! sudo ip link add dev vcan0 type vcan
//! sudo ip link set up dev vcan0
//! TREV_CAN_WS_PORT=8765 cargo run --example can_websocket -- /tmp/config.json
//! ```
//!
//! Connect to `ws://127.0.0.1:8765` and send
//! `{"bus":"vcan0","id":291,"extended":false,"data":"0102"}`.
//! Frames on vcan0 (for example from `cansend vcan0 123#0102`) reach every client.
//!
//! Config clients connect to `ws://127.0.0.1:8765/config`. Uploads replace the
//! config file given as the argument (default `config/config.json`), so pass a
//! copy. This example has no UI, so it only logs each reload.

#[cfg(target_os = "linux")]
slint::include_modules!();

#[cfg(target_os = "linux")]
#[path = "../src/can_websocket.rs"]
mod can_websocket;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../src/config.rs"]
mod config;
#[cfg(target_os = "linux")]
#[path = "../src/config_websocket.rs"]
mod config_websocket;

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use socketcan::{CanSocket, Socket};
    use std::{
        io,
        path::PathBuf,
        time::{Duration, SystemTime},
    };

    const BUS: &str = "vcan0";
    let path = std::env::args_os()
        .nth(1)
        .map_or_else(|| PathBuf::from(config::DEFAULT_CONFIG_PATH), PathBuf::from);
    let document = config::Config::read_document(&path)?;
    let socket = CanSocket::open(BUS)?;
    socket.set_read_timeout(Duration::from_millis(10))?;
    let Some((_thread, link)) = can_websocket::start(path, document)? else {
        return Err("Set TREV_CAN_WS_PORT to enable the bridge".into());
    };
    // This loop polls `from_ws` every 10 ms, so it doesn't need the wakeup socket.
    let can_websocket::CanLink {
        to_ws,
        from_ws,
        reload,
        wake: _wake,
    } = link;
    loop {
        for tx in from_ws.try_iter().filter(|tx| tx.bus == BUS) {
            if let Err(err) = socket.write_frame(&tx.frame) {
                eprintln!("transmit failed: {err}");
            }
        }
        for reload in reload.try_iter() {
            let signals = reload.dashboard.signal_gauges().len();
            eprintln!("reload: new dashboard with {signals} signal gauges");
        }
        match socket.read_frame() {
            Ok(frame) => {
                let _ = to_ws.try_send(can_websocket::RxFrame {
                    bus: BUS,
                    timestamp: SystemTime::now(),
                    frame,
                    decoded: None,
                });
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(err) => return Err(err.into()),
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("This SocketCAN WebSocket example requires Linux and vcan0.");
    std::process::ExitCode::FAILURE
}
