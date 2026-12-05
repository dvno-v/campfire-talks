//! Two people in a call through a real server: keys exchanged through it,
//! audio encrypted, forwarded as datagrams, decrypted, and played.

use std::time::Duration;

use campfire_client::Client;
use campfire_client::proto::{Event, SealedKey};
use campfire_server::Config;
use campfire_voice::core::{Core, RATE, STEP};
use campfire_voice::crypto::{CallIdentity, MediaKey, Route};

const PASSWORD: &str = "a long enough password";

fn tone(step: usize) -> Vec<f32> {
    (0..STEP)
        .map(|i| {
            let t = (step * STEP + i) as f32 / RATE as f32;
            0.3 * (t * 300.0 * std::f32::consts::TAU).sin()
        })
        .collect()
}

#[tokio::test]
async fn a_call_carries_sound_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let server = campfire_server::start(Config {
        data_dir: dir.path().to_path_buf(),
        listen: "127.0.0.1:0".parse().unwrap(),
        advertise_host: "127.0.0.1".into(),
        server_name: "Calls".into(),
    })
    .await
    .unwrap();
    let owner_invite = server.owner_invite.clone().unwrap();
    let (alice, _) = Client::connect(&owner_invite.server).await.unwrap();
    alice
        .register(&owner_invite, "alice", PASSWORD, "test")
        .await
        .unwrap();
    let invite = server
        .create_invite(1, Duration::from_secs(600))
        .await
        .unwrap();
    let (bob, mut bob_events) = Client::connect(&invite.server).await.unwrap();
    bob.register(&invite, "bob", PASSWORD, "test")
        .await
        .unwrap();
    let room = alice.create_channel("room", true).await.unwrap().id;

    // Both join with fresh identities.
    let (alice_id, bob_id) = (CallIdentity::new().unwrap(), CallIdentity::new().unwrap());
    let (alice_slot, _) = alice.join_call(room, alice_id.public()).await.unwrap();
    let mut bob_media = bob.media();
    let (bob_slot, present) = bob.join_call(room, bob_id.public()).await.unwrap();
    let alice_public = present
        .iter()
        .find(|p| p.slot == alice_slot)
        .unwrap()
        .public_key;
    let bob_public = present
        .iter()
        .find(|p| p.slot == bob_slot)
        .unwrap()
        .public_key;

    // Alice seals her media key to Bob through the server.
    let alice_key = MediaKey::random(0).unwrap();
    let sealed = alice_id
        .seal(
            &alice_key,
            &bob_public,
            Route {
                channel: room,
                from_slot: alice_slot,
                to_slot: bob_slot,
            },
        )
        .unwrap();
    alice
        .share_keys(vec![SealedKey {
            to_slot: bob_slot,
            sealed,
        }])
        .await
        .unwrap();
    let delivered = loop {
        let event = tokio::time::timeout(Duration::from_secs(5), bob_events.recv())
            .await
            .unwrap()
            .unwrap();
        if let Event::KeyShared { from_slot, sealed } = event {
            break (from_slot, sealed);
        }
    };
    let opened = bob_id
        .open(
            &delivered.1,
            &alice_public,
            Route {
                channel: room,
                from_slot: delivered.0,
                to_slot: bob_slot,
            },
        )
        .unwrap();
    assert_eq!(opened, alice_key);

    let mut alice_core = Core::new(room, alice_slot, alice_key);
    let mut bob_core = Core::new(room, bob_slot, MediaKey::random(0).unwrap());
    bob_core.add_key(alice_slot, opened);
    for step in 0..100 {
        if let Some(datagram) = alice_core.capture(&tone(step)) {
            alice.send_media(datagram).unwrap();
        }
    }
    let mut energy = 0.0;
    let mut received = 0;
    while let Ok(Some(datagram)) =
        tokio::time::timeout(Duration::from_millis(500), bob_media.recv()).await
    {
        bob_core.receive(&datagram);
        received += 1;
        energy += bob_core.playout().iter().map(|s| s * s).sum::<f32>();
    }
    assert!(received >= 45, "most datagrams arrive ({received} of 50)");
    assert!(energy > 1.0, "bob hears alice (energy {energy})");
    server.shutdown().await;
}

