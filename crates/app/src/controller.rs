//! App state on the UI thread. UI callbacks and worker updates both land here;
//! every change ends by re-rendering the affected Slint models.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use campfire_client::Client;
use campfire_client::proto::{
    ChannelId, Event, InviteLink, MESSAGE_MAX_CHARS, Message, MessageId, PASSWORD_MIN, Role,
    ServerAddress, Snapshot, UserId,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel, Weak};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::store::{SavedServer, Store};
use crate::worker::{self, Auth, Poster, ServerKey, Update, describe};
use crate::{AppWindow, ChannelItem, MemberItem, MessageItem, ServerItem};

const PAGE: u16 = 50;
/// Messages by the same author within this many seconds share one header.
const GROUP_SECONDS: i64 = 5 * 60;
const INVITE_USES: u32 = 10;
const INVITE_LIFETIME: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const NOTICE_TIME: Duration = Duration::from_secs(5);

thread_local! {
    static CONTROLLER: RefCell<Option<Controller>> = const { RefCell::new(None) };
}

fn with(f: impl FnOnce(&mut Controller)) {
    CONTROLLER.with(|cell| {
        if let Some(controller) = cell.borrow_mut().as_mut() {
            f(controller);
        }
    });
}

struct Server {
    key: ServerKey,
    address: ServerAddress,
    /// `None` until the first login on a join attempt succeeds.
    saved: Option<SavedServer>,
    task: JoinHandle<()>,
    client: Option<Arc<Client>>,
    snapshot: Option<Snapshot>,
    /// Loaded messages per channel, oldest first.
    messages: HashMap<ChannelId, Vec<Message>>,
    /// Channels whose oldest message has been loaded.
    complete: HashSet<ChannelId>,
    loading: HashSet<ChannelId>,
    channel: Option<ChannelId>,
    status: String,
    logged_out: bool,
}

impl Server {
    fn name(&self) -> String {
        if let Some(snapshot) = &self.snapshot {
            return snapshot.server.name.clone();
        }
        match &self.saved {
            Some(saved) if !saved.name.is_empty() => saved.name.clone(),
            _ => self.address.authority.clone(),
        }
    }

    fn author(&self, id: Option<UserId>) -> String {
        let found = id.and_then(|id| {
            self.snapshot
                .as_ref()?
                .members
                .iter()
                .find(|member| member.id == id)
        });
        found.map_or_else(
            || "deleted account".into(),
            |member| member.username.clone(),
        )
    }

    fn ready(&self) -> bool {
        self.client.is_some() && self.status.is_empty() && !self.logged_out
    }
}

pub struct Controller {
    ui: Weak<AppWindow>,
    runtime: Handle,
    post: Poster,
    store: Store,
    servers: Vec<Server>,
    current: Option<ServerKey>,
    joining: Option<ServerKey>,
    next_key: ServerKey,
    notice_timer: Timer,
    server_model: Rc<VecModel<ServerItem>>,
    channel_model: Rc<VecModel<ChannelItem>>,
    message_model: Rc<VecModel<MessageItem>>,
    member_model: Rc<VecModel<MemberItem>>,
}

pub fn install(ui: &AppWindow, runtime: Handle, store: Store) {
    let post: Poster = Arc::new(|update| {
        let _ = slint::invoke_from_event_loop(move || with(|controller| controller.apply(update)));
    });
    let mut controller = Controller {
        ui: ui.as_weak(),
        runtime,
        post,
        store,
        servers: Vec::new(),
        current: None,
        joining: None,
        next_key: 1,
        notice_timer: Timer::default(),
        server_model: Rc::new(VecModel::default()),
        channel_model: Rc::new(VecModel::default()),
        message_model: Rc::new(VecModel::default()),
        member_model: Rc::new(VecModel::default()),
    };
    ui.set_servers(ModelRc::from(controller.server_model.clone()));
    ui.set_channels(ModelRc::from(controller.channel_model.clone()));
    ui.set_messages(ModelRc::from(controller.message_model.clone()));
    ui.set_members(ModelRc::from(controller.member_model.clone()));

    for saved in controller.store.load() {
        if let Some(address) = saved.address() {
            let auth = if saved.token.is_empty() {
                None
            } else {
                Some(Auth::Resume(saved.token.clone()))
            };
            let key = controller.add_server(address, Some(saved), auth);
            controller.current.get_or_insert(key);
        }
    }
    ui.set_screen(
        if controller.servers.is_empty() {
            "join"
        } else {
            "chat"
        }
        .into(),
    );
    controller.render();
    CONTROLLER.with(|cell| *cell.borrow_mut() = Some(controller));
    wire(ui);
}

