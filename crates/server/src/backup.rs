//! Encrypted backups of a whole server, and restoring them.
//!
//! A backup is a tar archive encrypted with a passphrase in the
//! [age](https://age-encryption.org) format, so it can also be opened with
//! the standard `age` tool. It holds a consistent copy of the database (made
//! with `VACUUM INTO`, safe while the server runs), the server's identity,
//! and the uploaded images.

use std::fs;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use age::secrecy::SecretString;
use anyhow::{Context, bail};

use crate::{DATABASE_FILE, MEDIA_DIR, create_private_dir, identity, now};

const MANIFEST: &str = "campfire-backup.json";
const FORMAT: u32 = 1;
pub const EXTENSION: &str = "campfire-backup";
/// Start of the private working folders, inside the data directory, that
/// hold the plain copy of the database while a backup is made.
const WORK_PREFIX: &str = ".backup-";
/// A working folder this old is left over from a backup that never
/// finished, such as one interrupted by a crash.
const STALE_WORK: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// How much room a server's data takes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiskUsage {
    /// Accounts, messages, and settings.
    pub database: u64,
    pub images: u64,
}

impl DiskUsage {
    pub fn total(&self) -> u64 {
        self.database + self.images
    }
}

fn size_of(path: &Path) -> u64 {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::read_dir(path)
            .map(|entries| entries.flatten().map(|e| size_of(&e.path())).sum())
            .unwrap_or(0),
        Ok(meta) => meta.len(),
        Err(_) => 0,
    }
}

pub fn disk_usage(data_dir: &Path) -> DiskUsage {
    let database = ["", "-wal", "-shm"]
        .iter()
        .map(|suffix| size_of(&data_dir.join(format!("{DATABASE_FILE}{suffix}"))))
        .sum();
    DiskUsage {
        database,
        images: size_of(&data_dir.join(MEDIA_DIR)),
    }
}

/// Write an encrypted backup of the server in `data_dir` to `out`. Works
/// while the server runs. Returns the backup's size in bytes.
pub fn create(data_dir: &Path, out: &Path, passphrase: &str) -> anyhow::Result<u64> {
    if passphrase.chars().count() < 8 {
        bail!("use a passphrase of at least 8 characters");
    }
    let database = data_dir.join(DATABASE_FILE);
    if !database.exists() {
        bail!("there is no server in {}", data_dir.display());
    }
    remove_stale_work(data_dir);
    // The plain copy of the database stays inside the private data
    // directory, never beside the backup, which may be a synced folder.
    let mut scratch = tempfile::Builder::new();
    scratch.prefix(WORK_PREFIX);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        scratch.permissions(fs::Permissions::from_mode(0o700));
    }
    let scratch = scratch.tempdir_in(data_dir).with_context(|| {
        format!(
            "making a working folder in {}; backing up needs to be able to write there",
            data_dir.display()
        )
    })?;
    let snapshot = scratch.path().join(DATABASE_FILE);
    {
        let connection = rusqlite::Connection::open(&database)?;
        connection.busy_timeout(std::time::Duration::from_secs(10))?;
        connection
            .execute("VACUUM INTO ?1", [snapshot.to_string_lossy()])
            .context("copying the database")?;
    }
    let server_name: String = rusqlite::Connection::open(&snapshot)?
        .query_row(
            "SELECT value FROM meta WHERE key = 'server_name'",
            [],
            |row| row.get(0),
        )
        .unwrap_or_default();
    let manifest = serde_json::json!({
        "format": FORMAT,
        "created_at": now(),
        "server_name": server_name,
    });

    let partial = out.with_extension(format!("{EXTENSION}.partial"));
    let file = fs::File::create(&partial)?;
    let encryptor = age::Encryptor::with_user_passphrase(SecretString::from(passphrase.to_owned()));
    let mut writer = encryptor.wrap_output(BufWriter::new(file))?;
    {
        let mut archive = tar::Builder::new(&mut writer);
        archive.mode(tar::HeaderMode::Deterministic);
        let manifest = serde_json::to_vec_pretty(&manifest)?;
        let mut header = tar::Header::new_gnu();
        header.set_size(manifest.len() as u64);
        header.set_mode(0o600);
        header.set_cksum();
        archive.append_data(&mut header, MANIFEST, manifest.as_slice())?;
        archive.append_path_with_name(&snapshot, DATABASE_FILE)?;
        for name in [identity::CERT_FILE, identity::KEY_FILE] {
            archive
                .append_path_with_name(data_dir.join(name), name)
                .with_context(|| format!("adding {name}"))?;
        }
        let media = data_dir.join(MEDIA_DIR);
        if media.is_dir() {
            archive.append_dir_all(MEDIA_DIR, &media)?;
        }
        archive.finish()?;
    }
    let mut inner = writer.finish()?;
    inner.flush()?;
    inner
        .into_inner()
        .map_err(|error| error.into_error())?
        .sync_all()?;
    fs::rename(&partial, out)?;
    Ok(fs::metadata(out)?.len())
}

