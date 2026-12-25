//! The copy that a project folder update makes of a Realm, and the way back from it.
//! docs/commands.md#update-a-project-folder lists what each interruption leaves.

use crate::project::{create_private_dir, ProjectLayout};
use crate::{Error, Result};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub(super) const DATA: &str = "native-data";

/// The parts of `.lyracore/` that nothing can make again. The data comes first: a restore moves it
/// first, and `restore_begun` reads that.
const PARTS: [&str; 3] = [DATA, "native-jwt", "native-owner-token"];

/// Maps a file with several names to its first copy. Snapshots share their unchanged objects.
type Links = HashMap<(u64, u64), PathBuf>;

pub(super) struct Backup {
    state_dir: PathBuf,
}

/// Holds the lock that a Native Host takes on its data, so that no Host opens the data meanwhile.
pub(super) struct DataLock(Option<File>);

impl Drop for DataLock {
    fn drop(&mut self) {
        if let Some(file) = &self.0 {
            let _ = rustix::fs::flock(file, rustix::fs::FlockOperation::Unlock);
        }
    }
}

impl Backup {
    pub(super) fn of(project: &ProjectLayout) -> Self {
        Self {
            state_dir: project.state_dir.clone(),
        }
    }

    fn dir(&self) -> PathBuf {
        self.state_dir.join("backups")
    }

    /// The copy of an update that runs now or was interrupted.
    pub(super) fn copy(&self) -> PathBuf {
        self.dir().join("update")
    }

    /// The copy from before the last successful update.
    pub(super) fn previous(&self) -> PathBuf {
        self.dir().join("previous")
    }

    /// What a failed update left.
    pub(super) fn failed(&self) -> PathBuf {
        self.dir().join("failed")
    }

    pub(super) fn has_data(&self) -> Result<bool> {
        exists(&self.state_dir.join(DATA))
    }

    /// Refuses parts that a rename inside `.lyracore/` could not put back.
    pub(super) fn require_movable(&self) -> Result<()> {
        let device = fs::metadata(&self.state_dir)?.dev();
        for part in PARTS {
            let path = self.state_dir.join(part);
            if !exists(&path)? {
                continue;
            }
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() || metadata.dev() != device {
                return Err(Error::State(format!(
                    "{} is a link or is on another disk, so an update could not put it back after a \
                     failure. Move it into {} first. Nothing was changed.",
                    path.display(),
                    self.state_dir.display()
                )));
            }
        }
        Ok(())
    }

    /// The bytes that a full copy takes.
    pub(super) fn size(&self) -> Result<u64> {
        let mut seen = Links::new();
        let mut total = 0;
        for part in PARTS {
            let path = self.state_dir.join(part);
            if exists(&path)? {
                total += size_of(&path, &mut seen)?;
            }
        }
        Ok(total)
    }

