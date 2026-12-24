//! `dsnap-gui`: desktop front end for dsnap.
//!
//! `--demo` starts with invented disks and jobs that cannot touch a disk.
//! Without it, the window works on the real disks and asks for administrator
//! rights where they are needed.

#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

mod backend;
mod demo;
mod fmt;
mod i18n;
mod job;
mod model;
mod real;
mod ui;

use backend::Backend;
use std::sync::Arc;

fn main() -> eframe::Result<()> {
    let demo = std::env::args().skip(1).any(|a| a == "--demo");
    let backend: Arc<dyn Backend> = if demo {
        Arc::new(demo::DemoBackend)
    } else {
        Arc::new(real::RealBackend)
    };
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("dsnap")
            .with_inner_size([1080.0, 760.0])
            .with_min_inner_size([900.0, 600.0]),
        ..Default::default()
    };
    eframe::run_native(
        "dsnap",
        options,
        Box::new(move |cc| {
            ui::theme::install_fonts(&cc.egui_ctx);
            Ok(Box::new(ui::App::new(backend)))
        }),
    )
}
