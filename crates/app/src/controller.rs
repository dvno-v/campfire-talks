//! App state on the UI thread. UI callbacks and background results both land
//! here; every change ends by re-rendering the Slint models.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use campfire_client::Client;
use campfire_client::proto::{
    Attachment, ChannelId, ChannelKind, Event, Gif, MediaId, MediaKind, Message, MessageId,
    NotifyMode, ServerAddress, ServerChanges, Snapshot, UserId, validate,
};
use slint::{
    ComponentHandle, Image, Model, ModelRc, SharedString, Timer, TimerMode, VecModel, Weak,
};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::media::{self, Decoded};
use crate::store::{Prefs, SavedServer, Store};
use crate::worker::{self, Auth, Poster, ServerKey};
use crate::{
    AppState, AppWindow, ChannelItem, ChoiceItem, DraftImage, EmojiCell, EmojiRow, GifItem,
    ImageItem, InviteItem, MemberItem, MessageItem, SearchItem, ServerItem, SessionItem,
    SuggestionItem, platform, text,
};

/// Work handed to the UI thread by a background task.
pub type Job = Box<dyn FnOnce(&mut Controller) + Send>;

pub const PAGE: u16 = 50;
const NOTICE_TIME: Duration = Duration::from_secs(5);
const TYPING_SHOWN: Duration = Duration::from_secs(6);
/// How long to wait before asking again for history that failed to load.
const HISTORY_RETRY: Duration = Duration::from_secs(10);
pub const TYPING_EVERY: Duration = Duration::from_secs(3);
/// Media keys kept while joining a call, at most.
const EARLY_KEYS_MAX: usize = campfire_client::proto::VOICE_MAX_PARTICIPANTS * 2;
/// Decoded pictures kept in memory, in bytes, beyond those on screen.
const PICTURES_KEPT: usize = 256 * 1024 * 1024;

/// Which picture: the server, the image, and whether it's the preview.
pub type PictureKey = (ServerKey, MediaId, bool);

thread_local! {
    static CONTROLLER: RefCell<Option<Controller>> = const { RefCell::new(None) };
}

/// Run `f` with the controller, then redraw.
pub fn with(f: impl FnOnce(&mut Controller)) {
    CONTROLLER.with(|cell| {
        if let Some(controller) = cell.borrow_mut().as_mut() {
            f(controller);
            controller.render();
        }
    });
}

/// Run `f` with the controller without redrawing, for answers the UI needs
/// right away.
pub fn peek<T: Default>(f: impl FnOnce(&mut Controller) -> T) -> T {
    CONTROLLER.with(|cell| cell.borrow_mut().as_mut().map(f).unwrap_or_default())
}

pub struct Server {
    pub key: ServerKey,
    pub address: ServerAddress,
    /// `None` until the first login on a join attempt succeeds.
    pub saved: Option<SavedServer>,
    pub task: JoinHandle<()>,
    pub client: Option<Arc<Client>>,
    pub snapshot: Option<Snapshot>,
    /// Loaded messages per channel, oldest first.
    pub messages: HashMap<ChannelId, Vec<Message>>,
    /// Channels whose oldest message has been loaded.
    pub complete: HashSet<ChannelId>,
    /// Channels whose newest messages have been loaded.
    pub loaded: HashSet<ChannelId>,
    pub loading: HashSet<ChannelId>,
    /// When loading a channel's newest messages last failed.
    pub history_failed: HashMap<ChannelId, Instant>,
    pub channel: Option<ChannelId>,
    /// A word or two for the header, such as "Offline"; empty when ready.
    pub status: String,
    /// Why the server can't be used right now, when that needs explaining.
    pub problem: String,
    pub logged_out: bool,
    /// Logging back in with a password typed after being logged out.
    pub relogging: bool,
    pub typing: HashMap<ChannelId, Vec<(UserId, Instant)>>,
    /// Where the "new" line goes: the last message read when the channel was
    /// opened.
    pub marker: HashMap<ChannelId, MessageId>,
    /// Counts connections (and resyncs), so answers to requests made on an
    /// earlier one can be told apart.
    pub generation: u64,
}

impl Server {
    pub fn name(&self) -> String {
        if let Some(snapshot) = &self.snapshot {
            return snapshot.server.name.clone();
        }
        match &self.saved {
            Some(saved) if !saved.name.is_empty() => saved.name.clone(),
            _ => self.address.authority.clone(),
        }
    }

    pub fn me(&self) -> Option<UserId> {
        self.snapshot.as_ref().map(|s| s.me.id)
    }

    pub fn username(&self, id: Option<UserId>) -> String {
        let found = id.and_then(|id| {
            self.snapshot
                .as_ref()?
                .members
                .iter()
                .find(|member| member.id == id)
        });
        found.map_or_else(|| "Deleted account".into(), |m| m.username.clone())
    }

    pub fn ready(&self) -> bool {
        self.client.is_some() && self.status.is_empty() && !self.logged_out
    }

    pub fn state_mut(
        &mut self,
        channel: ChannelId,
    ) -> Option<&mut campfire_client::proto::ChannelState> {
        self.snapshot
            .as_mut()?
            .states
            .iter_mut()
            .find(|state| state.channel == channel)
    }

    pub fn notify_mode(&self, channel: ChannelId) -> NotifyMode {
        let Some(snapshot) = &self.snapshot else {
            return NotifyMode::All;
        };
        snapshot
            .states
            .iter()
            .find(|state| state.channel == channel)
            .and_then(|state| state.notify)
            .unwrap_or(snapshot.default_notify)
    }