fn wire(ui: &AppWindow) {
    ui.on_join(|link, username, password, login| {
        with(|c| c.join(&link, &username, &password, login));
    });
    ui.on_cancel_join(|| with(|c| c.ui().set_screen("chat".into())));
    ui.on_add_server(|| with(Controller::show_join));
    ui.on_select_server(|key| with(|c| c.select_server(key as ServerKey)));
    ui.on_select_channel(|id| with(|c| c.select_channel(id as ChannelId)));
    ui.on_send(|text| with(|c| c.send(&text)));
    ui.on_load_older(|| with(Controller::load_older));
    ui.on_create_invite(|| with(Controller::create_invite));
    ui.on_dismiss_invite(|| with(|c| c.ui().set_invite_link(SharedString::new())));
    ui.on_create_channel(|name| with(|c| c.create_channel(&name)));
    ui.on_relogin(|password| with(|c| c.relogin(&password)));
}

impl Controller {
    fn ui(&self) -> AppWindow {
        self.ui
            .upgrade()
            .expect("updates only run while the window exists")
    }

    fn server(&self, key: ServerKey) -> Option<&Server> {
        self.servers.iter().find(|server| server.key == key)
    }

    fn server_mut(&mut self, key: ServerKey) -> Option<&mut Server> {
        self.servers.iter_mut().find(|server| server.key == key)
    }

    fn current(&self) -> Option<&Server> {
        self.server(self.current?)
    }

