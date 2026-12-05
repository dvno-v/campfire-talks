//! Being in a call: joining, handing out and rotating media keys, mute and
//! deafen, sharing and watching screens, and leaving. The audio runs in
//! `campfire_voice::engine`, screens in `campfire_voice::share`.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::AtomicU32;
use std::sync::mpsc::TrySendError;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use campfire_client::Client;
use campfire_client::proto::{ChannelId, CodeStep, SealedKey, UserId, VoiceParticipant, media};
use campfire_voice::code::{CodeCheck, CodeStatus};
use campfire_voice::crypto::{CallIdentity, MediaKey, Route};
use campfire_voice::engine::{Control, Engine, Setup};
use campfire_voice::share::{
    Quality, ShareControl, ShareHandle, ViewerRequest, WatchControl, Watching,
};
use image::RgbaImage;
use slint::ComponentHandle;

use crate::controller::Controller;
use crate::worker::{ServerKey, describe};

thread_local! {
    /// The join on its way, if any: its number and server. Leaving (or
    /// joining elsewhere) meanwhile clears it, so its answer is ignored.
    static JOINING: Cell<Option<(u64, ServerKey)>> = const { Cell::new(None) };
    static JOIN_ATTEMPTS: Cell<u64> = const { Cell::new(0) };
}

/// What joining again carries over from a call that ended with its
/// connection, so a dropped connection doesn't unmute anyone.
#[derive(Debug, Clone, Copy, Default)]
struct Carry {
    muted: bool,
    deafened: bool,
    /// Whose screen to go on watching once they're seen sharing.
    rewatch: Option<UserId>,
}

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
    /// The call code's commit-then-reveal exchange.
    code: CodeCheck,
    /// Call-code steps, sent in order by one task.
    code_steps: tokio::sync::mpsc::UnboundedSender<(u32, CodeStep)>,
    /// Whether a timer will start a held-back round of the call code.
    code_tick: bool,
    /// Whose screen to watch once they're seen sharing, after joining again.
    rewatch: Option<UserId>,
    /// Whether a member list from after this device joined has arrived.
    /// Until then, a list without it is older than the join, not a sign
    /// that it was dropped.
    confirmed: bool,
    /// Who has this device's current media key, by slot and public key.
    shared: HashMap<u16, [u8; 32]>,
    /// Keys from slots not in the member list yet, opened once the list
    /// catches up.
    unopened: Vec<(u16, Vec<u8>)>,
    pub muted: bool,
    pub deafened: bool,
    // Screens.
    watching: Watching,
    /// Whose screen is being watched.
    pub watched: Option<u16>,
    picture_seen: u64,
    /// Number screen pictures and sound across shares, so none repeats under
    /// a key.
    video_sequence: Arc<AtomicU32>,
    sound_sequence: Arc<AtomicU32>,
    /// Where controls and viewers' requests go while sharing.
    share_controls: Arc<Mutex<Option<ShareHandle>>>,
    #[cfg(not(target_os = "android"))]
    share: Option<Share>,
    pub sharing: bool,
    pub share_starting: bool,
    /// How many are watching this device's screen.
    pub watchers: u16,
}

/// A running share and what feeds it; dropping it stops everything.
#[cfg(not(target_os = "android"))]
struct Share {
    // The share first, so it stops before what it reads from.
    _sharing: campfire_voice::share::Sharing,
    _capture: crate::capture::Capture,
    _sound: Option<crate::sound::SoundCapture>,
}

impl Call {
    /// The call code's words, once everyone's part has checked out.
    pub fn code(&self) -> String {
        match self.code.status() {
            CodeStatus::Ready(words) => words,
            _ => String::new(),
        }
    }

