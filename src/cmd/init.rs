//! `lyracore init <folder>`: make a project folder that the running Release runs a Realm from.
use crate::project::{create_private_dir, ProjectLayout};
use crate::release::Release;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// `.lyracore/project.json`: the Release that made the folder.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRecord {
    pub release: String,
    pub core_commit: String,
    #[serde(default = "default_port")]
    pub http_port: u16,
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

    fn of(release: &Release, http_port: u16) -> Self {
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

/// Refuse a project folder another Release made. This early release has no update command: a new Release
/// starts a new project folder and imports again.
pub fn require_made_by(project: &ProjectLayout, release: &Release) -> Result<()> {
    let record = ProjectRecord::read(&project.root)?;
    if record == ProjectRecord::of(release, project.http_port) {
        return Ok(());
    }
    Err(Error::ProjectLayout(format!(
        "this project folder was made by LyraCore {}, and this is LyraCore {}. A project folder \
         runs only with the Release that made it, and it cannot be moved to another \
         Release: stop it with the old Release's `lyracore stop`, make a new folder with \
         `lyracore init`, and import again.",
        record.release, release.manifest.version
    )))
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
    fn another_release_cannot_move_a_project_folder() {
        let tmp = TempDir::new().unwrap();
        let old = release(&tmp.path().join("old"), &manifest());
        let folder = run(&tmp.path().join("realm"), Some(&old)).unwrap();
        let new = release(
            &tmp.path().join("new"),
            &Manifest {
                version: "0.1.0-alpha.2".into(),
                core_commit: "f".repeat(40),
                ..manifest()
            },
        );
        let project = ProjectLayout::discover_from(&folder, Some(new.clone())).unwrap();
        let error = require_made_by(&project, &new).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("made by LyraCore 0.1.0-alpha.1"),
            "{message}"
        );
        assert!(
            message.contains("this is LyraCore 0.1.0-alpha.2"),
            "{message}"
        );
        assert!(
            message.contains("it cannot be moved to another Release"),
            "{message}"
        );
        assert!(message.contains("lyracore init"), "{message}");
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
