//! WebSocket bridge for the CAN manager.
//!
//! One thread owns the listener and every client; handshakes run on
//! short-lived threads of their own. It talks to the CAN manager over two
//! channels: received frames come in on one, frames to transmit go out on the
//! other, with a wakeup socket so the CAN manager sends them right away. The CAN
//! manager owns the sockets and does all CAN I/O.
//!
//! Server -> client, one text message per received frame:
//! `{"bus":"can0","timestamp":1.5,"id":291,"extended":false,"remote":false,
//!   "error":false,"data":"0102","decoded":{"name":"Msg","signals":{"Sig":1.0}}}`
//!
//! Client -> server, to transmit a data frame:
//! `{"bus":"can0","id":291,"extended":false,"data":"0102"}`

use can_decode::DecodedMessage;
use serde::Deserialize;
use serde_json::json;
use socketcan::{CanDataFrame, CanFrame, EmbeddedFrame, ExtendedId, Frame, Id, StandardId};
use std::{
    collections::HashMap,
    env, io,
    io::Write,
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    os::unix::net::UnixStream,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError},
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tungstenite::{Error as WsError, Message, Utf8Bytes, WebSocket, protocol::WebSocketConfig};

const QUEUE_SIZE: usize = 1024;
const MAX_CLIENTS: usize = 16;
const TICK: Duration = Duration::from_millis(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);

/// A frame the CAN manager received, on its way to clients.
pub struct RxFrame {
    pub bus: &'static str,
    pub timestamp: SystemTime,
    pub frame: CanFrame,
    pub decoded: Option<DecodedMessage>,
}

/// A frame a client asked the CAN manager to transmit.
pub struct TxFrame {
    pub bus: String,
    pub frame: CanDataFrame,
}

/// The CAN manager's end of the two channels.
pub struct CanLink {
    pub to_ws: SyncSender<RxFrame>,
    pub from_ws: Receiver<TxFrame>,
    /// Becomes readable when `from_ws` has new frames, so the CAN manager can
    /// poll it next to the CAN sockets. Non-blocking; drain it before `from_ws`.
    pub wake: UnixStream,
}

/// Starts the WebSocket thread if `TREV_CAN_WS_PORT` is set.
/// `TREV_CAN_WS_HOST` sets the bind address (default 127.0.0.1).
pub fn start() -> io::Result<Option<(JoinHandle<()>, CanLink)>> {
    let Ok(port) = env::var("TREV_CAN_WS_PORT") else {
        return Ok(None);
    };
    let port: u16 = port.parse().map_err(|_| invalid("TREV_CAN_WS_PORT"))?;
    let host: IpAddr = env::var("TREV_CAN_WS_HOST")
        .as_deref()
        .unwrap_or("127.0.0.1")
        .parse()
        .map_err(|_| invalid("TREV_CAN_WS_HOST"))?;

    let listener = TcpListener::bind(SocketAddr::new(host, port))?;
    listener.set_nonblocking(true)?;
    eprintln!("CAN WebSocket listening at ws://{}", listener.local_addr()?);

    let (to_ws, from_can) = mpsc::sync_channel(QUEUE_SIZE);
    let (to_can, from_ws) = mpsc::sync_channel(QUEUE_SIZE);
    let (wake, notify) = UnixStream::pair()?;
    wake.set_nonblocking(true)?;
    notify.set_nonblocking(true)?;
    let thread = thread::Builder::new()
        .name("can-websocket".into())
        .spawn(move || run(listener, from_can, to_can, notify))?;
    let link = CanLink {
        to_ws,
        from_ws,
        wake,
    };
    Ok(Some((thread, link)))
}

fn invalid(key: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("{key} is invalid"))
}

fn run(
    listener: TcpListener,
    from_can: Receiver<RxFrame>,
    to_can: SyncSender<TxFrame>,
    mut notify: UnixStream,
) {
    let mut clients: Vec<WebSocket<TcpStream>> = Vec::new();
    // Handshakes run on short-lived threads so a slow client can't stall the
    // others. Each thread sends back its result, success or not.
    let (handshake_done, handshakes) = mpsc::channel();
    let mut pending = 0;
    loop {
        while clients.len() + pending < MAX_CLIENTS {
            match listener.accept() {
                Ok((tcp, _)) => pending += spawn_handshake(tcp, handshake_done.clone()),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => {
                    eprintln!("CAN WebSocket accept failed: {err}");
                    break;
                }
            }
        }

        for ws in handshakes.try_iter() {
            pending -= 1;
            clients.extend(ws);
        }

        let mut queued = false;
        clients.retain_mut(|ws| read_client(ws, &to_can, &mut queued));
        if queued {
            // A full buffer already holds an unread wakeup, so WouldBlock is fine.
            let _ = notify.write(&[1]);
        }

        // Wait for frames from the CAN manager, then send everything queued.
        let first = match from_can.recv_timeout(TICK) {
            Ok(frame) => Some(frame),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        for frame in first.into_iter().chain(from_can.try_iter()) {
            if clients.is_empty() {
                continue;
            }
            let text = Utf8Bytes::from(encode(&frame));
            clients.retain_mut(|ws| write_client(ws, Message::Text(text.clone())));
        }
        clients.retain_mut(|ws| ok_or_would_block(ws.flush()));
    }
}

/// Returns 1 if the handshake thread started, so the caller can count it.
fn spawn_handshake(tcp: TcpStream, done: Sender<Option<WebSocket<TcpStream>>>) -> usize {
    let spawned = thread::Builder::new()
        .name("can-ws-handshake".into())
        .spawn(move || {
            let _ = done.send(handshake(tcp));
        });
    usize::from(spawned.is_ok())
}

fn handshake(tcp: TcpStream) -> Option<WebSocket<TcpStream>> {
    // Blocking handshake with a short timeout, then non-blocking from then on.
    tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).ok()?;
    tcp.set_write_timeout(Some(HANDSHAKE_TIMEOUT)).ok()?;
    tcp.set_nodelay(true).ok()?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(1024))
        .max_frame_size(Some(1024))
        .max_write_buffer_size(256 * 1024);
    let ws = tungstenite::accept_with_config(tcp, Some(config)).ok()?;
    ws.get_ref().set_nonblocking(true).ok()?;
    Some(ws)
}