    /// Where the call code stands: "checking", "ready", or "warning".
    pub fn code_status(&self) -> &'static str {
        match self.code.status() {
            CodeStatus::Checking => "checking",
            CodeStatus::Ready(_) => "ready",
            CodeStatus::Warning => "warning",
        }
    }

    /// Send call-code steps, and come back for a round held back.
    fn send_code(&mut self, steps: Vec<(u32, CodeStep)>) {
        for step in steps {
            let _ = self.code_steps.send(step);
        }
        if !self.code_tick
            && let Some(wait) = self.code.waiting(Instant::now())
        {
            self.code_tick = true;
            slint::Timer::single_shot(wait, || {
                crate::controller::with(Controller::call_code_tick);
            });
        }
    }

    /// Whether `participants` has this device in it, as this call.
    pub fn includes_me(&self, participants: &[VoiceParticipant]) -> bool {
        let me = self.identity.public();
        participants
            .iter()
            .any(|p| p.slot == self.slot && p.public_key == me)
    }

    /// A member list arrived: true if it's current and was applied, false
    /// if it doesn't have this device in it.
    pub fn changed(&mut self, participants: Vec<VoiceParticipant>) -> bool {
        if !self.includes_me(&participants) {
            return false;
        }
        self.confirmed = true;
        self.update(participants);
        true
    }

    /// Whether a list without this device in it means it was dropped,
    /// rather than being from before it joined.
    pub fn dropped_by(&self, participants: &[VoiceParticipant]) -> bool {
        self.confirmed && !self.includes_me(participants)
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

    /// The call's members changed: start over with a new key that nobody who
    /// left has, and that nobody who just came had before now, and hand it
    /// to everyone.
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
        let arrived = participants.iter().any(|p| {
            p.slot != self.slot && !self.participants.iter().any(|old| old.slot == p.slot)
        });
        // The first update is joining: everyone already there "arrives".
        let first = self.participants.is_empty();
        self.participants = participants;
        if first || arrived {
            self.engine
                .control(Control::Cue(campfire_voice::core::Cue::Joined));
        } else if !departed.is_empty() {
            self.engine
                .control(Control::Cue(campfire_voice::core::Cue::Left));
        }
        for slot in &departed {
            self.engine.control(Control::Forget(*slot));
            self.watching.control(WatchControl::Forget(*slot));
        }
        // A newcomer mustn't be able to read what was said before they
        // came, nor someone who left what's said after.
        if !first
            && (arrived || !departed.is_empty())
            && let Ok(next) = self.media_key.next()
        {
            self.media_key = next.clone();
            self.engine.control(Control::SetKey(next.clone()));
            if let Some(share) = lock(&self.share_controls).as_ref() {
                share.control(ShareControl::SetKey(next));
            }
            self.shared.clear();
        }
        // Keys that came before their sender's arrival did.
        let waiting = std::mem::take(&mut self.unopened);
        for (from_slot, sealed) in waiting {
            if !departed.contains(&from_slot) {
                self.key_shared(from_slot, &sealed);
            }
        }
        // Stop watching a screen that's no longer shared.
        if let Some(watched) = self.watched
            && !self
                .participants
                .iter()
                .any(|p| p.slot == watched && p.sharing_screen)
        {
            self.watch(None);
        }
        // After joining again, go back to the screen that was being watched.
        if let Some(user) = self.rewatch
            && let Some(sharer) = self
                .participants
                .iter()
                .find(|p| p.user == user && p.sharing_screen && p.slot != self.slot)
                .map(|p| p.slot)
        {
            self.rewatch = None;
            self.watch(Some(sharer));
        }
        self.share();
        let steps = self.code.update(&self.participants);
        self.send_code(steps);
    }

    /// Watch the screen shared from `slot`, or stop.
    pub fn watch(&mut self, slot: Option<u16>) {
        if self.watched == slot {
            return;
        }
        self.watched = slot;
        self.watching.control(WatchControl::Watch(slot));
        self.engine.control(Control::Watch(slot));
        let client = self.client.clone();
        self.runtime.spawn(async move {
            // Ask for a whole picture only once the server passes the
            // screen on: one asked for sooner goes to nobody.
            if client.watch_screen(slot).await.is_ok()
                && let Some(slot) = slot
            {
                let _ = client.send_media(campfire_voice::share::keyframe_request(slot));
            }
        });
    }

    /// The watched screen's newest picture, when it changed: `Some(None)`
    /// means nothing has arrived yet.
    pub fn picture(&mut self) -> Option<Option<Arc<RgbaImage>>> {
        let (number, picture) = self.watching.picture_since(self.picture_seen)?;
        self.picture_seen = number;
        Some(picture)
    }

    /// Start sending what `capture` (and `sound`, if any) take. Returns why
    /// it couldn't start.
    #[cfg(not(target_os = "android"))]
    fn start_sharing(
        &mut self,
        capture: crate::capture::Capture,
        quality: Quality,
        sound: Option<crate::sound::SoundCapture>,
    ) -> Result<(), String> {
        use campfire_voice::share::{Sharer, Sharing, SoundSharer};
        let sharer = Sharer::new(
            self.channel,
            self.slot,
            self.media_key.clone(),
            self.video_sequence.clone(),
            quality,
        )?;
        let sound_sharer = sound.as_ref().map(|sound| {
            let sharer = SoundSharer::new(
                self.channel,
                self.slot,
                self.media_key.clone(),
                self.sound_sequence.clone(),
            );
            (sharer, sound.source())
        });
        let client = self.client.clone();
        let sharing = Sharing::start(sharer, capture.frames(), sound_sharer, move |datagram| {
            let _ = client.send_media(datagram);
        });
        *lock(&self.share_controls) = Some(sharing.handle());
        self.share = Some(Share {
            _sharing: sharing,
            _capture: capture,
            _sound: sound,
        });
        self.sharing = true;
        self.report();
        Ok(())
    }

    pub fn set_watchers(&mut self, count: u16) {
        self.watchers = count;
        if let Some(share) = lock(&self.share_controls).as_ref() {
            share.control(ShareControl::Watchers(count));
        }
    }

    pub fn stop_sharing(&mut self) {
        self.watchers = 0;
        *lock(&self.share_controls) = None;
        #[cfg(not(target_os = "android"))]
        {
            self.share = None;
        }
        if self.sharing {
            self.sharing = false;
            self.report();
        }
    }

    /// Someone handed us their media key.
    pub fn key_shared(&mut self, from_slot: u16, sealed: &[u8]) {
        let Some(sender) = self.participants.iter().find(|p| p.slot == from_slot) else {
            // Their arrival hasn't reached this device yet: keep the key
            // until it does.
            if self.unopened.len() < UNOPENED_MAX {
                self.unopened.push((from_slot, sealed.to_vec()));
            }
            return;
        };
        let route = Route {
            channel: self.channel,
            from_slot,
            to_slot: self.slot,
        };
        if let Ok(key) = self.identity.open(sealed, &sender.public_key, route) {
            self.engine.control(Control::AddKey(from_slot, key.clone()));
            self.watching.control(WatchControl::AddKey(from_slot, key));
        }
    }

    /// How loud a watched screen's sound plays, 0 to 1.
    pub fn set_share_volume(&self, volume: f32) {
        self.engine.control(Control::ShareVolume(volume));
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
        let (client, muted, deafened, sharing) =
            (self.client.clone(), self.muted, self.deafened, self.sharing);
        self.runtime.spawn(async move {
            let _ = client.call_state(muted, deafened, sharing).await;
        });
    }

    pub fn leave(self) {
        let client = self.client.clone();
        self.runtime.spawn(async move {
            let _ = client.leave_call().await;
        });
        // Dropping the engine stops the audio.
    }

    /// What joining again should keep of this call.
    fn carry(&self) -> Carry {
        Carry {
            muted: self.muted,
            deafened: self.deafened,
            rewatch: self.watched.and_then(|slot| {
                self.participants
                    .iter()
                    .find(|p| p.slot == slot)
                    .map(|p| p.user)
            }),
        }
    }
}

