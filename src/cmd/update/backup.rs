//! The copy that a project folder update makes of a Realm, and the way back from it.
//! docs/commands.md#update-a-project-folder lists what each interruption leaves.

use crate::project::{create_private_dir, ProjectLayout};
use crate::{Error, Result};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub(super) const DATA: &str = "native-data";
const RECORD: &str = "project.json";

/// The parts of `.lyracore/` that nothing can make again.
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

    /// Where a restore puts what the update left. It exists only from the first step of a restore.
    fn set_aside(&self) -> PathBuf {
        self.copy().join("failed")
    }

    /// Becomes `set_aside`, so that a restore on a full disk need not make a folder.
    fn spare(&self) -> PathBuf {
        self.copy().join("restore")
    }

    /// What failed updates left, by number. Only the Operator deletes it.
    pub(super) fn failed(&self) -> Result<BTreeMap<u64, PathBuf>> {
        let mut found = BTreeMap::new();
        for entry in if_present(fs::read_dir(self.dir()))?.into_iter().flatten() {
            let entry = entry?;
            let name = entry.file_name();
            let number = match name.to_str().and_then(|name| name.strip_prefix("failed")) {
                Some("") => Some(1),
                Some(rest) => rest.strip_prefix('-').and_then(|n| n.parse().ok()),
                None => None,
            };
            if let Some(number) = number {
                found.insert(number, entry.path());
            }
        }
        Ok(found)
    }

    pub(super) fn has_data(&self) -> Result<bool> {
        exists(&self.state_dir.join(DATA))
    }

    /// Whether the copy is complete and the update still has data to work on. A restore moves the parts
    /// one by one, so half of a restore by hand is neither.
    fn is_untouched(&self, copied: &[String]) -> Result<bool> {
        for part in copied.iter().map(String::as_str).chain([RECORD]) {
            if !exists(&self.copy().join(part))? {
                return Ok(false);
            }
        }
        self.has_data()
    }

    /// Whether the Operator moved every part of the copy back.
    fn is_returned(&self, copied: &[String]) -> Result<bool> {
        for part in copied {
            if exists(&self.copy().join(part))? {
                return Ok(false);
            }
        }
        self.has_data()
    }

    /// Refuses data that only a part of a return to the copy by hand can have left.
    pub(super) fn require_untouched(&self, copied: &[String]) -> Result<()> {
        if self.is_untouched(copied)? {
            return Ok(());
        }
        Err(Error::State(format!(
            "a return to {} by hand did not finish, so {} and that folder each hold a part of the data. \
             Nothing was changed. Do the steps that `lyracore update --check` shows. You can repeat them.",
            self.copy().display(),
            self.state_dir.display()
        )))
    }

    pub(super) fn is_untouched_or_returned(&self, copied: &[String]) -> Result<bool> {
        Ok(self.is_returned(copied)? || self.is_untouched(copied)?)
    }

    pub(super) fn require_untouched_or_returned(&self, copied: &[String]) -> Result<()> {
        if self.is_returned(copied)? {
            return Ok(());
        }
        self.require_untouched(copied)
    }

    /// Without a journal, a copy is from an update that stopped before it changed anything. Refuses if
    /// the folder shows otherwise.
    pub(super) fn require_spare_copy(&self) -> Result<()> {
        let only_copy = exists(&self.copy().join(DATA))? && !self.has_data()?;
        if only_copy || exists(&self.set_aside().join(DATA))? {
            return Err(Error::State(format!(
                "{} holds data of this Realm, but there is no record of the update that put it there. \
                 Move it out of {} or put it back yourself first. Nothing was changed.",
                self.copy().display(),
                self.dir().display()
            )));
        }
        Ok(())
    }

    /// Refuses what a rename inside `.lyracore/` could not put back, and any link in the data: its
    /// copy would lead to the same file, which the new Release changes.
    pub(super) fn require_movable(&self) -> Result<()> {
        let device = fs::metadata(&self.state_dir)?.dev();
        let mut unmovable = None;
        if exists(&self.dir())? {
            let backups = fs::symlink_metadata(self.dir())?;
            if !backups.is_dir() || backups.dev() != device {
                unmovable = Some(self.dir());
            }
        }
        for part in PARTS {
            if unmovable.is_none() {
                unmovable = find_unmovable(&self.state_dir.join(part), device)?;
            }
        }
        match unmovable {
            Some(path) => Err(Error::State(format!(
                "{} is a link, a special file or on another disk, so an update could not put it back \
                 after a failure. Put the real file or folder in its place first. Nothing was changed.",
                path.display()
            ))),
            None => Ok(()),
        }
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

    /// The bytes that `discard` frees, unless the copy shares its blocks with the data.
    pub(super) fn discardable(&self) -> Result<u64> {
        size_of(&self.copy(), &mut Links::new())
    }

    /// Makes the lock file as the Host does, so that a Host that starts later finds it locked.
    pub(super) fn lock_data(&self) -> Result<DataLock> {
        let opened = File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .open(self.state_dir.join(DATA).join("spacetime.pid"));
        let file = match opened {
            Ok(file) => file,
            // A restore that was interrupted has moved the whole folder away.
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
        create_private_dir(&self.spare())?;
        let mut copied = Vec::new();
        let mut links = Links::new();
        for part in PARTS {
            let from = self.state_dir.join(part);
            if exists(&from)? {
                copy_tree(&from, &copy.join(part), clone, &mut links)?;
                copied.push(part.to_owned());
            }
        }
        fs::copy(self.state_dir.join(RECORD), copy.join(RECORD))?;
        sync_tree(&copy)?;
        sync_dir(&self.dir())?;
        sync_dir(&self.state_dir)?;
        Ok(copied)
    }

    /// Deletes a copy that no update needs.
    pub(super) fn discard(&self) -> Result<()> {
        remove(&self.copy())
    }

    /// Whether a restore began. Until then, the copy is complete.
    pub(super) fn restore_begun(&self) -> Result<bool> {
        exists(&self.set_aside())
    }

    /// Puts the copy back with renames, so it needs no disk space, and returns where the data that the
    /// update left is. After an interruption, a second call does the rest.
    pub(super) fn put_back(&self, copied: &[String]) -> Result<Option<PathBuf>> {
        let set_aside = self.set_aside();
        if !self.restore_begun()? {
            fs::rename(self.spare(), &set_aside)?;
            sync_dir(&self.copy())?;
        }
        for part in PARTS {
            let live = self.state_dir.join(part);
            let saved = self.copy().join(part);
            let aside = set_aside.join(part);
            let in_copy = copied.iter().any(|copied| copied == part);
            if in_copy && !exists(&saved)? {
                continue;
            }
            if exists(&live)? {
                if exists(&aside)? {
                    return Err(Error::State(format!(
                        "both {} and {} exist. Move the one that you do not need out of {}.",
                        live.display(),
                        aside.display(),
                        self.state_dir.display()
                    )));
                }
                fs::rename(&live, &aside)?;
                sync_dir(&set_aside)?;
            }
            if in_copy {
                fs::rename(&saved, &live)?;
            }
            sync_dir(&self.state_dir)?;
        }
        // The record is last, so the folder names the old Release only when its data is complete.
        self.put_record_back()?;
        let mut left = None;
        if exists(&set_aside.join(DATA))? {
            let number = self
                .failed()?
                .pop_last()
                .map_or(1, |(number, _)| number + 1);
            let path = self.dir().join(match number {
                1 => "failed".to_owned(),
                _ => format!("failed-{number}"),
            });
            fs::rename(&set_aside, &path)?;
            sync_dir(&self.dir())?;
            left = Some(path);
        }
        self.discard()?;
        Ok(left)
    }

    /// Makes the folder name the old Release again.
    pub(super) fn put_record_back(&self) -> Result<()> {
        let record = self.copy().join(RECORD);
        if exists(&record)? {
            fs::rename(record, self.state_dir.join(RECORD))?;
            sync_dir(&self.state_dir)?;
        }
        Ok(())
    }

    /// Keeps the copy of a successful update as the one backup.
    pub(super) fn keep(&self) -> Result<()> {
        if exists(&self.copy())? {
            remove(&self.spare())?;
            remove(&self.previous())?;
            fs::rename(self.copy(), self.previous())?;
            sync_dir(&self.dir())?;
        }
        Ok(())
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

/// `None` for something that is gone: a Host that still runs deletes its old history.
fn if_present<T>(result: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn find_unmovable(path: &Path, device: u64) -> Result<Option<PathBuf>> {
    let Some(metadata) = if_present(fs::symlink_metadata(path))? else {
        return Ok(None);
    };
    let kind = metadata.file_type();
    if metadata.dev() != device || !(kind.is_dir() || kind.is_file()) {
        return Ok(Some(path.to_owned()));
    }
    if kind.is_dir() {
        for entry in if_present(fs::read_dir(path))?.into_iter().flatten() {
            if let Some(found) = find_unmovable(&entry?.path(), device)? {
                return Ok(Some(found));
            }
        }
    }
    Ok(None)
}

fn size_of(path: &Path, seen: &mut Links) -> Result<u64> {
    let Some(metadata) = if_present(fs::symlink_metadata(path))? else {
        return Ok(0);
    };
    if metadata.is_dir() {
        let mut total = 0;
        for entry in if_present(fs::read_dir(path))?.into_iter().flatten() {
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
        let log = tmp.path().join("native-data/log");
        let mut permissions = fs::metadata(&log).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o600);
        fs::set_permissions(&log, permissions).unwrap();

        // The shared object counts once.
        assert_eq!(backup.size().unwrap(), 7 + 6 + 3 + 5);
        for clone in [false, true] {
            let copied = backup.make(clone).unwrap();
            assert_eq!(copied, PARTS);
            let copy = backup.copy();
            assert_eq!(read(copy.join("native-data/log")), "old log");
            assert_eq!(read(copy.join("native-data/snapshots/b")), "object");
            assert_eq!(read(copy.join("native-jwt/id_ecdsa")), "key");
            assert_eq!(read(copy.join("native-owner-token")), "token");
            assert_eq!(read(copy.join("project.json")), "{}");
            let mode = fs::metadata(copy.join("native-data/log")).unwrap().mode();
            assert_eq!(mode & 0o777, 0o600);
            let shared = fs::metadata(copy.join("native-data/snapshots/a")).unwrap();
            assert_eq!(shared.nlink(), 2);
            assert!(!backup.restore_begun().unwrap());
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
        fs::write(tmp.path().join("project.json"), "paused").unwrap();
        // The Operator deleted `failed` and kept the next one.
        let older = backup.dir().join("failed-2");
        fs::create_dir_all(older.join(DATA)).unwrap();
        fs::write(older.join("native-data/log"), "older log").unwrap();

        let left = backup.put_back(&copied).unwrap().unwrap();

        assert_eq!(read(tmp.path().join("native-data/log")), "old log");
        assert_eq!(read(tmp.path().join("native-owner-token")), "token");
        assert_eq!(read(tmp.path().join("project.json")), "{}");
        assert!(!tmp.path().join("native-jwt").exists());
        assert_eq!(left, backup.dir().join("failed-3"));
        assert_eq!(read(left.join("native-data/log")), "new log");
        assert!(left.join("native-jwt").is_dir());
        assert_eq!(read(older.join("native-data/log")), "older log");
        assert_eq!(
            backup.failed().unwrap().into_values().collect::<Vec<_>>(),
            [older, left]
        );
        assert!(!backup.copy().exists());
    }

    #[test]
    fn a_restore_that_stops_between_any_two_renames_can_finish() {
        // Each step is one rename, in the order that a restore makes them.
        for done in 1..=6 {
            let tmp = TempDir::new().unwrap();
            let backup = backup(&tmp);
            fs::remove_dir_all(tmp.path().join("native-jwt")).unwrap();
            let copied = backup.make(false).unwrap();
            fs::write(tmp.path().join("native-data/log"), "new log").unwrap();
            fs::write(tmp.path().join("native-owner-token"), "new token").unwrap();
            let mut steps = vec![(backup.spare(), backup.set_aside())];
            for part in ["native-data", "native-owner-token"] {
                steps.push((tmp.path().join(part), backup.set_aside().join(part)));
                steps.push((backup.copy().join(part), tmp.path().join(part)));
            }
            steps.push((backup.copy().join(RECORD), tmp.path().join(RECORD)));
            for (from, to) in steps.iter().take(done) {
                fs::rename(from, to).unwrap();
            }
            assert!(backup.restore_begun().unwrap(), "after {done}");

            let left = backup.put_back(&copied).unwrap().unwrap();

            assert_eq!(read(tmp.path().join("native-data/log")), "old log");
            assert_eq!(read(tmp.path().join("native-owner-token")), "token");
            assert_eq!(read(tmp.path().join(RECORD)), "{}");
            assert_eq!(left, backup.dir().join("failed"));
            assert_eq!(read(left.join("native-data/log")), "new log");
            assert_eq!(read(left.join("native-owner-token")), "new token");
            assert!(!backup.copy().exists());
        }
    }

    #[test]
    fn a_restore_does_not_overwrite_data_that_appeared_meanwhile() {
        let tmp = TempDir::new().unwrap();
        let backup = backup(&tmp);
        let copied = backup.make(false).unwrap();
        fs::rename(backup.spare(), backup.set_aside()).unwrap();
        fs::rename(
            tmp.path().join("native-data"),
            backup.set_aside().join("native-data"),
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
            fs::create_dir_all(backup.dir().join("failed")).unwrap();
            backup.make(false).unwrap();
            // The second call is the one after an interruption.
            backup.keep().unwrap();
            backup.keep().unwrap();
            assert_eq!(read(backup.previous().join("native-data/log")), text);
            assert!(!backup.copy().exists());
            assert!(!backup.previous().join("restore").exists());
            assert!(backup.dir().join("failed").exists());
        }
    }

    #[test]
    fn data_that_a_host_uses_cannot_be_locked() {
        let tmp = TempDir::new().unwrap();
        let backup = backup(&tmp);
        let pid_file = tmp.path().join("native-data/spacetime.pid");
        let exclusive = rustix::fs::FlockOperation::NonBlockingLockExclusive;
        // A Host that starts during the copy finds the lock, although no Host made the file.
        let lock = backup.lock_data().unwrap();
        let host = File::open(&pid_file).unwrap();
        assert!(rustix::fs::flock(&host, exclusive).is_err());
        drop(lock);
        fs::write(&pid_file, "42").unwrap();
        drop(backup.lock_data().unwrap());
        assert_eq!(read(pid_file), "42");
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
        assert!(error.contains("native-data is a link"), "{error}");
    }

    #[test]
    fn a_link_inside_the_data_or_for_the_backups_is_refused() {
        for link in ["native-data/snapshots/c", "native-jwt/link", "backups"] {
            let tmp = TempDir::new().unwrap();
            let backup = backup(&tmp);
            std::os::unix::fs::symlink("elsewhere", tmp.path().join(link)).unwrap();
            let error = backup.require_movable().unwrap_err().to_string();
            assert!(error.contains(&format!("{link} is a link")), "{error}");
        }
    }

    #[test]
    fn a_file_that_the_host_deletes_meanwhile_does_not_count() {
        let tmp = TempDir::new().unwrap();
        let gone = tmp.path().join("gone");
        assert_eq!(size_of(&gone, &mut Links::new()).unwrap(), 0);
        assert_eq!(find_unmovable(&gone, 0).unwrap(), None);
    }

    #[test]
    fn a_copy_that_can_be_the_only_one_is_not_spare() {
        let tmp = TempDir::new().unwrap();
        let backup = backup(&tmp);
        backup.make(false).unwrap();
        backup.require_spare_copy().unwrap();
        let live = tmp.path().join(DATA);
        fs::rename(backup.spare(), backup.set_aside()).unwrap();
        fs::rename(&live, backup.set_aside().join(DATA)).unwrap();
        assert!(backup.require_spare_copy().is_err());
        fs::rename(backup.copy().join(DATA), &live).unwrap();
        assert!(backup.require_spare_copy().is_err());
        fs::rename(backup.set_aside().join(DATA), tmp.path().join("moved")).unwrap();
        backup.require_spare_copy().unwrap();
    }
}