/// Delete working folders that backups interrupted long ago left behind.
fn remove_stale_work(data_dir: &Path) {
    let Ok(entries) = fs::read_dir(data_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let ours = entry.file_name().to_string_lossy().starts_with(WORK_PREFIX);
        let stale = entry.metadata().is_ok_and(|meta| {
            meta.is_dir()
                && meta
                    .modified()
                    .ok()
                    .and_then(|modified| modified.elapsed().ok())
                    .is_some_and(|age| age > STALE_WORK)
        });
        if ours && stale {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// What a backup says about itself, read without restoring it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupInfo {
    pub server_name: String,
    pub created_at: i64,
}

fn open(backup: &Path, passphrase: &str) -> anyhow::Result<tar::Archive<impl Read>> {
    let file = BufReader::new(fs::File::open(backup).context("opening the backup")?);
    let decryptor = age::Decryptor::new(file).context("that file isn't a Campfire backup")?;
    let identity = age::scrypt::Identity::new(SecretString::from(passphrase.to_owned()));
    let reader = decryptor
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .map_err(|_| anyhow::anyhow!("wrong passphrase, or that isn't a Campfire backup"))?;
    Ok(tar::Archive::new(reader))
}

/// Unpack only plain files and folders, all inside `into`. Campfire never
/// puts links or devices in a backup, so one that has them was made by
/// something else and could write outside the data directory.
fn unpack_entries(archive: &mut tar::Archive<impl Read>, into: &Path) -> anyhow::Result<()> {
    let foreign = || {
        anyhow::anyhow!(
            "that backup holds more than files and folders, so it wasn't made by Campfire"
        )
    };
    // Folders come last, as `Archive::unpack` does them, so their
    // permissions can't stop their files from being written.
    let mut folders = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            folders.push(entry);
        } else if !kind.is_file() || !entry.unpack_in(into)? {
            return Err(foreign());
        }
    }
    for mut folder in folders {
        if !folder.unpack_in(into)? {
            return Err(foreign());
        }
    }
    Ok(())
}

