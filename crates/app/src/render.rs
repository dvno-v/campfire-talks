//! Turning controller state into the models the UI draws.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;
use std::time::Instant;

use campfire_client::proto::{
    ChannelId, ChannelKind, MediaKind, MemberStatus, Message, MessageId, NotifyMode, Role, User,
    UserId,
};
use slint::{ComponentHandle, Model, ModelRc, StyledText, VecModel};

use crate::controller::{Animation, Controller, DraftState, MediaState, Row};
use crate::text::{self, Mentions};
use crate::worker::ServerKey;
use crate::{
    AppState, CallPerson, ChannelItem, DraftImage, GifItem, ImageItem, MemberItem, MessageItem,
    ReactionItem, ServerItem, media, platform,
};

/// Louder than this counts as speaking.
const SPEAKING: f32 = 0.02;

/// How often to try again to tell the system a call is going on.
const CALL_SERVICE_RETRY: std::time::Duration = std::time::Duration::from_secs(5);

/// Messages by the same author within this many seconds share one header.
const GROUP_SECONDS: i64 = 5 * 60;

/// Update a model in place, touching only rows that changed.
pub fn replace<T: Clone + PartialEq + 'static>(model: &VecModel<T>, items: Vec<T>) {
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

/// Update a model whose rows have ids and fingerprints: rows added or removed
/// at either end or in the middle are inserted or removed, and only rows
/// whose fingerprint changed are rewritten.
fn sync<T: Clone + 'static>(
    model: &VecModel<T>,
    shown: &mut Vec<(i64, u64)>,
    next: Vec<(i64, u64, T)>,
) {
    let mut prefix = 0;
    while prefix < shown.len() && prefix < next.len() && shown[prefix].0 == next[prefix].0 {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < shown.len() - prefix
        && suffix < next.len() - prefix
        && shown[shown.len() - 1 - suffix].0 == next[next.len() - 1 - suffix].0
    {
        suffix += 1;
    }
    for index in 0..prefix {
        if shown[index].1 != next[index].1 {
            model.set_row_data(index, next[index].2.clone());
        }
    }
    for _ in 0..shown.len() - prefix - suffix {
        model.remove(prefix);
    }
    for (offset, (_, _, item)) in next[prefix..next.len() - suffix].iter().enumerate() {
        model.insert(prefix + offset, item.clone());
    }
    for offset in 0..suffix {
        let old = shown.len() - suffix + offset;
        let new = next.len() - suffix + offset;
        if shown[old].1 != next[new].1 {
            model.set_row_data(new, next[new].2.clone());
        }
    }
    *shown = next
        .iter()
        .map(|(id, fingerprint, _)| (*id, *fingerprint))
        .collect();
}

pub fn role_label(role: Role) -> &'static str {
    match role {
        Role::Owner => "Owner",
        Role::Admin => "Admin",
        Role::Moderator => "Moderator",
        Role::Member => "",
    }
}

pub fn member_item(user: &User, online: bool, me: Option<&User>) -> MemberItem {
    let manageable = me.is_some_and(|me| {
        me.id != user.id && me.role.can_moderate() && me.role.outranks(user.role)
    });
    MemberItem {
        id: user.id as i32,
        name: user.username.clone().into(),
        initials: text::initials(&user.username).into(),
        tone: text::tone(&user.username),
        role: role_label(user.role).into(),
        online,
        is_me: me.is_some_and(|me| me.id == user.id),
        status: match user.status {
            MemberStatus::Active => "",
            MemberStatus::Removed => "removed",
            MemberStatus::Banned => "banned",
        }
        .into(),
        joined: text::short_date(user.joined_at).into(),
        manageable,
    }
}

fn hash_of(parts: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    parts.hash(&mut hasher);
    hasher.finish()
}

fn media_tag(state: Option<&MediaState>) -> u8 {
    match state {
        None | Some(MediaState::Loading) => 0,
        Some(MediaState::Still(_)) => 1,
        Some(MediaState::Animated(_)) => 2,
        Some(MediaState::Failed) => 3,
    }
}

