//! Uploading and downloading images, and the server's GIF library.

use campfire_proto::{
    Attachment, ErrorCode, Event, Gif, GifId, MediaId, MediaKind, Response, User, UserId, validate,
};
use rusqlite::{OptionalExtension, params};

use super::{Failure, Outcome, Payload, Reply, blocking, fail, pace};
use crate::{State, db, media, now};

const GIF_RESULTS: usize = 60;
const NAME_MAX_CHARS: usize = 100;

fn clean_name(raw: &str, mime: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let stem: String = base
        .rsplit_once('.')
        .map_or(base, |(stem, _)| stem)
        .chars()
        .filter(|c| !c.is_control() && !validate::is_invisible(*c))
        .take(NAME_MAX_CHARS)
        .collect();
    let stem = if stem.trim().is_empty() {
        "image"
    } else {
        stem.trim()
    };
    let extension = match mime {
        "image/png" => "png",
        "image/gif" => "gif",
        _ => "jpg",
    };
    format!("{stem}.{extension}")
}

pub(super) async fn upload(state: &State, user: User, name: String, bytes: Vec<u8>) -> Outcome {
    let incoming = bytes.len() as u64;
    let (used, limit) = state
        .db
        .call(|db| -> rusqlite::Result<_> {
            Ok((db::storage_used(db)?, db::settings(db)?.storage_limit_bytes))
        })
        .await?;
    if used + incoming > limit {
        return Err(fail(
            ErrorCode::StorageFull,
            "the server's image storage is full; ask an admin to make room",
        ));
    }
    let processed = {
        let _permit = state
            .media_jobs
            .acquire()
            .await
            .map_err(|error| Failure::Internal(error.into()))?;
        blocking(move || media::process(&bytes)).await
    }
    .map_err(|error| fail(ErrorCode::InvalidInput, error.to_string()))?;

    let name = clean_name(&name, processed.mime);
    let media_dir = state.media_dir.clone();
    let attachment = state
        .db
        .call(move |db| -> Outcome<Attachment> {
            let transaction = db.transaction()?;
            let size = processed.data.len() as u64;
            let thumb_size = processed.thumb.len() as u64;
            if db::storage_used(&transaction)? + size + thumb_size
                > db::settings(&transaction)?.storage_limit_bytes
            {
                return Err(fail(
                    ErrorCode::StorageFull,
                    "the server's image storage is full; ask an admin to make room",
                ));
            }
            transaction.execute(
                "INSERT INTO media(uploader_id, kind, mime, name, size, thumb_size, width, height, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    user.id,
                    match processed.kind {
                        MediaKind::Image => "image",
                        MediaKind::Animation => "animation",
                    },
                    processed.mime,
                    name,
                    size,
                    thumb_size,
                    processed.width,
                    processed.height,
                    now()
                ],
            )?;
            let id = transaction.last_insert_rowid();
            std::fs::write(media_dir.join(id.to_string()), &processed.data)?;
            std::fs::write(media_dir.join(format!("{id}.thumb")), &processed.thumb)?;
            transaction.commit()?;
            Ok(Attachment {
                id,
                kind: processed.kind,
                mime: processed.mime.into(),
                name,
                size,
                width: processed.width,
                height: processed.height,
            })
        })
        .await?;
    Ok(Response::Attachment(attachment))
}

/// Whether `reader` may fetch an image: their own upload, a library GIF, or
/// an attachment in a channel they can read.
fn visible(
    db: &rusqlite::Connection,
    media: MediaId,
    reader: UserId,
) -> rusqlite::Result<Option<Attachment>> {
    db.query_row(
        &format!(
            "SELECT {} FROM media md WHERE md.id = ?1 AND (
                md.uploader_id = ?2
                OR EXISTS (SELECT 1 FROM gifs WHERE media_id = md.id)
                OR EXISTS (
                    SELECT 1 FROM attachments a
                    JOIN messages m ON m.id = a.message_id
                    JOIN channels c ON c.id = m.channel_id
                    WHERE a.media_id = md.id AND (c.kind = 'text' OR EXISTS (
                        SELECT 1 FROM channel_members cm
                        WHERE cm.channel_id = c.id AND cm.user_id = ?2))))",
            db::prefixed("md", db::MEDIA_COLUMNS)
        ),
        params![media, reader],
        |row| db::media_row_at(row, 0),
    )
    .optional()
}

pub(super) async fn download(
    state: &State,
    user: User,
    media: MediaId,
    thumbnail: bool,
) -> Outcome<Reply> {
    let attachment = state
        .db
        .call(move |db| visible(db, media, user.id))
        .await?
        .ok_or_else(|| fail(ErrorCode::NotFound, "that image is gone"))?;
    let path = state.media_path(media, thumbnail);
    if thumbnail {
        let bytes = tokio::fs::read(&path).await?;
        return Ok(Reply {
            response: Response::Payload {
                size: bytes.len() as u64,
                mime: media::sniff_mime(&bytes).into(),
            },
            payload: Some(Payload::Bytes(bytes)),
        });
    }
    let size = tokio::fs::metadata(&path).await?.len();
    Ok(Reply {
        response: Response::Payload {
            size,
            mime: attachment.mime,
        },
        payload: Some(Payload::File(path)),
    })
}

fn gif_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Gif> {
    Ok(Gif {
        id: row.get(0)?,
        tags: row
            .get::<_, String>(1)?
            .split(' ')
            .filter(|tag| !tag.is_empty())
            .map(str::to_owned)
            .collect(),
        added_by: row.get(2)?,
        added_at: row.get(3)?,
        uses: row.get(4)?,
        media: db::media_row_at(row, 5)?,
    })
}

