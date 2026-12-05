//! Fitting into the desktop: one window at a time, starting on login, and a
//! log the window can show.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const INSTANCE_FILE: &str = "instance";
const LOG_LINES: usize = 400;

/// Ask a copy that's already running to show its window. Returns false when
/// none answers.
pub fn show_running(dir: &Path) -> bool {
    let Ok(contents) = std::fs::read_to_string(dir.join(INSTANCE_FILE)) else {
        return false;
    };
    let mut lines = contents.lines();
    let (Some(Ok(port)), Some(secret)) = (lines.next().map(str::parse::<u16>), lines.next()) else {
        return false;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(
        &(Ipv4Addr::LOCALHOST, port).into(),
        Duration::from_millis(500),
    ) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    if writeln!(stream, "{secret}").is_err() {
        return false;
    }
    let mut answer = String::new();
    BufReader::new(stream).read_line(&mut answer).is_ok() && answer.trim() == "ok"
}

/// Listen for later copies asking to show the window.
pub fn listen(dir: &Path, show: impl Fn() + Send + 'static) -> std::io::Result<()> {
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
    writeln!(options.open(dir.join(INSTANCE_FILE))?, "{port}\n{secret}")?;
    std::thread::Builder::new()
        .name("campfire-host-instance".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut given = String::new();
                if BufReader::new(&stream).read_line(&mut given).is_ok() && given.trim() == secret {
                    let _ = (&stream).write_all(b"ok\n");
                    show();
                }
            }
        })?;
    Ok(())
}

/// Starting Campfire Host when the person logs in, in the background.
pub mod autostart {
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    use std::path::Path;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    use std::path::PathBuf;

    #[cfg(target_os = "windows")]
    const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

    /// Where the login entry points.
    #[derive(Debug, PartialEq, Eq)]
    enum Entry {
        /// No entry, or one switched off elsewhere.
        Missing,
        /// This copy of Campfire Host.
        Here,
        /// Another copy, such as the folder an earlier version was in.
        Elsewhere,
    }

    /// `reg`, without the console window a windowed app would otherwise
    /// flash up for it.
    #[cfg(target_os = "windows")]
    fn reg() -> std::process::Command {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut command = std::process::Command::new("reg");
        command.creation_flags(CREATE_NO_WINDOW);
        command
    }

    #[cfg(target_os = "linux")]
    fn entry_file() -> Option<PathBuf> {
        Some(
            dirs::config_dir()?
                .join("autostart")
                .join("campfire-host.desktop"),
        )
    }

    #[cfg(target_os = "macos")]
    fn entry_file() -> Option<PathBuf> {
        Some(
            dirs::home_dir()?
                .join("Library/LaunchAgents")
                .join("dev.campfire.host.plist"),
        )
    }

