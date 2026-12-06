//! What happens when a person does something in the UI.

use std::sync::Arc;
use std::time::{Duration, Instant};

use campfire_client::Client;
use campfire_client::proto::{
    ChannelChanges, ChannelKind, InviteLink, MediaKind, MemberStatus, NotifyMode, Role,
    ServerChanges, validate,
};
use slint::{ComponentHandle, Image, ModelRc, SharedString, VecModel};

use crate::controller::{
    Confirm, Controller, DraftPicture, DraftState, MediaState, TYPING_EVERY, peek, with,
};
use crate::render::replace;
use crate::worker::{self, Auth, ServerKey, describe};
use crate::{
    AppState, AppWindow, ChoiceItem, EmojiCell, EmojiRow, InviteItem, SearchItem, SessionItem,
    SuggestionItem, emoji, media, platform, text,
};

pub fn wire(ui: &AppWindow) {
    let state = ui.global::<AppState>();
    state.on_join(|| with(Controller::join));
    state.on_cancel_join(|| with(|c| c.ui().global::<AppState>().set_screen("chat".into())));
    state.on_paste_link(|| with(Controller::paste_link));
    state.on_add_server(|| with(Controller::show_join));
    state.on_select_server(|key| with(|c| c.select_server(key as ServerKey)));
    state.on_select_channel(|id| with(|c| c.select_channel(i64::from(id))));
    state.on_relogin(|password| with(|c| c.relogin(&password)));
    state.on_forget_server(|| with(Controller::ask_forget));

    state.on_load_older(|| with(Controller::load_older));
    // Asked several times a second: redraw only when something was marked
    // read.
    state.on_at_bottom(|| {
        if peek(Controller::at_bottom) {
            with(|_| {});
        }
    });
    state.on_toggle_mute(|| with(Controller::toggle_mute));
    state.on_open_link(|url| platform::open_link(&url));
    state.on_reveal(|id| {
        with(|c| {
            c.revealed.insert(i64::from(id));
        })
    });
    state.on_jump_to(|_| {});

    state.on_join_call(|channel| with(|c| c.join_call(i64::from(channel))));
    state.on_leave_call(|| with(Controller::leave_call));
    state.on_choose_microphone(|id| with(|c| c.choose_device(true, &id)));
    state.on_choose_speaker(|id| with(|c| c.choose_device(false, &id)));
    state.on_toggle_mic_test(|| with(Controller::toggle_mic_test));
    state.on_answer_call(|| with(Controller::answer_call));
    state.on_dismiss_call(|| {
        with(|c| {
            c.ringing = None;
            c.render();
        })
    });
    state.on_toggle_share_screen(|| {
        with(|c| {
            c.toggle_share_screen();
            c.render();
        })
    });
    state.on_share_screen(|id| {
        with(|c| {
            c.ui().global::<AppState>().set_overlay("".into());
            c.share_screen(u32::try_from(id).ok());
        })
    });
    state.on_choose_share_quality(|name| with(|c| c.choose_share_quality(&name)));
    state.on_set_share_sound(|on| with(|c| c.set_share_sound(on)));
    // Called as the slider moves: no need to redraw everything each time.
    state.on_set_share_volume(|volume, keep| peek(|c| c.set_share_volume(volume, keep)));
    state.on_toggle_share_volume(|| with(Controller::toggle_share_volume));
    state.on_watch_screen(|slot| with(|c| c.watch_screen(u16::try_from(slot).ok())));
    state.on_stop_watching(|| with(|c| c.watch_screen(None)));
    state.on_toggle_call_mute(|| {
        with(|c| {
            if let Some(call) = c.call.as_mut() {
                let muted = !call.muted;
                call.set_muted(muted);
                if !muted && call.deafened {
                    call.set_deafened(false);
                }
            }
        })
    });
    state.on_toggle_call_deafen(|| {
        with(|c| {
            if let Some(call) = c.call.as_mut() {
                let deafened = !call.deafened;
                call.set_deafened(deafened);
                if !deafened {
                    call.set_muted(false);
                }
            }
        })
    });

    state.on_send(|| with(Controller::send));
    state.on_draft_edited(|text| with(|c| c.draft_edited(&text)));
    state.on_pick_suggestion(|text| {
        with(|c| {
            let ui = c.ui();
            ui.global::<AppState>().set_draft(text);
            replace(&c.models.suggestions, Vec::new());
        })
    });
    state.on_start_reply(|id| {
        with(|c| {
            if c.editing.take().is_some() {
                c.restore_draft();
            }
            c.replying = Some(i64::from(id));
        })
    });
    state.on_start_edit(|id| with(|c| c.start_edit(i64::from(id))));
    state.on_cancel_compose(|| with(Controller::cancel_compose));
    state.on_attach(|| with(|c| c.attach(false)));
    state.on_remove_draft_image(|index| {
        with(|c| {
            if (index as usize) < c.drafts.len() {
                c.drafts.remove(index as usize);
            }
        })
    });
    state.on_paste_image(|| peek(Controller::paste_image));

    state.on_toggle_reaction(|id, emoji| with(|c| c.toggle_reaction(i64::from(id), &emoji)));
    state.on_delete_message(|id| {
        with(|c| {
            if let Some(key) = c.current {
                c.ask(
                    Confirm::DeleteMessage(key, i64::from(id)),
                    "Delete this message?",
                    "It disappears for everyone. This can't be undone.",
                    "Delete",
                    false,
                );
            }
        })
    });
    state.on_copy_text(|text| {
        with(|c| {
            if platform::copy_text(&text) {
                c.notice("Copied.");
            }
        })
    });
    state.on_open_image(|id, index| with(|c| c.open_image(i64::from(id), index as usize)));
    state.on_save_gif(|media| with(|c| c.save_gif(i64::from(media))));

    state.on_open_emoji(|target| with(|c| c.open_emoji(target)));
    state.on_emoji_search(|query| with(|c| c.fill_emoji(&query)));
    state.on_pick_emoji(|emoji| with(|c| c.pick_emoji(&emoji)));
    state.on_set_skin_tone(|tone| {
        with(|c| {
            c.prefs.skin_tone = tone;
            c.save_prefs();
            c.ui().global::<AppState>().set_skin_tone(tone);
            let query = c.ui().global::<AppState>().get_emoji_query();
            c.fill_emoji(&query);
        })
    });

    state.on_open_gifs(|| with(Controller::open_gifs));
    state.on_gif_search(|query| with(|c| c.search_gifs(&query)));
    state.on_send_gif(|media| with(|c| c.send_gif(i64::from(media))));
    state.on_remove_gif(|id| with(|c| c.remove_gif(i64::from(id))));
    state.on_upload_gif(|| with(|c| c.attach(true)));
    state.on_confirm_save_gif(|| with(Controller::confirm_save_gif));
    state.on_save_image(|| with(Controller::save_image));

    state.on_open_invite(|| {
        with(|c| {
            let ui = c.ui();
            let state = ui.global::<AppState>();
            state.set_invite_link(SharedString::new());
            state.set_overlay("invite".into());
        })
    });
    state.on_create_invite(|| with(Controller::create_invite));
    state.on_copy_invite(|| {
        with(|c| {
            let link = c.ui().global::<AppState>().get_invite_link();
            if platform::copy_text(&link) {
                c.notice("Invite link copied. Paste it to your friends.");
            }
        })
    });

    state.on_open_profile(|id| {
        with(|c| {
            c.profile = Some(i64::from(id));
            c.ui().global::<AppState>().set_overlay("profile".into());
        })
    });
    state.on_message_member(|id| with(|c| c.open_direct(vec![i64::from(id)])));
    state.on_set_role(|id, role| with(|c| c.set_role(i64::from(id), &role)));
    state.on_remove_member(|id, ban| with(|c| c.ask_remove(i64::from(id), ban)));
    state.on_unban(|id| with(|c| c.unban(i64::from(id))));
    state.on_open_new_direct(|| with(Controller::open_new_direct));
    state.on_toggle_choice(|id| with(|c| c.toggle_choice(i64::from(id))));
    state.on_start_direct(|| {
        with(|c| {
            let people = c.choices.clone();
            if people.is_empty() {
                c.notice("Pick at least one person.");
            } else {
                c.open_direct(people);
            }
        })
    });
    state.on_leave_direct(|| with(Controller::ask_leave));

    state.on_confirm(|| with(Controller::confirm));
    state.on_cancel_confirm(|| {
        with(|c| {
            c.confirm = None;
            let back = std::mem::take(&mut c.confirm_from);
            c.ui().global::<AppState>().set_overlay(back);
        })
    });

    state.on_search(|query| with(|c| c.search(&query)));
    state.on_open_result(|channel, _| {
        with(|c| {
            c.select_channel(i64::from(channel));
            if c.ui().window().size().width as f32 / c.ui().window().scale_factor() < 720.0 {
                c.ui().global::<AppState>().set_overlay("".into());
            }
        })
    });

    state.on_open_settings(|| with(|c| c.open_settings("account")));
    state.on_show_settings_page(|page| with(|c| c.open_settings(&page)));
    state.on_change_password(|| with(Controller::change_password));
    state.on_revoke_session(|id| with(|c| c.revoke_session(i64::from(id))));
    state.on_set_default_notify(|mode| with(|c| c.set_default_notify(&mode)));
    state.on_export_account(|| with(Controller::export_account));
    state.on_delete_account(|| {
        with(|c| {
            if let Some(key) = c.current {
                let name = c.current().map(|s| s.name()).unwrap_or_default();
                c.ask(
                    Confirm::DeleteAccount(key),
                    "Delete your account?",
                    &format!(
                        "This erases your account on {name}, with every message, reaction, and image you posted there. Type your password to confirm."
                    ),
                    "Delete my account",
                    true,
                );
            }
        })
    });
    state.on_log_out(|| with(Controller::log_out));

    state.on_open_server_settings(|| with(|c| c.open_server_settings(None)));
    state.on_show_server_page(|page| with(|c| c.open_server_settings(Some(&page))));
    state.on_save_server(|| with(Controller::save_server));
    state.on_revoke_invite(|id| with(|c| c.revoke_invite(i64::from(id))));

    state.on_open_channel_editor(|id| with(|c| c.open_channel_editor(Some(i64::from(id)))));
    state.on_new_channel(|| with(|c| c.open_channel_editor(None)));
    state.on_save_channel(|| with(Controller::save_channel));
    state.on_delete_channel(|| {
        with(|c| {
            if let (Some(key), Some(channel)) = (c.current, c.channel_editor) {
                c.ask(
                    Confirm::DeleteChannel(key, channel),
                    "Delete this channel?",
                    "Every message in it is deleted for everyone. This can't be undone.",
                    "Delete channel",
                    false,
                );
            }
        })
    });
}

