//! What differs between desktop and Android: the clipboard, opening links,
//! picking and saving files, and notifications.

/// A file the person picked.
pub struct Picked {
    pub name: String,
    pub bytes: Vec<u8>,
}

pub const IMAGE_EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "gif", "webp"];

pub fn emoji_family() -> &'static str {
    if cfg!(target_os = "windows") {
        "Segoe UI Emoji"
    } else if cfg!(target_os = "macos") {
        "Apple Color Emoji"
    } else {
        "Noto Color Emoji"
    }
}

#[cfg(not(target_os = "android"))]
mod imp {
    use super::Picked;

    pub fn copy_text(text: &str) -> bool {
        arboard::Clipboard::new()
            .and_then(|mut clipboard| clipboard.set_text(text))
            .is_ok()
    }

    pub fn paste_text() -> Option<String> {
        arboard::Clipboard::new().ok()?.get_text().ok()
    }

    /// An image on the clipboard as (width, height, RGBA pixels).
    pub fn paste_image() -> Option<(u32, u32, Vec<u8>)> {
        let image = arboard::Clipboard::new().ok()?.get_image().ok()?;
        Some((
            image.width as u32,
            image.height as u32,
            image.bytes.into_owned(),
        ))
    }

    pub fn open_link(url: &str) {
        if url.starts_with("https://") || url.starts_with("http://") {
            let _ = open::that_detached(url);
        }
    }

    pub async fn pick_image(only_gif: bool) -> Option<Picked> {
        let extensions: &[&str] = if only_gif {
            &["gif"]
        } else {
            &super::IMAGE_EXTENSIONS
        };
        let file = rfd::AsyncFileDialog::new()
            .set_title(if only_gif {
                "Choose a GIF"
            } else {
                "Choose an image"
            })
            .add_filter("Images", extensions)
            .pick_file()
            .await?;
        Some(Picked {
            name: file.file_name(),
            bytes: file.read().await,
        })
    }

    /// Ask where to save, then write. Returns where it went.
    pub async fn save_file(suggested: &str, bytes: Vec<u8>) -> Option<String> {
        let file = rfd::AsyncFileDialog::new()
            .set_title("Save")
            .set_file_name(super::safe_file_name(suggested))
            .save_file()
            .await?;
        file.write(&bytes).await.ok()?;
        Some(file.path().display().to_string())
    }

    pub fn ask_for_microphone() {}

    /// Whether the person can see the window: not minimized, and focused.
    /// Without winit there's no telling, so it counts as seen.
    pub fn window_active(window: &slint::Window) -> bool {
        use slint::winit_030::WinitWindowAccessor;
        !window.is_minimized()
            && window
                .with_winit_window(|window| window.has_focus())
                .unwrap_or(true)
    }

    /// A call started or ended. Desktops keep running in the background
    /// anyway.
    pub fn call_going(going: bool) -> bool {
        going
    }

    /// Back with nothing left to close; only Android has a Back button.
    #[allow(dead_code)]
    pub fn move_to_back() {}

    pub fn notify(title: &str, body: &str) {
        // Screenshots of the app shouldn't pop up on the desktop.
        if std::env::var_os("CAMPFIRE_APP_PREVIEW").is_some() {
            return;
        }
        // Linux notification servers read the body as markup, links and
        // images included: show it as the text it is.
        let body = if cfg!(any(target_os = "windows", target_os = "macos")) {
            body.to_owned()
        } else {
            super::escape_markup(body)
        };
        let title = title.to_owned();
        std::thread::spawn(move || {
            let _ = notify_rust::Notification::new()
                .appname("Campfire")
                .summary(&title)
                .body(&body)
                .show();
        });
    }
}

#[cfg(target_os = "android")]
mod imp {
    use std::time::Duration;

    use super::Picked;
    use crate::android;

    pub fn copy_text(text: &str) -> bool {
        android::copy_text(text)
    }

    pub fn paste_text() -> Option<String> {
        android::paste_text()
    }

    pub fn paste_image() -> Option<(u32, u32, Vec<u8>)> {
        None
    }