    /// The Exec line of a desktop entry starting `exe`. The path is quoted
    /// as the Desktop Entry spec says: backslash escapes inside the quotes,
    /// each backslash doubled again for the file's own escaping, and `%`
    /// doubled so it isn't read as a field code.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn desktop_exec(exe: &str) -> String {
        let mut quoted = String::from("\"");
        for c in exe.chars() {
            match c {
                '"' | '`' | '$' => {
                    quoted.push_str(r"\\");
                    quoted.push(c);
                }
                '\\' => quoted.push_str(r"\\\\"),
                '%' => quoted.push_str("%%"),
                c => quoted.push(c),
            }
        }
        quoted.push('"');
        format!("Exec={quoted} --hidden")
    }

    #[cfg(target_os = "linux")]
    fn desktop_entry(exe: &Path) -> String {
        format!(
            "[Desktop Entry]\nType=Application\nName=Campfire Host\nComment=Keeps your Campfire server running\n{}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
            desktop_exec(&exe.to_string_lossy())
        )
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn xml_escape(text: &str) -> String {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    }

    #[cfg(target_os = "macos")]
    fn launch_agent(exe: &Path) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>\n<key>Label</key><string>dev.campfire.host</string>\n<key>ProgramArguments</key><array><string>{}</string><string>--hidden</string></array>\n<key>RunAtLoad</key><true/>\n</dict></plist>\n",
            xml_escape(&exe.to_string_lossy())
        )
    }

    /// The registry value: the path in quotes, since it may have spaces.
    #[cfg(target_os = "windows")]
    fn run_value(exe: &Path) -> String {
        format!("\"{}\" --hidden", exe.display())
    }

    fn entry() -> Entry {
        let Ok(exe) = std::env::current_exe() else {
            return Entry::Missing;
        };
        #[cfg(target_os = "linux")]
        {
            let Some(text) = entry_file().and_then(|path| std::fs::read_to_string(path).ok())
            else {
                return Entry::Missing;
            };
            let lines: Vec<&str> = text.lines().map(str::trim).collect();
            if lines
                .iter()
                .any(|line| matches!(*line, "Hidden=true" | "X-GNOME-Autostart-enabled=false"))
            {
                return Entry::Missing;
            }
            let wanted = desktop_exec(&exe.to_string_lossy());
            if lines.contains(&wanted.as_str()) {
                Entry::Here
            } else {
                Entry::Elsewhere
            }
        }
        #[cfg(target_os = "macos")]
        {
            match entry_file().and_then(|path| std::fs::read_to_string(path).ok()) {
                None => Entry::Missing,
                Some(text) if text == launch_agent(&exe) => Entry::Here,
                Some(_) => Entry::Elsewhere,
            }
        }
        #[cfg(target_os = "windows")]
        {
            let Ok(output) = reg()
                .args(["query", RUN_KEY, "/v", "Campfire Host"])
                .output()
            else {
                return Entry::Missing;
            };
            if !output.status.success() {
                return Entry::Missing;
            }
            let shown = String::from_utf8_lossy(&output.stdout);
            let wanted = run_value(&exe);
            // reg prints in the console's code page, so a path with other
            // than plain ASCII letters can't be compared reliably.
            if shown.contains(&wanted) || !wanted.is_ascii() {
                Entry::Here
            } else {
                Entry::Elsewhere
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            let _ = exe;
            Entry::Missing
        }
    }

    /// On when the login entry starts this copy of Campfire Host.
    pub fn enabled() -> bool {
        entry() == Entry::Here
    }

    /// Point a login entry left by another copy, such as the previous
    /// version's folder, at this one.
    pub fn refresh() {
        if entry() == Entry::Elsewhere {
            match set(true) {
                Ok(()) => tracing::info!("start on login now starts this copy"),
                Err(error) => tracing::warn!("couldn't update start on login: {error}"),
            }
        }
    }

    pub fn set(on: bool) -> std::io::Result<()> {
        let exe = std::env::current_exe()?;
        #[cfg(target_os = "linux")]
        {
            let path = entry_file().ok_or_else(|| std::io::Error::other("no config folder"))?;
            if on {
                std::fs::create_dir_all(path.parent().expect("has a parent"))?;
                std::fs::write(&path, desktop_entry(&exe))?;
            } else if path.exists() {
                std::fs::remove_file(path)?;
            }
        }
        #[cfg(target_os = "macos")]
        {
            let path = entry_file().ok_or_else(|| std::io::Error::other("no home folder"))?;
            if on {
                std::fs::create_dir_all(path.parent().expect("has a parent"))?;
                std::fs::write(&path, launch_agent(&exe))?;
            } else if path.exists() {
                std::fs::remove_file(path)?;
            }
        }
        #[cfg(target_os = "windows")]
        {
            let status = if on {
                reg()
                    .args([
                        "add",
                        RUN_KEY,
                        "/v",
                        "Campfire Host",
                        "/d",
                        &run_value(&exe),
                        "/f",
                    ])
                    .status()?
            } else {
                reg()
                    .args(["delete", RUN_KEY, "/v", "Campfire Host", "/f"])
                    .status()?
            };
            if !status.success() && on {
                return Err(std::io::Error::other("the registry refused the change"));
            }
        }
        let _ = (on, exe);
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn desktop_entries_quote_odd_paths() {
            assert_eq!(
                desktop_exec("/home/ash/My Apps/campfire-host"),
                r#"Exec="/home/ash/My Apps/campfire-host" --hidden"#
            );
            assert_eq!(
                desktop_exec(r#"/opt/100% "fun"/$x\campfire-host"#),
                r#"Exec="/opt/100%% \\"fun\\"/\\$x\\\\campfire-host" --hidden"#
            );
        }

        #[test]
        fn launch_agents_escape_xml() {
            assert_eq!(
                xml_escape("/Users/ash/Tom & Jerry's <apps>"),
                "/Users/ash/Tom &amp; Jerry&apos;s &lt;apps&gt;"
            );
        }
    }
}

/// The most recent log lines, for the activity log in the window.
#[derive(Clone, Default)]
pub struct LogBuffer(Arc<Mutex<LogLines>>);

#[derive(Default)]
pub struct LogLines {
    lines: VecDeque<String>,
    /// Text written since the last newline.
    partial: String,
}

impl LogBuffer {
    fn inner(&self) -> std::sync::MutexGuard<'_, LogLines> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn text(&self) -> String {
        self.inner()
            .lines
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let mut inner = self.inner();
        inner.partial.push_str(&String::from_utf8_lossy(bytes));
        while let Some(end) = inner.partial.find('\n') {
            let line: String = inner.partial.drain(..=end).collect();
            let line = line.trim_end();
            if line.is_empty() {
                continue;
            }
            if inner.lines.len() == LOG_LINES {
                inner.lines.pop_front();
            }
            inner.lines.push_back(line.to_owned());
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Send `tracing` output to standard error and to `buffer`.
pub fn init_logging(buffer: LogBuffer) {
    use tracing_subscriber::fmt::writer::MakeWriterExt;
    let writer = std::io::stderr.and(move || buffer.clone());
    let _ = tracing_subscriber::fmt()
        .with_target(false)
        .with_ansi(false)
        .with_writer(writer)
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_keeps_the_latest_lines() {
        let mut buffer = LogBuffer::default();
        for index in 0..LOG_LINES + 5 {
            writeln!(buffer, "line {index}").unwrap();
        }
        let text = buffer.text();
        assert!(text.starts_with("line 5\n"));
        assert!(text.ends_with(&format!("line {}", LOG_LINES + 4)));
    }

    #[test]
    fn a_second_copy_shows_the_first() {
        let dir = std::env::temp_dir().join(format!("campfire-host-{}", std::process::id()));
        assert!(!show_running(&dir));
        let (sender, receiver) = std::sync::mpsc::channel();
        listen(&dir, move || {
            let _ = sender.send(());
        })
        .unwrap();
        assert!(show_running(&dir));
        receiver.recv_timeout(Duration::from_secs(2)).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
