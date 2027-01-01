//! `lyracore init <folder>`: make a project folder that the running Release runs a Realm from.
use crate::project::{create_private_dir, ProjectLayout};
use crate::release::{Release, Version};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub(crate) const REPOSITORY_URL: &str = "https://github.com/LyraCoreProject/LyraCore";
pub(crate) const RELEASES_URL: &str = "https://github.com/LyraCoreProject/LyraCore/releases";

/// `.lyracore/project.json`: the Release that runs the folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRecord {
    pub release: String,
    pub core_commit: String,
    #[serde(default = "default_port")]
    pub http_port: u16,
}

/// What a Release can do with a project folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fit {
    /// The folder names this Release.
    Runs,
    /// `lyracore update` can move the folder to this Release.
    Updates,
    /// The same, and the database gets the rules of the next line first.
    Converts,
    /// The folder names a later release of the line.
    FolderIsNewer,
    OtherLine,
}

fn default_port() -> u16 {
    ProjectLayout::STDB_PORT
}

pub fn validate_port(port: u16) -> Result<u16> {
    match port {
        0 | ProjectLayout::LOGON_PORT | ProjectLayout::WORLD_PORT => Err(Error::Usage(
            "choose a nonzero HTTP port other than 3724 or 8085".into(),
        )),
        _ => Ok(port),
    }
}

impl ProjectRecord {
    pub(crate) fn read(root: &Path) -> Result<Self> {
        let path = root.join(ProjectLayout::PROJECT_FILE);
        serde_json::from_slice(&std::fs::read(&path)?).map_err(|error| {
            Error::ProjectLayout(format!("{} is unreadable: {error}", path.display()))
        })
    }

    /// Whether the folder names exactly this Release.
    pub(crate) fn names(&self, release: &Release) -> bool {
        self.release == release.manifest.version && self.core_commit == release.manifest.core_commit
    }

    /// Leaves out the port, which an Operator can edit at any time.
    pub(crate) fn same_release(&self, other: &Self) -> bool {
        self.release == other.release && self.core_commit == other.core_commit
    }

    pub(crate) fn fit(&self, release: &Release) -> Fit {
        if self.names(release) {
            return Fit::Runs;
        }
        self.fit_version(&release.manifest.version)
    }

    /// The fit of a Release of which only the version is known.
    pub(crate) fn fit_version(&self, version: &str) -> Fit {
        let (Some(made_by), Some(this)) = (Version::parse(&self.release), Version::parse(version))
        else {
            return Fit::OtherLine;
        };
        if this.converts(&made_by) {
            Fit::Converts
        } else if made_by.is_before_its_line() || made_by.line() != this.line() {
            Fit::OtherLine
        } else if made_by > this {
            Fit::FolderIsNewer
        } else {
            Fit::Updates
        }
    }

    pub(crate) fn of(release: &Release, http_port: u16) -> Self {
        Self {
            release: release.manifest.version.clone(),
            http_port,
            core_commit: release.manifest.core_commit.clone(),
        }
    }
}

pub fn run(folder: &Path, release: Option<&Release>) -> Result<PathBuf> {
    run_with_port(folder, release, default_port())
}

pub fn run_with_port(folder: &Path, release: Option<&Release>, http_port: u16) -> Result<PathBuf> {
    validate_port(http_port)?;
    let release = release.ok_or_else(|| {
        Error::Usage(
            "`lyracore init` makes a project folder for a LyraCore Release. A Source Checkout \
             runs its Realm with `./lyracore dev up` instead."
                .into(),
        )
    })?;
    if folder.join(ProjectLayout::PROJECT_FILE).exists() {
        return Err(Error::Usage(format!(
            "{} is already a project folder",
            folder.display()
        )));
    }
    if folder.join("Cargo.toml").exists() {
        return Err(Error::Usage(format!(
            "{} holds a Cargo.toml; make the project folder somewhere else",
            folder.display()
        )));
    }
    std::fs::create_dir_all(folder.join(ProjectLayout::PACKAGES_DIR))?;
    let state_dir = folder.join(".lyracore");
    create_private_dir(&state_dir)?;
    #[cfg(unix)]
    crate::project::restrict_state_dir(&state_dir)?;
    std::fs::write(
        folder.join(ProjectLayout::PROJECT_FILE),
        serde_json::to_string_pretty(&ProjectRecord::of(release, http_port))? + "\n",
    )?;
    let folder = folder.canonicalize()?;
    println!(
        "Made a project folder for LyraCore {}: {}",
        release.manifest.version,
        folder.display()
    );
    println!("{}", next_steps(&folder));
    Ok(folder)
}

