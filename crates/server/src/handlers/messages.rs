//! Reading, sending, editing, deleting, reacting, read markers, and search.

use std::collections::HashSet;

use campfire_proto::{
    Channel, ChannelId, ErrorCode, Event, HISTORY_PAGE_MAX, MAX_ATTACHMENTS, MAX_MESSAGE_BYTES,
    MAX_REACTIONS_PER_MESSAGE, MediaId, Message, MessageId, Response, Role, SEARCH_PAGE, User,
    UserId, validate,
};
use rusqlite::{Connection, OptionalExtension, params};

use super::{Failure, Outcome, fail, pace, with_messages};
use crate::{Audience, State, db, now};

/// Most a page of messages may take once encoded, leaving room for the
/// response around it under [`MAX_MESSAGE_BYTES`]. Pages stop early rather
/// than grow past it, so long messages with many reactions can't make a
/// channel impossible to load.
const PAGE_BUDGET_BYTES: usize = 900 * 1024;
const _: () = assert!(PAGE_BUDGET_BYTES < MAX_MESSAGE_BYTES);

/// Keep the newest messages of a page (newest first) that fit in
/// [`PAGE_BUDGET_BYTES`]. The first always stays, so a page is empty only
/// when there is nothing more; one message is far smaller than the budget.
fn fit_page(mut messages: Vec<Message>) -> Outcome<Vec<Message>> {
    let mut total = 0;
    for (index, message) in messages.iter().enumerate() {
        total += campfire_proto::encode(message)
            .map_err(|error| Failure::Internal(error.into()))?
            .len();
        if total > PAGE_BUDGET_BYTES && index > 0 {
            messages.truncate(index);
            break;
        }
    }
    Ok(messages)
}

/// A message `reader` may see, with its channel. A message in a channel they
/// can't read looks exactly like one that doesn't exist.
fn readable_message(
    db: &Connection,
    message: MessageId,
    reader: UserId,
) -> Outcome<(Message, Channel)> {
    let missing = || fail(ErrorCode::NotFound, "no such message");
    let message = db::message(db, message)?.ok_or_else(missing)?;
    match db::channel(db, message.channel)? {
        Some(channel) if db::can_read(&channel, reader) => Ok((message, channel)),
        _ => Err(missing()),
    }
}

pub(super) async fn history(
    state: &State,
    user: User,
    channel: ChannelId,
    before: Option<MessageId>,
    limit: u16,
) -> Outcome {
    let limit = limit.clamp(1, HISTORY_PAGE_MAX);
    let messages = state
        .db
        .call(move |db| -> Outcome<Vec<Message>> {
            with_messages(db, channel, user.id)?;
            Ok(db::messages_by(
                db,
                "SELECT id FROM messages WHERE channel_id = ?1 AND (?2 IS NULL OR id < ?2)
                 ORDER BY id DESC LIMIT ?3",
                params![channel, before, limit],
            )?)
        })
        .await?;
    Ok(Response::Messages(fit_page(messages)?))
}

