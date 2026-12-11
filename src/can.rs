use crate::{Dash, config::SignalGaugeMap};
use can_decode::Parser;
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use slint::{Model, Weak};
use socketcan::{
    CanDataFrame, CanFrame, CanSocket, EmbeddedFrame, Frame, Socket, nl::CanInterface,
};
use std::{
    collections::HashMap,
    error::Error,
    io,
    os::fd::AsFd,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const BUS_NAMES: [&str; 2] = ["can0", "can1"];
const MAX_FRAMES_PER_BUS: usize = 64;
const STALE_CHECK_INTERVAL_MS: u16 = 250;
const STALE_AFTER: Duration = Duration::from_secs(5);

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
    interface.bring_up()?;
    Ok(CanSocket::open(name)?)
}

pub fn can_manager(
    can0: CanSocket,
    can1: CanSocket,
    decoders: [Parser; 2],
    mut signal_gauges: SignalGaugeMap,
    ui_weak: Weak<Dash>,
) -> io::Result<()> {
    // Non-blocking reads
    can0.set_nonblocking(true)?;
    can1.set_nonblocking(true)?;

    // Set up msg polling
    let buses = [can0, can1];
    let mut ready = buses
        .each_ref()
        .map(|socket| PollFd::new(socket.as_fd(), PollFlags::POLLIN));
    let poll_timeout = PollTimeout::from(STALE_CHECK_INTERVAL_MS);
    let stale_check_interval = Duration::from_millis(u64::from(STALE_CHECK_INTERVAL_MS));
    let mut last_stale_check = Instant::now();

    loop {
        // Wake periodically even if neither bus is receiving frames.
        match poll(&mut ready, poll_timeout) {
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(err) => return Err(err.into()),
        }

        // A value updates the gauge. None marks it stale and preserves the value.
        let mut updates = HashMap::new();
        for (bus, (socket, events)) in buses.iter().zip(&ready).enumerate() {
            let name = BUS_NAMES[bus];

            // Check what flag we just woke up to
            let events = events.revents().unwrap_or(PollFlags::empty());
            if events.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL) {
                return Err(io::Error::other(format!("{name}: {events:?}")));
            }
            if !events.contains(PollFlags::POLLIN) {
                continue;
            }

            // Limit reads per bus per cycle
            for _ in 0..MAX_FRAMES_PER_BUS {
                match socket.read_frame() {
                    Ok(CanFrame::Data(frame)) => collect_gauge_updates(
                        &decoders[bus],
                        frame,
                        Instant::now(),
                        &mut signal_gauges,
                        &mut updates,
                    ),
                    Ok(_) => {}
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

// Figure out what indices need changes and add them + change last updated timestamp
fn collect_gauge_updates(
    decoder: &Parser,
    frame: CanDataFrame,
    received_at: Instant,
    signal_gauges: &mut SignalGaugeMap,
    updates: &mut HashMap<usize, Option<f32>>,
) {
    // Both SocketCAN and DBCs mark extended identifiers with bit 31.
    let Some(message) = decoder.decode_msg(frame.id_word(), frame.data()) else {
        return;
    };
    for (name, signal) in message.signals {
        let value = signal.value.physical as f32;
        if value.is_finite()
            && let Some((index, last_updated)) = signal_gauges.get_mut(&name)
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
    use socketcan::ExtendedId;

    #[test]
    fn keeps_latest_speed_and_timestamp_in_a_batch() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(DEFAULT_CONFIG_PATH);
        let config = Config::load(&path).unwrap();
        let config_dir = path.parent().unwrap();
        let can_dbcs = config.can_dbcs(config_dir).unwrap();
        let decoders = load_decoders(config_dir, &can_dbcs).unwrap();
        let (_, mut signal_gauges) = config.active_dashboard().unwrap().gauge_rows();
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
            collect_gauge_updates(
                &decoders[0],
                frame,
                timestamp,
                &mut signal_gauges,
                &mut updates,
            );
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