    pub fn mentions_me(&self, body: &str) -> bool {
        let Some(snapshot) = &self.snapshot else {
            return false;
        };
        let me = snapshot.me.username.to_lowercase();
        validate::mentions(body)
            .iter()
            .any(|name| *name == me || name == "everyone")
    }
}

/// An action waiting for "are you sure?".
pub enum Confirm {
    DeleteMessage(ServerKey, MessageId),
    RemoveMember(ServerKey, UserId, bool),
    DeleteChannel(ServerKey, ChannelId),
    DeleteAccount(ServerKey),
    LeaveDirect(ServerKey, ChannelId),
    Forget(ServerKey),
    /// Saving server settings that delete older messages or images.
    SaveServer(ServerKey, ServerChanges),
    RemoveGif(ServerKey, i64),
}

pub enum DraftState {
    Uploading,
    Ready(Attachment),
    Failed,
}

/// An image added to the message being written.
pub struct DraftPicture {
    /// Tells this draft apart when its upload finishes.
    pub id: u64,
    /// The conversation it was added in; uploads belong to one server.
    pub key: ServerKey,
    pub channel: ChannelId,
    pub name: String,
    pub preview: Image,
    pub state: DraftState,
}

#[derive(Clone)]
pub enum MediaState {
    Loading,
    Still(Image),
    Animated(Rc<Vec<(Image, Duration)>>),
    Failed,
}

impl MediaState {
    /// Roughly how much memory the pixels take.
    pub fn bytes(&self) -> usize {
        let size = |image: &Image| {
            let size = image.size();
            size.width as usize * size.height as usize * 4
        };
        match self {
            MediaState::Still(image) => size(image),
            MediaState::Animated(frames) => frames.iter().map(|(image, _)| size(image)).sum(),
            MediaState::Loading | MediaState::Failed => 0,
        }
    }
}

/// A GIF playing in the open conversation.
pub struct Animation {
    pub model: Rc<VecModel<ImageItem>>,
    pub index: usize,
    pub frames: Rc<Vec<(Image, Duration)>>,
    pub frame: usize,
    pub next: Instant,
}

/// A rendered message row and the inputs it was made from.
pub struct Row {
    pub fingerprint: u64,
    pub item: MessageItem,
    pub images: Rc<VecModel<ImageItem>>,
}

pub struct Models {
    pub servers: Rc<VecModel<ServerItem>>,
    pub channels: Rc<VecModel<ChannelItem>>,
    pub directs: Rc<VecModel<ChannelItem>>,
    pub members: Rc<VecModel<MemberItem>>,
    pub removed: Rc<VecModel<MemberItem>>,
    pub messages: Rc<VecModel<MessageItem>>,
    pub suggestions: Rc<VecModel<SuggestionItem>>,
    pub emoji: Rc<VecModel<EmojiRow>>,
    pub quick: Rc<VecModel<EmojiCell>>,
    pub gifs: Rc<VecModel<GifItem>>,
    pub drafts: Rc<VecModel<DraftImage>>,
    pub sessions: Rc<VecModel<SessionItem>>,
    pub invites: Rc<VecModel<InviteItem>>,
    pub search: Rc<VecModel<SearchItem>>,
    pub choices: Rc<VecModel<ChoiceItem>>,
    pub voices: Rc<VecModel<ChannelItem>>,
    pub call: Rc<VecModel<crate::CallPerson>>,
    /// Who is in each channel's call, one model per channel that stays put,
    /// so the sidebar's rows aren't rebuilt as people speak.
    pub people: RefCell<HashMap<(ServerKey, ChannelId), People>>,
}

/// The people in one channel's call.
pub type People = Rc<VecModel<crate::CallPerson>>;

impl Models {
    fn new() -> Self {
        Self {
            servers: Rc::default(),
            channels: Rc::default(),
            directs: Rc::default(),
            members: Rc::default(),
            removed: Rc::default(),
            messages: Rc::default(),
            suggestions: Rc::default(),
            emoji: Rc::default(),
            quick: Rc::default(),
            gifs: Rc::default(),
            drafts: Rc::default(),
            sessions: Rc::default(),
            invites: Rc::default(),
            search: Rc::default(),
            choices: Rc::default(),
            voices: Rc::default(),
            call: Rc::default(),
            people: RefCell::default(),
        }
    }

    fn install(&self, state: &AppState<'_>) {
        state.set_servers(ModelRc::from(self.servers.clone()));
        state.set_channels(ModelRc::from(self.channels.clone()));
        state.set_directs(ModelRc::from(self.directs.clone()));
        state.set_members(ModelRc::from(self.members.clone()));
        state.set_removed_members(ModelRc::from(self.removed.clone()));
        state.set_messages(ModelRc::from(self.messages.clone()));
        state.set_suggestions(ModelRc::from(self.suggestions.clone()));
        state.set_emoji_rows(ModelRc::from(self.emoji.clone()));
        state.set_quick_reactions(ModelRc::from(self.quick.clone()));
        state.set_gifs(ModelRc::from(self.gifs.clone()));
        state.set_draft_images(ModelRc::from(self.drafts.clone()));
        state.set_sessions(ModelRc::from(self.sessions.clone()));
        state.set_invites(ModelRc::from(self.invites.clone()));
        state.set_search_results(ModelRc::from(self.search.clone()));
        state.set_people_choices(ModelRc::from(self.choices.clone()));
        state.set_voice_channels(ModelRc::from(self.voices.clone()));
        state.set_channel_call(ModelRc::from(self.call.clone()));
    }
}

