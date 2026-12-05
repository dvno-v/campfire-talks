//! Campfire Host: run a Campfire server on this computer with a few clicks.

// Hide the console window on Windows release builds.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod config;
mod hosting;
mod natpmp;
mod network;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hosting::{Command, Poster, Update};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer, TimerMode};
use tokio::sync::mpsc;

slint::include_modules!();

const NOTICE_TIME: Duration = Duration::from_secs(6);

thread_local! {
    static NOTICE_TIMER: Timer = Timer::default();
}

fn data_dir() -> PathBuf {
    std::env::var_os("CAMPFIRE_HOST_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::data_dir().map(|dir| dir.join("campfire-host")))
        .unwrap_or_else(|| PathBuf::from("campfire-host-data"))
}

fn main() -> Result<(), slint::PlatformError> {
    let data_dir = data_dir();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("campfire-host")
        .enable_all()
        .build()
        .map_err(|error| slint::PlatformError::Other(error.to_string()))?;

    let ui = HostWindow::new()?;
    let (commands, receiver) = mpsc::unbounded_channel();
    let weak = ui.as_weak();
    let post: Poster = Arc::new(move |update| {
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                apply(&ui, update);
            }
        });
    });
    let worker = runtime.spawn(hosting::run(data_dir.clone(), receiver, post));

    match config::load(&data_dir) {
        Some(saved) => {
            ui.set_screen("hosting".into());
            ui.set_server_name(saved.name.clone().into());
            ui.set_advertise_override(saved.advertise_override.clone().into());
            let _ = commands.send(Command::Start(saved));
        }
        None => ui.set_screen("setup".into()),
    }
    wire(&ui, &commands, &data_dir);

    ui.run()?;
    let _ = commands.send(Command::Quit);
    runtime.block_on(async {
        // Stopping removes the router mapping; don't hang forever on a
        // router that stopped answering.
        let _ = tokio::time::timeout(Duration::from_secs(5), worker).await;
    });
    Ok(())
}

fn wire(ui: &HostWindow, commands: &mpsc::UnboundedSender<Command>, data_dir: &std::path::Path) {
    let weak = ui.as_weak();
    let sender = commands.clone();
    let dir = data_dir.to_path_buf();
    ui.on_create(move |name, port| {
        let Some(ui) = weak.upgrade() else { return };
        let name = name.trim().to_owned();
        if name.is_empty() || name.chars().count() > 40 {
            ui.set_setup_error("Give the server a name of up to 40 characters.".into());
            return;
        }
        let Some(port) = port.trim().parse::<u16>().ok().filter(|port| *port >= 1024) else {
            ui.set_setup_error("Pick a port between 1024 and 65535.".into());
            return;
        };
        let saved = config::HostConfig {
            name: name.clone(),
            port,
            advertise_override: String::new(),
        };
        if let Err(error) = config::save(&dir, &saved) {
            ui.set_setup_error(format!("Couldn't save settings: {error}").into());
            return;
        }
        ui.set_server_name(name.into());
        ui.set_screen("hosting".into());
        let _ = sender.send(Command::Start(saved));
    });

    let sender = commands.clone();
    let dir = data_dir.to_path_buf();
    ui.on_start_server(move || {
        if let Some(saved) = config::load(&dir) {
            let _ = sender.send(Command::Start(saved));
        }
    });

    let sender = commands.clone();
    ui.on_stop_server(move || {
        let _ = sender.send(Command::Stop);
    });

    let sender = commands.clone();
    ui.on_new_invite(move || {
        let _ = sender.send(Command::NewInvite);
    });

    let sender = commands.clone();
    let dir = data_dir.to_path_buf();
    ui.on_set_advertise(move |host| {
        if let Some(mut saved) = config::load(&dir) {
            saved.advertise_override = host.trim().to_owned();
            let _ = config::save(&dir, &saved);
        }
        let _ = sender.send(Command::Advertise(host.to_string()));
    });
}

fn apply(ui: &HostWindow, update: Update) {
    match update {
        Update::Starting(detail) => {
            ui.set_state("starting".into());
            ui.set_state_detail(detail.into());
        }
        Update::Running {
            owner_link,
            local,
            public,
            port_ok,
            port_summary,
            port_advice,
        } => {
            let owner_link = owner_link.unwrap_or_default();
            ui.set_owner_qr(qr_image(&owner_link));
            ui.set_owner_link(owner_link.into());
            ui.set_local_address(local.into());
            ui.set_public_address(public.into());
            ui.set_port_ok(port_ok);
            ui.set_port_summary(port_summary.into());
            ui.set_port_advice(port_advice.into());
            ui.set_state("running".into());
        }
        Update::Stopped => {
            ui.set_state("stopped".into());
            ui.set_invite_link(SharedString::new());
        }
        Update::Failed(error) => {
            ui.set_state("failed".into());
            ui.set_state_detail(error.into());
        }
        Update::Status(status) => {
            let plural = if status.members == 1 { "" } else { "s" };
            ui.set_people(
                format!(
                    "{} member{plural} · {} online",
                    status.members,
                    status.online.len()
                )
                .into(),
            );
            ui.set_online_names(status.online.join(", ").into());
            if status.members > 0 {
                // Someone has used the owner link; it no longer works.
                ui.set_owner_link(SharedString::new());
            }
        }
        Update::Invite(link) => {
            ui.set_invite_qr(qr_image(&link));
            ui.set_invite_link(link.into());
        }
        Update::Notice(text) => {
            ui.set_notice(text.into());
            let weak = ui.as_weak();
            NOTICE_TIMER.with(|timer| {
                timer.start(TimerMode::SingleShot, NOTICE_TIME, move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_notice(SharedString::new());
                    }
                });
            });
        }
    }
}

/// One pixel per QR module; the UI scales it up without smoothing.
fn qr_image(text: &str) -> Image {
    let Ok(code) = qrcode::QrCode::new(text.as_bytes()) else {
        return Image::default();
    };
    let width = code.width() as u32;
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(width, width);
    for (pixel, color) in buffer.make_mut_slice().iter_mut().zip(code.to_colors()) {
        let level = if color == qrcode::Color::Dark { 0 } else { 255 };
        *pixel = Rgba8Pixel::new(level, level, level, 255);
    }
    Image::from_rgba8(buffer)
}
