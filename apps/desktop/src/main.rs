#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod background;
mod frame;
mod page;
mod theme;

use anyhow::{Context, Result};
use kurouter_core::{Store, config::data_dir};
#[cfg(not(windows))]
use kurouter_server::Host;
use page::window::{self, Session};
use std::{path::PathBuf, sync::Arc};
use theme::*;

#[cfg(windows)]
const HELP: &str = "Kurouter desktop [--managed PORT] [--data-dir PATH] [--background]
Shows the management pages in a native window. Without a running local service it starts one
in the background, which stays when the window is closed and ends from its icon in the
notification area. --background starts only that service.";
#[cfg(not(windows))]
const HELP: &str = "Kurouter desktop [--managed PORT] [--data-dir PATH]
Shows the management pages in a native window. A running local service is used as it is,
closing the window leaves it running. Without one the window runs the gateway itself and
stops it when closed.";

fn main() -> Result<()> {
    // The service starts some of its helpers from its own executable.
    if std::env::args().nth(1).is_some_and(|a| a == "plugin" || a.starts_with("--internal-")) {
        return kurouter_server::cli();
    }
    let mut directory = data_dir();
    let mut managed = None;
    #[cfg(windows)]
    let mut background = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => directory = PathBuf::from(args.next().context("--data-dir requires a path")?),
            "--managed" => {
                let port = args.next().context("--managed requires the local management port")?.parse::<u16>()?;
                anyhow::ensure!(port > 0, "Invalid port");
                managed = Some(port);
            }
            #[cfg(windows)]
            "--background" => background = true,
            "--help" | "-h" => {
                println!("{HELP}");
                return Ok(());
            }
            _ => anyhow::bail!("Unknown argument. Use --help"),
        }
    }
    // Before any thread starts, see kurouter_server::cli.
    kurouter_core::plugins::isolate(&directory)?;
    let (writer, _logging) = tracing_appender::non_blocking::NonBlockingBuilder::default()
        .buffered_lines_limit(128)
        .lossy(true)
        .finish(std::io::stderr());
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
        .with_writer(writer)
        .init();

    #[cfg(windows)]
    if background {
        return background::run(directory);
    }
    if managed.is_none() && Store::is_managed(&directory) {
        managed = Store::manager_port(&directory);
    }
    #[cfg(windows)]
    {
        match managed.map_or_else(|| background::start(&directory), Ok) {
            Ok(port) if background::show(port) => Ok(()),
            Ok(port) => window::run(Ok(Session::new(directory, port))),
            // There may be no console which could show the reason.
            Err(error) => window::run(Err(format!("{error:#}"))),
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(port) = managed {
            return window::run(Ok(Session::new(directory, port)));
        }
        match Host::start(directory.clone()) {
            Ok(host) => {
                let result = window::run(Ok(Session::new(directory, host.port)));
                host.stop().and(result)
            }
            Err(error) => window::run(Err(format!("{error:#}"))),
        }
    }
}

fn setup_ui(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "Chinese".into(),
        Arc::new(egui::FontData::from_static(FACE)),
    );
    fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default()
        .insert(0, "Chinese".into());
    // egui's strong text changes the tint only. Use the bundled bold face
    // for emphasis and fall back to the normal family for missing glyphs.
    fonts.font_data.insert(
        "ui-bold".into(),
        Arc::new(egui::FontData::from_static(BOLD_FACE)),
    );
    let mut emphasis = fonts.families[&egui::FontFamily::Proportional].clone();
    emphasis.insert(0, "ui-bold".into());
    fonts.families.insert(bold_family(), emphasis);
    ctx.set_fonts(fonts);
    apply_theme(ctx);
}
