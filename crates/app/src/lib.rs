//! The Campfire chat app. The same code runs on desktop and Android; only the
//! entry points differ.

mod actions;
mod controller;
mod emoji;
mod media;
mod platform;
mod render;
mod store;
mod text;
mod worker;

use std::path::PathBuf;
use std::time::Duration;

slint::include_modules!();

/// Run the app, keeping saved servers in `data_dir`.
pub fn run(data_dir: PathBuf) -> Result<(), slint::PlatformError> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("campfire-net")
        .enable_all()
        .build()
        .map_err(|error| slint::PlatformError::Other(error.to_string()))?;
    let ui = AppWindow::new()?;
    ui.set_touch_screen(cfg!(target_os = "android"));
    controller::install(&ui, runtime.handle().clone(), store::Store::new(data_dir));
    ui.run()?;
    drop(ui);
    runtime.shutdown_timeout(Duration::from_secs(1));
    Ok(())
}

/// Desktop entry point. `CAMPFIRE_APP_DIR` overrides where data is kept, which
/// lets two copies of the app run side by side as different people.
#[cfg(not(target_os = "android"))]
pub fn run_desktop() -> Result<(), slint::PlatformError> {
    let data_dir = std::env::var_os("CAMPFIRE_APP_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::data_dir().map(|dir| dir.join("campfire")))
        .unwrap_or_else(|| PathBuf::from("campfire-app-data"));
    run(data_dir)
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) {
    let data_dir = app
        .internal_data_path()
        .unwrap_or_else(|| PathBuf::from("."));
    slint::android::init(app).expect("Slint's Android backend starts");
    if let Err(error) = run(data_dir) {
        eprintln!("Campfire stopped: {error}");
    }
}
