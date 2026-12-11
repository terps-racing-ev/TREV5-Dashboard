//! Config uploads and dashboard switching for WebSocket clients on `/config`.
//!
//! Runs on the WebSocket thread. Each change is checked, written to the config
//! file and sent to the CAN manager on a short-lived `config-apply` thread, one
//! change at a time, so a slow SD card can't stall the CAN stream. The CAN
//! manager swaps its signal map and then the UI, in that order.
//!
//! Client -> server. `req` is optional and echoed back in the reply.
//! `{"type":"get_config","req":1}`
//! `{"type":"put_config","req":2,"base_revision":7,"config":{...}}`
//! `{"type":"set_active_dashboard","req":3,"id":"dash-1"}`
//!
//! Server -> client:
//! `{"type":"config","req":1,"revision":7,"config":{...}}`
//! `{"type":"result","req":2,"ok":true,"revision":8}`
//! `{"type":"result","req":2,"ok":false,"error":"invalid_config","detail":"..."}`
//! `{"type":"config_changed","revision":8,"active_dashboard_id":"dash-1"}`, to every client

use crate::{
    can_websocket::ok_or_would_block,
    config::{Config, Dashboard},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{self, Write},
    mem,
    net::TcpStream,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, Sender},
    thread,
};
use tungstenite::{Error as WsError, Message, WebSocket, protocol::WebSocketConfig};

/// The config WebSocket accepts whole config files, about 50 KB today.
pub fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(1024 * 1024))
        .max_frame_size(Some(1024 * 1024))
        .max_write_buffer_size(4 * 1024 * 1024)
}

/// A new active dashboard for the CAN manager to show.
pub struct Reload {
    pub dashboard: Dashboard,
}

struct Client {
    id: u64,
    ws: WebSocket<TcpStream>,
}

/// A change waiting on the `config-apply` thread.
struct Pending {
    client: u64,
    req: Value,
}

/// What the `config-apply` thread sends back.
struct Applied {
    document: Value,
    result: Result<(), Failure>,
}

struct Failure {
    error: &'static str,
    detail: Option<String>,
}

impl Failure {
    fn new(error: &'static str) -> Self {
        Self {
            error,
            detail: None,
        }
    }

