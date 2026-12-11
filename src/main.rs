// Prevent console window in addition to Slint window in Windows release builds when, e.g., starting the app via file manager. Ignored on other platforms.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;

use config::Config;
use slint::{Color, VecModel};
use std::{error::Error, rc::Rc};

slint::include_modules!();

fn main() -> Result<(), Box<dyn Error>> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or("Usage: cargo run -- <path-to-config.json>")?;
    let config = Config::load(path)?;
    let dashboard = config
        .active_dashboard()
        .ok_or("active_dashboard_id does not match a dashboard")?;
    let display = &dashboard.display;

    let gauges = Rc::new(VecModel::from(dashboard.gauge_rows()));
    let ui = Dash::new()?;

    // TODO: live regen dashboard from config update
    let [r, g, b] = display.bg_color;
    ui.set_canvas_width(display.width);
    ui.set_canvas_height(display.height);
    ui.set_canvas_color(Color::from_rgb_u8(r, g, b));
    ui.set_gauges(gauges.clone().into());

    ui.run()?;
    Ok(())
}