fn gif_select() -> String {
    format!(
        "SELECT g.id, g.tags, g.added_by, g.created_at, g.uses, {} FROM gifs g
         JOIN media md ON md.id = g.media_id",
        db::prefixed("md", db::MEDIA_COLUMNS)
    )
}

pub(super) async fn search_gifs(state: &State, query: String) -> Outcome {
    // Tags are letters, digits, and '-', so anything else can't match and is
    // dropped, which also keeps LIKE wildcards out.
    let words: Vec<String> = query
        .split_whitespace()
        .map(|word| {
            word.to_lowercase()
                .chars()
                .filter(|c| c.is_alphanumeric() || *c == '-')
                .collect::<String>()
        })
        .filter(|word| !word.is_empty())
        .take(8)
        .collect();
    let gifs = state
        .db
        .call(move |db| -> rusqlite::Result<Vec<Gif>> {
            let mut sql = gif_select();
            sql.push_str(" WHERE 1");
            for index in 1..=words.len() {
                sql.push_str(&format!(" AND (' ' || g.tags) LIKE ?{index}"));
            }
            sql.push_str(&format!(
                " ORDER BY g.uses DESC, g.id DESC LIMIT {GIF_RESULTS}"
            ));
            let patterns: Vec<String> = words.iter().map(|word| format!("% {word}%")).collect();
            db.prepare(&sql)?
                .query_map(rusqlite::params_from_iter(patterns), gif_row)?
                .collect()
        })
        .await?;
    Ok(Response::Gifs(gifs))
}

pub(super) async fn add_gif(
    state: &State,
    user: User,
    media: MediaId,
    tags: Vec<String>,
) -> Outcome {
    let tags = validate::gif_tags(&tags)?.join(" ");
    pace(&state.edit_limiter, user.id)?;
    let gif = state
        .db
        .call(move |db| -> Outcome<Gif> {
            let attachment = visible(db, media, user.id)?
                .ok_or_else(|| fail(ErrorCode::NotFound, "that GIF is gone"))?;
            if attachment.kind != MediaKind::Animation {
                return Err(fail(
                    ErrorCode::InvalidInput,
                    "only animated GIFs go in the library",
                ));
            }
            let (listed, shareable): (bool, bool) = db.query_row(
                "SELECT EXISTS (SELECT 1 FROM gifs WHERE media_id = ?1),
                        EXISTS (SELECT 1 FROM media WHERE id = ?1 AND uploader_id = ?2)
                        OR EXISTS (
                            SELECT 1 FROM attachments a
                            JOIN messages m ON m.id = a.message_id
                            JOIN channels c ON c.id = m.channel_id
                            WHERE a.media_id = ?1 AND c.kind = 'text')",
                params![media, user.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if listed {
                return Err(fail(
                    ErrorCode::Conflict,
                    "that GIF is already in the library",
                ));
            }
            // A GIF someone shared only in a private conversation stays
            // there; the library takes your own uploads and what was posted
            // in a channel.
            if !shareable {
                return Err(fail(
                    ErrorCode::Forbidden,
                    "a GIF shared in a private conversation can't go in the library",
                ));
            }
            let inserted = db.execute(
                "INSERT INTO gifs(media_id, tags, added_by, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![media, tags, user.id, now()],
            );
            match inserted {
                Err(error) if super::is_unique_violation(&error) => {
                    return Err(fail(
                        ErrorCode::Conflict,
                        "that GIF is already in the library",
                    ));
                }
                other => other?,
            };
            let id = db.last_insert_rowid();
            Ok(db.query_row(&format!("{} WHERE g.id = ?1", gif_select()), [id], gif_row)?)
        })
        .await?;
    state.publish(Event::GifAdded(gif.clone()));
    Ok(Response::Gif(gif))
}

pub(super) async fn remove_gif(state: &State, user: User, id: GifId) -> Outcome {
    pace(&state.edit_limiter, user.id)?;
    let removed = state
        .db
        .call(move |db| -> Outcome<Vec<MediaId>> {
            let (media, added_by): (MediaId, Option<UserId>) = db
                .query_row(
                    "SELECT media_id, added_by FROM gifs WHERE id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?
                .ok_or_else(|| fail(ErrorCode::NotFound, "no such GIF"))?;
            if added_by != Some(user.id) && !user.role.can_moderate() {
                return Err(fail(
                    ErrorCode::Forbidden,
                    "only whoever added a GIF, or a moderator, can remove it",
                ));
            }
            let transaction = db.transaction()?;
            transaction.execute("DELETE FROM gifs WHERE id = ?1", [id])?;
            let removed = db::delete_unreferenced_media(&transaction, &[media])?;
            transaction.commit()?;
            Ok(removed)
        })
        .await?;
    state.remove_media_files(removed).await;
    state.publish(Event::GifRemoved(id));
    Ok(Response::Ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_names_are_cleaned() {
        assert_eq!(
            clean_name("C:\\Users\\me\\IMG_0001.HEIC.jpeg", "image/jpeg"),
            "IMG_0001.HEIC.jpg"
        );
        assert_eq!(clean_name("../../etc/passwd", "image/png"), "passwd.png");
        assert_eq!(clean_name("", "image/gif"), "image.gif");
        assert_eq!(
            clean_name("cat\u{202E}gnp.exe.png", "image/png"),
            "catgnp.exe.png"
        );
    }
}