    pub fn open_link(url: &str) {
        android::open_link(url);
    }

    pub async fn pick_image(only_gif: bool) -> Option<Picked> {
        if !android::pick_image(only_gif) {
            return None;
        }
        // The system picker runs in another activity; wait for it to finish.
        for _ in 0..3000 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            if android::pick_finished() {
                let (name, bytes) = android::take_picked()?;
                return Some(Picked { name, bytes });
            }
        }
        None
    }

    pub async fn save_file(suggested: &str, bytes: Vec<u8>) -> Option<String> {
        let suggested = super::safe_file_name(suggested);
        let mime = match suggested.rsplit('.').next() {
            Some("json") => "application/json",
            Some("png") => "image/png",
            Some("gif") => "image/gif",
            _ => "image/jpeg",
        };
        android::save_to_downloads(&suggested, mime, &bytes)
    }

    pub fn notify(title: &str, body: &str) {
        android::notify(title, body);
    }

    pub fn ask_for_microphone() {
        android::ask_for_microphone();
    }

    /// Whether the app is on screen and has the focus.
    pub fn window_active(_window: &slint::Window) -> bool {
        android::is_active()
    }

    /// A call started or ended: keep the app (and the microphone) running in
    /// the background while it lasts. Returns whether that's arranged.
    pub fn call_going(going: bool) -> bool {
        android::call_service(going)
    }

    /// Back with nothing left to close: go to the background, keeping any
    /// call going, rather than close.
    pub fn move_to_back() {
        android::move_to_back();
    }
}

pub use imp::*;

/// Longest file name offered when saving.
const MAX_FILE_NAME: usize = 100;

/// A name that is safe to save a file under, from one a server sent: no
/// folders, nothing hidden, nothing a system refuses, not too long.
pub fn safe_file_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = last
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        .collect();
    let cleaned = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace());
    let (stem, extension) = match cleaned.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && extension.chars().count() <= 8 => {
            (stem, Some(extension))
        }
        _ => (cleaned, None),
    };
    // Names Windows keeps for devices.
    let upper = stem.to_ascii_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&upper.as_str())
        || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.as_bytes()[3].is_ascii_digit());
    let stem = if stem.is_empty() || reserved {
        "image".to_string()
    } else {
        let room = MAX_FILE_NAME - extension.map_or(0, |e| e.chars().count() + 1);
        stem.chars()
            .take(room)
            .collect::<String>()
            .trim_end()
            .to_string()
    };
    match extension {
        Some(extension) => format!("{stem}.{extension}"),
        None => stem,
    }
}

/// Text with `&`, `<` and `>` escaped, for places that read markup.
#[cfg_attr(target_os = "android", allow(dead_code))]
pub fn escape_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_from_servers_are_made_safe() {
        assert_eq!(safe_file_name("cat.png"), "cat.png");
        assert_eq!(safe_file_name("../../servers.json"), "servers.json");
        assert_eq!(safe_file_name("..\\..\\evil.exe"), "evil.exe");
        assert_eq!(safe_file_name("/etc/passwd"), "passwd");
        assert_eq!(safe_file_name(".."), "image");
        assert_eq!(safe_file_name(""), "image");
        assert_eq!(safe_file_name(".bashrc"), "bashrc");
        assert_eq!(safe_file_name("a\u{0}b\nc?.png"), "abc.png");
        assert_eq!(safe_file_name("CON.png"), "image.png");
        assert_eq!(safe_file_name("com1"), "image");
        assert_eq!(safe_file_name("a€.png"), "a€.png");
        let long = format!("{}.jpeg", "x".repeat(300));
        let safe = safe_file_name(&long);
        assert_eq!(safe.chars().count(), MAX_FILE_NAME);
        assert!(safe.ends_with(".jpeg"));
    }

    #[test]
    fn notification_markup_is_escaped() {
        assert_eq!(
            escape_markup("<a href=\"https://x\">me & you</a>"),
            "&lt;a href=\"https://x\"&gt;me &amp; you&lt;/a&gt;"
        );
    }
}
