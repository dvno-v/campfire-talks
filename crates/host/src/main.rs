//! Campfire Host: run a Campfire server on this computer with a few clicks.

// Hide the console window on Windows release builds.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod config;
mod hosting;
mod natpmp;
mod network;
mod remote;
mod system;
mod vps;

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use campfire_server::proto::ServerChanges;
use hosting::{Command, Poster, Update};
use remote::RemoteCommand;
use slint::{
    CloseRequestResponse, ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer, SharedString,
    Timer, TimerMode,
};
use tokio::sync::mpsc;

slint::include_modules!();

const NOTICE_TIME: Duration = Duration::from_secs(6);
const GB: u64 = 1_000_000_000;

thread_local! {
    static NOTICE_TIMER: Timer = Timer::default();
    static KEEP_IN_TRAY: RefCell<bool> = const { RefCell::new(true) };
}

fn data_dir() -> PathBuf {
    std::env::var_os("CAMPFIRE_HOST_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::data_dir().map(|dir| dir.join("campfire-host")))
        .unwrap_or_else(|| PathBuf::from("campfire-host-data"))
}

type Commands = mpsc::UnboundedSender<Command>;
type Remote = mpsc::UnboundedSender<RemoteCommand>;

fn main() -> Result<(), slint::PlatformError> {
    let data_dir = data_dir();
    // Already running: bring that window forward instead.
    if system::show_running(&data_dir) {
        return Ok(());
    }
    let logs = system::LogBuffer::default();
    system::init_logging(logs.clone());
    let hidden = std::env::args().any(|arg| arg == "--hidden");

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("campfire-host")
        .enable_all()
        .build()
        .map_err(|error| slint::PlatformError::Other(error.to_string()))?;

    let ui = HostWindow::new()?;
    let tray = HostTray::new()?;
    let (commands, receiver) = mpsc::unbounded_channel();
    let weak = ui.as_weak();
    let tray_weak = tray.as_weak();
    let post: Poster = Arc::new(move |update| {
        let (weak, tray_weak) = (weak.clone(), tray_weak.clone());
        let _ = slint::invoke_from_event_loop(move || {
            if let (Some(ui), Some(tray)) = (weak.upgrade(), tray_weak.upgrade()) {
                apply(&ui, &tray, update);
            }
        });
    });
    let worker = runtime.spawn(hosting::run(data_dir.clone(), receiver, post.clone()));
    let (remote, remote_receiver) = mpsc::unbounded_channel();
    let remote_worker = runtime.spawn(remote::run(data_dir.clone(), remote_receiver, post));

    let host = ui.global::<Host>();
    host.set_start_on_login(system::autostart::enabled());
    if let Some(key) = vps::default_key() {
        host.set_vps_key(key.display().to_string().into());
    }
    host.set_backup_folder(config::default_backup_folder().display().to_string().into());
    host.set_has_passphrase(config::load_passphrase(&data_dir).is_some());
    let vps_profile = vps::load_profile(&data_dir);
    match config::load(&data_dir) {
        Some(saved) => {
            host.set_screen("hosting".into());
            host.set_server_name(saved.name.clone().into());
            host.set_advertise_override(saved.advertise_override.clone().into());
            show_backup_settings(&ui, &data_dir, &saved);
            KEEP_IN_TRAY.with(|keep| *keep.borrow_mut() = saved.keep_in_tray);
            host.set_keep_in_tray(saved.keep_in_tray);
            let _ = commands.send(Command::Start(saved));
        }
        None => match &vps_profile {
            Some(profile) => {
                host.set_screen("vps".into());
                host.set_server_name(profile.name.clone().into());
                host.set_vps_address(profile.host.clone().into());
                host.set_state("starting".into());
                let _ = remote.send(RemoteCommand::Connect { password: None });
            }
            None => host.set_screen("setup".into()),
        },
    }
    wire(&ui, &tray, &commands, &remote, &data_dir, &logs);

    // Show the activity log while it's open.
    let log_timer = Timer::default();
    let log_weak = ui.as_weak();
    log_timer.start(TimerMode::Repeated, Duration::from_secs(2), move || {
        if let Some(ui) = log_weak.upgrade() {
            let host = ui.global::<Host>();
            if host.get_show_logs() {
                host.set_logs(logs.text().into());
            }
        }
    });

    // Closing the window keeps the server running in the tray, unless the
    // person turned that off.
    ui.window().on_close_requested(|| {
        if !KEEP_IN_TRAY.with(|keep| *keep.borrow()) {
            let _ = slint::quit_event_loop();
        }
        CloseRequestResponse::HideWindow
    });
    let show_weak = ui.as_weak();
    if let Err(error) = system::listen(&data_dir, move || {
        let weak = show_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                let _ = ui.show();
            }
        });
    }) {
        tracing::warn!("can't watch for a second copy: {error}");
    }

    tray.show()?;
    if !hidden {
        ui.show()?;
    }
    slint::run_event_loop_until_quit()?;
    let _ = commands.send(Command::Quit);
    let _ = remote.send(RemoteCommand::Quit);
    runtime.block_on(async {
        // Stopping removes the router mapping; don't hang forever on a
        // router that stopped answering.
        let _ = tokio::time::timeout(Duration::from_secs(5), worker).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), remote_worker).await;
    });
    drop(tray);
    Ok(())
}

