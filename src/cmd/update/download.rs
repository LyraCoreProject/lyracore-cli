//! Which Release `lyracore update` moves a project folder to, and how it gets one that is not
//! installed. docs/commands.md#get-the-newer-release has the rules.

use super::backup;
use super::project::{copy_step_before_download, require_owner, unfinished, Lock, Machine};
use super::{is_release_version, published_releases, PublishedRelease};
use crate::cmd::import::Prompt;
use crate::cmd::init::{refusal, Fit, ProjectRecord, RELEASES_URL, REPOSITORY_URL};
use crate::cmd::packages::confirm;
use crate::proc::{CommandSpec, ProcessRunner};
use crate::project::ProjectLayout;
use crate::release::{Release, Version};
use crate::{Error, Result};
use rustix::fs::FlockOperation;
use sha2::{Digest, Sha256};
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};

/// What the Operator asked for.
#[derive(Debug, Default)]
pub struct Wish {
    pub version: Option<String>,
    pub prerelease: bool,
    pub check: bool,
    pub yes: bool,
}

/// Where Releases come from, and the link through which this user starts `lyracore`.
#[derive(Debug, Default)]
pub struct Site {
    /// Replaces the download folder on GitHub, as in the installer.
    pub base_url: Option<String>,
    pub link: Option<PathBuf>,
    pub user: u32,
}

impl Site {
    pub fn of_this_user() -> Self {
        Self {
            base_url: std::env::var("LYRACORE_DOWNLOAD_URL")
                .ok()
                .filter(|url| !url.is_empty()),
            link: std::env::var_os("HOME").map(|home| Path::new(&home).join(".local/bin/lyracore")),
            user: rustix::process::geteuid().as_raw(),
        }
    }
}

/// Which Release does the update.
#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    /// The one that runs now.
    This,
    /// This one must run `lyracore update --version` with its own version.
    Other(Box<Release>),
    /// None: the answer is on the screen.
    Nothing,
}

pub fn next(
    project: &ProjectLayout,
    this: &Release,
    runner: &dyn ProcessRunner,
    machine: &dyn Machine,
    site: &Site,
    prompt: &dyn Prompt,
    wish: &Wish,
) -> Result<Next> {
    require_owner(project, site.user)?;
    let unfinished = unfinished(project)?;
    if wish.check && unfinished.is_some() {
        return Ok(Next::This);
    }
    let goes_on = unfinished.is_some();
    let record = match unfinished {
        Some(reached) => reached,
        None => ProjectRecord::read(&project.root)?,
    };
    let current = Version::parse(&record.release).filter(|version| !version.is_before_its_line());
    let requested = wish.version.as_deref();
    let wants_next_line = match requested {
        Some(version) => {
            // The 0.1 CLI asks before it hands over to this one with `--version`.
            let asked = record.fit(this) == Fit::Converts && !goes_on;
            requests_next_line(&record, current.as_ref(), version, asked)?
        }
        None => false,
    };
    let (target, next_line) = match (requested, wants_next_line) {
        (Some(version), false) => (version.to_owned(), false),
        _ if goes_on => {
            if wants_next_line {
                println!("Finish the update to LyraCore {} first.", record.release);
            }
            (record.release.clone(), false)
        }
        _ => {
            // Only this Release's own refusal can help a folder that belongs to no line.
            let Some(current) = current else {
                return Ok(Next::This);
            };
            match select(this, &record, &current, runner, wish)? {
                Some((target, next_line)) => {
                    if wants_next_line && !next_line {
                        println!("Update to LyraCore {target} first.");
                    }
                    (target, next_line)
                }
                None if installed(this, &record.release).is_some() => {
                    println!(
                        "This folder runs LyraCore {}. There is no later release of the {} line.",
                        record.release,
                        current.line()
                    );
                    return Ok(Next::Nothing);
                }
                None => return Ok(Next::This),
            }
        }
    };

    if target != record.release
        && Version::parse(&target).is_some_and(|version| version.is_before_its_line())
    {
        println!(
            "LyraCore {target} is a test build: no later release can update a Realm that it runs. Only \
             the copy from before this update leads back."
        );
    }
    let local = installed(this, &target);
    if next_line {
        println!(
            "LyraCore {target} is out. The Realm keeps its database when it moves there. \
             Read the release notes of LyraCore {target} before you update, and the guide at \
             {REPOSITORY_URL}/blob/v{target}/docs/updating.md"
        );
        if wish.check && local.is_none() {
            println!("This check changed nothing.");
            return Ok(Next::Nothing);
        }
        if !wish.check && !consents(prompt, wish, &target, local.is_some())? {
            return Ok(Next::Nothing);
        }
    }

    let release = match local {
        Some(release) => release,
        None if wish.check => {
            let copy_step = match record.fit_version(&target) {
                Fit::Updates | Fit::Converts => copy_step_before_download(project, machine)?,
                _ => None,
            };
            println!(
                "From LyraCore {} to {target}, which is not installed. `lyracore update` downloads it \
                 from {}, checks its SHA-256 and installs it. Then it moves this Realm to it.",
                record.release,
                base_url(site, &target)
            );
            if let Some(step) = copy_step {
                println!("{step} The download needs space too.");
            }
            println!("This check changed nothing.");
            return Ok(Next::Nothing);
        }
        None => install(this, runner, site, &target)?,
    };
    // Keep the current entry point during a hand-over to the next line. That Release owns the move.
    if !wish.check && !next_line {
        if let Some(link) = &site.link {
            // The link is only for new folders: a folder finds its own Release beside this one.
            match move_link(link, &release) {
                Ok(true) => println!("Linked {}", link.display()),
                Ok(false) => {}
                Err(error) => eprintln!("Note: {} was not changed: {error}", link.display()),
            }
        }
    }
    Ok(step(this, release))
}