    pub(super) fn lock_data(&self) -> Result<DataLock> {
        let file = match File::open(self.state_dir.join(DATA).join("spacetime.pid")) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(DataLock(None)),
            Err(error) => return Err(error.into()),
        };
        rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive).map_err(
            |_| {
                Error::Process(format!(
                    "a Native Host uses the data in {}. Stop it, then run `lyracore update` again.",
                    self.state_dir.join(DATA).display()
                ))
            },
        )?;
        Ok(DataLock(Some(file)))
    }

    /// Copies the Realm and returns the parts that exist. The copy is on disk when this returns.
    pub(super) fn make(&self, clone: bool) -> Result<Vec<String>> {
        self.discard()?;
        let copy = self.copy();
        create_private_dir(&copy)?;
        // A restore on a full disk must not need to make it.
        create_private_dir(&self.failed())?;
        let mut copied = Vec::new();
        let mut links = Links::new();
        for part in PARTS {
            let from = self.state_dir.join(part);
            if exists(&from)? {
                copy_tree(&from, &copy.join(part), clone, &mut links)?;
                copied.push(part.to_owned());
            }
        }
        // For an Operator who puts this copy back by hand. A restore never needs it.
        fs::copy(
            self.state_dir.join("project.json"),
            copy.join("project.json"),
        )?;
        sync_tree(&copy)?;
        sync_dir(&self.dir())?;
        sync_dir(&self.state_dir)?;
        Ok(copied)
    }

    /// Deletes a copy that no update needs.
    pub(super) fn discard(&self) -> Result<()> {
        remove(&self.copy())
    }

    /// Whether a restore moved a part already. Until then, the copy is complete.
    pub(super) fn restore_begun(&self, copied: &[String]) -> Result<bool> {
        for part in copied {
            if !exists(&self.copy().join(part))? || !exists(&self.state_dir.join(part))? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Puts the copy back with renames, so it needs no disk space. It deletes neither the copy nor
    /// what the update left. After an interruption, a second call does the rest.
    pub(super) fn put_back(&self, copied: &[String]) -> Result<()> {
        let failed = self.failed();
        if !self.restore_begun(copied)? {
            for part in PARTS {
                remove(&failed.join(part))?;
            }
        }
        create_private_dir(&failed)?;
        for part in PARTS {
            let live = self.state_dir.join(part);
            let saved = self.copy().join(part);
            let set_aside = failed.join(part);
            let in_copy = copied.iter().any(|copied| copied == part);
            if in_copy && !exists(&saved)? {
                continue;
            }
            if exists(&live)? {
                if exists(&set_aside)? {
                    return Err(Error::State(format!(
                        "both {} and {} exist. Move the one that you do not need out of {}.",
                        live.display(),
                        set_aside.display(),
                        self.state_dir.display()
                    )));
                }
                fs::rename(&live, &set_aside)?;
                sync_dir(&failed)?;
            }
            if in_copy {
                fs::rename(&saved, &live)?;
            }
            sync_dir(&self.state_dir)?;
        }
        self.discard()
    }

    /// Keeps the copy of a successful update as the one backup.
    pub(super) fn keep(&self) -> Result<()> {
        if exists(&self.copy())? {
            remove(&self.previous())?;
            fs::rename(self.copy(), self.previous())?;
            sync_dir(&self.dir())?;
        }
        remove(&self.failed())
    }
}

/// Replaces `path` so that a crash leaves the old file or the new one.
pub(super) fn replace_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    sync_dir(parent)
}

pub(super) fn remove(path: &Path) -> Result<()> {
    let removed = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match removed {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(at(path, "cannot delete", &error)),
        _ => Ok(()),
    }
}

/// Unlike `Path::exists`, reports an error instead of "no", and does not follow a link.
pub(super) fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(at(path, "cannot read", &error)),
    }
}

pub(super) fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn at(path: &Path, what: &str, error: &std::io::Error) -> Error {
    Error::State(format!("{what} {}: {error}", path.display()))
}

fn size_of(path: &Path, seen: &mut Links) -> Result<u64> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() {
        let mut total = 0;
        for entry in fs::read_dir(path)? {
            total += size_of(&entry?.path(), seen)?;
        }
        return Ok(total);
    }
    let key = (metadata.dev(), metadata.ino());
    if metadata.nlink() > 1 && seen.insert(key, PathBuf::new()).is_some() {
        return Ok(0);
    }
    Ok(metadata.len())
}

fn copy_tree(from: &Path, to: &Path, clone: bool, links: &mut Links) -> Result<()> {
    let metadata = fs::symlink_metadata(from)?;
    let kind = metadata.file_type();
    if kind.is_dir() {
        create_private_dir(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            copy_tree(&entry.path(), &to.join(entry.file_name()), clone, links)?;
        }
        fs::set_permissions(to, metadata.permissions())?;
        return Ok(());
    }
    if kind.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(from)?, to)?;
        return Ok(());
    }
    if !kind.is_file() {
        return Err(Error::State(format!(
            "{} is not an ordinary file, so it cannot be copied",
            from.display()
        )));
    }
    let key = (metadata.dev(), metadata.ino());
    if let Some(first) = links.get(&key) {
        return fs::hard_link(first, to).map_err(|error| at(from, "cannot copy", &error));
    }
    copy_file(from, to, clone).map_err(|error| at(from, "cannot copy", &error))?;
    if fs::metadata(to)?.len() != metadata.len() {
        return Err(Error::State(format!(
            "{} changed while it was copied",
            from.display()
        )));
    }
    if metadata.nlink() > 1 {
        links.insert(key, to.to_owned());
    }
    Ok(())
}

fn copy_file(from: &Path, to: &Path, clone: bool) -> std::io::Result<()> {
    if clone && clone_file(from, to)? {
        return Ok(());
    }
    fs::copy(from, to).map(|_| ())
}

