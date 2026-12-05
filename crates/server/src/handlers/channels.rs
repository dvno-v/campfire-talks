//! Text channels and direct conversations.

use campfire_proto::{
    Channel, ChannelChanges, ChannelId, ChannelKind, DIRECT_MAX_MEMBERS, ErrorCode, Event,
    MemberStatus, Response, Role, SLOW_MODE_MAX_SECS, User, UserId, validate,
};
use rusqlite::params;

use super::{Outcome, fail, is_unique_violation, pace, readable};
use crate::{Audience, State, db, now};

fn require_admin(user: &User) -> Outcome<()> {
    if user.role.can_manage_channels() {
        Ok(())
    } else {
        Err(fail(
            ErrorCode::Forbidden,
            "only admins can change channels",
        ))
    }
}

fn name_taken(error: rusqlite::Error) -> super::Failure {
    if is_unique_violation(&error) {
        fail(ErrorCode::Conflict, "a channel with that name exists")
    } else {
        error.into()
    }
}

pub(super) async fn create(state: &State, user: User, name: String, voice: bool) -> Outcome {
    require_admin(&user)?;
    let name = validate::channel_name(&name)?;
    let kind = if voice { "voice" } else { "text" };
    let channel = state
        .db
        .call(move |db| -> Outcome<Channel> {
            db.execute(
                "INSERT INTO channels(kind, name, created_at) VALUES (?3, ?1, ?2)",
                params![name, now(), kind],
            )
            .map_err(name_taken)?;
            let id = db.last_insert_rowid();
            Ok(db::channel(db, id)?.expect("just inserted"))
        })
        .await?;
    state.publish(Event::ChannelUpdated(channel.clone()));
    Ok(Response::Channel(channel))
}

pub(super) async fn update(
    state: &State,
    user: User,
    channel: ChannelId,
    changes: ChannelChanges,
) -> Outcome {
    pace(&state.edit_limiter, user.id)?;
    let channel = state
        .db
        .call(move |db| -> Outcome<Channel> {
            let channel = readable(db, channel, user.id)?;
            // Check every change before making any, so a request with one bad
            // field changes nothing.
            let name = match channel.kind {
                ChannelKind::Text | ChannelKind::Voice => {
                    require_admin(&user)?;
                    if changes.post_role == Some(Role::Owner) && user.role != Role::Owner {
                        return Err(fail(
                            ErrorCode::Forbidden,
                            "only the owner can keep everyone else from posting",
                        ));
                    }
                    if changes
                        .slow_mode_secs
                        .is_some_and(|seconds| seconds > SLOW_MODE_MAX_SECS)
                    {
                        return Err(fail(
                            ErrorCode::InvalidInput,
                            "slow mode can be at most six hours",
                        ));
                    }
                    changes
                        .name
                        .as_deref()
                        .map(validate::channel_name)
                        .transpose()?
                }
                ChannelKind::Direct => {
                    if changes.post_role.is_some()
                        || changes.slow_mode_secs.is_some()
                        || changes.topic.is_some()
                    {
                        return Err(fail(
                            ErrorCode::InvalidInput,
                            "direct conversations only have a name",
                        ));
                    }
                    changes
                        .name
                        .as_deref()
                        .map(validate::group_name)
                        .transpose()?
                }
            };
            let topic = changes.topic.as_deref().map(validate::topic).transpose()?;

            let transaction = db.transaction()?;
            if let Some(name) = name {
                transaction
                    .execute(
                        "UPDATE channels SET name = ?2 WHERE id = ?1",
                        params![channel.id, name],
                    )
                    .map_err(name_taken)?;
            }
            if let Some(topic) = topic {
                transaction.execute(
                    "UPDATE channels SET topic = ?2 WHERE id = ?1",
                    params![channel.id, topic],
                )?;
            }
            if let Some(role) = changes.post_role {
                transaction.execute(
                    "UPDATE channels SET post_role = ?2 WHERE id = ?1",
                    params![channel.id, db::role_name(role)],
                )?;
            }
            if let Some(seconds) = changes.slow_mode_secs {
                transaction.execute(
                    "UPDATE channels SET slow_mode_secs = ?2 WHERE id = ?1",
                    params![channel.id, seconds],
                )?;
            }
            let updated = db::channel(&transaction, channel.id)?.expect("still exists");
            transaction.commit()?;
            Ok(updated)
        })
        .await?;
    state.publish_in(&channel, Event::ChannelUpdated(channel.clone()));
    Ok(Response::Channel(channel))
}

