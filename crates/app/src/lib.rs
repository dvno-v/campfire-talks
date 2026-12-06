//! The Campfire chat app. The same code runs on desktop and Android; only the
//! entry points differ.

mod actions;
mod android;
mod call;
#[cfg(not(target_os = "android"))]
mod capture;
mod controller;
mod emoji;
#[cfg(not(target_os = "android"))]
mod links;
mod media;
mod platform;
mod render;
#[cfg(not(target_os = "android"))]
mod sound;
mod store;
mod text;
mod worker;

use std::path::PathBuf;

use slint::ComponentHandle;
use std::time::Duration;

slint::include_modules!();

/// Run the app, keeping saved servers in `data_dir`, opening `link` if given.
pub fn run(store: store::Store, link: Option<String>) -> Result<(), slint::PlatformError> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("campfire-net")
        .enable_all()
        .build()
        .map_err(|error| slint::PlatformError::Other(error.to_string()))?;
    let ui = AppWindow::new()?;
    // CAMPFIRE_APP_TOUCH shows the touch-screen layout on a desktop, for
    // trying it out.
    ui.global::<AppState>().set_touch_screen(
        cfg!(target_os = "android") || std::env::var_os("CAMPFIRE_APP_TOUCH").is_some(),
    );
    controller::install(&ui, runtime.handle().clone(), store);
    if let Some(link) = link {
        controller::with(|c| c.open_link(&link));
    }
    ui.run()?;
    drop(ui);
    // Let the list of servers finish saving.
    controller::peek(|c| c.store.flush());
    // Say goodbye to every server, so this device leaves its calls now
    // instead of lingering in them until the server gives up on it.
    let clients = controller::peek(|c| c.clients());
    for client in &clients {
        client.say_goodbye();
    }
    runtime.block_on(async {
        let all = async {
            for client in &clients {
                client.closed().await;
            }
        };
        let _ = tokio::time::timeout(Duration::from_millis(500), all).await;
    });
    runtime.shutdown_timeout(Duration::from_secs(1));
    Ok(())
}

/// Desktop entry point.
///
/// `CAMPFIRE_APP_DIR` overrides where data is kept, which lets two copies of
/// the app run side by side as different people. Such copies keep tokens in
/// that folder rather than the system credential store, and don't register
/// as the handler for invite links.
#[cfg(not(target_os = "android"))]
pub fn run_desktop() -> Result<(), slint::PlatformError> {
    let custom = std::env::var_os("CAMPFIRE_APP_DIR").map(PathBuf::from);
    let data_dir = custom
        .clone()
        .or_else(|| dirs::data_dir().map(|dir| dir.join("campfire")))
        .unwrap_or_else(|| PathBuf::from("campfire-app-data"));
    let link = links::from_args();
    // Already running: hand over the link (or just come to the front).
    if links::forward(&data_dir, link.as_deref().unwrap_or("show")) {
        return Ok(());
    }
    let vault: Option<Box<dyn store::Vault>> = if custom.is_some() {
        None
    } else {
        links::register_scheme();
        Some(Box::new(store::SystemVault))
    };
    let listening = links::listen(&data_dir, |message| {
        let _ = slint::invoke_from_event_loop(move || {
            controller::with(|c| c.open_link(&message));
        });
    });
    if let Err(error) = listening {
        eprintln!("can't listen for invite links: {error}");
    }
    run(store::Store::new(data_dir, vault), link)
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) {
    let data_dir = app
        .internal_data_path()
        .unwrap_or_else(|| PathBuf::from("."));
    android::init(app.vm_as_ptr(), app.activity_as_ptr());
    android::ask_for_notifications();
    slint::android::init(app).expect("Slint's Android backend starts");
    // Invite links opened while the app runs arrive through the activity.
    let links = slint::Timer::default();
    links.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(500),
        || {
            if let Some(link) = android::take_link() {
                controller::with(|c| c.open_link(&link));
            }
        },
    );
    // The activity hands Back to the app instead of closing, which would
    // end a call.
    let back = slint::Timer::default();
    back.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(100),
        || {
            if android::take_back() {
                controller::with(controller::Controller::back);
            }
        },
    );
    if let Err(error) = run(store::Store::new(data_dir, None), None) {
        eprintln!("Campfire stopped: {error}");
    }
    android::call_service(false);
    android::stop_handling_back();
}
