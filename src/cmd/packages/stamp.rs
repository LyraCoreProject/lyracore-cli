//! The Package provenance stamp: where an installed Package came from, and what its content was
//! when it was installed.
//!
//! The stamp lives INSIDE the Package directory (`packages/<name>/.lyracore-package.toml`) rather
//! than in a side ledger, so the record travels with the folder. Disabling a Package is a move of
//! that one directory; a side ledger would need a second, separately-corruptible move to stay
//! paired with it.
//!
//! The stamp is deliberately excluded from the content identity it carries: a hash cannot cover
//! the file it is written into.
//!
//! TOML, hand-written and hand-read. A handful of flat string keys do not earn a parser dependency,
//! and a stamp is read on a path where being unable to read one must degrade to "unrecorded" rather
//! than to a failed command — `packages list` has to describe a hand-edited or pre-existing Package
//! sensibly.

use super::artifact::GENERATED_DIR;
use super::identity::{IDENTITY_FILE, SCRIPT_IDENTITY_FILE};
use super::tree::{self, EntryKind, TreeEntry};
use crate::Result;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// The stamp's file name inside the Package directory.
pub const STAMP_FILE: &str = ".lyracore-package.toml";

/// The Package Source kind a local-folder install records. An unrecognised kind read back from disk
/// is rendered verbatim rather than refused, because this file is operator-editable input.
pub const SOURCE_LOCAL: &str = "local";
/// The kind an install from a Git Package Source records. Its [`source`](ProvenanceStamp::source)
/// is the repository URL and its [`revision`](ProvenanceStamp::revision) is the exact commit that
/// was installed, which is what `packages update` advances from.
pub const SOURCE_GIT: &str = "git";
/// A scaffold records its Reference Package and collection revision. It is authored locally after
/// copying, so `packages update` must not replace it from the collection.
pub const SOURCE_SCAFFOLD: &str = "scaffold";
/// The kind an install from the Official Package Collection records. Its
/// [`source`](ProvenanceStamp::source) is the collection repository's URL (see
/// `official::COLLECTION_URL`) and its [`revision`](ProvenanceStamp::revision) is the exact commit
/// the named top-level directory was resolved at. `packages update` re-resolves that directory from
/// a fresh collection clone and records its current commit after the ordinary update contract
/// passes; the collection never changes an installed Package without that update.
pub const SOURCE_OFFICIAL: &str = "official";

/// What `packages add` recorded about an install.
///
/// Every field is optional on READ (an empty string means the key was absent or unparseable) and
/// mandatory on WRITE. That asymmetry is the point: a hand-edited stamp still renders whatever it
/// still has.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProvenanceStamp {
    /// [`SOURCE_LOCAL`], [`SOURCE_GIT`], [`SOURCE_SCAFFOLD`] or [`SOURCE_OFFICIAL`].
    pub source_kind: String,
    /// The source folder, repository URL, or Reference Package rung for a scaffold.
    pub source: String,
    /// The exact commit a Git Package Source or an Official Package Source was installed at. Empty
    /// for a local folder. A scaffold records its collection revision but cannot be updated.
    pub revision: String,
    /// [`content_identity`] of the copied tree at install time.
    pub content_identity: String,
    /// The identity of the same tree without what `packages build` writes. Empty in a stamp from
    /// before 0.2.
    pub authored_identity: String,
    /// UTC, RFC 3339, second resolution.
    pub installed_at: String,
}

impl ProvenanceStamp {
    /// The stamp a local-folder install writes. `now` is epoch seconds.
    pub fn local(source: &Path, content_identity: String, now: u64) -> Self {
        Self {
            source_kind: SOURCE_LOCAL.to_string(),
            source: source.to_string_lossy().to_string(),
            revision: String::new(),
            content_identity,
            installed_at: utc_rfc3339(now),
            ..Self::default()
        }
    }

