use crate::{
    Dash,
    can_websocket::{CanLink, RxFrame},
    config::SignalGaugeMap,
    config_websocket::Reload,
};
use can_decode::{DecodedMessage, Parser};
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use slint::{Model, Weak};
use socketcan::{CanFrame, CanSocket, EmbeddedFrame, Frame, Socket, nl::CanInterface};
use std::{
    collections::HashMap,
    error::Error,
    io::{self, Read},
    os::fd::AsFd,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc::{TryRecvError, TrySendError},
    time::{Duration, Instant, SystemTime},
};

pub const BUS_NAMES: [&str; 2] = ["can0", "can1"];
const MAX_FRAMES_PER_BUS: usize = 64;
const STALE_CHECK_INTERVAL_MS: u16 = 250;
const STALE_AFTER: Duration = Duration::from_secs(5);
const TX_QUEUE_LEN: u32 = 100;

pub fn load_decoders(
    config_dir: &Path,
    can_dbcs: &HashMap<String, Vec<PathBuf>>,
) -> io::Result<[Parser; 2]> {
    let mut decoders = [Parser::new(), Parser::new()];
    for (name, decoder) in BUS_NAMES.into_iter().zip(&mut decoders) {
        for path in can_dbcs.get(name).into_iter().flatten() {
            let path = config_dir.join(path);
            decoder.add_from_dbc_file(&path).map_err(|err| {
                io::Error::other(format!(
                    "Failed to load {name} DBC {}: {err}",
                    path.display()
                ))
            })?;
        }
    }
    Ok(decoders)
}

pub fn open_bus(name: &str, bitrate: u32) -> Result<CanSocket, Box<dyn Error>> {
    let interface = CanInterface::open(name)?;
    interface.bring_down()?;
    interface.set_bitrate(bitrate, None)?;
    set_tx_queue_len(name)?;
    interface.bring_up()?;
    Ok(CanSocket::open(name)?)
}

// The kernel default of 10 frames overflows when WebSocket transmits arrive in bursts.
// socketcan's netlink API can't set this, so use iproute2.
fn set_tx_queue_len(name: &str) -> io::Result<()> {
    let status = Command::new("ip")
        .args([
            "link",
            "set",
            "dev",
            name,
            "txqueuelen",
            &TX_QUEUE_LEN.to_string(),
        ])
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{name}: setting txqueuelen failed: {status}"
        )))
    }
}

