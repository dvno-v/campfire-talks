//! Real server, real QUIC clients, on localhost.

use std::time::Duration;

use campfire_client::proto::{ApiError, ErrorCode, Event, InviteLink, Role, close};
use campfire_client::{Client, ClientError, Events};
use campfire_server::{Config, ServerHandle};

const PASSWORD: &str = "a long enough password";

async fn start(dir: &std::path::Path) -> ServerHandle {
    campfire_server::start(Config {
        data_dir: dir.to_path_buf(),
        listen: "127.0.0.1:0".parse().unwrap(),
        advertise_host: "127.0.0.1".into(),
        server_name: "Test Fire".into(),
    })
    .await
    .expect("server starts")
}

async fn next_event(events: &mut Events) -> Event {
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("event arrives in time")
        .expect("event stream open")
}

fn api_code(result: Result<impl std::fmt::Debug, ClientError>) -> ErrorCode {
    match result {
        Err(ClientError::Api(ApiError { code, .. })) => code,
        other => panic!("expected an API error, got {other:?}"),
    }
}

/// Server with its owner registered; returns the owner's client.
async fn server_with_owner(dir: &std::path::Path) -> (ServerHandle, Client, Events, InviteLink) {
    let server = start(dir).await;
    let owner_invite = server
        .owner_invite
        .clone()
        .expect("fresh server has an owner invite");
    let (owner, owner_events) = Client::connect(&owner_invite.server).await.unwrap();
    let session = owner
        .register(&owner_invite, "ash", PASSWORD)
        .await
        .unwrap();
    assert_eq!(session.user.role, Role::Owner);
    (server, owner, owner_events, owner_invite)
}

#[tokio::test]
async fn friends_join_and_chat() {
    let dir = tempfile::tempdir().unwrap();
    let (server, owner, mut owner_events, owner_invite) = server_with_owner(dir.path()).await;

    // The owner invite is single-use.
    let (stranger, _) = Client::connect(&owner_invite.server).await.unwrap();
    assert_eq!(
        api_code(stranger.register(&owner_invite, "mallory", PASSWORD).await),
        ErrorCode::InvalidCredentials
    );

    let invite = owner
        .create_invite(server.address(), 5, Duration::from_secs(3600))
        .await
        .unwrap();
    let invite: InviteLink = invite
        .to_string()
        .parse()
        .expect("link survives sharing as text");
    let (friend, mut friend_events) = Client::connect(&invite.server).await.unwrap();
    let joined = friend.register(&invite, "birch", PASSWORD).await.unwrap();
    assert_eq!(joined.user.role, Role::Member);
    assert_eq!(
        next_event(&mut owner_events).await,
        Event::MemberJoined(joined.user.clone())
    );
    assert_eq!(
        next_event(&mut owner_events).await,
        Event::PresenceChanged {
            user: joined.user.id,
            online: true
        }
    );

    let snapshot = friend.snapshot().await.unwrap();
    assert_eq!(snapshot.server_name, "Test Fire");
    assert_eq!(snapshot.me, joined.user);
    assert_eq!(snapshot.members.len(), 2);
    let general = snapshot
        .channels
        .iter()
        .find(|c| c.name == "general")
        .unwrap()
        .id;

    let sent = friend
        .send_message(general, "hello campfire")
        .await
        .unwrap();
    assert_eq!(
        next_event(&mut owner_events).await,
        Event::MessageCreated(sent.clone())
    );
    assert_eq!(
        next_event(&mut friend_events).await,
        Event::MessageCreated(sent.clone())
    );
    assert_eq!(
        owner.history(general, None, 50).await.unwrap(),
        vec![sent.clone()]
    );
    assert!(
        owner
            .history(general, Some(sent.id), 50)
            .await
            .unwrap()
            .is_empty()
    );

    assert_eq!(
        api_code(friend.create_channel("mine").await),
        ErrorCode::Forbidden
    );
    assert_eq!(
        api_code(friend.send_message(general, "   ").await),
        ErrorCode::InvalidInput
    );
    assert_eq!(
        api_code(friend.history(9999, None, 10).await),
        ErrorCode::NotFound
    );

    let channel = owner.create_channel("  Game Night ").await.unwrap();
    assert_eq!(channel.name, "game-night");
    assert_eq!(
        next_event(&mut friend_events).await,
        Event::ChannelCreated(channel)
    );
    assert_eq!(
        api_code(owner.create_channel("game-night").await),
        ErrorCode::Conflict
    );

    server.shutdown().await;
}