fn next_steps(folder: &Path) -> String {
    format!(
        "Next:\n  cd {}\n  lyracore start\n  lyracore import --client-data /path/to/WoW-1.12.1/Data\n  lyracore import check\n  lyracore account create admin",
        super::packages::shell_quote(folder)
    )
}

/// The installed Release that the folder names, if it is not `release`. During an unfinished update
/// there is none, because only `lyracore update` may go on.
pub fn other_release_of(project: &ProjectLayout, release: &Release) -> Option<Release> {
    super::update::project::require_finished(project).ok()?;
    let record = ProjectRecord::read(&project.root).ok()?;
    if record.names(release) {
        return None;
    }
    release.installed_beside(&record.release, &record.core_commit)
}

/// Refuse a project folder whose Release is not installed, and name the way on.
pub fn require_made_by(project: &ProjectLayout, release: &Release) -> Result<()> {
    let record = ProjectRecord::read(&project.root)?;
    match record.fit(release) {
        Fit::Runs => Ok(()),
        fit => Err(refusal(&record, &release.manifest.version, fit)),
    }
}

/// Why the Release `this` cannot run the folder now.
pub(crate) fn refusal(record: &ProjectRecord, this: &str, fit: Fit) -> Error {
    let made_by = &record.release;
    Error::ProjectLayout(match fit {
        Fit::Runs | Fit::Updates | Fit::Converts => format!(
            "LyraCore {made_by}, which runs this project folder, is not installed: run `lyracore \
             update` to move the Realm to LyraCore {this} with its Accounts, Characters and world."
        ),
        Fit::FolderIsNewer => format!(
            "this project folder needs LyraCore {made_by}, not LyraCore {this}. A Realm \
             cannot go back to an earlier Release. Install LyraCore {made_by} or a later release of \
             its line."
        ),
        Fit::OtherLine => {
            let way = match (Version::parse(made_by), Version::parse(this)) {
                (Some(old), _) if old.is_before_its_line() => {
                    format!("LyraCore {made_by} is a test build, and no other release updates its Realm.")
                }
                (Some(old), Some(new)) if old.line() == "0.1" && new.line() == "0.2" => format!(
                    "LyraCore {this} takes over a Realm of 0.1 from {} on, so move it to the last 0.1 \
                     release first: run `lyracore update`.",
                    Version::FIRST_CONVERTED
                ),
                _ => "A Realm moves only to a later release of its line.".into(),
            };
            format!(
                "this project folder needs LyraCore {made_by}, not LyraCore {this}. LyraCore {made_by} \
                 still runs it when it is installed. {way} The releases are at {RELEASES_URL}."
            )
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release::tests::{manifest, release};
    use crate::release::Manifest;
    use tempfile::TempDir;

    #[test]
    fn init_prints_the_release_quickstart_steps_in_order() {
        let output = next_steps(Path::new("my realm"));
        assert_eq!(
            output.lines().skip(1).collect::<Vec<_>>(),
            [
                "  cd 'my realm'",
                "  lyracore start",
                "  lyracore import --client-data /path/to/WoW-1.12.1/Data",
                "  lyracore import check",
                "  lyracore account create admin",
            ]
        );
    }

    #[test]
    fn init_makes_a_folder_that_holds_only_what_a_checkout_ignores() {
        let tmp = TempDir::new().unwrap();
        let release = release(&tmp.path().join("release"), &manifest());
        let folder = tmp.path().join("realm");

        let made = run(&folder, Some(&release)).unwrap();

        let mut entries: Vec<_> = std::fs::read_dir(&made)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        entries.sort();
        assert_eq!(entries, [".lyracore", "packages"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(made.join(".lyracore"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        let project =
            ProjectLayout::discover_from(&made.join("packages"), Some(release.clone())).unwrap();
        assert_eq!(project.root, made);
        assert_eq!(project.release(), Some(&release));
        require_made_by(&project, &release).unwrap();
    }

    #[test]
    fn init_refuses_an_existing_project_folder_and_a_checkout() {
        let tmp = TempDir::new().unwrap();
        let release = release(&tmp.path().join("release"), &manifest());
        let folder = tmp.path().join("realm");
        run(&folder, Some(&release)).unwrap();
        let again = run(&folder, Some(&release)).unwrap_err();
        assert!(again.to_string().contains("already a project folder"));

        let checkout = tmp.path().join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::write(checkout.join("Cargo.toml"), "[workspace]\n").unwrap();
        assert!(run(&checkout, Some(&release)).is_err());
        assert!(!checkout.join(".lyracore").exists());
    }

    #[test]
    fn init_from_a_source_checkout_cli_names_dev_up() {
        let tmp = TempDir::new().unwrap();
        let error = run(&tmp.path().join("realm"), None).unwrap_err();
        assert!(error.to_string().contains("dev up"), "{error}");
        assert!(!tmp.path().join("realm").exists());
    }

    #[test]
    fn a_folder_from_another_release_names_the_way_on() {
        for (made_by, this, expected) in [
            ("0.1.0", "0.1.1", "run `lyracore update`"),
            ("0.1.0", "0.1.3", "run `lyracore update`"),
            ("0.1.2", "0.1.1", "cannot go back"),
            ("0.1.1", "0.1.1-rc.1", "cannot go back"),
            ("0.1.0", "0.2.0", "from 0.1.2 on"),
            ("0.1.2-rc.1", "0.2.0", "from 0.1.2 on"),
            ("0.1.2", "0.2.0", "run `lyracore update`"),
            ("0.1.2", "0.3.0", "later release of its line"),
            ("0.2.0", "0.1.1", "later release of its line"),
            ("0.1.0-alpha.1", "0.1.0", "no other release updates"),
            ("0.1.0-rc.1", "0.1.0", "no other release updates"),
            ("0.2.0-dev.1", "0.2.0", "no other release updates"),
            ("0.2.0-rc.1", "0.2.0-rc.2", "run `lyracore update`"),
            ("0.2.0-rc.1", "0.2.0", "run `lyracore update`"),
            ("0.2.0-rc.2", "0.2.0-rc.1", "cannot go back"),
            ("custom-01234567", "0.1.1", "later release of its line"),
        ] {
            let tmp = TempDir::new().unwrap();
            let of = |version: &str, commit: &str| {
                release(
                    &tmp.path().join(version),
                    &Manifest {
                        version: version.into(),
                        core_commit: commit.repeat(40),
                        ..manifest()
                    },
                )
            };
            let old = of(made_by, "a");
            let new = of(this, "b");
            let folder = run(&tmp.path().join("realm"), Some(&old)).unwrap();
            let project = ProjectLayout::discover_from(&folder, Some(new.clone())).unwrap();
            let message = require_made_by(&project, &new).unwrap_err().to_string();
            for expected in [made_by, this, expected] {
                assert!(message.contains(expected), "{message}");
            }
        }
    }

    #[test]
    fn a_checkout_cli_refuses_a_project_folder_and_a_release_cli_refuses_a_checkout() {
        let tmp = TempDir::new().unwrap();
        let release = release(&tmp.path().join("release"), &manifest());
        let folder = run(&tmp.path().join("realm"), Some(&release)).unwrap();
        let error = ProjectLayout::discover_from(&folder, None).unwrap_err();
        assert!(error.to_string().contains("LyraCore Release"), "{error}");

        let checkout = tmp.path().join("checkout");
        std::fs::create_dir_all(checkout.join("module")).unwrap();
        std::fs::write(checkout.join("Cargo.toml"), "[workspace]\n").unwrap();
        let error =
            ProjectLayout::discover_from(&checkout.join("module"), Some(release)).unwrap_err();
        assert!(error.to_string().contains("./lyracore"), "{error}");
    }
}
