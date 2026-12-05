//! One background task per server: connect, log in, stream events, and
//! reconnect with backoff when the connection drops. Everything it learns is
//! handed to the UI thread as a [`Job`].

use std::sync::Arc;
use std::time::Duration;

use campfire_client::proto::{ErrorCode, InviteLink, ParseError, ServerAddress, close};
use campfire_client::{Client, ClientError, Session};

use crate::controller::{Controller, Job};

pub type ServerKey = u64;
pub type Poster = Arc<dyn Fn(Job) + Send + Sync>;

const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// How long to wait after the server said too many logins came from this
/// network.
const RATE_LIMIT_WAIT: Duration = Duration::from_secs(60);
/// How long to wait before trying a server that won't work as it is (a
/// changed identity or another version) again.
const HOPELESS_WAIT: Duration = Duration::from_secs(5 * 60);

pub const WRONG_IDENTITY: &str = "This server's identity changed. If the host didn't reinstall it, someone may be intercepting the connection. Ask them for a new invite link.";
pub const OTHER_VERSION: &str = "This server runs a different version of Campfire. Update the app, or ask the host to update the server.";
const RATE_LIMITED: &str =
    "Too many people tried to connect from this network. Campfire tries again in a minute.";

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
            let mut message = api.message.trim().to_owned();
            if message.is_empty() {
                return match api.code {
                    ErrorCode::RateLimited => "That's a lot at once. Wait a moment and try again.",
                    ErrorCode::Forbidden => "You aren't allowed to do that here.",
                    _ => "The server couldn't do that. Try again in a moment.",
                }
                .into();
            }
            if let Some(first) = message.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            if !message.ends_with(['.', '!', '?']) {
                message.push('.');
            }
            message
        }
        ClientError::Connection(_)
        | ClientError::Connect(_)
        | ClientError::Resolve(_)
        | ClientError::Io(_) => {
            "Can't reach the server. Check the link, your connection, and that the server is running.".into()
        }
        ClientError::WrongIdentity => WRONG_IDENTITY.into(),
        ClientError::Incompatible => OTHER_VERSION.into(),
        ClientError::TimedOut => "The server didn't answer. Try again in a moment.".into(),
        _ => "Lost the connection to the server. Try again in a moment.".into(),
    }
}

/// What's wrong with an invite link, in words for the person who pasted it.
pub fn invite_problem(error: &ParseError) -> &'static str {
    match error {
        ParseError::Scheme => "That isn't a Campfire invite link. Those start with campfire://",
        _ => "This invite link is incomplete. Ask your friend to send it again and copy all of it.",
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

/// How long to wait before trying again after `error`, and what to tell the
/// person meanwhile, if more than "Offline".
fn retry_after(error: &ClientError, backoff: Duration) -> (Duration, &'static str) {
    match error {
        ClientError::WrongIdentity => (HOPELESS_WAIT, WRONG_IDENTITY),
        ClientError::Incompatible => (HOPELESS_WAIT, OTHER_VERSION),
        ClientError::Api(api) if api.code == ErrorCode::RateLimited => {
            (RATE_LIMIT_WAIT, RATE_LIMITED)
        }
        _ => (backoff, ""),
    }
}

pub async fn run(key: ServerKey, address: ServerAddress, mut auth: Auth, post: Poster) {
    let status = |text: &str, problem: Option<&str>| {
        let text = text.to_owned();
        let problem = problem.map(str::to_owned);
        post(Box::new(move |c: &mut Controller| {
            c.set_status(key, text, problem)
        }))
    };
    let mut backoff = Duration::from_secs(1);
    let mut first_attempt = true;
    loop {
        if !first_attempt {
            status("Reconnecting…", None);
        }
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
                first_attempt = false;
                let (wait, problem) = retry_after(&error, backoff);
                status("Offline", Some(problem));
                tokio::time::sleep(wait).await;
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
                // The event reader holds the connection too: close it rather
                // than leave it open next to the new one.
                client.say_goodbye();
                drop(events);
                let (wait, problem) = retry_after(&error, backoff);
                status("Offline", Some(problem));
                tokio::time::sleep(wait).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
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
        status("Reconnecting…", None);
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

#[cfg(test)]
mod tests {
    use super::*;
    use campfire_client::proto::ApiError;

    #[test]
    fn failures_read_plainly() {
        assert_eq!(describe(&ClientError::WrongIdentity), WRONG_IDENTITY);
        assert_eq!(describe(&ClientError::Incompatible), OTHER_VERSION);
        assert!(describe(&ClientError::Unexpected).starts_with("Lost the connection"));
        let api = ClientError::Api(ApiError::new(ErrorCode::NotFound, "no such channel"));
        assert_eq!(describe(&api), "No such channel.");
        let busy = ClientError::Api(ApiError::new(ErrorCode::RateLimited, ""));
        assert!(describe(&busy).starts_with("That's a lot at once"));
        let busy = ClientError::Api(ApiError::new(ErrorCode::RateLimited, "slow down"));
        assert_eq!(
            retry_after(&busy, Duration::from_secs(2)).0,
            RATE_LIMIT_WAIT
        );
        assert_eq!(
            retry_after(&ClientError::TimedOut, Duration::from_secs(2)),
            (Duration::from_secs(2), "")
        );
        assert!(invite_problem(&ParseError::MissingFingerprint).contains("incomplete"));
    }
}