/// How loud a watched screen's sound plays until changed, in percent:
/// a little under full, since shared videos and games are usually mixed far
/// louder than voices.
const SHARE_VOLUME: u8 = 70;

/// Keys from unknown senders kept at most: one from everyone in a full
/// call, twice over.
const UNOPENED_MAX: usize = campfire_client::proto::VOICE_MAX_PARTICIPANTS * 2;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Controller {
    /// Join the call in `channel` on the current server, leaving any other.
    pub fn join_call(&mut self, channel: ChannelId) {
        let Some(key) = self.current else { return };
        self.join_with(key, channel, Carry::default());
    }

    fn join_with(&mut self, key: ServerKey, channel: ChannelId, carry: Carry) {
        if self
            .call
            .as_ref()
            .is_some_and(|call| call.key == key && call.channel == channel)
        {
            return;
        }
        self.abandon_join(Some(key));
        // Joining on the same server takes the connection out of its other
        // call by itself, unless joining fails; then it asks to leave.
        let replaced = match self.call.take() {
            Some(previous) if previous.key == key => true,
            Some(previous) => {
                previous.leave();
                false
            }
            None => false,
        };
        let Some(client) = self.server(key).and_then(|s| s.client.clone()) else {
            self.notice("Not connected right now.");
            return;
        };
        let identity = match CallIdentity::new() {
            Ok(identity) => identity,
            Err(error) => {
                self.notice(format!("Couldn't start the call: {error}"));
                return;
            }
        };
        let public = identity.public();
        let attempt = JOIN_ATTEMPTS.get() + 1;
        JOIN_ATTEMPTS.set(attempt);
        JOINING.set(Some((attempt, key)));
        self.joining_call = Some(channel);
        self.early_keys.clear();
        self.spawn(async move {
            // The call opens the microphone as soon as it starts: let the
            // person answer the system's question about it first.
            microphone_permission().await;
            let joined = client.join_call(channel, public).await;
            if joined.is_err() && replaced {
                let _ = client.leave_call().await;
            }
            move |c: &mut Controller| {
                if JOINING.get().map(|(at, _)| at) != Some(attempt) {
                    // Left, or joined elsewhere, meanwhile; leaving was
                    // already asked for, and goes after this.
                    return;
                }
                JOINING.set(None);
                c.joining_call = None;
                match joined {
                    Ok((slot, participants)) => {
                        c.start_call(key, channel, slot, participants, identity, client, carry)
                    }
                    Err(error) => c.notice(describe(&error)),
                }
            }
        });
    }

    /// Give up on a join that's on its way, asking its server to take this
    /// device back out, unless it's `except`'s.
    fn abandon_join(&mut self, except: Option<ServerKey>) {
        let Some((_, key)) = JOINING.take() else {
            return;
        };
        self.joining_call = None;
        if Some(key) != except
            && let Some(client) = self.server(key).and_then(|s| s.client.clone())
        {
            // The client sends it after the join, so it can't be overtaken.
            self.runtime.spawn(async move {
                let _ = client.leave_call().await;
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_call(
        &mut self,
        key: ServerKey,
        channel: ChannelId,
        slot: u16,
        participants: Vec<VoiceParticipant>,
        identity: CallIdentity,
        client: Arc<Client>,
        carry: Carry,
    ) {
        let Ok(media_key) = MediaKey::random(0) else {
            self.notice("Couldn't start the call: no random numbers.");
            return;
        };
        let sender = client.clone();
        let muted = carry.muted || carry.deafened;
        let setup = Setup {
            devices: campfire_voice::engine::Devices {
                microphone: self.prefs.microphone.clone(),
                speaker: self.prefs.speaker.clone(),
            },
            muted,
            deafened: carry.deafened,
        };
        let engine = Engine::start(channel, slot, media_key.clone(), setup, move |datagram| {
            // Late or dropped audio is better than queued audio.
            let _ = sender.send_media(datagram);
        });
        engine.control(Control::ShareVolume(self.share_volume()));
        let asker = client.clone();
        let watching = Watching::start(channel, move |request| {
            let _ = asker.send_media(request);
        });
        let share_controls: Arc<Mutex<Option<ShareHandle>>> = Arc::default();
        // Sort what the server passes on: sound to the audio thread,
        // screens to the watcher, viewers' requests to the share. Every
        // queue is bounded: a device that can't keep up drops datagrams
        // rather than falling further and further behind.
        let (audio, screens, share) = (
            engine.datagrams(),
            watching.datagrams(),
            share_controls.clone(),
        );
        let receiver = client.clone();
        self.runtime.spawn(async move {
            // Made here: it needs the runtime, which the interface thread
            // lacks. It takes over from the previous call's.
            let mut media = receiver.media();
            while let Some(datagram) = media.recv().await {
                let Some((kind, from, _, payload)) = media::parse_forwarded(&datagram) else {
                    continue;
                };
                match kind {
                    media::VIDEO | media::SCREEN_VIDEO => {
                        let _ = screens.try_send(datagram.to_vec());
                    }
                    media::KEYFRAME_REQUEST => {
                        if let Some(share) = lock(&share).as_ref() {
                            share.request(from, ViewerRequest::Refresh);
                        }
                    }
                    media::RESEND_REQUEST => {
                        if let Some((number, pieces)) =
                            campfire_voice::share::parse_resend_request(payload)
                            && let Some(share) = lock(&share).as_ref()
                        {
                            share.request(from, ViewerRequest::Resend(number, pieces));
                        }
                    }
                    // Voices, and the sound of a screen being watched.
                    _ => {
                        if let Err(TrySendError::Disconnected(_)) =
                            audio.try_send(datagram.to_vec())
                        {
                            // The call is over.
                            return;
                        }
                    }
                }
            }
        });
        let (code_steps, mut steps) = tokio::sync::mpsc::unbounded_channel();
        let stepper = client.clone();
        self.runtime.spawn(async move {
            // In order: a value revealed before its commitment is refused.
            while let Some((round, step)) = steps.recv().await {
                let _ = stepper.call_code(round, step).await;
            }
        });
        let mut call = Call {
            key,
            channel,
            slot,
            code: CodeCheck::new(channel, slot, identity.public()),
            code_steps,
            code_tick: false,
            rewatch: carry.rewatch,
            identity,
            media_key,
            engine,
            client,
            runtime: self.runtime.clone(),
            participants: Vec::new(),
            confirmed: false,
            shared: HashMap::new(),
            unopened: Vec::new(),
            muted,
            deafened: carry.deafened,
            watching,
            watched: None,
            picture_seen: 0,
            video_sequence: Arc::default(),
            sound_sequence: Arc::default(),
            share_controls,
            #[cfg(not(target_os = "android"))]
            share: None,
            sharing: false,
            share_starting: false,
            watchers: 0,
        };
        // Muted before the connection dropped: still muted, for everyone.
        if muted {
            call.report();
        }
        // The server announces a join before it answers, so the call's
        // newest member list may have come already: it's newer than the
        // answer's when it has this device in it.
        let newer = self
            .server(key)
            .and_then(|server| server.snapshot.as_ref())
            .and_then(|snapshot| snapshot.calls.iter().find(|(id, _)| *id == channel))
            .map(|(_, list)| list.clone())
            .filter(|list| call.includes_me(list));
        let participants = match newer {
            Some(list) => {
                call.confirmed = true;
                list
            }
            None => participants,
        };
        call.update(participants.clone());
        // So are keys members sent once they saw this device arrive.
        for (_, from_slot, sealed) in self
            .early_keys
            .drain(..)
            .filter(|(server, _, _)| *server == key)
        {
            call.key_shared(from_slot, &sealed);
        }
        self.call = Some(call);
        if let Some(server) = self.server_mut(key)
            && let Some(snapshot) = &mut server.snapshot
        {
            snapshot.calls.retain(|(id, _)| *id != channel);
            snapshot.calls.push((channel, participants));
        }
    }

    /// A round of the call code that was held back may start now.
    pub fn call_code_tick(&mut self) {
        if let Some(call) = self.call.as_mut() {
            call.code_tick = false;
            let steps = call.code.tick();
            call.send_code(steps);
            self.render();
        }
    }

    /// Start sharing this computer's screen in the call, or stop. Starting
    /// asks how to share it first, and which screen when there are several
    /// and no system picker.
    pub fn toggle_share_screen(&mut self) {
        let Some(call) = self.call.as_mut() else {
            return;
        };
        if call.sharing {
            call.stop_sharing();
            return;
        }
        if call.share_starting {
            return;
        }
        #[cfg(not(target_os = "android"))]
        {
            let ui = self.ui();
            let state = ui.global::<crate::AppState>();
            state.set_share_quality(self.share_quality().name().into());
            state.set_share_sound(!self.prefs.share_without_sound);
            state.set_screen_choices(slint::ModelRc::default());
            state.set_screens_loading(!crate::capture::system_picker());
            state.set_overlay("share-picker".into());
            if crate::capture::system_picker() {
                return;
            }
            self.spawn(async move {
                let screens = tokio::task::spawn_blocking(crate::capture::screens)
                    .await
                    .unwrap_or_default();
                move |c: &mut Controller| {
                    let ui = c.ui();
                    let state = ui.global::<crate::AppState>();
                    state.set_screens_loading(false);
                    // With one screen, there's nothing to pick.
                    let forced =
                        std::env::var("CAMPFIRE_APP_PREVIEW").is_ok_and(|p| p == "share-picker");
                    if screens.len() <= 1 && !forced {
                        return;
                    }
                    let items: Vec<crate::ScreenItem> = screens
                        .into_iter()
                        .map(|s| crate::ScreenItem {
                            id: s.id as i32,
                            name: s.name.into(),
                            detail: format!(
                                "{} × {}{}",
                                s.size.0,
                                s.size.1,
                                if s.main { " · main screen" } else { "" }
                            )
                            .into(),
                            preview: s
                                .preview
                                .map(|p| {
                                    slint::Image::from_rgba8(
                                        slint::SharedPixelBuffer::clone_from_slice(
                                            p.as_raw(),
                                            p.width(),
                                            p.height(),
                                        ),
                                    )
                                })
                                .unwrap_or_default(),
                        })
                        .collect();
                    state.set_screen_choices(slint::ModelRc::new(slint::VecModel::from(items)));
                }
            });
        }
    }

    /// How the next share is sent: as last time, or 720p video.
    pub fn share_quality(&self) -> Quality {
        self.prefs
            .share_quality
            .as_deref()
            .and_then(Quality::from_name)
            .unwrap_or(Quality::Hd720)
    }

    pub fn choose_share_quality(&mut self, name: &str) {
        if let Some(quality) = Quality::from_name(name) {
            self.prefs.share_quality = Some(quality.name().into());
            self.save_prefs();
            self.ui()
                .global::<crate::AppState>()
                .set_share_quality(quality.name().into());
        }
    }

    pub fn set_share_sound(&mut self, on: bool) {
        self.prefs.share_without_sound = !on;
        self.save_prefs();
        self.ui().global::<crate::AppState>().set_share_sound(on);
    }

    /// Start sharing `screen`, or the main one.
    pub fn share_screen(&mut self, screen: Option<u32>) {
        #[cfg(target_os = "android")]
        let _ = screen;
        #[cfg(not(target_os = "android"))]
        {
            let Some(call) = self.call.as_mut() else {
                return;
            };
            if call.sharing || call.share_starting {
                return;
            }
            call.share_starting = true;
            let (key, channel) = (call.key, call.channel);
            let quality = self.share_quality();
            let with_sound = !self.prefs.share_without_sound;
            self.spawn(async move {
                let started = tokio::task::spawn_blocking(move || {
                    let capture = crate::capture::Capture::start(screen, quality)?;
                    // The screen first: on Wayland, the person may still
                    // cancel in the system's picker.
                    let sound = with_sound.then(crate::sound::SoundCapture::start);
                    Ok((capture, sound))
                })
                .await;
                move |c: &mut Controller| {
                    let Some(call) = c
                        .call
                        .as_mut()
                        .filter(|call| call.key == key && call.channel == channel)
                    else {
                        return;
                    };
                    call.share_starting = false;
                    match started {
                        Ok(Ok((capture, sound))) => {
                            let (sound, sound_problem) = match sound {
                                Some(Ok(sound)) => (Some(sound), None),
                                Some(Err(problem)) => (None, Some(problem)),
                                None => (None, None),
                            };
                            if let Err(problem) = call.start_sharing(capture, quality, sound) {
                                c.notice(format!("Couldn't share your screen: {problem}"));
                            } else if let Some(problem) = sound_problem {
                                c.notice(format!("Sharing without sound: {problem}"));
                            }
                        }
                        Ok(Err(crate::capture::Failure::Cancelled)) => {}
                        Ok(Err(crate::capture::Failure::Problem(problem))) => {
                            c.notice(format!("Couldn't share your screen: {problem}"));
                        }
                        Err(_) => c.notice("Couldn't share your screen."),
                    }
                    c.render();
                }
            });
            self.render();
        }
    }

    /// How loud a watched screen's sound plays, 0 to 1.
    pub fn share_volume(&self) -> f32 {
        f32::from(self.prefs.share_volume.unwrap_or(SHARE_VOLUME).min(100)) / 100.0
    }

    /// Turn a watched screen's sound up or down; `keep` remembers it.
    pub fn set_share_volume(&mut self, volume: f32, keep: bool) {
        let percent = (volume.clamp(0.0, 1.0) * 100.0).round() as u8;
        self.prefs.share_volume = Some(percent);
        if let Some(call) = &self.call {
            call.set_share_volume(self.share_volume());
        }
        if keep {
            self.save_prefs();
        }
    }

    /// Mute a watched screen's sound, or bring it back as it was.
    pub fn toggle_share_volume(&mut self) {
        let volume = self.share_volume();
        if volume > 0.0 {
            self.share_volume_before_mute = volume;
            self.set_share_volume(0.0, true);
        } else {
            let before = self.share_volume_before_mute;
            let restored = if before > 0.0 {
                before
            } else {
                f32::from(SHARE_VOLUME) / 100.0
            };
            self.set_share_volume(restored, true);
        }
    }

    pub fn watch_screen(&mut self, slot: Option<u16>) {
        if let Some(call) = self.call.as_mut() {
            call.watch(slot);
            let ui = self.ui();
            let state = ui.global::<crate::AppState>();
            state.set_screen_waiting(slot.is_some());
            if slot.is_none() {
                state.set_screen_picture(Default::default());
            }
            self.render();
        }
    }

    /// Join the call that's ringing.
    pub fn answer_call(&mut self) {
        let Some((key, channel, _)) = self.ringing.take() else {
            return;
        };
        if self.current != Some(key) {
            self.select_server(key);
        }
        self.select_channel(channel);
        self.join_call(channel);
        self.render();
    }

    /// The Calls settings page: fill the device lists.
    pub fn show_call_settings(&mut self) {
        let ui = self.ui();
        let state = ui.global::<crate::AppState>();
        // Linux and Android pick devices in the system's sound settings;
        // their device lists are full of plugins and duplicates.
        let choosable = cfg!(any(target_os = "windows", target_os = "macos"));
        state.set_can_choose_devices(choosable);
        if choosable {
            let (microphones, speakers) = campfire_voice::engine::devices();
            let items = |list: Vec<campfire_voice::engine::DeviceChoice>| {
                let items: Vec<crate::DeviceItem> = list
                    .into_iter()
                    .map(|d| crate::DeviceItem {
                        id: d.id.into(),
                        name: d.name.into(),
                    })
                    .collect();
                slint::ModelRc::new(slint::VecModel::from(items))
            };
            state.set_microphones(items(microphones));
            state.set_speakers(items(speakers));
        }
        state.set_microphone(self.prefs.microphone.clone().unwrap_or_default().into());
        state.set_speaker(self.prefs.speaker.clone().unwrap_or_default().into());
    }

    pub fn choose_device(&mut self, microphone: bool, id: &str) {
        let id = (!id.is_empty()).then(|| id.to_string());
        if microphone {
            self.prefs.microphone = id;
            // Listen to the new one if testing.
            if self.mic_test.is_some() {
                self.mic_test = Some(campfire_voice::engine::MicTest::start(
                    self.prefs.microphone.clone(),
                ));
            }
        } else {
            self.prefs.speaker = id;
        }
        self.save_prefs();
        self.show_call_settings();
        if self.call.is_some() {
            self.notice("The change takes effect from your next call.");
        }
    }

    pub fn toggle_mic_test(&mut self) {
        self.mic_test = match self.mic_test.take() {
            Some(_) => None,
            None => Some(campfire_voice::engine::MicTest::start(
                self.prefs.microphone.clone(),
            )),
        };
        self.show_mic_level();
    }

    /// Update the meter, and stop listening once the page is closed.
    pub fn show_mic_level(&mut self) {
        let ui = self.ui();
        let state = ui.global::<crate::AppState>();
        if self.mic_test.is_some()
            && (state.get_overlay() != "settings" || state.get_settings_page() != "calls")
        {
            self.mic_test = None;
        }
        state.set_mic_testing(self.mic_test.is_some());
        state.set_mic_level(self.mic_test.as_ref().map_or(0.0, |t| t.level()));
        state.set_mic_problem(
            self.mic_test
                .as_ref()
                .and_then(|t| t.problem())
                .unwrap_or_default()
                .into(),
        );
    }

    /// Leave the call, or stop joining one.
    pub fn leave_call(&mut self) {
        self.abandon_join(None);
        if let Some(call) = self.call.take() {
            call.leave();
        }
        self.render();
    }

    /// End any call on `key`'s server, or a join on its way there, such as
    /// when logging out: the microphone mustn't stay open, and the next
    /// login mustn't join again.
    pub fn end_call_on(&mut self, key: ServerKey) {
        if JOINING.get().is_some_and(|(_, k)| k == key) {
            self.abandon_join(None);
        }
        if self.call.as_ref().is_some_and(|call| call.key == key)
            && let Some(call) = self.call.take()
        {
            call.leave();
        }
        self.early_keys.retain(|(k, _, _)| *k != key);
    }

    /// Calls end with their connection; after a reconnect, join again, as
    /// muted or deafened as before and watching the same screen.
    pub fn rejoin_call(&mut self, key: ServerKey) {
        if !self.call.as_ref().is_some_and(|call| call.key == key) {
            return;
        }
        let Some(call) = self.call.take() else {
            return;
        };
        let (channel, carry) = (call.channel, call.carry());
        if call.sharing {
            self.notice(
                "Your screen share stopped while reconnecting. Share it again to carry on.",
            );
        }
        // No need to leave: the server let go of the call with the
        // connection, or takes this device out of it when it joins again.
        drop(call);
        self.join_with(key, channel, carry);
    }
}

/// Wait for the person to answer the system's question about the
/// microphone, if it's asking. Only Android asks while the app runs.
async fn microphone_permission() {
    crate::platform::ask_for_microphone();
    // At most a minute; joining without the microphone beats never joining.
    #[cfg(target_os = "android")]
    for _ in 0..600 {
        if crate::android::microphone_answered() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}