    /// The stamp an install from a Git Package Source writes. `revision` is the exact commit the
    /// installed tree was taken from, so a later `packages update` knows what it is advancing FROM
    /// rather than trusting the repository's current default branch to still point there.
    pub fn git(url: &str, revision: String, content_identity: String, now: u64) -> Self {
        Self {
            source_kind: SOURCE_GIT.to_string(),
            source: url.to_string(),
            revision,
            content_identity,
            installed_at: utc_rfc3339(now),
            ..Self::default()
        }
    }

    /// The stamp an install from the Official Package Collection writes. `collection` is the
    /// collection repository's URL and `revision` is the exact commit the named top-level
    /// directory was resolved at when it was cloned.
    pub fn official(
        collection: &str,
        revision: String,
        content_identity: String,
        now: u64,
    ) -> Self {
        Self {
            source_kind: SOURCE_OFFICIAL.to_string(),
            source: collection.to_string(),
            revision,
            content_identity,
            installed_at: utc_rfc3339(now),
            ..Self::default()
        }
    }

    /// A scaffold retains the Reference Package name and exact collection revision.
    pub fn scaffolded(
        reference: &str,
        revision: String,
        content_identity: String,
        now: u64,
    ) -> Self {
        Self {
            source_kind: SOURCE_SCAFFOLD.to_string(),
            source: reference.to_string(),
            revision,
            content_identity,
            installed_at: utc_rfc3339(now),
            ..Self::default()
        }
    }

    /// Record the authored content of `package_dir` next to its content identity.
    pub fn with_authored_content(mut self, package_dir: &Path) -> Result<Self> {
        self.authored_identity = authored_identity(package_dir)?;
        Ok(self)
    }

    /// Whether the tree is still what was installed. What a build wrote into it does not count:
    /// the next build writes it again.
    pub fn matches(&self, package_dir: &Path) -> Result<bool> {
        if content_identity(package_dir)? == self.content_identity {
            return Ok(true);
        }
        if !is_built(package_dir) {
            return Ok(false);
        }
        // A stamp from before 0.2 holds one identity. It is the authored one as well for a Package
        // that was installed without build results.
        let authored = if self.authored_identity.is_empty() {
            &self.content_identity
        } else {
            &self.authored_identity
        };
        Ok(authored_identity(package_dir)? == *authored)
    }

    /// Read the stamp out of a Package directory.
    ///
    /// `None` means this Package has no readable stamp — it was created by hand, predates
    /// `packages add`, or its stamp file is unreadable. All three are states `packages list`
    /// describes; none of them is an error.
    pub fn read(package_dir: &Path) -> Option<Self> {
        let path = package_dir.join(STAMP_FILE);
        if !std::fs::symlink_metadata(&path).ok()?.file_type().is_file() {
            return None;
        }
        let text = std::fs::read_to_string(path).ok()?;
        Some(Self::parse(&text))
    }

    pub fn write(&self, package_dir: &Path) -> Result<()> {
        std::fs::write(package_dir.join(STAMP_FILE), self.render())?;
        Ok(())
    }

    /// Write `revision` only when one is recorded. Local folders have no revision.
    pub fn render(&self) -> String {
        let written_by = match self.source_kind.as_str() {
            SOURCE_LOCAL => "`lyracore packages add`",
            SOURCE_GIT => "`lyracore packages add` or `lyracore packages update`",
            SOURCE_SCAFFOLD => "`lyracore packages new`",
            SOURCE_OFFICIAL => "`lyracore packages add`",
            _ => "LyraCore Package tooling (unrecognised source kind)",
        };
        let mut text = format!(
            "# Written by {written_by}. It records where this Package came from and what its\n\
             # content was at install time; `lyracore packages list` compares the tree against\n\
             # `content_identity` to report local drift. This file is excluded from that hash.\n\
             # Editing it changes only the report, never the Package.\n"
        );
        let mut key = |name: &str, value: &str| {
            text.push_str(&format!("{name} = {}\n", quote(value)));
        };
        key("source_kind", &self.source_kind);
        key("source", &self.source);
        if !self.revision.is_empty() {
            key("revision", &self.revision);
        }
        key("content_identity", &self.content_identity);
        if !self.authored_identity.is_empty() {
            key("authored_identity", &self.authored_identity);
        }
        key("installed_at", &self.installed_at);
        text
    }