/// Unpack and check a backup into `into`, which must not exist yet.
fn unpack(backup: &Path, passphrase: &str, into: &Path) -> anyhow::Result<BackupInfo> {
    create_private_dir(into)?;
    let mut archive = open(backup, passphrase)?;
    unpack_entries(&mut archive, into).context("unpacking the backup")?;
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read(into.join(MANIFEST)).context("the backup has no description")?,
    )?;
    if manifest["format"].as_u64() != Some(u64::from(FORMAT)) {
        bail!("this backup was made by a newer Campfire; update first");
    }
    for name in [DATABASE_FILE, identity::CERT_FILE, identity::KEY_FILE] {
        if !into.join(name).is_file() {
            bail!("the backup is missing {name}");
        }
    }
    let connection = rusqlite::Connection::open(into.join(DATABASE_FILE))?;
    let check: String = connection.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if check != "ok" {
        bail!("the database in the backup is damaged: {check}");
    }
    fs::remove_file(into.join(MANIFEST))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for name in [identity::CERT_FILE, identity::KEY_FILE] {
            fs::set_permissions(into.join(name), fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(BackupInfo {
        server_name: manifest["server_name"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        created_at: manifest["created_at"].as_i64().unwrap_or_default(),
    })
}

/// Read a backup's name and date, checking the passphrase.
pub fn inspect(backup: &Path, passphrase: &str) -> anyhow::Result<BackupInfo> {
    let mut archive = open(backup, passphrase)?;
    for entry in archive.entries()? {
        let mut entry = entry?;
        if entry.path()?.as_os_str() == MANIFEST {
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            let manifest: serde_json::Value = serde_json::from_slice(&bytes)?;
            return Ok(BackupInfo {
                server_name: manifest["server_name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                created_at: manifest["created_at"].as_i64().unwrap_or_default(),
            });
        }
    }
    bail!("that file isn't a Campfire backup")
}

/// Replace the server in `data_dir` with the one in `backup`. The server must
/// be stopped. The data it replaces is kept beside it, and that folder is
/// returned.
pub fn restore(
    backup: &Path,
    passphrase: &str,
    data_dir: &Path,
) -> anyhow::Result<Option<PathBuf>> {
    let parent = data_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let name = data_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "campfire-data".into());
    let staging = parent.join(format!(".{name}.restoring"));
    if staging.exists() {
        fs::remove_dir_all(&staging)?;
    }
    if let Err(error) = unpack(backup, passphrase, &staging) {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    let kept = if data_dir.exists() {
        let kept = parent.join(format!("{name}.before-restore-{}", now()));
        fs::rename(data_dir, &kept).context("moving the current data aside")?;
        Some(kept)
    } else {
        None
    };
    fs::rename(&staging, data_dir).context("putting the restored data in place")?;
    Ok(kept)
}

/// Delete the oldest of the backups in `folder` whose file names `ours`
/// accepts, so at most `keep` of those remain. Every other file, other
/// backups included, is left alone. Returns how many were deleted.
pub fn prune(folder: &Path, keep: usize, ours: impl Fn(&str) -> bool) -> std::io::Result<usize> {
    let mut backups: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(folder)?
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == EXTENSION))
        .filter(|e| e.file_name().to_str().is_some_and(&ours))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    backups.sort();
    let excess = backups.len().saturating_sub(keep);
    for (_, path) in backups.iter().take(excess) {
        fs::remove_file(path)?;
    }
    Ok(excess)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn server(dir: &Path) {
        create_private_dir(dir).unwrap();
        identity::load_or_create(dir).unwrap();
        let db = Db::open(&dir.join(DATABASE_FILE), "Backup Test").unwrap();
        db.lock()
            .execute_batch(
                "INSERT INTO users(username, password_hash, role, created_at) VALUES ('ash', 'x', 'owner', 1);
                 INSERT INTO messages(channel_id, author_id, body, created_at) VALUES (1, 1, 'remember me', 2);",
            )
            .unwrap();
        fs::create_dir_all(dir.join(MEDIA_DIR)).unwrap();
        fs::write(dir.join(MEDIA_DIR).join("1"), b"picture").unwrap();
    }

    #[test]
    fn backups_restore_everything() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("server");
        server(&data);
        let cert = fs::read(data.join(identity::CERT_FILE)).unwrap();
        let out = root.path().join("first.campfire-backup");
        let size = create(&data, &out, "correct horse").unwrap();
        assert!(size > 0);
        let plain = fs::read(&out).unwrap();
        assert!(!plain.windows(11).any(|w| w == b"remember me"), "encrypted");

        assert!(inspect(&out, "wrong horse!").is_err());
        assert_eq!(
            inspect(&out, "correct horse").unwrap().server_name,
            "Backup Test"
        );
        assert!(restore(&out, "wrong horse!", &data).is_err());
        assert!(data.exists(), "a failed restore leaves the server alone");

        fs::write(data.join(MEDIA_DIR).join("1"), b"changed").unwrap();
        let kept = restore(&out, "correct horse", &data).unwrap().unwrap();
        assert!(kept.exists());
        assert_eq!(fs::read(data.join(identity::CERT_FILE)).unwrap(), cert);
        assert_eq!(
            fs::read(data.join(MEDIA_DIR).join("1")).unwrap(),
            b"picture"
        );
        let db = Db::open(&data.join(DATABASE_FILE), "ignored").unwrap();
        let body: String = db
            .lock()
            .query_row("SELECT body FROM messages", [], |row| row.get(0))
            .unwrap();
        assert_eq!(body, "remember me");
        assert!(disk_usage(&data).images >= 7);
    }

    #[test]
    fn the_plain_database_copy_stays_in_the_data_directory() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("server");
        server(&data);
        let stale = data.join(format!("{WORK_PREFIX}crashed"));
        fs::create_dir(&stale).unwrap();
        let old = std::time::SystemTime::now() - 2 * STALE_WORK;
        fs::File::open(&stale).unwrap().set_modified(old).unwrap();
        let synced = root.path().join("Documents");
        fs::create_dir(&synced).unwrap();
        create(&data, &synced.join("a.campfire-backup"), "correct horse").unwrap();
        let beside: Vec<_> = fs::read_dir(&synced).unwrap().flatten().collect();
        assert_eq!(beside.len(), 1, "only the encrypted backup");
        let leftovers = fs::read_dir(&data)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(WORK_PREFIX))
            .count();
        assert_eq!(
            leftovers, 0,
            "its own working folder and the stale one are gone"
        );
    }

    /// An encrypted archive built by hand, as someone else's tool might.
    fn seal(path: &Path, build: impl FnOnce(&mut tar::Builder<&mut Vec<u8>>)) {
        let mut archive = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut archive);
            build(&mut builder);
            builder.finish().unwrap();
        }
        let encryptor =
            age::Encryptor::with_user_passphrase(SecretString::from("correct horse".to_owned()));
        let mut sealed = Vec::new();
        let mut writer = encryptor.wrap_output(&mut sealed).unwrap();
        writer.write_all(&archive).unwrap();
        writer.finish().unwrap();
        fs::write(path, sealed).unwrap();
    }

    #[test]
    fn restore_refuses_links() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("server");
        server(&data);
        let out = root.path().join("linked.campfire-backup");
        seal(&out, |builder| {
            let manifest = br#"{"format": 1}"#;
            let mut header = tar::Header::new_gnu();
            header.set_size(manifest.len() as u64);
            header.set_mode(0o600);
            header.set_cksum();
            builder
                .append_data(&mut header, MANIFEST, &manifest[..])
                .unwrap();
            let mut link = tar::Header::new_gnu();
            link.set_entry_type(tar::EntryType::Symlink);
            link.set_size(0);
            builder
                .append_link(&mut link, identity::KEY_FILE, "../../somewhere-else")
                .unwrap();
        });
        let error = restore(&out, "correct horse", &data).unwrap_err();
        assert!(
            format!("{error:#}").contains("files and folders"),
            "{error:#}"
        );
        assert!(
            data.join(DATABASE_FILE).exists(),
            "the server is left alone"
        );
    }

    #[test]
    fn old_backups_are_pruned() {
        let root = tempfile::tempdir().unwrap();
        for index in 0..5 {
            fs::write(root.path().join(format!("{index}.campfire-backup")), b"x").unwrap();
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        fs::write(root.path().join("notes.txt"), b"keep").unwrap();
        assert_eq!(prune(root.path(), 3, |_| true).unwrap(), 2);
        assert!(!root.path().join("0.campfire-backup").exists());
        assert!(root.path().join("4.campfire-backup").exists());
        assert!(root.path().join("notes.txt").exists());
    }
}