pub(super) async fn send(
    state: &State,
    user: User,
    channel: ChannelId,
    body: String,
    reply_to: Option<MessageId>,
    mut attachments: Vec<MediaId>,
) -> Outcome {
    let mut seen = HashSet::new();
    attachments.retain(|media| seen.insert(*media));
    if attachments.len() > MAX_ATTACHMENTS {
        return Err(fail(
            ErrorCode::InvalidInput,
            "a message can carry at most 10 images",
        ));
    }
    let body = validate::message_body(&body, !attachments.is_empty())?;
    if !state.message_limiter.allow(user.id) {
        return Err(fail(
            ErrorCode::RateLimited,
            "you're sending messages very fast; wait a few seconds",
        ));
    }
    let (channel, message) = state
        .db
        .call(move |db| -> Outcome<_> {
            let channel = with_messages(db, channel, user.id)?;
            if user.role < channel.post_role {
                return Err(fail(
                    ErrorCode::Forbidden,
                    format!(
                        "only {}s and above can post here",
                        channel.post_role.label().to_lowercase()
                    ),
                ));
            }
            let now = now();
            if channel.slow_mode_secs > 0 && !user.role.can_moderate() {
                let last: Option<i64> = db.query_row(
                    "SELECT max(created_at) FROM messages WHERE channel_id = ?1 AND author_id = ?2",
                    params![channel.id, user.id],
                    |row| row.get(0),
                )?;
                let wait = last.map_or(0, |last| last + i64::from(channel.slow_mode_secs) - now);
                if wait > 0 {
                    return Err(fail(
                        ErrorCode::RateLimited,
                        format!("slow mode is on here; you can post again in {wait} s"),
                    ));
                }
            }
            if let Some(reply_to) = reply_to {
                let same_channel = db
                    .query_row(
                        "SELECT 1 FROM messages WHERE id = ?1 AND channel_id = ?2",
                        params![reply_to, channel.id],
                        |_| Ok(()),
                    )
                    .optional()?;
                if same_channel.is_none() {
                    return Err(fail(
                        ErrorCode::NotFound,
                        "the message you replied to is gone",
                    ));
                }
            }
            let transaction = db.transaction()?;
            for media in &attachments {
                // Your own fresh upload, or anything in the GIF library.
                let (uploader, attached, in_library): (Option<i64>, bool, bool) = transaction
                    .query_row(
                        "SELECT uploader_id,
                                EXISTS (SELECT 1 FROM attachments WHERE media_id = ?1),
                                EXISTS (SELECT 1 FROM gifs WHERE media_id = ?1)
                         FROM media WHERE id = ?1",
                        [media],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?
                    .ok_or_else(|| {
                        fail(ErrorCode::NotFound, "that image is gone; attach it again")
                    })?;
                if in_library {
                    transaction.execute(
                        "UPDATE gifs SET uses = uses + 1 WHERE media_id = ?1",
                        [media],
                    )?;
                } else if uploader != Some(user.id) || attached {
                    return Err(fail(ErrorCode::Forbidden, "that image can't be attached"));
                }
            }
            transaction.execute(
                "INSERT INTO messages(channel_id, author_id, body, created_at, reply_to)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![channel.id, user.id, body, now, reply_to],
            )?;
            let id = transaction.last_insert_rowid();
            for (position, media) in attachments.iter().enumerate() {
                transaction.execute(
                    "INSERT INTO attachments(message_id, position, media_id) VALUES (?1, ?2, ?3)",
                    params![id, position, media],
                )?;
            }
            // Your own message is never unread.
            transaction.execute(
                "INSERT INTO channel_reads(user_id, channel_id, last_read) VALUES (?1, ?2, ?3)
                 ON CONFLICT(user_id, channel_id) DO UPDATE SET last_read = excluded.last_read",
                params![user.id, channel.id, id],
            )?;
            let message = db::message(&transaction, id)?.expect("just inserted");
            transaction.commit()?;
            Ok((channel, message))
        })
        .await?;
    state.publish_in(&channel, Event::MessageCreated(message.clone()));
    Ok(Response::Message(message))
}

pub(super) async fn edit(state: &State, user: User, message: MessageId, body: String) -> Outcome {
    pace(&state.edit_limiter, user.id)?;
    let (channel, message) = state
        .db
        .call(move |db| -> Outcome<_> {
            let (existing, channel) = readable_message(db, message, user.id)?;
            if existing.author != Some(user.id) {
                return Err(fail(
                    ErrorCode::Forbidden,
                    "you can only edit your own messages",
                ));
            }
            let body = validate::message_body(&body, !existing.attachments.is_empty())?;
            db.execute(
                "UPDATE messages SET body = ?2, edited_at = ?3 WHERE id = ?1",
                params![existing.id, body, now()],
            )?;
            Ok((
                channel,
                db::message(db, existing.id)?.expect("still exists"),
            ))
        })
        .await?;
    state.publish_in(&channel, Event::MessageEdited(message.clone()));
    Ok(Response::Message(message))
}

pub(super) async fn delete(state: &State, user: User, message: MessageId) -> Outcome {
    let (channel, removed) = state
        .db
        .call(move |db| -> Outcome<_> {
            let (existing, channel) = readable_message(db, message, user.id)?;
            if existing.author != Some(user.id) {
                let author_role = match existing.author {
                    Some(author) => db::user(db, author)?.map_or(Role::Member, |a| a.role),
                    None => Role::Member,
                };
                if !(user.role.can_moderate() && user.role.outranks(author_role)) {
                    return Err(fail(ErrorCode::Forbidden, "you can't delete that message"));
                }
            }
            let transaction = db.transaction()?;
            let media: Vec<MediaId> = existing.attachments.iter().map(|a| a.id).collect();
            transaction.execute("DELETE FROM messages WHERE id = ?1", [existing.id])?;
            let removed = db::delete_unreferenced_media(&transaction, &media)?;
            transaction.commit()?;
            Ok((channel, removed))
        })
        .await?;
    state.remove_media_files(removed).await;
    state.publish_in(
        &channel,
        Event::MessageDeleted {
            channel: channel.id,
            message,
        },
    );
    Ok(Response::Ok)
}

pub(super) async fn react(
    state: &State,
    user: User,
    message: MessageId,
    emoji: String,
    add: bool,
) -> Outcome {
    validate::reaction(&emoji)?;
    pace(&state.reaction_limiter, user.id)?;
    let stored = emoji.clone();
    let changed = state
        .db
        .call(move |db| -> Outcome<_> {
            let channel_id: Option<ChannelId> = db
                .query_row(
                    "SELECT channel_id FROM messages WHERE id = ?1",
                    [message],
                    |row| row.get(0),
                )
                .optional()?;
            let channel = channel_id
                .map(|id| db::channel(db, id))
                .transpose()?
                .flatten()
                .filter(|channel| db::can_read(channel, user.id))
                .ok_or_else(|| fail(ErrorCode::NotFound, "no such message"))?;
            let changed = if add {
                let present: bool = db.query_row(
                    "SELECT EXISTS (SELECT 1 FROM reactions WHERE message_id = ?1 AND emoji = ?2)",
                    params![message, stored],
                    |row| row.get(0),
                )?;
                if !present {
                    let kinds: i64 = db.query_row(
                        "SELECT count(DISTINCT emoji) FROM reactions WHERE message_id = ?1",
                        [message],
                        |row| row.get(0),
                    )?;
                    if kinds as usize >= MAX_REACTIONS_PER_MESSAGE {
                        return Err(fail(
                            ErrorCode::InvalidInput,
                            "this message has as many different reactions as it can hold",
                        ));
                    }
                }
                db.execute(
                    "INSERT OR IGNORE INTO reactions(message_id, emoji, user_id, created_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![message, stored, user.id, now()],
                )?
            } else {
                db.execute(
                    "DELETE FROM reactions WHERE message_id = ?1 AND emoji = ?2 AND user_id = ?3",
                    params![message, stored, user.id],
                )?
            };
            Ok((changed > 0).then_some(channel))
        })
        .await?;
    if let Some(channel) = changed {
        state.publish_in(
            &channel,
            Event::ReactionChanged {
                channel: channel.id,
                message,
                emoji,
                user: user.id,
                added: add,
            },
        );
    }
    Ok(Response::Ok)
}

pub(super) async fn typing(state: &State, user: User, channel: ChannelId) -> Outcome {
    if !state.typing_limiter.allow(user.id) {
        return Ok(Response::Ok);
    }
    let channel = state
        .db
        .call(move |db| with_messages(db, channel, user.id))
        .await?;
    if user.role >= channel.post_role {
        state.publish_in(
            &channel,
            Event::Typing {
                channel: channel.id,
                user: user.id,
            },
        );
    }
    Ok(Response::Ok)
}

pub(super) async fn mark_read(
    state: &State,
    user: User,
    channel: ChannelId,
    message: MessageId,
) -> Outcome {
    let last_read = state
        .db
        .call(move |db| -> Outcome<MessageId> {
            with_messages(db, channel, user.id)?;
            let newest: MessageId = db.query_row(
                "SELECT coalesce(max(id), 0) FROM messages WHERE channel_id = ?1",
                [channel],
                |row| row.get(0),
            )?;
            db.execute(
                "INSERT INTO channel_reads(user_id, channel_id, last_read) VALUES (?1, ?2, ?3)
                 ON CONFLICT(user_id, channel_id)
                 DO UPDATE SET last_read = max(last_read, excluded.last_read)",
                params![user.id, channel, message.clamp(0, newest)],
            )?;
            Ok(db.query_row(
                "SELECT last_read FROM channel_reads WHERE user_id = ?1 AND channel_id = ?2",
                params![user.id, channel],
                |row| row.get(0),
            )?)
        })
        .await?;
    if state.read_limiter.allow(user.id) {
        state.publish_to(
            Audience::Users(vec![user.id]),
            Event::ReadMarker { channel, last_read },
        );
    }
    Ok(Response::Ok)
}

/// Each word must appear, as a word or the start of one. Quoting every word
/// keeps FTS5's own query syntax out of people's searches.
fn fts_query(query: &str) -> String {
    query
        .split_whitespace()
        .map(|word| format!("\"{}\"*", word.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) async fn search(
    state: &State,
    user: User,
    query: String,
    channel: Option<ChannelId>,
    before: Option<MessageId>,
) -> Outcome {
    let query = fts_query(&validate::search_query(&query)?);
    let messages = state
        .db
        .call(move |db| -> Outcome<Vec<Message>> {
            if let Some(channel) = channel {
                with_messages(db, channel, user.id)?;
            }
            Ok(db::messages_by(
                db,
                &format!(
                    "SELECT m.id FROM messages_fts JOIN messages m ON m.id = messages_fts.rowid
                     WHERE messages_fts MATCH ?1
                     AND (?2 IS NULL OR m.channel_id = ?2)
                     AND (?3 IS NULL OR m.id < ?3)
                     AND m.channel_id IN (SELECT id FROM channels WHERE kind = 'text'
                         UNION SELECT channel_id FROM channel_members WHERE user_id = ?4)
                     ORDER BY m.id DESC LIMIT {SEARCH_PAGE}"
                ),
                params![query, channel, before, user.id],
            )?)
        })
        .await?;
    Ok(Response::Messages(fit_page(messages)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(id: MessageId, body: String) -> Message {
        Message {
            id,
            channel: 1,
            author: Some(1),
            body,
            created_at: 0,
            edited_at: None,
            reply: None,
            reactions: Vec::new(),
            attachments: Vec::new(),
        }
    }

    #[test]
    fn pages_stop_before_the_response_limit() {
        // The longest message allowed, in four-byte characters.
        let long = "😀".repeat(campfire_proto::MESSAGE_MAX_CHARS);
        let page: Vec<Message> = (0..100).rev().map(|id| message(id, long.clone())).collect();
        let fitted = fit_page(page).ok().unwrap();
        assert!(fitted.len() < 100 && !fitted.is_empty());
        assert_eq!(fitted[0].id, 99, "the newest stay");
        let response = Response::Messages(fitted);
        assert!(campfire_proto::encode(&response).unwrap().len() < MAX_MESSAGE_BYTES);

        let short: Vec<Message> = (0..100).map(|id| message(id, "hi".into())).collect();
        assert_eq!(fit_page(short).ok().unwrap().len(), 100);
    }

    #[test]
    fn search_words_are_quoted() {
        assert_eq!(
            fts_query(r#"pizza "night OR"#),
            r#""pizza"* """night"* "OR"*"#
        );
    }
}
