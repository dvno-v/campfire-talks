//! Installing and looking after a Campfire server on a rented Linux server
//! (a VPS), over SSH.
//!
//! The steps are plain shell commands run through [`Shell`], so they are
//! tested against a fake and work the same over any connection. The server
//! binary comes from the project's GitHub release matching this version of
//! Campfire Host and is checked against the release's SHA256SUMS.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

const RELEASES: &str = "https://github.com/dvno-v/campfire-talks/releases/download";
const DATA_DIR: &str = "/var/lib/campfire";
const UNIT: &str = "/etc/systemd/system/campfire.service";
const KNOWN_HOSTS: &str = "vps-known-hosts.json";
const PROFILE: &str = "vps.json";
/// Every backup starts with the age format's header.
const BACKUP_MAGIC: &[u8] = b"age-encryption.org/";

/// What a command printed, and how it ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    /// The exit status, or `None` when the command never reported one: the
    /// connection dropped, a signal killed it, or it never started.
    pub status: Option<u32>,
    /// Empty when the output went somewhere else (see [`Shell::run_into`]).
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl Output {
    pub fn success(&self) -> bool {
        self.status == Some(0)
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim().to_owned()
    }

    /// Why the command failed, in its own words when it said anything.
    fn failure(&self) -> String {
        let said = if self.stderr.trim().is_empty() {
            self.text()
        } else {
            self.stderr.trim().to_owned()
        };
        match (said.is_empty(), self.status) {
            (false, _) => said,
            (true, None) => "it stopped before finishing; the connection may have dropped".into(),
            (true, Some(code)) => format!("it ended with code {code}"),
        }
    }
}

/// Somewhere to run commands: SSH for real, a recording fake in tests.
pub trait Shell {
    /// Run `command` with `stdin` fed to it, writing what it prints to
    /// `stdout` as it arrives.
    fn run_into<W: Write + Send>(
        &mut self,
        command: &str,
        stdin: &[u8],
        stdout: &mut W,
    ) -> impl Future<Output = anyhow::Result<Output>> + Send;

    /// Run `command` with `stdin` fed to it, collecting what it prints.
    fn run(
        &mut self,
        command: &str,
        stdin: &[u8],
    ) -> impl Future<Output = anyhow::Result<Output>> + Send
    where
        Self: Send,
    {
        async move {
            let mut stdout = Vec::new();
            let mut output = self.run_into(command, stdin, &mut stdout).await?;
            output.stdout = stdout;
            Ok(output)
        }
    }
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

/// Replace every copy of `secret` in `text`.
fn redact(text: &[u8], secret: &str) -> Vec<u8> {
    let secret = secret.as_bytes();
    if secret.is_empty() {
        return text.to_vec();
    }
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        if rest.starts_with(secret) {
            out.extend_from_slice(b"********");
            rest = &rest[secret.len()..];
        } else {
            out.push(rest[0]);
            rest = &rest[1..];
        }
    }
    out
}

// `-k` makes sudo ignore credentials it cached from an earlier command. Over
// SSH without a terminal every command shares one cache, and a sudo that
// skipped reading the password would leave it on standard input for the
// shell to run as a command.
const SUDO_NO_PASSWORD: &str = "sudo -k -n";
const SUDO_WITH_PASSWORD: &str = "sudo -k -S -p ''";