pub struct Controller {
    pub ui: Weak<AppWindow>,
    pub runtime: Handle,
    pub post: Poster,
    pub store: Store,
    pub prefs: Prefs,
    pub servers: Vec<Server>,
    pub current: Option<ServerKey>,
    pub joining: Option<ServerKey>,
    pub next_key: ServerKey,
    pub models: Models,
    pub notice_timer: Timer,
    pub tick_timer: Timer,
    pub animation_timer: Timer,
    pub call_timer: Timer,
    /// Shows a watched screen's new pictures as they come, up to 60 a
    /// second.
    pub screen_timer: Timer,
    // Writing.
    pub replying: Option<MessageId>,
    pub editing: Option<MessageId>,
    pub drafts: Vec<DraftPicture>,
    pub next_draft: u64,
    pub draft_texts: HashMap<(ServerKey, ChannelId), String>,
    pub last_typing: Option<Instant>,
    // Pictures.
    pub media: media::Cache<PictureKey, MediaState>,
    pub rows: HashMap<MessageId, Row>,
    pub shown: Vec<(MessageId, u64)>,
    pub rows_for: Option<(ServerKey, ChannelId)>,
    pub animations: Vec<Animation>,
    pub revealed: HashSet<MessageId>,
    // Dialogs.
    pub confirm: Option<Confirm>,
    /// The dialog a confirmation was asked from, to go back to when it's
    /// cancelled.
    pub confirm_from: SharedString,
    pub choices: Vec<UserId>,
    pub gifs: Vec<Gif>,
    pub gif_search: u64,
    pub pending_gif: Option<MediaId>,
    pub profile: Option<UserId>,
    pub channel_editor: Option<ChannelId>,
    pub viewing: Option<(ServerKey, Attachment)>,
    pub search_seq: u64,
    // Calls.
    pub call: Option<crate::call::Call>,
    pub joining_call: Option<ChannelId>,
    /// Media keys that arrived while joining, before the call started.
    pub early_keys: Vec<(ServerKey, u16, Vec<u8>)>,
    /// What a muted screen's sound comes back to.
    pub share_volume_before_mute: f32,
    /// Someone started a call in a direct conversation: (server, channel,
    /// caller).
    pub ringing: Option<(ServerKey, ChannelId, UserId)>,
    pub ring_timer: Timer,
    /// Whether the system has been told a call is going on (on Android, so
    /// the call keeps going in the background).
    pub call_service: bool,
    /// When telling the system last failed, to try again now and then.
    pub call_service_failed: Option<Instant>,
    /// Listening to the microphone on the Calls settings page.
    pub mic_test: Option<campfire_voice::engine::MicTest>,
}

pub fn install(ui: &AppWindow, runtime: Handle, store: Store) {
    let post: Poster = Arc::new(|job: Job| {
        let _ = slint::invoke_from_event_loop(move || with(job));
    });
    let prefs = store.load_prefs();
    let mut controller = Controller {
        ui: ui.as_weak(),
        runtime,
        post,
        store,
        prefs,
        servers: Vec::new(),
        current: None,
        joining: None,
        next_key: 1,
        models: Models::new(),
        notice_timer: Timer::default(),
        tick_timer: Timer::default(),
        animation_timer: Timer::default(),
        call_timer: Timer::default(),
        screen_timer: Timer::default(),
        replying: None,
        editing: None,
        drafts: Vec::new(),
        next_draft: 1,
        draft_texts: HashMap::new(),
        last_typing: None,
        media: media::Cache::new(PICTURES_KEPT),
        rows: HashMap::new(),
        shown: Vec::new(),
        rows_for: None,
        animations: Vec::new(),
        revealed: HashSet::new(),
        confirm: None,
        confirm_from: SharedString::new(),
        choices: Vec::new(),
        gifs: Vec::new(),
        gif_search: 0,
        pending_gif: None,
        profile: None,
        channel_editor: None,
        viewing: None,
        search_seq: 0,
        call: None,
        joining_call: None,
        early_keys: Vec::new(),
        share_volume_before_mute: 0.0,
        ringing: None,
        ring_timer: Timer::default(),
        call_service: false,
        call_service_failed: None,
        mic_test: None,
    };
    let state = ui.global::<AppState>();
    controller.models.install(&state);
    state.set_app_version(env!("CARGO_PKG_VERSION").into());
    state.set_data_folder(
        format!(
            "This app keeps your list of servers in {}{}",
            controller.store.dir().display(),
            if controller.store.uses_vault() {
                ", and your logins in this computer's password store."
            } else {
                ", including your logins."
            }
        )
        .into(),
    );
    state.set_skin_tone(controller.prefs.skin_tone);
    ui.global::<crate::Emoji>()
        .set_family(platform::emoji_family().into());

    for saved in controller.store.load() {
        if let Some(address) = saved.address() {
            let auth = (!saved.token.is_empty()).then(|| Auth::Resume(saved.token.clone()));
            let key = controller.add_server(address, Some(saved), auth);
            controller.current.get_or_insert(key);
        }
    }
    state.set_screen(
        if controller.servers.is_empty() {
            "join"
        } else {
            "chat"
        }
        .into(),
    );
    controller
        .tick_timer
        .start(TimerMode::Repeated, Duration::from_secs(1), || {
            with(Controller::tick);
        });
    // Speaking indicators move while in a call.
    controller
        .call_timer
        .start(TimerMode::Repeated, Duration::from_millis(100), || {
            CONTROLLER.with(|cell| {
                let mut cell = cell.borrow_mut();
                let Some(controller) = cell.as_mut() else {
                    return;
                };
                if controller.mic_test.is_some() {
                    controller.show_mic_level();
                }
                if controller.call.is_some() {
                    controller.show_screen();
                    controller.render_calls();
                }
            });
        });
    controller
        .screen_timer
        .start(TimerMode::Repeated, Duration::from_millis(15), || {
            CONTROLLER.with(|cell| {
                if let Some(controller) = cell.borrow_mut().as_mut()
                    && controller
                        .call
                        .as_ref()
                        .is_some_and(|c| c.watched.is_some())
                {
                    controller.show_screen();
                }
            });
        });
    controller
        .animation_timer
        .start(TimerMode::Repeated, Duration::from_millis(20), || {
            CONTROLLER.with(|cell| {
                if let Some(controller) = cell.borrow_mut().as_mut() {
                    controller.animate();
                }
            });
        });
    controller.render();
    CONTROLLER.with(|cell| *cell.borrow_mut() = Some(controller));
    crate::actions::wire(ui);
}