/// For screenshots while developing: `CAMPFIRE_APP_PREVIEW=emoji` (or gifs,
/// invite, new-direct, settings:devices, server-settings:invites,
/// profile:2, channel:1, search:pizza, direct) opens that view once
/// connected.
pub fn preview(c: &mut Controller, what: &str) {
    let (view, argument) = what.split_once(':').unwrap_or((what, ""));
    match view {
        "emoji" => c.open_emoji(-1),
        "gifs" => c.open_gifs(),
        "invite" => {
            c.overlay("invite");
            c.create_invite();
        }
        "new-direct" => c.open_new_direct(),
        "settings" => c.open_settings(if argument.is_empty() {
            "account"
        } else {
            argument
        }),
        "server-settings" => c.open_server_settings((!argument.is_empty()).then_some(argument)),
        "profile" => {
            c.profile = argument.parse().ok();
            c.overlay("profile");
        }
        "channel" => c.open_channel_editor(argument.parse().ok()),
        "search" => {
            c.ui()
                .global::<AppState>()
                .set_search_query(argument.into());
            c.overlay("search");
            c.search(argument);
        }
        "direct" => {
            let direct = c
                .current()
                .and_then(|s| s.snapshot.as_ref())
                .and_then(|s| s.channels.iter().find(|ch| ch.kind == ChannelKind::Direct))
                .map(|ch| ch.id);
            if let Some(direct) = direct {
                c.select_channel(direct);
            }
        }
        "menu" => c.overlay("server-menu"),
        "channel-menu" => c.overlay("channel-menu"),
        // A group conversation with everyone else, with its menu open.
        "group" => {
            let others: Vec<i64> = c
                .current()
                .and_then(|s| s.snapshot.as_ref())
                .map(|s| {
                    s.members
                        .iter()
                        .filter(|m| m.id != s.me.id)
                        .map(|m| m.id)
                        .collect()
                })
                .unwrap_or_default();
            c.open_direct(others);
            slint::Timer::single_shot(std::time::Duration::from_millis(1200), || {
                with(|c| c.overlay("channel-menu"))
            });
        }
        // Shortening how long messages are kept asks first.
        "retention" => {
            c.open_server_settings(Some("overview"));
            c.ui()
                .global::<AppState>()
                .set_message_retention("30".into());
            c.save_server();
        }
        "logged-out" => c.log_out(),
        // call:NAME joins the call there; watch:NAME also watches whoever
        // shares. Set CAMPFIRE_CALL_NO_DEVICES to leave the microphone alone.
        // Join the call in #hangout and open the screen picker, even with
        // one screen.
        "share-picker" => {
            preview(c, "call:hangout");
            slint::Timer::single_shot(std::time::Duration::from_millis(1500), || {
                with(Controller::toggle_share_screen)
            });
        }
        // A call in a direct conversation: the strip above its messages.
        "strip" => {
            preview(c, "direct");
            if let Some(channel) = c.current().and_then(|s| s.channel) {
                c.join_call(channel);
            }
        }
        "call" | "watch" => {
            let found = c
                .current()
                .and_then(|s| s.snapshot.as_ref())
                .and_then(|s| s.channels.iter().find(|ch| ch.name == argument))
                .map(|ch| ch.id);
            if let Some(channel) = found {
                c.select_channel(channel);
                c.join_call(channel);
            }
            if view == "watch" {
                slint::Timer::single_shot(std::time::Duration::from_millis(1500), || {
                    with(|c| {
                        let sharer = c.call.as_ref().and_then(|call| {
                            call.participants
                                .iter()
                                .find(|p| p.sharing_screen && p.slot != call.slot)
                                .map(|p| p.slot)
                        });
                        c.watch_screen(sharer);
                    })
                });
            }
        }
        "open" => {
            let found = c
                .current()
                .and_then(|s| s.snapshot.as_ref())
                .and_then(|s| s.channels.iter().find(|ch| ch.name == argument))
                .map(|ch| ch.id);
            if let Some(channel) = found {
                c.select_channel(channel);
            }
        }
        _ => {}
    }
}

/// For trying the keyboard while developing: types `keys` into the window,
/// with `<esc>`, `<tab>`, `<enter>` and `<space>` for those keys.
pub fn press_keys(ui: &AppWindow, keys: &str) {
    use slint::platform::{Key, WindowEvent};
    let mut rest = keys;
    while let Some(c) = rest.chars().next() {
        let (text, len): (SharedString, usize) = [
            ("<esc>", Key::Escape),
            ("<tab>", Key::Tab),
            ("<enter>", Key::Return),
            ("<space>", Key::Space),
        ]
        .into_iter()
        .find(|(name, _)| rest.starts_with(name))
        .map_or_else(
            || (c.to_string().into(), c.len_utf8()),
            |(name, key)| (key.into(), name.len()),
        );
        rest = &rest[len..];
        let window = ui.window();
        window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        window.dispatch_event(WindowEvent::KeyReleased { text });
    }
}

/// Run a request with the current server's client, then apply the result.
/// The person may have switched servers by the time the answer comes; the
/// form with a third name gives the server the request went to, for answers
/// that belong to it.
macro_rules! call {
    ($c:expr, |$client:ident| $request:expr, |$ctl:ident, $result:ident| $apply:expr) => {
        call!($c, |$client| $request, |$ctl, $result, _asked| $apply)
    };
    ($c:expr, |$client:ident| $request:expr, |$ctl:ident, $result:ident, $key:ident| $apply:expr) => {{
        let found = $c
            .current
            .and_then(|key| Some((key, $c.server(key)?.client.clone()?)));
        if let Some(($key, $client)) = found {
            $c.spawn(async move {
                let $result = $request.await;
                move |$ctl: &mut Controller| $apply
            });
        } else {
            $c.notice("Not connected right now.");
        }
    }};
}