#[tokio::test]
async fn a_shared_screen_reaches_the_watcher() {
    use campfire_voice::share::{Quality, Sharer, Viewer};
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let server = campfire_server::start(Config {
        data_dir: dir.path().to_path_buf(),
        listen: "127.0.0.1:0".parse().unwrap(),
        advertise_host: "127.0.0.1".into(),
        server_name: "Screens".into(),
    })
    .await
    .unwrap();
    let owner_invite = server.owner_invite.clone().unwrap();
    let (alice, _) = Client::connect(&owner_invite.server).await.unwrap();
    alice
        .register(&owner_invite, "alice", PASSWORD, "test")
        .await
        .unwrap();
    let invite = server
        .create_invite(1, Duration::from_secs(600))
        .await
        .unwrap();
    let (bob, _) = Client::connect(&invite.server).await.unwrap();
    bob.register(&invite, "bob", PASSWORD, "test")
        .await
        .unwrap();
    let room = alice.create_channel("room", true).await.unwrap().id;
    let (alice_slot, _) = alice.join_call(room, [1; 32]).await.unwrap();
    let mut bob_media = bob.media();
    bob.join_call(room, [2; 32]).await.unwrap();
    alice.call_state(false, false, true).await.unwrap();
    bob.watch_screen(Some(alice_slot)).await.unwrap();

    // Keys would come through ShareKeys, as in the audio test.
    let key = MediaKey::random(0).unwrap();
    let mut sharer =
        Sharer::new(room, alice_slot, key.clone(), Arc::default(), Quality::Text).unwrap();
    let mut viewer = Viewer::new(room);
    viewer.add_key(alice_slot, key);
    viewer.watch(Some(alice_slot));
    // Like an app: panels of flat colour, and text-like detail.
    let screen = image::RgbaImage::from_fn(1280, 720, |x, y| {
        if x < 240 {
            image::Rgba([30, 26, 22, 255])
        } else if (x * 7 + y * 3) % 11 < 3 && y % 24 < 14 {
            image::Rgba([235, 230, 220, 255])
        } else {
            image::Rgba([20, 18, 16, 255])
        }
    });
    let datagrams = sharer.frame(&screen);
    let largest = datagrams.iter().map(Vec::len).max().unwrap();
    let total: usize = datagrams.iter().map(Vec::len).sum();
    let count = datagrams.len();
    let mut received = 0;
    for datagram in datagrams {
        alice.send_media(datagram).expect("fits a datagram");
        // Don't outrun the local socket buffers.
        tokio::time::sleep(Duration::from_micros(300)).await;
    }
    while let Ok(Some(datagram)) =
        tokio::time::timeout(Duration::from_millis(500), bob_media.recv()).await
    {
        received += 1;
        viewer.receive(&datagram);
    }
    assert_eq!(received, count, "every datagram ({total} bytes) arrived");
    let picture = viewer.picture().expect("bob sees alice's screen");
    assert_eq!(picture.dimensions(), (1280, 720));
    let same = picture
        .pixels()
        .zip(screen.pixels())
        .filter(|(a, b)| a == b)
        .count();
    assert!(
        same as f64 > 0.95 * f64::from(1280 * 720),
        "almost every pixel arrives exactly ({same}); largest datagram {largest} bytes"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn video_and_sound_reach_only_those_watching() {
    use campfire_client::proto::media;
    use campfire_voice::core::{Core, FRAME};
    use campfire_voice::share::{Quality, Sharer, SoundSharer, Viewer};
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let server = campfire_server::start(Config {
        data_dir: dir.path().to_path_buf(),
        listen: "127.0.0.1:0".parse().unwrap(),
        advertise_host: "127.0.0.1".into(),
        server_name: "Films".into(),
    })
    .await
    .unwrap();
    let owner_invite = server.owner_invite.clone().unwrap();
    let (alice, _) = Client::connect(&owner_invite.server).await.unwrap();
    alice
        .register(&owner_invite, "alice", PASSWORD, "test")
        .await
        .unwrap();
    let mut others = Vec::new();
    for name in ["bob", "carol"] {
        let invite = server
            .create_invite(1, Duration::from_secs(600))
            .await
            .unwrap();
        let (client, _) = Client::connect(&invite.server).await.unwrap();
        client
            .register(&invite, name, PASSWORD, "test")
            .await
            .unwrap();
        others.push(client);
    }
    let (bob, carol) = (&others[0], &others[1]);
    let room = alice.create_channel("room", true).await.unwrap().id;
    let (alice_slot, _) = alice.join_call(room, [1; 32]).await.unwrap();
    let mut bob_media = bob.media();
    let mut carol_media = carol.media();
    let (bob_slot, _) = bob.join_call(room, [2; 32]).await.unwrap();
    carol.join_call(room, [3; 32]).await.unwrap();
    alice.call_state(false, false, true).await.unwrap();
    // Bob watches; Carol only listens to the call.
    bob.watch_screen(Some(alice_slot)).await.unwrap();

    let key = MediaKey::random(0).unwrap();
    let mut sharer = Sharer::new(
        room,
        alice_slot,
        key.clone(),
        Arc::default(),
        Quality::Hd720,
    )
    .unwrap();
    let mut sound = SoundSharer::new(room, alice_slot, key.clone(), Arc::default());
    let mut viewer = Viewer::new(room);
    viewer.add_key(alice_slot, key.clone());
    viewer.watch(Some(alice_slot));
    let mut bob_core = Core::new(room, bob_slot, MediaKey::random(0).unwrap());
    bob_core.add_key(alice_slot, key);
    bob_core.watch(Some(alice_slot));

    let screen = |t: u32| {
        image::RgbaImage::from_fn(1280, 720, |x, y| {
            image::Rgba([((x + t * 8) % 256) as u8, (y % 256) as u8, 90, 255])
        })
    };
    let mut sent = 0;
    for t in 0..5 {
        let mut datagrams = sharer.frame(&screen(t));
        let samples: Vec<f32> = (0..FRAME * 2)
            .map(|i| 0.3 * ((i / 2 + t as usize * FRAME) as f32 * 0.05).sin())
            .collect();
        datagrams.extend(sound.push(&samples));
        for datagram in datagrams {
            alice.send_media(datagram).expect("fits a datagram");
            sent += 1;
            tokio::time::sleep(Duration::from_micros(300)).await;
        }
    }
    let mut kinds = Vec::new();
    while let Ok(Some(datagram)) =
        tokio::time::timeout(Duration::from_millis(500), bob_media.recv()).await
    {
        kinds.push(datagram[1]);
        viewer.receive(&datagram);
        bob_core.receive(&datagram);
    }
    assert_eq!(kinds.len(), sent, "bob gets every datagram");
    assert_eq!(
        kinds.iter().filter(|k| **k == media::SCREEN_AUDIO).count(),
        5
    );
    let picture = viewer.picture().expect("bob sees the video");
    assert_eq!(picture.dimensions(), (1280, 720));
    let heard: f32 = (0..5)
        .map(|_| bob_core.playout_stereo().iter().map(|s| s * s).sum::<f32>())
        .sum();
    assert!(heard > 1.0, "bob hears the shared sound ({heard})");

    let carol_got = tokio::time::timeout(Duration::from_millis(300), carol_media.recv()).await;
    assert!(carol_got.is_err(), "carol, not watching, gets none of it");
    server.shutdown().await;
}

/// A server with an account for each name, logged in.
async fn people(
    names: &[&str],
) -> (
    tempfile::TempDir,
    campfire_server::ServerHandle,
    Vec<(
        Client,
        campfire_client::Events,
        campfire_client::proto::UserId,
    )>,
) {
    let dir = tempfile::tempdir().unwrap();
    let server = campfire_server::start(Config {
        data_dir: dir.path().to_path_buf(),
        listen: "127.0.0.1:0".parse().unwrap(),
        advertise_host: "127.0.0.1".into(),
        server_name: "Calls".into(),
    })
    .await
    .unwrap();
    let mut out = Vec::new();
    for (index, name) in names.iter().enumerate() {
        let invite = if index == 0 {
            server.owner_invite.clone().unwrap()
        } else {
            server
                .create_invite(1, Duration::from_secs(600))
                .await
                .unwrap()
        };
        let (client, events) = Client::connect(&invite.server).await.unwrap();
        let session = client
            .register(&invite, name, PASSWORD, "test")
            .await
            .unwrap();
        out.push((client, events, session.user.id));
    }
    (dir, server, out)
}

/// One person's side of the call code, as the app runs it.
struct Party {
    client: Client,
    events: campfire_client::Events,
    check: campfire_voice::code::CodeCheck,
}

impl Party {
    async fn send(&self, steps: Vec<(u32, campfire_client::proto::CodeStep)>) {
        for (round, step) in steps {
            self.client.call_code(round, step).await.unwrap();
        }
    }

    async fn join(
        client: Client,
        events: campfire_client::Events,
        room: campfire_client::proto::ChannelId,
    ) -> Party {
        let identity = CallIdentity::new().unwrap();
        let (slot, participants) = client.join_call(room, identity.public()).await.unwrap();
        let mut party = Party {
            client,
            events,
            check: campfire_voice::code::CodeCheck::new(room, slot, identity.public()),
        };
        let steps = party.check.update(&participants);
        party.send(steps).await;
        party
    }
}

/// Pass the server's lists to everyone until all of them show words.
async fn words(parties: &mut [Party]) -> Vec<String> {
    use campfire_voice::code::CodeStatus;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        for party in parties.iter_mut() {
            while let Ok(event) = party.events.try_recv() {
                if let Event::CallChanged { participants, .. } = event {
                    let steps = party.check.update(&participants);
                    party.send(steps).await;
                }
            }
            let steps = party.check.tick();
            party.send(steps).await;
        }
        let statuses: Vec<CodeStatus> = parties.iter().map(|p| p.check.status()).collect();
        assert!(
            !statuses.contains(&CodeStatus::Warning),
            "an honest server raises no warning"
        );
        if let Some(words) = statuses
            .iter()
            .map(|s| match s {
                CodeStatus::Ready(words) => Some(words.clone()),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()
        {
            return words;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no code: {statuses:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn everyone_reaches_the_same_call_code() {
    let (_dir, server, mut people) = people(&["alice", "bob", "carol"]).await;
    let (carol, carol_events, _) = people.pop().unwrap();
    let (bob, bob_events, _) = people.pop().unwrap();
    let (alice, alice_events, _) = people.pop().unwrap();
    let room = alice.create_channel("room", true).await.unwrap().id;
    let mut parties = vec![
        Party::join(alice, alice_events, room).await,
        Party::join(bob, bob_events, room).await,
    ];
    let two = words(&mut parties).await;
    assert_eq!(two[0], two[1]);
    assert_eq!(two[0].split(' ').count(), 4);

    // Someone joining starts a new round, and new words for everyone.
    parties.push(Party::join(carol, carol_events, room).await);
    let three = loop {
        let three = words(&mut parties).await;
        // Alice and Bob may still show the old round's words for a moment.
        if three.iter().all(|w| *w != two[0]) {
            break three;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(three.iter().all(|w| *w == three[0]), "{three:?}");

    // Leaving does too.
    let carol = parties.pop().unwrap();
    carol.client.leave_call().await.unwrap();
    let again = loop {
        let again = words(&mut parties).await;
        if again.iter().all(|w| *w != three[0]) {
            break again;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(again[0], again[1]);
    server.shutdown().await;
}

#[tokio::test]
async fn the_server_keeps_call_traffic_in_bounds() {
    use campfire_client::proto::{ErrorCode, SealedKey, media};
    let (_dir, server, people) = people(&["alice", "bob", "carol"]).await;
    let [(alice, _, _), (bob, _, _), (carol, _, _)] = &people[..] else {
        unreachable!()
    };
    let room = alice.create_channel("room", true).await.unwrap().id;
    let mut alice_media = alice.media();
    let mut bob_media = bob.media();
    let (alice_slot, _) = alice.join_call(room, [1; 32]).await.unwrap();
    bob.join_call(room, [2; 32]).await.unwrap();
    carol.join_call(room, [3; 32]).await.unwrap();
    let drain = |media: &mut campfire_client::Media| while media.try_recv().is_ok() {};

    // Only someone watching a screen may ask its sharer for pictures.
    alice.call_state(false, false, true).await.unwrap();
    bob.watch_screen(Some(alice_slot)).await.unwrap();
    let ask = campfire_voice::share::keyframe_request(alice_slot);
    carol.send_media(ask.clone()).unwrap();
    let nothing = tokio::time::timeout(Duration::from_millis(300), alice_media.recv()).await;
    assert!(nothing.is_err(), "carol isn't watching");
    bob.send_media(ask).unwrap();
    let asked = tokio::time::timeout(Duration::from_secs(2), alice_media.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(asked[1], media::KEYFRAME_REQUEST);

    // Voice beyond what speech needs is dropped.
    drain(&mut bob_media);
    for sequence in 0..100 {
        let mut audio = media::sent(media::AUDIO, sequence).to_vec();
        audio.extend_from_slice(&[0; 1000]);
        alice.send_media(audio).unwrap();
        tokio::time::sleep(Duration::from_micros(200)).await;
    }
    let mut heard = 0;
    while let Ok(Some(_)) = tokio::time::timeout(Duration::from_millis(300), bob_media.recv()).await
    {
        heard += 1;
    }
    assert!(
        (10..=17).contains(&heard),
        "about 16 kB got through ({heard})"
    );

    // Requests that would flood everyone's events are refused.
    let keys: Vec<SealedKey> = (0..16)
        .map(|to_slot| SealedKey {
            to_slot,
            sealed: vec![0; 61],
        })
        .collect();
    let mut refused = false;
    for _ in 0..64 {
        match carol.share_keys(keys.clone()).await {
            Ok(()) => {}
            Err(campfire_client::ClientError::Api(error)) => {
                assert_eq!(error.code, ErrorCode::RateLimited);
                refused = true;
                break;
            }
            Err(other) => panic!("{other}"),
        }
    }
    assert!(refused, "a flood of keys is held back");

    // A second reader on the same connection takes over from the first.
    let mut first = alice.media();
    let mut second = alice.media();
    assert!(first.recv().await.is_none(), "the first one ends");
    let mut audio = media::sent(media::AUDIO, 1000).to_vec();
    audio.extend_from_slice(b"hi");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    bob.send_media(audio).unwrap();
    let got = tokio::time::timeout(Duration::from_secs(2), second.recv())
        .await
        .unwrap();
    assert!(got.is_some(), "the second one gets it");
    server.shutdown().await;
}

#[tokio::test]
async fn leaving_a_group_conversation_leaves_its_call() {
    let (_dir, server, mut people) = people(&["alice", "bob", "carol"]).await;
    let ids: Vec<_> = people.iter().map(|(_, _, id)| *id).collect();
    let group = people[0]
        .0
        .open_direct(vec![ids[1], ids[2]])
        .await
        .unwrap()
        .id;
    for (index, (client, _, _)) in people.iter().enumerate() {
        client
            .join_call(group, [index as u8 + 1; 32])
            .await
            .unwrap();
    }
    people[2].0.leave_direct(group).await.unwrap();
    let left_alone = |participants: &[campfire_client::proto::VoiceParticipant]| {
        participants.len() == 2 && !participants.iter().any(|p| p.user == ids[2])
    };
    for index in [0, 2] {
        let events = &mut people[index].1;
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap();
            if let Event::CallChanged {
                channel,
                participants,
            } = event
                && channel == group
                && left_alone(&participants)
            {
                break;
            }
        }
    }
    let calls = people[0].0.snapshot().await.unwrap().calls;
    assert!(left_alone(&calls[0].1), "carol is out of the call");
    server.shutdown().await;
}
