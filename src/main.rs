// Prevent console window in addition to Slint window in Windows release builds when, e.g., starting the app via file manager. Ignored on other platforms.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;

use config::{Config, DEFAULT_CONFIG_PATH};
#[cfg(target_os = "linux")]
use std::path::Path;
use std::{error::Error, path::PathBuf};

#[cfg(target_os = "linux")]
mod can;
#[cfg(target_os = "linux")]
mod can_websocket;
#[cfg(target_os = "linux")]
mod config_websocket;

slint::include_modules!();

fn main() -> Result<(), Box<dyn Error>> {
    // UI init
    let path = std::env::args_os()
        .nth(1)
        .map_or_else(|| PathBuf::from(DEFAULT_CONFIG_PATH), PathBuf::from);
    let document = Config::read_document(&path)?;
    let config = Config::from_document(&document)?;
    let dashboard = config
        .active_dashboard()
        .ok_or("active_dashboard_id does not match a dashboard")?;

    let ui = Dash::new()?;
    dashboard.show(&ui);
    let signal_gauge_map = dashboard.signal_gauges();

    #[cfg(not(target_os = "linux"))]
    drop((document, signal_gauge_map));

    #[cfg(target_os = "linux")]
    let (_can_thread, _can_websocket) = {
        let config_dir = path.parent().unwrap_or_else(|| Path::new("."));
        let can_dbcs = config.can_dbcs(config_dir)?;
        let decoders = can::load_decoders(config_dir, &can_dbcs)?;
        let can0 = can::open_bus("can0", 500_000)?;
        let can1 = can::open_bus("can1", 500_000)?;
        let ui_weak = ui.as_weak();
        let (websocket, ws_link) = match can_websocket::start(path.clone(), document) {
            Ok(Some((thread, link))) => (Some(thread), Some(link)),
            Ok(None) => (None, None),
            Err(err) => {
                eprintln!("CAN WebSocket disabled: {err}");
                (None, None)
            }
        };

        let can_thread = std::thread::Builder::new()
            .name("can-rx".into())
            .spawn(move || {
                if let Err(err) =
                    can::can_manager([can0, can1], decoders, signal_gauge_map, ui_weak, ws_link)
                {
                    eprintln!("CAN receiver stopped: {err}");
                }
            })?;
        (can_thread, websocket)
    };

    ui.run()?;
    Ok(())
}
