//! Roles, removing and banning members, and invites.

use campfire_proto::{
    ErrorCode, Event, INVITE_MAX_USES, INVITE_TTL_MAX_SECS, INVITE_TTL_MIN_SECS, InviteInfo,
    MemberStatus, Response, Role, User, UserId, close,
};
use rusqlite::params;

use super::{Outcome, fail};
use crate::{SessionTarget, State, db, now};

fn active_member(db: &rusqlite::Connection, id: UserId) -> Outcome<User> {
    match db::user(db, id)? {
        Some(user) => Ok(user),
        None => Err(fail(ErrorCode::NotFound, "no such member")),
    }
}

pub(super) async fn set_role(state: &State, actor: User, target: UserId, role: Role) -> Outcome {
    if target == actor.id {
        return Err(fail(ErrorCode::Forbidden, "you can't change your own role"));
    }
    let changed = state
        .db
        .call(move |db| -> Outcome<Vec<User>> {
            let transaction = db.transaction()?;
            let member = active_member(&transaction, target)?;
            if member.status != MemberStatus::Active {
                return Err(fail(
                    ErrorCode::InvalidInput,
                    "they aren't a member right now",
                ));
            }
            if role == Role::Owner {
                // Handing over the server: the old owner stays on as admin.
                if actor.role != Role::Owner {
                    return Err(fail(
                        ErrorCode::Forbidden,
                        "only the owner can hand over the server",
                    ));
                }
                transaction.execute("UPDATE users SET role = 'admin' WHERE id = ?1", [actor.id])?;
            } else if !(actor.role.outranks(member.role) && actor.role.outranks(role)) {
                return Err(fail(
                    ErrorCode::Forbidden,
                    "you can only give roles below your own to people below you",
                ));
            }
            transaction.execute(
                "UPDATE users SET role = ?2 WHERE id = ?1",
                params![target, db::role_name(role)],
            )?;
            // Someone who may no longer invite loses the invites they made.
            if !role.can_invite() {
                transaction.execute("DELETE FROM invites WHERE created_by = ?1", [target])?;
            }
            let mut changed = vec![active_member(&transaction, target)?];
            if role == Role::Owner {
                changed.push(active_member(&transaction, actor.id)?);
            }
            transaction.commit()?;
            Ok(changed)
        })
        .await?;
    for user in changed {
        state.publish(Event::MemberUpdated(user));
    }
    Ok(Response::Ok)
}

/// Removing someone ends their sessions and closes any invites they made.
/// Their messages stay; a removed member can come back with a new invite, a
/// banned one cannot.
pub(super) async fn remove(state: &State, actor: User, target: UserId, ban: bool) -> Outcome {
    if target == actor.id {
        return Err(fail(ErrorCode::Forbidden, "you can't remove yourself"));
    }
    let member = state
        .db
        .call(move |db| -> Outcome<User> {
            let transaction = db.transaction()?;
            let member = active_member(&transaction, target)?;
            if !(actor.role.can_moderate() && actor.role.outranks(member.role)) {
                return Err(fail(
                    ErrorCode::Forbidden,
                    "you can only remove people below your role",
                ));
            }
            let status = match (member.status, ban) {
                (MemberStatus::Banned, _) => {
                    return Err(fail(ErrorCode::InvalidInput, "they are already banned"));
                }
                (MemberStatus::Removed, false) => {
                    return Err(fail(ErrorCode::InvalidInput, "they were already removed"));
                }
                (_, true) => MemberStatus::Banned,
                (_, false) => MemberStatus::Removed,
            };
            transaction.execute(
                "UPDATE users SET status = ?2, role = 'member' WHERE id = ?1",
                params![target, db::status_name(status)],
            )?;
            transaction.execute("DELETE FROM sessions WHERE user_id = ?1", [target])?;
            transaction.execute("DELETE FROM invites WHERE created_by = ?1", [target])?;
            let member = active_member(&transaction, target)?;
            transaction.commit()?;
            Ok(member)
        })
        .await?;
    state.end_sessions(
        SessionTarget::User {
            user: target,
            except: None,
        },
        if ban { close::BANNED } else { close::REMOVED },
    );
    state.publish(Event::MemberUpdated(member));
    Ok(Response::Ok)
}

pub(super) async fn unban(state: &State, actor: User, target: UserId) -> Outcome {
    if !actor.role.can_moderate() {
        return Err(fail(ErrorCode::Forbidden, "only moderators can lift bans"));
    }
    let member = state
        .db
        .call(move |db| -> Outcome<User> {
            let changed = db.execute(
                "UPDATE users SET status = 'removed' WHERE id = ?1 AND status = 'banned'",
                [target],
            )?;
            if changed == 0 {
                return Err(fail(ErrorCode::InvalidInput, "they aren't banned"));
            }
            active_member(db, target)
        })
        .await?;
    state.publish(Event::MemberUpdated(member));
    Ok(Response::Ok)
}

fn require_inviter(user: &User) -> Outcome<()> {
    if user.role.can_invite() {
        Ok(())
    } else {
        Err(fail(ErrorCode::Forbidden, "only admins can manage invites"))
    }
}

pub(super) async fn create_invite(
    state: &State,
    user: User,
    max_uses: u32,
    ttl_secs: u64,
) -> Outcome {
    require_inviter(&user)?;
    if !(1..=INVITE_MAX_USES).contains(&max_uses)
        || !(INVITE_TTL_MIN_SECS..=INVITE_TTL_MAX_SECS).contains(&ttl_secs)
    {
        return Err(fail(
            ErrorCode::InvalidInput,
            "invites allow 1–100 uses and last 5 minutes to 30 days",
        ));
    }
    let (code, expires_at) = state
        .db
        .call(move |db| db::insert_invite(db, Some(user.id), max_uses, ttl_secs, now()))
        .await?;
    Ok(Response::Invite { code, expires_at })
}

pub(super) async fn list_invites(state: &State, user: User) -> Outcome {
    require_inviter(&user)?;
    let invites = state
        .db
        .call(move |db| -> rusqlite::Result<Vec<InviteInfo>> {
            db.prepare(
                "SELECT id, created_by, created_at, expires_at, uses, max_uses FROM invites
                 WHERE role = 'member' AND uses < max_uses
                 AND (expires_at IS NULL OR expires_at > ?1) ORDER BY created_at DESC",
            )?
            .query_map([now()], |row| {
                Ok(InviteInfo {
                    id: row.get(0)?,
                    created_by: row.get(1)?,
                    created_at: row.get(2)?,
                    expires_at: row.get(3)?,
                    uses: row.get(4)?,
                    max_uses: row.get(5)?,
                })
            })?
            .collect()
        })
        .await?;
    Ok(Response::Invites(invites))
}

pub(super) async fn revoke_invite(state: &State, user: User, id: i64) -> Outcome {
    require_inviter(&user)?;
    let removed = state
        .db
        .call(move |db| {
            db.execute(
                "DELETE FROM invites WHERE id = ?1 AND role = 'member'",
                [id],
            )
        })
        .await?;
    if removed == 0 {
        return Err(fail(ErrorCode::NotFound, "no such invite"));
    }
    Ok(Response::Ok)
}