impl Controller {
    /// An invite link opened from outside the app, or "show" to come to the
    /// front.
    pub fn open_link(&mut self, link: &str) {
        let ui = self.ui();
        if ui.window().is_minimized() {
            ui.window().set_minimized(false);
        }
        if link == "show" {
            return;
        }
        let invite = match link.trim().parse::<InviteLink>() {
            Ok(invite) => invite,
            Err(error) => {
                self.notice(worker::invite_problem(&error));
                return;
            }
        };
        let known = self
            .servers
            .iter()
            .find(|s| s.address == invite.server && s.saved.is_some())
            .map(|s| (s.key, s.name()));
        if let Some((key, name)) = known {
            self.select_server(key);
            ui.global::<AppState>().set_screen("chat".into());
            self.notice(format!("You're already in {name}."));
            return;
        }
        let state = ui.global::<AppState>();
        state.set_join_link(invite.to_string().into());
        state.set_login_mode(false);
        state.set_join_error(SharedString::new());
        state.set_can_cancel_join(!self.servers.is_empty());
        state.set_screen("join".into());
    }

    /// The system Back button: close what's open, then go from a
    /// conversation back to the list, then go to the background. The app
    /// keeps running there, calls included.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub fn back(&mut self) {
        let ui = self.ui();
        let state = ui.global::<AppState>();
        let window = ui.window();
        let narrow = (window.size().width as f32) / window.scale_factor() < 720.0;
        if state.get_overlay() != "" {
            state.set_overlay("".into());
        } else if state.get_watching_screen() {
            self.watch_screen(None);
        } else if state.get_screen() == "join" && state.get_can_cancel_join() {
            state.set_screen("chat".into());
        } else if state.get_screen() == "chat" && narrow && state.get_pane() == "chat" {
            state.set_pane("nav".into());
        } else {
            platform::move_to_back();
        }
    }

    fn overlay(&self, name: &str) {
        self.ui().global::<AppState>().set_overlay(name.into());
    }

    fn client(&self) -> Option<Arc<Client>> {
        self.current().and_then(|s| s.client.clone())
    }

    // ----- Joining and servers -----

    fn show_join(&mut self) {
        let ui = self.ui();
        let state = ui.global::<AppState>();
        state.set_join_error(SharedString::new());
        state.set_can_cancel_join(!self.servers.is_empty());
        state.set_screen("join".into());
    }

    fn paste_link(&mut self) {
        match platform::paste_text() {
            Some(text) if text.trim().starts_with("campfire://") => {
                self.ui()
                    .global::<AppState>()
                    .set_join_link(text.trim().into());
            }
            Some(_) => self.notice("The clipboard doesn't hold a Campfire invite link."),
            None => {
                self.notice("Couldn't read the clipboard; paste the link into the box instead.")
            }
        }
    }

    fn join(&mut self) {
        let ui = self.ui();
        let state = ui.global::<AppState>();
        let link = state.get_join_link();
        let invite: InviteLink = match link.trim().parse() {
            Ok(invite) => invite,
            Err(error) => {
                state.set_join_error(worker::invite_problem(&error).into());
                return;
            }
        };
        let username = state.get_join_username().trim().to_owned();
        let password = state.get_join_password().to_string();
        let login = state.get_login_mode();
        if !login {
            if let Err(error) = validate::username(&username) {
                state.set_join_error(error.0.into());
                return;
            }
            if let Err(error) = validate::password(&password) {
                state.set_join_error(error.0.into());
                return;
            }
        }
        let auth = if login {
            Auth::Login { username, password }
        } else {
            Auth::Register {
                invite: invite.clone(),
                username,
                password,
            }
        };
        state.set_join_error(SharedString::new());
        state.set_join_busy(true);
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
        // The bar stays, saying so, until the server answers.
        server.relogging = true;
        server.status = "Logging in…".into();
    }

    pub fn select_server(&mut self, key: ServerKey) {
        self.stash_draft();
        self.current = Some(key);
        self.after_switch();
        // Results from another server's search would open the wrong thing.
        self.search_seq += 1;
        replace(&self.models.search, Vec::new());
        let ui = self.ui();
        let state = ui.global::<AppState>();
        state.set_search_status(SharedString::new());
        state.set_searching(false);
        if let Some(channel) = self.current().and_then(|s| s.channel) {
            self.open_marker(key, channel);
        }
        self.ensure_history();
    }

    pub fn select_channel(&mut self, channel: i64) {
        let Some(key) = self.current else { return };
        self.stash_draft();
        if let Some(server) = self.server_mut(key) {
            server.channel = Some(channel);
        }
        self.after_switch();
        self.open_marker(key, channel);
        self.ensure_history();
        let ui = self.ui();
        let state = ui.global::<AppState>();
        state.set_pane("chat".into());
        if state.get_overlay() == "server-menu" {
            state.set_overlay("".into());
        }
    }

    /// Keep what was being typed in the conversation being left. While
    /// editing, the box holds the message being edited, and what was typed
    /// before is already kept.
    fn stash_draft(&mut self) {
        if self.editing.is_some() {
            return;
        }
        let Some((key, channel)) = self.current.zip(self.current().and_then(|s| s.channel)) else {
            return;
        };
        let draft = self.ui().global::<AppState>().get_draft().to_string();
        if draft.is_empty() {
            self.draft_texts.remove(&(key, channel));
        } else {
            self.draft_texts.insert((key, channel), draft);
        }
    }

    /// Put back what was being typed before editing a message.
    fn restore_draft(&mut self) {
        let kept = self
            .current
            .zip(self.current().and_then(|s| s.channel))
            .and_then(|pair| self.draft_texts.get(&pair).cloned())
            .unwrap_or_default();
        self.ui().global::<AppState>().set_draft(kept.into());
    }

    fn after_switch(&mut self) {
        self.replying = None;
        self.editing = None;
        self.drafts.clear();
        let restored = self
            .current
            .zip(self.current().and_then(|s| s.channel))
            .and_then(|pair| self.draft_texts.get(&pair).cloned())
            .unwrap_or_default();
        let ui = self.ui();
        let state = ui.global::<AppState>();
        state.set_draft(restored.into());
        replace(&self.models.suggestions, Vec::new());
    }

    fn ensure_history(&mut self) {
        let Some(server) = self.current() else { return };
        if let Some(channel) = server.channel
            && !server.messages.contains_key(&channel)
        {
            let key = server.key;
            self.request_history(key, channel, None);
        }
    }

    fn load_older(&mut self) {
        let Some(server) = self.current() else { return };
        let Some(channel) = server.channel else {
            return;
        };
        if server.complete.contains(&channel) {
            return;
        }
        let before = server
            .messages
            .get(&channel)
            .and_then(|list| list.first())
            .map(|m| m.id);
        if before.is_some() {
            let key = server.key;
            self.request_history(key, channel, before);
        }
    }

    /// The newest message is on screen: tell the server it's been read,
    /// if the window is in front. Returns whether anything changed.
    fn at_bottom(&mut self) -> bool {
        if !self.window_active() {
            return false;
        }
        let Some(server) = self.current_mut() else {
            return false;
        };
        let Some(channel) = server.channel else {
            return false;
        };
        let Some(newest) = server
            .messages
            .get(&channel)
            .and_then(|list| list.last())
            .map(|m| m.id)
        else {
            return false;
        };
        let Some(state) = server.state_mut(channel) else {
            return false;
        };
        if state.last_read >= newest && state.unread == 0 {
            return false;
        }
        state.last_read = state.last_read.max(newest);
        state.unread = 0;
        state.mentions = 0;
        if let Some(client) = server.client.clone() {
            self.runtime.spawn(async move {
                let _ = client.mark_read(channel, newest).await;
            });
        }
        true
    }

    fn toggle_mute(&mut self) {
        let Some(server) = self.current() else { return };
        let Some(channel) = server.channel else {
            return;
        };
        let muted = server.notify_mode(channel) == NotifyMode::Nothing
            && server
                .snapshot
                .as_ref()
                .and_then(|s| s.states.iter().find(|st| st.channel == channel))
                .is_some_and(|st| st.notify.is_some());
        let mode = if muted {
            None
        } else {
            Some(NotifyMode::Nothing)
        };
        call!(
            self,
            |client| client.set_notify(Some(channel), mode),
            |c, result| {
                match result {
                    Ok(()) => c.notice(if mode.is_some() {
                        "Notifications silenced. Unread messages still show, but nothing pops up."
                    } else {
                        "Notifications are back on."
                    }),
                    Err(error) => c.notice(describe(&error)),
                }
            }
        );
    }

    fn ask_forget(&mut self) {
        let Some(key) = self.current else { return };
        let name = self.current().map(|s| s.name()).unwrap_or_default();
        self.ask(
            Confirm::Forget(key),
            &format!("Remove {name} from your list?"),
            "You'll be logged out here and the server disappears from your list. Your account and messages stay on the server; any invite link to it brings it back.",
            "Remove from my list",
            false,
        );
    }

    // ----- Writing -----

    fn draft_edited(&mut self, draft: &str) {
        let names: Vec<String> = self
            .current()
            .and_then(|s| s.snapshot.as_ref())
            .map(|s| {
                s.members
                    .iter()
                    .filter(|m| m.status == MemberStatus::Active)
                    .map(|m| m.username.clone())
                    .collect()
            })
            .unwrap_or_default();
        let suggestions: Vec<SuggestionItem> =
            emoji::suggestions(draft, &names, self.prefs.skin_tone)
                .into_iter()
                .map(|s| SuggestionItem {
                    label: s.label.into(),
                    detail: s.detail.into(),
                    insert: s.replacement.into(),
                    emoji: s.emoji,
                })
                .collect();
        replace(&self.models.suggestions, suggestions);

        let due = self
            .last_typing
            .is_none_or(|at| at.elapsed() >= TYPING_EVERY);
        if !draft.trim().is_empty()
            && due
            && self.editing.is_none()
            && let Some(server) = self.current()
            && let (Some(client), Some(channel)) = (server.client.clone(), server.channel)
        {
            self.last_typing = Some(Instant::now());
            self.runtime.spawn(async move {
                let _ = client.typing(channel).await;
            });
        }
    }

    fn start_edit(&mut self, id: i64) {
        let body = self
            .current()
            .and_then(|s| s.messages.get(&s.channel?))
            .and_then(|list| list.iter().find(|m| m.id == id))
            .map(|m| m.body.clone());
        let Some(body) = body else { return };
        self.stash_draft();
        self.replying = None;
        self.editing = Some(id);
        self.ui().global::<AppState>().set_draft(body.into());
    }

    fn cancel_compose(&mut self) {
        if self.editing.take().is_some() {
            self.restore_draft();
        }
        self.replying = None;
        replace(&self.models.suggestions, Vec::new());
    }

    fn send(&mut self) {
        let ui = self.ui();
        let state = ui.global::<AppState>();
        let text = emoji::expand(&state.get_draft());
        let Some(server) = self.current() else { return };
        let (Some(client), Some(channel)) = (server.client.clone(), server.channel) else {
            self.notice("Not connected yet.");
            return;
        };
        if let Some(id) = self.editing {
            let body = match validate::message_body(&text, true) {
                Ok(body) => body,
                Err(error) => {
                    self.notice(error.0);
                    return;
                }
            };
            self.editing = None;
            self.restore_draft();
            self.spawn(async move {
                let result = client.edit_message(id, &body).await;
                move |c: &mut Controller| {
                    if let Err(error) = result {
                        c.notice(format!("Couldn't save the edit: {}", describe(&error)));
                    }
                }
            });
            return;
        }
        if self
            .drafts
            .iter()
            .any(|d| matches!(d.state, DraftState::Uploading))
        {
            self.notice("Wait a moment: images are still uploading.");
            return;
        }
        let here = self.current;
        let attachments: Vec<i64> = self
            .drafts
            .iter()
            .filter(|d| Some(d.key) == here && d.channel == channel)
            .filter_map(|d| match &d.state {
                DraftState::Ready(attachment) => Some(attachment.id),
                _ => None,
            })
            .collect();
        let body = match validate::message_body(&text, !attachments.is_empty()) {
            Ok(body) => body,
            Err(error) => {
                if !text.trim().is_empty() || !attachments.is_empty() {
                    self.notice(error.0);
                }
                return;
            }
        };
        let reply = self.replying.take();
        self.drafts.clear();
        self.last_typing = None;
        state.set_draft(SharedString::new());
        replace(&self.models.suggestions, Vec::new());
        if let Some(key) = self.current {
            self.draft_texts.remove(&(key, channel));
        }
        self.spawn(async move {
            let result = client
                .send_message(channel, &body, reply, attachments)
                .await;
            move |c: &mut Controller| {
                if let Err(error) = result {
                    let ui = c.ui();
                    let state = ui.global::<AppState>();
                    if state.get_draft().is_empty() {
                        state.set_draft(body.into());
                    }
                    c.notice(format!("Message not sent: {}", describe(&error)));
                }
            }
        });
    }

    /// Pick an image (or a GIF for the library) and upload it.
    fn attach(&mut self, for_library: bool) {
        let Some(client) = self.client() else {
            self.notice("Not connected right now.");
            return;
        };
        if for_library {
            self.overlay("");
        }
        let key = self.current;
        self.spawn(async move {
            let picked = platform::pick_image(for_library).await;
            move |c: &mut Controller| {
                let Some(picked) = picked else { return };
                // The upload goes to the server the picker was opened for.
                if c.current != key {
                    c.notice("The image wasn't added: you switched servers.");
                    return;
                }
                c.upload(client, picked.name, picked.bytes, for_library);
            }
        });
    }

    /// Paste an image from the clipboard, if it holds one.
    fn paste_image(&mut self) -> bool {
        let Some((width, height, rgba)) = platform::paste_image() else {
            return false;
        };
        let Some(client) = self.client() else {
            return false;
        };
        self.spawn(async move {
            let png = media::in_background(move || media::encode_png(width, height, rgba))
                .await
                .flatten();
            move |c: &mut Controller| match png {
                Some(png) => c.upload(client, "pasted image.png".into(), png, false),
                None => c.notice("Couldn't paste that image."),
            }
        });
        true
    }

    /// Make a preview of a picked image, then upload it.
    fn upload(&mut self, client: Arc<Client>, name: String, bytes: Vec<u8>, for_library: bool) {
        if bytes.len() as u64 > campfire_client::proto::UPLOAD_MAX_BYTES {
            self.notice("That file is too big; images can be at most 16 MB.");
            return;
        }
        let Some(key) = self.current else { return };
        self.spawn(async move {
            let decoded = media::in_background(move || {
                let preview = media::decode_still(&bytes, Some(160));
                (bytes, preview)
            })
            .await;
            move |c: &mut Controller| {
                let Some((bytes, Some(preview))) = decoded else {
                    c.notice(
                        "That doesn't look like an image Campfire can share (PNG, JPEG, GIF, or WebP).",
                    );
                    return;
                };
                if c.current != Some(key) {
                    c.notice("The image wasn't added: you switched servers.");
                    return;
                }
                c.start_upload(client, name, bytes, Image::from_rgba8(preview), for_library);
            }
        });
    }

    fn start_upload(
        &mut self,
        client: Arc<Client>,
        name: String,
        bytes: Vec<u8>,
        preview: Image,
        for_library: bool,
    ) {
        if for_library {
            let ui = self.ui();
            let state = ui.global::<AppState>();
            state.set_save_gif_preview(preview);
            state.set_save_gif_preview_name(name.clone().into());
            state.set_gif_tags(SharedString::new());
            self.pending_gif = None;
            self.overlay("save-gif");
            self.notice("Uploading…");
            self.spawn(async move {
                let result = client.upload(&name, &bytes).await;
                move |c: &mut Controller| match result {
                    Ok(attachment) if attachment.kind == MediaKind::Animation => {
                        c.pending_gif = Some(attachment.id);
                    }
                    Ok(_) => {
                        c.overlay("");
                        c.notice("Only animated GIFs go in the library. You can still send it as an image.");
                    }
                    Err(error) => {
                        c.overlay("");
                        c.notice(format!("Upload failed: {}", describe(&error)));
                    }
                }
            });
            return;
        }
        let (Some(key), Some(channel)) = (self.current, self.current().and_then(|s| s.channel))
        else {
            return;
        };
        let id = self.next_draft;
        self.next_draft += 1;
        self.drafts.push(DraftPicture {
            id,
            key,
            channel,
            name: name.clone(),
            preview,
            state: DraftState::Uploading,
        });
        self.spawn(async move {
            let result = client.upload(&name, &bytes).await;
            move |c: &mut Controller| {
                // Removed, sent, or left behind in another conversation.
                let Some(draft) = c.drafts.iter_mut().find(|d| d.id == id) else {
                    return;
                };
                match result {
                    Ok(attachment) => draft.state = DraftState::Ready(attachment),
                    Err(error) => {
                        draft.state = DraftState::Failed;
                        c.notice(format!("Upload failed: {}", describe(&error)));
                    }
                }
            }
        });
    }

    // ----- Reactions and emoji -----

    fn toggle_reaction(&mut self, id: i64, emoji_text: &str) {
        let Some(server) = self.current() else { return };
        let me = server.me();
        let mine = server
            .messages
            .get(&server.channel.unwrap_or_default())
            .and_then(|list| list.iter().find(|m| m.id == id))
            .and_then(|m| m.reactions.iter().find(|r| r.emoji == emoji_text))
            .is_some_and(|r| me.is_some_and(|me| r.users.contains(&me)));
        let emoji_owned = emoji_text.to_owned();
        if !mine {
            emoji::remember(&mut self.prefs.recent_emoji, emoji_text);
            self.save_prefs();
            self.fill_quick();
        }
        call!(
            self,
            |client| client.react(id, &emoji_owned, !mine),
            |c, result| {
                if let Err(error) = result {
                    c.notice(describe(&error));
                }
            }
        );
    }

    pub fn fill_quick(&mut self) {
        let quick: Vec<EmojiCell> = emoji::quick(&self.prefs.recent_emoji)
            .into_iter()
            .map(|e| EmojiCell {
                name: emojis::get(&e).map_or("", |e| e.name()).into(),
                emoji: e.into(),
            })
            .collect();
        replace(&self.models.quick, quick);
    }

    fn open_emoji(&mut self, target: i32) {
        let ui = self.ui();
        let state = ui.global::<AppState>();
        state.set_emoji_target(target);
        state.set_emoji_query(SharedString::new());
        self.fill_emoji("");
        state.set_overlay("emoji".into());
    }

    fn fill_emoji(&mut self, query: &str) {
        let sections = if query.trim().is_empty() {
            emoji::sections(&self.prefs.recent_emoji, self.prefs.skin_tone)
        } else {
            emoji::search(query, self.prefs.skin_tone)
        };
        let mut rows = Vec::new();
        for section in sections {
            for (index, chunk) in section.emoji.chunks(emoji::COLUMNS).enumerate() {
                let cells: Vec<EmojiCell> = chunk
                    .iter()
                    .map(|(emoji, name)| EmojiCell {
                        emoji: emoji.clone().into(),
                        name: name.clone().into(),
                    })
                    .collect();
                rows.push(EmojiRow {
                    header: if index == 0 {
                        section.header.clone().into()
                    } else {
                        SharedString::new()
                    },
                    cells: ModelRc::new(VecModel::from(cells)),
                });
            }
        }
        self.models.emoji.set_vec(rows);
    }

    fn pick_emoji(&mut self, chosen: &str) {
        emoji::remember(&mut self.prefs.recent_emoji, chosen);
        self.save_prefs();
        self.fill_quick();
        let ui = self.ui();
        let state = ui.global::<AppState>();
        let target = state.get_emoji_target();
        state.set_overlay("".into());
        if target >= 0 {
            self.toggle_reaction(i64::from(target), chosen);
        } else {
            let mut draft = state.get_draft().to_string();
            draft.push_str(chosen);
            state.set_draft(draft.into());
        }
    }

    // ----- Pictures and GIFs -----

    fn open_image(&mut self, message: i64, index: usize) {
        let Some(key) = self.current else { return };
        let attachment = self
            .current()
            .and_then(|s| s.messages.get(&s.channel?))
            .and_then(|list| list.iter().find(|m| m.id == message))
            .and_then(|m| m.attachments.get(index).cloned());
        let Some(attachment) = attachment else { return };
        let ui = self.ui();
        let state = ui.global::<AppState>();
        state.set_viewer_name(attachment.name.clone().into());
        // Show the preview at once, then the full image.
        let preview = match self.media.get(&(key, attachment.id, true)) {
            Some(MediaState::Still(image)) => image.clone(),
            _ => match self.media.get(&(key, attachment.id, false)) {
                Some(MediaState::Animated(frames)) => frames[0].0.clone(),
                _ => Image::default(),
            },
        };
        state.set_viewer_image(preview);
        state.set_overlay("image".into());
        self.viewing = Some((key, attachment.clone()));
        let id = attachment.id;
        call!(
            self,
            |client| async move {
                let bytes = client.download(id, false).await.ok()?;
                media::in_background(move || media::decode_still(&bytes, Some(4096)))
                    .await
                    .flatten()
            },
            |c, pixels| {
                if let Some(pixels) = pixels
                    && c.viewing
                        .as_ref()
                        .is_some_and(|(viewed, a)| *viewed == key && a.id == id)
                {
                    c.ui()
                        .global::<AppState>()
                        .set_viewer_image(Image::from_rgba8(pixels));
                }
            }
        );
    }

    fn save_image(&mut self) {
        let Some((key, attachment)) = self.viewing.clone() else {
            return;
        };
        let Some(client) = self.server(key).and_then(|s| s.client.clone()) else {
            self.notice("Not connected right now.");
            return;
        };
        self.spawn(async move {
            let saved = match client.download(attachment.id, false).await {
                Ok(bytes) => platform::save_file(&attachment.name, bytes).await,
                Err(_) => None,
            };
            move |c: &mut Controller| {
                if let Some(path) = saved {
                    c.notice(format!("Saved to {path}"));
                }
            }
        });
    }

    fn open_gifs(&mut self) {
        let ui = self.ui();
        let state = ui.global::<AppState>();
        state.set_gif_query(SharedString::new());
        state.set_overlay("gifs".into());
        // Another server's library may still be here.
        self.gifs.clear();
        self.search_gifs("");
    }

    fn search_gifs(&mut self, query: &str) {
        self.gif_search += 1;
        let ticket = self.gif_search;
        self.ui().global::<AppState>().set_gifs_loading(true);
        let query = query.to_owned();
        call!(
            self,
            |client| client.search_gifs(&query),
            |c, result, key| {
                if ticket != c.gif_search || c.current != Some(key) {
                    return;
                }
                c.ui().global::<AppState>().set_gifs_loading(false);
                match result {
                    Ok(gifs) => {
                        c.gifs = gifs;
                        c.load_gif_thumbnails();
                    }
                    Err(error) => c.notice(describe(&error)),
                }
            }
        );
    }

    fn send_gif(&mut self, media_id: i64) {
        let Some(server) = self.current() else { return };
        let (Some(client), Some(channel)) = (server.client.clone(), server.channel) else {
            return;
        };
        let reply = self.replying.take();
        self.overlay("");
        self.spawn(async move {
            let result = client
                .send_message(channel, "", reply, vec![media_id])
                .await;
            move |c: &mut Controller| {
                if let Err(error) = result {
                    c.notice(format!("GIF not sent: {}", describe(&error)));
                }
            }
        });
    }

    fn remove_gif(&mut self, id: i64) {
        let Some(key) = self.current else { return };
        self.ask(
            Confirm::RemoveGif(key, id),
            "Remove this GIF from the library?",
            "It's taken out of the library for everyone here. Messages that already show it keep it.",
            "Remove GIF",
            false,
        );
    }

    fn save_gif(&mut self, media_id: i64) {
        let Some(key) = self.current else { return };
        let preview = match self.media.get(&(key, media_id, false)) {
            Some(MediaState::Animated(frames)) => frames[0].0.clone(),
            Some(MediaState::Still(image)) => image.clone(),
            _ => Image::default(),
        };
        let ui = self.ui();
        let state = ui.global::<AppState>();
        state.set_save_gif_preview(preview);
        state.set_gif_tags(SharedString::new());
        self.pending_gif = Some(media_id);
        state.set_overlay("save-gif".into());
    }

    fn confirm_save_gif(&mut self) {
        let Some(media_id) = self.pending_gif else {
            self.notice("Still uploading; try again in a moment.");
            return;
        };
        let tags = self.ui().global::<AppState>().get_gif_tags().to_string();
        if let Err(error) = validate::gif_tags(std::slice::from_ref(&tags)) {
            self.notice(error.0);
            return;
        }
        self.overlay("");
        self.pending_gif = None;
        call!(
            self,
            |client| client.add_gif(media_id, vec![tags]),
            |c, result| match result {
                Ok(_) => c.notice("Saved to the GIF library. Everyone here can use it now."),
                Err(error) => c.notice(describe(&error)),
            }
        );
    }

    // ----- Invites and people -----

    fn create_invite(&mut self) {
        let Some(server) = self.current() else { return };
        let address = server.address.clone();
        let ui = self.ui();
        let state = ui.global::<AppState>();
        if state.get_invite_busy() {
            return;
        }
        if self.client().is_none() {
            self.notice("Not connected right now.");
            return;
        }
        let uses = state.get_invite_uses().clamp(1, 100) as u32;
        let hours = state.get_invite_hours().clamp(1, 720) as u64;
        state.set_invite_busy(true);
        call!(
            self,
            |client| client.create_invite(&address, uses, Duration::from_secs(hours * 3_600)),
            |c, result, key| {
                let ui = c.ui();
                let state = ui.global::<AppState>();
                state.set_invite_busy(false);
                match result {
                    Ok(_) if c.current != Some(key) => {}
                    Ok(link) => {
                        let link = link.to_string();
                        if let Some(pixels) = media::qr(&link) {
                            state.set_invite_qr(Image::from_rgba8_premultiplied(pixels));
                        }
                        state.set_invite_link(link.into());
                        if state.get_server_page() == "invites" {
                            c.load_invites();
                        }
                    }
                    Err(error) => c.notice(describe(&error)),
                }
            }
        );
    }

    fn open_direct(&mut self, people: Vec<i64>) {
        self.overlay("");
        call!(
            self,
            |client| client.open_direct(people),
            |c, result, key| match result {
                Ok(channel) => {
                    if let Some(server) = c.server_mut(key)
                        && let Some(snapshot) = &mut server.snapshot
                        && !snapshot.channels.iter().any(|ch| ch.id == channel.id)
                    {
                        snapshot.states.push(campfire_client::proto::ChannelState {
                            channel: channel.id,
                            last_message: 0,
                            last_read: 0,
                            unread: 0,
                            mentions: 0,
                            notify: None,
                        });
                        snapshot.channels.push(channel.clone());
                    }
                    if c.current == Some(key) {
                        c.select_channel(channel.id);
                    }
                }
                Err(error) => c.notice(describe(&error)),
            }
        );
    }

    fn open_new_direct(&mut self) {
        self.choices.clear();
        self.fill_choices();
        self.overlay("new-direct");
    }

    fn toggle_choice(&mut self, id: i64) {
        if let Some(at) = self.choices.iter().position(|c| *c == id) {
            self.choices.remove(at);
        } else if self.choices.len() < campfire_client::proto::DIRECT_MAX_MEMBERS - 1 {
            self.choices.push(id);
        } else {
            self.notice("A group can have up to ten people, including you.");
        }
        self.fill_choices();
    }

    fn fill_choices(&mut self) {
        let Some(snapshot) = self.current().and_then(|s| s.snapshot.as_ref()) else {
            return;
        };
        let mut people: Vec<ChoiceItem> = snapshot
            .members
            .iter()
            .filter(|m| m.status == MemberStatus::Active && m.id != snapshot.me.id)
            .map(|m| ChoiceItem {
                id: m.id as i32,
                label: m.username.clone().into(),
                initials: text::initials(&m.username).into(),
                tone: text::tone(&m.username),
                selected: self.choices.contains(&m.id),
            })
            .collect();
        people.sort_by_key(|p| p.label.to_lowercase());
        replace(&self.models.choices, people);
    }

    fn set_role(&mut self, id: i64, label: &str) {
        let role = match label {
            "Admin" => Role::Admin,
            "Moderator" => Role::Moderator,
            _ => Role::Member,
        };
        call!(
            self,
            |client| client.set_role(id, role),
            |c, result| match result {
                Ok(()) => c.notice("Role changed."),
                Err(error) => c.notice(describe(&error)),
            }
        );
    }

    fn ask_remove(&mut self, id: i64, ban: bool) {
        let Some(key) = self.current else { return };
        let name = self
            .current()
            .map(|s| s.username(Some(id)))
            .unwrap_or_default();
        if ban {
            self.ask(
                Confirm::RemoveMember(key, id, true),
                &format!("Ban {name}?"),
                &format!("{name} is logged out everywhere and can't come back, even with a new invite, until a moderator lifts the ban. Their messages stay."),
                "Ban",
                false,
            );
        } else {
            self.ask(
                Confirm::RemoveMember(key, id, false),
                &format!("Remove {name}?"),
                &format!("{name} is logged out everywhere. Their messages stay, and they can come back if someone sends them a new invite."),
                "Remove",
                false,
            );
        }
    }

    fn unban(&mut self, id: i64) {
        call!(self, |client| client.unban(id), |c, result| match result {
            Ok(()) => c.notice("Ban lifted. They can rejoin with a new invite."),
            Err(error) => c.notice(describe(&error)),
        });
    }

    fn ask_leave(&mut self) {
        let Some(key) = self.current else { return };
        let Some(channel) = self.current().and_then(|s| s.channel) else {
            return;
        };
        self.ask(
            Confirm::LeaveDirect(key, channel),
            "Leave this conversation?",
            "It disappears from your list and you won't get its new messages. To come back, someone has to start a new conversation with you.",
            "Leave conversation",
            false,
        );
    }

    // ----- Confirmation -----

    pub fn ask(&mut self, action: Confirm, title: &str, text: &str, label: &str, password: bool) {
        self.confirm = Some(action);
        let ui = self.ui();
        let state = ui.global::<AppState>();
        // Cancelling goes back to the dialog it was asked from; menus just
        // close.
        let from = state.get_overlay();
        self.confirm_from = if from.ends_with("-menu") || from == "confirm" {
            SharedString::new()
        } else {
            from
        };
        state.set_confirm_title(title.into());
        state.set_confirm_text(text.into());
        state.set_confirm_label(label.into());
        state.set_confirm_input(SharedString::new());
        state.set_confirm_needs_password(password);
        state.set_settings_error(SharedString::new());
        state.set_overlay("confirm".into());
    }

    fn confirm(&mut self) {
        let Some(action) = self.confirm.take() else {
            return;
        };
        let ui = self.ui();
        let state = ui.global::<AppState>();
        let password = state.get_confirm_input().to_string();
        let from = std::mem::take(&mut self.confirm_from);
        // Back to the settings or library it came from; other dialogs are
        // done with.
        state.set_overlay(
            if matches!(action, Confirm::SaveServer(..) | Confirm::RemoveGif(..)) {
                from
            } else {
                SharedString::new()
            },
        );
        let client_of =
            |c: &Controller, key: ServerKey| c.server(key).and_then(|s| s.client.clone());
        match action {
            Confirm::DeleteMessage(key, id) => {
                if let Some(client) = client_of(self, key) {
                    self.spawn(async move {
                        let result = client.delete_message(id).await;
                        move |c: &mut Controller| {
                            if let Err(error) = result {
                                c.notice(describe(&error));
                            }
                        }
                    });
                }
            }
            Confirm::RemoveMember(key, id, ban) => {
                if let Some(client) = client_of(self, key) {
                    self.spawn(async move {
                        let result = client.remove_member(id, ban).await;
                        move |c: &mut Controller| match result {
                            Ok(()) => {
                                c.overlay("");
                                c.notice(if ban { "Banned." } else { "Removed." });
                            }
                            Err(error) => c.notice(describe(&error)),
                        }
                    });
                }
            }
            Confirm::DeleteChannel(key, channel) => {
                if let Some(client) = client_of(self, key) {
                    self.spawn(async move {
                        let result = client.delete_channel(channel).await;
                        move |c: &mut Controller| match result {
                            Ok(()) => c.notice("Channel deleted."),
                            Err(error) => c.notice(describe(&error)),
                        }
                    });
                }
            }
            Confirm::DeleteAccount(key) => {
                if let Some(client) = client_of(self, key) {
                    self.spawn(async move {
                        let result = client.delete_account(&password).await;
                        move |c: &mut Controller| match result {
                            Ok(()) => {
                                c.forget(key);
                                c.notice("Your account was deleted.");
                            }
                            Err(error) => c.notice(describe(&error)),
                        }
                    });
                }
            }
            Confirm::LeaveDirect(key, channel) => {
                if let Some(client) = client_of(self, key) {
                    self.spawn(async move {
                        let result = client.leave_direct(channel).await;
                        move |c: &mut Controller| {
                            if let Err(error) = result {
                                c.notice(describe(&error));
                            }
                        }
                    });
                }
            }
            Confirm::SaveServer(key, changes) => {
                if let Some(client) = client_of(self, key) {
                    self.send_server_changes(client, changes);
                }
            }
            Confirm::RemoveGif(key, id) => {
                if let Some(client) = client_of(self, key) {
                    self.spawn(async move {
                        let result = client.remove_gif(id).await;
                        move |c: &mut Controller| match result {
                            Ok(()) => {
                                if c.current == Some(key) {
                                    c.gifs.retain(|gif| gif.id != id);
                                }
                                c.notice("Removed from the library.");
                            }
                            Err(error) => c.notice(describe(&error)),
                        }
                    });
                }
            }
            Confirm::Forget(key) => {
                if let Some(client) = client_of(self, key) {
                    self.runtime.spawn(async move {
                        let _ = client.logout().await;
                    });
                }
                self.forget(key);
            }
        }
    }

    /// Drop a server from this app.
    fn forget(&mut self, key: ServerKey) {
        self.end_call_on(key);
        if let Some(server) = self.server(key) {
            server.task.abort();
        }
        self.servers.retain(|s| s.key != key);
        self.persist();
        if self.current == Some(key) {
            self.current = self.servers.first().map(|s| s.key);
            self.after_switch();
        }
        if self.servers.is_empty() {
            self.show_join();
            self.ui().global::<AppState>().set_can_cancel_join(false);
        }
    }

    // ----- Search -----

    fn search(&mut self, query: &str) {
        let query = query.trim().to_owned();
        if query.is_empty() {
            return;
        }
        self.search_seq += 1;
        let ticket = self.search_seq;
        let ui = self.ui();
        let state = ui.global::<AppState>();
        state.set_searching(true);
        call!(
            self,
            |client| client.search(&query, None, None),
            |c, result, key| {
                if ticket != c.search_seq || c.current != Some(key) {
                    return;
                }
                let ui = c.ui();
                let state = ui.global::<AppState>();
                state.set_searching(false);
                match result {
                    Ok(found) => {
                        let Some(server) = c.current() else { return };
                        let channels = server.snapshot.as_ref().map(|s| &s.channels);
                        let items: Vec<SearchItem> = found
                            .iter()
                            .map(|m| {
                                let author = server.username(m.author);
                                let place = channels
                                    .and_then(|list| list.iter().find(|ch| ch.id == m.channel))
                                    .map(|ch| {
                                        if ch.kind == ChannelKind::Direct {
                                            "Direct message".to_string()
                                        } else {
                                            format!("#{}", ch.name)
                                        }
                                    })
                                    .unwrap_or_default();
                                SearchItem {
                                    id: m.id as i32,
                                    channel_id: m.channel as i32,
                                    place: place.into(),
                                    initials: text::initials(&author).into(),
                                    tone: text::tone(&author),
                                    author: author.into(),
                                    time: text::moment(m.created_at).into(),
                                    body: if m.body.is_empty() {
                                        "(image)".into()
                                    } else {
                                        text::plain(&m.body).into()
                                    },
                                }
                            })
                            .collect();
                        state.set_search_status(
                            match items.len() {
                                0 => format!("Nothing found for “{query}”."),
                                1 => "One message found.".into(),
                                n => format!("{n} messages found, newest first."),
                            }
                            .into(),
                        );
                        replace(&c.models.search, items);
                    }
                    Err(error) => state.set_search_status(describe(&error).into()),
                }
            }
        );
    }

    // ----- Account settings -----

    fn open_settings(&mut self, page: &str) {
        let ui = self.ui();
        let state = ui.global::<AppState>();
        state.set_settings_page(page.into());
        state.set_settings_error(SharedString::new());
        state.set_overlay("settings".into());
        let mode = self
            .current()
            .and_then(|s| s.snapshot.as_ref())
            .map_or(NotifyMode::All, |s| s.default_notify);
        state.set_default_notify(
            match mode {
                NotifyMode::All => "all",
                NotifyMode::Mentions => "mentions",
                NotifyMode::Nothing => "nothing",
            }
            .into(),
        );
        if page == "devices" {
            self.load_sessions();
        }
        if page == "calls" {
            self.show_call_settings();
        }
    }

    fn load_sessions(&mut self) {
        call!(
            self,
            |client| client.list_sessions(),
            |c, result, key| match result {
                Ok(_) if c.current != Some(key) => {}
                Ok(sessions) => {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs() as i64);
                    let items: Vec<SessionItem> = sessions
                        .iter()
                        .map(|s| SessionItem {
                            id: s.id as i32,
                            label: if s.label.is_empty() {
                                "Unknown device".into()
                            } else {
                                s.label.clone().into()
                            },
                            detail: format!(
                                "Logged in {} · last used {}",
                                text::short_date(s.created_at),
                                text::ago(s.last_used, now)
                            )
                            .into(),
                            current: s.current,
                        })
                        .collect();
                    replace(&c.models.sessions, items);
                }
                Err(error) => c.notice(describe(&error)),
            }
        );
    }

    fn change_password(&mut self) {
        let ui = self.ui();
        let state = ui.global::<AppState>();
        if state.get_password_busy() {
            return;
        }
        let current = state.get_password_current().to_string();
        let new = state.get_password_new().to_string();
        if let Err(error) = validate::password(&new) {
            state.set_settings_error(error.0.into());
            return;
        }
        if self.client().is_none() {
            self.notice("Not connected right now.");
            return;
        }
        state.set_settings_error(SharedString::new());
        state.set_password_busy(true);
        call!(
            self,
            |client| client.change_password(&current, &new),
            |c, result| {
                let ui = c.ui();
                let state = ui.global::<AppState>();
                state.set_password_busy(false);
                match result {
                    Ok(()) => {
                        state.set_password_current(SharedString::new());
                        state.set_password_new(SharedString::new());
                        state.set_settings_error(SharedString::new());
                        c.notice("Password changed. Your other devices were logged out.");
                    }
                    Err(error) => state.set_settings_error(describe(&error).into()),
                }
            }
        );
    }

    fn revoke_session(&mut self, id: i64) {
        call!(
            self,
            |client| client.revoke_session(id),
            |c, result| match result {
                Ok(()) => {
                    c.notice("That device was logged out.");
                    c.load_sessions();
                }
                Err(error) => c.notice(describe(&error)),
            }
        );
    }

    fn set_default_notify(&mut self, mode: &str) {
        let mode = match mode {
            "mentions" => NotifyMode::Mentions,
            "nothing" => NotifyMode::Nothing,
            _ => NotifyMode::All,
        };
        self.ui().global::<AppState>().set_default_notify(
            match mode {
                NotifyMode::All => "all",
                NotifyMode::Mentions => "mentions",
                NotifyMode::Nothing => "nothing",
            }
            .into(),
        );
        call!(
            self,
            |client| client.set_notify(None, Some(mode)),
            |c, result| {
                if let Err(error) = result {
                    c.notice(describe(&error));
                }
            }
        );
    }

    fn export_account(&mut self) {
        let Some(server) = self.current() else { return };
        let file = format!(
            "campfire-{}-{}.json",
            server
                .name()
                .replace(|c: char| !c.is_alphanumeric(), "-")
                .to_lowercase(),
            server
                .saved
                .as_ref()
                .map(|s| s.username.clone())
                .unwrap_or_default()
        );
        let fallback = self.store.dir().join(&file);
        self.notice("Preparing your data…");
        call!(
            self,
            |client| async move {
                match client.export_account().await {
                    Ok(bytes) => {
                        let saved = platform::save_file(&file, bytes.clone()).await;
                        match saved {
                            Some(path) => Ok(Some(path)),
                            None if cfg!(target_os = "android") => std::fs::write(&fallback, bytes)
                                .map(|()| Some(fallback.display().to_string()))
                                .map_err(|error| error.to_string()),
                            None => Ok(None),
                        }
                    }
                    Err(error) => Err(describe(&error)),
                }
            },
            |c, result| match result {
                Ok(Some(path)) => c.notice(format!("Saved your data to {path}")),
                Ok(None) => {}
                Err(error) => c.notice(error),
            }
        );
    }

    fn log_out(&mut self) {
        let Some(key) = self.current else { return };
        self.end_call_on(key);
        if let Some(client) = self.client() {
            self.runtime.spawn(async move {
                let _ = client.logout().await;
            });
        }
        if let Some(server) = self.server_mut(key) {
            server.task.abort();
            server.client = None;
            server.logged_out = true;
            server.relogging = false;
            server.status = "Logged out".into();
            if let Some(saved) = &mut server.saved {
                saved.token.clear();
            }
        }
        self.persist();
        self.overlay("");
        self.notice("Logged out. Enter your password at the bottom to log back in.");
    }

    // ----- Server settings -----

    fn open_server_settings(&mut self, page: Option<&str>) {
        let Some(server) = self.current() else { return };
        let Some(snapshot) = server.snapshot.as_ref() else {
            return;
        };
        let role = snapshot.me.role;
        let settings = snapshot.server.settings;
        let page = page.map(str::to_owned).unwrap_or_else(|| {
            if role.can_manage_server() {
                "overview".into()
            } else {
                "members".into()
            }
        });
        let used = snapshot.server.storage_used_bytes;
        let limit = settings.storage_limit_bytes.max(1);
        let name = snapshot.server.name.clone();
        let ui = self.ui();
        let state = ui.global::<AppState>();
        state.set_server_page(page.clone().into());
        state.set_settings_error(SharedString::new());
        state.set_server_name_edit(name.into());
        state.set_message_retention(settings.message_retention_days.to_string().into());
        state.set_media_retention(settings.media_retention_days.to_string().into());
        state.set_storage_used(
            format!("{} of {} used", text::bytes(used), text::bytes(limit)).into(),
        );
        state.set_storage_fraction(used as f32 / limit as f32);
        state.set_overlay("server-settings".into());
        if page == "invites" {
            self.load_invites();
        }
    }

    fn load_invites(&mut self) {
        call!(
            self,
            |client| client.list_invites(),
            |c, result, key| match result {
                Ok(_) if c.current != Some(key) => {}
                Ok(invites) => {
                    let Some(server) = c.current() else { return };
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs() as i64);
                    let items: Vec<InviteItem> = invites
                        .iter()
                        .map(|invite| {
                            let left = invite.max_uses.saturating_sub(invite.uses);
                            let by = invite.created_by.map_or("Campfire Host".to_string(), |id| {
                                server.username(Some(id))
                            });
                            InviteItem {
                                id: invite.id as i32,
                                title: format!(
                                    "{left} use{} left",
                                    if left == 1 { "" } else { "s" }
                                )
                                .into(),
                                detail: format!(
                                    "Made by {by} {} · {}",
                                    text::ago(invite.created_at, now),
                                    invite.expires_at.map_or("never expires".into(), |at| {
                                        format!("expires {}", text::short_date(at))
                                    })
                                )
                                .into(),
                            }
                        })
                        .collect();
                    replace(&c.models.invites, items);
                }
                Err(error) => c.notice(describe(&error)),
            }
        );
    }

    fn save_server(&mut self) {
        let Some(snapshot) = self.current().and_then(|s| s.snapshot.as_ref()) else {
            return;
        };
        let ui = self.ui();
        let state = ui.global::<AppState>();
        let name = state.get_server_name_edit().trim().to_owned();
        let messages: u32 = state.get_message_retention().parse().unwrap_or(0);
        let media_days: u32 = state.get_media_retention().parse().unwrap_or(0);
        let settings = snapshot.server.settings;
        if state.get_server_busy() {
            return;
        }
        let changes = ServerChanges {
            name: (name != snapshot.server.name).then_some(name),
            message_retention_days: (messages != settings.message_retention_days)
                .then_some(messages),
            media_retention_days: (media_days != settings.media_retention_days)
                .then_some(media_days),
            storage_limit_bytes: None,
        };
        // Keeping things for less time deletes what's older, for everyone:
        // say so first.
        let shorter = |old: u32, new: u32| new != 0 && (old == 0 || new < old);
        let fewer_messages = shorter(settings.message_retention_days, messages);
        let fewer_images = shorter(settings.media_retention_days, media_days);
        if fewer_messages || fewer_images {
            let Some(key) = self.current else { return };
            let span = |days: u32| match days {
                365 => "a year".to_string(),
                days => format!("{days} days"),
            };
            let what = match (fewer_messages, fewer_images) {
                (true, true) if messages == media_days => {
                    format!("Messages and images older than {}", span(messages))
                }
                (true, true) => format!(
                    "Messages older than {} and images older than {}",
                    span(messages),
                    span(media_days)
                ),
                (true, false) => format!("Messages older than {}", span(messages)),
                _ => format!("Images older than {}", span(media_days)),
            };
            self.ask(
                Confirm::SaveServer(key, changes),
                if fewer_messages {
                    "Delete older messages for everyone?"
                } else {
                    "Delete older images for everyone?"
                },
                &format!(
                    "{what} will be deleted for good, for everyone on {}, and from then on as they get that old. This can't be undone.",
                    snapshot.server.name
                ),
                "Save and delete",
                false,
            );
            return;
        }
        let Some(client) = self.client() else {
            self.notice("Not connected right now.");
            return;
        };
        self.send_server_changes(client, changes);
    }

    fn send_server_changes(&mut self, client: Arc<Client>, changes: ServerChanges) {
        self.ui().global::<AppState>().set_server_busy(true);
        self.spawn(async move {
            let result = client.update_server(changes).await;
            move |c: &mut Controller| {
                let ui = c.ui();
                let state = ui.global::<AppState>();
                state.set_server_busy(false);
                match result {
                    Ok(_) => {
                        state.set_settings_error(SharedString::new());
                        c.notice("Changes saved.");
                    }
                    Err(error) => state.set_settings_error(describe(&error).into()),
                }
            }
        });
    }

    fn revoke_invite(&mut self, id: i64) {
        call!(
            self,
            |client| client.revoke_invite(id),
            |c, result| match result {
                Ok(()) => {
                    c.notice("Invite revoked. The link no longer works.");
                    c.load_invites();
                }
                Err(error) => c.notice(describe(&error)),
            }
        );
    }

    // ----- Channels -----

    fn open_channel_editor(&mut self, id: Option<i64>) {
        let channel = id.and_then(|id| {
            self.current()?
                .snapshot
                .as_ref()?
                .channels
                .iter()
                .find(|c| c.id == id)
                .cloned()
        });
        self.channel_editor = channel.as_ref().map(|c| c.id);
        let ui = self.ui();
        let state = ui.global::<AppState>();
        state.set_channel_editor_new(channel.is_none());
        state.set_channel_edit_name(
            channel
                .as_ref()
                .map_or_else(String::new, |c| c.name.clone())
                .into(),
        );
        state.set_channel_edit_topic(
            channel
                .as_ref()
                .map_or_else(String::new, |c| c.topic.clone())
                .into(),
        );
        state.set_channel_edit_announce(
            channel.as_ref().is_some_and(|c| c.post_role > Role::Member),
        );
        state.set_channel_edit_slow(channel.as_ref().map_or(0, |c| c.slow_mode_secs as i32));
        state.set_channel_edit_voice(
            channel
                .as_ref()
                .is_some_and(|c| c.kind == ChannelKind::Voice),
        );
        state.set_settings_error(SharedString::new());
        state.set_overlay("channel".into());
    }

    fn save_channel(&mut self) {
        let ui = self.ui();
        let state = ui.global::<AppState>();
        if state.get_channel_busy() {
            return;
        }
        let name = match validate::channel_name(&state.get_channel_edit_name()) {
            Ok(name) => name,
            Err(error) => {
                state.set_settings_error(error.0.into());
                return;
            }
        };
        let changes = ChannelChanges {
            name: Some(name.clone()),
            topic: Some(state.get_channel_edit_topic().to_string()),
            post_role: Some(if state.get_channel_edit_announce() {
                Role::Moderator
            } else {
                Role::Member
            }),
            slow_mode_secs: Some(state.get_channel_edit_slow().max(0) as u32),
        };
        let existing = self.channel_editor;
        let voice = state.get_channel_edit_voice();
        if self.client().is_none() {
            self.notice("Not connected right now.");
            return;
        }
        state.set_settings_error(SharedString::new());
        state.set_channel_busy(true);
        call!(
            self,
            |client| async move {
                let channel = match existing {
                    Some(id) => id,
                    None => client.create_channel(&name, voice).await?.id,
                };
                client.update_channel(channel, changes).await
            },
            |c, result, key| {
                c.ui().global::<AppState>().set_channel_busy(false);
                match result {
                    Ok(channel) => {
                        c.overlay("");
                        if existing.is_none() {
                            if let Some(server) = c.server_mut(key)
                                && let Some(snapshot) = &mut server.snapshot
                                && !snapshot.channels.iter().any(|ch| ch.id == channel.id)
                            {
                                snapshot.channels.push(channel.clone());
                            }
                            if c.current == Some(key) {
                                c.select_channel(channel.id);
                            }
                        }
                    }
                    Err(error) => c
                        .ui()
                        .global::<AppState>()
                        .set_settings_error(describe(&error).into()),
                }
            }
        );
    }
}
