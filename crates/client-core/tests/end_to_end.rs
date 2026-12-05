//! Real server, real QUIC clients, on localhost.

use std::time::Duration;

use campfire_client::proto::{
    ApiError, ChannelChanges, ChannelKind, ErrorCode, Event, InviteLink, MediaKind, MemberStatus,
    Message, NotifyMode, Role, ServerChanges, close,
};
use campfire_client::{Client, ClientError, Events, Session};
use campfire_server::{Config, ServerHandle};

const PASSWORD: &str = "a long enough password";
const DEVICE: &str = "test device";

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

/// The next event that isn't about presence or typing.
async fn next_change(events: &mut Events) -> Event {
    loop {
        match next_event(events).await {
            Event::PresenceChanged { .. } | Event::Typing { .. } => {}
            other => return other,
        }
    }
}

async fn no_event(events: &mut Events) {
    let quiet = tokio::time::timeout(Duration::from_millis(300), async {
        loop {
            match events.recv().await {
                Some(Event::PresenceChanged { .. }) => {}
                other => return other,
            }
        }
    })
    .await;
    assert!(quiet.is_err(), "expected no event, got {quiet:?}");
}

fn api_code(result: Result<impl std::fmt::Debug, ClientError>) -> ErrorCode {
    api_error(result).code
}

fn api_error(result: Result<impl std::fmt::Debug, ClientError>) -> ApiError {
    match result {
        Err(ClientError::Api(error)) => error,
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
        .register(&owner_invite, "ash", PASSWORD, DEVICE)
        .await
        .unwrap();
    assert_eq!(session.user.role, Role::Owner);
    (server, owner, owner_events, owner_invite)
}

async fn join(server: &ServerHandle, name: &str) -> (Client, Events, Session) {
    let invite = server
        .create_invite(1, Duration::from_secs(3600))
        .await
        .unwrap();
    let (client, events) = Client::connect(&invite.server).await.unwrap();
    let session = client
        .register(&invite, name, PASSWORD, DEVICE)
        .await
        .unwrap();
    (client, events, session)
}

async fn general(client: &Client) -> i64 {
    client
        .snapshot()
        .await
        .unwrap()
        .channels
        .iter()
        .find(|c| c.name == "general")
        .unwrap()
        .id
}

fn png() -> Vec<u8> {
    let image = image::RgbImage::from_pixel(640, 480, image::Rgb([240, 138, 60]));
    let mut out = std::io::Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

fn gif() -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = gif::Encoder::new(&mut out, 8, 8, &[0, 0, 0, 255, 255, 255]).unwrap();
        encoder.set_repeat(gif::Repeat::Infinite).unwrap();
        for index in 0..4u8 {
            let frame = gif::Frame {
                width: 8,
                height: 8,
                delay: 10,
                buffer: vec![index % 2; 64].into(),
                ..Default::default()
            };
            encoder.write_frame(&frame).unwrap();
        }
    }
    out
}

