//! WebSocket bridge on a Linux virtual CAN bus.
//!
//! ```sh
//! sudo modprobe vcan
//! sudo ip link add dev vcan0 type vcan
//! sudo ip link set up dev vcan0
//! TREV_CAN_WS_PORT=8765 cargo run --example can_websocket
//! ```
//!
//! Connect to `ws://127.0.0.1:8765` and send
//! `{"bus":"vcan0","id":291,"extended":false,"data":"0102"}`.
//! Frames on vcan0 (for example from `cansend vcan0 123#0102`) reach every client.

#[cfg(target_os = "linux")]
#[path = "../src/can_websocket.rs"]
mod can_websocket;

#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    use socketcan::{CanSocket, Socket};
    use std::{
        io,
        time::{Duration, SystemTime},
    };

    const BUS: &str = "vcan0";
    let socket = CanSocket::open(BUS)?;
    socket.set_read_timeout(Duration::from_millis(10))?;
    let Some((_thread, link)) = can_websocket::start()? else {
        return Err(io::Error::other(
            "Set TREV_CAN_WS_PORT to enable the bridge",
        ));
    };
    // This loop polls `from_ws` every 10 ms, so it doesn't need the wakeup socket.
    let can_websocket::CanLink {
        to_ws,
        from_ws,
        wake: _wake,
    } = link;
    loop {
        for tx in from_ws.try_iter().filter(|tx| tx.bus == BUS) {
            if let Err(err) = socket.write_frame(&tx.frame) {
                eprintln!("transmit failed: {err}");
            }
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
            Err(err) => return Err(err),
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("This SocketCAN WebSocket example requires Linux and vcan0.");
    std::process::ExitCode::FAILURE
}
