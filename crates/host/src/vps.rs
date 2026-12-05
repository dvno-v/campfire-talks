//! Installing and looking after a Campfire server on a rented Linux server
//! (a VPS), over SSH.
//!
//! The steps are plain shell commands run through [`Shell`], so they are
//! tested against a fake and work the same over any connection. The server
//! binary comes from the project's GitHub release matching this version of
//! Campfire Host and is checked against the release's SHA256SUMS.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

const RELEASES: &str = "https://github.com/dvno-v/campfire-talks/releases/download";
const DATA_DIR: &str = "/var/lib/campfire";
const UNIT: &str = "/etc/systemd/system/campfire.service";
const KNOWN_HOSTS: &str = "vps-known-hosts.json";
const PROFILE: &str = "vps.json";

/// What a command printed, and how it ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    pub status: u32,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl Output {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim().to_owned()
    }
}

/// Somewhere to run commands: SSH for real, a recording fake in tests.
pub trait Shell {
    /// Run `command` with `stdin` fed to it.
    fn run(
        &mut self,
        command: &str,
        stdin: &[u8],
    ) -> impl Future<Output = anyhow::Result<Output>> + Send;
}

/// Run as root: directly, or through sudo with the login password.
pub struct Privileged<S> {
    shell: S,
    /// `None` when logged in as root.
    sudo_password: Option<String>,
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

impl<S: Shell + Send> Privileged<S> {
    /// Work out how to become root on this machine.
    pub async fn new(mut shell: S, password: Option<&str>) -> anyhow::Result<Self> {
        let id = shell.run("id -u", b"").await?;
        if id.text() == "0" {
            return Ok(Self {
                shell,
                sudo_password: None,
            });
        }
        if shell.run("sudo -n true", b"").await?.status == 0 {
            return Ok(Self {
                shell,
                sudo_password: Some(String::new()),
            });
        }
        let Some(password) = password else {
            bail!(
                "this login can't run commands as root. Log in as root, or as a user who can use sudo"
            );
        };
        let check = shell
            .run("sudo -S -p '' true", format!("{password}\n").as_bytes())
            .await?;
        if check.status != 0 {
            bail!("sudo refused the password; this login may not be allowed to use sudo");
        }
        Ok(Self {
            shell,
            sudo_password: Some(password.to_owned()),
        })
    }

    /// Run a shell script as root, with `input` after it on standard input.
    pub async fn script(&mut self, script: &str) -> anyhow::Result<Output> {
        match &self.sudo_password {
            None => self.shell.run("sh -s", script.as_bytes()).await,
            Some(password) => {
                // The password goes first on stdin for sudo, then the script
                // for the shell, so neither appears in the process list.
                let mut stdin = if password.is_empty() {
                    Vec::new()
                } else {
                    format!("{password}\n").into_bytes()
                };
                stdin.extend_from_slice(script.as_bytes());
                let sudo = if password.is_empty() {
                    "sudo -n sh -s"
                } else {
                    "sudo -S -p '' sh -s"
                };
                self.shell.run(sudo, &stdin).await
            }
        }
    }

    /// Like [`Privileged::script`], failing with the command's own words.
    pub async fn must(&mut self, what: &str, script: &str) -> anyhow::Result<String> {
        let output = self.script(script).await?;
        if output.status != 0 {
            let detail = if output.stderr.trim().is_empty() {
                output.text()
            } else {
                output.stderr.trim().to_owned()
            };
            bail!("{what} failed: {detail}");
        }
        Ok(output.text())
    }
}

/// What to install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub name: String,
    pub port: u16,
    /// Host name or IP address written into invite links.
    pub advertise: String,
    /// Release to install, like "0.1.0".
    pub version: String,
}

fn unit(plan: &Plan) -> String {
    format!(
        "[Unit]
Description=Campfire chat server
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=/usr/local/bin/campfire-server --data-dir {DATA_DIR} --listen [::]:{port} --advertise {advertise} --name {name}
DynamicUser=yes
StateDirectory=campfire
StateDirectoryMode=0700
Restart=on-failure
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
CapabilityBoundingSet=
SystemCallFilter=@system-service
MemoryMax=512M

[Install]
WantedBy=multi-user.target
",
        port = plan.port,
        advertise = quote(&plan.advertise),
        name = quote(&plan.name),
    )
}

