//! WebSocket bridge for the CAN manager.
//!
//! One thread owns the listener and every client; handshakes run on
//! short-lived threads of their own. It talks to the CAN manager over three
//! channels: received frames come in on one, frames to transmit and config
//! reloads go out on the others, with a wakeup socket so the CAN manager
//! handles them right away. The CAN manager owns the sockets and does all CAN I/O.
//!
//! Clients pick a protocol by path. `/config` is the config protocol in
//! `config_websocket`. Any other path is the CAN stream below.
//!
//! Server -> client, one text message per received frame:
//! `{"bus":"can0","timestamp":1.5,"id":291,"extended":false,"remote":false,
//!   "error":false,"data":"0102","decoded":{"name":"Msg","signals":{"Sig":1.0}}}`
//!
//! Client -> server, to transmit a data frame:
//! `{"bus":"can0","id":291,"extended":false,"data":"0102"}`

use crate::config_websocket::{self, ConfigServer, Reload};
use can_decode::DecodedMessage;
use serde::Deserialize;
use serde_json::{Value, json};
use socketcan::{CanDataFrame, CanFrame, EmbeddedFrame, ExtendedId, Frame, Id, StandardId};
use std::{
    collections::HashMap,
    env, io,
    io::Write,
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError},
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tungstenite::{
    Error as WsError, Message, Utf8Bytes, WebSocket,
    handshake::server::{ErrorResponse, Request, Response},
    http::StatusCode,
    protocol::WebSocketConfig,
};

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
    /// New dashboards from config clients. Drained after a wakeup, like `from_ws`.
    pub reload: Receiver<Reload>,
    /// Becomes readable when `from_ws` has new frames, so the CAN manager can
    /// poll it next to the CAN sockets. Non-blocking; drain it before `from_ws`.
    pub wake: UnixStream,
}

/// Which protocol a client asked for in its handshake path.
enum Route {
    Can,
    Config,
}