impl Controller {
    pub fn ui(&self) -> AppWindow {
        self.ui
            .upgrade()
            .expect("the controller only runs while the window exists")
    }

    pub fn server(&self, key: ServerKey) -> Option<&Server> {
        self.servers.iter().find(|server| server.key == key)
    }

    pub fn server_mut(&mut self, key: ServerKey) -> Option<&mut Server> {
        self.servers.iter_mut().find(|server| server.key == key)
    }

    pub fn current(&self) -> Option<&Server> {
        self.server(self.current?)
    }

    pub fn current_mut(&mut self) -> Option<&mut Server> {
        let key = self.current?;
        self.server_mut(key)
    }

    /// Every server connection there is now.
    pub fn clients(&self) -> Vec<Arc<Client>> {
        self.servers
            .iter()
            .filter_map(|server| server.client.clone())
            .collect()
    }

    /// Run `work` in the background and apply its result on the UI thread.
    pub fn spawn<F, A>(&self, work: F)
    where
        F: Future<Output = A> + Send + 'static,
        A: FnOnce(&mut Controller) + Send + 'static,
    {
        let post = self.post.clone();
        self.runtime.spawn(async move {
            let apply = work.await;
            post(Box::new(apply));
        });
    }

    pub fn add_server(
        &mut self,
        address: ServerAddress,
        saved: Option<SavedServer>,
        auth: Option<Auth>,
    ) -> ServerKey {
        let key = self.next_key;
        self.next_key += 1;
        let logged_out = auth.is_none();
        let task = match auth {
            Some(auth) => {
                self.runtime
                    .spawn(worker::run(key, address.clone(), auth, self.post.clone()))
            }
            None => self.runtime.spawn(async {}),
        };
        self.servers.push(Server {
            key,
            address,
            saved,
            task,
            client: None,
            snapshot: None,
            messages: HashMap::new(),
            complete: HashSet::new(),
            loaded: HashSet::new(),
            loading: HashSet::new(),
            history_failed: HashMap::new(),
            channel: None,
            status: if logged_out {
                "Logged out".into()
            } else {
                "Connecting…".into()
            },
            problem: String::new(),
            logged_out,
            relogging: false,
            typing: HashMap::new(),
            marker: HashMap::new(),
            generation: 0,
        });
        key
    }

    /// Save the list of servers. The system's password store may stop to
    /// ask for unlocking, so this happens off the UI thread.
    pub fn persist(&self) {
        let saved: Vec<SavedServer> = self
            .servers
            .iter()
            .filter_map(|s| s.saved.clone())
            .collect();
        let post = self.post.clone();
        self.store.save_later(saved, move |error| {
            post(Box::new(move |c: &mut Controller| {
                c.notice(format!("Couldn't save your servers: {error}"));
            }));
        });
    }

    pub fn save_prefs(&self) {
        let _ = self.store.save_prefs(&self.prefs);
    }

    pub fn notice(&self, text: impl Into<String>) {
        let ui = self.ui();
        ui.global::<AppState>().set_notice(text.into().into());
        let weak = self.ui.clone();
        self.notice_timer
            .start(TimerMode::SingleShot, NOTICE_TIME, move || {
                if let Some(ui) = weak.upgrade() {
                    ui.global::<AppState>().set_notice(SharedString::new());
                }
            });
    }

    // ----- From the connection worker -----

    /// Show how the connection is doing; `problem`, if given, replaces the
    /// longer explanation.
    pub fn set_status(&mut self, key: ServerKey, text: String, problem: Option<String>) {
        if let Some(server) = self.server_mut(key) {
            server.status = text;
            if let Some(problem) = problem {
                server.problem = problem;
            }
        }
    }

    pub fn authed(&mut self, key: ServerKey, session: campfire_client::Session) {
        let Some(server) = self.server_mut(key) else {
            return;
        };
        match &mut server.saved {
            Some(saved) => saved.token = session.token,
            None => {
                server.saved = Some(SavedServer::new(
                    &server.address,
                    session.user.username,
                    session.token,
                ));
            }
        }
        server.logged_out = false;
        server.relogging = false;
        if self.joining == Some(key) {
            self.joining = None;
            self.current = Some(key);
            let ui = self.ui();
            let state = ui.global::<AppState>();
            state.set_join_busy(false);
            state.set_join_link(SharedString::new());
            state.set_join_password(SharedString::new());
            state.set_screen("chat".into());
            state.set_pane("chat".into());
        }
        self.persist();
    }