    fn add_server(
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
            loading: HashSet::new(),
            channel: None,
            status: if logged_out {
                "Logged out".into()
            } else {
                "Connecting…".into()
            },
            logged_out,
        });
        key
    }

    fn persist(&self) {
        let saved: Vec<SavedServer> = self
            .servers
            .iter()
            .filter_map(|s| s.saved.clone())
            .collect();
        if let Err(error) = self.store.save(&saved) {
            self.notice(format!("Couldn't save your servers: {error}"));
        }
    }

    fn notice(&self, text: String) {
        self.ui().set_notice(text.into());
        let ui = self.ui.clone();
        self.notice_timer
            .start(TimerMode::SingleShot, NOTICE_TIME, move || {
                if let Some(ui) = ui.upgrade() {
                    ui.set_notice(SharedString::new());
                }
            });
    }

    // ----- UI actions -----

    fn show_join(&mut self) {
        let ui = self.ui();
        ui.set_join_error(SharedString::new());
        ui.set_can_cancel_join(!self.servers.is_empty());
        ui.set_screen("join".into());
    }

    fn join(&mut self, link: &str, username: &str, password: &str, login: bool) {
        let ui = self.ui();
        let invite: InviteLink = match link.parse() {
            Ok(invite) => invite,
            Err(error) => {
                ui.set_join_error(format!("That link doesn't look right: {error}.").into());
                return;
            }
        };
        if username.trim().is_empty() || password.is_empty() {
            ui.set_join_error("Enter a username and a password.".into());
            return;
        }
        if !login && password.chars().count() < PASSWORD_MIN {
            ui.set_join_error(format!("Passwords need at least {PASSWORD_MIN} characters.").into());
            return;
        }
        let (username, password) = (username.trim().to_owned(), password.to_owned());
        let auth = if login {
            Auth::Login { username, password }
        } else {
            Auth::Register {
                invite: invite.clone(),
                username,
                password,
            }
        };
        ui.set_join_error(SharedString::new());
        ui.set_join_busy(true);
        let key = self.add_server(invite.server, None, Some(auth));
        self.joining = Some(key);
    }

    fn relogin(&mut self, password: &str) {
        let Some(key) = self.current else { return };
        let post = self.post.clone();
        let runtime = self.runtime.clone();
        let Some(server) = self.server_mut(key) else {
            return;
        };
        let Some(saved) = &server.saved else { return };
        if password.is_empty() {
            return;
        }
        server.task.abort();
        let auth = Auth::Login {
            username: saved.username.clone(),
            password: password.to_owned(),
        };
        server.task = runtime.spawn(worker::run(key, server.address.clone(), auth, post));
        server.logged_out = false;
        server.status = "Logging in…".into();
        self.render();
    }

    fn select_server(&mut self, key: ServerKey) {
        self.current = Some(key);
        self.ensure_history();
        self.render();
    }

    fn select_channel(&mut self, channel: ChannelId) {
        let Some(key) = self.current else { return };
        if let Some(server) = self.server_mut(key) {
            server.channel = Some(channel);
        }
        self.ensure_history();
        self.render();
    }

    fn send(&mut self, text: &str) {
        let body = text.trim_end().to_owned();
        if body.trim().is_empty() {
            return;
        }
        if body.chars().count() > MESSAGE_MAX_CHARS {
            self.notice(format!(
                "Messages can be at most {MESSAGE_MAX_CHARS} characters."
            ));
            return;
        }
        let Some(server) = self.current() else { return };
        let (Some(client), Some(channel)) = (server.client.clone(), server.channel) else {
            self.notice("Not connected yet.".into());
            return;
        };
        self.ui().set_draft(SharedString::new());
        let post = self.post.clone();
        self.runtime.spawn(async move {
            if let Err(error) = client.send_message(channel, &body, None, vec![]).await {
                post(Update::SendFailed {
                    text: body,
                    message: describe(&error),
                });
            }
        });
    }

    fn load_older(&mut self) {
        let Some(server) = self.current() else { return };
        let Some(channel) = server.channel else {
            return;
        };
        let before = server
            .messages
            .get(&channel)
            .and_then(|list| list.first())
            .map(|m| m.id);
        if before.is_some() {
            self.request_history(server.key, channel, before);
        }
    }

    fn create_invite(&mut self) {
        let Some(server) = self.current() else { return };
        let Some(client) = server.client.clone() else {
            return;
        };
        let address = server.address.clone();
        let post = self.post.clone();
        self.runtime.spawn(async move {
            match client
                .create_invite(&address, INVITE_USES, INVITE_LIFETIME)
                .await
            {
                Ok(link) => post(Update::InviteCreated {
                    link: link.to_string(),
                }),
                Err(error) => post(Update::Notice(describe(&error))),
            }
        });
    }

    fn create_channel(&mut self, name: &str) {
        let Some(server) = self.current() else { return };
        let Some(client) = server.client.clone() else {
            return;
        };
        let (key, name, post) = (server.key, name.to_owned(), self.post.clone());
        self.runtime.spawn(async move {
            match client.create_channel(&name).await {
                Ok(channel) => post(Update::Event {
                    key,
                    event: Event::ChannelUpdated(channel),
                }),
                Err(error) => post(Update::Notice(describe(&error))),
            }
        });
    }

    fn ensure_history(&mut self) {
        let Some(server) = self.current() else { return };
        if let Some(channel) = server.channel
            && !server.messages.contains_key(&channel)
        {
            self.request_history(server.key, channel, None);
        }
    }

    fn request_history(&mut self, key: ServerKey, channel: ChannelId, before: Option<MessageId>) {
        let post = self.post.clone();
        let runtime = self.runtime.clone();
        let Some(server) = self.server_mut(key) else {
            return;
        };
        let Some(client) = server.client.clone() else {
            return;
        };
        if !server.loading.insert(channel) {
            return;
        }
        // Create the entry now so live messages arriving meanwhile are kept.
        server.messages.entry(channel).or_default();
        runtime.spawn(async move {
            match client.history(channel, before, PAGE).await {
                Ok(messages) => post(Update::History {
                    key,
                    channel,
                    messages,
                }),
                Err(error) => post(Update::HistoryFailed {
                    key,
                    channel,
                    message: describe(&error),
                }),
            }
        });
    }

    // ----- Worker updates -----

    fn apply(&mut self, update: Update) {
        match update {
            Update::Status { key, text } => {
                if let Some(server) = self.server_mut(key) {
                    server.status = text;
                }
            }
            Update::Authed { key, session } => {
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
                if self.joining == Some(key) {
                    self.joining = None;
                    self.current = Some(key);
                    let ui = self.ui();
                    ui.set_join_busy(false);
                    ui.set_join_link(SharedString::new());
                    ui.set_join_password(SharedString::new());
                    ui.set_screen("chat".into());
                }
                self.persist();
            }
            Update::AuthFailed { key, message } => {
                if self.joining == Some(key) {
                    self.joining = None;
                    self.servers.retain(|server| server.key != key);
                    let ui = self.ui();
                    ui.set_join_busy(false);
                    ui.set_join_error(message.into());
                } else {
                    if let Some(server) = self.server_mut(key) {
                        server.logged_out = true;
                        server.status = "Logged out".into();
                    }
                    self.notice(message);
                }
            }
            Update::SessionEnded { key } => {
                if let Some(server) = self.server_mut(key) {
                    server.logged_out = true;
                    server.client = None;
                    server.status = "Logged out".into();
                    if let Some(saved) = &mut server.saved {
                        saved.token.clear();
                    }
                }
                self.persist();
            }
            Update::Ready {
                key,
                client,
                snapshot,
            } => self.ready(key, client, snapshot),
            Update::Event { key, event } => self.event(key, event),
            Update::History {
                key,
                channel,
                messages,
            } => {
                self.history(key, channel, messages);
            }
            Update::HistoryFailed {
                key,
                channel,
                message,
            } => {
                if let Some(server) = self.server_mut(key) {
                    server.loading.remove(&channel);
                }
                self.notice(message);
            }
            Update::SendFailed { text, message } => {
                let ui = self.ui();
                if ui.get_draft().is_empty() {
                    ui.set_draft(text.into());
                }
                self.notice(format!("Message not sent: {message}"));
            }
            Update::InviteCreated { link } => self.ui().set_invite_link(link.into()),
            Update::Notice(text) => self.notice(text),
        }
        self.render();
    }

    fn ready(&mut self, key: ServerKey, client: Arc<Client>, snapshot: Snapshot) {
        let Some(server) = self.server_mut(key) else {
            return;
        };
        server.client = Some(client);
        server.status.clear();
        server.logged_out = false;
        let renamed = match &mut server.saved {
            Some(saved) if saved.name != snapshot.server.name => {
                saved.name = snapshot.server.name.clone();
                true
            }
            _ => false,
        };
        // Anything could have happened while disconnected: start over.
        server.messages.clear();
        server.complete.clear();
        server.loading.clear();
        if !server
            .channel
            .is_some_and(|id| snapshot.channels.iter().any(|c| c.id == id))
        {
            server.channel = snapshot.channels.first().map(|channel| channel.id);
        }
        let channel = server.channel;
        server.snapshot = Some(snapshot);
        if renamed {
            self.persist();
        }
        if let Some(channel) = channel {
            self.request_history(key, channel, None);
        }
    }

    fn event(&mut self, key: ServerKey, event: Event) {
        let Some(server) = self.server_mut(key) else {
            return;
        };
        match event {
            Event::MessageCreated(message) => {
                if let Some(list) = server.messages.get_mut(&message.channel)
                    && !list.iter().any(|m| m.id == message.id)
                {
                    let at = list.partition_point(|m| m.id < message.id);
                    list.insert(at, message);
                }
            }
            Event::ChannelUpdated(channel) => {
                if let Some(snapshot) = &mut server.snapshot {
                    match snapshot.channels.iter_mut().find(|c| c.id == channel.id) {
                        Some(existing) => *existing = channel,
                        None => snapshot.channels.push(channel),
                    }
                }
            }
            Event::MemberJoined(user) => {
                if let Some(snapshot) = &mut server.snapshot
                    && !snapshot.members.iter().any(|m| m.id == user.id)
                {
                    snapshot.members.push(user);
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
            // Until the new UI handles each change, refetch everything.
            _ => {
                let Some(client) = server.client.clone() else {
                    return;
                };
                let post = self.post.clone();
                self.runtime.spawn(async move {
                    match client.snapshot().await {
                        Ok(snapshot) => post(Update::Ready {
                            key,
                            client,
                            snapshot,
                        }),
                        Err(error) => post(Update::Notice(describe(&error))),
                    }
                });
            }
        }
    }

    /// Merge a page of history with what is loaded: older pages go in front,
    /// and live messages that arrived while the page was loading are kept.
    fn history(&mut self, key: ServerKey, channel: ChannelId, mut page: Vec<Message>) {
        let Some(server) = self.server_mut(key) else {
            return;
        };
        server.loading.remove(&channel);
        if page.len() < PAGE as usize {
            server.complete.insert(channel);
        }
        let list = server.messages.entry(channel).or_default();
        page.append(list);
        page.sort_by_key(|message| message.id);
        page.dedup_by_key(|message| message.id);
        *list = page;
    }

    // ----- Rendering -----

    fn render(&self) {
        let ui = self.ui();
        let current = self.current();

        let servers: Vec<ServerItem> = self
            .servers
            .iter()
            .filter(|server| server.saved.is_some())
            .map(|server| {
                let name = server.name();
                ServerItem {
                    key: server.key as i32,
                    initials: initials(&name).into(),
                    name: name.into(),
                    active: Some(server.key) == self.current,
                    online: server.ready(),
                }
            })
            .collect();
        replace(&self.server_model, servers);

        let Some(server) = current else {
            replace(&self.channel_model, Vec::new());
            replace(&self.message_model, Vec::new());
            replace(&self.member_model, Vec::new());
            return;
        };
        let snapshot = server.snapshot.as_ref();
        let channels: Vec<ChannelItem> = snapshot
            .map(|s| s.channels.iter())
            .into_iter()
            .flatten()
            .map(|channel| ChannelItem {
                id: channel.id as i32,
                name: channel.name.clone().into(),
                active: Some(channel.id) == server.channel,
            })
            .collect();
        replace(&self.channel_model, channels);

        let mut members: Vec<_> = snapshot.map(|s| s.members.clone()).unwrap_or_default();
        members.sort_by_key(|m| {
            (
                m.role != Role::Owner,
                m.role != Role::Admin,
                m.username.to_lowercase(),
            )
        });
        replace(
            &self.member_model,
            members
                .iter()
                .map(|member| MemberItem {
                    online: snapshot.is_some_and(|s| s.online.contains(&member.id)),
                    name: member.username.clone().into(),
                    role: match member.role {
                        Role::Owner => "owner",
                        Role::Admin => "admin",
                        Role::Moderator => "mod",
                        Role::Member => "",
                    }
                    .into(),
                })
                .collect(),
        );

        let messages = server
            .channel
            .and_then(|channel| server.messages.get(&channel));
        let mut items = Vec::new();
        let mut previous: Option<&Message> = None;
        for message in messages.into_iter().flatten() {
            let first = previous.is_none_or(|p| {
                p.author != message.author || message.created_at - p.created_at > GROUP_SECONDS
            });
            items.push(MessageItem {
                id: message.id as i32,
                author: server.author(message.author).into(),
                body: message.body.clone().into(),
                time: format_time(message.created_at).into(),
                first,
            });
            previous = Some(message);
        }
        replace(&self.message_model, items);

        let channel_name = snapshot
            .zip(server.channel)
            .and_then(|(s, id)| s.channels.iter().find(|c| c.id == id))
            .map(|c| c.name.clone())
            .unwrap_or_default();
        ui.set_server_name(server.name().into());
        ui.set_channel_name(channel_name.into());
        ui.set_me(
            server
                .saved
                .as_ref()
                .map(|s| s.username.clone())
                .unwrap_or_default()
                .into(),
        );
        ui.set_connection_status(server.status.clone().into());
        ui.set_can_manage(snapshot.is_some_and(|s| s.me.role.can_manage_channels()));
        ui.set_logged_out(server.logged_out);
        ui.set_has_older(server.channel.is_some_and(|channel| {
            server
                .messages
                .get(&channel)
                .is_some_and(|list| !list.is_empty())
                && !server.complete.contains(&channel)
                && !server.loading.contains(&channel)
        }));
    }
}

/// Update a model in place, touching only rows that changed, so lists keep
/// their scroll position.
fn replace<T: Clone + PartialEq + 'static>(model: &VecModel<T>, items: Vec<T>) {
    let shared = items.len().min(model.row_count());
    for (row, item) in items.iter().enumerate().take(shared) {
        if model.row_data(row).as_ref() != Some(item) {
            model.set_row_data(row, item.clone());
        }
    }
    while model.row_count() > items.len() {
        model.remove(model.row_count() - 1);
    }
    for item in items.into_iter().skip(shared) {
        model.push(item);
    }
}

fn initials(name: &str) -> String {
    let letters: String = name
        .split_whitespace()
        .filter_map(|word| word.chars().find(|c| c.is_alphanumeric()))
        .take(2)
        .flat_map(char::to_uppercase)
        .collect();
    if letters.is_empty() {
        "?".into()
    } else {
        letters
    }
}

fn format_time(timestamp: i64) -> String {
    use chrono::{Local, TimeZone};
    let Some(time) = Local.timestamp_opt(timestamp, 0).single() else {
        return String::new();
    };
    if time.date_naive() == Local::now().date_naive() {
        time.format("%H:%M").to_string()
    } else {
        time.format("%d %b %Y, %H:%M").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initials_come_from_the_first_two_words() {
        assert_eq!(initials("Friday Night Crew"), "FN");
        assert_eq!(initials("campfire"), "C");
        assert_eq!(initials("  "), "?");
        assert_eq!(initials("127.0.0.1:7443"), "1");
    }
}
