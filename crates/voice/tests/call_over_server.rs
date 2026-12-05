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
    use campfire_voice::share::{Sharer, Viewer};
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
    let mut sharer = Sharer::new(room, alice_slot, key.clone(), Arc::default());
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