impl<S: Shell + Send> Privileged<S> {
    /// Work out how to become root on this machine.
    pub async fn new(mut shell: S, password: Option<&str>) -> anyhow::Result<Self> {
        let id = shell.run("id -u", b"").await?;
        if id.success() && id.text() == "0" {
            return Ok(Self {
                shell,
                sudo_password: None,
            });
        }
        if shell
            .run(&format!("{SUDO_NO_PASSWORD} true"), b"")
            .await?
            .success()
        {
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
            .run(
                &format!("{SUDO_WITH_PASSWORD} true"),
                format!("{password}\n").as_bytes(),
            )
            .await?;
        if !check.success() {
            bail!("sudo refused the password; this login may not be allowed to use sudo");
        }
        Ok(Self {
            shell,
            sudo_password: Some(password.to_owned()),
        })
    }

    /// Run a shell script as root, writing what it prints to `stdout`.
    pub async fn script_into<W: Write + Send>(
        &mut self,
        script: &str,
        stdout: &mut W,
    ) -> anyhow::Result<Output> {
        let (command, stdin) = match self.sudo_password.as_deref() {
            None => ("sh -s".to_owned(), script.as_bytes().to_vec()),
            Some("") => (
                format!("{SUDO_NO_PASSWORD} sh -s"),
                script.as_bytes().to_vec(),
            ),
            Some(password) => {
                // The password goes first on stdin for sudo, then the script
                // for the shell, so neither appears in the process list.
                let mut stdin = format!("{password}\n").into_bytes();
                stdin.extend_from_slice(script.as_bytes());
                (format!("{SUDO_WITH_PASSWORD} sh -s"), stdin)
            }
        };
        let mut output = self.shell.run_into(&command, &stdin, stdout).await?;
        // Never show the password, whatever went wrong.
        if let Some(password) = &self.sudo_password {
            output.stderr =
                String::from_utf8_lossy(&redact(output.stderr.as_bytes(), password)).into_owned();
        }
        Ok(output)
    }

    /// Run a shell script as root and collect what it prints.
    pub async fn script(&mut self, script: &str) -> anyhow::Result<Output> {
        let mut stdout = Vec::new();
        let mut output = self.script_into(script, &mut stdout).await?;
        output.stdout = match &self.sudo_password {
            Some(password) => redact(&stdout, password),
            None => stdout,
        };
        Ok(output)
    }

    /// Like [`Privileged::script`], failing with the command's own words.
    pub async fn must(&mut self, what: &str, script: &str) -> anyhow::Result<String> {
        let output = self.script(script).await?;
        if !output.success() {
            bail!("{what} failed: {}", output.failure());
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

/// One argument on a systemd unit's command line. systemd expands `%`
/// specifiers and `$` variables and reads backslash escapes even inside
/// quotes, so each needs escaping for a name like "100% Gaming".
fn unit_arg(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            '\\' => out.push_str(r"\\"),
            '"' => out.push_str("\\\""),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The service. `ipv6` listens on every IPv6 and IPv4 address; without it,
/// on IPv4 only, for machines with IPv6 switched off.
fn unit(plan: &Plan, ipv6: bool) -> String {
    let listen = if ipv6 { "[::]" } else { "0.0.0.0" };
    format!(
        "[Unit]
Description=Campfire chat server
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=/usr/local/bin/campfire-server --data-dir {DATA_DIR} --listen {listen}:{port} --advertise {advertise} --name {name}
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
        advertise = unit_arg(&plan.advertise),
        name = unit_arg(&plan.name),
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

/// Prints the architecture, then "systemd" if the machine uses it, then
/// "dual-stack" if a socket on `[::]` would take both IPv6 and IPv4.
const SYSTEM_SCRIPT: &str = r#"uname -m
command -v systemctl >/dev/null && echo systemd
[ -e /proc/net/if_inet6 ] && [ "$(cat /proc/sys/net/ipv6/bindv6only 2>/dev/null)" != 1 ] && echo dual-stack
true
"#;

/// Install (or reinstall) the server. Reports each step through `step` and
/// returns the one-time owner link, if nobody has claimed the server yet.
pub async fn install<S: Shell + Send>(
    root: &mut Privileged<S>,
    plan: &Plan,
    step: impl Fn(&str),
) -> anyhow::Result<Option<String>> {
    step("Checking the server…");
    let system = root.must("Checking the system", SYSTEM_SCRIPT).await?;
    let mut lines = system.lines();
    let arch = architecture(lines.next().unwrap_or_default())?;
    let features: Vec<&str> = lines.collect();
    if !features.contains(&"systemd") {
        bail!(
            "the server needs systemd, which most Linux distributions use; this one doesn't seem to"
        );
    }
    let ipv6 = features.contains(&"dual-stack");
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
            unit(plan, ipv6)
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
            .success()
        {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    if !root
        .script("systemctl is-active --quiet campfire")
        .await?
        .success()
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
    // is-active exits non-zero for anything but "active"; only a missing
    // answer means the question itself failed.
    if output.status.is_none() {
        bail!("{}", output.failure());
    }
    Ok(output.text())
}

/// The last lines the server logged, which say why it stopped.
pub async fn failure_reason<S: Shell + Send>(root: &mut Privileged<S>) -> anyhow::Result<String> {
    root.must(
        "Reading the log",
        "journalctl -u campfire -o cat --no-pager -n 5",
    )
    .await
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

/// Make an encrypted backup on the server and stream it into `file`.
/// Returns its size in bytes.
///
/// The server writes it under /var/tmp, on disk: /tmp is often a RAM disk.
/// It arrives here in `file` plus ".partial" and gets its real name only
/// once it is complete.
pub async fn backup<S: Shell + Send>(
    root: &mut Privileged<S>,
    passphrase: &str,
    file: &Path,
) -> anyhow::Result<u64> {
    let script = format!(
        r#"set -e
work=$(mktemp -d /var/tmp/campfire-backup.XXXXXX)
trap 'rm -rf "$work"' EXIT
export CAMPFIRE_BACKUP_PASSPHRASE={}
/usr/local/bin/campfire-server backup --data-dir {DATA_DIR} --to "$work/backup.campfire-backup" >/dev/null
cat "$work/backup.campfire-backup"
"#,
        quote(passphrase)
    );
    let mut partial = file.as_os_str().to_owned();
    partial.push(".partial");
    let partial = PathBuf::from(partial);
    let result = async {
        let mut writer = std::io::BufWriter::new(std::fs::File::create(&partial)?);
        let output = root.script_into(&script, &mut writer).await?;
        let written = writer.into_inner().map_err(|error| error.into_error())?;
        written.sync_all()?;
        if !output.success() {
            bail!("the backup failed: {}", output.failure());
        }
        let mut start = [0; BACKUP_MAGIC.len()];
        let complete = std::io::Read::read_exact(&mut std::fs::File::open(&partial)?, &mut start)
            .is_ok()
            && start == BACKUP_MAGIC;
        if !complete {
            bail!("the backup that arrived is incomplete or damaged");
        }
        std::fs::rename(&partial, file)?;
        anyhow::Ok(std::fs::metadata(file)?.len())
    }
    .await;
    if result.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    result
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

    /// How its SSH key is filed among the known servers.
    fn address(&self) -> String {
        format!("{}:{}", self.host, self.ssh_port)
    }
}

/// Write `bytes` to `path` all at once: into a private temporary file
/// beside it, then renamed over it.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, path)
}

pub fn load_profile(dir: &Path) -> Option<Profile> {
    serde_json::from_slice(&std::fs::read(dir.join(PROFILE)).ok()?).ok()
}

pub fn save_profile(dir: &Path, profile: &Profile) -> std::io::Result<()> {
    write_private(
        &dir.join(PROFILE),
        &serde_json::to_vec_pretty(profile).map_err(std::io::Error::other)?,
    )
}

/// Forget the remembered server, and its SSH key too, so the same address
/// can be set up again after the server is rebuilt.
pub fn forget_profile(dir: &Path) {
    if let Some(profile) = load_profile(dir) {
        let file = dir.join(KNOWN_HOSTS);
        if let Ok(mut known) = read_known_hosts(&file)
            && known.remove(&profile.address()).is_some()
            && let Ok(bytes) = serde_json::to_vec_pretty(&known)
            && let Err(error) = write_private(&file, &bytes)
        {
            tracing::warn!("couldn't forget the server's SSH key: {error}");
        }
    }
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

/// The SSH keys of servers connected to before, by "host:port". A missing
/// file means none yet; a file that can't be read is an error rather than a
/// reason to trust whatever answers.
fn read_known_hosts(file: &Path) -> anyhow::Result<HashMap<String, String>> {
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => Err(error).with_context(|| unreadable(file))?,
    };
    serde_json::from_slice(&bytes).with_context(|| unreadable(file))
}

fn unreadable(file: &Path) -> String {
    format!(
        "Campfire Host can't read its list of servers it has connected to ({}). Move that file somewhere else and try again; you'll then be asked to check each server's key again",
        file.display()
    )
}

fn remember_host_key(file: &Path, address: &str, fingerprint: &str) -> anyhow::Result<()> {
    let mut known = read_known_hosts(file)?;
    known.insert(address.to_owned(), fingerprint.to_owned());
    write_private(file, &serde_json::to_vec_pretty(&known)?).context("saving the server's key")?;
    Ok(())
}

/// Why a server's SSH key isn't trusted yet: the person has to look at it
/// first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyQuestion {
    /// The first connection to this address.
    New { fingerprint: String },
    /// A different key was seen at this address before.
    Changed { pinned: String, fingerprint: String },
}

impl HostKeyQuestion {
    pub fn fingerprint(&self) -> &str {
        match self {
            Self::New { fingerprint } | Self::Changed { fingerprint, .. } => fingerprint,
        }
    }
}

impl std::fmt::Display for HostKeyQuestion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::New { fingerprint } => write!(
                f,
                "this is the first connection to the server, and its key ({fingerprint}) hasn't been checked"
            ),
            Self::Changed {
                pinned,
                fingerprint,
            } => write!(
                f,
                "the server's identity changed (it was {pinned}, now {fingerprint}). If you rebuilt or reinstalled it, choose “Forget this server” and set it up again. Otherwise someone may be intercepting the connection"
            ),
        }
    }
}

impl std::error::Error for HostKeyQuestion {}

/// Accepts a server's host key only if it is the one seen there before, or
/// the one the person just confirmed, like `ssh` with `known_hosts`.
struct HostKeys {
    file: PathBuf,
    address: String,
    /// The fingerprint the person confirmed after seeing it.
    confirmed: Option<String>,
    /// Set when the confirmed key was accepted, to remember it.
    accepted: Arc<Mutex<Option<String>>>,
    /// Why the key was refused.
    refused: Arc<Mutex<Option<anyhow::Error>>>,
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
        let refuse = |why: anyhow::Error| {
            *self.refused.lock().unwrap_or_else(|p| p.into_inner()) = Some(why);
            Ok(false)
        };
        let pinned = match read_known_hosts(&self.file) {
            Ok(mut known) => known.remove(&self.address),
            Err(error) => return refuse(error),
        };
        if pinned.as_deref() == Some(fingerprint.as_str()) {
            return Ok(true);
        }
        if self.confirmed.as_deref() == Some(fingerprint.as_str()) {
            *self.accepted.lock().unwrap_or_else(|p| p.into_inner()) = Some(fingerprint);
            return Ok(true);
        }
        refuse(anyhow::Error::new(match pinned {
            None => HostKeyQuestion::New { fingerprint },
            Some(pinned) => HostKeyQuestion::Changed {
                pinned,
                fingerprint,
            },
        }))
    }
}

pub struct Ssh {
    handle: russh::client::Handle<HostKeys>,
}

impl Ssh {
    /// Connect and log in. A server whose key hasn't been seen before, or
    /// has changed, is refused with a [`HostKeyQuestion`] before anything is
    /// sent to it, unless `confirmed` is that key's fingerprint.
    pub async fn connect(
        profile: &Profile,
        password: Option<&str>,
        data_dir: &Path,
        confirmed: Option<&str>,
    ) -> anyhow::Result<Self> {
        let config = Arc::new(russh::client::Config {
            inactivity_timeout: Some(Duration::from_secs(120)),
            keepalive_interval: Some(Duration::from_secs(20)),
            ..Default::default()
        });
        let accepted = Arc::new(Mutex::new(None));
        let refused = Arc::new(Mutex::new(None));
        let file = data_dir.join(KNOWN_HOSTS);
        let handler = HostKeys {
            file: file.clone(),
            address: profile.address(),
            confirmed: confirmed.map(str::to_owned),
            accepted: accepted.clone(),
            refused: refused.clone(),
        };
        let connecting =
            russh::client::connect(config, (profile.host.as_str(), profile.ssh_port), handler);
        let connected = tokio::time::timeout(Duration::from_secs(20), connecting)
            .await
            .context("the server didn't answer on the SSH port")?;
        let mut handle = match connected {
            Ok(handle) => handle,
            Err(error) => {
                let refused = refused.lock().unwrap_or_else(|p| p.into_inner()).take();
                return Err(refused.unwrap_or_else(|| error.context("couldn't connect over SSH")));
            }
        };
        let accepted = accepted.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(fingerprint) = accepted {
            remember_host_key(&file, &profile.address(), &fingerprint)?;
            tracing::info!("trusting {}'s SSH key {fingerprint}", profile.host);
        }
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
        Ok(Self { handle })
    }
}

impl Shell for Ssh {
    async fn run_into<W: Write + Send>(
        &mut self,
        command: &str,
        stdin: &[u8],
        stdout: &mut W,
    ) -> anyhow::Result<Output> {
        let mut channel = self.handle.channel_open_session().await?;
        channel.exec(true, command).await?;
        if !stdin.is_empty() {
            channel.data(stdin).await?;
        }
        channel.eof().await?;
        let mut output = Output::default();
        let mut stderr = Vec::new();
        let mut signal = None;
        while let Some(message) = channel.wait().await {
            match message {
                russh::ChannelMsg::Data { data } => stdout.write_all(&data)?,
                russh::ChannelMsg::ExtendedData { data, .. } => stderr.extend_from_slice(&data),
                russh::ChannelMsg::ExitStatus { exit_status } => {
                    output.status = Some(exit_status);
                }
                russh::ChannelMsg::ExitSignal { signal_name, .. } => signal = Some(signal_name),
                // The server wouldn't run the command at all.
                russh::ChannelMsg::Failure => {
                    stderr.extend_from_slice(b"the server refused to run the command");
                    break;
                }
                _ => {}
            }
        }
        output.stderr = String::from_utf8_lossy(&stderr).into_owned();
        if let Some(signal) = signal {
            // Killed: whatever it printed may be cut short.
            output.status = None;
            output.stderr = format!("{}\nstopped by signal {signal:?}", output.stderr)
                .trim()
                .to_owned();
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers commands from a script of (needle, status, stdout, stderr)
    /// and records what it was asked. A status of `None` is a command that
    /// never said how it ended.
    #[derive(Default)]
    struct Fake {
        answers: Vec<(&'static str, Option<u32>, &'static str, &'static str)>,
        log: Vec<(String, String)>,
    }

    impl Shell for Fake {
        async fn run_into<W: Write + Send>(
            &mut self,
            command: &str,
            stdin: &[u8],
            stdout: &mut W,
        ) -> anyhow::Result<Output> {
            let stdin = String::from_utf8_lossy(stdin).into_owned();
            let seen = format!("{command}\n{stdin}");
            self.log.push((command.to_owned(), stdin));
            let (status, printed, stderr) = self
                .answers
                .iter()
                .find(|(needle, ..)| seen.contains(needle))
                .map(|(_, status, stdout, stderr)| (*status, *stdout, *stderr))
                .unwrap_or((Some(0), "", ""));
            stdout.write_all(printed.as_bytes())?;
            Ok(Output {
                status,
                stdout: Vec::new(),
                stderr: stderr.into(),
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

    fn scripts(root: &Privileged<Fake>) -> String {
        let scripts: Vec<&str> = root
            .shell
            .log
            .iter()
            .map(|(_, stdin)| stdin.as_str())
            .collect();
        scripts.join("\n")
    }

    #[tokio::test]
    async fn installs_as_root() {
        let fake = Fake {
            answers: vec![
                ("id -u", Some(0), "0", ""),
                ("uname -m", Some(0), "x86_64\nsystemd", ""),
                (
                    "journalctl -u campfire -o cat",
                    Some(0),
                    "campfire://203.0.113.5:7443/abcdefgh#xyz",
                    "",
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
        let all = scripts(&root);
        assert!(all.contains("campfire-server-v0.1.0-linux-x86_64.tar.gz"));
        assert!(all.contains("sha256sum -c"));
        assert!(
            all.contains(r#"--name "Friday's Night""#),
            "names are quoted"
        );
        assert!(
            all.contains("--listen 0.0.0.0:7443"),
            "IPv4 only, unless IPv6 works"
        );
        assert!(all.contains("ufw allow 7443/udp"));
        assert!(all.contains("systemctl restart campfire"));
    }

    #[tokio::test]
    async fn listens_on_ipv6_too_where_it_works() {
        let fake = Fake {
            answers: vec![
                ("id -u", Some(0), "0", ""),
                ("uname -m", Some(0), "aarch64\nsystemd\ndual-stack", ""),
            ],
            ..Default::default()
        };
        let mut root = Privileged::new(fake, None).await.unwrap();
        install(&mut root, &plan(), |_| {}).await.unwrap();
        let all = scripts(&root);
        assert!(all.contains("--listen [::]:7443"));
        assert!(all.contains("linux-aarch64"));
    }

    #[test]
    fn unit_arguments_survive_systemd() {
        assert_eq!(unit_arg("100% Gaming"), r#""100%% Gaming""#);
        assert_eq!(
            unit_arg(r#"$HOME \n "quoted""#),
            r#""$$HOME \\n \"quoted\"""#
        );
        let plan = Plan {
            name: "100% Gaming".into(),
            ..plan()
        };
        let unit = unit(&plan, true);
        assert!(unit.contains(
            r#"--advertise "203.0.113.5" --name "100%% Gaming"
"#
        ));
    }

    #[tokio::test]
    async fn sudo_gets_the_password_on_stdin() {
        let fake = Fake {
            answers: vec![
                ("id -u", Some(0), "1000", ""),
                ("sudo -k -n true", Some(1), "", ""),
            ],
            ..Default::default()
        };
        let mut root = Privileged::new(fake, Some("hunter22")).await.unwrap();
        root.script("systemctl is-active campfire").await.unwrap();
        let (command, stdin) = root.shell.log.last().unwrap().clone();
        assert_eq!(
            command, "sudo -k -S -p '' sh -s",
            "ignores cached credentials"
        );
        assert!(stdin.starts_with("hunter22\n"));
        assert!(!command.contains("hunter22"), "never in the command line");

        let refused = Fake {
            answers: vec![
                ("id -u", Some(0), "1000", ""),
                ("sudo -k -n true", Some(1), "", ""),
                ("sudo -k -S", Some(1), "", ""),
            ],
            ..Default::default()
        };
        assert!(Privileged::new(refused, Some("wrong")).await.is_err());
        let keyless = Fake {
            answers: vec![
                ("id -u", Some(0), "1000", ""),
                ("sudo -k -n true", Some(1), "", ""),
            ],
            ..Default::default()
        };
        assert!(Privileged::new(keyless, None).await.is_err());
    }

    #[tokio::test]
    async fn the_password_never_shows_in_errors() {
        let fake = Fake {
            answers: vec![
                ("id -u", Some(0), "1000", ""),
                ("sudo -k -n true", Some(1), "", ""),
                ("systemctl", Some(127), "", "sh: 1: hunter22: not found"),
            ],
            ..Default::default()
        };
        let mut root = Privileged::new(fake, Some("hunter22")).await.unwrap();
        let error = root.must("Restarting", "systemctl restart campfire").await;
        let error = format!("{:#}", error.unwrap_err());
        assert!(!error.contains("hunter22"), "{error}");
        assert!(error.contains("********"));
    }

    #[tokio::test]
    async fn backups_stream_into_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("vps.campfire-backup");
        let fake = Fake {
            answers: vec![
                ("id -u", Some(0), "0", ""),
                (
                    "campfire-server backup",
                    Some(0),
                    "age-encryption.org/v1\nsecret",
                    "",
                ),
            ],
            ..Default::default()
        };
        let mut root = Privileged::new(fake, None).await.unwrap();
        let size = backup(&mut root, "correct horse", &file).await.unwrap();
        assert_eq!(size, 28);
        assert!(std::fs::read(&file).unwrap().starts_with(BACKUP_MAGIC));
        assert!(
            scripts(&root).contains("mktemp -d /var/tmp/"),
            "staged on disk"
        );
    }

    #[tokio::test]
    async fn a_cut_off_backup_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("vps.campfire-backup");
        for (status, stdout) in [
            // The connection dropped: no exit status at all.
            (None, "age-encryption.org/v1\nhalf of it"),
            // Something else came out.
            (Some(0), "Error: nope"),
        ] {
            let fake = Fake {
                answers: vec![
                    ("id -u", Some(0), "0", ""),
                    ("campfire-server backup", status, stdout, ""),
                ],
                ..Default::default()
            };
            let mut root = Privileged::new(fake, None).await.unwrap();
            assert!(backup(&mut root, "correct horse", &file).await.is_err());
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    }

    #[tokio::test]
    async fn refuses_unknown_systems() {
        let fake = Fake {
            answers: vec![
                ("id -u", Some(0), "0", ""),
                ("uname -m", Some(0), "riscv64\nsystemd", ""),
            ],
            ..Default::default()
        };
        let mut root = Privileged::new(fake, None).await.unwrap();
        let error = install(&mut root, &plan(), |_| {}).await.unwrap_err();
        assert!(error.to_string().contains("riscv64"));
    }

    #[test]
    fn forgetting_a_server_forgets_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let profile = Profile {
            host: "203.0.113.5".into(),
            ssh_port: 22,
            user: "root".into(),
            key: None,
            name: "Test".into(),
            port: 7443,
        };
        save_profile(dir.path(), &profile).unwrap();
        let known = dir.path().join(KNOWN_HOSTS);
        remember_host_key(&known, "203.0.113.5:22", "SHA256:old").unwrap();
        remember_host_key(&known, "198.51.100.1:22", "SHA256:other").unwrap();
        forget_profile(dir.path());
        assert!(load_profile(dir.path()).is_none());
        let left = read_known_hosts(&known).unwrap();
        assert_eq!(left.len(), 1);
        assert!(left.contains_key("198.51.100.1:22"), "others stay");
    }

    /// A tiny SSH server: password "letmein", and every command answers
    /// with its stdin, upper-cased, and exit status 3.
    mod server {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use russh::server::{Auth, Msg, Session};
        use russh::{Channel, ChannelId};

        /// How many times anyone tried to log in.
        pub static LOGINS: AtomicUsize = AtomicUsize::new(0);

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
                LOGINS.fetch_add(1, Ordering::SeqCst);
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
        use std::sync::atomic::Ordering;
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
        // The first time, the key has to be confirmed before anything is
        // sent.
        let first = Ssh::connect(&profile, Some("letmein"), dir.path(), None)
            .await
            .err()
            .unwrap();
        let Some(HostKeyQuestion::New { fingerprint }) = first.downcast_ref() else {
            panic!("expected a question, got {first:#}");
        };
        assert!(fingerprint.starts_with("SHA256:"));
        assert_eq!(server::LOGINS.load(Ordering::SeqCst), 0, "no password sent");

        assert!(
            Ssh::connect(&profile, Some("wrong"), dir.path(), Some(fingerprint))
                .await
                .is_err()
        );
        let mut ssh = Ssh::connect(&profile, Some("letmein"), dir.path(), Some(fingerprint))
            .await
            .unwrap();
        let output = ssh.run("anything", b"hello").await.unwrap();
        assert_eq!((output.status, output.text().as_str()), (Some(3), "HELLO"));

        // The host key was remembered; a different key at the same address
        // is refused.
        Ssh::connect(&profile, Some("letmein"), dir.path(), None)
            .await
            .unwrap();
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
        let mut pinned = read_known_hosts(&known).unwrap();
        let fingerprint = pinned.remove(&format!("127.0.0.1:{port}")).unwrap();
        pinned.insert(format!("127.0.0.1:{impostor_port}"), fingerprint);
        std::fs::write(&known, serde_json::to_vec(&pinned).unwrap()).unwrap();
        let moved = Profile {
            ssh_port: impostor_port,
            ..profile.clone()
        };
        let refused = Ssh::connect(&moved, Some("letmein"), dir.path(), None)
            .await
            .err()
            .unwrap();
        assert!(
            matches!(
                refused.downcast_ref(),
                Some(HostKeyQuestion::Changed { .. })
            ),
            "a changed host key is refused"
        );

        // A list of known servers that can't be read is not a reason to
        // trust whoever answers.
        std::fs::write(&known, b"{ not json").unwrap();
        let unreadable = Ssh::connect(&profile, Some("letmein"), dir.path(), None)
            .await
            .err()
            .unwrap();
        assert!(unreadable.downcast_ref::<HostKeyQuestion>().is_none());
        assert!(format!("{unreadable:#}").contains("can't read"));
        assert_eq!(std::fs::read(&known).unwrap(), b"{ not json", "left alone");
    }

    #[test]
    fn quoting_survives_quotes() {
        assert_eq!(quote("it's"), r"'it'\''s'");
    }
}