#[tokio::test]
async fn friends_join_and_chat() {
    let dir = tempfile::tempdir().unwrap();
    let (server, owner, mut owner_events, owner_invite) = server_with_owner(dir.path()).await;

    // The owner invite is single-use.
    let (stranger, _) = Client::connect(&owner_invite.server).await.unwrap();
    assert_eq!(
        api_code(
            stranger
                .register(&owner_invite, "mallory", PASSWORD, DEVICE)
                .await
        ),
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
    let joined = friend
        .register(&invite, "birch", PASSWORD, DEVICE)
        .await
        .unwrap();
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
    assert_eq!(snapshot.server.name, "Test Fire");
    assert_eq!(snapshot.me, joined.user);
    assert_eq!(snapshot.members.len(), 2);
    let general = general(&friend).await;

    let sent = friend
        .send_message(general, "hello campfire", None, vec![])
        .await
        .unwrap();
    assert_eq!(
        next_change(&mut owner_events).await,
        Event::MessageCreated(sent.clone())
    );
    assert_eq!(
        next_change(&mut friend_events).await,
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
        api_code(friend.create_channel("mine", false).await),
        ErrorCode::Forbidden
    );
    assert_eq!(
        api_code(friend.send_message(general, "   ", None, vec![]).await),
        ErrorCode::InvalidInput
    );
    assert_eq!(
        api_code(friend.history(9999, None, 10).await),
        ErrorCode::NotFound
    );

    let channel = owner.create_channel("  Game Night ", false).await.unwrap();
    assert_eq!(channel.name, "game-night");
    assert_eq!(
        next_change(&mut friend_events).await,
        Event::ChannelUpdated(channel.clone())
    );
    assert_eq!(
        api_code(owner.create_channel("game-night", false).await),
        ErrorCode::Conflict
    );

    // Channel rules: an announcements channel and slow mode.
    let changed = owner
        .update_channel(
            channel.id,
            ChannelChanges {
                topic: Some("Fridays at eight".into()),
                post_role: Some(Role::Moderator),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(changed.topic, "Fridays at eight");
    // One bad change refuses the whole request.
    assert_eq!(
        api_code(
            owner
                .update_channel(
                    channel.id,
                    ChannelChanges {
                        name: Some("renamed".into()),
                        slow_mode_secs: Some(7 * 60 * 60),
                        ..Default::default()
                    },
                )
                .await
        ),
        ErrorCode::InvalidInput
    );
    let unchanged = owner.snapshot().await.unwrap().channels;
    assert!(unchanged.iter().any(|c| c.name == "game-night"));
    assert_eq!(
        api_code(
            friend
                .send_message(channel.id, "can I?", None, vec![])
                .await
        ),
        ErrorCode::Forbidden
    );
    owner
        .update_channel(
            channel.id,
            ChannelChanges {
                post_role: Some(Role::Member),
                slow_mode_secs: Some(60),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    friend
        .send_message(channel.id, "first", None, vec![])
        .await
        .unwrap();
    assert_eq!(
        api_code(
            friend
                .send_message(channel.id, "second", None, vec![])
                .await
        ),
        ErrorCode::RateLimited
    );
    owner
        .send_message(channel.id, "admins are exempt", None, vec![])
        .await
        .unwrap();
    owner
        .send_message(channel.id, "from slow mode", None, vec![])
        .await
        .unwrap();

    owner.delete_channel(channel.id).await.unwrap();
    assert_eq!(
        api_code(owner.delete_channel(general).await),
        ErrorCode::InvalidInput,
        "the last channel stays"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn messages_can_be_edited_replied_to_reacted_and_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let (server, owner, _owner_events, _) = server_with_owner(dir.path()).await;
    let (birch, mut birch_events, birch_session) = join(&server, "birch").await;
    let (cedar, _cedar_events, _) = join(&server, "cedar").await;
    let general = general(&owner).await;

    let question = birch
        .send_message(general, "pizza tonight?", None, vec![])
        .await
        .unwrap();
    let answer = cedar
        .send_message(general, "yes, @birch!", Some(question.id), vec![])
        .await
        .unwrap();
    let reply = answer.reply.clone().expect("reply preview");
    assert_eq!(
        (reply.id, reply.author, reply.excerpt.as_str()),
        (question.id, Some(birch_session.user.id), "pizza tonight?")
    );

    // Mentions and unread counts.
    let state = |snapshot: &campfire_client::proto::Snapshot| {
        snapshot
            .states
            .iter()
            .find(|s| s.channel == general)
            .cloned()
            .unwrap()
    };
    let before = state(&birch.snapshot().await.unwrap());
    assert_eq!((before.unread, before.mentions), (1, 1));
    birch.mark_read(general, answer.id).await.unwrap();
    let after = state(&birch.snapshot().await.unwrap());
    assert_eq!((after.unread, after.last_read), (0, answer.id));

    // Reactions.
    cedar.react(question.id, "👍", true).await.unwrap();
    owner.react(question.id, "👍", true).await.unwrap();
    assert_eq!(
        api_code(owner.react(question.id, "nope", true).await),
        ErrorCode::InvalidInput
    );
    let reacted = &birch.history(general, None, 10).await.unwrap()[1];
    assert_eq!(reacted.reactions.len(), 1);
    assert_eq!(reacted.reactions[0].users.len(), 2);
    cedar.react(question.id, "👍", false).await.unwrap();

    // Only the author edits; moderators delete messages of lower roles.
    assert_eq!(
        api_code(cedar.edit_message(question.id, "hijacked").await),
        ErrorCode::Forbidden
    );
    let edited = birch
        .edit_message(question.id, "pizza tonight at 8?")
        .await
        .unwrap();
    assert!(edited.edited_at.is_some());
    assert_eq!(
        api_code(cedar.delete_message(question.id).await),
        ErrorCode::Forbidden
    );
    owner
        .set_role(birch_session.user.id, Role::Moderator)
        .await
        .unwrap();
    birch.delete_message(answer.id).await.unwrap();
    loop {
        if let Event::MessageDeleted { message, .. } = next_change(&mut birch_events).await {
            assert_eq!(message, answer.id);
            break;
        }
    }
    let owner_note = owner
        .send_message(general, "owner's words", None, vec![])
        .await
        .unwrap();
    assert_eq!(
        api_code(birch.delete_message(owner_note.id).await),
        ErrorCode::Forbidden,
        "moderators can't delete the owner's messages"
    );

    // Search finds words and word starts, newest first.
    let found = cedar.search("pizz", None, None).await.unwrap();
    assert_eq!(
        found.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![question.id]
    );
    assert!(
        cedar
            .search("hijacked", None, None)
            .await
            .unwrap()
            .is_empty()
    );

    // Reactions have a pace no person reaches, so nobody can flood everyone's
    // events.
    let mut refused = None;
    for round in 0..40 {
        if let Err(error) = cedar.react(question.id, "🎉", round % 2 == 0).await {
            refused = Some(error);
            break;
        }
    }
    assert_eq!(
        api_code(Err::<(), _>(refused.unwrap())),
        ErrorCode::RateLimited
    );
    server.shutdown().await;
}

#[tokio::test]
async fn direct_conversations_stay_private() {
    let dir = tempfile::tempdir().unwrap();
    let (server, owner, mut owner_events, _) = server_with_owner(dir.path()).await;
    let (birch, mut birch_events, birch_session) = join(&server, "birch").await;
    let (cedar, mut cedar_events, cedar_session) = join(&server, "cedar").await;
    let owner_id = owner.snapshot().await.unwrap().me.id;
    // Let the join and presence events settle.
    tokio::time::sleep(Duration::from_millis(200)).await;
    while cedar_events.try_recv().is_ok() {}
    while owner_events.try_recv().is_ok() {}
    while birch_events.try_recv().is_ok() {}

    let direct = owner
        .open_direct(vec![birch_session.user.id])
        .await
        .unwrap();
    assert_eq!(direct.kind, ChannelKind::Direct);
    assert_eq!(direct.members, {
        let mut members = vec![owner_id, birch_session.user.id];
        members.sort();
        members
    });
    assert_eq!(
        next_change(&mut birch_events).await,
        Event::ChannelUpdated(direct.clone())
    );
    assert_eq!(
        birch.open_direct(vec![owner_id]).await.unwrap().id,
        direct.id,
        "the same two people share one conversation"
    );

    assert_eq!(
        next_change(&mut owner_events).await,
        Event::ChannelUpdated(direct.clone()),
        "the starter hears about it too"
    );
    let secret = birch
        .send_message(direct.id, "surprise party for cedar", None, vec![])
        .await
        .unwrap();
    assert_eq!(
        next_change(&mut owner_events).await,
        Event::MessageCreated(secret.clone())
    );
    no_event(&mut cedar_events).await;
    assert_eq!(
        api_code(cedar.history(direct.id, None, 10).await),
        ErrorCode::NotFound
    );
    // A message in someone else's conversation looks like no message at all.
    let missing = api_error(cedar.edit_message(secret.id + 1000, "x").await);
    assert_eq!(missing.code, ErrorCode::NotFound);
    assert_eq!(api_error(cedar.edit_message(secret.id, "x").await), missing);
    assert_eq!(api_error(cedar.delete_message(secret.id).await), missing);
    assert_eq!(
        api_error(cedar.react(secret.id, "👍", true).await),
        api_error(cedar.react(secret.id + 1000, "👍", true).await)
    );
    assert!(
        cedar
            .search("surprise", None, None)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !cedar
            .snapshot()
            .await
            .unwrap()
            .channels
            .iter()
            .any(|c| c.id == direct.id)
    );

    // Groups can be named and left; one-to-one conversations can't be left.
    assert_eq!(
        api_code(birch.leave_direct(direct.id).await),
        ErrorCode::InvalidInput
    );
    let group = owner
        .open_direct(vec![birch_session.user.id, cedar_session.user.id])
        .await
        .unwrap();
    let named = cedar
        .update_channel(
            group.id,
            ChannelChanges {
                name: Some("Party planning".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(named.name, "Party planning");
    cedar.leave_direct(group.id).await.unwrap();
    assert_eq!(
        api_code(cedar.history(group.id, None, 10).await),
        ErrorCode::NotFound
    );
    server.shutdown().await;
}

#[tokio::test]
async fn removed_members_can_return_but_banned_ones_cannot() {
    let dir = tempfile::tempdir().unwrap();
    let (server, owner, _owner_events, _) = server_with_owner(dir.path()).await;
    let (birch, _birch_events, birch_session) = join(&server, "birch").await;
    let (cedar, mut cedar_events, cedar_session) = join(&server, "cedar").await;
    let birch_id = birch_session.user.id;
    let cedar_id = cedar_session.user.id;
    let general = general(&owner).await;
    cedar
        .send_message(general, "words that stay", None, vec![])
        .await
        .unwrap();

    assert_eq!(
        api_code(birch.remove_member(cedar_id, false).await),
        ErrorCode::Forbidden,
        "members can't remove anyone"
    );
    owner.set_role(birch_id, Role::Moderator).await.unwrap();
    assert_eq!(
        api_code(birch.set_role(cedar_id, Role::Moderator).await),
        ErrorCode::Forbidden,
        "moderators can't hand out their own role"
    );
    birch.remove_member(cedar_id, false).await.unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        while cedar_events.recv().await.is_some() {}
    })
    .await;
    assert!(closed.is_ok());
    assert_eq!(cedar.server_close_code(), Some(close::REMOVED));

    let (again, _) = Client::connect(server.address()).await.unwrap();
    assert_eq!(
        api_code(again.login("cedar", PASSWORD, DEVICE).await),
        ErrorCode::Forbidden
    );
    let history = owner.history(general, None, 10).await.unwrap();
    assert_eq!(history[0].body, "words that stay");

    // A new invite brings the same account back.
    let invite = server
        .create_invite(1, Duration::from_secs(3600))
        .await
        .unwrap();
    let back = again
        .register(&invite, "cedar", PASSWORD, DEVICE)
        .await
        .unwrap();
    assert_eq!(back.user.id, cedar_id);
    assert_eq!(back.user.status, MemberStatus::Active);
    let (impostor, _) = Client::connect(server.address()).await.unwrap();
    let invite = server
        .create_invite(1, Duration::from_secs(3600))
        .await
        .unwrap();
    assert_eq!(
        api_code(
            impostor
                .register(&invite, "cedar", "somebody else's password", DEVICE)
                .await
        ),
        ErrorCode::Conflict
    );

    // Banned members can't come back until unbanned.
    birch.remove_member(cedar_id, true).await.unwrap();
    let (banned, _) = Client::connect(server.address()).await.unwrap();
    assert_eq!(
        api_code(banned.register(&invite, "cedar", PASSWORD, DEVICE).await),
        ErrorCode::Forbidden
    );
    birch.unban(cedar_id).await.unwrap();
    banned
        .register(&invite, "cedar", PASSWORD, DEVICE)
        .await
        .unwrap();

    // Ownership can be handed over.
    owner.set_role(birch_id, Role::Owner).await.unwrap();
    let members = owner.snapshot().await.unwrap().members;
    let role = |name: &str| members.iter().find(|m| m.username == name).unwrap().role;
    assert_eq!((role("birch"), role("ash")), (Role::Owner, Role::Admin));
    server.shutdown().await;
}

#[tokio::test]
async fn demoted_admins_invites_stop_working() {
    let dir = tempfile::tempdir().unwrap();
    let (server, owner, _owner_events, _) = server_with_owner(dir.path()).await;
    let (birch, _birch_events, birch_session) = join(&server, "birch").await;
    owner
        .set_role(birch_session.user.id, Role::Admin)
        .await
        .unwrap();
    let invite = birch
        .create_invite(server.address(), 5, Duration::from_secs(3600))
        .await
        .unwrap();
    owner
        .set_role(birch_session.user.id, Role::Moderator)
        .await
        .unwrap();
    let (stranger, _) = Client::connect(server.address()).await.unwrap();
    assert_eq!(
        api_code(stranger.register(&invite, "cedar", PASSWORD, DEVICE).await),
        ErrorCode::InvalidCredentials
    );
    server.shutdown().await;
}

#[tokio::test]
async fn registering_without_an_invite_reveals_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (server, owner, _owner_events, _) = server_with_owner(dir.path()).await;
    join(&server, "birch").await;
    let (_cedar, _, cedar) = join(&server, "cedar").await;
    owner.remove_member(cedar.user.id, true).await.unwrap();

    let invite = server
        .create_invite(1, Duration::from_secs(3600))
        .await
        .unwrap();
    let mut bogus = invite.clone();
    bogus.code = "NotAnInviteNotAnInvite".into();
    let (snoop, _) = Client::connect(server.address()).await.unwrap();
    for name in ["birch", "cedar", "dawn"] {
        assert_eq!(
            api_code(snoop.register(&bogus, name, PASSWORD, DEVICE).await),
            ErrorCode::InvalidCredentials,
            "without an invite, {name} looks like any other name"
        );
    }
    // With an invite, a banned name looks taken unless you know its password.
    assert_eq!(
        api_code(
            snoop
                .register(&invite, "cedar", "somebody else's password", DEVICE)
                .await
        ),
        ErrorCode::Conflict
    );
    assert_eq!(
        api_code(snoop.register(&invite, "cedar", PASSWORD, DEVICE).await),
        ErrorCode::Forbidden
    );
    assert_eq!(
        api_code(snoop.register(&invite, "birch", PASSWORD, DEVICE).await),
        ErrorCode::Conflict
    );
    server.shutdown().await;
}

#[tokio::test]
async fn images_and_the_gif_library() {
    let dir = tempfile::tempdir().unwrap();
    let (server, owner, _owner_events, _) = server_with_owner(dir.path()).await;
    let (birch, _birch_events, _) = join(&server, "birch").await;
    let general = general(&owner).await;

    let photo = owner.upload("holiday.png", &png()).await.unwrap();
    assert_eq!((photo.width, photo.height), (640, 480));
    assert_eq!(photo.name, "holiday.png");
    assert_eq!(
        api_code(birch.send_message(general, "", None, vec![photo.id]).await),
        ErrorCode::Forbidden,
        "nobody else can send your upload"
    );
    assert_eq!(
        api_code(birch.download(photo.id, false).await),
        ErrorCode::NotFound,
        "an unsent upload is private"
    );
    let posted = owner
        .send_message(general, "", None, vec![photo.id])
        .await
        .unwrap();
    assert_eq!(posted.attachments, vec![photo.clone()]);
    let full = birch.download(photo.id, false).await.unwrap();
    assert_eq!(image::load_from_memory(&full).unwrap().width(), 640);
    let thumb = birch.download(photo.id, true).await.unwrap();
    assert_eq!(image::load_from_memory(&thumb).unwrap().width(), 480);
    // A photo far bigger than what a connection may send before logging in.
    let mut seed = 7u32;
    let noisy = image::RgbImage::from_fn(800, 800, |_, _| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let [r, g, b, _] = seed.to_le_bytes();
        image::Rgb([r, g, b])
    });
    let mut big = std::io::Cursor::new(Vec::new());
    noisy.write_to(&mut big, image::ImageFormat::Png).unwrap();
    assert!(big.get_ref().len() > 1024 * 1024);
    let uploaded = owner.upload("noise.png", big.get_ref()).await.unwrap();
    assert_eq!(uploaded.width, 800);
    assert!(
        owner.upload("notes.txt", b"just text").await.is_err(),
        "only images"
    );

    owner.delete_message(posted.id).await.unwrap();
    assert_eq!(
        api_code(owner.download(photo.id, false).await),
        ErrorCode::NotFound
    );
    assert!(!dir.path().join("media").join(photo.id.to_string()).exists());

    // A GIF shared in a private conversation stays out of the library,
    // unless whoever uploaded it adds it.
    let owner_id = owner.snapshot().await.unwrap().me.id;
    let direct = birch.open_direct(vec![owner_id]).await.unwrap();
    let private = birch.upload("private.gif", &gif()).await.unwrap();
    birch
        .send_message(direct.id, "just for you", None, vec![private.id])
        .await
        .unwrap();
    assert!(owner.download(private.id, false).await.is_ok());
    assert_eq!(
        api_code(owner.add_gif(private.id, vec!["mine".into()]).await),
        ErrorCode::Forbidden
    );
    birch
        .add_gif(private.id, vec!["shared".into()])
        .await
        .unwrap();

    // GIF library: add once, find by tag, send again from anyone.
    let animation = birch.upload("dance.gif", &gif()).await.unwrap();
    assert_eq!(animation.kind, MediaKind::Animation);
    let gif = birch
        .add_gif(animation.id, vec!["Dance, party".into()])
        .await
        .unwrap();
    assert_eq!(gif.tags, vec!["dance", "party"]);
    assert_eq!(
        owner.search_gifs("par").await.unwrap()[0].id,
        gif.id,
        "tags match by their start"
    );
    assert!(owner.search_gifs("cat").await.unwrap().is_empty());
    owner
        .send_message(general, "", None, vec![animation.id])
        .await
        .unwrap();
    owner
        .send_message(general, "again!", None, vec![animation.id])
        .await
        .unwrap();
    assert_eq!(owner.search_gifs("").await.unwrap()[0].uses, 2);

    // The storage ceiling.
    let info = server
        .update(ServerChanges {
            storage_limit_bytes: Some(64 * 1024 * 1024),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(info.storage_used_bytes > 0);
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
        Err(ClientError::WrongIdentity)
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
        api_code(client.login("nobody", PASSWORD, DEVICE).await),
        ErrorCode::InvalidCredentials
    );
    assert_eq!(
        api_code(client.upload("x.png", &png()).await),
        ErrorCode::Unauthenticated
    );
    server.shutdown().await;
}

#[tokio::test]
async fn one_address_gets_a_share_of_the_connections() {
    let dir = tempfile::tempdir().unwrap();
    let server = start(dir.path()).await;
    let mut open = Vec::new();
    for _ in 0..16 {
        open.push(Client::connect(server.address()).await.unwrap());
    }
    assert!(
        Client::connect(server.address()).await.is_err(),
        "the 17th from one address is refused"
    );
    let (first, _) = open.remove(0);
    first.close().await;
    let mut again = None;
    for _ in 0..50 {
        if let Ok(connected) = Client::connect(server.address()).await {
            again = Some(connected);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(again.is_some(), "a closed connection frees its place");

    // Before logging in, requests must be small.
    let (client, _) = &open[0];
    let huge = client
        .login("ash", &"x".repeat(100_000), DEVICE)
        .await
        .unwrap_err();
    assert!(
        !matches!(
            huge,
            ClientError::Api(ApiError {
                code: ErrorCode::InvalidCredentials,
                ..
            })
        ),
        "refused before it is read, got {huge:?}"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn reconnecting_apps_are_not_mistaken_for_password_guessing() {
    let dir = tempfile::tempdir().unwrap();
    let (server, _owner, _owner_events, _) = server_with_owner(dir.path()).await;
    let (birch, _, _) = join(&server, "birch").await;
    let (client, _) = Client::connect(server.address()).await.unwrap();
    let session = client.login("ash", PASSWORD, DEVICE).await.unwrap();
    client.close().await;

    // Many devices behind one address come back after a restart.
    for _ in 0..15 {
        let (device, _) = Client::connect(server.address()).await.unwrap();
        device.resume(&session.token).await.unwrap();
        device.close().await;
    }

    // Password logins keep their own, strict limit.
    let (guesser, _) = Client::connect(server.address()).await.unwrap();
    let mut codes = Vec::new();
    for _ in 0..10 {
        codes.push(api_code(
            guesser.login("ash", "not the password", DEVICE).await,
        ));
    }
    assert_eq!(codes.last(), Some(&ErrorCode::RateLimited));

    // Checking the password with a session is paced per account too.
    let mut codes = Vec::new();
    for _ in 0..6 {
        codes.push(api_code(
            birch
                .change_password("not the password", "another long password")
                .await,
        ));
    }
    assert_eq!(codes[0], ErrorCode::InvalidCredentials);
    assert_eq!(codes[5], ErrorCode::RateLimited);
    server.shutdown().await;
}

#[tokio::test]
async fn logout_ends_the_session_everywhere() {
    let dir = tempfile::tempdir().unwrap();
    let (server, _owner, _owner_events, _) = server_with_owner(dir.path()).await;
    let (desktop, _) = Client::connect(server.address()).await.unwrap();
    let session = desktop.login("ash", PASSWORD, DEVICE).await.unwrap();

    let (laptop, mut laptop_events) = Client::connect(server.address()).await.unwrap();
    assert_eq!(
        laptop.resume(&session.token).await.unwrap().user,
        session.user
    );
    let (phone, _) = Client::connect(server.address()).await.unwrap();
    phone.resume(&session.token).await.unwrap();

    phone.logout().await.unwrap();
    // The laptop's event stream ends because the server closed the connection.
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        while laptop_events.recv().await.is_some() {}
    })
    .await;
    assert!(closed.is_ok());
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
async fn account_controls() {
    let dir = tempfile::tempdir().unwrap();
    let (server, owner, _owner_events, _) = server_with_owner(dir.path()).await;
    let (birch, _birch_events, birch_session) = join(&server, "birch").await;
    let (laptop, mut laptop_events) = Client::connect(server.address()).await.unwrap();
    laptop.login("birch", PASSWORD, "Laptop").await.unwrap();
    let general = general(&owner).await;

    // Sessions are listed with their device names and can be revoked.
    let sessions = birch.list_sessions().await.unwrap();
    assert_eq!(sessions.len(), 2);
    assert!(sessions.iter().any(|s| s.label == "Laptop" && !s.current));

    // Changing the password ends every other session.
    assert_eq!(
        api_code(
            birch
                .change_password("wrong password!!", "new long password")
                .await
        ),
        ErrorCode::InvalidCredentials
    );
    birch
        .change_password(PASSWORD, "a brand new password")
        .await
        .unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        while laptop_events.recv().await.is_some() {}
    })
    .await;
    assert!(closed.is_ok());
    assert_eq!(birch.list_sessions().await.unwrap().len(), 1);

    birch
        .set_notify(Some(general), Some(NotifyMode::Mentions))
        .await
        .unwrap();
    let state = birch.snapshot().await.unwrap().states[0].clone();
    assert_eq!(state.notify, Some(NotifyMode::Mentions));

    // Export includes what the account wrote.
    birch
        .send_message(general, "export me", None, vec![])
        .await
        .unwrap();
    let export: serde_json::Value =
        serde_json::from_slice(&birch.export_account().await.unwrap()).unwrap();
    assert_eq!(export["account"]["username"], "birch");
    assert_eq!(export["messages"][0]["body"], "export me");

    // Deleting the account erases its messages; the owner's passes on.
    birch.delete_account("a brand new password").await.unwrap();
    let after: Vec<Message> = owner.history(general, None, 10).await.unwrap();
    assert!(
        after
            .iter()
            .all(|m| m.author != Some(birch_session.user.id))
    );
    let (_, _, cedar) = join(&server, "cedar").await;
    let plan = owner.deletion_plan().await.unwrap();
    assert_eq!(plan.new_owner, Some(cedar.user.id));
    owner.delete_account(PASSWORD).await.unwrap();
    server.shutdown().await;
}

#[tokio::test]
async fn deleting_an_account_leaves_other_peoples_images_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (server, owner, mut owner_events, _) = server_with_owner(dir.path()).await;
    let (birch, _birch_events, _) = join(&server, "birch").await;
    let (cedar, _cedar_events, cedar_session) = join(&server, "cedar").await;
    let general = general(&owner).await;
    let file = |id: i64| dir.path().join("media").join(id.to_string());

    // Birch's GIF goes in the library and gets used by everyone.
    let dance = birch.upload("dance.gif", &gif()).await.unwrap();
    let gif = birch.add_gif(dance.id, vec!["dance".into()]).await.unwrap();
    let from_birch = birch
        .send_message(general, "look", None, vec![dance.id])
        .await
        .unwrap();
    let from_owner = owner
        .send_message(general, "ha", None, vec![dance.id])
        .await
        .unwrap();
    cedar
        .send_message(general, "me too", None, vec![dance.id])
        .await
        .unwrap();
    // Cedar's own picture, and a call in a conversation with the owner.
    let photo = cedar.upload("cedar.png", &png()).await.unwrap();
    cedar
        .send_message(general, "", None, vec![photo.id])
        .await
        .unwrap();
    let owner_id = owner.snapshot().await.unwrap().me.id;
    let direct = cedar.open_direct(vec![owner_id]).await.unwrap();
    let shared = owner.upload("for-cedar.png", &png()).await.unwrap();
    owner
        .send_message(direct.id, "", None, vec![shared.id])
        .await
        .unwrap();
    owner.join_call(direct.id, [1; 32]).await.unwrap();
    cedar.join_call(direct.id, [2; 32]).await.unwrap();

    cedar.delete_account(PASSWORD).await.unwrap();
    wait_for(&mut owner_events, |event| match event {
        Event::MemberDeleted(id) if id == cedar_session.user.id => Some(()),
        _ => None,
    })
    .await;

    // The GIF is still in the library and on everyone else's messages.
    let library = owner.search_gifs("dance").await.unwrap();
    assert_eq!(
        library.iter().map(|g| g.id).collect::<Vec<_>>(),
        vec![gif.id]
    );
    let history = owner.history(general, None, 10).await.unwrap();
    for sent in [&from_birch, &from_owner] {
        let kept = history.iter().find(|m| m.id == sent.id).unwrap();
        assert_eq!(kept.attachments, vec![dance.clone()]);
    }
    assert!(owner.download(dance.id, false).await.is_ok());
    assert!(file(dance.id).exists());
    // Cedar's own picture is gone, and so is the emptied conversation with
    // its images and its call.
    assert_eq!(
        api_code(owner.download(photo.id, false).await),
        ErrorCode::NotFound
    );
    assert!(!file(photo.id).exists());
    assert!(!file(shared.id).exists());
    let snapshot = owner.snapshot().await.unwrap();
    assert!(!snapshot.channels.iter().any(|c| c.id == direct.id));
    assert!(snapshot.calls.is_empty());
    server.shutdown().await;
}

/// A bare QUIC client that never accepts the server's event stream, like an
/// app that stalled or stopped reading: only the server closing the
/// connection can shut it out.
mod stalled {
    use std::sync::Arc;

    use campfire_client::proto::{
        ALPN, MAX_MESSAGE_BYTES, Request, Response, SERVER_NAME, ServerAddress, read_frame,
        write_frame,
    };
    use rustls::DigitallySignedStruct;
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};

    /// Trusts any certificate; fine for a test on localhost.
    #[derive(Debug)]
    struct AnyCertificate(Arc<CryptoProvider>);

    impl ServerCertVerifier for AnyCertificate {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            verify_tls12_signature(
                message,
                cert,
                dss,
                &self.0.signature_verification_algorithms,
            )
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            verify_tls13_signature(
                message,
                cert,
                dss,
                &self.0.signature_verification_algorithms,
            )
        }

        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }

    pub async fn connect(server: &ServerAddress) -> quinn::Connection {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
            .with_no_client_auth();
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let mut config = quinn::ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap(),
        ));
        let mut transport = quinn::TransportConfig::default();
        // The server can never open the event stream.
        transport.max_concurrent_uni_streams(0u8.into());
        config.transport_config(Arc::new(transport));
        let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        endpoint.set_default_client_config(config);
        let remote = tokio::net::lookup_host(&server.authority)
            .await
            .unwrap()
            .next()
            .unwrap();
        endpoint
            .connect(remote, SERVER_NAME)
            .unwrap()
            .await
            .unwrap()
    }

    pub async fn request(connection: &quinn::Connection, request: &Request) -> Response {
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        write_frame(&mut send, request).await.unwrap();
        send.finish().unwrap();
        read_frame(&mut recv, MAX_MESSAGE_BYTES)
            .await
            .unwrap()
            .unwrap()
    }
}

#[tokio::test]
async fn banned_members_are_shut_out_even_if_they_stop_reading() {
    use campfire_client::proto::{Request, Response};
    let dir = tempfile::tempdir().unwrap();
    let (server, owner, mut owner_events, _) = server_with_owner(dir.path()).await;
    let voice = owner.create_channel("hangout", true).await.unwrap();
    let invite = server
        .create_invite(1, Duration::from_secs(3600))
        .await
        .unwrap();

    let mallory = stalled::connect(server.address()).await;
    let Response::Session { user, .. } = stalled::request(
        &mallory,
        &Request::Register {
            invite: invite.code.clone(),
            username: "mallory".into(),
            password: PASSWORD.into(),
            device: DEVICE.into(),
        },
    )
    .await
    else {
        panic!("mallory registers");
    };
    let joined = stalled::request(
        &mallory,
        &Request::JoinCall {
            channel: voice.id,
            public_key: [9; 32],
        },
    )
    .await;
    assert!(matches!(joined, Response::Call { .. }));
    wait_for(&mut owner_events, |event| match event {
        Event::CallChanged { participants, .. } if participants.len() == 1 => Some(()),
        _ => None,
    })
    .await;

    owner.remove_member(user.id, true).await.unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), mallory.closed())
        .await
        .expect("the server closes the connection");
    match closed {
        quinn::ConnectionError::ApplicationClosed(reason) => {
            assert_eq!(reason.error_code.into_inner(), u64::from(close::BANNED));
        }
        other => panic!("expected a close from the server, got {other:?}"),
    }
    // And takes the connection out of its call.
    wait_for(&mut owner_events, |event| match event {
        Event::CallChanged { participants, .. } if participants.is_empty() => Some(()),
        _ => None,
    })
    .await;
    assert!(owner.snapshot().await.unwrap().calls.is_empty());
    server.shutdown().await;
}