    /// Flat `key = "value"` lines. Never fails: an unrecognised key is ignored and a missing one
    /// stays empty.
    fn parse(text: &str) -> Self {
        let mut stamp = Self::default();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = unquote(value.trim());
            match key.trim() {
                "source_kind" => stamp.source_kind = value,
                "source" => stamp.source = value,
                "revision" => stamp.revision = value,
                "content_identity" => stamp.content_identity = value,
                "authored_identity" => stamp.authored_identity = value,
                "installed_at" => stamp.installed_at = value,
                _ => {}
            }
        }
        stamp
    }
}

fn quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

pub(crate) fn unquote(value: &str) -> String {
    let inner = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value);
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some(escaped) => out.push(escaped),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The content identity of a Package tree: FNV-1a/64 over every ordinary file AND directory in it,
/// in sorted relative-path order. Typed directory entries make empty addons/client trees part of
/// the identity rather than letting their removal appear clean.
///
/// FNV-1a rather than a digest crate, and hand-written rather than `DefaultHasher`: this value is
/// PERSISTED, so it needs an algorithm that is fixed forever, and `DefaultHasher`'s explicitly is
/// not stable across Rust releases. What it must catch is an operator editing an installed copy —
/// accidental drift, which any 64-bit hash catches. It is not a tamper seal and the trust review
/// already says the install is not one.
///
/// The algorithm name is part of the recorded value, so replacing it later is a readable migration
/// rather than a silent reinterpretation of old stamps.
pub fn content_identity(package_dir: &Path) -> Result<String> {
    identity_of(&tree::collect(package_dir)?)
}

/// [`content_identity`] of the tree as if `packages build` had never run in it.
fn authored_identity(package_dir: &Path) -> Result<String> {
    let mut entries = tree::collect(package_dir)?;
    entries.retain(|entry| !entry.relative.starts_with(GENERATED_DIR));
    // The build also creates the parent folder when the Package has none.
    if let Some(parent) = Path::new(GENERATED_DIR).parent() {
        if !entries
            .iter()
            .any(|entry| entry.relative != parent && entry.relative.starts_with(parent))
        {
            entries.retain(|entry| entry.relative != parent);
        }
    }
    identity_of(&entries)
}

/// Whether the generated folder holds the results of a build. Only a build writes a Build Identity,
/// so artifacts without one are content that somebody put there.
fn is_built(package_dir: &Path) -> bool {
    let generated = package_dir.join(GENERATED_DIR);
    [IDENTITY_FILE, SCRIPT_IDENTITY_FILE]
        .iter()
        .any(|name| generated.join(name).is_file())
}

fn identity_of(entries: &[TreeEntry]) -> Result<String> {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for entry in entries {
        let relative = entry.relative.to_string_lossy().replace('\\', "/");
        if entry.kind == EntryKind::File && relative == STAMP_FILE {
            continue;
        }
        fnv(
            &mut hash,
            match entry.kind {
                EntryKind::Directory => b"directory",
                EntryKind::File => b"file",
            },
        );
        fnv(&mut hash, &[0]);
        fnv(&mut hash, relative.as_bytes());
        fnv(&mut hash, &[0]);
        if entry.kind == EntryKind::File {
            let bytes = std::fs::read(&entry.path)?;
            fnv(&mut hash, bytes.len().to_string().as_bytes());
            fnv(&mut hash, &[0]);
            fnv(&mut hash, &bytes);
        }
    }
    Ok(format!("fnv1a64-tree-v1:{hash:016x}"))
}