fn show_backup_settings(ui: &HostWindow, data_dir: &Path, saved: &config::HostConfig) {
    let host = ui.global::<Host>();
    host.set_backup_folder(saved.backup_folder().display().to_string().into());
    host.set_daily_backups(saved.daily_backups);
    host.set_has_passphrase(config::load_passphrase(data_dir).is_some());
    host.set_last_backup(
        saved
            .last_backup
            .and_then(|at| chrono::DateTime::from_timestamp(at, 0))
            .map(|at| {
                format!(
                    "Last backup: {}.",
                    at.with_timezone(&chrono::Local)
                        .format("%A %-d %B at %H:%M")
                )
            })
            .unwrap_or_default()
            .into(),
    );
}

fn notice(ui: &HostWindow, text: impl Into<SharedString>) {
    ui.global::<Host>().set_notice(text.into());
    let weak = ui.as_weak();
    NOTICE_TIMER.with(|timer| {
        timer.start(TimerMode::SingleShot, NOTICE_TIME, move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<Host>().set_notice(SharedString::new());
            }
        });
    });
}

fn wire(
    ui: &HostWindow,
    tray: &HostTray,
    commands: &Commands,
    remote: &Remote,
    data_dir: &Path,
    logs: &system::LogBuffer,
) {
    let host = ui.global::<Host>();
    let _ = logs;
    wire_vps(ui, remote);

    let (weak, sender, dir) = (ui.as_weak(), commands.clone(), data_dir.to_path_buf());
    host.on_create(move || {
        let Some(ui) = weak.upgrade() else { return };
        let host = ui.global::<Host>();
        let name = host.get_setup_name().trim().to_owned();
        if name.is_empty() || name.chars().count() > 40 {
            host.set_setup_error("Give the server a name of up to 40 characters.".into());
            return;
        }
        let Some(port) = host
            .get_setup_port()
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|port| *port >= 1024)
        else {
            host.set_setup_error("Pick a port between 1024 and 65535.".into());
            return;
        };
        let saved = config::HostConfig::new(name.clone(), port);
        if let Err(error) = config::save(&dir, &saved) {
            host.set_setup_error(format!("Couldn't save settings: {error}").into());
            return;
        }
        host.set_server_name(name.into());
        host.set_screen("hosting".into());
        show_backup_settings(&ui, &dir, &saved);
        let _ = sender.send(Command::Start(saved));
    });

    let weak = ui.as_weak();
    host.on_restore_instead(move || {
        if let Some(ui) = weak.upgrade() {
            ui.global::<Host>().set_dialog("restore".into());
        }
    });

    let (sender, dir) = (commands.clone(), data_dir.to_path_buf());
    host.on_start_server(move || {
        if let Some(saved) = config::load(&dir) {
            let _ = sender.send(Command::Start(saved));
        }
    });

    let sender = commands.clone();
    host.on_stop_server(move || {
        let _ = sender.send(Command::Stop);
    });

    let (weak, sender, remote_sender) = (ui.as_weak(), commands.clone(), remote.clone());
    host.on_new_invite(move || {
        let Some(ui) = weak.upgrade() else { return };
        let host = ui.global::<Host>();
        let (uses, days) = (
            host.get_invite_uses().max(1) as u32,
            host.get_invite_days().max(1) as u64,
        );
        if host.get_screen() == "vps" {
            let _ = remote_sender.send(RemoteCommand::Invite { uses, days });
        } else {
            let _ = sender.send(Command::NewInvite { uses, days });
        }
    });

    let weak = ui.as_weak();
    host.on_copy(move |text| {
        let Some(ui) = weak.upgrade() else { return };
        match arboard::Clipboard::new().and_then(|mut c| c.set_text(text.to_string())) {
            Ok(()) => notice(&ui, "Copied."),
            Err(_) => notice(
                &ui,
                "Couldn't reach the clipboard; select the text and copy it.",
            ),
        }
    });

    let weak = ui.as_weak();
    host.on_open_in_app(move |link| {
        if open::that_detached(link.as_str()).is_err()
            && let Some(ui) = weak.upgrade()
        {
            notice(
                &ui,
                "The Campfire app isn't installed here. Copy the link into it instead.",
            );
        }
    });

    let (sender, dir) = (commands.clone(), data_dir.to_path_buf());
    host.on_set_advertise(move |host_name| {
        config::update(&dir, |saved| {
            saved.advertise_override = host_name.trim().to_owned();
        });
        let _ = sender.send(Command::Advertise(host_name.to_string()));
    });

    // Backups.
    let sender = commands.clone();
    host.on_back_up_now(move || {
        let _ = sender.send(Command::BackUp);
    });

    let (weak, dir) = (ui.as_weak(), data_dir.to_path_buf());
    host.on_choose_backup_folder(move || {
        let weak = weak.clone();
        let dir = dir.clone();
        let picked = rfd::FileDialog::new()
            .set_title("Where should backups go?")
            .pick_folder();
        if let Some(folder) = picked
            && let Some(saved) = config::update(&dir, |saved| saved.backup_folder = Some(folder))
            && let Some(ui) = weak.upgrade()
        {
            show_backup_settings(&ui, &dir, &saved);
        }
    });

    let dir = data_dir.to_path_buf();
    host.on_open_backup_folder(move || {
        if let Some(saved) = config::load(&dir) {
            let folder = saved.backup_folder();
            let _ = std::fs::create_dir_all(&folder);
            let _ = open::that_detached(folder);
        }
    });

    let (weak, dir) = (ui.as_weak(), data_dir.to_path_buf());
    host.on_set_daily_backups(move |on| {
        let Some(ui) = weak.upgrade() else { return };
        if on && config::load_passphrase(&dir).is_none() {
            ui.global::<Host>().set_daily_backups(false);
            notice(&ui, "Set a backup passphrase first.");
            ui.global::<Host>().invoke_ask_passphrase();
            return;
        }
        config::update(&dir, |saved| saved.daily_backups = on);
    });

    let weak = ui.as_weak();
    host.on_ask_passphrase(move || {
        let Some(ui) = weak.upgrade() else { return };
        let host = ui.global::<Host>();
        host.set_passphrase(SharedString::new());
        host.set_passphrase_again(SharedString::new());
        host.set_dialog_error(SharedString::new());
        host.set_dialog("passphrase".into());
    });

    let (weak, dir) = (ui.as_weak(), data_dir.to_path_buf());
    host.on_save_passphrase(move || {
        let Some(ui) = weak.upgrade() else { return };
        let host = ui.global::<Host>();
        let passphrase = host.get_passphrase().to_string();
        if passphrase.chars().count() < 8 {
            host.set_dialog_error("Use at least 8 characters; longer is better.".into());
            return;
        }
        if passphrase != host.get_passphrase_again().as_str() {
            host.set_dialog_error("The two don't match.".into());
            return;
        }
        if let Err(error) = config::save_passphrase(&dir, &passphrase) {
            host.set_dialog_error(format!("Couldn't save it: {error}").into());
            return;
        }
        host.set_passphrase(SharedString::new());
        host.set_passphrase_again(SharedString::new());
        host.set_has_passphrase(true);
        host.set_dialog("".into());
        notice(&ui, "Passphrase saved. Write it down somewhere safe too.");
    });

    let weak = ui.as_weak();
    host.on_choose_restore_file(move || {
        let picked = rfd::FileDialog::new()
            .set_title("Choose a backup")
            .add_filter("Campfire backup", &[campfire_server::backup::EXTENSION])
            .pick_file();
        if let Some(file) = picked
            && let Some(ui) = weak.upgrade()
        {
            ui.global::<Host>()
                .set_restore_file(file.display().to_string().into());
        }
    });

    let (weak, sender) = (ui.as_weak(), commands.clone());
    host.on_restore(move || {
        let Some(ui) = weak.upgrade() else { return };
        let host = ui.global::<Host>();
        let file = PathBuf::from(host.get_restore_file().as_str());
        let passphrase = host.get_passphrase().to_string();
        host.set_dialog_error("Restoring…".into());
        let _ = sender.send(Command::Restore { file, passphrase });
    });

    // Storage and retention.
    let (weak, sender) = (ui.as_weak(), commands.clone());
    host.on_save_settings(move || {
        let Some(ui) = weak.upgrade() else { return };
        let host = ui.global::<Host>();
        let _ = sender.send(Command::Settings(ServerChanges {
            name: None,
            message_retention_days: host.get_message_retention().parse().ok(),
            media_retention_days: host.get_media_retention().parse().ok(),
            storage_limit_bytes: host.get_limit_gb().parse::<u64>().ok().map(|gb| gb * GB),
        }));
    });

    // This computer.
    let weak = ui.as_weak();
    host.on_set_start_on_login(move |on| {
        if let Err(error) = system::autostart::set(on)
            && let Some(ui) = weak.upgrade()
        {
            ui.global::<Host>().set_start_on_login(!on);
            notice(&ui, format!("Couldn't change that: {error}"));
        }
    });

    let dir = data_dir.to_path_buf();
    host.on_set_keep_in_tray(move |on| {
        KEEP_IN_TRAY.with(|keep| *keep.borrow_mut() = on);
        config::update(&dir, |saved| saved.keep_in_tray = on);
    });

    // The tray icon.
    let weak = ui.as_weak();
    tray.on_open(move || {
        if let Some(ui) = weak.upgrade() {
            let _ = ui.show();
        }
    });
    let (weak, sender, dir) = (ui.as_weak(), commands.clone(), data_dir.to_path_buf());
    tray.on_toggle_server(move || {
        let Some(ui) = weak.upgrade() else { return };
        if ui.global::<Host>().get_state() == "running" {
            let _ = sender.send(Command::Stop);
        } else if let Some(saved) = config::load(&dir) {
            let _ = sender.send(Command::Start(saved));
        }
    });
    tray.on_quit(|| {
        let _ = slint::quit_event_loop();
    });
}