#[tokio::test]
async fn data_and_identity_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (server, owner, _events, _) = server_with_owner(dir.path()).await;
    let general = general(&owner).await;
    owner
        .send_message(general, "still here?", None, vec![])
        .await
        .unwrap();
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
    client.login("ash", PASSWORD, DEVICE).await.unwrap();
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
    let joined = friend
        .register(&invite, "birch", PASSWORD, DEVICE)
        .await
        .unwrap();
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

    let renamed = server
        .update(ServerChanges {
            name: Some("Renamed Fire".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(renamed.name, "Renamed Fire");
    assert_eq!(
        next_event(&mut owner_events).await,
        Event::ServerUpdated(renamed)
    );
    server.shutdown().await;
}

/// Wait for an event that `wanted` picks out, skipping others.
async fn wait_for<T>(events: &mut Events, mut wanted: impl FnMut(Event) -> Option<T>) -> T {
    loop {
        if let Some(found) = wanted(next_event(events).await) {
            return found;
        }
    }
}

async fn next_media(media: &mut campfire_client::Media) -> Option<bytes::Bytes> {
    tokio::time::timeout(Duration::from_millis(500), media.recv())
        .await
        .ok()
        .flatten()
}

#[tokio::test]
async fn calls_forward_media_only_within_the_call() {
    use campfire_client::proto::{SealedKey, media};
    let dir = tempfile::tempdir().unwrap();
    let (server, owner, mut owner_events, _) = server_with_owner(dir.path()).await;
    let (birch, mut birch_events, birch_session) = join(&server, "birch").await;
    let (cedar, _cedar_events, _) = join(&server, "cedar").await;
    let general = general(&owner).await;
    let voice = owner.create_channel("hangout", true).await.unwrap();
    assert_eq!(voice.kind, ChannelKind::Voice);
    assert_eq!(
        api_code(owner.history(voice.id, None, 10).await),
        ErrorCode::InvalidInput,
        "voice channels have no messages"
    );
    assert_eq!(
        api_code(owner.join_call(general, [0; 32]).await),
        ErrorCode::InvalidInput,
        "text channels have no calls"
    );

    let mut owner_media = owner.media();
    let mut birch_media = birch.media();
    let mut cedar_media = cedar.media();
    let (owner_slot, present) = owner.join_call(voice.id, [1; 32]).await.unwrap();
    assert_eq!((owner_slot, present.len()), (0, 1));
    let (birch_slot, present) = birch.join_call(voice.id, [2; 32]).await.unwrap();
    assert_eq!((birch_slot, present.len()), (1, 2));
    let seen = wait_for(&mut owner_events, |event| match event {
        Event::CallChanged { participants, .. } if participants.len() == 2 => Some(participants),
        _ => None,
    })
    .await;
    assert_eq!(seen[1].user, birch_session.user.id);
    assert_eq!(seen[1].public_key, [2; 32]);
    let calls = cedar.snapshot().await.unwrap().calls;
    assert_eq!(calls[0].1.len(), 2, "everyone sees who's in the call");

    // Media reaches the others in the call, stamped with the sender's slot.
    let mut audio = media::sent(media::AUDIO, 5).to_vec();
    audio.extend_from_slice(b"sealed opus");
    owner.send_media(audio.clone()).unwrap();
    let received = next_media(&mut birch_media).await.expect("birch hears it");
    assert_eq!(
        media::parse_forwarded(&received),
        Some((media::AUDIO, owner_slot, 5, &b"sealed opus"[..]))
    );
    assert!(
        next_media(&mut cedar_media).await.is_none(),
        "not in the call"
    );
    assert!(
        next_media(&mut owner_media).await.is_none(),
        "no echo to the sender"
    );

    // Keys go to exactly one member.
    birch
        .share_keys(vec![SealedKey {
            to_slot: owner_slot,
            sealed: vec![7; 48],
        }])
        .await
        .unwrap();
    let (from, sealed) = wait_for(&mut owner_events, |event| match event {
        Event::KeyShared { from_slot, sealed } => Some((from_slot, sealed)),
        _ => None,
    })
    .await;
    assert_eq!((from, sealed.len()), (birch_slot, 48));

    // Screen pictures go only to those watching that screen, and only while
    // it's being shared.
    let (_, _) = cedar.join_call(voice.id, [3; 32]).await.unwrap();
    let mut video = media::sent(media::VIDEO, 9).to_vec();
    video.extend_from_slice(b"sealed tile");
    owner.send_media(video.clone()).unwrap();
    birch.watch_screen(Some(owner_slot)).await.unwrap();
    assert!(
        next_media(&mut birch_media).await.is_none(),
        "not sharing yet"
    );
    owner.call_state(false, false, true).await.unwrap();
    // The sharer hears how many are watching.
    let watching = wait_for(&mut owner_events, |event| match event {
        Event::ScreenWatchers { count } => Some(count),
        _ => None,
    })
    .await;
    assert_eq!(watching, 1, "birch");
    owner.send_media(video.clone()).unwrap();
    let received = next_media(&mut birch_media).await.expect("birch watches");
    assert_eq!(media::parse_forwarded(&received).unwrap().0, media::VIDEO);
    assert!(
        next_media(&mut cedar_media).await.is_none(),
        "cedar isn't watching"
    );
    // A watcher asks the sharer for a whole picture.
    let mut ask = media::sent(media::KEYFRAME_REQUEST, 0).to_vec();
    ask.extend_from_slice(&owner_slot.to_be_bytes());
    birch.send_media(ask).unwrap();
    let received = next_media(&mut owner_media)
        .await
        .expect("the sharer hears");
    assert_eq!(
        media::parse_forwarded(&received).unwrap().0,
        media::KEYFRAME_REQUEST
    );
    assert!(next_media(&mut cedar_media).await.is_none());
    // Or for missing pieces of a video picture: only the sharer gets it.
    let mut ask = media::sent(media::RESEND_REQUEST, 0).to_vec();
    ask.extend_from_slice(&owner_slot.to_be_bytes());
    ask.extend_from_slice(&[0, 0, 0, 9, 0, 2]);
    birch.send_media(ask).unwrap();
    let received = next_media(&mut owner_media)
        .await
        .expect("the sharer hears");
    let (kind, _, _, payload) = media::parse_forwarded(&received).unwrap();
    assert_eq!(kind, media::RESEND_REQUEST);
    assert_eq!(&payload[2..], &[0, 0, 0, 9, 0, 2]);
    assert!(next_media(&mut cedar_media).await.is_none());
    birch.watch_screen(None).await.unwrap();
    let watching = wait_for(&mut owner_events, |event| match event {
        Event::ScreenWatchers { count } => Some(count),
        _ => None,
    })
    .await;
    assert_eq!(watching, 0, "nobody now");
    owner.send_media(video).unwrap();
    assert!(
        next_media(&mut birch_media).await.is_none(),
        "stopped watching"
    );
    cedar.leave_call().await.unwrap();

    // Deafened members get no media.
    birch.call_state(false, true, false).await.unwrap();
    owner.send_media(audio).unwrap();
    assert!(next_media(&mut birch_media).await.is_none());

    // Leaving, including by disconnecting, updates everyone.
    birch.close().await;
    let left = wait_for(&mut owner_events, |event| match event {
        Event::CallChanged { participants, .. } if participants.len() == 1 => Some(participants),
        _ => None,
    })
    .await;
    assert_eq!(left[0].slot, owner_slot);
    let _ = birch_events.try_recv();
    server.shutdown().await;
}