/// Map `uname -m` to the release's architecture name.
fn architecture(uname: &str) -> anyhow::Result<&'static str> {
    match uname.trim() {
        "x86_64" | "amd64" => Ok("x86_64"),
        "aarch64" | "arm64" => Ok("aarch64"),
        other => bail!("Campfire's server runs on x86_64 and ARM64 Linux, not {other}"),
    }
}

/// The commands that fetch, check, and install the server binary.
fn fetch_script(version: &str, arch: &str) -> String {
    let tag = format!("v{version}");
    let archive = format!("campfire-server-{tag}-linux-{arch}.tar.gz");
    format!(
        r#"set -e
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
get() {{
  if command -v curl >/dev/null; then curl -fsSL -o "$2" "$1"
  else wget -q -O "$2" "$1"; fi
}}
get {base}/{tag}/{archive} {archive}
get {base}/{tag}/SHA256SUMS SHA256SUMS
grep ' {archive}$' SHA256SUMS | sha256sum -c -
tar -xzf {archive}
install -m 0755 campfire-server-{tag}-linux-{arch}/campfire-server /usr/local/bin/campfire-server
/usr/local/bin/campfire-server --version
"#,
        base = RELEASES,
    )
}

fn firewall_script(port: u16) -> String {
    format!(
        r#"if command -v ufw >/dev/null && ufw status | grep -q 'Status: active'; then ufw allow {port}/udp >/dev/null; echo ufw; fi
if command -v firewall-cmd >/dev/null && firewall-cmd --state >/dev/null 2>&1; then firewall-cmd --permanent --add-port={port}/udp >/dev/null && firewall-cmd --reload >/dev/null; echo firewalld; fi
true
"#
    )
}

/// The latest owner link the server printed, unless the owner account was
/// created after it.
const OWNER_LINK_SCRIPT: &str = "journalctl -u campfire -o cat --no-pager -n 1000 | grep -o -E 'campfire://[^ ]*|owner account was created' | tail -n 1 | grep '^campfire://' || true";