/// Whether the update goes on to the next line. Everything but a yes at a terminal is an error.
fn consents(prompt: &dyn Prompt, wish: &Wish, target: &str, installed: bool) -> Result<bool> {
    // A script that only keeps its Realm up to date must not fail because a new line is out.
    if wish.version.is_none() && !wish.yes && !prompt.can_ask() {
        println!(
            "Nothing changed. To continue with it, run `lyracore update` in a terminal, or pass --yes."
        );
        return Ok(false);
    }
    let question = if installed {
        format!("Continue with the installed LyraCore {target}?")
    } else {
        format!("Download LyraCore {target} and continue?")
    };
    confirm(
        prompt,
        &question,
        "In a script, pass --yes to continue.",
        wish.yes,
    )?;
    Ok(true)
}

fn requests_next_line(
    record: &ProjectRecord,
    current: Option<&Version>,
    version: &str,
    asked: bool,
) -> Result<bool> {
    if !is_release_version(version) {
        return Err(Error::Usage(format!(
            "'{version}' is not a Release version, such as 0.1.1"
        )));
    }
    match record.fit_version(version) {
        // Also a test build, whose Realm no other Release updates.
        _ if record.release == version => Ok(false),
        Fit::Updates | Fit::Runs => Ok(false),
        Fit::Converts => Ok(!asked),
        Fit::OtherLine
            if current
                .zip(Version::parse(version))
                .is_some_and(|(current, target)| target.is_next_line_after(current)) =>
        {
            Ok(true)
        }
        fit => Err(refusal(record, version, fit)),
    }
}

/// Select a newer Release and whether it starts the next line. Explicit same-line requests have
/// already been handled.
fn select(
    this: &Release,
    record: &ProjectRecord,
    current: &Version,
    runner: &dyn ProcessRunner,
    wish: &Wish,
) -> Result<Option<(String, bool)>> {
    if let Some(version) = newest_installed(this, record, current, wish.prerelease) {
        return Ok(Some((version, false)));
    }
    let published = published_releases(runner)?;
    let (own, next) = newest(&published, current, wish.prerelease);
    if let Some(version) = own {
        return Ok(Some((version, false)));
    }
    let is_prerelease = |name: &str, version: &Version| {
        !version.is_full()
            || published.iter().any(|release| {
                release.prerelease && release.tag_name.strip_prefix('v') == Some(name)
            })
    };
    if let Some(name) = &wish.version {
        if !wish.prerelease
            && Version::parse(name).is_some_and(|version| is_prerelease(name, &version))
        {
            return Err(Error::Usage(format!(
                "LyraCore {name} is a prerelease. Pass --prerelease to choose it."
            )));
        }
        return Ok(Some((name.clone(), true)));
    }
    let next = this
        .installed()
        .into_iter()
        .map(|release| release.manifest.version)
        .filter(|name| is_release_version(name))
        .filter(|name| {
            Version::parse(name).is_some_and(|version| {
                version.is_next_line_after(current)
                    && (wish.prerelease || !is_prerelease(name, &version))
            })
        })
        .chain(next)
        .max_by_key(|version| Version::parse(version));
    Ok(next.map(|version| (version, true)))
}