    pub fn auth_failed(&mut self, key: ServerKey, message: String) {
        if self.joining == Some(key) {
            self.joining = None;
            self.servers.retain(|server| server.key != key);
            let ui = self.ui();
            let state = ui.global::<AppState>();
            state.set_join_busy(false);
            state.set_join_error(message.into());
        } else {
            if let Some(server) = self.server_mut(key) {
                server.logged_out = true;
                server.relogging = false;
                server.status = "Logged out".into();
                server.problem.clear();
            }
            self.notice(message);
        }
    }

    pub fn session_ended(&mut self, key: ServerKey, reason: String) {
        self.end_call_on(key);
        if let Some(server) = self.server_mut(key) {
            server.logged_out = true;
            server.relogging = false;
            server.client = None;
            server.status = "Logged out".into();
            server.problem.clear();
            if let Some(saved) = &mut server.saved {
                saved.token.clear();
            }
        }
        self.persist();
        self.notice(reason);
    }

    pub fn ready(&mut self, key: ServerKey, client: Arc<Client>, snapshot: Snapshot) {
        let is_current = self.current == Some(key);
        let Some(server) = self.server_mut(key) else {
            return;
        };
        server.client = Some(client);
        server.status.clear();
        server.problem.clear();
        server.logged_out = false;
        server.relogging = false;
        let renamed = match &mut server.saved {
            Some(saved) if saved.name != snapshot.server.name => {
                saved.name = snapshot.server.name.clone();
                true
            }
            _ => false,
        };
        // Anything could have happened while disconnected: start over.
        server.generation += 1;
        server.messages.clear();
        server.complete.clear();
        server.loaded.clear();
        server.loading.clear();
        server.history_failed.clear();
        server.typing.clear();
        let visible = |id: ChannelId| snapshot.channels.iter().any(|c| c.id == id);
        if !server.channel.is_some_and(visible) {
            server.channel = snapshot
                .channels
                .iter()
                .find(|c| c.kind == ChannelKind::Text)
                .map(|c| c.id);
        }
        let channel = server.channel;
        server.snapshot = Some(snapshot);
        if renamed {
            self.persist();
        }
        if is_current {
            self.rows.clear();
        }
        // Pictures that failed or were loading over the old connection get
        // another try.
        self.media.retain(|(server, ..), state| {
            *server != key || !matches!(state, MediaState::Failed | MediaState::Loading)
        });
        if let Some(channel) = channel {
            self.open_marker(key, channel);
            self.request_history(key, channel, None);
        }
        // A call ends with the connection it was on; join it again.
        self.rejoin_call(key);
        if let Ok(what) = std::env::var("CAMPFIRE_APP_PREVIEW") {
            // Wait for the history to arrive before opening the view.
            Timer::single_shot(Duration::from_millis(800), move || {
                with(|c| crate::actions::preview(c, &what));
            });
            // Keys to press once it's open, for trying the keyboard.
            if let Ok(keys) = std::env::var("CAMPFIRE_APP_PREVIEW_KEYS") {
                Timer::single_shot(Duration::from_millis(1600), move || {
                    // Outside the controller, as the keys may call back into it.
                    if let Some(ui) = peek(|c| Some(c.ui())) {
                        crate::actions::press_keys(&ui, &keys);
                    }
                });
            }
        }
    }

    /// Remember where the reader left off, for the "new" line.
    pub fn open_marker(&mut self, key: ServerKey, channel: ChannelId) {
        let Some(server) = self.server_mut(key) else {
            return;
        };
        let state = server
            .snapshot
            .as_ref()
            .and_then(|s| s.states.iter().find(|state| state.channel == channel));
        match state {
            Some(state) if state.unread > 0 => {
                let last_read = state.last_read;
                server.marker.insert(channel, last_read);
            }
            _ => {
                server.marker.remove(&channel);
            }
        }
    }

    pub fn request_history(
        &mut self,
        key: ServerKey,
        channel: ChannelId,
        before: Option<MessageId>,
    ) {
        let Some(server) = self.server_mut(key) else {
            return;
        };
        let Some(client) = server.client.clone() else {
            return;
        };
        // Voice channels have a call, not messages.
        let voice = server.snapshot.as_ref().is_some_and(|s| {
            s.channels
                .iter()
                .any(|c| c.id == channel && c.kind == ChannelKind::Voice)
        });
        if voice || !server.loading.insert(channel) {
            return;
        }
        // Create the entry now so live messages arriving meanwhile are kept.
        server.messages.entry(channel).or_default();
        let generation = server.generation;
        self.spawn(async move {
            let result = client.history(channel, before, PAGE).await;
            move |c: &mut Controller| {
                // Asked over an earlier connection: everything has been
                // fetched again since, and this page could leave a gap.
                if c.server(key).is_none_or(|s| s.generation != generation) {
                    return;
                }
                match result {
                    Ok(page) => c.history(key, channel, before.is_none(), page),
                    Err(error) => c.history_failed(key, channel, before.is_none(), &error),
                }
            }
        });
    }

    fn history_failed(
        &mut self,
        key: ServerKey,
        channel: ChannelId,
        newest: bool,
        error: &campfire_client::ClientError,
    ) {
        let Some(server) = self.server_mut(key) else {
            return;
        };
        server.loading.remove(&channel);
        let again = newest && server.history_failed.contains_key(&channel);
        if newest && !server.loaded.contains(&channel) {
            // Not loaded after all: forget the entry so it's asked for again,
            // rather than look like an empty channel.
            server.messages.remove(&channel);
            server.history_failed.insert(channel, Instant::now());
        }
        if !again {
            self.notice(format!(
                "Couldn't load messages: {}",
                worker::describe(error)
            ));
        }
    }

