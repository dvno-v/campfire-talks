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
            .set_file_name(suggested)
            .save_file()
            .await?;
        file.write(&bytes).await.ok()?;
        Some(file.path().display().to_string())
    }

    pub fn notify(title: &str, body: &str) {
        let (title, body) = (title.to_owned(), body.to_owned());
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
    use super::Picked;

    pub fn copy_text(_text: &str) -> bool {
        false
    }

    pub fn paste_text() -> Option<String> {
        None
    }

    pub fn paste_image() -> Option<(u32, u32, Vec<u8>)> {
        None
    }

    pub fn open_link(_url: &str) {}

    pub async fn pick_image(_only_gif: bool) -> Option<Picked> {
        None
    }

    pub async fn save_file(_suggested: &str, _bytes: Vec<u8>) -> Option<String> {
        None
    }

    pub fn notify(_title: &str, _body: &str) {}
}

pub use imp::*;
