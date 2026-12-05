//! Opening `campfire://` invite links in the app on the desktop.
//!
//! The app registers itself as the handler for the scheme. When a link is
//! opened while Campfire is already running, the new copy hands the link to
//! the running one over a loopback socket and exits, so there is only ever
//! one window.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

const INSTANCE_FILE: &str = "instance";

/// The first `campfire://` link among the program's arguments.
pub fn from_args() -> Option<String> {
    std::env::args()
        .skip(1)
        .find(|arg| arg.starts_with("campfire://"))
}

fn instance_file(dir: &Path) -> PathBuf {
    dir.join(INSTANCE_FILE)
}

/// Hand `message` (a link, or "show") to a copy of the app that is already
/// running. Returns false when none answers.
pub fn forward(dir: &Path, message: &str) -> bool {
    let Ok(contents) = std::fs::read_to_string(instance_file(dir)) else {
        return false;
    };
    let mut lines = contents.lines();
    let (Some(port), Some(secret)) = (lines.next(), lines.next()) else {
        return false;
    };
    let Ok(port) = port.parse::<u16>() else {
        return false;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(
        &(Ipv4Addr::LOCALHOST, port).into(),
        Duration::from_millis(500),
    ) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    if writeln!(stream, "{secret}\n{message}").is_err() {
        return false;
    }
    let mut answer = String::new();
    BufReader::new(stream).read_line(&mut answer).is_ok() && answer.trim() == "ok"
}

/// Listen for links from later copies of the app. `deliver` runs on the
/// listening thread for each one.
pub fn listen(dir: &Path, deliver: impl Fn(String) + Send + 'static) -> std::io::Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(std::io::Error::other)?;
    let secret: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    std::fs::create_dir_all(dir)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(instance_file(dir))?;
    writeln!(file, "{port}\n{secret}")?;
    std::thread::Builder::new()
        .name("campfire-links".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                // A secret and a link fit in far less; don't read without end.
                let mut reader = BufReader::new((&stream).take(4096));
                let (mut given, mut message) = (String::new(), String::new());
                if reader.read_line(&mut given).is_err() || reader.read_line(&mut message).is_err()
                {
                    continue;
                }
                // Only a copy of the app run by this user can read the secret.
                if given.trim() != secret {
                    continue;
                }
                let _ = (&stream).write_all(b"ok\n");
                deliver(message.trim().to_owned());
            }
        })?;
    Ok(())
}

/// Make this program the handler for `campfire://` links, if it isn't yet.
pub fn register_scheme() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    #[cfg(target_os = "linux")]
    register_linux(&exe);
    #[cfg(target_os = "windows")]
    register_windows(&exe);
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    let _ = exe;
}

#[cfg(target_os = "linux")]
fn register_linux(exe: &Path) {
    let Some(applications) = dirs::data_dir().map(|dir| dir.join("applications")) else {
        return;
    };
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=Campfire\nComment=Chat with your friends on your own server\nExec=\"{}\" %u\nTerminal=false\nCategories=Network;Chat;InstantMessaging;\nMimeType=x-scheme-handler/campfire;\nStartupWMClass=campfire\n",
        exe.display()
    );
    let path = applications.join("campfire.desktop");
    if std::fs::read_to_string(&path).is_ok_and(|existing| existing == entry) {
        return;
    }
    if std::fs::create_dir_all(&applications).is_err() || std::fs::write(&path, entry).is_err() {
        return;
    }
    let _ = std::process::Command::new("xdg-mime")
        .args(["default", "campfire.desktop", "x-scheme-handler/campfire"])
        .status();
}

#[cfg(target_os = "windows")]
fn register_windows(exe: &Path) {
    let command = format!("\"{}\" \"%1\"", exe.display());
    let key = r"HKCU\Software\Classes\campfire";
    let run = |args: &[&str]| {
        let _ = std::process::Command::new("reg").args(args).status();
    };
    run(&["add", key, "/ve", "/d", "URL:Campfire invite", "/f"]);
    run(&["add", key, "/v", "URL Protocol", "/d", "", "/f"]);
    run(&[
        "add",
        &format!(r"{key}\shell\open\command"),
        "/ve",
        "/d",
        &command,
        "/f",
    ]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn a_second_copy_hands_over_its_link() {
        let dir = std::env::temp_dir().join(format!("campfire-links-{}", std::process::id()));
        assert!(!forward(&dir, "campfire://nobody"), "no instance yet");
        let (sender, receiver) = mpsc::channel();
        listen(&dir, move |link| {
            let _ = sender.send(link);
        })
        .unwrap();
        assert!(forward(&dir, "campfire://example:7443/abcdefgh#xyz"));
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(2)).unwrap(),
            "campfire://example:7443/abcdefgh#xyz"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
