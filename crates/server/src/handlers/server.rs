//! The snapshot a client draws from, and server-wide settings.

use campfire_proto::{
    ApiError, ChannelState, ErrorCode, Event, RETENTION_MAX_DAYS, Response, Role, ServerChanges,
    ServerInfo, Snapshot, User, validate,
};
use rusqlite::{OptionalExtension, params};

use super::{Outcome, fail};
use crate::{State, db};

/// Unread messages scanned for mentions per channel; enough for a badge.
const MENTION_SCAN: usize = 500;
/// The image storage ceiling can't be set below this.
const STORAGE_LIMIT_MIN: u64 = 64 * 1024 * 1024;

pub(super) async fn snapshot(state: &State, me: User) -> Outcome {
    let online = state.online_users();
    let calls = state.calls.all();
    let snapshot = state
        .db
        .call(move |db| -> rusqlite::Result<Snapshot> {
            let channels = db::visible_channels(db, me.id)?;
            let name = me.username.to_lowercase();
            let mut states = Vec::with_capacity(channels.len());
            for channel in &channels {
                let last_message: i64 = db.query_row(
                    "SELECT coalesce(max(id), 0) FROM messages WHERE channel_id = ?1",
                    [channel.id],
                    |row| row.get(0),
                )?;
                let (last_read, notify): (i64, Option<String>) = db
                    .query_row(
                        "SELECT last_read, notify FROM channel_reads WHERE user_id = ?1 AND channel_id = ?2",
                        params![me.id, channel.id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?
                    .unwrap_or((0, None));
                let unread: u32 = db.query_row(
                    "SELECT count(*) FROM messages WHERE channel_id = ?1 AND id > ?2
                     AND author_id IS NOT ?3",
                    params![channel.id, last_read, me.id],
                    |row| row.get(0),
                )?;
                let mentions = if unread == 0 {
                    0
                } else {
                    db.prepare_cached(&format!(
                        "SELECT body FROM messages WHERE channel_id = ?1 AND id > ?2
                         AND author_id IS NOT ?3
                         AND (instr(lower(body), ?4) > 0 OR instr(lower(body), '@everyone') > 0)
                         LIMIT {MENTION_SCAN}"
                    ))?
                    .query_map(
                        params![channel.id, last_read, me.id, format!("@{name}")],
                        |row| row.get::<_, String>(0),
                    )?
                    .filter_map(Result::ok)
                    .filter(|body| {
                        validate::mentions(body)
                            .iter()
                            .any(|mention| *mention == name || mention == "everyone")
                    })
                    .count() as u32
                };
                states.push(ChannelState {
                    channel: channel.id,
                    last_message,
                    last_read,
                    unread,
                    mentions,
                    notify: notify.as_deref().map(db::parse_notify).transpose()?,
                });
            }
            let default_notify = db::parse_notify(&db.query_row(
                "SELECT notify FROM users WHERE id = ?1",
                [me.id],
                |row| row.get::<_, String>(0),
            )?)?;
            let visible: Vec<_> = channels.iter().map(|c| c.id).collect();
            let calls = calls
                .into_iter()
                .filter(|(channel, _)| visible.contains(channel))
                .collect();
            Ok(Snapshot {
                calls,
                server: db::server_info(db)?,
                members: db::users(db)?,
                channels,
                states,
                default_notify,
                online,
                me,
            })
        })
        .await?;
    Ok(Response::Snapshot(snapshot))
}

pub(super) async fn update_server(state: &State, user: User, changes: ServerChanges) -> Outcome {
    if !user.role.can_manage_server() {
        return Err(fail(
            ErrorCode::Forbidden,
            "only admins can change server settings",
        ));
    }
    if changes.storage_limit_bytes.is_some() && user.role != Role::Owner {
        return Err(fail(
            ErrorCode::Forbidden,
            "only the owner can change the storage limit",
        ));
    }
    let info = apply_server_changes(state, changes).await?;
    Ok(Response::Server(info))
}

/// Validate and store server settings, for admins and for the operator.
pub(crate) async fn apply_server_changes(
    state: &State,
    changes: ServerChanges,
) -> Result<ServerInfo, ApiError> {
    let invalid = |message: &str| ApiError::new(ErrorCode::InvalidInput, message);
    let name = match &changes.name {
        Some(name) => Some(validate::server_name(name).map_err(|error| invalid(error.0))?),
        None => None,
    };
    for days in [changes.message_retention_days, changes.media_retention_days]
        .into_iter()
        .flatten()
    {
        if days > RETENTION_MAX_DAYS {
            return Err(invalid(
                "retention can be at most ten years; 0 keeps everything",
            ));
        }
    }
    if changes
        .storage_limit_bytes
        .is_some_and(|limit| limit < STORAGE_LIMIT_MIN)
    {
        return Err(invalid("the storage limit must be at least 64 MB"));
    }
    let info = state
        .db
        .call(move |db| -> rusqlite::Result<ServerInfo> {
            let transaction = db.transaction()?;
            if let Some(name) = &name {
                db::set_meta(&transaction, "server_name", name)?;
            }
            if let Some(days) = changes.message_retention_days {
                db::set_meta(&transaction, "message_retention_days", &days.to_string())?;
            }
            if let Some(days) = changes.media_retention_days {
                db::set_meta(&transaction, "media_retention_days", &days.to_string())?;
            }
            if let Some(limit) = changes.storage_limit_bytes {
                db::set_meta(&transaction, "storage_limit_bytes", &limit.to_string())?;
            }
            let info = db::server_info(&transaction)?;
            transaction.commit()?;
            Ok(info)
        })
        .await
        .map_err(|error| super::Failure::from(error).into_api())?;
    state.publish(Event::ServerUpdated(info.clone()));
    Ok(info)
}