fn fnv(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Epoch seconds as UTC RFC 3339, second resolution.
///
/// The civil-date conversion is the standard days-from-epoch algorithm with the year shifted to
/// start in March, so the leap day lands at the end of the shifted year and needs no special case.
///
/// `pub(crate)`: `client pack`'s manifest (`cmd/client.rs`) stamps `packed_at` with this same
/// conversion, so a pack and a Package install report time the same way.
pub(crate) fn utc_rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let time = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        time / 3600,
        (time % 3600) / 60,
        time % 60
    )
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * shifted_month + 2) / 5 + 1) as u32;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write(root: &Path, relative: &str, content: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn a_stamp_round_trips_through_its_file() {
        let tmp = TempDir::new().unwrap();
        let stamp = ProvenanceStamp::local(
            Path::new("/home/dev/my \"packages\"/greeter"),
            "fnv1a64-tree-v1:0123456789abcdef".to_string(),
            1_756_000_000,
        );

        stamp.write(tmp.path()).unwrap();

        assert_eq!(ProvenanceStamp::read(tmp.path()), Some(stamp.clone()));
        assert_eq!(stamp.source_kind, SOURCE_LOCAL);
        assert_eq!(stamp.source, "/home/dev/my \"packages\"/greeter");
    }

    #[test]
    fn a_scaffold_stamp_is_a_distinct_kind_from_a_local_install() {
        let tmp = TempDir::new().unwrap();
        let stamp = ProvenanceStamp::scaffolded(
            "example-rust",
            "1234567890abcdef".to_string(),
            "fnv1a64-tree-v1:0123456789abcdef".to_string(),
            1_756_000_000,
        );

        stamp.write(tmp.path()).unwrap();

        assert_eq!(ProvenanceStamp::read(tmp.path()), Some(stamp.clone()));
        assert_eq!(stamp.source_kind, SOURCE_SCAFFOLD);
        assert_ne!(stamp.source_kind, SOURCE_LOCAL);
        assert_eq!(stamp.source, "example-rust");
        assert_eq!(stamp.revision, "1234567890abcdef");
    }

    #[test]
    fn a_git_stamp_records_the_repository_and_the_exact_commit() {
        let tmp = TempDir::new().unwrap();
        let stamp = ProvenanceStamp::git(
            "https://example.invalid/greeter.git",
            "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b".to_string(),
            "fnv1a64-tree-v1:0123456789abcdef".to_string(),
            1_756_000_000,
        );

        stamp.write(tmp.path()).unwrap();

        assert_eq!(ProvenanceStamp::read(tmp.path()), Some(stamp.clone()));
        assert_eq!(stamp.source_kind, SOURCE_GIT);
        assert_eq!(stamp.source, "https://example.invalid/greeter.git");
        assert_eq!(stamp.revision, "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b");
    }

    #[test]
    fn an_official_stamp_records_the_collection_and_the_exact_commit() {
        let tmp = TempDir::new().unwrap();
        let stamp = ProvenanceStamp::official(
            "https://github.com/LyraCoreProject/packages",
            "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b".to_string(),
            "fnv1a64-tree-v1:0123456789abcdef".to_string(),
            1_756_000_000,
        );

        stamp.write(tmp.path()).unwrap();

        assert_eq!(ProvenanceStamp::read(tmp.path()), Some(stamp.clone()));
        assert_eq!(stamp.source_kind, SOURCE_OFFICIAL);
        assert_eq!(stamp.source, "https://github.com/LyraCoreProject/packages");
        assert_eq!(stamp.revision, "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b");
    }

    #[test]
    fn a_stamp_written_before_revisions_existed_still_reads() {
        // Every Package installed by the local-folder `packages add` has a four-key stamp. Reading
        // one back must not invent a revision or fail: `packages update` decides what it can act on
        // from `source_kind`, and a Package with no revision is one it has to turn away by name.
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join(STAMP_FILE),
            "source_kind = \"local\"\nsource = \"/src/greeter\"\n\
             content_identity = \"fnv1a64-tree-v1:0123456789abcdef\"\n\
             installed_at = \"2025-08-24T15:59:59Z\"\n",
        )
        .unwrap();

        let stamp = ProvenanceStamp::read(tmp.path()).unwrap();

        assert_eq!(stamp.revision, "");
        assert_eq!(stamp.source_kind, SOURCE_LOCAL);
        assert!(!stamp.render().contains("revision"));
    }

    #[test]
    fn the_rendered_stamp_names_the_command_that_actually_wrote_it() {
        // A scaffold was never installed by `packages add` — the file's own header must say so,
        // not just its `source_kind` key, since the header is what a human reads first.
        let scaffolded =
            ProvenanceStamp::scaffolded("example-script", "abcdef".to_string(), String::new(), 0);
        assert!(scaffolded.render().contains("lyracore packages new"));
        assert!(!scaffolded.render().contains("lyracore packages add"));

        let installed = ProvenanceStamp::local(Path::new("/src/greeter"), String::new(), 0);
        assert!(installed.render().contains("lyracore packages add"));
        assert!(!installed.render().contains("lyracore packages new"));

        let unknown = ProvenanceStamp {
            source_kind: "future".to_string(),
            ..Default::default()
        };
        assert!(unknown.render().contains("unrecognised source kind"));
        assert!(!unknown.render().contains("lyracore packages add"));
        assert!(!unknown.render().contains("lyracore packages new"));
    }

    #[test]
    fn a_package_without_a_stamp_reads_as_unrecorded_rather_than_failing() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(ProvenanceStamp::read(tmp.path()), None);
    }

    #[test]
    fn a_hand_edited_stamp_keeps_whatever_it_still_has() {
        // `packages list` must describe a mangled stamp, not fail on it — the operator who broke
        // it is exactly the one who needs the report.
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join(STAMP_FILE),
            "# note\nsource = \"/src/greeter\"\nnonsense\nunknown_key = \"x\"\n",
        )
        .unwrap();

        let stamp = ProvenanceStamp::read(tmp.path()).unwrap();

        assert_eq!(stamp.source, "/src/greeter");
        assert_eq!(stamp.content_identity, "");
        assert_eq!(stamp.source_kind, "");
    }

    #[test]
    fn the_content_identity_covers_every_file_and_its_place_in_the_tree() {
        let tmp = TempDir::new().unwrap();
        write(tmp.path(), "src/mod.rs", "pub fn a() {}\n");
        write(tmp.path(), "client/addons/Greeter/Greeter.lua", "-- hi\n");
        let original = content_identity(tmp.path()).unwrap();

        // Same bytes, different path: a moved file is drift.
        std::fs::rename(
            tmp.path().join("src/mod.rs"),
            tmp.path().join("src/moved.rs"),
        )
        .unwrap();
        assert_ne!(content_identity(tmp.path()).unwrap(), original);

        std::fs::rename(
            tmp.path().join("src/moved.rs"),
            tmp.path().join("src/mod.rs"),
        )
        .unwrap();
        assert_eq!(content_identity(tmp.path()).unwrap(), original);

        // Edited bytes, same path.
        write(tmp.path(), "src/mod.rs", "pub fn b() {}\n");
        assert_ne!(content_identity(tmp.path()).unwrap(), original);
    }

    fn install(package: &Path) -> ProvenanceStamp {
        let identity = content_identity(package).unwrap();
        let stamp = ProvenanceStamp::local(Path::new("/src/greeter"), identity, 1_756_000_000)
            .with_authored_content(package)
            .unwrap();
        stamp.write(package).unwrap();
        ProvenanceStamp::read(package).unwrap()
    }

    /// The same install as 0.1 recorded it.
    fn install_before_0_2(package: &Path) -> ProvenanceStamp {
        ProvenanceStamp {
            authored_identity: String::new(),
            ..install(package)
        }
    }

    #[test]
    fn a_build_is_not_a_local_change() {
        for install in [install, install_before_0_2] {
            for shipped in [None, Some("data/.gitignore")] {
                let tmp = TempDir::new().unwrap();
                write(tmp.path(), "datascripts/welcome.ts", "// spell\n");
                if let Some(file) = shipped {
                    write(tmp.path(), file, ".generated/\n");
                }
                let stamp = install(tmp.path());
                assert!(stamp.matches(tmp.path()).unwrap());

                write(tmp.path(), "data/.generated/spell.json", "{}");
                write(tmp.path(), "data/.generated/spell.identity", "{}");
                assert!(stamp.matches(tmp.path()).unwrap(), "{shipped:?}");

                write(tmp.path(), "datascripts/welcome.ts", "// my spell\n");
                assert!(!stamp.matches(tmp.path()).unwrap(), "{shipped:?}");
            }
        }
    }

    #[test]
    fn a_rebuild_of_shipped_artifacts_is_not_a_local_change() {
        let tmp = TempDir::new().unwrap();
        write(tmp.path(), "scripts/welcome.ts", "// script\n");
        write(tmp.path(), "data/.generated/greeter.script.json", "{}");
        write(tmp.path(), "data/.generated/script.identity", "{}");
        let stamp = install(tmp.path());

        write(tmp.path(), "data/.generated/script.identity", "{\"new\":1}");
        assert!(stamp.matches(tmp.path()).unwrap());

        write(tmp.path(), "scripts/mine.ts", "// script\n");
        assert!(!stamp.matches(tmp.path()).unwrap());
    }

    #[test]
    fn an_edit_of_artifacts_that_no_build_wrote_is_a_local_change() {
        for install in [install, install_before_0_2] {
            let tmp = TempDir::new().unwrap();
            write(tmp.path(), "src/mod.rs", "pub fn a() {}\n");
            let without = install(tmp.path());
            write(tmp.path(), "data/.generated/personality.json", "{}");
            assert!(!without.matches(tmp.path()).unwrap());

            let with = install(tmp.path());
            assert!(with.matches(tmp.path()).unwrap());
            write(tmp.path(), "data/.generated/personality.json", "{\"a\":1}");
            assert!(!with.matches(tmp.path()).unwrap());
        }
    }

    #[test]
    fn empty_directories_are_part_of_the_content_identity() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("client/addons/EmptyAddon")).unwrap();
        let with_addon = content_identity(tmp.path()).unwrap();

        std::fs::remove_dir(tmp.path().join("client/addons/EmptyAddon")).unwrap();

        assert_ne!(content_identity(tmp.path()).unwrap(), with_addon);
    }

    #[test]
    fn a_linked_stamp_is_not_followed_as_provenance() {
        let tmp = TempDir::new().unwrap();
        let outside = tmp.path().join("outside.toml");
        std::fs::write(&outside, "source_kind = \"local\"\nsource = \"/secret\"\n").unwrap();
        let package = tmp.path().join("package");
        std::fs::create_dir(&package).unwrap();
        std::os::unix::fs::symlink(&outside, package.join(STAMP_FILE)).unwrap();

        assert_eq!(ProvenanceStamp::read(&package), None);
    }

    #[test]
    fn the_stamp_is_not_part_of_the_identity_it_records() {
        // It carries the hash, so it cannot be inside it.
        let tmp = TempDir::new().unwrap();
        write(tmp.path(), "src/mod.rs", "pub fn a() {}\n");
        let before = content_identity(tmp.path()).unwrap();

        ProvenanceStamp::local(Path::new("/src/greeter"), before.clone(), 1_756_000_000)
            .write(tmp.path())
            .unwrap();

        assert_eq!(content_identity(tmp.path()).unwrap(), before);
    }

    #[test]
    fn the_identity_names_the_algorithm_that_produced_it() {
        // A recorded hash whose algorithm is implicit cannot be replaced without silently
        // reinterpreting every old stamp.
        let tmp = TempDir::new().unwrap();
        write(tmp.path(), "src/mod.rs", "pub fn a() {}\n");
        let identity = content_identity(tmp.path()).unwrap();
        assert!(identity.starts_with("fnv1a64-tree-v1:"), "{identity}");
        assert_eq!(identity.len(), "fnv1a64-tree-v1:".len() + 16, "{identity}");
    }

    #[test]
    fn install_timestamps_render_as_utc_rfc3339() {
        // Values checked against `date -u -d @<secs>`, not recomputed with this implementation.
        assert_eq!(utc_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc_rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc_rfc3339(1_756_051_199), "2025-08-24T15:59:59Z");
        assert_eq!(utc_rfc3339(1_767_225_600), "2026-01-01T00:00:00Z");
    }
}
