// Hide the console for the release app, but not for test binaries or their output vanishes.
#![cfg_attr(all(not(debug_assertions), not(test)), windows_subsystem = "windows")]

mod analysis;
mod app;
mod delete;
mod format;
mod mft;
mod power;
mod scan;
mod sys;
mod tree;
mod treemap;
mod update;
mod watch;

use eframe::egui;

fn main() -> eframe::Result {
    // The fast MFT scan and system folders need admin rights. If the user declines, the app
    // still runs with the slower folder scan.
    if !sys::is_admin() && !sys::was_restarted() && sys::restart_as_admin() {
        return Ok(());
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("SpaceScout")
            .with_inner_size([1360.0, 860.0])
            .with_min_inner_size([900.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native(
        "SpaceScout",
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)))),
    )
}
