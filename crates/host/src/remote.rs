//! The background task that looks after a server on a VPS, over one SSH
//! connection kept open while Campfire Host runs.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::mpsc;

use crate::config::{self, Passphrases};
use crate::hosting::{Poster, Update};
use crate::vps::{self, HostKeyQuestion, Privileged, Profile, Ssh};

const REFRESH_EVERY: Duration = Duration::from_secs(60);
/// How long a backup waits for the system's password store.
const PASSPHRASE_WAIT: Duration = Duration::from_secs(60);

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
    /// The person checked the server's key fingerprint: carry on logging in.
    TrustKey,
    /// The person didn't want to trust the key.
    DistrustKey,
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

/// Logging in to set up a new server, or to look after the remembered one.
enum Login {
    Install(Profile),
    Connect(Profile),
}

impl Login {
    fn profile(&self) -> &Profile {
        match self {
            Self::Install(profile) | Self::Connect(profile) => profile,
        }
    }
}

/// A login held back until the person has looked at the server's key.
struct AwaitingKey {
    login: Login,
    password: Option<String>,
    fingerprint: String,
}

pub async fn run(
    data_dir: PathBuf,
    mut commands: mpsc::UnboundedReceiver<RemoteCommand>,
    post: Poster,
    passphrases: Passphrases,
) {
    let mut connection: Option<Connection> = None;
    let mut awaiting: Option<AwaitingKey> = None;
    let mut tick = tokio::time::interval(REFRESH_EVERY);
    loop {
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { break };
                match command {
                    RemoteCommand::Quit => break,
                    RemoteCommand::Install { profile, password } => {
                        let login = Login::Install(profile);
                        (connection, awaiting) =
                            log_in(&data_dir, login, password, None, &post).await;
                    }
                    RemoteCommand::Connect { password } => {
                        let Some(profile) = vps::load_profile(&data_dir) else {
                            post(Update::VpsBusy(false, String::new()));
                            continue;
                        };
                        let login = Login::Connect(profile);
                        (connection, awaiting) =
                            log_in(&data_dir, login, password, None, &post).await;
                    }
                    RemoteCommand::TrustKey => match awaiting.take() {
                        Some(held) => {
                            (connection, awaiting) = log_in(
                                &data_dir,
                                held.login,
                                held.password,
                                Some(held.fingerprint),
                                &post,
                            )
                            .await;
                        }
                        None => post(Update::VpsBusy(false, String::new())),
                    },
                    RemoteCommand::DistrustKey => {
                        if awaiting.take().is_some() {
                            post(Update::VpsFailed(
                                "Not connected: the server's key wasn't confirmed.".into(),
                            ));
                        }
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
                        } else {
                            post(Update::VpsBusy(false, String::new()));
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
                        } else {
                            post(Update::VpsBusy(false, String::new()));
                        }
                    }
                    RemoteCommand::Invite { uses, days } => match connection.as_mut() {
                        Some(current) => {
                            let plan = current.profile.plan();
                            match vps::invite(&mut current.root, &plan, uses, days).await {
                                Ok(link) => post(Update::Invite(link)),
                                Err(error) => post(Update::InviteFailed(format!("{error:#}"))),
                            }
                        }
                        None => post(Update::InviteFailed("Not connected to the server.".into())),
                    },
                    RemoteCommand::Backup => match connection.as_mut() {
                        Some(current) => backup(&data_dir, current, &post, &passphrases).await,
                        None => post(Update::BackingUp(false)),
                    },
                    RemoteCommand::Forget => {
                        connection = None;
                        awaiting = None;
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

/// Log in, and install too when setting up. A key that hasn't been checked
/// yet holds the login back and asks the person about it instead.
async fn log_in(
    data_dir: &Path,
    login: Login,
    password: Option<String>,
    confirmed: Option<String>,
    post: &Poster,
) -> (Option<Connection>, Option<AwaitingKey>) {
    let installing = matches!(login, Login::Install(_));
    post(Update::VpsBusy(
        true,
        if installing {
            "Logging in…"
        } else {
            "Connecting…"
        }
        .into(),
    ));
    let profile = login.profile().clone();
    let result = match connect(
        data_dir,
        &profile,
        password.as_deref(),
        confirmed.as_deref(),
    )
    .await
    {
        Ok(mut root) if installing => install(data_dir, &mut root, &profile, post)
            .await
            .map(|link| (root, Some(link))),
        other => other.map(|root| (root, None)),
    };
    let outcome = match result {
        Ok((root, link)) => {
            let mut connection = Connection { root, profile };
            match link {
                Some(link) => post(Update::VpsInstalled(link)),
                None => refresh(Some(&mut connection), post).await,
            }
            (Some(connection), None)
        }
        Err(error) => match error.downcast_ref::<HostKeyQuestion>() {
            // A changed key on the remembered server is refused outright: the
            // way past it is forgetting the server and setting it up again.
            Some(question) if installing || matches!(question, HostKeyQuestion::New { .. }) => {
                let pinned = match question {
                    HostKeyQuestion::Changed { pinned, .. } => Some(pinned.clone()),
                    HostKeyQuestion::New { .. } => None,
                };
                let fingerprint = question.fingerprint().to_owned();
                post(Update::VpsConfirmKey {
                    fingerprint: fingerprint.clone(),
                    pinned,
                });
                let awaiting = AwaitingKey {
                    login,
                    password,
                    fingerprint,
                };
                (None, Some(awaiting))
            }
            _ => {
                post(Update::VpsFailed(format!("{error:#}")));
                (None, None)
            }
        },
    };
    post(Update::VpsBusy(false, String::new()));
    outcome
}

async fn connect(
    data_dir: &Path,
    profile: &Profile,
    password: Option<&str>,
    confirmed: Option<&str>,
) -> anyhow::Result<Privileged<Ssh>> {
    let ssh = Ssh::connect(profile, password, data_dir, confirmed).await?;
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
    root: &mut Privileged<Ssh>,
    profile: &Profile,
    post: &Poster,
) -> anyhow::Result<Option<String>> {
    let step = |text: &str| post(Update::VpsBusy(true, text.into()));
    let link = vps::install(root, &profile.plan(), step).await?;
    vps::save_profile(data_dir, profile)?;
    tracing::info!("installed Campfire on {}", profile.host);
    Ok(link)
}

async fn refresh(connection: Option<&mut Connection>, post: &Poster) {
    let Some(current) = connection else { return };
    match vps::status(&mut current.root).await {
        Ok(state) => {
            // Say why it stopped, from the end of its log.
            let reason = if state == "failed" {
                vps::failure_reason(&mut current.root).await.ok()
            } else {
                None
            };
            post(Update::VpsState(state, reason));
        }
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

async fn backup(
    data_dir: &Path,
    current: &mut Connection,
    post: &Poster,
    passphrases: &Passphrases,
) {
    post(Update::BackingUp(true));
    let Some(passphrase) = passphrases.get(PASSPHRASE_WAIT).await else {
        post(Update::BackingUp(false));
        post(Update::Notice("Set a backup passphrase first.".into()));
        return;
    };
    let folder = config::load(data_dir)
        .map(|c| c.backup_folder())
        .unwrap_or_else(config::default_backup_folder);
    let stamp = chrono::Local::now().format("%Y-%m-%d-%H%M");
    let file = folder.join(format!(
        "{}-{stamp}.{}",
        current
            .profile
            .host
            .replace(|c: char| !c.is_alphanumeric(), "-"),
        campfire_server::backup::EXTENSION
    ));
    let result = async {
        std::fs::create_dir_all(&folder)?;
        vps::backup(&mut current.root, &passphrase, &file).await
    }
    .await;
    post(Update::BackingUp(false));
    match result {
        Ok(size) => {
            tracing::info!("backed up the VPS to {} ({size} bytes)", file.display());
            post(Update::Notice(format!("Backed up to {}", file.display())));
        }
        Err(error) => post(Update::Notice(format!("{error:#}"))),
    }
}
