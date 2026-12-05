//! One background task per server: connect, log in, stream events, and
//! reconnect with backoff when the connection drops. Everything it learns is
//! handed to the UI thread as a [`Job`].

use std::sync::Arc;
use std::time::Duration;

use campfire_client::proto::{ErrorCode, InviteLink, ServerAddress, close};
use campfire_client::{Client, ClientError, Session};

use crate::controller::{Controller, Job};

pub type ServerKey = u64;
pub type Poster = Arc<dyn Fn(Job) + Send + Sync>;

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

/// How this device appears in the account's list of sessions.
pub fn device_label() -> String {
    match std::env::consts::OS {
        "android" => "Android phone".into(),
        "linux" => "Linux computer".into(),
        "windows" => "Windows computer".into(),
        "macos" => "Mac".into(),
        other => format!("{other} device"),
    }
}

/// A short explanation of a failure, fit for showing to a person.
pub fn describe(error: &ClientError) -> String {
    match error {
        ClientError::Api(api) => {
            let mut message = api.message.clone();
            if let Some(first) = message.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            message
        }
        ClientError::Connection(_) | ClientError::Connect(_) | ClientError::Resolve(_) => {
            "Can't reach the server. Check the link, your connection, and that the server is running.".into()
        }
        other => other.to_string(),
    }
}

/// Why the server ended the connection for good, if it did.
fn ended_reason(client: &Client) -> Option<&'static str> {
    match client.server_close_code()? {
        close::SESSION_ENDED => Some("You were logged out on this device."),
        close::REMOVED => {
            Some("A moderator removed you from this server. A new invite brings you back.")
        }
        close::BANNED => Some("You were banned from this server."),
        close::ACCOUNT_DELETED => Some("Your account on this server was deleted."),
        _ => None,
    }
}

pub async fn run(key: ServerKey, address: ServerAddress, mut auth: Auth, post: Poster) {
    let status = |text: String| post(Box::new(move |c: &mut Controller| c.set_status(key, text)));
    let mut backoff = Duration::from_secs(1);
    let mut first_attempt = true;
    loop {
        let fresh_login = !matches!(auth, Auth::Resume(_));
        let (client, mut events, session) = match connect_and_login(&address, &auth).await {
            Ok(connected) => connected,
            Err(error) => {
                let rejected = matches!(&error, ClientError::Api(api)
                    if matches!(api.code, ErrorCode::InvalidCredentials | ErrorCode::Forbidden));
                if first_attempt && fresh_login {
                    let message = describe(&error);
                    post(Box::new(move |c: &mut Controller| {
                        c.auth_failed(key, message)
                    }));
                    return;
                }
                if rejected {
                    let message = describe(&error);
                    post(Box::new(move |c: &mut Controller| {
                        c.session_ended(key, message)
                    }));
                    return;
                }
                status(format!("Offline · retrying in {}s", backoff.as_secs()));
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };
        first_attempt = false;
        if fresh_login {
            let session = session.clone();
            post(Box::new(move |c: &mut Controller| c.authed(key, session)));
        }
        auth = Auth::Resume(session.token);

        let client = Arc::new(client);
        match client.snapshot().await {
            Ok(snapshot) => {
                let client = client.clone();
                post(Box::new(move |c: &mut Controller| {
                    c.ready(key, client, snapshot)
                }));
            }
            Err(error) => {
                status(describe(&error));
                tokio::time::sleep(backoff).await;
                continue;
            }
        }
        backoff = Duration::from_secs(1);
        while let Some(event) = events.recv().await {
            post(Box::new(move |c: &mut Controller| c.event(key, event)));
        }
        if let Some(reason) = ended_reason(&client) {
            post(Box::new(move |c: &mut Controller| {
                c.session_ended(key, reason.into())
            }));
            return;
        }
        status("Reconnecting…".into());
        tokio::time::sleep(backoff).await;
    }
}

async fn connect_and_login(
    address: &ServerAddress,
    auth: &Auth,
) -> Result<(Client, campfire_client::Events, Session), ClientError> {
    let (client, events) = Client::connect(address).await?;
    let device = device_label();
    let session = match auth {
        Auth::Resume(token) => client.resume(token).await,
        Auth::Register {
            invite,
            username,
            password,
        } => client.register(invite, username, password, &device).await,
        Auth::Login { username, password } => client.login(username, password, &device).await,
    };
    match session {
        Ok(session) => Ok((client, events, session)),
        Err(error) => {
            client.close().await;
            Err(error)
        }
    }
}