fn wire_vps(ui: &HostWindow, remote: &Remote) {
    let host = ui.global::<Host>();

    let weak = ui.as_weak();
    host.on_choose_key(move || {
        let start = dirs::home_dir().map(|home| home.join(".ssh"));
        let mut dialog = rfd::FileDialog::new().set_title("Choose your SSH private key");
        if let Some(start) = start {
            dialog = dialog.set_directory(start);
        }
        if let Some(file) = dialog.pick_file()
            && let Some(ui) = weak.upgrade()
        {
            ui.global::<Host>()
                .set_vps_key(file.display().to_string().into());
        }
    });

    let (weak, sender) = (ui.as_weak(), remote.clone());
    host.on_install_vps(move || {
        let Some(ui) = weak.upgrade() else { return };
        let host = ui.global::<Host>();
        let name = host.get_setup_name().trim().to_owned();
        let address = host.get_vps_host().trim().to_owned();
        let user = host.get_vps_user().trim().to_owned();
        let port = host
            .get_setup_port()
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|p| *p >= 1024);
        let error = if name.is_empty() || name.chars().count() > 40 {
            Some("Give the server a name of up to 40 characters.")
        } else if address.is_empty() || address.contains(char::is_whitespace) {
            Some("Enter the server's address.")
        } else if user.is_empty() {
            Some("Enter the login name, often root.")
        } else if port.is_none() {
            Some("Pick a port between 1024 and 65535.")
        } else {
            None
        };
        if let Some(error) = error {
            host.set_setup_error(error.into());
            return;
        }
        let key =
            (host.get_vps_auth() == "key").then(|| PathBuf::from(host.get_vps_key().as_str()));
        let password = Some(host.get_vps_password().to_string()).filter(|p| !p.is_empty());
        let (host_part, ssh_port) = match address.rsplit_once(':') {
            Some((name, port)) if port.parse::<u16>().is_ok() && !name.contains(':') => {
                (name.to_owned(), port.parse().unwrap_or(22))
            }
            _ => (address.clone(), 22),
        };
        host.set_setup_error(SharedString::new());
        host.set_server_name(name.clone().into());
        host.set_vps_address(host_part.clone().into());
        let _ = sender.send(RemoteCommand::Install {
            profile: vps::Profile {
                host: host_part,
                ssh_port,
                user,
                key,
                name,
                port: port.unwrap_or(campfire_server::DEFAULT_PORT),
            },
            password,
        });
    });

    let (weak, sender) = (ui.as_weak(), remote.clone());
    host.on_vps_login(move || {
        let Some(ui) = weak.upgrade() else { return };
        let host = ui.global::<Host>();
        let password = Some(host.get_vps_password().to_string()).filter(|p| !p.is_empty());
        host.set_vps_password(SharedString::new());
        let _ = sender.send(RemoteCommand::Connect { password });
    });

    let sender = remote.clone();
    host.on_vps_control(move |action| {
        let _ = sender.send(RemoteCommand::Control(action.to_string()));
    });
    let sender = remote.clone();
    host.on_vps_refresh(move || {
        let _ = sender.send(RemoteCommand::Refresh);
    });
    let sender = remote.clone();
    host.on_vps_update(move || {
        let _ = sender.send(RemoteCommand::Update);
    });
    let sender = remote.clone();
    host.on_vps_backup(move || {
        let _ = sender.send(RemoteCommand::Backup);
    });
    let (weak, sender) = (ui.as_weak(), remote.clone());
    host.on_vps_forget(move || {
        let _ = sender.send(RemoteCommand::Forget);
        if let Some(ui) = weak.upgrade() {
            let host = ui.global::<Host>();
            host.set_screen("setup".into());
            host.set_setup_target("vps".into());
            notice(
                &ui,
                "Forgotten here. Campfire keeps running on that server until you stop or remove it there.",
            );
        }
    });
}