pub(super) async fn delete(state: &State, user: User, channel: ChannelId) -> Outcome {
    require_admin(&user)?;
    let removed = state
        .db
        .call(move |db| -> Outcome<Vec<i64>> {
            let channel = readable(db, channel, user.id)?;
            if channel.kind == ChannelKind::Direct {
                return Err(fail(
                    ErrorCode::InvalidInput,
                    "direct conversations can't be deleted",
                ));
            }
            let transaction = db.transaction()?;
            let texts: i64 = transaction.query_row(
                "SELECT count(*) FROM channels WHERE kind = 'text'",
                [],
                |row| row.get(0),
            )?;
            if channel.kind == ChannelKind::Text && texts <= 1 {
                return Err(fail(
                    ErrorCode::InvalidInput,
                    "a server needs at least one channel",
                ));
            }
            let media = db::attached_media(
                &transaction,
                "SELECT id FROM messages WHERE channel_id = ?1",
                [channel.id],
            )?;
            transaction.execute("DELETE FROM channels WHERE id = ?1", [channel.id])?;
            let removed = db::delete_unreferenced_media(&transaction, &media)?;
            transaction.commit()?;
            Ok(removed)
        })
        .await?;
    state.remove_media_files(removed).await;
    // Anyone in a call there is dropped from it.
    state.calls.end(channel);
    state.publish(Event::ChannelDeleted(channel));
    Ok(Response::Ok)
}

pub(super) async fn open_direct(state: &State, user: User, members: Vec<UserId>) -> Outcome {
    pace(&state.edit_limiter, user.id)?;
    let mut wanted: Vec<UserId> = members
        .into_iter()
        .chain(std::iter::once(user.id))
        .collect();
    wanted.sort_unstable();
    wanted.dedup();
    if wanted.len() < 2 || wanted.len() > DIRECT_MAX_MEMBERS {
        return Err(fail(
            ErrorCode::InvalidInput,
            "a conversation has 2–10 people, including you",
        ));
    }
    let (channel, created) = state
        .db
        .call(move |db| -> Outcome<(Channel, bool)> {
            for id in &wanted {
                match db::user(db, *id)? {
                    Some(member) if member.status == MemberStatus::Active => {}
                    _ => return Err(fail(ErrorCode::NotFound, "no such member")),
                }
            }
            let existing = db::visible_channels(db, user.id)?
                .into_iter()
                .find(|c| c.kind == ChannelKind::Direct && c.members == wanted);
            if let Some(channel) = existing {
                return Ok((channel, false));
            }
            let transaction = db.transaction()?;
            transaction.execute(
                "INSERT INTO channels(kind, name, created_at) VALUES ('direct', '', ?1)",
                [now()],
            )?;
            let id = transaction.last_insert_rowid();
            for member in &wanted {
                transaction.execute(
                    "INSERT INTO channel_members(channel_id, user_id) VALUES (?1, ?2)",
                    params![id, member],
                )?;
            }
            let channel = db::channel(&transaction, id)?.expect("just inserted");
            transaction.commit()?;
            Ok((channel, true))
        })
        .await?;
    if created {
        state.publish_in(&channel, Event::ChannelUpdated(channel.clone()));
    }
    Ok(Response::Channel(channel))
}

pub(super) async fn leave_direct(state: &State, user: User, channel: ChannelId) -> Outcome {
    pace(&state.edit_limiter, user.id)?;
    let channel = state
        .db
        .call(move |db| -> Outcome<Channel> {
            let channel = readable(db, channel, user.id)?;
            if channel.kind != ChannelKind::Direct || channel.members.len() <= 2 {
                return Err(fail(
                    ErrorCode::InvalidInput,
                    "only group conversations can be left",
                ));
            }
            db.execute(
                "DELETE FROM channel_members WHERE channel_id = ?1 AND user_id = ?2",
                params![channel.id, user.id],
            )?;
            db.execute(
                "DELETE FROM channel_reads WHERE channel_id = ?1 AND user_id = ?2",
                params![channel.id, user.id],
            )?;
            Ok(db::channel(db, channel.id)?.expect("still exists"))
        })
        .await?;
    state.publish_in(&channel, Event::ChannelUpdated(channel.clone()));
    state.publish_to(
        Audience::Users(vec![user.id]),
        Event::ChannelDeleted(channel.id),
    );
    super::calls::left_channel(state, &channel, user.id);
    Ok(Response::Ok)
}