fn step(this: &Release, release: Release) -> Next {
    if release.dir == this.dir {
        Next::This
    } else {
        Next::Other(Box::new(release))
    }
}

/// The installed Release with this version. This one comes first, so that a hand-over ends.
fn installed(this: &Release, version: &str) -> Option<Release> {
    if this.manifest.version == version {
        return Some(this.clone());
    }
    this.installed()
        .into_iter()
        .find(|release| release.manifest.version == version)
}

/// The latest installed release after `current` in its line. A prerelease counts only if it is the
/// one that runs, or if the Operator asks for prereleases.
fn newest_installed(
    this: &Release,
    record: &ProjectRecord,
    current: &Version,
    prerelease: bool,
) -> Option<String> {
    let own = (record.fit(this) == Fit::Updates).then(|| this.manifest.version.clone());
    this.installed()
        .into_iter()
        .map(|release| release.manifest.version)
        .filter(|version| {
            Version::parse(version).is_some_and(|version| {
                version.line() == current.line()
                    && version > *current
                    && (prerelease || version.is_full())
            })
        })
        .chain(own)
        .max_by_key(|version| Version::parse(version))
}

/// The latest published release after `current` in its line, and the latest one of the next line.
fn newest(
    published: &[PublishedRelease],
    current: &Version,
    prerelease: bool,
) -> (Option<String>, Option<String>) {
    let latest = |in_line: fn(&Version, &Version) -> bool| {
        published
            .iter()
            .filter_map(|release| {
                let name = release.tag_name.strip_prefix('v')?;
                let version = Version::parse(name).filter(|_| is_release_version(name))?;
                let wanted = prerelease || (!release.prerelease && version.is_full());
                (wanted && version > *current && in_line(&version, current))
                    .then(|| (version, name.to_owned()))
            })
            .max()
            .map(|(_, name)| name)
    };
    (
        latest(|version, current| version.line() == current.line()),
        latest(Version::is_next_line_after),
    )
}

fn base_url(site: &Site, version: &str) -> String {
    site.base_url
        .clone()
        .unwrap_or_else(|| format!("{RELEASES_URL}/download/v{version}"))
}

/// Downloads a Release and installs it beside this one. It gets its place only when it is complete,
/// checked and on the disk.
fn install(
    this: &Release,
    runner: &dyn ProcessRunner,
    site: &Site,
    version: &str,
) -> Result<Release> {
    let releases = releases_dir(this)?;
    let _lock = Lock::acquire(
        &releases.join(".download.lock"),
        FlockOperation::NonBlockingLockExclusive,
        "another `lyracore update` downloads a Release.",
    )?;
    // The other command can have finished while this one started.
    if let Some(release) = installed(this, version) {
        return Ok(release);
    }
    let name = format!("lyracore-{version}-{}", this.manifest.platform());
    let target = releases.join(&name);
    if backup::exists(&target)? {
        return Err(Error::State(format!(
            "{} is not a complete Release. Delete it, then run `lyracore update` again.",
            target.display()
        )));
    }
    let work = releases.join(".download");
    // A download that was killed leaves its files here.
    backup::remove(&work)?;
    let installed = std::fs::create_dir(&work)
        .map_err(Error::from)
        .and_then(|()| fetch(runner, &base_url(site, version), &work, &name, version))
        .and_then(|unpacked| {
            std::fs::rename(&unpacked, &target)?;
            backup::sync_dir(releases)?;
            Release::load(&target)
        });
    let cleaned = backup::remove(&work);
    let release = installed.map_err(|error| {
        Error::Process(format!(
            "{error}\nLyraCore {version} was not installed, and this Realm was not changed."
        ))
    })?;
    if let Err(error) = cleaned {
        eprintln!("Note: {error}");
    }
    println!("Installed {}", release.dir.display());
    Ok(release)
}