/// The names behind a reaction, for its tooltip.
fn reacted_by(names: &[String], emoji: &str) -> String {
    let who = match names {
        [] => String::new(),
        [one] => one.clone(),
        [one, two] => format!("{one} and {two}"),
        [one, two, three] => format!("{one}, {two} and {three}"),
        [one, two, rest @ ..] => format!("{one}, {two} and {} others", rest.len()),
    };
    format!("{who} reacted with {emoji}")
}

impl Controller {
    /// Put the newest picture of the watched screen on show.
    pub fn show_screen(&mut self) {
        let Some(picture) = self.call.as_mut().and_then(|call| call.picture()) else {
            return;
        };
        let ui = self.ui();
        let state = ui.global::<AppState>();
        match picture {
            Some(picture) => {
                let pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                    picture.as_raw(),
                    picture.width(),
                    picture.height(),
                );
                state.set_screen_picture(slint::Image::from_rgba8(pixels));
                state.set_screen_waiting(false);
            }
            None => {
                state.set_screen_waiting(self.call.as_ref().is_some_and(|c| c.watched.is_some()))
            }
        }
    }

    pub fn render(&mut self) {
        let ui = self.ui();
        let state = ui.global::<AppState>();
        // Pictures this pass draws stay in memory.
        self.media.next_pass();

        let servers: Vec<ServerItem> = self
            .servers
            .iter()
            .filter(|server| server.saved.is_some())
            .map(|server| {
                let name = server.name();
                let (unread, mentions) = server.snapshot.as_ref().map_or((false, 0), |s| {
                    s.states.iter().fold((false, 0), |(unread, mentions), st| {
                        let direct = s
                            .channels
                            .iter()
                            .any(|c| c.id == st.channel && c.kind == ChannelKind::Direct);
                        let muted = st.notify == Some(NotifyMode::Nothing);
                        let counted = if direct { st.unread } else { st.mentions };
                        (
                            unread || (st.unread > 0 && !muted),
                            mentions + counted as i32,
                        )
                    })
                });
                ServerItem {
                    key: server.key as i32,
                    initials: text::initials(&name).into(),
                    tone: text::tone(&name),
                    name: name.into(),
                    active: Some(server.key) == self.current,
                    online: server.ready(),
                    unread: unread && Some(server.key) != self.current,
                    mentions,
                }
            })
            .collect();
        replace(&self.models.servers, servers);

        let Some(key) = self.current else {
            replace(&self.models.channels, Vec::new());
            replace(&self.models.directs, Vec::new());
            replace(&self.models.members, Vec::new());
            self.render_messages(None);
            return;
        };
        let Some(server) = self.server(key) else {
            return;
        };
        let snapshot = server.snapshot.as_ref();
        let me = snapshot.map(|s| &s.me);
        let online = |id: UserId| snapshot.is_some_and(|s| s.online.contains(&id));
        let user = |id: UserId| snapshot.and_then(|s| s.members.iter().find(|m| m.id == id));

        let mut channels = Vec::new();
        let mut voices = Vec::new();
        let mut channel_voice = false;
        let mut directs = Vec::new();
        let mut channel_name = String::new();
        let mut channel_topic = String::new();
        let mut channel_direct = false;
        let mut channel_group = false;
        let mut channel_muted = false;
        let mut cannot_post = String::new();
        let mut slow_mode = String::new();
        if let Some(snapshot) = snapshot {
            for channel in &snapshot.channels {
                let st = snapshot.states.iter().find(|s| s.channel == channel.id);
                let muted = st.is_some_and(|s| s.notify == Some(NotifyMode::Nothing));
                let active = Some(channel.id) == server.channel;
                let unread = st.is_some_and(|s| s.unread > 0) && !active;
                let mentions = st.map_or(0, |s| s.mentions as i32);
                if channel.kind == ChannelKind::Voice {
                    if active {
                        channel_name = channel.name.clone();
                        channel_topic = channel.topic.clone();
                        channel_voice = true;
                    }
                    voices.push(ChannelItem {
                        id: channel.id as i32,
                        name: channel.name.clone().into(),
                        direct: false,
                        voice: true,
                        people: ModelRc::from(self.people_model(key, channel.id)),
                        initials: Default::default(),
                        tone: Default::default(),
                        presence: Default::default(),
                        active,
                        unread: false,
                        mentions: 0,
                        muted: false,
                        topic: channel.topic.clone().into(),
                    });
                } else if channel.kind == ChannelKind::Text {
                    if active {
                        channel_name = channel.name.clone();
                        channel_topic = channel.topic.clone();
                        channel_muted = muted;
                        if snapshot.me.role < channel.post_role {
                            cannot_post = format!(
                                "Only {}s and above can post in #{}.",
                                channel.post_role.label().to_lowercase(),
                                channel.name
                            );
                        } else if channel.slow_mode_secs > 0 && !snapshot.me.role.can_moderate() {
                            slow_mode = format!(
                                "Slow mode is on: one message every {}.",
                                text::interval(channel.slow_mode_secs)
                            );
                        }
                    }
                    channels.push(ChannelItem {
                        id: channel.id as i32,
                        name: channel.name.clone().into(),
                        direct: false,
                        voice: false,
                        people: Default::default(),
                        initials: Default::default(),
                        tone: Default::default(),
                        presence: Default::default(),
                        active,
                        unread: unread && !muted,
                        mentions: if active { 0 } else { mentions },
                        muted,
                        topic: channel.topic.clone().into(),
                    });
                } else {
                    let others: Vec<&User> = channel
                        .members
                        .iter()
                        .filter(|id| Some(**id) != me.map(|m| m.id))
                        .filter_map(|id| user(*id))
                        .collect();
                    let name = if !channel.name.is_empty() {
                        channel.name.clone()
                    } else if others.is_empty() {
                        "Just you".into()
                    } else {
                        others
                            .iter()
                            .map(|u| u.username.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    let face = others.first().map_or(name.clone(), |u| u.username.clone());
                    if active {
                        channel_name = name.clone();
                        channel_direct = true;
                        channel_group = channel.members.len() > 2;
                        channel_muted = muted;
                    }
                    let presence = match others.as_slice() {
                        [other] if online(other.id) => "online",
                        [_] => "offline",
                        _ => "",
                    };
                    directs.push((
                        st.map_or(0, |s| s.last_message),
                        ChannelItem {
                            id: channel.id as i32,
                            name: name.into(),
                            direct: true,
                            voice: false,
                            people: ModelRc::from(self.people_model(key, channel.id)),
                            initials: if others.len() > 1 {
                                format!("{}", others.len() + 1).into()
                            } else {
                                text::initials(&face).into()
                            },
                            tone: text::tone(&face),
                            presence: presence.into(),
                            active,
                            unread: unread && !muted,
                            mentions: if active {
                                0
                            } else {
                                st.map_or(0, |s| s.unread as i32)
                            },
                            muted,
                            topic: Default::default(),
                        },
                    ));
                }
            }
        }
        directs.sort_by_key(|(last, _)| std::cmp::Reverse(*last));
        replace(&self.models.channels, channels);
        replace(&self.models.voices, voices);
        state.set_channel_voice(channel_voice);
        let ringing = self.ringing.and_then(|(key, _, caller)| {
            let server = self.server(key)?;
            let name = server.username(Some(caller));
            Some((name, server.name()))
        });
        match ringing {
            Some((name, place)) => {
                state.set_ringing_initials(text::initials(&name).into());
                state.set_ringing_tone(text::tone(&name));
                state.set_ringing_name(name.into());
                state.set_ringing_place(place.into());
            }
            None => state.set_ringing_name(Default::default()),
        }
        replace(
            &self.models.directs,
            directs.into_iter().map(|(_, item)| item).collect(),
        );

        let mut members: Vec<&User> = snapshot
            .map(|s| {
                s.members
                    .iter()
                    .filter(|m| m.status == MemberStatus::Active)
                    .collect()
            })
            .unwrap_or_default();
        members.sort_by_key(|m| (std::cmp::Reverse(m.role), m.username.to_lowercase()));
        let online_count = members.iter().filter(|m| online(m.id)).count();
        replace(
            &self.models.members,
            members
                .iter()
                .map(|m| member_item(m, online(m.id), me))
                .collect(),
        );
        let removed: Vec<MemberItem> = snapshot
            .map(|s| {
                s.members
                    .iter()
                    .filter(|m| m.status != MemberStatus::Active)
                    .map(|m| member_item(m, false, me))
                    .collect()
            })
            .unwrap_or_default();
        replace(&self.models.removed, removed);

        let typing_names: Vec<String> = server
            .channel
            .and_then(|channel| server.typing.get(&channel))
            .map(|typing| {
                typing
                    .iter()
                    .map(|(id, _)| server.username(Some(*id)))
                    .collect()
            })
            .unwrap_or_default();
        let typing = match typing_names.as_slice() {
            [] => String::new(),
            [one] => format!("{one} is typing…"),
            [one, two] => format!("{one} and {two} are typing…"),
            _ => "Several people are typing…".into(),
        };

        let channel = server.channel;
        let loading = channel.is_some_and(|c| server.loading.contains(&c));
        // Until the newest messages arrive, the channel isn't known to be
        // empty.
        let not_loaded = !channel_voice
            && server.ready()
            && channel.is_some_and(|c| !server.loaded.contains(&c));
        state.set_channel_loading(not_loaded);
        let loaded = channel
            .and_then(|c| server.messages.get(&c))
            .is_some_and(|list| !list.is_empty());
        let complete = channel.is_some_and(|c| server.complete.contains(&c));

        state.set_online_count(online_count as i32);
        state.set_server_name(server.name().into());
        state.set_channel_id(channel.unwrap_or(0) as i32);
        state.set_channel_name(channel_name.into());
        state.set_channel_topic(channel_topic.into());
        state.set_channel_direct(channel_direct);
        state.set_channel_group(channel_group);
        state.set_channel_muted(channel_muted);
        state.set_cannot_post(cannot_post.into());
        state.set_slow_mode(slow_mode.into());
        state.set_typing(typing.into());
        let username = server
            .saved
            .as_ref()
            .map(|s| s.username.clone())
            .unwrap_or_default();
        state.set_me_initials(text::initials(&username).into());
        state.set_me_tone(text::tone(&username));
        state.set_me(username.into());
        let role = me.map_or(Role::Member, |m| m.role);
        state.set_me_role(role_label(role).into());
        state.set_can_manage_channels(role.can_manage_channels());
        state.set_can_invite(role.can_invite());
        state.set_can_moderate(role.can_moderate());
        state.set_can_manage_server(role.can_manage_server());
        state.set_connection_status(server.status.clone().into());
        state.set_connection_problem(server.problem.clone().into());
        state.set_logged_out(server.logged_out);
        state.set_relogin_busy(server.relogging);
        state.set_has_older(loaded && !complete);
        state.set_loading_older(loaded && loading);

        // Writing.
        let reply = self.replying.and_then(|id| {
            let message = channel
                .and_then(|c| server.messages.get(&c))?
                .iter()
                .find(|m| m.id == id)?;
            Some((server.username(message.author), text::plain(&message.body)))
        });
        let (reply_author, reply_text) = reply.clone().unwrap_or_default();
        state.set_replying_to(reply.map_or(0, |_| self.replying.unwrap_or(0) as i32));
        state.set_reply_author(reply_author.into());
        state.set_reply_text(reply_text.into());
        state.set_editing(self.editing.unwrap_or(0) as i32);
        replace(
            &self.models.drafts,
            self.drafts
                .iter()
                .map(|draft| DraftImage {
                    name: draft.name.clone().into(),
                    image: draft.preview.clone(),
                    uploading: matches!(draft.state, DraftState::Uploading),
                    failed: matches!(draft.state, DraftState::Failed),
                })
                .collect(),
        );

        if let Some(profile) = self.profile
            && let Some(user) = user(profile)
        {
            state.set_profile(member_item(user, online(user.id), me));
        }

        // The GIF library, when open.
        if state.get_overlay() == "gifs" {
            let my_id = me.map(|m| m.id);
            let can_moderate = role.can_moderate();
            let items: Vec<GifItem> = self
                .gifs
                .iter()
                .map(|gif| {
                    let picture = self.media.get(&(key, gif.media.id, true));
                    GifItem {
                        id: gif.id as i32,
                        media: gif.media.id as i32,
                        image: match picture {
                            Some(MediaState::Still(image)) => image.clone(),
                            _ => Default::default(),
                        },
                        tags: gif.tags.join(" ").into(),
                        ready: matches!(picture, Some(MediaState::Still(_))),
                        removable: gif.added_by == my_id || can_moderate,
                    }
                })
                .collect();
            replace(&self.models.gifs, items);
        }

        self.render_calls();
        self.render_messages(channel.map(|channel| (key, channel)));
    }

    /// One model per channel for the people in its call, kept so rows are
    /// updated in place rather than rebuilt.
    fn people_model(&self, key: ServerKey, channel: ChannelId) -> Rc<VecModel<CallPerson>> {
        self.models
            .people
            .borrow_mut()
            .entry((key, channel))
            .or_default()
            .clone()
    }

    /// Who is in the call in `channel`, and who of them is speaking if it's
    /// this device's call.
    fn call_people(&self, key: ServerKey, channel: ChannelId) -> Vec<CallPerson> {
        let Some(server) = self.server(key) else {
            return Vec::new();
        };
        let Some(snapshot) = &server.snapshot else {
            return Vec::new();
        };
        let Some((_, participants)) = snapshot.calls.iter().find(|(id, _)| *id == channel) else {
            return Vec::new();
        };
        let mine = self
            .call
            .as_ref()
            .filter(|call| call.key == key && call.channel == channel);
        let levels: HashMap<u16, f32> = mine
            .map(|call| call.levels().into_iter().collect())
            .unwrap_or_default();
        participants
            .iter()
            .map(|p| {
                let name = snapshot
                    .members
                    .iter()
                    .find(|m| m.id == p.user)
                    .map_or_else(|| "Someone".to_string(), |u| u.username.clone());
                let me = mine.filter(|call| call.slot == p.slot);
                CallPerson {
                    slot: i32::from(p.slot),
                    sharing: me.map_or(p.sharing_screen, |c| c.sharing),
                    initials: text::initials(&name).into(),
                    tone: text::tone(&name),
                    name: name.into(),
                    speaking: levels.get(&p.slot).is_some_and(|level| *level > SPEAKING),
                    muted: me.map_or(p.muted, |c| c.muted),
                    deafened: me.map_or(p.deafened, |c| c.deafened),
                    me: me.is_some(),
                }
            })
            .collect()
    }

    /// Everything about calls: who is in them, who is speaking, and this
    /// device's call. Runs ten times a second during a call, so it touches
    /// nothing else.
    pub fn render_calls(&mut self) {
        let ui = self.ui();
        let state = ui.global::<AppState>();
        let mut open_call = Vec::new();
        let mut channel_in_call = false;
        if let Some(server) = self.current() {
            let key = server.key;
            let channels: Vec<ChannelId> = server
                .snapshot
                .as_ref()
                .map(|s| {
                    s.channels
                        .iter()
                        .filter(|c| c.kind != ChannelKind::Text)
                        .map(|c| c.id)
                        .collect()
                })
                .unwrap_or_default();
            for channel in channels {
                replace(
                    &self.people_model(key, channel),
                    self.call_people(key, channel),
                );
            }
            if let Some(channel) = server.channel {
                open_call = self.call_people(key, channel);
                channel_in_call = self
                    .call
                    .as_ref()
                    .is_some_and(|call| call.key == key && call.channel == channel);
            }
        }
        replace(&self.models.call, open_call);
        state.set_channel_in_call(channel_in_call);
        let any_call = self.call.as_ref();
        state.set_in_call(any_call.is_some());
        state.set_joining_call(self.joining_call.is_some());
        state.set_call_muted(any_call.is_some_and(|c| c.muted));
        state.set_call_deafened(any_call.is_some_and(|c| c.deafened));
        state.set_call_code(any_call.map(|c| c.code()).unwrap_or_default().into());
        state.set_call_code_status(any_call.map_or("", |c| c.code_status()).into());
        state.set_call_problem(
            any_call
                .and_then(|c| c.problem())
                .unwrap_or_default()
                .into(),
        );
        let place = any_call
            .and_then(|call| {
                let server = self.server(call.key)?;
                let channel = server
                    .snapshot
                    .as_ref()?
                    .channels
                    .iter()
                    .find(|c| c.id == call.channel)?;
                Some(if channel.kind == ChannelKind::Direct {
                    format!("Private call · {}", server.name())
                } else {
                    format!("#{} · {}", channel.name, server.name())
                })
            })
            .unwrap_or_default();
        state.set_call_place(place.into());
        state.set_can_share_screen(cfg!(not(target_os = "android")));
        state.set_call_sharing(any_call.is_some_and(|c| c.sharing));
        state.set_share_starting(any_call.is_some_and(|c| c.share_starting));
        state.set_share_watchers(any_call.map_or(0, |c| i32::from(c.watchers)));
        let watched = any_call.and_then(|call| {
            let slot = call.watched?;
            let user = call.participants.iter().find(|p| p.slot == slot)?.user;
            let snapshot = self.server(call.key)?.snapshot.as_ref()?;
            Some(
                snapshot
                    .members
                    .iter()
                    .find(|m| m.id == user)
                    .map_or_else(|| "Someone".to_string(), |m| m.username.clone()),
            )
        });
        state.set_share_volume(self.share_volume());
        state.set_watching_screen(watched.is_some());
        state.set_watching_name(watched.unwrap_or_default().into());

        // Tell the system while a call goes on, so it isn't cut off in the
        // background.
        let in_call = self.call.is_some();
        let due = self
            .call_service_failed
            .is_none_or(|at| at.elapsed() >= CALL_SERVICE_RETRY);
        if in_call != self.call_service && (!in_call || due) {
            self.call_service = platform::call_going(in_call);
            self.call_service_failed = (in_call && !self.call_service).then(Instant::now);
        }
    }

    fn render_messages(&mut self, open: Option<(ServerKey, ChannelId)>) {
        if open != self.rows_for {
            self.rows.clear();
            self.shown.clear();
            self.models.messages.clear();
            self.animations.clear();
            self.revealed.clear();
            self.rows_for = open;
        }
        let Some((key, channel)) = open else {
            return;
        };
        let narrow = {
            let ui = self.ui();
            let window = ui.window();
            window.size().width as f32 / window.scale_factor() < 720.0
        };
        let mut wanted = Vec::new();
        let mut fresh: Vec<(MessageId, Row)> = Vec::new();
        let mut order: Vec<(MessageId, u64)> = Vec::new();
        {
            let Some(server) = self.server(key) else {
                return;
            };
            let Some(snapshot) = server.snapshot.as_ref() else {
                return;
            };
            let empty = Vec::new();
            let list = server.messages.get(&channel).unwrap_or(&empty);
            let me = &snapshot.me;
            let complete = server.complete.contains(&channel);
            let marker = server.marker.get(&channel).copied();
            let roles: HashMap<UserId, Role> =
                snapshot.members.iter().map(|m| (m.id, m.role)).collect();
            let known = |name: &str| {
                snapshot
                    .members
                    .iter()
                    .any(|m| m.username.eq_ignore_ascii_case(name))
            };
            let mentions = Mentions { known: &known };
            let mut previous: Option<&Message> = None;
            let mut marked = false;
            for (index, message) in list.iter().enumerate() {
                let new_day =
                    previous.is_none_or(|p| !text::same_day(p.created_at, message.created_at));
                let new_marker = !marked
                    && marker.is_some_and(|m| message.id > m)
                    && message.author != Some(me.id);
                marked |= new_marker;
                let first = new_day
                    || new_marker
                    || message.reply.is_some()
                    || previous.is_none_or(|p| {
                        p.author != message.author
                            || message.created_at - p.created_at > GROUP_SECONDS
                    });
                let mine = message.author == Some(me.id);
                let author_role = message
                    .author
                    .and_then(|a| roles.get(&a).copied())
                    .unwrap_or(Role::Member);
                let can_delete = mine || (me.role.can_moderate() && me.role.outranks(author_role));
                let revealed = self.revealed.contains(&message.id);
                let author = server.username(message.author);
                let pictures: Vec<(u8, Option<&MediaState>)> = message
                    .attachments
                    .iter()
                    .map(|a| {
                        let state = self.media.get(&(key, a.id, a.kind != MediaKind::Animation));
                        (media_tag(state), state)
                    })
                    .collect();
                for (attachment, (_, state)) in message.attachments.iter().zip(&pictures) {
                    if state.is_none() {
                        wanted.push(attachment.clone());
                    }
                }
                let intro = index == 0 && complete;
                let fingerprint = hash_of((
                    (message.id, &message.body, message.edited_at, message.author),
                    message.reply.as_ref().map(|r| (r.id, &r.excerpt)),
                    message
                        .reactions
                        .iter()
                        .map(|r| (&r.emoji, &r.users))
                        .collect::<Vec<_>>(),
                    message.attachments.iter().map(|a| a.id).collect::<Vec<_>>(),
                    &author,
                    (first, new_day, new_marker, intro, revealed, can_delete),
                    pictures.iter().map(|(tag, _)| *tag).collect::<Vec<_>>(),
                    narrow,
                    message.reply.as_ref().map(|r| server.username(r.author)),
                    message
                        .reactions
                        .iter()
                        .flat_map(|r| r.users.iter().map(|u| server.username(Some(*u))))
                        .collect::<Vec<_>>(),
                ));
                order.push((message.id, fingerprint));
                if self
                    .rows
                    .get(&message.id)
                    .is_some_and(|row| row.fingerprint == fingerprint)
                {
                    previous = Some(message);
                    continue;
                }

                let rendered = text::render(&message.body, &mentions, revealed);
                let body = StyledText::from_markdown(&rendered.markup)
                    .unwrap_or_else(|_| StyledText::from_plain_text(&message.body));
                let reactions: Vec<ReactionItem> = message
                    .reactions
                    .iter()
                    .map(|reaction| {
                        let names: Vec<String> = reaction
                            .users
                            .iter()
                            .map(|u| server.username(Some(*u)))
                            .collect();
                        ReactionItem {
                            emoji: reaction.emoji.clone().into(),
                            count: reaction.users.len() as i32,
                            mine: reaction.users.contains(&me.id),
                            who: reacted_by(&names, &reaction.emoji).into(),
                        }
                    })
                    .collect();
                let images: Vec<ImageItem> = message
                    .attachments
                    .iter()
                    .zip(&pictures)
                    .map(|(attachment, (_, state))| {
                        let (width, height) =
                            media::display_size(attachment.width, attachment.height, narrow);
                        ImageItem {
                            media: attachment.id as i32,
                            image: match state {
                                Some(MediaState::Still(image)) => image.clone(),
                                Some(MediaState::Animated(frames)) => frames[0].0.clone(),
                                _ => Default::default(),
                            },
                            width,
                            height,
                            loading: matches!(state, None | Some(MediaState::Loading)),
                            failed: matches!(state, Some(MediaState::Failed)),
                            animated: attachment.kind == MediaKind::Animation,
                            name: attachment.name.clone().into(),
                        }
                    })
                    .collect();
                let images = Rc::new(VecModel::from(images));
                let item = MessageItem {
                    id: message.id as i32,
                    intro,
                    author: author.clone().into(),
                    author_id: message.author.unwrap_or(0) as i32,
                    initials: text::initials(&author).into(),
                    tone: text::tone(&author),
                    body,
                    plain: message.body.clone().into(),
                    has_body: !message.body.is_empty(),
                    jumbo: message.reply.is_none() && text::is_jumbo(&message.body),
                    time: if first {
                        text::moment(message.created_at)
                    } else {
                        text::clock(message.created_at)
                    }
                    .into(),
                    full_time: text::full_time(message.created_at).into(),
                    first,
                    edited: message.edited_at.is_some(),
                    day: if new_day {
                        text::day(message.created_at)
                    } else {
                        String::new()
                    }
                    .into(),
                    new_marker,
                    mine,
                    can_edit: mine,
                    can_delete,
                    mentions_me: !mine && server.mentions_me(&message.body),
                    has_reply: message.reply.is_some(),
                    reply_id: message.reply.as_ref().map_or(0, |r| r.id as i32),
                    reply_author: message
                        .reply
                        .as_ref()
                        .map(|r| server.username(r.author))
                        .unwrap_or_default()
                        .into(),
                    reply_text: message
                        .reply
                        .as_ref()
                        .map(|r| text::plain(&r.excerpt))
                        .unwrap_or_default()
                        .into(),
                    reactions: ModelRc::new(VecModel::from(reactions)),
                    images: ModelRc::from(images.clone()),
                    has_spoiler: rendered.has_spoiler,
                    revealed,
                    pending: false,
                };
                fresh.push((
                    message.id,
                    Row {
                        fingerprint,
                        item,
                        images,
                    },
                ));
                previous = Some(message);
            }
        }
        for (id, row) in fresh {
            self.rows.insert(id, row);
        }
        let next: Vec<(i64, u64, MessageItem)> = order
            .iter()
            .filter_map(|(id, fingerprint)| {
                let row = self.rows.get(id)?;
                Some((*id, *fingerprint, row.item.clone()))
            })
            .collect();
        sync(&self.models.messages, &mut self.shown, next);
        let keep: std::collections::HashSet<MessageId> = order.iter().map(|(id, _)| *id).collect();
        self.rows.retain(|id, _| keep.contains(id));

        // Keep playing GIFs going; start new ones.
        let mut animations = Vec::new();
        let old = std::mem::take(&mut self.animations);
        for (id, _) in &order {
            let Some(row) = self.rows.get(id) else {
                continue;
            };
            let message_attachments = self
                .server(key)
                .and_then(|s| s.messages.get(&channel))
                .and_then(|list| list.iter().find(|m| m.id == *id))
                .map(|m| m.attachments.clone())
                .unwrap_or_default();
            for (index, attachment) in message_attachments.iter().enumerate() {
                if attachment.kind != MediaKind::Animation {
                    continue;
                }
                let Some(MediaState::Animated(frames)) =
                    self.media.get(&(key, attachment.id, false))
                else {
                    continue;
                };
                let existing = old
                    .iter()
                    .find(|a| Rc::ptr_eq(&a.model, &row.images) && a.index == index);
                animations.push(Animation {
                    model: row.images.clone(),
                    index,
                    frames: frames.clone(),
                    frame: existing.map_or(0, |a| a.frame),
                    next: existing.map_or_else(Instant::now, |a| a.next),
                });
            }
        }
        self.animations = animations;

        for attachment in wanted {
            self.picture(key, &attachment);
        }
    }
}