/// Starts the WebSocket thread if `TREV_CAN_WS_PORT` is set.
/// `TREV_CAN_WS_HOST` sets the bind address (default 127.0.0.1).
/// Config clients replace the file at `config_path`; `document` is its contents.
pub fn start(
    config_path: PathBuf,
    document: Value,
) -> io::Result<Option<(JoinHandle<()>, CanLink)>> {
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
    let (reload_to_can, reload) = mpsc::channel();
    let (wake, notify) = UnixStream::pair()?;
    wake.set_nonblocking(true)?;
    notify.set_nonblocking(true)?;
    let config = ConfigServer::new(config_path, document, reload_to_can);
    let thread = thread::Builder::new()
        .name("can-websocket".into())
        .spawn(move || run(listener, from_can, to_can, notify, config))?;
    let link = CanLink {
        to_ws,
        from_ws,
        reload,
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
    mut config: ConfigServer,
) {
    let mut clients: Vec<WebSocket<TcpStream>> = Vec::new();
    // Handshakes run on short-lived threads so a slow client can't stall the
    // others. Each thread sends back its result, success or not.
    let (handshake_done, handshakes) = mpsc::channel();
    let mut pending = 0;
    loop {
        while clients.len() + config.len() + pending < MAX_CLIENTS {
            match listener.accept() {
                Ok((tcp, _)) => pending += spawn_handshake(tcp, handshake_done.clone()),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => {
                    eprintln!("CAN WebSocket accept failed: {err}");
                    break;
                }
            }
        }

        for accepted in handshakes.try_iter() {
            pending -= 1;
            match accepted {
                Some((Route::Can, ws)) => clients.push(ws),
                Some((Route::Config, ws)) => config.add(ws),
                None => {}
            }
        }

        let mut queued = config.poll();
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
fn spawn_handshake(tcp: TcpStream, done: Sender<Option<(Route, WebSocket<TcpStream>)>>) -> usize {
    let spawned = thread::Builder::new()
        .name("can-ws-handshake".into())
        .spawn(move || {
            let _ = done.send(handshake(tcp));
        });
    usize::from(spawned.is_ok())
}

fn handshake(tcp: TcpStream) -> Option<(Route, WebSocket<TcpStream>)> {
    // Blocking handshake with a short timeout, then non-blocking from then on.
    tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).ok()?;
    tcp.set_write_timeout(Some(HANDSHAKE_TIMEOUT)).ok()?;
    tcp.set_nodelay(true).ok()?;
    let mut route = Route::Can;
    let pick_route = |request: &Request, response: Response| {
        route = route_for(request.uri().path())?;
        Ok(response)
    };
    let mut ws = tungstenite::accept_hdr(tcp, pick_route).ok()?;
    let config = match route {
        Route::Can => can_ws_config(),
        Route::Config => config_websocket::ws_config(),
    };
    ws.set_config(|current| *current = config);
    ws.get_ref().set_nonblocking(true).ok()?;
    Some((route, ws))
}

fn route_for(path: &str) -> Result<Route, ErrorResponse> {
    match path {
        "/config" => Ok(Route::Config),
        "/" | "/can" => Ok(Route::Can),
        _ => {
            let mut response = ErrorResponse::new(Some("unknown path\n".into()));
            *response.status_mut() = StatusCode::NOT_FOUND;
            Err(response)
        }
    }
}

fn can_ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(1024))
        .max_frame_size(Some(1024))
        .max_write_buffer_size(256 * 1024)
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

pub(crate) fn ok_or_would_block(result: tungstenite::Result<()>) -> bool {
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
    fn routes_by_path() {
        assert!(matches!(route_for("/"), Ok(Route::Can)));
        assert!(matches!(route_for("/can"), Ok(Route::Can)));
        assert!(matches!(route_for("/config"), Ok(Route::Config)));
        let response = route_for("/other").err().unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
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

    type Client = WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>;

    fn connect(port: u16, path: &str) -> tungstenite::Result<Client> {
        let (ws, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}{path}"))?;
        if let tungstenite::stream::MaybeTlsStream::Plain(tcp) = ws.get_ref() {
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        }
        Ok(ws)
    }

    fn request(ws: &mut Client, message: Value) {
        ws.send(Message::text(message.to_string())).unwrap();
    }

    /// Reads messages until one has the given `type`.
    fn next_of_type(ws: &mut Client, kind: &str) -> Value {
        loop {
            let text = ws.read().unwrap().into_text().unwrap();
            let message: Value = serde_json::from_str(&text).unwrap();
            if message["type"] == kind {
                return message;
            }
        }
    }

    #[test]
    fn config_clients_switch_and_upload_dashboards() {
        let dir = env::temp_dir().join(format!(
            "dash-ws-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let dashboard = |id: &str, bg: u8| {
            json!({"id": id, "name": id, "display": {"width": 800, "height": 480, "bg_color": [bg, bg, bg]},
                   "gauges": [{"type": "SimpleGauge", "label": "SPEED", "signal": "Speed",
                               "box_xywh": [0, 0, 10, 10], "min_val": 0, "max_val": 99}]})
        };
        let document = json!({
            "brightness": 100,
            "can_dbcs": {"can0": ["config/can0.dbc"]},
            "active_dashboard_id": "a",
            "dashboards": [dashboard("a", 0), dashboard("b", 9)],
        });

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (to_ws, from_can) = mpsc::sync_channel(QUEUE_SIZE);
        let (to_can, _from_ws) = mpsc::sync_channel(QUEUE_SIZE);
        let (reload_to_can, reload) = mpsc::channel();
        let (mut wake, notify) = UnixStream::pair().unwrap();
        notify.set_nonblocking(true).unwrap();
        let config = ConfigServer::new(path.clone(), document.clone(), reload_to_can);
        let server = thread::spawn(move || run(listener, from_can, to_can, notify, config));

        assert!(connect(port, "/nope").is_err());
        let mut ws = connect(port, "/config").unwrap();
        let mut watcher = connect(port, "/config").unwrap();
        let mut can = connect(port, "/").unwrap();

        request(&mut ws, json!({"type": "get_config", "req": 1}));
        let reply = next_of_type(&mut ws, "config");
        assert_eq!(reply["req"], 1);
        assert_eq!(reply["revision"], 0);
        assert_eq!(reply["config"], document);

        // Switching saves the file, reloads the CAN manager, wakes it, and
        // tells every config client.
        request(
            &mut ws,
            json!({"type": "set_active_dashboard", "req": "s", "id": "b"}),
        );
        let reply = next_of_type(&mut ws, "result");
        assert_eq!(
            reply,
            json!({"type": "result", "req": "s", "ok": true, "revision": 1})
        );
        let changed = next_of_type(&mut watcher, "config_changed");
        assert_eq!(changed["revision"], 1);
        assert_eq!(changed["active_dashboard_id"], "b");
        let reloaded = reload.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(reloaded.dashboard.display.bg_color, [9, 9, 9]);
        wake.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(io::Read::read(&mut wake, &mut [0; 8]).unwrap(), 1);
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["active_dashboard_id"], "b");
        assert_eq!(saved["brightness"], 100);

        request(
            &mut ws,
            json!({"type": "set_active_dashboard", "req": 2, "id": "zzz"}),
        );
        assert_eq!(
            next_of_type(&mut ws, "result")["error"],
            "unknown_dashboard"
        );

        // An upload based on an old revision is refused.
        let mut upload = document.clone();
        upload["dashboards"][0]["gauges"] = json!([]);
        request(
            &mut ws,
            json!({"type": "put_config", "req": 3, "base_revision": 0, "config": upload}),
        );
        assert_eq!(next_of_type(&mut ws, "result")["error"], "conflict");

        request(
            &mut ws,
            json!({"type": "put_config", "req": 4, "base_revision": 1, "config": upload}),
        );
        let reply = next_of_type(&mut ws, "result");
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["revision"], 2);
        let reloaded = reload.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(reloaded.dashboard.signal_gauges().is_empty());

        let mut invalid = upload.clone();
        invalid["active_dashboard_id"] = json!("zzz");
        request(
            &mut ws,
            json!({"type": "put_config", "req": 5, "config": invalid}),
        );
        let reply = next_of_type(&mut ws, "result");
        assert_eq!(reply["error"], "invalid_config");
        assert!(
            reply["detail"]
                .as_str()
                .unwrap()
                .contains("active_dashboard_id")
        );

        let mut new_dbcs = upload.clone();
        new_dbcs["can_dbcs"] = json!({});
        request(
            &mut ws,
            json!({"type": "put_config", "req": 6, "config": new_dbcs}),
        );
        assert_eq!(
            next_of_type(&mut ws, "result")["error"],
            "dbc_change_unsupported"
        );

        request(&mut ws, json!({"type": "reboot", "req": 7}));
        let reply = next_of_type(&mut ws, "result");
        assert_eq!(
            (reply["req"].clone(), reply["error"].clone()),
            (json!(7), json!("invalid_request"))
        );

        // A big upload fits on the config path. The bundled config is about 50 KB.
        let mut big = upload.clone();
        big["notes"] = json!("x".repeat(200 * 1024));
        request(
            &mut ws,
            json!({"type": "put_config", "req": 8, "config": big}),
        );
        assert_eq!(next_of_type(&mut ws, "result")["ok"], true);
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved, big);

        // The CAN stream still works next to config clients.
        let frame =
            CanFrame::Data(CanDataFrame::new(StandardId::new(0x123).unwrap(), &[1, 2]).unwrap());
        to_ws
            .send(RxFrame {
                bus: "can0",
                timestamp: SystemTime::now(),
                frame,
                decoded: None,
            })
            .unwrap();
        let text = can.read().unwrap().into_text().unwrap();
        let message: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            (message["id"].clone(), message["data"].clone()),
            (json!(0x123), json!("0102"))
        );

        drop(to_ws);
        server.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
