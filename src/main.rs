// Don't open a console window alongside the app on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod sim;
mod turbine_view;
mod weather;

use eframe::egui;

/// The app icon, embedded in the binary. It shows in the Dock while the app
/// runs; without it eframe would show its own default icon there.
fn app_icon() -> egui::IconData {
    eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon-256.png"))
        .expect("assets/icon-256.png is a valid PNG")
}

fn main() -> eframe::Result {
    // Optional: `turbine-monitor 29650` starts with that ZIP's live weather.
    let startup_zip = std::env::args()
        .nth(1)
        .filter(|arg| weather::is_valid_zip(arg));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Turbine Monitor")
            .with_icon(app_icon())
            .with_inner_size([1120.0, 860.0])
            .with_min_inner_size([760.0, 620.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Turbine Monitor",
        options,
        Box::new(move |cc| Ok(Box::new(app::TurbineApp::new(cc, startup_zip)))),
    )
}
