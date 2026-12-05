//! Being in a call: joining, handing out and rotating media keys, mute and
//! deafen, and leaving. The audio itself runs in `campfire_voice::Engine`.

use std::collections::HashMap;
use std::sync::Arc;

use campfire_client::Client;
use campfire_client::proto::{ChannelId, SealedKey, VoiceParticipant};
use campfire_voice::crypto::{self, CallIdentity, MediaKey, Route};
use campfire_voice::engine::{Control, Engine};

use crate::controller::Controller;
use crate::worker::{ServerKey, describe};

pub struct Call {
    pub key: ServerKey,
    pub channel: ChannelId,
    pub slot: u16,
    identity: CallIdentity,
    media_key: MediaKey,
    engine: Engine,
    client: Arc<Client>,
    runtime: tokio::runtime::Handle,
    pub participants: Vec<VoiceParticipant>,
    /// Who has this device's current media key, by slot and public key.
    shared: HashMap<u16, [u8; 32]>,
    pub muted: bool,
    pub deafened: bool,
}

impl Call {
    pub fn code(&self) -> String {
        let keys: Vec<[u8; 32]> = self.participants.iter().map(|p| p.public_key).collect();
        crypto::call_code(&keys)
    }

    pub fn levels(&self) -> Vec<(u16, f32)> {
        self.engine.levels()
    }

    pub fn problem(&self) -> Option<String> {
        self.engine.problem()
    }

    /// Seal this device's media key to everyone in the call who lacks it.
    fn share(&mut self) {
        let mut keys = Vec::new();
        for participant in &self.participants {
            if participant.slot == self.slot
                || self.shared.get(&participant.slot) == Some(&participant.public_key)
            {
                continue;
            }
            let route = Route {
                channel: self.channel,
                from_slot: self.slot,
                to_slot: participant.slot,
            };
            if let Ok(sealed) = self
                .identity
                .seal(&self.media_key, &participant.public_key, route)
            {
                keys.push(SealedKey {
                    to_slot: participant.slot,
                    sealed,
                });
                self.shared.insert(participant.slot, participant.public_key);
            }
        }
        if keys.is_empty() {
            return;
        }
        let client = self.client.clone();
        self.runtime.spawn(async move {
            let _ = client.share_keys(keys).await;
        });
    }

    /// The call's members changed: hand the key to newcomers, and after a
    /// departure, start over with a new key nobody who left has.
    pub fn update(&mut self, participants: Vec<VoiceParticipant>) {
        let departed: Vec<u16> = self
            .participants
            .iter()
            .filter(|old| {
                !participants
                    .iter()
                    .any(|p| p.slot == old.slot && p.public_key == old.public_key)
            })
            .map(|old| old.slot)
            .collect();
        self.participants = participants;
        if !departed.is_empty() {
            for slot in &departed {
                self.engine.control(Control::Forget(*slot));
            }
            if let Ok(next) = self.media_key.next() {
                self.media_key = next.clone();
                self.engine.control(Control::SetKey(next));
                self.shared.clear();
            }
        }
        self.share();
    }

    /// Someone handed us their media key.
    pub fn key_shared(&mut self, from_slot: u16, sealed: &[u8]) {
        let Some(sender) = self.participants.iter().find(|p| p.slot == from_slot) else {
            return;
        };
        let route = Route {
            channel: self.channel,
            from_slot,
            to_slot: self.slot,
        };
        if let Ok(key) = self.identity.open(sealed, &sender.public_key, route) {
            self.engine.control(Control::AddKey(from_slot, key));
        }
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        self.engine.control(Control::Muted(muted));
        self.report();
    }

    pub fn set_deafened(&mut self, deafened: bool) {
        self.deafened = deafened;
        // Deafening mutes too, as people expect.
        if deafened {
            self.muted = true;
            self.engine.control(Control::Muted(true));
        }
        self.engine.control(Control::Deafened(deafened));
        self.report();
    }

    fn report(&self) {
        let (client, muted, deafened) = (self.client.clone(), self.muted, self.deafened);
        self.runtime.spawn(async move {
            let _ = client.call_state(muted, deafened, false).await;
        });
    }

    pub fn leave(self) {
        let client = self.client.clone();
        self.runtime.spawn(async move {
            let _ = client.leave_call().await;
        });
        // Dropping the engine stops the audio.
    }
}

impl Controller {
    /// Join the call in `channel` on the current server, leaving any other.
    pub fn join_call(&mut self, channel: ChannelId) {
        let Some(key) = self.current else { return };
        if self
            .call
            .as_ref()
            .is_some_and(|call| call.key == key && call.channel == channel)
        {
            return;
        }
        if let Some(previous) = self.call.take() {
            previous.leave();
        }
        let Some(client) = self.server(key).and_then(|s| s.client.clone()) else {
            self.notice("Not connected right now.");
            return;
        };
        crate::platform::ask_for_microphone();
        let identity = match CallIdentity::new() {
            Ok(identity) => identity,
            Err(error) => {
                self.notice(format!("Couldn't start the call: {error}"));
                return;
            }
        };
        let public = identity.public();
        self.joining_call = Some(channel);
        self.spawn(async move {
            let joined = client.join_call(channel, public).await;
            move |c: &mut Controller| {
                c.joining_call = None;
                match joined {
                    Ok((slot, participants)) => {
                        c.start_call(key, channel, slot, participants, identity, client)
                    }
                    Err(error) => c.notice(describe(&error)),
                }
            }
        });
    }

    fn start_call(
        &mut self,
        key: ServerKey,
        channel: ChannelId,
        slot: u16,
        participants: Vec<VoiceParticipant>,
        identity: CallIdentity,
        client: Arc<Client>,
    ) {
        let Ok(media_key) = MediaKey::random(0) else {
            self.notice("Couldn't start the call: no random numbers.");
            return;
        };
        let sender = client.clone();
        let engine = Engine::start(channel, slot, media_key.clone(), move |datagram| {
            // Late or dropped audio is better than queued audio.
            let _ = sender.send_media(datagram);
        });
        // Forward what the server passes on to the audio thread.
        let controls = engine.controls();
        let mut media = client.media();
        self.runtime.spawn(async move {
            while let Some(datagram) = media.recv().await {
                if controls.send(Control::Datagram(datagram.to_vec())).is_err() {
                    return;
                }
            }
        });
        let mut call = Call {
            key,
            channel,
            slot,
            identity,
            media_key,
            engine,
            client,
            runtime: self.runtime.clone(),
            participants: Vec::new(),
            shared: HashMap::new(),
            muted: false,
            deafened: false,
        };
        call.update(participants);
        self.call = Some(call);
        if let Some(server) = self.server_mut(key)
            && let Some(snapshot) = &mut server.snapshot
        {
            snapshot.calls.retain(|(id, _)| *id != channel);
        }
    }

    pub fn leave_call(&mut self) {
        if let Some(call) = self.call.take() {
            call.leave();
        }
    }

    /// Calls end with their connection; after a reconnect, join again.
    pub fn rejoin_call(&mut self, key: ServerKey) {
        let Some(channel) = self
            .call
            .as_ref()
            .filter(|call| call.key == key)
            .map(|call| call.channel)
        else {
            return;
        };
        self.call = None;
        let previous = self.current;
        self.current = Some(key);
        self.join_call(channel);
        self.current = previous;
    }
}