/// Returns the unpacked Release, inside `work`.
fn fetch(
    runner: &dyn ProcessRunner,
    url: &str,
    work: &Path,
    name: &str,
    version: &str,
) -> Result<PathBuf> {
    println!("Downloading LyraCore {version} from {url}");
    let archive = work.join(format!("{name}.tar.gz"));
    let digest = work.join(format!("{name}.tar.gz.sha256"));
    download(runner, &format!("{url}/{name}.tar.gz.sha256"), &digest)?;
    download(runner, &format!("{url}/{name}.tar.gz"), &archive)?;
    let recorded = std::fs::read_to_string(&digest)?;
    let expected = recorded.split_whitespace().next().unwrap_or_default();
    let found = sha256(&archive)?;
    if !found.eq_ignore_ascii_case(expected) {
        return Err(Error::Process(format!(
            "the download's SHA-256 is {found}, but the Release says {expected:?}"
        )));
    }
    runner.run_and_wait(
        &CommandSpec::new("tar")
            .arg("-xzf")
            .arg(archive.to_string_lossy())
            .arg("-C")
            .arg(work.to_string_lossy()),
    )?;
    let dir = work.join(name);
    let release = Release::load(&dir)?;
    let launcher = dir.join(Release::LAUNCHER);
    if release.manifest.version != version || !launcher.is_file() {
        return Err(Error::Process(format!(
            "the archive does not hold LyraCore {version}"
        )));
    }
    // The launcher refuses a machine that the Release cannot run on.
    runner.run_and_wait(&CommandSpec::new(launcher.to_string_lossy()).arg("--help"))?;
    backup::sync_tree(&dir)?;
    Ok(dir)
}

fn download(runner: &dyn ProcessRunner, url: &str, to: &Path) -> Result<()> {
    let progress = if std::io::stderr().is_terminal() {
        "--progress-bar"
    } else {
        "--silent"
    };
    runner
        .run_streaming(
            &CommandSpec::new("curl")
                .arg("-q")
                .arg(progress)
                .arg("-SfL")
                .arg("--connect-timeout")
                .arg("30")
                // A minute without data ends a download that hangs, however large the archive is.
                .arg("--speed-limit")
                .arg("1")
                .arg("--speed-time")
                .arg("60")
                .arg("-o")
                .arg(to.to_string_lossy())
                .arg(url),
        )
        .map_err(|error| Error::Process(format!("cannot download {url}: {error}")))
}

