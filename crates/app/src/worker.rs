//! One background task per server: connect, log in, stream events, and
//! reconnect with backoff when the connection drops. Everything it learns is
//! posted to the UI thread as an [`Update`].

use std::sync::Arc;
use std::time::Duration;

use campfire_client::proto::{
    ChannelId, ErrorCode, Event, InviteLink, Message, ServerAddress, Snapshot, close,
};
use campfire_client::{Client, ClientError, Session};

pub type ServerKey = u64;
pub type Poster = Arc<dyn Fn(Update) + Send + Sync>;

const MAX_BACKOFF: Duration = Duration::from_secs(30);

pub enum Auth {
    Resume(String),
    Register {
        invite: InviteLink,
        username: String,
        password: String,
    },
    Login {
        username: String,
        password: String,
    },
}

pub enum Update {
    Status {
        key: ServerKey,
        text: String,
    },
    /// Logged in with a new session token worth saving.
    Authed {
        key: ServerKey,
        session: Session,
    },
    /// The first login of a join or login attempt failed; give up.
    AuthFailed {
        key: ServerKey,
        message: String,
    },
    /// The saved session no longer works; the user must log in again.
    SessionEnded {
        key: ServerKey,
    },
    Ready {
        key: ServerKey,
        client: Arc<Client>,
        snapshot: Snapshot,
    },
    Event {
        key: ServerKey,
        event: Event,
    },
    History {
        key: ServerKey,
        channel: ChannelId,
        messages: Vec<Message>,
    },
    HistoryFailed {
        key: ServerKey,
        channel: ChannelId,
        message: String,
    },
    SendFailed {
        text: String,
        message: String,
    },
    InviteCreated {
        link: String,
    },
    Notice(String),
}

/// How this device appears in the account's list of sessions.
pub fn device_label() -> String {
    let system = match std::env::consts::OS {
        "linux" => "Linux",
        "windows" => "Windows",
        "macos" => "macOS",
        "android" => "Android",
        other => other,
    };
    if cfg!(target_os = "android") {
        "Android phone".into()
    } else {
        format!("{system} desktop")
    }
}

/// A short explanation of a failure, fit for showing to a person.
pub fn describe(error: &ClientError) -> String {
    match error {
        ClientError::Api(api) => api.message.clone(),
        ClientError::Connection(_) | ClientError::Connect(_) | ClientError::Resolve(_) => {
            "Can't reach the server. Check the link and that the server is running.".into()
        }
        other => other.to_string(),
    }
}

pub async fn run(key: ServerKey, address: ServerAddress, mut auth: Auth, post: Poster) {
    let status = |text: &str| {
        post(Update::Status {
            key,
            text: text.into(),
        })
    };
    let mut backoff = Duration::from_secs(1);
    let mut first_attempt = true;
    loop {
        let fresh_login = !matches!(auth, Auth::Resume(_));
        let attempt = connect_and_login(&address, &auth).await;
        let (client, mut events, session) = match attempt {
            Ok(connected) => connected,
            Err(error) => {
                let rejected = matches!(&error, ClientError::Api(api)
                    if api.code == ErrorCode::InvalidCredentials);
                if first_attempt && fresh_login {
                    post(Update::AuthFailed {
                        key,
                        message: describe(&error),
                    });
                    return;
                }
                if rejected {
                    post(Update::SessionEnded { key });
                    return;
                }
                status(&format!("Offline · retrying in {}s", backoff.as_secs()));
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };
        first_attempt = false;
        if fresh_login {
            post(Update::Authed {
                key,
                session: session.clone(),
            });
        }
        auth = Auth::Resume(session.token);

        let client = Arc::new(client);
        match client.snapshot().await {
            Ok(snapshot) => post(Update::Ready {
                key,
                client: client.clone(),
                snapshot,
            }),
            Err(error) => {
                status(&describe(&error));
                tokio::time::sleep(backoff).await;
                continue;
            }
        }
        backoff = Duration::from_secs(1);
        while let Some(event) = events.recv().await {
            post(Update::Event { key, event });
        }
        if client.server_close_code() == Some(close::SESSION_ENDED) {
            post(Update::SessionEnded { key });
            return;
        }
        status("Connection lost · reconnecting");
        tokio::time::sleep(backoff).await;
    }
}

async fn connect_and_login(
    address: &ServerAddress,
    auth: &Auth,
) -> Result<(Client, campfire_client::Events, Session), ClientError> {
    let (client, events) = Client::connect(address).await?;
    let session = match auth {
        Auth::Resume(token) => client.resume(token).await,
        Auth::Register {
            invite,
            username,
            password,
        } => {
            client
                .register(invite, username, password, &device_label())
                .await
        }
        Auth::Login { username, password } => {
            client.login(username, password, &device_label()).await
        }
    };
    match session {
        Ok(session) => Ok((client, events, session)),
        Err(error) => {
            client.close().await;
            Err(error)
        }
    }
}