/// Shares the blocks of `from` where the file system can, and says whether it did.
#[cfg(target_os = "linux")]
pub(super) fn clone_file(from: &Path, to: &Path) -> std::io::Result<bool> {
    let source = File::open(from)?;
    let target = File::create(to)?;
    if rustix::fs::ioctl_ficlone(&target, &source).is_err() {
        return Ok(false);
    }
    target.set_permissions(source.metadata()?.permissions())?;
    Ok(true)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn clone_file(_from: &Path, _to: &Path) -> std::io::Result<bool> {
    Ok(false)
}

/// One call for the whole file system: a snapshot can hold many thousands of small files.
#[cfg(target_os = "linux")]
pub(super) fn sync_tree(tree: &Path) -> Result<()> {
    rustix::fs::syncfs(File::open(tree)?).map_err(std::io::Error::from)?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(super) fn sync_tree(tree: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(tree)?;
    if metadata.is_dir() {
        for entry in fs::read_dir(tree)? {
            sync_tree(&entry?.path())?;
        }
    }
    if metadata.is_dir() || metadata.is_file() {
        File::open(tree)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A `.lyracore/` with data, a key and a token.
    fn backup(tmp: &TempDir) -> Backup {
        let state_dir = tmp.path().to_owned();
        fs::create_dir_all(state_dir.join("native-data/snapshots")).unwrap();
        fs::create_dir(state_dir.join("native-jwt")).unwrap();
        for (file, text) in [
            ("project.json", "{}"),
            ("native-data/log", "old log"),
            ("native-data/snapshots/a", "object"),
            ("native-jwt/id_ecdsa", "key"),
            ("native-owner-token", "token"),
        ] {
            fs::write(state_dir.join(file), text).unwrap();
        }
        fs::hard_link(
            state_dir.join("native-data/snapshots/a"),
            state_dir.join("native-data/snapshots/b"),
        )
        .unwrap();
        Backup { state_dir }
    }

    fn read(path: PathBuf) -> String {
        fs::read_to_string(path).unwrap()
    }

    #[test]
    fn a_copy_holds_every_part_and_keeps_shared_objects_shared() {
        let tmp = TempDir::new().unwrap();
        let backup = backup(&tmp);
        std::os::unix::fs::symlink("log", tmp.path().join("native-data/link")).unwrap();
        let log = tmp.path().join("native-data/log");
        let mut permissions = fs::metadata(&log).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o600);
        fs::set_permissions(&log, permissions).unwrap();

        // "log" is 3 bytes for the link itself, and the shared object counts once.
        assert_eq!(backup.size().unwrap(), 7 + 3 + 6 + 3 + 5);
        for clone in [false, true] {
            let copied = backup.make(clone).unwrap();
            assert_eq!(copied, PARTS);
            let copy = backup.copy();
            assert_eq!(read(copy.join("native-data/log")), "old log");
            assert_eq!(read(copy.join("native-data/snapshots/b")), "object");
            assert_eq!(read(copy.join("native-jwt/id_ecdsa")), "key");
            assert_eq!(read(copy.join("native-owner-token")), "token");
            assert_eq!(read(copy.join("project.json")), "{}");
            assert_eq!(
                fs::read_link(copy.join("native-data/link")).unwrap(),
                Path::new("log")
            );
            let mode = fs::metadata(copy.join("native-data/log")).unwrap().mode();
            assert_eq!(mode & 0o777, 0o600);
            let shared = fs::metadata(copy.join("native-data/snapshots/a")).unwrap();
            assert_eq!(shared.nlink(), 2);
            assert!(!backup.restore_begun(&copied).unwrap());
        }
    }

    #[test]
    fn a_restore_returns_the_copy_and_keeps_what_the_update_left() {
        let tmp = TempDir::new().unwrap();
        let backup = backup(&tmp);
        fs::remove_dir_all(tmp.path().join("native-jwt")).unwrap();
        let copied = backup.make(false).unwrap();
        fs::write(tmp.path().join("native-data/log"), "new log").unwrap();
        fs::create_dir(tmp.path().join("native-jwt")).unwrap();
        let older = backup.failed().join("native-data/older");
        fs::create_dir_all(older.parent().unwrap()).unwrap();
        fs::write(&older, "").unwrap();

        backup.put_back(&copied).unwrap();

        assert_eq!(read(tmp.path().join("native-data/log")), "old log");
        assert_eq!(read(tmp.path().join("native-owner-token")), "token");
        assert!(!tmp.path().join("native-jwt").exists());
        assert_eq!(read(backup.failed().join("native-data/log")), "new log");
        assert!(backup.failed().join("native-jwt").is_dir());
        assert!(!older.exists());
        assert!(!backup.copy().exists());
    }

    #[test]
    fn a_restore_that_stops_between_any_two_renames_can_finish() {
        // Each step is one rename of the data and the token, in the order that a restore makes them.
        for done in 1..=4 {
            let tmp = TempDir::new().unwrap();
            let backup = backup(&tmp);
            fs::remove_dir_all(tmp.path().join("native-jwt")).unwrap();
            let copied = backup.make(false).unwrap();
            fs::write(tmp.path().join("native-data/log"), "new log").unwrap();
            fs::write(tmp.path().join("native-owner-token"), "new token").unwrap();
            fs::create_dir_all(backup.failed()).unwrap();
            let steps = ["native-data", "native-owner-token"].map(|part| {
                [
                    (tmp.path().join(part), backup.failed().join(part)),
                    (backup.copy().join(part), tmp.path().join(part)),
                ]
            });
            for (from, to) in steps.iter().flatten().take(done) {
                fs::rename(from, to).unwrap();
            }
            assert!(backup.restore_begun(&copied).unwrap(), "after {done}");

            backup.put_back(&copied).unwrap();

            assert_eq!(read(tmp.path().join("native-data/log")), "old log");
            assert_eq!(read(tmp.path().join("native-owner-token")), "token");
            assert_eq!(read(backup.failed().join("native-data/log")), "new log");
            assert_eq!(
                read(backup.failed().join("native-owner-token")),
                "new token"
            );
            assert!(!backup.copy().exists());
        }
    }

    #[test]
    fn a_restore_does_not_overwrite_data_that_appeared_meanwhile() {
        let tmp = TempDir::new().unwrap();
        let backup = backup(&tmp);
        let copied = backup.make(false).unwrap();
        fs::create_dir_all(backup.failed()).unwrap();
        fs::rename(
            tmp.path().join("native-data"),
            backup.failed().join("native-data"),
        )
        .unwrap();
        fs::remove_file(backup.copy().join("native-owner-token")).unwrap();
        fs::create_dir(tmp.path().join("native-data")).unwrap();

        let error = backup.put_back(&copied).unwrap_err().to_string();

        assert!(error.contains("both"), "{error}");
        assert_eq!(read(backup.copy().join("native-data/log")), "old log");
    }

    #[test]
    fn a_successful_update_keeps_one_backup() {
        let tmp = TempDir::new().unwrap();
        let backup = backup(&tmp);
        for text in ["first", "second"] {
            fs::write(tmp.path().join("native-data/log"), text).unwrap();
            backup.make(false).unwrap();
            fs::create_dir_all(backup.failed()).unwrap();
            // The second call is the one after an interruption.
            backup.keep().unwrap();
            backup.keep().unwrap();
            assert_eq!(read(backup.previous().join("native-data/log")), text);
            assert!(!backup.copy().exists());
            assert!(!backup.failed().exists());
        }
    }

    #[test]
    fn data_that_a_host_uses_cannot_be_locked() {
        let tmp = TempDir::new().unwrap();
        let backup = backup(&tmp);
        drop(backup.lock_data().unwrap());
        let pid_file = tmp.path().join("native-data/spacetime.pid");
        fs::write(&pid_file, "42").unwrap();
        drop(backup.lock_data().unwrap());
        let host = File::open(&pid_file).unwrap();
        rustix::fs::flock(&host, rustix::fs::FlockOperation::LockExclusive).unwrap();
        let error = backup.lock_data().err().unwrap().to_string();
        assert!(error.contains("a Native Host uses the data"), "{error}");
    }

    #[test]
    fn data_behind_a_link_is_refused_before_any_change() {
        let tmp = TempDir::new().unwrap();
        let backup = backup(&tmp);
        backup.require_movable().unwrap();
        fs::rename(tmp.path().join("native-data"), tmp.path().join("elsewhere")).unwrap();
        std::os::unix::fs::symlink("elsewhere", tmp.path().join("native-data")).unwrap();
        let error = backup.require_movable().unwrap_err().to_string();
        assert!(error.contains("is a link"), "{error}");
    }
}