pub fn can_manager(
    buses: [CanSocket; 2],
    decoders: [Parser; 2],
    mut signal_gauges: SignalGaugeMap,
    ui_weak: Weak<Dash>,
    mut ws: Option<CanLink>,
) -> io::Result<()> {
    // Non-blocking reads
    for socket in &buses {
        socket.set_nonblocking(true)?;
    }

    let poll_timeout = PollTimeout::from(STALE_CHECK_INTERVAL_MS);
    let stale_check_interval = Duration::from_millis(u64::from(STALE_CHECK_INTERVAL_MS));
    let mut last_stale_check = Instant::now();

    loop {
        // Wait for either bus, or the WebSocket thread queuing a transmit. Wake
        // periodically even if nothing arrives, for the stale check.
        let mut fds: Vec<_> = buses
            .iter()
            .map(|socket| PollFd::new(socket.as_fd(), PollFlags::POLLIN))
            .collect();
        if let Some(link) = &ws {
            fds.push(PollFd::new(link.wake.as_fd(), PollFlags::POLLIN));
        }
        match poll(&mut fds, poll_timeout) {
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(err) => return Err(err.into()),
        }
        let ready: Vec<_> = fds
            .iter()
            .map(|fd| fd.revents().unwrap_or(PollFlags::empty()))
            .collect();
        drop(fds);

        if let Some(link) = &mut ws
            && (!drain_wake(link, ready.get(2).copied())
                || !transmit_from_ws(link, &buses)
                || !reload_from_ws(link, &mut signal_gauges, &ui_weak)?)
        {
            ws = None;
        }

        // A value updates the gauge. None marks it stale and preserves the value.
        let mut updates = HashMap::new();
        for (bus, (socket, &events)) in buses.iter().zip(&ready).enumerate() {
            let name = BUS_NAMES[bus];

            // Check what flag we just woke up to
            if events.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL) {
                return Err(io::Error::other(format!("{name}: {events:?}")));
            }
            if !events.contains(PollFlags::POLLIN) {
                continue;
            }

            // Limit reads per bus per cycle
            for _ in 0..MAX_FRAMES_PER_BUS {
                match socket.read_frame() {
                    Ok(frame) => {
                        let received_at = Instant::now();
                        let decoded = match frame {
                            CanFrame::Data(data) => {
                                decoders[bus].decode_msg(data.id_word(), data.data())
                            }
                            _ => None,
                        };
                        if let Some(decoded) = &decoded {
                            collect_gauge_updates(
                                decoded,
                                received_at,
                                &mut signal_gauges,
                                &mut updates,
                            );
                        }
                        if let Some(link) = &ws {
                            let rx = RxFrame {
                                bus: name,
                                timestamp: SystemTime::now(),
                                frame,
                                decoded,
                            };
                            // Drop frames if the WebSocket thread falls behind.
                            if let Err(TrySendError::Disconnected(_)) = link.to_ws.try_send(rx) {
                                ws = None;
                            }
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(io::Error::new(err.kind(), format!("{name}: {err}"))),
                }
            }
        }

        let now = Instant::now();
        if now.duration_since(last_stale_check) >= stale_check_interval {
            collect_stale_gauges(&signal_gauges, last_stale_check, now, &mut updates);
            last_stale_check = now;
        }

        // Batch all updates together
        if !updates.is_empty() {
            ui_weak
                .upgrade_in_event_loop(move |ui| {
                    let gauges = ui.get_gauges();
                    for (index, value) in updates {
                        if let Some(mut gauge) = gauges.row_data(index) {
                            gauge.is_stale = value.is_none();
                            if let Some(value) = value {
                                gauge.value = value;
                            }
                            gauges.set_row_data(index, gauge);
                        }
                    }
                })
                .map_err(io::Error::other)?;
        }
    }
}

// Empty the wakeup socket before draining the channel, so a wakeup sent after
// this point is kept for the next poll. Returns false once the WebSocket thread is gone.
fn drain_wake(link: &mut CanLink, events: Option<PollFlags>) -> bool {
    let events = events.unwrap_or(PollFlags::empty());
    if events.intersects(PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL) {
        return false;
    }
    if !events.contains(PollFlags::POLLIN) {
        return true;
    }
    let mut buf = [0; 64];
    loop {
        match link.wake.read(&mut buf) {
            Ok(0) => return false,
            Ok(_) => continue,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => return true,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
}

// Write every queued WebSocket frame. Returns false once the WebSocket thread is gone.
fn transmit_from_ws(link: &CanLink, buses: &[CanSocket; 2]) -> bool {
    loop {
        let tx = match link.from_ws.try_recv() {
            Ok(tx) => tx,
            Err(TryRecvError::Empty) => return true,
            Err(TryRecvError::Disconnected) => return false,
        };
        let Some(bus) = BUS_NAMES.iter().position(|name| *name == tx.bus) else {
            eprintln!("WebSocket transmit to unknown bus {}", tx.bus);
            continue;
        };
        if let Err(err) = buses[bus].write_frame(&tx.frame) {
            eprintln!("{}: WebSocket transmit failed: {err}", tx.bus);
        }
    }
}

// Show the newest dashboard a config client sent. Returns Ok(false) once the
// WebSocket thread is gone.
//
// Gauge updates go to the UI by row index, so the new signal map and the new
// rows must take effect together. Earlier updates were already posted under the
// old map, and the UI runs posted closures in order, so they land on the old
// rows. Updates from this cycle on use the new map and land on the new rows.
fn reload_from_ws(
    link: &CanLink,
    signal_gauges: &mut SignalGaugeMap,
    ui_weak: &Weak<Dash>,
) -> io::Result<bool> {
    let mut latest = None;
    let connected = loop {
        match link.reload.try_recv() {
            Ok(reload) => latest = Some(reload),
            Err(TryRecvError::Empty) => break true,
            Err(TryRecvError::Disconnected) => break false,
        }
    };
    if let Some(Reload { dashboard }) = latest {
        *signal_gauges = dashboard.signal_gauges();
        ui_weak
            .upgrade_in_event_loop(move |ui| dashboard.show(&ui))
            .map_err(io::Error::other)?;
    }
    Ok(connected)
}

// Figure out what indices need changes and add them + change last updated timestamp
fn collect_gauge_updates(
    message: &DecodedMessage,
    received_at: Instant,
    signal_gauges: &mut SignalGaugeMap,
    updates: &mut HashMap<usize, Option<f32>>,
) {
    for (name, signal) in &message.signals {
        let value = signal.value.physical as f32;
        if value.is_finite()
            && let Some((index, last_updated)) = signal_gauges.get_mut(name)
        {
            *last_updated = Some(received_at);
            updates.insert(*index, Some(value));
        }
    }
}

fn collect_stale_gauges(
    signal_gauges: &SignalGaugeMap,
    last_check: Instant,
    now: Instant,
    updates: &mut HashMap<usize, Option<f32>>,
) {
    for &(index, last_updated) in signal_gauges.values() {
        // Gauges start stale. Only queue updates when a signal crosses the threshold.
        if let Some(last_updated) = last_updated
            && now.duration_since(last_updated) > STALE_AFTER
            && last_check.saturating_duration_since(last_updated) <= STALE_AFTER
        {
            updates.insert(index, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, DEFAULT_CONFIG_PATH};
    use socketcan::{CanDataFrame, ExtendedId};

    #[test]
    fn keeps_latest_speed_and_timestamp_in_a_batch() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(DEFAULT_CONFIG_PATH);
        let config = Config::load(&path).unwrap();
        let config_dir = path.parent().unwrap();
        let can_dbcs = config.can_dbcs(config_dir).unwrap();
        let decoders = load_decoders(config_dir, &can_dbcs).unwrap();
        let mut signal_gauges = config.active_dashboard().unwrap().signal_gauges();
        let speed_index = signal_gauges["VCU_Speed_MPH"].0;
        let id = ExtendedId::new(2_366_636_528 & 0x1fff_ffff).unwrap();
        let mut updates = HashMap::new();
        let received_at = Instant::now();

        for (raw, timestamp) in [
            (1000u16, received_at),
            (1250, received_at + Duration::from_millis(1)),
        ] {
            let mut data = [0; 8];
            data[2..4].copy_from_slice(&raw.to_le_bytes());
            let frame = CanDataFrame::new(id, &data).unwrap();
            let decoded = decoders[0]
                .decode_msg(frame.id_word(), frame.data())
                .unwrap();
            collect_gauge_updates(&decoded, timestamp, &mut signal_gauges, &mut updates);
        }

        assert_eq!(updates[&speed_index], Some(12.5));
        assert_eq!(
            signal_gauges["VCU_Speed_MPH"].1,
            Some(received_at + Duration::from_millis(1))
        );
    }

    #[test]
    fn queues_stale_update_once_after_five_seconds() {
        let received_at = Instant::now();
        let threshold = received_at + STALE_AFTER;
        let after_threshold = threshold + Duration::from_millis(1);
        let signals = HashMap::from([
            ("speed".into(), (0, Some(received_at))),
            ("voltage".into(), (1, None)),
            ("temperature".into(), (2, Some(threshold))),
        ]);
        let mut updates = HashMap::new();

        collect_stale_gauges(&signals, received_at, threshold, &mut updates);
        assert!(updates.is_empty());

        collect_stale_gauges(&signals, threshold, after_threshold, &mut updates);
        assert_eq!(updates, HashMap::from([(0, None)]));

        updates.clear();
        collect_stale_gauges(
            &signals,
            after_threshold,
            after_threshold + Duration::from_millis(1),
            &mut updates,
        );
        assert!(updates.is_empty());
    }
}