/// Install (or reinstall) the server. Reports each step through `step` and
/// returns the one-time owner link, if nobody has claimed the server yet.
pub async fn install<S: Shell + Send>(
    root: &mut Privileged<S>,
    plan: &Plan,
    step: impl Fn(&str),
) -> anyhow::Result<Option<String>> {
    step("Checking the server…");
    let system = root
        .must(
            "Checking the system",
            "uname -m; command -v systemctl >/dev/null && echo systemd",
        )
        .await?;
    let mut lines = system.lines();
    let arch = architecture(lines.next().unwrap_or_default())?;
    if !lines.any(|line| line == "systemd") {
        bail!(
            "the server needs systemd, which most Linux distributions use; this one doesn't seem to"
        );
    }
    step("Downloading Campfire…");
    root.must(
        "Downloading and checking the server",
        &fetch_script(&plan.version, arch),
    )
    .await?;
    step("Setting up the service…");
    root.must(
        "Writing the service",
        &format!(
            "cat > {UNIT} <<'CAMPFIRE_UNIT'\n{}CAMPFIRE_UNIT\nsystemctl daemon-reload\nsystemctl enable campfire >/dev/null 2>&1\nsystemctl restart campfire\n",
            unit(plan)
        ),
    )
    .await?;
    step("Opening the firewall…");
    root.must("Opening the firewall", &firewall_script(plan.port))
        .await?;
    step("Starting the server…");
    for _ in 0..10 {
        if root
            .script("systemctl is-active --quiet campfire")
            .await?
            .status
            == 0
        {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    if root
        .script("systemctl is-active --quiet campfire")
        .await?
        .status
        != 0
    {
        let log = root
            .script("journalctl -u campfire -o cat --no-pager -n 15")
            .await?
            .text();
        bail!("the server didn't start:\n{log}");
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    owner_link(root).await
}

/// Whether the service is running, as systemd says ("active", "failed"…).
pub async fn status<S: Shell + Send>(root: &mut Privileged<S>) -> anyhow::Result<String> {
    let output = root.script("systemctl is-active campfire").await?;
    Ok(output.text())
}

pub async fn control<S: Shell + Send>(
    root: &mut Privileged<S>,
    action: &str,
) -> anyhow::Result<()> {
    if !matches!(action, "start" | "stop" | "restart") {
        bail!("unknown action {action}");
    }
    root.must(
        "Controlling the server",
        &format!("systemctl {action} campfire"),
    )
    .await?;
    Ok(())
}

pub async fn logs<S: Shell + Send>(root: &mut Privileged<S>) -> anyhow::Result<String> {
    root.must(
        "Reading the log",
        "journalctl -u campfire -o short-iso --no-pager -n 200",
    )
    .await
}

pub async fn owner_link<S: Shell + Send>(
    root: &mut Privileged<S>,
) -> anyhow::Result<Option<String>> {
    let link = root.script(OWNER_LINK_SCRIPT).await?.text();
    Ok((!link.is_empty()).then_some(link))
}

pub async fn invite<S: Shell + Send>(
    root: &mut Privileged<S>,
    plan: &Plan,
    uses: u32,
    days: u64,
) -> anyhow::Result<String> {
    root.must(
        "Making an invite",
        &format!(
            "/usr/local/bin/campfire-server invite --data-dir {DATA_DIR} --advertise {} --port {} --uses {uses} --days {days}",
            quote(&plan.advertise),
            plan.port
        ),
    )
    .await
}

/// Make an encrypted backup on the server and bring it here.
pub async fn backup<S: Shell + Send>(
    root: &mut Privileged<S>,
    passphrase: &str,
) -> anyhow::Result<Vec<u8>> {
    let script = format!(
        r#"set -e
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export CAMPFIRE_BACKUP_PASSPHRASE={}
/usr/local/bin/campfire-server backup --data-dir {DATA_DIR} --to "$work/backup.campfire-backup" >/dev/null
cat "$work/backup.campfire-backup"
"#,
        quote(passphrase)
    );
    let output = root.script(&script).await?;
    if output.status != 0 || output.stdout.is_empty() {
        bail!("the backup failed: {}", output.stderr.trim());
    }
    Ok(output.stdout)
}

/// The SSH login Campfire Host remembers for a VPS. The password, if one is
/// used, is never saved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub host: String,
    #[serde(default = "ssh_port")]
    pub ssh_port: u16,
    pub user: String,
    /// Private key file; `None` logs in with a password.
    pub key: Option<PathBuf>,
    pub name: String,
    pub port: u16,
}

fn ssh_port() -> u16 {
    22
}

impl Profile {
    pub fn plan(&self) -> Plan {
        Plan {
            name: self.name.clone(),
            port: self.port,
            advertise: self.host.clone(),
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }
}

pub fn load_profile(dir: &Path) -> Option<Profile> {
    serde_json::from_slice(&std::fs::read(dir.join(PROFILE)).ok()?).ok()
}

pub fn save_profile(dir: &Path, profile: &Profile) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(
        dir.join(PROFILE),
        serde_json::to_vec_pretty(profile).map_err(std::io::Error::other)?,
    )
}

pub fn forget_profile(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(PROFILE));
}

/// The usual places for an SSH key, the first that exists.
pub fn default_key() -> Option<PathBuf> {
    let ssh = dirs::home_dir()?.join(".ssh");
    ["id_ed25519", "id_ecdsa", "id_rsa"]
        .iter()
        .map(|name| ssh.join(name))
        .find(|path| path.exists())
}

// ----- SSH -----

/// Remembers each server's host key the first time, and refuses a
/// different one later, as `ssh` does with `known_hosts`.
struct HostKeys {
    file: PathBuf,
    address: String,
    /// Set when the key was new and has just been trusted.
    trusted_new: Arc<std::sync::Mutex<Option<String>>>,
}

impl russh::client::Handler for HostKeys {
    type Error = anyhow::Error;

    async fn check_server_key(
        &mut self,
        key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let fingerprint = match key {
            russh::keys::PublicKeyOrCertificate::PublicKey { key, .. } => {
                key.fingerprint(russh::keys::HashAlg::Sha256).to_string()
            }
            russh::keys::PublicKeyOrCertificate::Certificate(cert) => cert
                .public_key()
                .fingerprint(russh::keys::HashAlg::Sha256)
                .to_string(),
        };
        let mut known: HashMap<String, String> = std::fs::read(&self.file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        match known.get(&self.address) {
            Some(expected) if *expected == fingerprint => Ok(true),
            Some(expected) => bail!(
                "the server's identity changed (it was {expected}, now {fingerprint}). If you reinstalled it, remove it from Campfire Host and add it again; otherwise someone may be intercepting the connection"
            ),
            None => {
                known.insert(self.address.clone(), fingerprint.clone());
                std::fs::write(&self.file, serde_json::to_vec_pretty(&known)?)?;
                *self.trusted_new.lock().unwrap_or_else(|p| p.into_inner()) = Some(fingerprint);
                Ok(true)
            }
        }
    }
}

pub struct Ssh {
    handle: russh::client::Handle<HostKeys>,
    /// The host key, when this was the first connection to the server.
    pub new_host_key: Option<String>,
}

impl Ssh {
    pub async fn connect(
        profile: &Profile,
        password: Option<&str>,
        data_dir: &Path,
    ) -> anyhow::Result<Self> {
        let config = Arc::new(russh::client::Config {
            inactivity_timeout: Some(Duration::from_secs(120)),
            keepalive_interval: Some(Duration::from_secs(20)),
            ..Default::default()
        });
        let trusted_new = Arc::new(std::sync::Mutex::new(None));
        let handler = HostKeys {
            file: data_dir.join(KNOWN_HOSTS),
            address: format!("{}:{}", profile.host, profile.ssh_port),
            trusted_new: trusted_new.clone(),
        };
        let connecting =
            russh::client::connect(config, (profile.host.as_str(), profile.ssh_port), handler);
        let mut handle = tokio::time::timeout(Duration::from_secs(20), connecting)
            .await
            .context("the server didn't answer on the SSH port")?
            .context("couldn't connect over SSH")?;
        let authenticated = match &profile.key {
            Some(path) => {
                let key = russh::keys::load_secret_key(path, password)
                    .with_context(|| format!("couldn't read the key {}", path.display()))?;
                let hash = handle.best_supported_rsa_hash().await?.flatten();
                handle
                    .authenticate_publickey(
                        profile.user.clone(),
                        russh::keys::PrivateKeyWithHashAlg::new(Arc::new(key), hash),
                    )
                    .await?
                    .success()
            }
            None => {
                let password = password.context("enter the password")?;
                handle
                    .authenticate_password(profile.user.clone(), password)
                    .await?
                    .success()
            }
        };
        if !authenticated {
            bail!("the server refused the login; check the user name, password, or key");
        }
        let new_host_key = trusted_new.lock().unwrap_or_else(|p| p.into_inner()).take();
        Ok(Self {
            handle,
            new_host_key,
        })
    }
}

impl Shell for Ssh {
    async fn run(&mut self, command: &str, stdin: &[u8]) -> anyhow::Result<Output> {
        let mut channel = self.handle.channel_open_session().await?;
        channel.exec(true, command).await?;
        if !stdin.is_empty() {
            channel.data(stdin).await?;
        }
        channel.eof().await?;
        let mut output = Output::default();
        let mut stderr = Vec::new();
        while let Some(message) = channel.wait().await {
            match message {
                russh::ChannelMsg::Data { data } => output.stdout.extend_from_slice(&data),
                russh::ChannelMsg::ExtendedData { data, .. } => stderr.extend_from_slice(&data),
                russh::ChannelMsg::ExitStatus { exit_status } => output.status = exit_status,
                _ => {}
            }
        }
        output.stderr = String::from_utf8_lossy(&stderr).into_owned();
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers commands from a script of (prefix, output) pairs and records
    /// what it was asked.
    #[derive(Default)]
    struct Fake {
        answers: Vec<(&'static str, u32, &'static str)>,
        log: Vec<(String, String)>,
    }

    impl Shell for Fake {
        async fn run(&mut self, command: &str, stdin: &[u8]) -> anyhow::Result<Output> {
            let stdin = String::from_utf8_lossy(stdin).into_owned();
            let seen = format!("{command}\n{stdin}");
            self.log.push((command.to_owned(), stdin));
            let answer = self
                .answers
                .iter()
                .find(|(needle, ..)| seen.contains(needle))
                .map(|(_, status, stdout)| (*status, *stdout))
                .unwrap_or((0, ""));
            Ok(Output {
                status: answer.0,
                stdout: answer.1.as_bytes().to_vec(),
                stderr: String::new(),
            })
        }
    }

    fn plan() -> Plan {
        Plan {
            name: "Friday's Night".into(),
            port: 7443,
            advertise: "203.0.113.5".into(),
            version: "0.1.0".into(),
        }
    }

    #[tokio::test]
    async fn installs_as_root() {
        let fake = Fake {
            answers: vec![
                ("id -u", 0, "0"),
                ("uname -m", 0, "x86_64\nsystemd"),
                (
                    "journalctl -u campfire -o cat",
                    0,
                    "campfire://203.0.113.5:7443/abcdefgh#xyz",
                ),
            ],
            ..Default::default()
        };
        let mut root = Privileged::new(fake, None).await.unwrap();
        let link = install(&mut root, &plan(), |_| {}).await.unwrap();
        assert_eq!(
            link.as_deref(),
            Some("campfire://203.0.113.5:7443/abcdefgh#xyz")
        );
        let scripts: Vec<&str> = root
            .shell
            .log
            .iter()
            .map(|(_, stdin)| stdin.as_str())
            .collect();
        let all = scripts.join("\n");
        assert!(all.contains("campfire-server-v0.1.0-linux-x86_64.tar.gz"));
        assert!(all.contains("sha256sum -c"));
        assert!(
            all.contains("--name 'Friday'\\''s Night'"),
            "names are quoted"
        );
        assert!(all.contains("ufw allow 7443/udp"));
        assert!(all.contains("systemctl restart campfire"));
    }

    #[tokio::test]
    async fn sudo_gets_the_password_on_stdin() {
        let fake = Fake {
            answers: vec![("id -u", 0, "1000"), ("sudo -n true", 1, "")],
            ..Default::default()
        };
        let mut root = Privileged::new(fake, Some("hunter22")).await.unwrap();
        root.script("systemctl is-active campfire").await.unwrap();
        let (command, stdin) = root.shell.log.last().unwrap().clone();
        assert_eq!(command, "sudo -S -p '' sh -s");
        assert!(stdin.starts_with("hunter22\n"));
        assert!(!command.contains("hunter22"), "never in the command line");

        let refused = Fake {
            answers: vec![
                ("id -u", 0, "1000"),
                ("sudo -n true", 1, ""),
                ("sudo -S", 1, ""),
            ],
            ..Default::default()
        };
        assert!(Privileged::new(refused, Some("wrong")).await.is_err());
        let keyless = Fake {
            answers: vec![("id -u", 0, "1000"), ("sudo -n true", 1, "")],
            ..Default::default()
        };
        assert!(Privileged::new(keyless, None).await.is_err());
    }

    #[tokio::test]
    async fn refuses_unknown_systems() {
        let fake = Fake {
            answers: vec![("id -u", 0, "0"), ("uname -m", 0, "riscv64\nsystemd")],
            ..Default::default()
        };
        let mut root = Privileged::new(fake, None).await.unwrap();
        let error = install(&mut root, &plan(), |_| {}).await.unwrap_err();
        assert!(error.to_string().contains("riscv64"));
    }

    /// A tiny SSH server: password "letmein", and every command answers
    /// with its stdin, upper-cased, and exit status 3.
    mod server {
        use russh::server::{Auth, Msg, Session};
        use russh::{Channel, ChannelId};

        #[derive(Clone, Default)]
        pub struct Echo {
            input: Vec<u8>,
        }

        impl russh::server::Server for Echo {
            type Handler = Self;
            fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
                Self::default()
            }
        }

        impl russh::server::Handler for Echo {
            type Error = russh::Error;

            async fn auth_password(
                &mut self,
                user: &str,
                password: &str,
            ) -> Result<Auth, Self::Error> {
                Ok(if user == "campfire" && password == "letmein" {
                    Auth::Accept
                } else {
                    Auth::reject()
                })
            }

            async fn channel_open_session(
                &mut self,
                _: Channel<Msg>,
                reply: russh::server::ChannelOpenHandle,
                _: &mut Session,
            ) -> Result<(), Self::Error> {
                reply.accept().await;
                Ok(())
            }

            async fn exec_request(
                &mut self,
                channel: ChannelId,
                _: &[u8],
                session: &mut Session,
            ) -> Result<(), Self::Error> {
                session.channel_success(channel)
            }

            async fn data(
                &mut self,
                _: ChannelId,
                data: &[u8],
                _: &mut Session,
            ) -> Result<(), Self::Error> {
                self.input.extend_from_slice(data);
                Ok(())
            }

            async fn channel_eof(
                &mut self,
                channel: ChannelId,
                session: &mut Session,
            ) -> Result<(), Self::Error> {
                session.data(channel, self.input.to_ascii_uppercase())?;
                session.exit_status_request(channel, 3)?;
                session.eof(channel)?;
                session.close(channel)
            }
        }
    }

    #[tokio::test]
    async fn ssh_round_trip_and_host_key_pinning() {
        use russh::server::Server as _;
        let dir = tempfile::tempdir().unwrap();
        let seed = |byte: u8| {
            russh::keys::PrivateKey::from(russh::keys::ssh_key::private::Ed25519Keypair::from_seed(
                &[byte; 32],
            ))
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let config = std::sync::Arc::new(russh::server::Config {
            keys: vec![seed(7)],
            auth_rejection_time: Duration::from_millis(10),
            auth_rejection_time_initial: Some(Duration::ZERO),
            ..Default::default()
        });
        tokio::spawn(async move {
            let _ = server::Echo::default()
                .run_on_socket(config, &listener)
                .await;
        });

        let profile = Profile {
            host: "127.0.0.1".into(),
            ssh_port: port,
            user: "campfire".into(),
            key: None,
            name: "Test".into(),
            port: 7443,
        };
        assert!(
            Ssh::connect(&profile, Some("wrong"), dir.path())
                .await
                .is_err()
        );
        let mut ssh = Ssh::connect(&profile, Some("letmein"), dir.path())
            .await
            .unwrap();
        let output = ssh.run("anything", b"hello").await.unwrap();
        assert_eq!((output.status, output.text().as_str()), (3, "HELLO"));

        // The host key was remembered; a different key at the same address
        // is refused.
        let again = Ssh::connect(&profile, Some("letmein"), dir.path())
            .await
            .unwrap();
        assert!(again.new_host_key.is_none());
        let impostor = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let impostor_port = impostor.local_addr().unwrap().port();
        let config = std::sync::Arc::new(russh::server::Config {
            keys: vec![seed(9)],
            ..Default::default()
        });
        tokio::spawn(async move {
            let _ = server::Echo::default()
                .run_on_socket(config, &impostor)
                .await;
        });
        let known = dir.path().join(KNOWN_HOSTS);
        let mut pinned: HashMap<String, String> =
            serde_json::from_slice(&std::fs::read(&known).unwrap()).unwrap();
        let fingerprint = pinned.remove(&format!("127.0.0.1:{port}")).unwrap();
        pinned.insert(format!("127.0.0.1:{impostor_port}"), fingerprint);
        std::fs::write(&known, serde_json::to_vec(&pinned).unwrap()).unwrap();
        let moved = Profile {
            ssh_port: impostor_port,
            ..profile
        };
        let refused = Ssh::connect(&moved, Some("letmein"), dir.path()).await;
        assert!(refused.is_err(), "a changed host key is refused");
    }

    #[test]
    fn quoting_survives_quotes() {
        assert_eq!(quote("it's"), r"'it'\''s'");
    }
}
