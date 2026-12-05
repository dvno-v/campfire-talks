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