    /// Merge a page of history: older pages go in front, and live messages
    /// that arrived while the page was loading are kept.
    fn history(
        &mut self,
        key: ServerKey,
        channel: ChannelId,
        newest: bool,
        mut page: Vec<Message>,
    ) {
        let Some(server) = self.server_mut(key) else {
            return;
        };
        server.loading.remove(&channel);
        if newest {
            server.loaded.insert(channel);
            server.history_failed.remove(&channel);
        }
        // The server may send fewer messages than asked to keep a page
        // small, so only an empty page means there are none older.
        if page.is_empty() {
            server.complete.insert(channel);
        }
        let list = server.messages.entry(channel).or_default();
        page.append(list);
        page.sort_by_key(|message| message.id);
        page.dedup_by_key(|message| message.id);
        *list = page;
    }

    /// Whether the person is looking at the app right now: a conversation
    /// in a minimized or unfocused window isn't being read.
    pub fn window_active(&self) -> bool {
        platform::window_active(self.ui().window())
    }

    pub fn event(&mut self, key: ServerKey, event: Event) {
        let viewing = self.current == Some(key);
        let looking = viewing && self.window_active();
        let Some(server) = self.server_mut(key) else {
            return;
        };
        let me = server.me();
        match event {
            Event::MessageCreated(message) => {
                let channel = message.channel;
                let mine = message.author == me;
                let mentioned = server.mentions_me(&message.body);
                let direct = server
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.channels.iter().find(|c| c.id == channel))
                    .is_some_and(|c| c.kind == ChannelKind::Direct);
                if let Some(typing) = server.typing.get_mut(&channel) {
                    typing.retain(|(user, _)| Some(*user) != message.author);
                }
                let open_here = looking && server.channel == Some(channel);
                // Events from between logging in and the snapshot arrive
                // after it, though the snapshot already counted them.
                let mut fresh = true;
                if let Some(state) = server.state_mut(channel) {
                    fresh = message.id > state.last_message;
                    state.last_message = state.last_message.max(message.id);
                    if mine {
                        state.last_read = state.last_read.max(message.id);
                        state.unread = 0;
                        state.mentions = 0;
                    } else if fresh {
                        state.unread += 1;
                        if mentioned {
                            state.mentions += 1;
                        }
                    }
                }
                if !mine && !open_here && fresh {
                    let wanted = match server.notify_mode(channel) {
                        NotifyMode::All => true,
                        NotifyMode::Mentions => mentioned || direct,
                        NotifyMode::Nothing => false,
                    };
                    if wanted {
                        let place = server
                            .snapshot
                            .as_ref()
                            .and_then(|s| s.channels.iter().find(|c| c.id == channel))
                            .map(|c| {
                                if c.kind == ChannelKind::Direct {
                                    server.name()
                                } else {
                                    format!("#{} · {}", c.name, server.name())
                                }
                            })
                            .unwrap_or_default();
                        let body = if message.body.is_empty() {
                            "sent an image".to_string()
                        } else {
                            text::excerpt(&text::plain(&message.body), 140)
                        };
                        platform::notify(
                            &format!("{} ({place})", server.username(message.author)),
                            &body,
                        );
                    }
                }
                if let Some(list) = server.messages.get_mut(&channel)
                    && !list.iter().any(|m| m.id == message.id)
                {
                    let at = list.partition_point(|m| m.id < message.id);
                    list.insert(at, message);
                }
                if mine {
                    server.marker.remove(&channel);
                }
            }
            Event::MessageEdited(message) => {
                if let Some(list) = server.messages.get_mut(&message.channel)
                    && let Some(existing) = list.iter_mut().find(|m| m.id == message.id)
                {
                    *existing = message;
                }
            }
            Event::MessageDeleted { channel, message } => {
                if let Some(list) = server.messages.get_mut(&channel) {
                    list.retain(|m| m.id != message);
                    for other in list.iter_mut() {
                        if other
                            .reply
                            .as_ref()
                            .is_some_and(|reply| reply.id == message)
                        {
                            other.reply = None;
                        }
                    }
                }
                if self.replying == Some(message) {
                    self.replying = None;
                }
            }
            Event::ReactionChanged {
                channel,
                message,
                emoji,
                user,
                added,
            } => {
                if let Some(list) = server.messages.get_mut(&channel)
                    && let Some(target) = list.iter_mut().find(|m| m.id == message)
                {
                    apply_reaction(target, &emoji, user, added);
                }
            }
            Event::Typing { channel, user } => {
                if Some(user) != me {
                    let typing = server.typing.entry(channel).or_default();
                    typing.retain(|(who, _)| *who != user);
                    typing.push((user, Instant::now()));
                }
            }
            Event::ChannelUpdated(channel) => {
                if let Some(snapshot) = &mut server.snapshot {
                    if !snapshot.states.iter().any(|s| s.channel == channel.id) {
                        snapshot.states.push(campfire_client::proto::ChannelState {
                            channel: channel.id,
                            last_message: 0,
                            last_read: 0,
                            unread: 0,
                            mentions: 0,
                            notify: None,
                        });
                    }
                    match snapshot.channels.iter_mut().find(|c| c.id == channel.id) {
                        Some(existing) => *existing = channel,
                        None => snapshot.channels.push(channel),
                    }
                }
            }
            Event::ChannelDeleted(channel) => {
                if let Some(snapshot) = &mut server.snapshot {
                    snapshot.channels.retain(|c| c.id != channel);
                    snapshot.states.retain(|s| s.channel != channel);
                    if server.channel == Some(channel) {
                        server.channel = snapshot
                            .channels
                            .iter()
                            .find(|c| c.kind == ChannelKind::Text)
                            .map(|c| c.id);
                    }
                }
                server.messages.remove(&channel);
                if let Some(next) = server.channel
                    && !server.messages.contains_key(&next)
                {
                    self.request_history(key, next, None);
                }
            }
            Event::MemberJoined(user) | Event::MemberUpdated(user) => {
                if let Some(snapshot) = &mut server.snapshot {
                    if snapshot.me.id == user.id {
                        snapshot.me = user.clone();
                    }
                    match snapshot.members.iter_mut().find(|m| m.id == user.id) {
                        Some(existing) => *existing = user,
                        None => snapshot.members.push(user),
                    }
                }
            }
            Event::MemberDeleted(user) => {
                if let Some(snapshot) = &mut server.snapshot {
                    snapshot.members.retain(|m| m.id != user);
                    snapshot.online.retain(|id| *id != user);
                }
                for list in server.messages.values_mut() {
                    list.retain(|m| m.author != Some(user));
                }
            }
            Event::PresenceChanged { user, online } => {
                if let Some(snapshot) = &mut server.snapshot {
                    snapshot.online.retain(|id| *id != user);
                    if online {
                        snapshot.online.push(user);
                    }
                }
            }
            Event::ReadMarker { channel, last_read } => {
                if let Some(state) = server.state_mut(channel)
                    && last_read > state.last_read
                {
                    state.last_read = last_read;
                    if last_read >= state.last_message {
                        state.unread = 0;
                        state.mentions = 0;
                    }
                }
            }
            Event::NotifyChanged { channel, mode } => {
                if let Some(snapshot) = &mut server.snapshot {
                    match channel {
                        None => {
                            if let Some(mode) = mode {
                                snapshot.default_notify = mode;
                            }
                        }
                        Some(channel) => {
                            if let Some(state) =
                                snapshot.states.iter_mut().find(|s| s.channel == channel)
                            {
                                state.notify = mode;
                            }
                        }
                    }
                }
            }
            Event::ServerUpdated(info) => {
                if let Some(snapshot) = &mut server.snapshot {
                    snapshot.server = info;
                }
            }
            Event::GifAdded(gif) => {
                if viewing && !self.gifs.iter().any(|g| g.id == gif.id) {
                    self.gifs.insert(0, gif);
                    self.load_gif_thumbnails();
                }
            }
            Event::GifRemoved(id) => {
                self.gifs.retain(|gif| gif.id != id);
            }
            Event::CallChanged {
                channel,
                participants,
            } => {
                // A call starting in a direct conversation rings the others.
                let started = server.snapshot.as_ref().is_some_and(|s| {
                    !s.calls.iter().any(|(id, _)| *id == channel)
                        && s.channels
                            .iter()
                            .any(|c| c.id == channel && c.kind == ChannelKind::Direct)
                }) && server.notify_mode(channel) != NotifyMode::Nothing;
                let includes_me = participants.iter().any(|p| Some(p.user) == me);
                let ended = participants.is_empty();
                let caller = participants
                    .first()
                    .map(|p| (p.user, server.username(Some(p.user)), server.name()));
                // The server announces a join before answering it, so a list
                // from before this device joined can still be on its way
                // after the answer: it says nothing about this call.
                let mine = self
                    .call
                    .as_ref()
                    .filter(|call| call.key == key && call.channel == channel);
                let stale = mine.is_some_and(|call| {
                    !call.includes_me(&participants) && !call.dropped_by(&participants)
                });
                if !stale
                    && let Some(server) = self.server_mut(key)
                    && let Some(snapshot) = &mut server.snapshot
                {
                    snapshot.calls.retain(|(id, _)| *id != channel);
                    if !participants.is_empty() {
                        snapshot.calls.push((channel, participants.clone()));
                    }
                }
                if let Some(call) = self
                    .call
                    .as_mut()
                    .filter(|call| call.key == key && call.channel == channel)
                    && !stale
                    && !call.changed(participants.clone())
                {
                    // Dropped from the call, such as when the channel went.
                    self.call = None;
                }
                let this = |ringing: &Option<(ServerKey, ChannelId, UserId)>| {
                    ringing.is_some_and(|(k, c, _)| k == key && c == channel)
                };
                if ended || includes_me {
                    if this(&self.ringing) {
                        self.ringing = None;
                    }
                } else if started
                    && !includes_me
                    && self.joining_call != Some(channel)
                    && let Some((user, name, place)) = caller
                {
                    self.ringing = Some((key, channel, user));
                    platform::notify(
                        &format!("{name} is calling"),
                        &format!("Join the call in Campfire ({place})"),
                    );
                    // Stop ringing after a minute.
                    self.ring_timer.start(
                        TimerMode::SingleShot,
                        Duration::from_secs(60),
                        move || {
                            with(|c| {
                                if c.ringing
                                    .is_some_and(|(k, ch, _)| k == key && ch == channel)
                                {
                                    c.ringing = None;
                                    c.render();
                                }
                            })
                        },
                    );
                }
            }
            Event::ScreenWatchers { count } => {
                if let Some(call) = self.call.as_mut().filter(|call| call.key == key) {
                    call.set_watchers(count);
                }
            }
            Event::KeyShared { from_slot, sealed } => {
                if let Some(call) = self.call.as_mut().filter(|call| call.key == key) {
                    call.key_shared(from_slot, &sealed);
                } else if self.joining_call.is_some() && self.early_keys.len() < EARLY_KEYS_MAX {
                    // Members hand over their keys as soon as they see this
                    // device arrive, which can be before the server's answer
                    // to joining: keep them for the call.
                    self.early_keys.push((key, from_slot, sealed));
                }
            }
            Event::Resync => {
                let Some(client) = server.client.clone() else {
                    return;
                };
                self.spawn(async move {
                    let result = client.snapshot().await;
                    move |c: &mut Controller| match result {
                        Ok(snapshot) => c.ready(key, client, snapshot),
                        Err(error) => c.notice(worker::describe(&error)),
                    }
                });
            }
        }
    }

    /// Once a second: forget stale typing notices, and ask again for the
    /// open channel's messages if that failed a while ago.
    fn tick(&mut self) {
        let now = Instant::now();
        for server in &mut self.servers {
            for typing in server.typing.values_mut() {
                typing.retain(|(_, at)| now.duration_since(*at) < TYPING_SHOWN);
            }
        }
        let retry = self.current().and_then(|server| {
            let channel = server.channel?;
            let failed = *server.history_failed.get(&channel)?;
            (server.ready()
                && !server.messages.contains_key(&channel)
                && now.duration_since(failed) >= HISTORY_RETRY)
                .then_some((server.key, channel))
        });
        if let Some((key, channel)) = retry {
            self.request_history(key, channel, None);
        }
    }

    /// Advance playing GIFs.
    fn animate(&mut self) {
        let now = Instant::now();
        for animation in &mut self.animations {
            if now < animation.next {
                continue;
            }
            animation.frame = (animation.frame + 1) % animation.frames.len();
            let (image, delay) = &animation.frames[animation.frame];
            animation.next = now + *delay;
            if let Some(mut item) = animation.model.row_data(animation.index) {
                item.image = image.clone();
                animation.model.set_row_data(animation.index, item);
            }
        }
    }

    // ----- Pictures -----

    /// The picture for an attachment, fetching it the first time it's asked
    /// for. Animated GIFs fetch the full file; still images their preview.
    pub fn picture(&mut self, key: ServerKey, attachment: &Attachment) -> MediaState {
        let thumbnail = attachment.kind != MediaKind::Animation;
        let cache = (key, attachment.id, thumbnail);
        if let Some(state) = self.media.get(&cache) {
            return state.clone();
        }
        let Some((client, generation)) = self
            .server(key)
            .and_then(|s| Some((s.client.clone()?, s.generation)))
        else {
            return MediaState::Loading;
        };
        self.media.insert(cache, MediaState::Loading, 0);
        let id = attachment.id;
        self.spawn(async move {
            let decoded = match client.download(id, thumbnail).await {
                Ok(bytes) => media::in_background(move || {
                    if thumbnail {
                        media::decode_still(&bytes, None).map(Decoded::Still)
                    } else {
                        media::decode_animation(&bytes)
                    }
                })
                .await
                .flatten(),
                Err(_) => None,
            };
            move |c: &mut Controller| {
                let state = match decoded {
                    Some(Decoded::Still(pixels)) => MediaState::Still(Image::from_rgba8(pixels)),
                    Some(Decoded::Animated(frames)) => MediaState::Animated(Rc::new(
                        frames
                            .into_iter()
                            .map(|(pixels, delay)| (Image::from_rgba8(pixels), delay))
                            .collect(),
                    )),
                    None => MediaState::Failed,
                };
                c.store_picture(cache, generation, state);
            }
        });
        MediaState::Loading
    }

    /// Keep a downloaded picture. A failure on an older connection says
    /// nothing about the current one, which may be fetching it again.
    fn store_picture(&mut self, cache: PictureKey, generation: u64, state: MediaState) {
        let current = self
            .server(cache.0)
            .is_some_and(|server| server.generation == generation);
        if matches!(state, MediaState::Failed) && !current {
            return;
        }
        let bytes = state.bytes();
        self.media.insert(cache, state, bytes);
    }

    pub fn load_gif_thumbnails(&mut self) {
        let Some(key) = self.current else { return };
        let Some((client, generation)) = self
            .server(key)
            .and_then(|s| Some((s.client.clone()?, s.generation)))
        else {
            return;
        };
        let wanted: Vec<Attachment> = self.gifs.iter().map(|gif| gif.media.clone()).collect();
        for attachment in wanted {
            let cache = (key, attachment.id, true);
            if self.media.contains_key(&cache) {
                continue;
            }
            self.media.insert(cache, MediaState::Loading, 0);
            let client = client.clone();
            self.spawn(async move {
                let pixels = match client.download(attachment.id, true).await {
                    Ok(bytes) => {
                        media::in_background(move || media::decode_still(&bytes, Some(240)))
                            .await
                            .flatten()
                    }
                    Err(_) => None,
                };
                move |c: &mut Controller| {
                    let state = pixels.map_or(MediaState::Failed, |pixels| {
                        MediaState::Still(Image::from_rgba8(pixels))
                    });
                    c.store_picture(cache, generation, state);
                }
            });
        }
    }
}

pub fn apply_reaction(message: &mut Message, emoji: &str, user: UserId, added: bool) {
    let position = message.reactions.iter().position(|r| r.emoji == emoji);
    match (position, added) {
        (Some(at), true) => {
            if !message.reactions[at].users.contains(&user) {
                message.reactions[at].users.push(user);
            }
        }
        (None, true) => message.reactions.push(campfire_client::proto::Reaction {
            emoji: emoji.to_owned(),
            users: vec![user],
        }),
        (Some(at), false) => {
            message.reactions[at].users.retain(|u| *u != user);
            if message.reactions[at].users.is_empty() {
                message.reactions.remove(at);
            }
        }
        (None, false) => {}
    }
}
