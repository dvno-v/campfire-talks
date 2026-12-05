//! The background task that looks after a server on a VPS, over one SSH
//! connection kept open while Campfire Host runs.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::mpsc;

use crate::config;
use crate::hosting::{Poster, Update};
use crate::vps::{self, Privileged, Profile, Ssh};

const REFRESH_EVERY: Duration = Duration::from_secs(60);

pub enum RemoteCommand {
    /// Install on a new server and remember it.
    Install {
        profile: Profile,
        password: Option<String>,
    },
    /// Log in to the remembered server.
    Connect {
        password: Option<String>,
    },
    Refresh,
    Control(String),
    /// Install the server version that matches this app.
    Update,
    Invite {
        uses: u32,
        days: u64,
    },
    Backup,
    Forget,
    Quit,
}

struct Connection {
    root: Privileged<Ssh>,
    profile: Profile,
}

pub async fn run(
    data_dir: PathBuf,
    mut commands: mpsc::UnboundedReceiver<RemoteCommand>,
    post: Poster,
) {
    let mut connection: Option<Connection> = None;
    let mut tick = tokio::time::interval(REFRESH_EVERY);
    loop {
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { break };
                match command {
                    RemoteCommand::Quit => break,
                    RemoteCommand::Install { profile, password } => {
                        post(Update::VpsBusy(true, "Logging in…".into()));
                        match install(&data_dir, &profile, password.as_deref(), &post).await {
                            Ok((root, link)) => {
                                connection = Some(Connection { root, profile });
                                post(Update::VpsInstalled(link));
                            }
                            Err(error) => post(Update::VpsFailed(format!("{error:#}"))),
                        }
                        post(Update::VpsBusy(false, String::new()));
                    }
                    RemoteCommand::Connect { password } => {
                        let Some(profile) = vps::load_profile(&data_dir) else { continue };
                        post(Update::VpsBusy(true, "Connecting…".into()));
                        match connect(&data_dir, &profile, password.as_deref()).await {
                            Ok(root) => {
                                connection = Some(Connection { root, profile });
                                refresh(connection.as_mut(), &post).await;
                            }
                            Err(error) => post(Update::VpsFailed(format!("{error:#}"))),
                        }
                        post(Update::VpsBusy(false, String::new()));
                    }
                    RemoteCommand::Refresh => refresh(connection.as_mut(), &post).await,
                    RemoteCommand::Control(action) => {
                        if let Some(current) = connection.as_mut() {
                            post(Update::VpsBusy(true, format!("{}ing…", capitalize(&action))));
                            if let Err(error) = vps::control(&mut current.root, &action).await {
                                post(Update::Notice(format!("{error:#}")));
                            }
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            post(Update::VpsBusy(false, String::new()));
                            refresh(Some(current), &post).await;
                        }
                    }
                    RemoteCommand::Update => {
                        if let Some(current) = connection.as_mut() {
                            let plan = current.profile.plan();
                            let step = |text: &str| post(Update::VpsBusy(true, text.into()));
                            match vps::install(&mut current.root, &plan, step).await {
                                Ok(_) => post(Update::Notice(format!("Updated to Campfire {}.", plan.version))),
                                Err(error) => post(Update::Notice(format!("{error:#}"))),
                            }
                            post(Update::VpsBusy(false, String::new()));
                            refresh(Some(current), &post).await;
                        }
                    }
                    RemoteCommand::Invite { uses, days } => {
                        if let Some(current) = connection.as_mut() {
                            let plan = current.profile.plan();
                            match vps::invite(&mut current.root, &plan, uses, days).await {
                                Ok(link) => post(Update::Invite(link)),
                                Err(error) => post(Update::Notice(format!("{error:#}"))),
                            }
                        }
                    }
                    RemoteCommand::Backup => {
                        if let Some(current) = connection.as_mut() {
                            backup(&data_dir, current, &post).await;
                        }
                    }
                    RemoteCommand::Forget => {
                        connection = None;
                        vps::forget_profile(&data_dir);
                    }
                }
            }
            _ = tick.tick() => refresh(connection.as_mut(), &post).await,
        }
    }
}

fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

async fn connect(
    data_dir: &Path,
    profile: &Profile,
    password: Option<&str>,
) -> anyhow::Result<Privileged<Ssh>> {
    let ssh = Ssh::connect(profile, password, data_dir).await?;
    if let Some(key) = &ssh.new_host_key {
        tracing::info!("trusting {}'s SSH host key {key}", profile.host);
    }
    // A key login has no password to give sudo; a password login reuses it.
    let sudo_password = if profile.key.is_none() {
        password
    } else {
        None
    };
    Privileged::new(ssh, sudo_password).await
}

async fn install(
    data_dir: &Path,
    profile: &Profile,
    password: Option<&str>,
    post: &Poster,
) -> anyhow::Result<(Privileged<Ssh>, Option<String>)> {
    let mut root = connect(data_dir, profile, password).await?;
    let step = |text: &str| post(Update::VpsBusy(true, text.into()));
    let link = vps::install(&mut root, &profile.plan(), step).await?;
    vps::save_profile(data_dir, profile)?;
    tracing::info!("installed Campfire on {}", profile.host);
    Ok((root, link))
}

async fn refresh(connection: Option<&mut Connection>, post: &Poster) {
    let Some(current) = connection else { return };
    match vps::status(&mut current.root).await {
        Ok(state) => post(Update::VpsState(state)),
        Err(error) => {
            post(Update::VpsFailed(format!("Lost the connection: {error:#}")));
            return;
        }
    }
    if let Ok(link) = vps::owner_link(&mut current.root).await {
        post(Update::VpsOwnerLink(link));
    }
    if let Ok(log) = vps::logs(&mut current.root).await {
        post(Update::VpsLogs(log));
    }
}

async fn backup(data_dir: &Path, current: &mut Connection, post: &Poster) {
    let Some(passphrase) = config::load_passphrase(data_dir) else {
        post(Update::Notice("Set a backup passphrase first.".into()));
        return;
    };
    post(Update::BackingUp(true));
    let result = async {
        let bytes = vps::backup(&mut current.root, &passphrase).await?;
        let folder = config::load(data_dir)
            .map(|c| c.backup_folder())
            .unwrap_or_else(config::default_backup_folder);
        std::fs::create_dir_all(&folder)?;
        let stamp = chrono::Local::now().format("%Y-%m-%d-%H%M");
        let file = folder.join(format!(
            "{}-{stamp}.{}",
            current
                .profile
                .host
                .replace(|c: char| !c.is_alphanumeric(), "-"),
            campfire_server::backup::EXTENSION
        ));
        std::fs::write(&file, bytes)?;
        anyhow::Ok(file)
    }
    .await;
    post(Update::BackingUp(false));
    match result {
        Ok(file) => post(Update::Notice(format!("Backed up to {}", file.display()))),
        Err(error) => post(Update::Notice(format!("{error:#}"))),
    }
}