fn sha256(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn releases_dir(release: &Release) -> Result<&Path> {
    release.dir.parent().ok_or_else(|| {
        Error::ProjectLayout(format!("{} has no parent folder", release.dir.display()))
    })
}

/// Points the user's `lyracore` at a later Release than it leads to now. Leaves a link that leads
/// anywhere but into this folder of Releases.
fn move_link(link: &Path, release: &Release) -> Result<bool> {
    let Ok(target) = std::fs::read_link(link) else {
        return Ok(false);
    };
    // `<releases>/<release>/bin/lyracore`. The installer compares the text of the link, so the new
    // one spells `<releases>` as the old one does.
    let mut parents = target.ancestors().skip(2);
    let (Some(linked), Some(spelled), Some(folder)) =
        (parents.next(), parents.next(), link.parent())
    else {
        return Ok(false);
    };
    let releases = releases_dir(release)?.canonicalize()?;
    let leads_here = target.ends_with(Release::LAUNCHER)
        && folder
            .join(spelled)
            .canonicalize()
            .is_ok_and(|dir| dir == releases);
    let (true, Some(linked), Some(name)) =
        (leads_here, linked.file_name(), release.dir.file_name())
    else {
        return Ok(false);
    };
    // A link to a deleted Release leads nowhere, so any installed one is better.
    if let Ok(current) = Release::load(&releases.join(linked)) {
        let version = |release: &Release| Version::parse(&release.manifest.version);
        match (version(&current), version(release)) {
            (Some(current), Some(new)) if current < new => {}
            _ => return Ok(false),
        }
    }
    let temporary = folder.join(".lyracore.new");
    backup::remove(&temporary)?;
    std::os::unix::fs::symlink(spelled.join(name).join(Release::LAUNCHER), &temporary)?;
    std::fs::rename(&temporary, link)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::import::{tests::ScriptedPrompt, TtyPrompt};
    use crate::proc::fake::FakeStack;
    use crate::release::tests::{install_launcher, manifest};
    use crate::release::Manifest;
    use std::os::unix::fs::{symlink, MetadataExt};
    use tempfile::TempDir;

    const LISTING: &str = "releases?per_page=100";

    /// Installed Releases, and a project folder that names the first one.
    struct Installed {
        tmp: TempDir,
        folder: PathBuf,
        disk: Disk,
    }

    /// The free bytes.
    struct Disk(u64);

    impl Machine for Disk {
        fn free_bytes(&self, _dir: &Path) -> Result<u64> {
            Ok(self.0)
        }

        fn clones_files(&self, _dir: &Path) -> bool {
            false
        }

        fn cgroup(&self, _pid: u32) -> Option<String> {
            None
        }
    }

    impl Installed {
        fn new(versions: &[&str]) -> Self {
            let tmp = TempDir::new().unwrap();
            for version in versions {
                install_launcher(
                    &tmp.path().join("releases").join(version),
                    &Manifest {
                        version: (*version).into(),
                        ..manifest()
                    },
                );
            }
            let first = Release::load(&tmp.path().join("releases").join(versions[0])).unwrap();
            let folder = crate::cmd::init::run(&tmp.path().join("realm"), Some(&first)).unwrap();
            Self {
                tmp,
                folder,
                disk: Disk(0),
            }
        }

        fn release(&self, version: &str) -> Release {
            Release::load(&self.tmp.path().join("releases").join(version)).unwrap()
        }

        fn next(&self, this: &str, stack: &FakeStack, wish: &Wish) -> Result<Next> {
            self.next_with_prompt(this, stack, &TtyPrompt::update_download(), wish)
        }

        fn next_with_prompt(
            &self,
            this: &str,
            stack: &FakeStack,
            prompt: &dyn Prompt,
            wish: &Wish,
        ) -> Result<Next> {
            let this = self.release(this);
            let project = ProjectLayout::from_project_folder(&self.folder, this.clone()).unwrap();
            let site = Site {
                user: std::fs::metadata(&project.state_dir)?.uid(),
                ..Site::default()
            };
            next(
                &project,
                &this,
                &stack.runner(),
                &self.disk,
                &site,
                prompt,
                wish,
            )
        }

        /// Gives the folder to another Release.
        fn made_by(&self, version: &str) {
            let record = ProjectRecord::of(&self.release(version), ProjectLayout::STDB_PORT);
            std::fs::write(
                self.folder.join(ProjectLayout::PROJECT_FILE),
                serde_json::to_string(&record).unwrap(),
            )
            .unwrap();
        }

        fn interrupt_update_to(&self, version: &str) {
            let record = ProjectRecord::read(&self.folder).unwrap();
            let journal = serde_json::json!({
                "from": record, "to": version, "running": false, "client_host": "", "copied": []
            });
            std::fs::write(
                self.folder.join(".lyracore/update.json"),
                journal.to_string(),
            )
            .unwrap();
        }
    }

    fn published(tags: &[(&str, bool)]) -> Vec<PublishedRelease> {
        tags.iter()
            .map(|(tag, prerelease)| PublishedRelease {
                tag_name: (*tag).into(),
                prerelease: *prerelease,
            })
            .collect()
    }

    fn other(release: Release) -> Next {
        Next::Other(Box::new(release))
    }

    fn version(version: &str) -> Wish {
        Wish {
            version: Some(version.into()),
            ..Wish::default()
        }
    }

    #[test]
    fn the_newest_full_release_of_the_line_is_selected() {
        let releases = published(&[
            ("v0.1.3-rc.1", true),
            ("v0.2.0", false),
            ("v0.1.2", false),
            ("v0.1.10", false),
            ("v0.1.11", true),
            ("v0.1.99/../x", false),
            ("nightly", false),
            ("v0.1.0", false),
        ]);
        let select = |current: &str, prerelease| {
            newest(&releases, &Version::parse(current).unwrap(), prerelease)
        };
        let next_line = Some("0.2.0".to_owned());
        assert_eq!(
            select("0.1.0", false),
            (Some("0.1.10".into()), next_line.clone())
        );
        assert_eq!(select("0.1.0", true).0, Some("0.1.11".into()));
        assert_eq!(select("0.1.10", false), (None, next_line));
        assert_eq!(select("0.2.0", false), (None, None));
    }

    #[test]
    fn another_user_is_refused_before_anything_is_downloaded() {
        let machine = Installed::new(&["0.1.0"]);
        let stack = FakeStack::new();
        let this = machine.release("0.1.0");
        let project = ProjectLayout::from_project_folder(&machine.folder, this.clone()).unwrap();
        let site = Site {
            user: std::fs::metadata(&project.state_dir).unwrap().uid() + 1,
            ..Site::default()
        };

        let error = next(
            &project,
            &this,
            &stack.runner(),
            &machine.disk,
            &site,
            &TtyPrompt::update_download(),
            &version("0.1.1"),
        )
        .unwrap_err();

        assert!(error.to_string().contains("belongs to the user"), "{error}");
        assert!(stack.rendered().is_empty());
    }

    #[test]
    fn a_newer_installed_release_needs_no_network() {
        let machine = Installed::new(&["0.1.0", "0.1.1", "0.1.2", "0.1.3-rc.1", "0.2.0"]);
        let stack = FakeStack::new();
        let next = |this: &str, wish: &Wish| machine.next(this, &stack, wish).unwrap();
        let two = other(machine.release("0.1.2"));
        assert_eq!(next("0.1.1", &Wish::default()), two);
        assert_eq!(next("0.2.0", &Wish::default()), two);
        assert_eq!(next("0.1.2", &Wish::default()), Next::This);
        assert_eq!(next("0.1.2", &version("0.1.2")), Next::This);
        assert_eq!(
            next("0.1.2", &version("0.1.1")),
            other(machine.release("0.1.1"))
        );
        // A prerelease that runs is a choice that the Operator already made.
        assert_eq!(next("0.1.3-rc.1", &Wish::default()), Next::This);
        let prereleases = Wish {
            prerelease: true,
            ..Wish::default()
        };
        assert_eq!(
            next("0.1.1", &prereleases),
            other(machine.release("0.1.3-rc.1"))
        );
        assert!(stack.calls().is_empty());
    }

    #[test]
    fn a_check_asks_github_and_downloads_nothing() {
        let machine = Installed::new(&["0.1.1"]);
        let stack = FakeStack::new().with_stdout(
            LISTING,
            "[{\"tag_name\":\"v0.1.2\",\"prerelease\":false}]\n200",
        );
        let wish = Wish {
            check: true,
            ..Wish::default()
        };
        assert_eq!(machine.next("0.1.1", &stack, &wish).unwrap(), Next::Nothing);
        assert_eq!(stack.calls().len(), 1);
        let releases = std::fs::read_dir(machine.tmp.path().join("releases")).unwrap();
        assert_eq!(releases.count(), 1);
    }

    #[test]
    fn a_check_refuses_too_little_disk_for_a_release_that_is_not_installed() {
        const GIB: u64 = 1 << 30;
        let mut machine = Installed::new(&["0.1.1"]);
        let stack = FakeStack::new();
        let data = machine.folder.join(".lyracore/native-data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::File::create(data.join("commitlog"))
            .unwrap()
            .set_len(4 * GIB)
            .unwrap();
        let wish = Wish {
            check: true,
            ..version("0.1.2")
        };

        machine.disk = Disk(5 * GIB);
        let error = machine.next("0.1.1", &stack, &wish).unwrap_err();
        let error = error.to_string();
        assert!(error.contains("needs 6.0 GiB of free disk"), "{error}");
        assert!(error.contains("has 5.0 GiB"), "{error}");
        machine.disk = Disk(6 * GIB);
        assert_eq!(machine.next("0.1.1", &stack, &wish).unwrap(), Next::Nothing);
        assert!(stack.calls().is_empty());
    }

    #[test]
    fn a_folder_at_the_newest_release_has_nothing_to_do() {
        let machine = Installed::new(&["0.1.1"]);
        let stack = FakeStack::new().with_stdout(LISTING, "[{\"tag_name\":\"v0.1.1\"}]\n200");
        assert_eq!(
            machine.next("0.1.1", &stack, &Wish::default()).unwrap(),
            Next::Nothing
        );
        let limited = FakeStack::new().with_stdout(LISTING, "{}\n403");
        let error = machine
            .next("0.1.1", &limited, &Wish::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("HTTP 403"), "{error}");
        assert!(error.contains("--version"), "{error}");
    }

    #[test]
    fn a_release_candidate_of_0_2_goes_on_to_later_releases() {
        let machine = Installed::new(&["0.2.0-rc.1", "0.2.0-rc.2", "0.2.0"]);
        let stack = FakeStack::new();
        let candidates = Wish {
            prerelease: true,
            ..Wish::default()
        };
        let next = |wish: &Wish| machine.next("0.2.0-rc.1", &stack, wish).unwrap();
        assert_eq!(next(&Wish::default()), other(machine.release("0.2.0")));
        assert_eq!(next(&candidates), other(machine.release("0.2.0")));
        assert_eq!(
            next(&version("0.2.0-rc.2")),
            other(machine.release("0.2.0-rc.2"))
        );
        assert!(stack.calls().is_empty());
    }

    #[test]
    fn a_folder_of_a_prerelease_can_name_its_own_release_again() {
        for own in ["0.1.1", "0.2.0-dev.1"] {
            let next = Installed::new(&[own]).next(own, &FakeStack::new(), &version(own));
            assert_eq!(next.unwrap(), Next::This);
        }
    }

    #[test]
    fn a_version_that_cannot_run_the_folder_is_refused_before_a_download() {
        let machine = Installed::new(&["0.1.1"]);
        let stack = FakeStack::new();
        for (wanted, expected) in [
            ("0.3.0", "only to a later release of its line"),
            ("0.1.0", "cannot go back"),
            ("0.1.2+/../../x", "not a Release version"),
            ("v0.1.2", "not a Release version"),
        ] {
            let error = machine
                .next("0.1.1", &stack, &version(wanted))
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{wanted}: {error}");
        }
        assert!(stack.calls().is_empty());
    }

    #[test]
    fn declining_the_next_line_download_changes_nothing() {
        let machine = Installed::new(&["0.1.1"]);
        let listing = "[{\"tag_name\":\"v0.2.0\"}]\n200";
        for answer in ["no", "", "y"] {
            let stack = FakeStack::new().with_stdout(LISTING, listing);
            let prompt = ScriptedPrompt::new(&[answer]);
            let error = machine
                .next_with_prompt("0.1.1", &stack, &prompt, &Wish::default())
                .unwrap_err();
            assert!(error.to_string().contains("--yes"), "{error}");
            assert_eq!(
                prompt.asked(),
                ["Download LyraCore 0.2.0 and continue? Type 'yes' to continue: "]
            );
            assert_eq!(stack.calls().len(), 1);
            assert!(!machine.tmp.path().join("releases/.download.lock").exists());
        }
    }

    #[test]
    fn an_installed_release_of_the_next_line_still_asks_for_yes() {
        let machine = Installed::new(&["0.1.1", "0.2.0"]);
        let stack = FakeStack::new().with_stdout(LISTING, "[]\n200");
        let no = ScriptedPrompt::new(&["no"]);
        let yes = ScriptedPrompt::new(&["YES"]);
        let wish = version("0.2.0");
        assert!(machine
            .next_with_prompt("0.1.1", &stack, &no, &wish)
            .is_err());
        assert_eq!(
            machine
                .next_with_prompt("0.1.1", &stack, &yes, &wish)
                .unwrap(),
            other(machine.release("0.2.0"))
        );
        let question = ["Continue with the installed LyraCore 0.2.0? Type 'yes' to continue: "];
        assert_eq!(no.asked(), question);
        assert_eq!(yes.asked(), question);
        assert_eq!(stack.calls().len(), 2);
        assert!(!machine.tmp.path().join("releases/.download.lock").exists());
    }

    #[test]
    fn the_release_of_0_2_asks_unless_the_0_1_cli_named_it() {
        let machine = Installed::new(&["0.1.1", "0.1.2", "0.2.0"]);
        let stack = FakeStack::new().with_stdout(LISTING, "[]\n200");
        let check = Wish {
            check: true,
            ..Wish::default()
        };
        let next = |made_by: &str, wish: &Wish| {
            let prompt = ScriptedPrompt::new(&["yes"]);
            machine.made_by(made_by);
            let next = machine.next_with_prompt("0.2.0", &stack, &prompt, wish);
            (next.unwrap(), prompt.asked().len())
        };
        assert_eq!(next("0.1.2", &Wish::default()), (Next::This, 1));
        assert_eq!(next("0.1.2", &version("0.2.0")), (Next::This, 0));
        assert_eq!(next("0.1.2", &check), (Next::This, 0));
        for wish in [Wish::default(), version("0.2.0"), check] {
            let last = other(machine.release("0.1.2"));
            assert_eq!(next("0.1.1", &wish), (last, 0));
        }
    }

    #[test]
    fn an_unfinished_update_goes_to_the_release_that_began_it() {
        let machine = Installed::new(&["0.1.0", "0.1.1", "0.1.2"]);
        let stack = FakeStack::new();
        machine.interrupt_update_to("0.1.2");
        for wish in [Wish::default(), version("0.1.2"), version("0.2.0")] {
            assert_eq!(
                machine.next("0.1.1", &stack, &wish).unwrap(),
                other(machine.release("0.1.2"))
            );
            assert_eq!(machine.next("0.1.2", &stack, &wish).unwrap(), Next::This);
        }
        let error = machine
            .next("0.1.1", &stack, &version("0.1.1"))
            .unwrap_err();
        assert!(error.to_string().contains("cannot go back"), "{error}");
        assert!(stack.calls().is_empty());
    }

    #[test]
    fn a_later_release_can_finish_an_update_that_its_release_cannot() {
        let machine = Installed::new(&["0.1.0", "0.1.1", "0.1.2"]);
        let stack = FakeStack::new();
        machine.interrupt_update_to("0.1.1");
        assert_eq!(
            machine.next("0.1.1", &stack, &version("0.1.2")).unwrap(),
            other(machine.release("0.1.2"))
        );
        assert!(stack.calls().is_empty());
    }

    #[test]
    fn an_unfinished_update_downloads_its_release_again() {
        let machine = Installed::new(&["0.1.0", "0.1.1"]);
        let stack = FakeStack::new();
        machine.interrupt_update_to("0.1.9");
        let check = Wish {
            check: true,
            ..Wish::default()
        };
        assert_eq!(machine.next("0.1.1", &stack, &check).unwrap(), Next::This);
        assert!(stack.calls().is_empty());
        let error = machine
            .next("0.1.1", &stack, &Wish::default())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("LyraCore 0.1.9 was not installed"),
            "{error}"
        );
    }

    #[test]
    fn only_a_link_into_the_releases_moves_and_only_forward() {
        let machine = Installed::new(&["0.1.1", "0.1.2", "0.2.0"]);
        let root = machine.tmp.path();
        // The installer can have seen the folder through another name.
        symlink(root, root.join("other-name")).unwrap();
        let link = root.join("lyracore");
        let spelled = root.join("other-name/releases");
        symlink(spelled.join("0.1.1/bin/lyracore"), &link).unwrap();
        let leads_to = |version: &str| {
            assert_eq!(
                std::fs::read_link(&link).unwrap(),
                spelled.join(version).join("bin/lyracore")
            );
        };
        let move_to = |version: &str| move_link(&link, &machine.release(version)).unwrap();

        assert!(!move_to("0.1.1"));
        assert!(move_to("0.1.2"));
        leads_to("0.1.2");
        assert!(!move_to("0.1.1"));
        // The Release that runs can be older than the one that the link leads to.
        assert!(move_to("0.2.0"));
        assert!(!move_to("0.1.2"));
        leads_to("0.2.0");
        std::fs::remove_dir_all(root.join("releases/0.2.0")).unwrap();
        assert!(move_to("0.1.2"));
        leads_to("0.1.2");

        let new = machine.release("0.1.2");
        let foreign = root.join("foreign");
        symlink("/usr/bin/env", &foreign).unwrap();
        assert!(!move_link(&foreign, &new).unwrap());
        let file = root.join("file");
        std::fs::write(&file, "a launcher of a checkout").unwrap();
        assert!(!move_link(&file, &new).unwrap());
        assert!(!move_link(&root.join("missing"), &new).unwrap());
    }
}