    fn detail(error: &'static str, detail: impl ToString) -> Self {
        Self {
            error,
            detail: Some(detail.to_string()),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Request {
    GetConfig,
    PutConfig {
        config: Value,
        base_revision: Option<u64>,
    },
    SetActiveDashboard {
        id: String,
    },
}

pub struct ConfigServer {
    path: PathBuf,
    /// The config as last applied, including fields the dashboard ignores.
    document: Value,
    /// Counts applied changes since startup.
    revision: u64,
    clients: Vec<Client>,
    next_id: u64,
    pending: Option<Pending>,
    to_can: Sender<Reload>,
    applied_tx: Sender<Applied>,
    applied_rx: Receiver<Applied>,
}

impl ConfigServer {
    pub fn new(path: PathBuf, document: Value, to_can: Sender<Reload>) -> Self {
        let (applied_tx, applied_rx) = mpsc::channel();
        Self {
            path,
            document,
            revision: 0,
            clients: Vec::new(),
            next_id: 0,
            pending: None,
            to_can,
            applied_tx,
            applied_rx,
        }
    }

    pub fn len(&self) -> usize {
        self.clients.len()
    }

    pub fn add(&mut self, ws: WebSocket<TcpStream>) {
        self.next_id += 1;
        self.clients.push(Client {
            id: self.next_id,
            ws,
        });
    }

    /// Finishes applied changes, then reads every client. Returns true when a
    /// reload was queued for the CAN manager, so the caller can wake it.
    pub fn poll(&mut self) -> bool {
        let reloaded = self.finish_applied();
        let mut clients = mem::take(&mut self.clients);
        clients.retain_mut(|client| self.read_client(client));
        clients.retain_mut(|client| ok_or_would_block(client.ws.flush()));
        self.clients = clients;
        reloaded
    }

    fn finish_applied(&mut self) -> bool {
        let Ok(Applied { document, result }) = self.applied_rx.try_recv() else {
            return false;
        };
        let Some(Pending { client, req }) = self.pending.take() else {
            return false;
        };
        let reloaded = result.is_ok();
        let reply = match result {
            Ok(()) => {
                self.revision += 1;
                let changed = json!({
                    "type": "config_changed",
                    "revision": self.revision,
                    "active_dashboard_id": document["active_dashboard_id"],
                })
                .to_string();
                self.document = document;
                self.clients
                    .retain_mut(|client| send(&mut client.ws, changed.clone()));
                ok_reply(&req, self.revision)
            }
            Err(failure) => error_reply(&req, &failure),
        };
        if let Some(index) = self.clients.iter().position(|c| c.id == client)
            && !send(&mut self.clients[index].ws, reply)
        {
            self.clients.swap_remove(index);
        }
        reloaded
    }

    /// Returns false when the client should be dropped.
    fn read_client(&mut self, client: &mut Client) -> bool {
        loop {
            let reply = match client.ws.read() {
                Ok(Message::Text(text)) => match serde_json::from_str::<Value>(&text) {
                    Ok(mut message) => {
                        let req = message
                            .as_object_mut()
                            .and_then(|object| object.remove("req"))
                            .unwrap_or(Value::Null);
                        match serde_json::from_value(message) {
                            Ok(request) => self.handle(client.id, req, request),
                            Err(err) => {
                                Some(error_reply(&req, &Failure::detail("invalid_request", err)))
                            }
                        }
                    }
                    Err(err) => Some(error_reply(
                        &Value::Null,
                        &Failure::detail("invalid_request", err),
                    )),
                },
                Ok(Message::Binary(_)) => Some(error_reply(
                    &Value::Null,
                    &Failure::detail("invalid_request", "send JSON as text messages"),
                )),
                Ok(Message::Close(_)) => {
                    // Tungstenite queued the close reply; send it before dropping.
                    let _ = client.ws.flush();
                    return false;
                }
                Ok(_) => None,
                Err(WsError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => return true,
                Err(_) => return false,
            };
            if let Some(reply) = reply
                && !send(&mut client.ws, reply)
            {
                return false;
            }
        }
    }

    /// Returns the reply to send now. Changes reply once they are applied.
    fn handle(&mut self, client: u64, req: Value, request: Request) -> Option<String> {
        let document = match request {
            Request::GetConfig => {
                return Some(
                    json!({
                        "type": "config",
                        "req": req,
                        "revision": self.revision,
                        "config": self.document,
                    })
                    .to_string(),
                );
            }
            Request::PutConfig {
                config,
                base_revision,
            } => {
                if base_revision.is_some_and(|base| base != self.revision) {
                    return Some(error_reply(&req, &Failure::new("conflict")));
                }
                if config.get("can_dbcs") != self.document.get("can_dbcs") {
                    return Some(error_reply(
                        &req,
                        &Failure::detail("dbc_change_unsupported", "can_dbcs must not change"),
                    ));
                }
                config
            }
            Request::SetActiveDashboard { id } => {
                let known = self.document["dashboards"]
                    .as_array()
                    .is_some_and(|dashboards| dashboards.iter().any(|d| d["id"] == id.as_str()));
                if !known {
                    return Some(error_reply(&req, &Failure::new("unknown_dashboard")));
                }
                let mut document = self.document.clone();
                document["active_dashboard_id"] = Value::String(id);
                document
            }
        };
        if self.pending.is_some() {
            return Some(error_reply(&req, &Failure::new("busy")));
        }
        let path = self.path.clone();
        let to_can = self.to_can.clone();
        let applied = self.applied_tx.clone();
        let spawned = thread::Builder::new()
            .name("config-apply".into())
            .spawn(move || {
                let result = apply(&path, &document, &to_can);
                let _ = applied.send(Applied { document, result });
            });
        match spawned {
            Ok(_) => {
                self.pending = Some(Pending { client, req });
                None
            }
            Err(err) => Some(error_reply(&req, &Failure::detail("busy", err))),
        }
    }
}

/// Checks, saves, then hands the new dashboard to the CAN manager. The config
/// file is only written once the change is known to be valid.
fn apply(path: &Path, document: &Value, to_can: &Sender<Reload>) -> Result<(), Failure> {
    let config =
        Config::from_document(document).map_err(|err| Failure::detail("invalid_config", err))?;
    let dashboard = config
        .into_active_dashboard()
        .ok_or_else(|| Failure::new("invalid_config"))?;
    let mut bytes =
        serde_json::to_vec_pretty(document).map_err(|err| Failure::detail("save_failed", err))?;
    bytes.push(b'\n');
    write_atomic(path, &bytes).map_err(|err| Failure::detail("save_failed", err))?;
    to_can
        .send(Reload { dashboard })
        .map_err(|_| Failure::new("can_stopped"))
}

/// Replaces the file so a power cut leaves either the old or the new config.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(".tmp");
    let tmp = path.with_file_name(name);
    let mut file = File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)?;
    // Persist the rename itself.
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    File::open(dir)?.sync_all()
}

fn ok_reply(req: &Value, revision: u64) -> String {
    json!({ "type": "result", "req": req, "ok": true, "revision": revision }).to_string()
}

fn error_reply(req: &Value, failure: &Failure) -> String {
    json!({
        "type": "result",
        "req": req,
        "ok": false,
        "error": failure.error,
        "detail": failure.detail,
    })
    .to_string()
}

/// Queues a message. Config replies must not be skipped, so a client whose
/// buffer is full is dropped instead.
fn send(ws: &mut WebSocket<TcpStream>, text: String) -> bool {
    ok_or_would_block(ws.write(Message::text(text)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("dash-config-test-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn document(active: &str) -> Value {
        json!({
            "brightness": 50,
            "active_dashboard_id": active,
            "dashboards": [
                {"id": "a", "name": "A", "display": {"width": 800, "height": 480, "bg_color": [0, 0, 0]},
                 "gauges": [{"type": "SimpleGauge", "label": "SPEED", "signal": "Speed",
                             "box_xywh": [0, 0, 10, 10], "min_val": 0, "max_val": 99}]},
                {"id": "b", "name": "B", "display": {"width": 800, "height": 480, "bg_color": [1, 2, 3]},
                 "gauges": []}
            ]
        })
    }

    #[test]
    fn parses_requests() {
        let parse = |text| serde_json::from_str::<Request>(text);
        assert!(matches!(
            parse(r#"{"type":"get_config"}"#),
            Ok(Request::GetConfig)
        ));
        assert!(matches!(
            parse(r#"{"type":"set_active_dashboard","id":"b"}"#),
            Ok(Request::SetActiveDashboard { id }) if id == "b"
        ));
        assert!(matches!(
            parse(r#"{"type":"put_config","config":{}}"#),
            Ok(Request::PutConfig {
                base_revision: None,
                ..
            })
        ));
        assert!(parse(r#"{"type":"reboot"}"#).is_err());
        assert!(parse(r#"{"bus":"can0","id":1,"extended":false,"data":""}"#).is_err());
    }

    #[test]
    fn apply_saves_whole_document_and_reloads() {
        let dir = temp_dir();
        let path = dir.join("config.json");
        let (to_can, from_apply) = mpsc::channel();

        let new = document("b");
        assert!(apply(&path, &new, &to_can).is_ok());
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved, new);
        assert!(!dir.join("config.json.tmp").exists());
        let reload = from_apply.try_recv().unwrap();
        assert_eq!(reload.dashboard.display.bg_color, [1, 2, 3]);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn apply_rejects_invalid_config_without_saving() {
        let dir = temp_dir();
        let path = dir.join("config.json");
        let (to_can, from_apply) = mpsc::channel();

        let failure = apply(&path, &document("missing"), &to_can).unwrap_err();
        assert_eq!(failure.error, "invalid_config");
        assert!(!path.exists());
        assert!(from_apply.try_recv().is_err());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn apply_reports_stopped_can_manager_after_saving() {
        let dir = temp_dir();
        let path = dir.join("config.json");
        let (to_can, from_apply) = mpsc::channel();
        drop(from_apply);

        let failure = apply(&path, &document("a"), &to_can).unwrap_err();
        assert_eq!(failure.error, "can_stopped");
        assert!(path.exists());

        fs::remove_dir_all(dir).unwrap();
    }
}