#[tokio::test]
async fn wrong_fingerprint_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path()).await;
    let mut impostor = server.address().clone();
    impostor.fingerprint[0] ^= 0xff;
    assert!(matches!(
        Client::connect(&impostor).await,
        Err(ClientError::Connection(_))
    ));
    server.shutdown().await;
}

#[tokio::test]
async fn requests_need_login() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path()).await;
    let (client, _) = Client::connect(server.address()).await.unwrap();
    assert_eq!(
        api_code(client.snapshot().await),
        ErrorCode::Unauthenticated
    );
    assert_eq!(
        api_code(client.login("nobody", PASSWORD).await),
        ErrorCode::InvalidCredentials
    );
    server.shutdown().await;
}

#[tokio::test]
async fn logout_ends_the_session_everywhere() {
    let dir = tempfile::tempdir().unwrap();
    let (server, _owner, _owner_events, _) = server_with_owner(dir.path()).await;
    let (desktop, _) = Client::connect(server.address()).await.unwrap();
    let session = desktop.login("ash", PASSWORD).await.unwrap();

    let (laptop, mut laptop_events) = Client::connect(server.address()).await.unwrap();
    assert_eq!(
        laptop.resume(&session.token).await.unwrap().user,
        session.user
    );
    let (phone, _) = Client::connect(server.address()).await.unwrap();
    phone.resume(&session.token).await.unwrap();

    phone.logout().await.unwrap();
    // The laptop's event stream ends because the server closed the connection.
    let closed = tokio::time::timeout(Duration::from_secs(5), laptop_events.recv())
        .await
        .unwrap();
    assert!(closed.is_none());
    assert_eq!(laptop.server_close_code(), Some(close::SESSION_ENDED));
    // The device that logged out stays connected but is no longer logged in.
    assert_eq!(api_code(phone.snapshot().await), ErrorCode::Unauthenticated);
    let (fresh, _) = Client::connect(server.address()).await.unwrap();
    assert_eq!(
        api_code(fresh.resume(&session.token).await),
        ErrorCode::InvalidCredentials
    );
    server.shutdown().await;
}

#[tokio::test]
async fn data_and_identity_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (server, owner, _events, _) = server_with_owner(dir.path()).await;
    let general = owner.snapshot().await.unwrap().channels[0].id;
    owner.send_message(general, "still here?").await.unwrap();
    let address = server.address().clone();
    owner.close().await;
    server.shutdown().await;

    let server = start(dir.path()).await;
    assert!(
        server.owner_invite.is_none(),
        "no owner invite once someone registered"
    );
    assert_eq!(
        server.fingerprint, address.fingerprint,
        "identity is stable across restarts"
    );
    let (client, _) = Client::connect(server.address()).await.unwrap();
    client.login("ash", PASSWORD).await.unwrap();
    let history = client.history(general, None, 10).await.unwrap();
    assert_eq!(history[0].body, "still here?");
    server.shutdown().await;
}

#[tokio::test]
async fn presence_and_operator_controls() {
    let dir = tempfile::tempdir().unwrap();
    let (mut server, owner, mut owner_events, _) = server_with_owner(dir.path()).await;
    let status = server.status().await.unwrap();
    assert_eq!(
        (status.members, status.online.clone()),
        (1, vec!["ash".to_string()])
    );

    // The operator can invite without logging in, and links follow the
    // advertised host.
    server.set_advertise_host("localhost").unwrap();
    let invite = server
        .create_invite(1, Duration::from_secs(3600))
        .await
        .unwrap();
    assert!(invite.server.authority.starts_with("localhost:"));
    assert!(
        server
            .create_invite(0, Duration::from_secs(3600))
            .await
            .is_err()
    );

    let (friend, _) = Client::connect(server.address()).await.unwrap();
    let joined = friend.register(&invite, "birch", PASSWORD).await.unwrap();
    assert_eq!(
        next_event(&mut owner_events).await,
        Event::MemberJoined(joined.user.clone())
    );
    let online = Event::PresenceChanged {
        user: joined.user.id,
        online: true,
    };
    assert_eq!(next_event(&mut owner_events).await, online);
    let snapshot = owner.snapshot().await.unwrap();
    assert_eq!(snapshot.online.len(), 2);
    assert_eq!(server.status().await.unwrap().online, vec!["ash", "birch"]);

    friend.close().await;
    let offline = Event::PresenceChanged {
        user: joined.user.id,
        online: false,
    };
    assert_eq!(next_event(&mut owner_events).await, offline);
    assert_eq!(server.status().await.unwrap().online, vec!["ash"]);
    server.shutdown().await;
}