fn apply(ui: &HostWindow, tray: &HostTray, update: Update) {
    let host = ui.global::<Host>();
    match update {
        Update::Starting(detail) => {
            host.set_state("starting".into());
            host.set_state_detail(detail.into());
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
            host.set_owner_qr(qr_image(&owner_link));
            host.set_owner_link(owner_link.into());
            host.set_local_address(local.into());
            host.set_public_address(public.into());
            host.set_port_ok(port_ok);
            host.set_port_summary(port_summary.into());
            host.set_port_advice(port_advice.into());
            host.set_state("running".into());
            tray.set_running(true);
        }
        Update::Stopped => {
            host.set_state("stopped".into());
            host.set_state_detail("Stopped. Friends can't connect until you start it.".into());
            host.set_invite_link(SharedString::new());
            tray.set_running(false);
        }
        Update::Failed(error) => {
            host.set_state("failed".into());
            host.set_state_detail(error.into());
            tray.set_running(false);
        }
        Update::Status(status) => {
            let plural = if status.members == 1 { "" } else { "s" };
            host.set_people(
                format!(
                    "{} member{plural} · {} online",
                    status.members,
                    status.online.len()
                )
                .into(),
            );
            host.set_online_names(status.online.join(", ").into());
            if status.members > 0 {
                // Someone has used the owner link; it no longer works.
                host.set_owner_link(SharedString::new());
            }
        }
        Update::Storage(usage, info) => {
            let limit = info.settings.storage_limit_bytes.max(1);
            host.set_storage_database(bytes(usage.database).into());
            host.set_storage_images(bytes(info.storage_used_bytes).into());
            host.set_storage_limit(bytes(limit).into());
            host.set_storage_fraction(info.storage_used_bytes as f32 / limit as f32);
            host.set_limit_gb((limit / GB).max(1).to_string().into());
            host.set_message_retention(info.settings.message_retention_days.to_string().into());
            host.set_media_retention(info.settings.media_retention_days.to_string().into());
            host.set_server_name(info.name.into());
        }
        Update::Invite(link) => {
            host.set_invite_qr(qr_image(&link));
            host.set_invite_link(link.into());
        }
        Update::BackingUp(on) => host.set_backing_up(on),
        Update::BackedUp => {
            if let Some(saved) = config::load(&data_dir()) {
                show_backup_settings(ui, &data_dir(), &saved);
            }
        }
        Update::Restored => {
            host.set_dialog("".into());
            host.set_passphrase(SharedString::new());
            host.set_screen("hosting".into());
            if let Some(saved) = config::load(&data_dir()) {
                host.set_server_name(saved.name.clone().into());
                show_backup_settings(ui, &data_dir(), &saved);
            }
            notice(ui, "Restored. The data it replaced was kept beside it.");
        }
        Update::RestoreFailed(error) => host.set_dialog_error(error.into()),
        Update::Notice(text) => notice(ui, text),
        Update::VpsBusy(busy, step) => {
            host.set_vps_busy(busy);
            host.set_vps_step(step.into());
        }
        Update::VpsInstalled(link) => {
            host.set_vps_password(SharedString::new());
            host.set_screen("vps".into());
            host.set_state("running".into());
            let link = link.unwrap_or_default();
            host.set_owner_qr(qr_image(&link));
            host.set_owner_link(link.into());
            tray.set_running(true);
        }
        Update::VpsFailed(error) => {
            if host.get_screen() == "setup" {
                host.set_setup_error(error.into());
            } else {
                host.set_state("failed".into());
                host.set_state_detail(error.into());
            }
        }
        Update::VpsState(state) => {
            let shown = match state.as_str() {
                "active" => "running",
                "activating" | "reloading" => "starting",
                "failed" => "failed",
                _ => "stopped",
            };
            host.set_state(shown.into());
            host.set_state_detail(format!("The service is {state}.").into());
            tray.set_running(shown == "running");
        }
        Update::VpsOwnerLink(link) => {
            let link = link.unwrap_or_default();
            if link.as_str() != host.get_owner_link().as_str() {
                host.set_owner_qr(qr_image(&link));
                host.set_owner_link(link.into());
            }
        }
        Update::VpsLogs(text) => host.set_vps_logs(text.into()),
    }
}

fn bytes(count: u64) -> String {
    const UNITS: [&str; 4] = ["bytes", "KB", "MB", "GB"];
    let mut value = count as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{count} bytes")
    } else {
        format!("{value:.1} {}", UNITS[unit])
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