/// Returns false when the client should be dropped. Sets `queued` when a
/// frame was passed to the CAN manager.
fn read_client(
    ws: &mut WebSocket<TcpStream>,
    to_can: &SyncSender<TxFrame>,
    queued: &mut bool,
) -> bool {
    loop {
        let reply = match ws.read() {
            Ok(Message::Text(text)) => match parse_tx(&text) {
                Ok(frame) => match to_can.try_send(frame) {
                    Ok(()) => {
                        *queued = true;
                        continue;
                    }
                    Err(TrySendError::Full(_)) => "busy",
                    Err(TrySendError::Disconnected(_)) => "can_stopped",
                },
                Err(err) => err,
            },
            Ok(Message::Close(_)) => {
                // Tungstenite queued the close reply; send it before dropping.
                let _ = ws.flush();
                return false;
            }
            Ok(_) => continue,
            Err(WsError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => return true,
            Err(_) => return false,
        };
        if !write_client(ws, Message::text(json!({ "error": reply }).to_string())) {
            return false;
        }
    }
}

/// Queues a message. A slow client skips messages instead of stalling others.
fn write_client(ws: &mut WebSocket<TcpStream>, message: Message) -> bool {
    match ws.write(message) {
        Err(WsError::WriteBufferFull(_)) => true,
        result => ok_or_would_block(result),
    }
}

fn ok_or_would_block(result: tungstenite::Result<()>) -> bool {
    match result {
        Ok(()) => true,
        Err(WsError::Io(err)) => err.kind() == io::ErrorKind::WouldBlock,
        Err(_) => false,
    }
}

fn encode(rx: &RxFrame) -> String {
    let frame = &rx.frame;
    let decoded = rx.decoded.as_ref().map(|message| {
        let signals: HashMap<_, _> = message
            .signals
            .iter()
            .map(|(name, signal)| (name, signal.value.physical))
            .collect();
        json!({ "name": message.name, "signals": signals })
    });
    let id = match frame {
        CanFrame::Error(err) => err.error_bits(),
        _ => frame.raw_id(),
    };
    let data = if frame.is_remote_frame() {
        String::new()
    } else {
        hex::encode(frame.data())
    };
    json!({
        "bus": rx.bus,
        "timestamp": rx.timestamp.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64(),
        "id": id,
        "extended": frame.is_extended(),
        "remote": frame.is_remote_frame(),
        "error": matches!(frame, CanFrame::Error(_)),
        "data": data,
        "decoded": decoded,
    })
    .to_string()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TxRequest {
    bus: String,
    id: u32,
    extended: bool,
    data: String,
}

fn parse_tx(text: &str) -> Result<TxFrame, &'static str> {
    let request: TxRequest = serde_json::from_str(text).map_err(|_| "invalid_request")?;
    let id = if request.extended {
        ExtendedId::new(request.id).map(Id::from)
    } else {
        u16::try_from(request.id)
            .ok()
            .and_then(StandardId::new)
            .map(Id::from)
    }
    .ok_or("invalid_id")?;
    let data = hex::decode(&request.data).map_err(|_| "invalid_data")?;
    let frame = CanDataFrame::new(id, &data).ok_or("invalid_data")?;
    Ok(TxFrame {
        bus: request.bus,
        frame,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_frame() {
        let tx = parse_tx(r#"{"bus":"can0","id":291,"extended":false,"data":"0102"}"#).unwrap();
        assert_eq!(tx.bus, "can0");
        assert_eq!(tx.frame.raw_id(), 291);
        assert_eq!(tx.frame.data(), [1, 2]);
    }

    #[test]
    fn rejects_bad_requests() {
        let parse = |text| parse_tx(text).err();
        assert_eq!(
            parse(r#"{"bus":"can0","id":2048,"extended":false,"data":""}"#),
            Some("invalid_id")
        );
        assert_eq!(
            parse(r#"{"bus":"can0","id":1,"extended":false,"data":"001122334455667788"}"#),
            Some("invalid_data")
        );
        assert_eq!(parse("{}"), Some("invalid_request"));
    }
}
