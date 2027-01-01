//! `lyracore update` in a project folder: move the Realm to this Release, or leave it as it was.
//! docs/commands.md#update-a-project-folder has the order and what each interruption leaves.

use super::backup::{self, Backup};
use crate::cmd::dev::{foreign_process, stop_action, DevManager, StopAction};
use crate::cmd::import::{self, Prompt};
use crate::cmd::init::{refusal, Fit, ProjectRecord};
use crate::cmd::packages::{self, apply::ApplyOptions, PackageState};
use crate::http::HttpClient;
use crate::proc::{CommandSpec, ProcessInspector, ProcessRunner};
use crate::project::{ClientBind, Component, ProjectLayout};
use crate::release::Release;
use crate::rules;
use crate::state::RuntimeState;
use crate::{Error, Result};
use rustix::fs::FlockOperation;
use serde::{Deserialize, Serialize};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
/// For the copy of the rules, and the history and the snapshot that the publish and the first start
/// write.
const WORKING_SPACE: u64 = 2 * GIB;

/// What an update asks the machine, apart from its processes.
pub trait Machine {
    fn free_bytes(&self, dir: &Path) -> Result<u64>;
    /// Whether a copy inside `dir` shares its blocks with the original.
    fn clones_files(&self, dir: &Path) -> bool;
    fn cgroup(&self, pid: u32) -> Option<String>;
}

pub struct RealMachine;

impl Machine for RealMachine {
    fn free_bytes(&self, dir: &Path) -> Result<u64> {
        let disk = rustix::fs::statvfs(dir).map_err(std::io::Error::from)?;
        Ok(disk.f_bavail.saturating_mul(disk.f_frsize))
    }

    fn clones_files(&self, dir: &Path) -> bool {
        let probe = || -> std::io::Result<bool> {
            let probe = tempfile::TempDir::new_in(dir)?;
            let original = probe.path().join("original");
            std::fs::write(&original, [0_u8; 4096])?;
            backup::clone_file(&original, &probe.path().join("copy"))
        };
        probe().unwrap_or(false)
    }

    fn cgroup(&self, pid: u32) -> Option<String> {
        std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()
    }
}

pub struct Tools<'a> {
    pub runner: &'a dyn ProcessRunner,
    pub inspector: &'a dyn ProcessInspector,
    pub http: &'a dyn HttpClient,
    pub prompt: &'a dyn Prompt,
    /// Answers the questions of the update in advance.
    pub yes: bool,
    pub machine: &'a dyn Machine,
}

/// The Host writes this on stderr for each Shard whose log it can only read up to a damaged place.
const DAMAGED_LOG: &str = "the log is damaged after transaction";

/// `.lyracore/update.json`. It exists from the moment the copy is complete until the folder runs one
/// Release again. `project.json` and the copy show how far the update came.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Journal {
    from: ProjectRecord,
    to: String,
    /// Whether the Realm ran before the update, and on which address.
    running: bool,
    client_host: String,
    copied: Vec<String>,
    /// The database can still have the rules of the line before, so nobody has played yet.
    #[serde(default)]
    converts: bool,
}

impl Journal {
    fn reached(&self) -> ProjectRecord {
        ProjectRecord {
            release: self.to.clone(),
            ..self.from.clone()
        }
    }
}

/// Ends the Release name in `project.json` while the new Release can change the data. The CLI of 0.1.0
/// does not know the journal, but it refuses a folder that names another Release, and prints the name.
const PAUSED: &str = " (its update did not finish: run `lyracore update`)";

/// "Return to the copy" in docs/commands.md. This Release prints it, because a link leads to the text of
/// another version.
fn return_steps() -> String {
    include_str!("../../../docs/commands.md")
        .split_once("##### Return to the copy\n\n")
        .and_then(|(_, rest)| rest.split_once("\n<!-- return-to-the-copy:end -->"))
        .map_or("", |(steps, _)| steps)
        .lines()
        .filter(|line| !line.trim_start().starts_with("```"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Refuses another user, also root: the files that it makes would keep the owner out.
pub(super) fn require_owner(project: &ProjectLayout, user: u32) -> Result<()> {
    if std::fs::metadata(&project.state_dir)?.uid() == user {
        return Ok(());
    }
    Err(Error::Usage(format!(
        "{} belongs to the user {}. Run `lyracore update` as that user. Nothing was changed.",
        project.state_dir.display(),
        owner(project)?
    )))
}

/// The name of the user who owns the Realm, or the number of one that `/etc/passwd` does not list.
fn owner(project: &ProjectLayout) -> Result<String> {
    let id = std::fs::metadata(&project.state_dir)?.uid().to_string();
    let users = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let name = users.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        (fields.nth(1) == Some(&id)).then(|| name.to_owned())
    });
    Ok(name.unwrap_or(id))
}

fn journal_file(project: &ProjectLayout) -> PathBuf {
    project.state_dir.join("update.json")
}

/// Keeps an update out while another command changes the folder, until the lock is dropped. `start`
/// has its own lock, because an update runs it.
pub fn use_folder(project: &ProjectLayout) -> Result<Lock> {
    let lock = Lock::acquire(
        &project.state_dir.join("update.lock"),
        FlockOperation::NonBlockingLockShared,
        "`lyracore update` runs in this folder. Wait until it ends.",
    )?;
    require_finished(project)?;
    Ok(lock)
}

/// Refuses other commands while the folder is between two Releases.
pub fn require_finished(project: &ProjectLayout) -> Result<()> {
    if !backup::exists(&journal_file(project))? {
        return Ok(());
    }
    Err(Error::State(
        "an update of this folder did not finish. Run `lyracore update`: it finishes the update, or \
         puts the data from before it back."
            .into(),
    ))
}

pub fn run(
    project: &ProjectLayout,
    release: &Release,
    tools: &Tools<'_>,
    check: bool,
) -> Result<()> {
    let update = Update {
        project,
        release,
        tools,
        backup: Backup::of(project),
    };
    if check {
        return update.check();
    }
    let _lock = Lock::acquire(
        &project.state_dir.join("update.lock"),
        FlockOperation::NonBlockingLockExclusive,
        "another `lyracore` command uses this folder. Wait until it ends.",
    )?;
    match read_journal(project)? {
        Some(journal) => update.resume(journal),
        None => update.begin(),
    }
}

/// The folder as its unfinished update would leave it. Only that Release or a later one of its line can
/// go on with the data. The commit in the record is still the old one.
pub(super) fn unfinished(project: &ProjectLayout) -> Result<Option<ProjectRecord>> {
    Ok(read_journal(project)?.map(|journal| journal.reached()))
}

fn read_journal(project: &ProjectLayout) -> Result<Option<Journal>> {
    let path = journal_file(project);
    if !backup::exists(&path)? {
        return Ok(None);
    }
    serde_json::from_slice(&std::fs::read(&path)?)
        .map(Some)
        .map_err(|error| Error::State(format!("{} is unreadable: {error}", path.display())))
}

pub struct Lock(std::fs::File);

impl Lock {
    pub(super) fn acquire(file: &Path, operation: FlockOperation, held: &str) -> Result<Self> {
        let opened = std::fs::File::create(file)?;
        // Root can run `lyracore sql`. Its lock file must not keep the owner of the folder out.
        if let Some(folder) = file.parent() {
            let owner = std::fs::metadata(folder)?.uid();
            let _ = std::os::unix::fs::fchown(&opened, Some(owner), None);
        }
        rustix::fs::flock(&opened, operation).map_err(|error| {
            Error::Process(if error == rustix::io::Errno::WOULDBLOCK {
                held.into()
            } else {
                format!("cannot lock {}: {error}", file.display())
            })
        })?;
        Ok(Self(opened))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = rustix::fs::flock(&self.0, FlockOperation::Unlock);
    }
}

struct Update<'a> {
    project: &'a ProjectLayout,
    release: &'a Release,
    tools: &'a Tools<'a>,
    backup: Backup,
}

struct Space {
    /// Whether the copy can share its blocks with the data.
    clone: bool,
    needed: u64,
    free: u64,
    /// What to add to `free` for an unfinished copy that the update deletes first.
    note: String,
}

fn failed(backup: &Backup) -> Result<Option<String>> {
    let failed: Vec<_> = backup
        .failed()?
        .values()
        .map(|path| path.display().to_string())
        .collect();
    Ok((!failed.is_empty()).then(|| failed.join(" and ")))
}

fn require_space(project: &ProjectLayout, machine: &dyn Machine) -> Result<Space> {
    let backup = Backup::of(project);
    let state_dir = &project.state_dir;
    let clone = machine.clones_files(state_dir);
    let copy = if clone { 0 } else { backup.size()? };
    let needed = copy + WORKING_SPACE;
    let mut free = machine.free_bytes(state_dir)?;
    let old_copy = backup.discardable()?;
    let mut note = String::new();
    if old_copy >= MIB {
        let (path, size) = (backup.copy(), amount(old_copy));
        note = if clone {
            format!(
                " The update first deletes the old copy in {}, which can free up to {size} more.",
                path.display()
            )
        } else {
            free = free.saturating_add(old_copy);
            format!(
                " That counts the {size} of the old copy in {}, which the update deletes first.",
                path.display()
            )
        };
    }
    if free >= needed {
        return Ok(Space {
            clone,
            needed,
            free,
            note,
        });
    }
    let hint = failed(&backup)?.map_or_else(String::new, |failed| {
        format!(
            " The data that failed updates left is in {failed}. Delete it if you do not need it."
        )
    });
    Err(Error::Process(format!(
        "the update needs {} of free disk for a copy of the Realm and for the start, but {} has {}.{note} \
         Nothing was changed.{hint}",
        amount(needed),
        state_dir.display(),
        amount(free)
    )))
}

/// What `--check` says about the copy. Refuses a disk that is too small, as the update does.
fn copy_step(project: &ProjectLayout, machine: &dyn Machine) -> Result<String> {
    let backup = Backup::of(project);
    let space = require_space(project, machine)?;
    Ok(format!(
        "Copy the Realm's data and keys ({}) to {}. The copy and the start need {} of free disk, and this \
         disk has {}.{}",
        amount(backup.size()?),
        backup.copy().display(),
        amount(space.needed),
        amount(space.free),
        space.note
    ))
}

/// Refuses a folder that an update would leave worse off, before it changes anything.
fn require_ready(project: &ProjectLayout) -> Result<()> {
    Backup::of(project).require_spare_copy()?;
    crate::token::require_kept(project)
}

/// The same for a Release that is not installed. `None` if the update makes no copy.
pub(super) fn copy_step_before_download(
    project: &ProjectLayout,
    machine: &dyn Machine,
) -> Result<Option<String>> {
    require_ready(project)?;
    if !Backup::of(project).has_data()? {
        return Ok(None);
    }
    copy_step(project, machine).map(Some)
}

impl Update<'_> {
    fn begin(&self) -> Result<()> {
        let from = ProjectRecord::read(&self.project.root)?;
        let to = &self.release.manifest.version;
        let fit = from.fit(self.release);
        match fit {
            Fit::Updates | Fit::Converts => {}
            Fit::Runs => {
                println!("This folder already runs LyraCore {to}, the Release that is installed.");
                return Ok(());
            }
            fit => return Err(refusal(&from, to, fit)),
        }
        let converts = fit == Fit::Converts;
        self.release.check_rules()?;
        require_ready(self.project)?;
        self.backup.discard()?;
        if let Some(failed) = failed(&self.backup)? {
            println!("The data that failed updates left is in {failed}. No update deletes it.");
        }
        if !self.backup.has_data()? {
            let _starting = self.lock_start()?;
            // The first start makes the data under this lock.
            if !self.backup.has_data()? {
                self.commit()?;
                println!("This Realm never started. The folder now runs LyraCore {to}.");
                return Ok(());
            }
        }
        let host = self.host()?;
        self.require_possible(host)?;
        let clone = require_space(self.project, self.tools.machine)?.clone;
        let running = host.is_some();
        let client_host = if running {
            self.state()?.client_host
        } else {
            String::new()
        };
        if running && self.installed(&from).is_none() {
            println!(
                "LyraCore {} is not installed here. If the update fails, your data comes back, but \
                 the Realm stays stopped.",
                from.release
            );
        }

        println!("Updating from LyraCore {} to {to}.", from.release);
        if running {
            if let Err(error) = self.stop() {
                return Err(self.nothing_updated(&error, &from, running, &client_host));
            }
        }
        if converts {
            // Before the copy, which can take long.
            let mut damaged = Vec::new();
            let checked = self.convert(true, &mut damaged);
            if !damaged.is_empty() {
                checked
                    .and_then(|()| self.accept_loss(&from))
                    .map_err(|error| self.stopped_by_damage(&damaged, &error, &from))?;
            } else if let Err(error) = checked {
                return Err(self.nothing_updated(&error, &from, running, &client_host));
            }
        }
        let journal = match self.copy(clone, running, &client_host, converts) {
            Ok(journal) => journal,
            Err(error) => {
                let error = match self.drop_copy() {
                    Ok(()) => error,
                    Err(cleanup) => Error::Process(format!("{error}\nCleanup: {cleanup}")),
                };
                return Err(self.nothing_updated(&error, &from, running, &client_host));
            }
        };
        self.forward(&journal, false)
    }

    /// Ends an update that was interrupted after its copy was complete. Only a restore that began goes
    /// back: the Host outlives an update, so players can have used the new Release for days.
    fn resume(&self, journal: Journal) -> Result<()> {
        println!(
            "The last update of this folder, from LyraCore {} to {}, did not finish.",
            journal.from.release, journal.to
        );
        if self.backup.restore_begun()? {
            let interrupted = Error::Process("the restore was interrupted".into());
            return Err(self.undo(&journal, &interrupted));
        }
        self.require_token(&journal)?;
        let record = ProjectRecord::read(&self.project.root)?;
        if record.same_release(&journal.from) {
            // The new Release did not run since, but the old one can have changed the data. Or the
            // Operator returned to the copy, which can still be the only one if a step failed.
            self.backup.require_untouched_or_returned(&journal.copied)?;
            self.release.check_rules()?;
            self.remove_journal()?;
            return self.begin();
        }
        if !record.release.ends_with(PAUSED) {
            return self.finish(&journal);
        }
        let this = &self.release.manifest.version;
        // A prerelease is in no line, so the line cannot tell that it may finish its own update.
        if journal.to != *this && journal.reached().fit(self.release) != Fit::Updates {
            return Err(Error::ProjectLayout(format!(
                "LyraCore {this} cannot finish it, because LyraCore {} can have changed the data. \
                 Nothing was changed. Install LyraCore {} or a later release of its line, then run \
                 `lyracore update` again.",
                journal.to, journal.to
            )));
        }
        self.backup.require_untouched(&journal.copied)?;
        self.release.check_rules()?;
        self.stop_whatever_runs()?;
        println!("Finishing it with LyraCore {this}.");
        let journal = Journal {
            to: this.clone(),
            ..journal
        };
        self.write_journal(&journal)?;
        self.forward(&journal, true)
    }

    /// Refuses to go on without the token file, unless a return to the copy still brings it back.
    fn require_token(&self, journal: &Journal) -> Result<()> {
        if self.backup.restore_begun()? || !self.backup.is_untouched_or_returned(&journal.copied)? {
            return Ok(());
        }
        crate::token::require_kept(self.project)
    }

    /// Whether `resume` makes a new copy.
    fn begins_again(&self, journal: &Journal) -> Result<bool> {
        Ok(!self.backup.restore_begun()?
            && ProjectRecord::read(&self.project.root)?.same_release(&journal.from)
            && self.backup.is_untouched_or_returned(&journal.copied)?)
    }

    /// A failure in the first run puts the copy back. In a later run the data stays, unless the database
    /// did not have its new rules yet.
    fn forward(&self, journal: &Journal, resumed: bool) -> Result<()> {
        if journal.converts {
            let converted = Journal {
                converts: false,
                ..journal.clone()
            };
            if let Err(error) = self
                .convert(false, &mut Vec::new())
                .and_then(|()| self.write_journal(&converted))
            {
                return Err(self.undo(journal, &error));
            }
        }
        let mut left = None;
        let moved = self.open(journal).and_then(|()| {
            match self.update_content() {
                Err(error) if resumed => left = Some(error),
                result => result?,
            }
            self.commit()
        });
        if let Err(error) = moved {
            if !self.committed(journal)? {
                return Err(if resumed {
                    self.stays(journal, &error)
                } else {
                    self.undo(journal, &error)
                });
            }
        }
        let Some(error) = left else {
            return self.finish(journal);
        };
        let error = format!(
            "the Realm runs LyraCore {} now, but a step of the update failed: {error}\nThe data stays as \
             it is, because players can have used it since the interruption. When you have solved the \
             problem, run `lyracore packages apply` and `lyracore import check`.",
            self.release.manifest.version
        );
        Err(Error::Process(match self.finish(journal) {
            Ok(()) => error,
            Err(finish) => format!("{error}\n{finish}"),
        }))
    }

    /// Puts the new rules into the database of a Realm of the line before, or only asks whether it takes
    /// them. The Host skips a Shard that has them, so a second run finishes the first. `damaged` gets the
    /// line of each Shard whose log is damaged.
    fn convert(&self, check: bool, damaged: &mut Vec<String>) -> Result<()> {
        // For `lyracore start`. The Host has its own lock.
        let _starting = self.lock_start()?;
        let digest = rules::prepare(self.project, self.tools.runner)?;
        println!(
            "{} the Realm's database. This can take a minute.",
            if check { "Checking" } else { "Converting" }
        );
        let mut command =
            CommandSpec::new(self.release.host_bin().to_string_lossy()).arg("convert");
        if check {
            command = command.arg("--check");
        }
        command = command
            .arg("--data-dir")
            .arg(self.project.data_dir().to_string_lossy())
            .arg("--rules")
            .arg(digest)
            .env(
                "LYRACORE_RULES_DIR",
                self.project.rules_dir().to_string_lossy(),
            )
            .cwd(&self.project.root);
        self.tools
            .runner
            .run_streaming_observing_stderr(&command, &mut |line| {
                if line.contains(DAMAGED_LOG) {
                    damaged.push(line.to_owned());
                }
            })
    }

    /// Asks whether to go on without the changes that a damaged log lost.
    fn accept_loss(&self, from: &ProjectRecord) -> Result<()> {
        println!(
            "The changes after the damage are lost. LyraCore {} cannot read them either.",
            from.release
        );
        if !self.tools.yes && !self.tools.prompt.can_ask() {
            return Err(Error::Usage(
                "there is no terminal to ask whether to go on. Run the update again in a terminal and \
                 answer the question."
                    .into(),
            ));
        }
        packages::confirm(
            self.tools.prompt,
            "Go on without these changes?",
            "Nothing was updated.",
            self.tools.yes,
        )
    }

    /// The Realm stays stopped here, because each start writes to the damaged data.
    fn stopped_by_damage(&self, damaged: &[String], error: &Error, from: &ProjectRecord) -> Error {
        let folder = self.project.root.display();
        let data = self.project.data_dir();
        Error::Process(format!(
            "the Realm is stopped, because a start writes to its damaged data. Nothing was updated.\n  \
             {}\n{error}\nFirst copy the data, because the update has not made a copy yet:\n  cp -a '{}' \
             '{folder}/native-data-damaged'\nAn older backup can still hold the lost changes. To go on \
             without them, use one of these in {folder}:\n  lyracore update    # moves to LyraCore {}, \
             answer yes\n  lyracore start     # keeps LyraCore {}",
            damaged.join("\n  "),
            data.display(),
            self.release.manifest.version,
            from.release
        ))
    }

    /// Publishes the Module, repairs the data and lets players in.
    fn open(&self, journal: &Journal) -> Result<()> {
        // A start that finds a running Host neither publishes nor repairs.
        if let Some(pid) = self.host()? {
            return Err(Error::Process(format!(
                "another command started this Realm during the update (PID {pid})"
            )));
        }
        self.start(&journal.client_host)
    }

    fn update_content(&self) -> Result<()> {
        let Tools {
            runner,
            inspector,
            http,
            prompt,
            ..
        } = *self.tools;
        // A Package can change spells only on an imported world.
        if !import::world_was_imported(self.project) {
            return Ok(());
        }
        if self.has_enabled_package()? {
            let options = ApplyOptions {
                yes: true,
                ..ApplyOptions::default()
            };
            packages::apply::run(self.project, runner, inspector, http, prompt, &options)?;
        }
        import::run_check(self.project, http, &[])
    }

    /// From here on, the folder belongs to the new Release.
    fn commit(&self) -> Result<()> {
        self.write_record(&ProjectRecord::of(self.release, self.project.http_port))
    }

    fn write_record(&self, record: &ProjectRecord) -> Result<()> {
        backup::replace_file(
            &self.project.root.join(ProjectLayout::PROJECT_FILE),
            (serde_json::to_string_pretty(record)? + "\n").as_bytes(),
        )
    }

    fn committed(&self, journal: &Journal) -> Result<bool> {
        let record = ProjectRecord::read(&self.project.root)?;
        Ok(!record.same_release(&journal.from) && !record.release.ends_with(PAUSED))
    }

    fn finish(&self, journal: &Journal) -> Result<()> {
        let record = ProjectRecord::read(&self.project.root)?;
        println!("The Realm runs LyraCore {} from now on.", record.release);
        let settled = self.backup.keep().and_then(|()| {
            // After an interruption, the Realm can be stopped although it ran before the update.
            match (journal.running, self.host()?.is_some()) {
                (true, false) if record.names(self.release) => self.start(&journal.client_host),
                (false, true) => self.stop(),
                _ => Ok(()),
            }
        });
        if let Err(error) = settled {
            return Err(Error::Process(format!(
                "the update is complete, but this step after it failed: {error}\nRun `lyracore \
                 update` again to repeat the step."
            )));
        }
        self.remove_journal()?;
        println!(
            "The data from before the update is in {}. The next successful update replaces it.",
            self.backup.previous().display()
        );
        if self.host()?.is_none() {
            println!("The Realm is stopped. Start it with `lyracore start`.");
        }
        // The update is complete, so a folder that cannot be read must not make it fail.
        let packages: Vec<_> = packages::official::of_another_release(self.project)
            .unwrap_or_default()
            .iter()
            .map(|name| name.as_str().to_owned())
            .collect();
        if !packages.is_empty() {
            println!(
                "LyraCore {} was tested with another version of these Official Packages: {}. To get \
                 that version, run:\n  lyracore packages update\n  lyracore packages apply",
                self.release.manifest.version,
                packages.join(", ")
            );
        }
        Ok(())
    }

    /// Puts the Realm back as it was, and says how that went after the reason for it.
    fn undo(&self, journal: &Journal, error: &Error) -> Error {
        eprintln!("The update did not succeed. Putting the data from before it back.");
        let to = &journal.to;
        let from = &journal.from.release;
        let left = match self.put_back(journal) {
            Ok(left) => left,
            Err(restore) => {
                let next = match self.backup.restore_begun() {
                    Ok(false) => "goes on with the new Release and the data that is there now",
                    _ => "puts the rest back",
                };
                return Error::Process(format!(
                    "the update to LyraCore {to} failed: {error}\nThe data from before the update is \
                     not back: {restore}\nIt is safe in {}, so do not delete that folder. The next \
                     `lyracore update` {next}.",
                    self.backup.copy().display()
                ));
            }
        };
        let left = left.map_or_else(String::new, |left| {
            format!(
                "\nThe data that the update left is in {}. It has everything that players did after \
                 the copy. No update deletes it, so delete it yourself when you do not need it.",
                left.display()
            )
        });
        let realm = self.bring_back(&journal.from, journal.running, &journal.client_host);
        Error::Process(format!(
            "the update to LyraCore {to} failed: {error}\nThis folder is back at LyraCore {from}, with \
             the data from before the update. {realm}\nThe logs are in {}.{left}",
            self.project.logs_dir.display()
        ))
    }

    fn stays(&self, journal: &Journal, error: &Error) -> Error {
        Error::Process(format!(
            "the update to LyraCore {} did not finish: {error}\nThe data stays as it is, because \
             players can have used the new Release since the interruption. The logs are in {}. When \
             you have solved the problem, run `lyracore update` again. `lyracore update --version \
             VERSION` takes a later release of the line. The data from before the update is still in \
             {}. `lyracore update --check` shows the steps to return to it.",
            journal.to,
            self.project.logs_dir.display(),
            self.backup.copy().display()
        ))
    }

    fn put_back(&self, journal: &Journal) -> Result<Option<PathBuf>> {
        self.stop_whatever_runs()?;
        let lock = self.backup.lock_data()?;
        let left = self.backup.put_back(&journal.copied)?;
        drop(lock);
        self.remove_journal()?;
        Ok(left)
    }

    fn nothing_updated(
        &self,
        error: &Error,
        from: &ProjectRecord,
        running: bool,
        client_host: &str,
    ) -> Error {
        let realm = self.bring_back(from, running, client_host);
        Error::Process(format!("{error}\nNothing was updated. {realm}"))
    }

    /// Starts the earlier Release if the Realm ran before the update. Returns what to tell the
    /// Operator, because the error that led here matters more than a failure of this step.
    fn bring_back(&self, from: &ProjectRecord, running: bool, client_host: &str) -> String {
        let forgotten = match self.host() {
            Ok(Some(pid)) => {
                return format!(
                    "The Native Host (PID {pid}) still runs, but it can have the signal to stop \
                     already. Look at `lyracore status`. When the Realm has stopped, run `lyracore \
                     start`."
                )
            }
            // The CLI of 0.1.0 does not start while the record names a Host that crashed.
            Ok(None) => self.forget_host(),
            Err(error) => Err(error),
        };
        if let Err(error) = forgotten {
            return format!(
                "The Realm was not started, because its process record is not clear: {error}\nLook at \
                 `lyracore status` first."
            );
        }
        // An earlier Release does not look for the token, and its start would replace the Operator.
        if let Err(error) = crate::token::require_kept(self.project) {
            return format!("The Realm is stopped. {error}");
        }
        if !running {
            return "The Realm is stopped, as it was before.".into();
        }
        let Some(old) = self.installed(from) else {
            return format!(
                "The Realm is stopped, because LyraCore {} is not installed here. Install it, then \
                 start the Realm.",
                from.release
            );
        };
        let launcher = old.dir.join(Release::LAUNCHER);
        let mut command = CommandSpec::new(launcher.to_string_lossy())
            .arg("start")
            .cwd(&self.project.root);
        if let Some((option, ip)) = ClientBind::from_recorded(client_host).option() {
            command = command.arg(option).arg(ip.to_string());
        }
        match self.tools.runner.run_streaming(&command) {
            Ok(()) => format!("The Realm runs again with LyraCore {}.", from.release),
            Err(error) => format!(
                "The Realm is stopped, because LyraCore {} did not start: {error}",
                from.release
            ),
        }
    }

    fn check(&self) -> Result<()> {
        if let Some(journal) = read_journal(self.project)? {
            println!(
                "The last update of this folder did not finish. `lyracore update` finishes it, or puts \
                 the data from before it back."
            );
            if backup::exists(&self.backup.copy())? && !self.backup.restore_begun()? {
                println!("\n{}", return_steps());
            }
            self.require_token(&journal)?;
            if self.begins_again(&journal)? {
                println!(
                    "\n`lyracore update` begins again: {}",
                    copy_step(self.project, self.tools.machine)?
                );
            }
            return Ok(());
        }
        let from = ProjectRecord::read(&self.project.root)?;
        let to = &self.release.manifest.version;
        let fit = from.fit(self.release);
        match fit {
            Fit::Updates | Fit::Converts => {}
            Fit::Runs => {
                println!("This folder already runs LyraCore {to}, the Release that is installed.");
                return Ok(());
            }
            fit => return Err(refusal(&from, to, fit)),
        }
        self.release.check_rules()?;
        require_ready(self.project)?;
        if let Some(failed) = failed(&self.backup)? {
            println!("The data that failed updates left is in {failed}. No update deletes it.");
        }
        if !self.backup.has_data()? {
            println!("This Realm never started. `lyracore update` only records LyraCore {to}.");
            return Ok(());
        }
        let host = self.host()?;
        self.require_possible(host)?;
        let copy_step = copy_step(self.project, self.tools.machine)?;
        let mut steps = Vec::new();
        if host.is_some() {
            steps.push("Stop the Realm, which saves every Character.".to_owned());
        }
        if fit == Fit::Converts {
            steps.push(format!(
                "Check that the Realm's database takes the rules of LyraCore {to}. If not, everything \
                 stays as it is. This check cannot say so now, because the Realm must be stopped for it."
            ));
        }
        steps.push(copy_step);
        if fit == Fit::Converts {
            steps.push("Put these rules into the database, which keeps its rows.".into());
        }
        steps.push(format!(
            "Start the Realm with LyraCore {to}, which publishes its Module and repairs the data."
        ));
        if import::world_was_imported(self.project) {
            if self.has_enabled_package()? {
                steps.push("Apply the enabled Packages.".into());
            }
            steps.push("Check the imported world.".into());
        }
        steps.push(format!("Record LyraCore {to} for this folder."));
        if host.is_none() {
            steps.push("Stop the Realm, because it is stopped now.".into());
        }
        println!("From LyraCore {} to {to}:", from.release);
        for (number, step) in steps.iter().enumerate() {
            println!("  {}. {step}", number + 1);
        }
        println!("If a step after the copy fails, the update puts the copy back.");
        println!("This check changed nothing.");
        Ok(())
    }

    /// Everything that would stop the update later, checked before it changes anything.
    fn require_possible(&self, host: Option<u32>) -> Result<()> {
        self.backup.require_movable()?;
        match host {
            Some(pid) => {
                let own = self.tools.machine.cgroup(std::process::id());
                let service = self
                    .tools
                    .machine
                    .cgroup(pid)
                    // This command and a Host that it could have started share a cgroup.
                    .filter(|cgroup| own.as_ref() != Some(cgroup))
                    .and_then(|cgroup| Service::of(&cgroup));
                match service {
                    Some(service) => Err(service.refusal(&owner(self.project)?)),
                    None => self.require_recorded_address(),
                }
            }
            None => {
                let ports = [
                    self.project.http_port,
                    ProjectLayout::LOGON_PORT,
                    ProjectLayout::WORLD_PORT,
                ];
                let host = ClientBind::Loopback.host();
                match ports
                    .into_iter()
                    .find(|port| self.tools.inspector.serving(&host, *port))
                {
                    Some(port) => Err(Error::Process(format!(
                        "the update has to start this Realm, but another program uses port {port}. If \
                         it is another Realm, stop that Realm first. Nothing was changed."
                    ))),
                    None => Ok(()),
                }
            }
        }
    }

    fn copy(
        &self,
        clone: bool,
        running: bool,
        client_host: &str,
        converts: bool,
    ) -> Result<Journal> {
        // The first is for `lyracore start`, which can run before a Host does.
        let _starting = self.lock_start()?;
        let _lock = self.backup.lock_data()?;
        println!(
            "Copying the Realm's data ({}) to {}.",
            amount(self.backup.size()?),
            self.backup.copy().display()
        );
        let journal = Journal {
            from: ProjectRecord::read(&self.project.root)?,
            to: self.release.manifest.version.clone(),
            running,
            client_host: client_host.to_owned(),
            copied: self.backup.make(clone)?,
            converts,
        };
        self.write_journal(&journal)?;
        // Under both locks, so that the old Release cannot start between the copy and this.
        self.write_record(&ProjectRecord {
            release: format!("{}{PAUSED}", journal.from.release),
            ..journal.from.clone()
        })?;
        Ok(journal)
    }

    /// Ends an update whose copy failed. Only a journal says that the copied record is complete.
    fn drop_copy(&self) -> Result<()> {
        if backup::exists(&journal_file(self.project))? {
            self.backup.put_record_back()?;
            self.remove_journal()?;
        }
        self.backup.discard()
    }

    /// The lock that `lyracore start` holds, also the one of 0.1.0.
    fn lock_start(&self) -> Result<Lock> {
        Lock::acquire(
            &self.project.state_dir.join("start.lock"),
            FlockOperation::NonBlockingLockExclusive,
            "another command starts this Realm.",
        )
    }

    fn forget_host(&self) -> Result<()> {
        let mut state = self.state()?;
        if state.spacetime.take().is_some() {
            state.save(&self.project.state_file())?;
        }
        Ok(())
    }

    fn write_journal(&self, journal: &Journal) -> Result<()> {
        backup::replace_file(
            &journal_file(self.project),
            serde_json::to_string_pretty(journal)?.as_bytes(),
        )
    }

    fn remove_journal(&self) -> Result<()> {
        backup::remove(&journal_file(self.project))?;
        backup::sync_dir(&self.project.state_dir)
    }

    fn installed(&self, record: &ProjectRecord) -> Option<Release> {
        self.release
            .installed_beside(&record.release, &record.core_commit)
    }

    fn has_enabled_package(&self) -> Result<bool> {
        Ok(packages::inventory(self.project)?
            .iter()
            .any(|package| package.state == PackageState::Enabled))
    }

    fn state(&self) -> Result<RuntimeState> {
        RuntimeState::load(&self.project.state_file())
    }

    fn require_recorded_address(&self) -> Result<()> {
        match ClientBind::from_recorded(&self.state()?.client_host).option() {
            Some((_, ip)) if !self.tools.inspector.has_address(ip) => Err(Error::Process(format!(
                "the update has to start this Realm again on {ip}, which is not an address of this \
                 machine now. If it is a VPN address, connect the VPN first. If the address is gone for \
                 good, run `lyracore stop`, then update. Nothing was changed."
            ))),
            _ => Ok(()),
        }
    }

    /// The PID of the Host that this folder started, if it runs.
    fn host(&self) -> Result<Option<u32>> {
        let state = self.state()?;
        let recorded = state
            .record(Component::Spacetime)
            .map(|record| Ok::<_, Error>((record, record.find(self.tools.inspector)?)))
            .transpose()?;
        match stop_action(recorded) {
            StopAction::Stop(pid) => Ok(Some(pid)),
            StopAction::NothingRecorded | StopAction::AlreadyGone(_) => Ok(None),
            StopAction::Refuse {
                pid,
                expected,
                found,
            } => Err(Error::ForeignProcess {
                component: Component::Spacetime.as_str(),
                pid,
                explanation: foreign_process(self.project, pid, &expected, &found),
            }),
        }
    }

    fn dev(&self) -> Result<DevManager> {
        DevManager::for_update(ProjectLayout::from_project_folder(
            &self.project.root,
            self.release.clone(),
        )?)
    }

    fn start(&self, client_host: &str) -> Result<()> {
        self.dev()?.up(
            self.tools.runner,
            self.tools.inspector,
            self.tools.http,
            ClientBind::from_recorded(client_host),
        )
    }

    fn stop(&self) -> Result<()> {
        self.dev()?
            .down(self.tools.runner, self.tools.inspector, false)
    }

    /// Fails only while a Host still runs. A Host that did not confirm its last save is stopped too.
    fn stop_whatever_runs(&self) -> Result<()> {
        if self.host()?.is_none() {
            return Ok(());
        }
        let stopped = self.stop();
        if self.host()?.is_none() {
            return Ok(());
        }
        stopped.and(Err(Error::Process("the Native Host still runs".into())))
    }
}

/// The systemd service that runs a process.
#[derive(Debug, PartialEq, Eq)]
struct Service {
    unit: String,
    user: bool,
}

impl Service {
    /// Reads `/proc/PID/cgroup`. A terminal can be a service too: desktops name those `app-…`.
    fn of(cgroup: &str) -> Option<Self> {
        let path = cgroup.lines().find_map(|line| {
            line.strip_prefix("0::")
                .or_else(|| line.split_once(":name=systemd:").map(|(_, path)| path))
        })?;
        let unit = path.rsplit('/').next()?;
        if !unit.ends_with(".service") || unit.starts_with("app-") {
            return None;
        }
        Some(Self {
            unit: unit.to_owned(),
            user: path.contains("/user@"),
        })
    }

    fn refusal(&self, owner: &str) -> Error {
        let Self { unit, user } = self;
        let systemctl = if *user {
            "systemctl --user"
        } else {
            "sudo systemctl"
        };
        Error::Usage(format!(
            "the service {unit} runs this Realm, so nothing was changed. Run these commands instead, \
             and `lyracore update` as the user {owner}:\n  {systemctl} stop {unit}\n  lyracore update\n  {systemctl} start {unit}\nIf you started the \
             Realm with `lyracore start`, use `lyracore stop` and `lyracore start` in place of the first \
             and the last command."
        ))
    }
}

fn amount(bytes: u64) -> String {
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else {
        format!("{} MiB", bytes.div_ceil(MIB))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::import::{tests::ScriptedPrompt, TtyPrompt};
    use crate::http::fake::FakeHttp;
    use crate::own_host::OwnHost;
    use crate::proc::fake::{Call, FakeStack};
    use crate::release::tests::{install_launcher, manifest, release};
    use crate::release::Manifest;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::fs;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use tempfile::TempDir;

    const LAN: &str = "192.168.1.50";

    struct FakeMachine {
        free: u64,
        clones: bool,
        cgroups: HashMap<u32, String>,
    }

    impl FakeMachine {
        fn new() -> Self {
            Self {
                free: 100 * GIB,
                clones: false,
                cgroups: HashMap::new(),
            }
        }

        fn with_free(free: u64) -> Self {
            Self {
                free,
                ..Self::new()
            }
        }
    }

    impl Machine for FakeMachine {
        fn free_bytes(&self, _dir: &Path) -> Result<u64> {
            Ok(self.free)
        }

        fn clones_files(&self, _dir: &Path) -> bool {
            self.clones
        }

        fn cgroup(&self, pid: u32) -> Option<String> {
            self.cgroups.get(&pid).cloned()
        }
    }

    /// What happens after a publish changed the data.
    #[derive(Clone, Copy, PartialEq)]
    enum Publish {
        Works,
        Fails,
        /// And another program takes the lock of the data until the update ends.
        FailsAndLocksTheData,
        KillsTheUpdate,
        /// The update dies in the check of the imported world.
        WorksButTheCheckKills,
        /// The Host dies in the same check.
        WorksButTheHostCrashes,
    }

    /// A node that can end the update or its Host when it checks the world.
    struct Node {
        inner: FakeHttp,
        then: Publish,
        stack: FakeStack,
        state_file: PathBuf,
        data: PathBuf,
        lock: RefCell<Option<Lock>>,
    }

    impl HttpClient for Node {
        fn post_json(&self, url: &str, bearer: Option<&str>, body: &str) -> Result<String> {
            if url.contains("check_world_content") {
                match self.then {
                    Publish::WorksButTheCheckKills => panic!("the update dies here"),
                    Publish::WorksButTheHostCrashes => {
                        let state = RuntimeState::load(&self.state_file)?;
                        self.stack
                            .runner()
                            .terminate(state.spacetime.unwrap().pid)?;
                        return Err(Error::Process("the connection closed".into()));
                    }
                    _ => {}
                }
            }
            self.inner.post_json(url, bearer, body)
        }

        fn publish_module(&self, url: &str, bearer: &str, module: &[u8]) -> Result<()> {
            fs::create_dir_all(self.data.parent().unwrap()).unwrap();
            fs::write(&self.data, "new data").unwrap();
            if self.then == Publish::FailsAndLocksTheData {
                *self.lock.borrow_mut() = Some(lock(
                    &self.data.ancestors().nth(3).unwrap().join("spacetime.pid"),
                ));
            }
            match self.then {
                Publish::Works
                | Publish::WorksButTheCheckKills
                | Publish::WorksButTheHostCrashes => {}
                Publish::Fails | Publish::FailsAndLocksTheData => {
                    return Err(Error::Process("cannot remove a table".into()))
                }
                Publish::KillsTheUpdate => panic!("the update dies here"),
            }
            self.inner.publish_module(url, bearer, module)
        }
    }

    fn lock(path: &Path) -> Lock {
        Lock::acquire(path, FlockOperation::LockExclusive, "held").unwrap()
    }

    /// A Realm that 0.1.0 made, with 0.1.1 and 0.1.2 installed too.
    struct Realm {
        tmp: TempDir,
        stack: FakeStack,
        http: FakeHttp,
        folder: PathBuf,
    }

    impl Realm {
        fn never_started() -> Self {
            let tmp = TempDir::new().unwrap();
            for (version, commit) in [("0.1.0", "a"), ("0.1.1", "b"), ("0.1.2", "c")] {
                install_launcher(
                    &tmp.path().join("releases").join(version),
                    &Manifest {
                        version: version.into(),
                        core_commit: commit.repeat(40),
                        ..manifest()
                    },
                );
            }
            let old = Release::load(&tmp.path().join("releases/0.1.0")).unwrap();
            let folder = crate::cmd::init::run(&tmp.path().join("realm"), Some(&old)).unwrap();
            Self {
                tmp,
                stack: FakeStack::new(),
                http: FakeHttp::new(),
                folder,
            }
        }

        fn running(bind: ClientBind) -> Self {
            let realm = Self::never_started();
            realm
                .dev("0.1.0")
                .up(
                    &realm.stack.runner(),
                    &realm.stack.inspector(),
                    &FakeHttp::new(),
                    bind,
                )
                .unwrap();
            fs::write(realm.data(), "old data").unwrap();
            realm
        }

        fn stopped() -> Self {
            let realm = Self::running(ClientBind::Loopback);
            realm
                .dev("0.1.0")
                .down(&realm.stack.runner(), &realm.stack.inspector(), false)
                .unwrap();
            realm
        }

        /// A Realm of the last 0.1 release, with 0.2.0 and a test build of it installed too.
        fn of_the_line_before(self) -> Self {
            for (version, commit) in [("0.2.0", "d"), ("0.2.0-pr.7", "e")] {
                install_launcher(
                    &self.tmp.path().join("releases").join(version),
                    &Manifest {
                        version: version.into(),
                        core_commit: commit.repeat(40),
                        ..manifest()
                    },
                );
            }
            let port = ProjectRecord::read(&self.folder).unwrap().http_port;
            self.write_record(&ProjectRecord::of(&self.release("0.1.2"), port));
            self
        }

        /// The calls that convert the data, start a Host or start the old Release.
        fn moves(&self) -> Vec<&'static str> {
            let kinds = [
                ("convert --check --data-dir", "check"),
                ("convert --data-dir", "convert"),
                ("spacetimedb-standalone start", "start"),
                ("releases/0.1.2/bin/lyracore start", "old start"),
            ];
            let calls = self.stack.rendered();
            calls
                .iter()
                .filter_map(|call| kinds.iter().find(|(needle, _)| call.contains(needle)))
                .map(|(_, kind)| *kind)
                .collect()
        }

        fn release(&self, version: &str) -> Release {
            Release::load(&self.tmp.path().join("releases").join(version)).unwrap()
        }

        fn project(&self, version: &str) -> ProjectLayout {
            ProjectLayout::from_project_folder(&self.folder, self.release(version)).unwrap()
        }

        fn dev(&self, version: &str) -> DevManager {
            DevManager::new(self.project(version)).unwrap()
        }

        fn update(&self, version: &str, then: Publish) -> Result<()> {
            self.update_on(&FakeMachine::new(), version, then, false)
        }

        fn update_on(
            &self,
            machine: &FakeMachine,
            version: &str,
            then: Publish,
            check: bool,
        ) -> Result<()> {
            let prompt = TtyPrompt::packages_apply();
            self.update_asking(machine, version, then, check, &prompt, false)
        }

        fn update_asking(
            &self,
            machine: &FakeMachine,
            version: &str,
            then: Publish,
            check: bool,
            prompt: &dyn Prompt,
            yes: bool,
        ) -> Result<()> {
            let http = Node {
                inner: self.http.clone(),
                then,
                stack: self.stack.clone(),
                state_file: self.state_dir().join("state.json"),
                data: self.database().join("commitlog"),
                lock: RefCell::new(None),
            };
            let inspector = self.stack.inspector();
            let project = || Ok(self.project(version));
            run(
                &self.project(version),
                &self.release(version),
                &Tools {
                    runner: &OwnHost {
                        inner: &self.stack.runner(),
                        inspector: &inspector,
                        project: &project,
                        any_port: false,
                    },
                    inspector: &inspector,
                    http: &OwnHost {
                        inner: &http,
                        inspector: &inspector,
                        project: &project,
                        any_port: false,
                    },
                    prompt,
                    yes,
                    machine,
                },
                check,
            )
        }

        fn copy_step(&self, machine: &FakeMachine) -> Result<String> {
            copy_step(&self.project("0.1.1"), machine)
        }

        /// Makes a sparse file, which takes no disk space.
        fn set_data_size(&self, bytes: u64) {
            fs::File::create(self.data())
                .unwrap()
                .set_len(bytes)
                .unwrap();
        }

        /// The update stops like a killed process: no clean-up runs, and its Host stays.
        fn update_that_dies(&self, version: &str) {
            self.update_that_dies_at(version, Publish::KillsTheUpdate);
        }

        fn update_that_dies_at(&self, version: &str, step: Publish) {
            let died = catch_unwind(AssertUnwindSafe(|| self.update(version, step)));
            assert!(died.is_err(), "the update must reach the step");
            assert!(require_finished(&self.project(version)).is_err());
            // The CLI of 0.1.0 runs only a folder with exactly its own version.
            let record = ProjectRecord::read(&self.folder).unwrap();
            assert!(!record.names(&self.release("0.1.0")));
            assert!(record.release.contains("run `lyracore update`"));
        }

        fn import_a_world(&self) {
            fs::write(
                self.state_dir().join("world-import.json"),
                r#"["full-world",[0]]"#,
            )
            .unwrap();
        }

        /// The update died, but its Host did not, and then players used it.
        fn played_after_an_update_that_died(&self, version: &str, step: Publish) {
            self.import_a_world();
            self.update_that_dies_at(version, step);
            fs::write(self.data(), "played data").unwrap();
        }

        fn edit_the_port(&self, http_port: u16) {
            let record = ProjectRecord {
                http_port,
                ..ProjectRecord::read(&self.folder).unwrap()
            };
            self.write_record(&record);
        }

        fn write_record(&self, record: &ProjectRecord) {
            fs::write(
                self.folder.join(ProjectLayout::PROJECT_FILE),
                serde_json::to_string(record).unwrap(),
            )
            .unwrap();
        }

        fn state_dir(&self) -> PathBuf {
            self.folder.join(".lyracore")
        }

        fn database(&self) -> PathBuf {
            self.state_dir().join("native-data/replicas/1")
        }

        /// A file of the database. The fake Host makes no database, so this does if the Host ran.
        fn data(&self) -> PathBuf {
            if self.state_dir().join("native-data").exists() {
                fs::create_dir_all(self.database()).unwrap();
            }
            self.database().join("commitlog")
        }

        fn saved(&self, name: &str) -> String {
            let file = format!("backups/{name}/native-data/replicas/1/commitlog");
            fs::read_to_string(self.state_dir().join(file)).unwrap()
        }

        fn made_by(&self) -> String {
            ProjectRecord::read(&self.folder).unwrap().release
        }

        fn state(&self) -> RuntimeState {
            RuntimeState::load(&self.state_dir().join("state.json")).unwrap()
        }

        fn spawns(&self) -> usize {
            self.stack
                .calls()
                .iter()
                .filter(|call| matches!(call, Call::Spawn { .. }))
                .count()
        }

        /// How often an update repaired the data.
        fn repairs(&self) -> usize {
            self.http
                .requests()
                .iter()
                .filter(|request| request.url.ends_with("/call/debug_repair_after_publish"))
                .count()
        }

        fn old_starts(&self) -> Vec<String> {
            self.stack
                .rendered()
                .into_iter()
                .filter_map(|call| {
                    call.split_once("releases/0.1.0/bin/lyracore ")
                        .map(|(_, args)| args.to_owned())
                })
                .collect()
        }

        fn assert_updated(&self, version: &str) {
            assert_eq!(self.made_by(), version);
            assert_eq!(fs::read_to_string(self.data()).unwrap(), "new data");
            assert_eq!(self.saved("previous"), "old data");
            assert!(!self.state_dir().join("backups/update").exists());
            require_finished(&self.project(version)).unwrap();
        }

        fn assert_old_data_without_an_update(&self) {
            assert_eq!(self.made_by(), "0.1.0");
            assert_eq!(fs::read_to_string(self.data()).unwrap(), "old data");
            assert!(!self.state_dir().join("backups/update/native-data").exists());
            require_finished(&self.project("0.1.0")).unwrap();
        }

        fn assert_back_at_the_old_release(&self) {
            assert_eq!(self.made_by(), "0.1.0");
            assert_eq!(fs::read_to_string(self.data()).unwrap(), "old data");
            assert!(!self.state_dir().join("backups/update").exists());
            assert_eq!(self.state().spacetime, None);
            require_finished(&self.project("0.1.0")).unwrap();
        }
    }

    #[test]
    fn a_stopped_realm_is_updated_and_stays_stopped() {
        let realm = Realm::stopped();
        let token = fs::read(realm.state_dir().join("native-owner-token")).unwrap();

        realm.update("0.1.1", Publish::Works).unwrap();

        realm.assert_updated("0.1.1");
        assert_eq!(realm.repairs(), 1);
        assert_eq!(realm.state().spacetime, None);
        assert_eq!(realm.spawns(), 2);
        assert_eq!(
            fs::read(realm.state_dir().join("native-owner-token")).unwrap(),
            token
        );
        // A later update replaces the backup.
        fs::write(realm.data(), "old data").unwrap();
        realm.update("0.1.2", Publish::Works).unwrap();
        realm.assert_updated("0.1.2");
    }

    #[test]
    fn a_running_realm_runs_again_on_the_same_address() {
        let realm = Realm::running(ClientBind::parse_lan(LAN).unwrap());

        realm.update("0.1.1", Publish::Works).unwrap();

        realm.assert_updated("0.1.1");
        assert!(realm.state().spacetime.is_some());
        assert_eq!(realm.state().client_host, LAN);
        assert_eq!(realm.spawns(), 2);
        assert_eq!(realm.stack.terminated().len(), 1);
        assert!(realm.old_starts().is_empty());
    }

    #[test]
    fn a_realm_on_a_vpn_address_keeps_it_through_an_update_and_a_return() {
        const VPN: &str = "100.101.102.103";
        let realm = Realm::running(ClientBind::parse_vpn(VPN).unwrap());

        realm.update("0.1.1", Publish::Fails).unwrap_err();
        assert_eq!(realm.old_starts(), [format!("start --vpn {VPN}")]);

        let realm = Realm::running(ClientBind::parse_vpn(VPN).unwrap());
        realm.update("0.1.1", Publish::Works).unwrap();
        assert_eq!(realm.state().client_host, VPN);
    }

    #[test]
    fn a_running_realm_whose_address_is_gone_is_refused_before_it_stops() {
        for bind in [
            ClientBind::parse_lan(LAN).unwrap(),
            ClientBind::parse_vpn("100.101.102.103").unwrap(),
        ] {
            let host = bind.host();
            let realm = Realm::running(bind);
            let stack = realm.stack.clone().without_address(&host);
            let realm = Realm { stack, ..realm };
            for check in [true, false] {
                let error = realm
                    .update_on(&FakeMachine::new(), "0.1.1", Publish::Works, check)
                    .unwrap_err()
                    .to_string();
                assert!(error.contains(&host), "{error}");
                assert!(error.contains("Nothing was changed"), "{error}");
            }
            assert!(realm.stack.terminated().is_empty());
            assert!(realm.state().spacetime.is_some());
            assert_eq!(realm.made_by(), "0.1.0");
        }
    }

    #[test]
    fn a_failed_publish_puts_the_data_back_and_starts_the_old_release() {
        let realm = Realm::running(ClientBind::parse_lan(LAN).unwrap());

        let error = realm
            .update("0.1.1", Publish::Fails)
            .unwrap_err()
            .to_string();

        for expected in [
            "cannot remove a table",
            "back at LyraCore 0.1.0",
            "runs again with LyraCore 0.1.0",
        ] {
            assert!(error.contains(expected), "{error}");
        }
        realm.assert_back_at_the_old_release();
        assert_eq!(realm.saved("failed"), "new data");
        assert_eq!(realm.old_starts(), [format!("start --lan {LAN}")]);

        // Players can have been in it, so no later update deletes it.
        realm.update("0.1.2", Publish::Works).unwrap();
        realm.assert_updated("0.1.2");
        assert_eq!(realm.saved("failed"), "new data");
    }

    #[test]
    fn a_failed_repair_is_named_and_the_update_can_be_repeated() {
        let realm = Realm {
            http: FakeHttp::refusing("debug_repair_after_publish", "the Shard did not start"),
            ..Realm::stopped()
        };
        for _ in 0..2 {
            let error = realm
                .update("0.1.1", Publish::Works)
                .unwrap_err()
                .to_string();
            assert!(error.contains("debug_repair_after_publish"), "{error}");
            assert!(error.contains("the Shard did not start"), "{error}");
            realm.assert_back_at_the_old_release();
        }
        let realm = Realm {
            http: FakeHttp::new(),
            ..realm
        };
        realm.update("0.1.1", Publish::Works).unwrap();
        realm.assert_updated("0.1.1");
        assert_eq!(realm.repairs(), 1);
    }

    #[test]
    fn a_failed_update_of_a_stopped_realm_starts_nothing() {
        let realm = Realm::stopped();
        let error = realm.update("0.1.1", Publish::Fails).unwrap_err();
        assert!(error.to_string().contains("stopped, as it was before"));
        realm.assert_back_at_the_old_release();
        assert!(realm.old_starts().is_empty());

        realm.update("0.1.1", Publish::Works).unwrap();
        realm.assert_updated("0.1.1");
    }

    #[test]
    fn too_little_disk_stops_the_command_before_it_stops_the_realm() {
        let realm = Realm::running(ClientBind::Loopback);
        let machine = FakeMachine {
            free: GIB,
            ..FakeMachine::new()
        };
        let error = realm
            .update_on(&machine, "0.1.1", Publish::Works, false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("of free disk"), "{error}");
        assert!(error.contains("1.0 GiB"), "{error}");
        assert!(realm.stack.terminated().is_empty());
        assert_eq!(realm.made_by(), "0.1.0");
    }

    #[test]
    fn check_refuses_too_little_disk_as_the_update_does() {
        let realm = Realm::running(ClientBind::Loopback);
        realm.set_data_size(5 * GIB + GIB / 2);
        let machine = FakeMachine {
            free: 6 * GIB,
            ..FakeMachine::new()
        };
        let [check, update] = [true, false].map(|check| {
            realm
                .update_on(&machine, "0.1.1", Publish::Works, check)
                .unwrap_err()
                .to_string()
        });
        assert_eq!(check, update);
        assert!(check.contains("needs 7.5 GiB of free disk"), "{check}");
        assert!(check.contains("has 6.0 GiB"), "{check}");
    }

    #[test]
    fn check_says_how_much_disk_the_copy_and_the_start_need() {
        let realm = Realm::stopped();
        realm.set_data_size(5 * GIB + GIB / 2);
        let step = realm.copy_step(&FakeMachine::with_free(8 * GIB)).unwrap();
        assert!(step.contains("(5.5 GiB)"), "{step}");
        assert!(step.contains("need 7.5 GiB of free disk"), "{step}");
        assert!(step.ends_with("has 8.0 GiB."), "{step}");
    }

    #[test]
    fn check_names_an_old_copy_that_the_update_deletes_first() {
        let realm = Realm::stopped();
        realm.set_data_size(5 * GIB + GIB / 2);
        let left = realm.state_dir().join("backups/update/native-data");
        fs::create_dir_all(&left).unwrap();
        fs::File::create(left.join("half"))
            .unwrap()
            .set_len(2 * GIB)
            .unwrap();

        let step = realm.copy_step(&FakeMachine::with_free(6 * GIB)).unwrap();
        assert!(step.contains("has 8.0 GiB."), "{step}");
        assert!(
            step.contains("counts the 2.0 GiB of the old copy"),
            "{step}"
        );
        let error = realm.copy_step(&FakeMachine::with_free(5 * GIB));
        let error = error.unwrap_err().to_string();
        assert!(error.contains("has 7.0 GiB."), "{error}");
        assert!(
            error.contains("counts the 2.0 GiB of the old copy"),
            "{error}"
        );

        // Shared blocks: how much the old copy frees is not known.
        let shared = FakeMachine {
            clones: true,
            ..FakeMachine::with_free(GIB)
        };
        let error = realm.copy_step(&shared).unwrap_err().to_string();
        assert!(error.contains("has 1.0 GiB."), "{error}");
        assert!(error.contains("can free up to 2.0 GiB more"), "{error}");
        assert!(left.exists());
    }

    #[test]
    fn check_refuses_too_little_disk_for_an_update_that_begins_again() {
        let realm = Realm::stopped();
        let from = ProjectRecord::read(&realm.folder).unwrap();
        realm.update_that_dies("0.1.1");
        let machine = FakeMachine::with_free(GIB);
        let run = |check| realm.update_on(&machine, "0.1.1", Publish::Works, check);
        // An update that goes forward makes no copy.
        run(true).unwrap();
        realm.write_record(&from);

        realm
            .update_on(&FakeMachine::new(), "0.1.1", Publish::Works, true)
            .unwrap();
        let check = run(true).unwrap_err().to_string();
        assert!(check.contains("needs 2.0 GiB of free disk"), "{check}");
        assert!(require_finished(&realm.project("0.1.1")).is_err());
        assert_eq!(check, run(false).unwrap_err().to_string());
    }

    #[test]
    fn a_realm_that_a_service_runs_is_refused_with_three_commands() {
        let realm = Realm::running(ClientBind::Loopback);
        let pid = realm.state().spacetime.unwrap().pid;
        let mut machine = FakeMachine::new();
        let cgroup =
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/lyracore.service\n";
        machine.cgroups.insert(pid, cgroup.into());
        for check in [true, false] {
            let error = realm
                .update_on(&machine, "0.1.1", Publish::Works, check)
                .unwrap_err()
                .to_string();
            for command in [
                "systemctl --user stop lyracore.service",
                "lyracore update",
                "systemctl --user start lyracore.service",
            ] {
                assert!(error.contains(command), "{error}");
            }
        }
        assert!(realm.stack.terminated().is_empty());

        // In a CI job, the runner's own service holds this command and the Host.
        machine.cgroups.insert(std::process::id(), cgroup.into());
        realm
            .update_on(&machine, "0.1.1", Publish::Works, false)
            .unwrap();
    }

    #[test]
    fn a_service_is_told_from_a_terminal_and_a_login() {
        let system = Service::of("0::/system.slice/realm.service\n").unwrap();
        assert!(!system.user);
        assert!(system
            .refusal("lyra")
            .to_string()
            .contains("sudo systemctl stop realm.service"));
        assert!(system
            .refusal("lyra")
            .to_string()
            .contains("`lyracore update` as the user lyra"));
        assert!(Service::of("1:name=systemd:/system.slice/realm.service\n").is_some());
        for cgroup in [
            "0::/user.slice/user-1000.slice/session-3.scope\n",
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.kde.konsole@1.service\n",
            "0::/init.scope\n",
            "0::/\n",
            "",
        ] {
            assert_eq!(Service::of(cgroup), None, "{cgroup}");
        }
    }

    #[test]
    fn a_copy_that_fails_leaves_the_data_alone_and_starts_the_old_release() {
        let realm = Realm::running(ClientBind::Loopback);
        let pid_file = realm.state_dir().join("native-data/spacetime.pid");
        fs::write(&pid_file, "42").unwrap();
        let host = fs::File::open(&pid_file).unwrap();
        rustix::fs::flock(&host, rustix::fs::FlockOperation::LockExclusive).unwrap();

        let error = realm
            .update("0.1.1", Publish::Works)
            .unwrap_err()
            .to_string();

        assert!(error.contains("Nothing was updated"), "{error}");
        realm.assert_back_at_the_old_release();
        assert_eq!(realm.old_starts(), ["start"]);
        assert_eq!(realm.spawns(), 1);
    }

    #[test]
    fn half_a_copy_does_not_stop_the_old_release_or_the_next_update() {
        let realm = Realm::stopped();
        let half = realm.state_dir().join("backups/update/native-data");
        fs::create_dir_all(&half).unwrap();
        fs::write(half.join("commitlog"), "half").unwrap();
        require_finished(&realm.project("0.1.0")).unwrap();

        realm.update("0.1.1", Publish::Works).unwrap();

        realm.assert_updated("0.1.1");
    }

    #[test]
    fn an_update_that_died_between_publish_and_repair_goes_forward_and_repairs() {
        let realm = Realm::running(ClientBind::parse_lan(LAN).unwrap());
        realm.update_that_dies("0.1.1");
        assert_eq!(fs::read_to_string(realm.data()).unwrap(), "new data");
        assert_eq!(realm.repairs(), 0);

        realm.update("0.1.1", Publish::Works).unwrap();

        realm.assert_updated("0.1.1");
        assert_eq!(realm.repairs(), 1);
        assert_eq!(realm.state().client_host, LAN);
        assert!(realm.state().spacetime.is_some());
    }

    #[test]
    fn an_update_that_died_before_it_paused_the_folder_copies_again() {
        let realm = Realm::stopped();
        let from = ProjectRecord::read(&realm.folder).unwrap();
        realm.update_that_dies("0.1.1");
        realm.write_record(&from);
        fs::write(realm.data(), "played with 0.1.0").unwrap();

        realm.update("0.1.1", Publish::Works).unwrap();

        assert_eq!(realm.made_by(), "0.1.1");
        assert_eq!(realm.saved("previous"), "played with 0.1.0");
        assert!(!realm.state_dir().join("backups/failed").exists());
    }

    /// Runs the commands that `lyracore update --check` prints, with a `mv` that fails after `moves`.
    fn return_by_hand(folder: &Path, moves: usize) -> bool {
        let steps = return_steps();
        let start = steps.find("   (\n").unwrap();
        let end = steps.find("\n   )").unwrap();
        let tools = TempDir::new().unwrap();
        let mv = tools.path().join("mv");
        fs::write(
            &mv,
            format!(
                "#!/bin/sh\necho >> \"$0.calls\"\n[ $(wc -l < \"$0.calls\") -le {moves} ] && exec /bin/mv \"$@\"\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&mv, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let path = std::env::var("PATH").unwrap();
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(&steps[start..end + "\n   )".len()])
            .env("PATH", format!("{}:{path}", tools.path().display()))
            .current_dir(folder)
            .output()
            .unwrap();
        let said_so = String::from_utf8_lossy(&output.stdout).contains("is back");
        assert_eq!(output.status.success(), said_so);
        said_so
    }

    /// What the folders of earlier returns hold.
    fn given_up(realm: &Realm) -> Vec<String> {
        let mut found: Vec<_> = fs::read_dir(realm.state_dir().join("backups"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_string_lossy().contains("given-up-"))
            .filter_map(|path| {
                fs::read_to_string(path.join("native-data/replicas/1/commitlog")).ok()
            })
            .collect();
        found.sort();
        found
    }

    #[test]
    fn a_return_by_hand_that_stops_after_any_move_loses_nothing() {
        let mut moves = 0;
        loop {
            let realm = Realm::stopped();
            realm.played_after_an_update_that_died("0.1.1", Publish::KillsTheUpdate);
            let runner = realm.stack.runner();
            let inspector = realm.stack.inspector();
            let _ = realm.dev("0.1.1").down(&runner, &inspector, false);

            let returned = return_by_hand(&realm.folder, moves);
            if !returned && moves > 0 {
                let spawns = realm.spawns();
                let error = realm.update("0.1.1", Publish::Works).unwrap_err();
                let error = error.to_string();
                assert!(error.contains("did not finish"), "after {moves}: {error}");
                assert!(error.contains("`lyracore update --check`"), "{error}");
                assert_eq!(realm.spawns(), spawns);
            }
            assert!(returned || return_by_hand(&realm.folder, 99));

            realm.assert_old_data_without_an_update();
            assert_eq!(given_up(&realm), ["played data"]);
            // A second return finds the folder of the first.
            realm.played_after_an_update_that_died("0.1.1", Publish::KillsTheUpdate);
            let _ = realm.dev("0.1.1").down(&runner, &inspector, false);
            assert!(return_by_hand(&realm.folder, 99));
            realm.assert_old_data_without_an_update();
            assert_eq!(given_up(&realm), ["played data", "played data"]);

            realm.update("0.1.1", Publish::Works).unwrap();
            realm.assert_updated("0.1.1");
            if returned {
                break;
            }
            moves += 1;
        }
        assert!(moves >= 5, "{moves}");
    }

    #[test]
    fn a_project_file_that_came_back_without_the_data_deletes_no_copy() {
        let realm = Realm::stopped();
        realm.played_after_an_update_that_died("0.1.1", Publish::KillsTheUpdate);
        let runner = realm.stack.runner();
        let _ = realm
            .dev("0.1.1")
            .down(&runner, &realm.stack.inspector(), false);
        let record = ProjectLayout::PROJECT_FILE;
        let copied = realm.state_dir().join("backups/update/project.json");
        fs::rename(copied, realm.folder.join(record)).unwrap();

        let error = realm.update("0.1.1", Publish::Works).unwrap_err();

        assert!(error.to_string().contains("did not finish"), "{error}");
        assert_eq!(realm.saved("update"), "old data");
        assert!(return_by_hand(&realm.folder, 99));
        realm.assert_old_data_without_an_update();
    }

    #[test]
    fn a_part_that_the_realm_never_had_does_not_stop_a_return_by_hand() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join(".lyracore");
        fs::create_dir_all(state.join("backups/update/native-data")).unwrap();
        fs::write(state.join("backups/update/project.json"), "{}").unwrap();
        fs::write(state.join("update.json"), "{}").unwrap();
        assert!(return_by_hand(tmp.path(), 99));
        assert!(state.join("native-data").is_dir());
        assert!(state.join("project.json").is_file());
        assert!(!state.join("update.json").exists());
    }

    #[test]
    fn an_edited_port_does_not_end_an_unfinished_update() {
        let realm = Realm::stopped();
        realm.update_that_dies("0.1.1");
        realm.edit_the_port(4000);

        realm.update("0.1.1", Publish::Fails).unwrap_err();
        assert!(require_finished(&realm.project("0.1.1")).is_err());
        assert_eq!(realm.saved("update"), "old data");

        realm.update("0.1.1", Publish::Works).unwrap();
        realm.assert_updated("0.1.1");
        assert_eq!(realm.project("0.1.1").http_port, 4000);
    }

    #[test]
    fn a_host_that_crashed_does_not_stop_the_old_release() {
        let realm = Realm::running(ClientBind::Loopback);
        realm.import_a_world();

        let error = realm
            .update("0.1.1", Publish::WorksButTheHostCrashes)
            .unwrap_err()
            .to_string();

        assert!(error.contains("the connection closed"), "{error}");
        realm.assert_back_at_the_old_release();
        assert_eq!(realm.old_starts(), ["start"]);
    }

    #[test]
    fn a_restore_that_died_goes_on_going_back() {
        let realm = Realm::running(ClientBind::Loopback);
        realm.update_that_dies("0.1.1");
        let copy = realm.state_dir().join("backups/update");
        fs::rename(copy.join("restore"), copy.join("failed")).unwrap();
        fs::rename(
            realm.state_dir().join("native-data"),
            copy.join("failed/native-data"),
        )
        .unwrap();

        let error = realm.update("0.1.1", Publish::Works).unwrap_err();

        assert!(
            error.to_string().contains("restore was interrupted"),
            "{error}"
        );
        realm.assert_back_at_the_old_release();
        assert_eq!(realm.saved("failed"), "new data");
        assert_eq!(realm.old_starts(), ["start"]);
    }

    #[test]
    fn a_start_that_waited_for_an_update_does_not_go_on_with_the_old_release() {
        let realm = Realm::stopped();
        // This `lyracore start` of 0.1.0 has looked at the folder, and an update comes first.
        let start = || {
            let mut dev = realm.dev("0.1.0");
            let http = FakeHttp::new();
            let started = dev.up(
                &realm.stack.runner(),
                &realm.stack.inspector(),
                &http,
                ClientBind::Loopback,
            );
            assert!(http.published().is_empty());
            assert_eq!(realm.state().spacetime, None);
            started.unwrap_err().to_string()
        };
        realm.update("0.1.1", Publish::Works).unwrap();
        assert!(start().contains("LyraCore 0.1.1"));
        fs::write(journal_file(&realm.project("0.1.1")), "{}").unwrap();
        assert!(start().contains("did not finish"));
    }

    #[test]
    fn a_damaged_release_touches_no_realm() {
        let realm = Realm::running(ClientBind::Loopback);
        let rules = realm.release("0.1.1").rules();
        let damaged = |check| {
            fs::write(&rules, "half of the ru").unwrap();
            let stops = realm.stack.terminated();
            let error = realm
                .update_on(&FakeMachine::new(), "0.1.1", Publish::Works, check)
                .unwrap_err();
            assert!(error.to_string().contains("0.1.1 is damaged"), "{error}");
            assert_eq!(realm.stack.terminated(), stops);
            fs::write(&rules, "0.1.1").unwrap();
        };
        damaged(true);
        damaged(false);
        realm.assert_old_data_without_an_update();
        assert!(realm.state().spacetime.is_some());

        realm.update_that_dies("0.1.1");
        damaged(false);
        assert!(realm.state().spacetime.is_some());
        realm.update("0.1.1", Publish::Works).unwrap();
        assert_eq!(realm.made_by(), "0.1.1");
    }

    #[test]
    fn an_update_that_died_after_the_folder_changed_only_cleans_up() {
        for backup_was_kept in [false, true] {
            let realm = Realm::stopped();
            realm.update_that_dies("0.1.1");
            let project = realm.project("0.1.1");
            let record = ProjectRecord::of(&realm.release("0.1.1"), project.http_port);
            realm.write_record(&record);
            if backup_was_kept {
                Backup::of(&project).keep().unwrap();
            }

            realm.update("0.1.1", Publish::Fails).unwrap();

            realm.assert_updated("0.1.1");
            assert_eq!(realm.state().spacetime, None);
        }
    }

    #[test]
    fn play_after_an_interruption_stays_when_a_later_step_fails() {
        let realm = Realm::running(ClientBind::Loopback);
        realm.played_after_an_update_that_died("0.1.1", Publish::WorksButTheCheckKills);
        let realm = Realm {
            http: FakeHttp::refusing("check_world_content", "a map is missing"),
            ..realm
        };

        // The fake publish writes the data, so it stands for the data that players left.
        let error = realm
            .update("0.1.1", Publish::Works)
            .unwrap_err()
            .to_string();

        assert!(error.contains("a map is missing"), "{error}");
        assert!(error.contains("The data stays"), "{error}");
        realm.assert_updated("0.1.1");
        assert!(!realm.state_dir().join("backups/failed").exists());
        assert!(realm.state().spacetime.is_some());
        assert!(realm.old_starts().is_empty());
    }

    #[test]
    fn play_after_an_interruption_stays_when_the_start_fails() {
        // The Host takes players in before the publish, so the step does not matter.
        for step in [Publish::KillsTheUpdate, Publish::WorksButTheCheckKills] {
            let realm = Realm::stopped();
            realm.played_after_an_update_that_died("0.1.1", step);

            let error = realm
                .update("0.1.1", Publish::Fails)
                .unwrap_err()
                .to_string();

            assert!(error.contains("The data stays as it is"), "{error}");
            assert!(error.contains("backups/update"), "{error}");
            assert!(require_finished(&realm.project("0.1.1")).is_err());
            assert_eq!(fs::read_to_string(realm.data()).unwrap(), "new data");
            assert_eq!(realm.saved("update"), "old data");
            assert!(!realm.state_dir().join("backups/failed").exists());

            realm.update("0.1.1", Publish::Works).unwrap();
            realm.assert_updated("0.1.1");
            assert_eq!(realm.state().spacetime, None);
        }
    }

    #[test]
    fn only_the_same_or_a_later_release_finishes_an_update_that_died() {
        let realm = Realm::running(ClientBind::Loopback);
        realm.played_after_an_update_that_died("0.1.1", Publish::KillsTheUpdate);
        realm.update("0.1.2", Publish::Fails).unwrap_err();

        // 0.1.2 can have changed the data, so 0.1.1 does not touch it any more.
        fs::write(realm.data(), "played data").unwrap();
        let error = realm.update("0.1.1", Publish::Works).unwrap_err();
        assert!(error.to_string().contains("Install LyraCore 0.1.2"));
        assert_eq!(fs::read_to_string(realm.data()).unwrap(), "played data");
        assert_eq!(realm.saved("update"), "old data");

        realm.update("0.1.2", Publish::Works).unwrap();
        realm.assert_updated("0.1.2");
    }

    #[test]
    fn a_check_that_fails_in_one_run_puts_the_data_back() {
        let realm = Realm {
            http: FakeHttp::refusing("check_world_content", "a map is missing"),
            ..Realm::stopped()
        };
        realm.import_a_world();
        let error = realm.update("0.1.1", Publish::Works).unwrap_err();
        assert!(error.to_string().contains("a map is missing"), "{error}");
        realm.assert_back_at_the_old_release();
        assert_eq!(realm.saved("failed"), "new data");
    }

    #[test]
    fn a_restore_waits_for_a_host_that_uses_the_data() {
        let realm = Realm::stopped();
        let error = realm
            .update("0.1.1", Publish::FailsAndLocksTheData)
            .unwrap_err()
            .to_string();
        assert!(error.contains("is not back"), "{error}");
        assert!(error.contains("goes on with the new Release"), "{error}");
        assert_eq!(realm.saved("update"), "old data");
        assert_eq!(fs::read_to_string(realm.data()).unwrap(), "new data");
        assert!(require_finished(&realm.project("0.1.1")).is_err());

        realm.update("0.1.1", Publish::Works).unwrap();
        realm.assert_updated("0.1.1");
    }

    #[test]
    fn an_update_waits_for_the_other_commands_of_the_folder() {
        let realm = Realm::running(ClientBind::Loopback);
        let project = realm.project("0.1.0");
        let import = use_folder(&project).unwrap();
        let account = use_folder(&project).unwrap();
        let error = realm.update("0.1.1", Publish::Works).unwrap_err();
        assert!(error.to_string().contains("another `lyracore` command"));
        assert!(realm.stack.terminated().is_empty());
        drop((import, account));

        let update = lock(&realm.state_dir().join("update.lock"));
        assert!(use_folder(&project).is_err());
        assert!(realm.update("0.1.1", Publish::Works).is_err());
        drop(update);
        realm.update("0.1.1", Publish::Works).unwrap();
    }

    #[test]
    fn a_link_in_the_data_stops_the_command_before_it_stops_the_realm() {
        let realm = Realm::running(ClientBind::Loopback);
        let link = realm.state_dir().join("native-data/link");
        std::os::unix::fs::symlink("elsewhere", &link).unwrap();
        for check in [true, false] {
            let error = realm
                .update_on(&FakeMachine::new(), "0.1.1", Publish::Works, check)
                .unwrap_err()
                .to_string();
            assert!(error.contains(&link.display().to_string()), "{error}");
        }
        assert!(realm.stack.terminated().is_empty());
        assert_eq!(realm.made_by(), "0.1.0");
    }

    #[test]
    fn a_start_by_another_command_during_the_copy_stops_the_update() {
        let realm = Realm::stopped();
        let starting = lock(&realm.state_dir().join("start.lock"));
        let error = realm.update("0.1.1", Publish::Works).unwrap_err();
        assert!(error.to_string().contains("another command starts"));
        // `start` takes the same lock later, but then the update has begun.
        assert!(error.to_string().contains("Nothing was updated"));
        assert_eq!(realm.made_by(), "0.1.0");
        drop(starting);

        // This one finished its start between the copy and the publish.
        let realm = Realm::running(ClientBind::Loopback);
        let project = realm.project("0.1.1");
        let release = realm.release("0.1.1");
        let calls = realm.stack.calls().len();
        let update = Update {
            project: &project,
            release: &release,
            tools: &Tools {
                runner: &realm.stack.runner(),
                inspector: &realm.stack.inspector(),
                http: &realm.http,
                prompt: &TtyPrompt::packages_apply(),
                yes: false,
                machine: &FakeMachine::new(),
            },
            backup: Backup::of(&project),
        };
        let journal = Journal {
            from: ProjectRecord::read(&realm.folder).unwrap(),
            to: "0.1.1".into(),
            running: false,
            client_host: String::new(),
            copied: Vec::new(),
            converts: false,
        };
        let error = update.open(&journal).unwrap_err().to_string();
        assert!(error.contains("another command started"), "{error}");
        assert_eq!(realm.stack.calls().len(), calls);
    }

    #[test]
    fn a_realm_that_the_cli_of_0_1_0_started_is_updated() {
        let realm = Realm::running(ClientBind::Loopback);
        let mut state = realm.state();
        let host = state.spacetime.as_mut().unwrap();
        let pid = host.pid;
        // What `ps` prints. The same process has another identity for this CLI.
        host.identity = "Thu Aug 7 10:23:45 2026 spacetimedb-sta".into();
        state.save(&realm.state_dir().join("state.json")).unwrap();
        let stack = realm
            .stack
            .clone()
            .with_process(pid, "boot:now:100")
            .with_legacy_identity(pid, "Thu Aug 7 10:23:45 2026 spacetimedb-sta");
        let realm = Realm { stack, ..realm };

        realm.update("0.1.1", Publish::Works).unwrap();

        realm.assert_updated("0.1.1");
        assert_eq!(realm.stack.terminated(), [pid]);
        assert_ne!(realm.state().spacetime.unwrap().pid, pid);
    }

    #[test]
    fn a_host_that_is_not_provably_ours_is_refused_with_the_way_out() {
        let realm = Realm::running(ClientBind::Loopback);
        let mut state = realm.state();
        let host = state.spacetime.as_mut().unwrap();
        let kill = format!("`kill {}`", host.pid);
        host.identity = "Thu Aug 7 10:23:45 2026 spacetimedb-sta".into();
        state.save(&realm.state_dir().join("state.json")).unwrap();

        let error = realm.update("0.1.1", Publish::Works).unwrap_err();

        let error = error.to_string();
        for expected in ["time zone", &kill, "`lyracore stop`"] {
            assert!(error.contains(expected), "{expected}: {error}");
        }
        assert!(realm.stack.terminated().is_empty());
        assert_eq!(fs::read_to_string(realm.data()).unwrap(), "old data");
    }

    #[test]
    fn a_first_start_keeps_an_update_out() {
        let realm = Realm::never_started();
        let starting = lock(&realm.state_dir().join("start.lock"));
        let error = realm.update("0.1.1", Publish::Works).unwrap_err();
        assert!(error.to_string().contains("another command starts"));
        assert_eq!(realm.made_by(), "0.1.0");
        drop(starting);
        realm.update("0.1.1", Publish::Works).unwrap();
        assert_eq!(realm.made_by(), "0.1.1");
    }

    #[test]
    fn a_realm_that_never_started_only_changes_its_release() {
        let realm = Realm::never_started();
        realm.update("0.1.1", Publish::Works).unwrap();
        assert_eq!(realm.made_by(), "0.1.1");
        assert_eq!(realm.spawns(), 0);
        // The same Release has nothing to do.
        realm.update("0.1.1", Publish::Fails).unwrap();
        let error = realm.update("0.1.0", Publish::Works).unwrap_err();
        assert!(error.to_string().contains("cannot go back"), "{error}");
    }

    #[test]
    fn another_program_on_a_port_is_found_before_the_copy() {
        let realm = Realm::stopped();
        let stack = realm.stack.clone().with_port(ProjectLayout::WORLD_PORT);
        let realm = Realm { stack, ..realm };
        let error = realm.update("0.1.1", Publish::Works).unwrap_err();
        assert!(error.to_string().contains("port 8085"), "{error}");
        assert_eq!(realm.made_by(), "0.1.0");
        assert!(!realm.state_dir().join("backups/update").exists());
    }

    #[test]
    fn an_update_without_the_token_file_changes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        // The publisher configuration: as it was, not readable, gone.
        for (mode, advice) in [
            (Some(0o600), "write the file again"),
            (Some(0o200), "backups/update/native-owner-token"),
            (None, "backups/update/native-owner-token"),
        ] {
            let realm = Realm::running(ClientBind::Loopback);
            let project = realm.project("0.1.0");
            // The copy of an update that stopped before it changed something.
            let left = Backup::of(&project);
            left.make(false).unwrap();
            let last = left.copy().join("native-owner-token");
            let token = fs::read(&last).unwrap();
            fs::remove_file(project.token_file()).unwrap();
            let config = project.native_cli_config();
            match mode {
                Some(mode) => fs::set_permissions(&config, fs::Permissions::from_mode(mode)),
                None => fs::remove_file(&config),
            }
            .unwrap();

            for check in [true, false] {
                let error = realm
                    .update_on(&FakeMachine::new(), "0.1.1", Publish::Works, check)
                    .unwrap_err()
                    .to_string();
                assert!(error.contains("no Operator token"), "{error}");
                assert!(error.contains(advice), "{error}");
            }
            copy_step_before_download(&realm.project("0.1.1"), &FakeMachine::new()).unwrap_err();

            assert!(realm.stack.terminated().is_empty());
            assert!(realm.old_starts().is_empty());
            assert_eq!(fs::read(last).unwrap(), token);
            assert_eq!(realm.made_by(), "0.1.0");
            assert_eq!(config.exists(), mode.is_some());

            // The command in the message is all that the Operator needs.
            let error = realm.update("0.1.1", Publish::Works).unwrap_err();
            let error = error.to_string();
            let (_, command) = error.rsplit_once("again:\n").unwrap();
            let mut shell = std::process::Command::new("sh");
            assert!(shell.args(["-c", command]).status().unwrap().success());
            // The Host ends the file without a line break.
            assert_eq!(fs::read(project.token_file()).unwrap().trim_ascii(), token);
            realm.update("0.1.1", Publish::Works).unwrap();
            realm.assert_updated("0.1.1");
        }
    }

    #[test]
    fn a_realm_whose_first_start_failed_is_still_updated() {
        let realm = Realm::never_started();
        // The first start made the folder of the data, and the Host never wrote a token.
        fs::create_dir(realm.state_dir().join("native-data")).unwrap();
        for check in [true, false] {
            realm
                .update_on(&FakeMachine::new(), "0.1.1", Publish::Works, check)
                .unwrap();
        }
        assert_eq!(realm.made_by(), "0.1.1");
        assert!(realm.project("0.1.1").token_file().is_file());
    }

    #[test]
    fn an_unfinished_update_without_the_token_file_stops_nothing() {
        let realm = Realm::running(ClientBind::Loopback);
        realm.update_that_dies("0.1.1");
        let project = realm.project("0.1.1");
        let token = fs::read(project.token_file()).unwrap();
        fs::remove_file(project.token_file()).unwrap();
        let stopped = realm.stack.terminated().len();

        for check in [true, false] {
            let error = realm
                .update_on(&FakeMachine::new(), "0.1.1", Publish::Works, check)
                .unwrap_err();
            assert!(error.to_string().contains("no Operator token"), "{error}");
        }

        assert_eq!(realm.stack.terminated().len(), stopped);
        fs::write(project.token_file(), token).unwrap();
        realm.update("0.1.1", Publish::Works).unwrap();
        realm.assert_updated("0.1.1");
    }

    #[test]
    fn a_rollback_without_the_token_file_does_not_start_the_old_release() {
        for config_is_gone in [false, true] {
            let realm = Realm::running(ClientBind::Loopback);
            realm.update_that_dies("0.1.1");
            let project = realm.project("0.1.1");
            let copy = realm.state_dir().join("backups/update");
            fs::rename(copy.join("restore"), copy.join("failed")).unwrap();
            // The copy of an earlier `lyracore update` can lack the token.
            fs::remove_file(copy.join("native-owner-token")).unwrap();
            fs::remove_file(project.token_file()).unwrap();
            if config_is_gone {
                fs::remove_file(project.native_cli_config()).unwrap();
            }

            let error = realm.update("0.1.1", Publish::Works).unwrap_err();

            assert!(error.to_string().contains("no Operator token"), "{error}");
            realm.assert_back_at_the_old_release();
            assert!(realm.old_starts().is_empty());
        }
    }

    #[test]
    fn a_rollback_brings_the_token_file_back_and_starts_the_old_release() {
        let realm = Realm::running(ClientBind::Loopback);
        realm.update_that_dies("0.1.1");
        let project = realm.project("0.1.1");
        let copy = realm.state_dir().join("backups/update");
        fs::rename(copy.join("restore"), copy.join("failed")).unwrap();
        let token = fs::read(copy.join("native-owner-token")).unwrap();
        fs::remove_file(project.token_file()).unwrap();

        realm.update("0.1.1", Publish::Works).unwrap_err();

        realm.assert_back_at_the_old_release();
        assert_eq!(fs::read(project.token_file()).unwrap(), token);
        assert_eq!(realm.old_starts(), ["start"]);
    }

    #[test]
    fn check_changes_nothing() {
        let realm = Realm::running(ClientBind::Loopback);
        let before = fs::read_dir(realm.state_dir()).unwrap().count();
        let calls = realm.stack.calls().len();
        realm
            .update_on(&FakeMachine::new(), "0.1.1", Publish::Works, true)
            .unwrap();
        assert_eq!(realm.made_by(), "0.1.0");
        assert_eq!(realm.stack.calls().len(), calls);
        assert_eq!(fs::read_dir(realm.state_dir()).unwrap().count(), before);
    }

    #[test]
    fn a_folder_of_another_line_is_refused() {
        let realm = Realm::stopped();
        let next_line = release(
            &realm.tmp.path().join("releases/0.2.0"),
            &Manifest {
                version: "0.2.0".into(),
                ..manifest()
            },
        );
        assert_eq!(next_line.manifest.version, "0.2.0");
        for check in [true, false] {
            let error = realm
                .update_on(&FakeMachine::new(), "0.2.0", Publish::Works, check)
                .unwrap_err()
                .to_string();
            assert!(error.contains("last 0.1 release first"), "{error}");
        }
        assert_eq!(realm.spawns(), 1);
    }

    #[test]
    fn a_realm_of_0_1_gets_the_new_rules_before_its_start() {
        let realm = Realm::running(ClientBind::Loopback).of_the_line_before();

        realm
            .update_on(&FakeMachine::new(), "0.2.0", Publish::Works, true)
            .unwrap();
        assert_eq!(realm.moves(), ["start"], "the check reached the Realm");
        realm.update("0.2.0", Publish::Works).unwrap();

        realm.assert_updated("0.2.0");
        assert_eq!(realm.moves(), ["start", "check", "convert", "start"]);
        let project = realm.project("0.2.0");
        let rules = rules::file_digest(&realm.release("0.2.0").rules()).unwrap();
        for call in realm.stack.calls() {
            let Call::Stream(spec) = call else { continue };
            if spec.args()[0] == "convert" {
                assert!(spec.program().contains("releases/0.2.0/"));
                assert_eq!(spec.args().last(), Some(&rules));
                let dir = spec.env_value("LYRACORE_RULES_DIR").unwrap();
                assert_eq!(Path::new(dir), project.rules_dir());
            }
        }
    }

    #[test]
    fn a_realm_that_refuses_the_new_rules_runs_again_without_a_copy() {
        let realm = Realm::running(ClientBind::Loopback).of_the_line_before();
        let _ = realm
            .stack
            .clone()
            .fail_on("convert --check", "pkg_old_log (3)");

        let error = realm.update("0.2.0", Publish::Works).unwrap_err();

        assert!(error.to_string().contains("Nothing was updated"), "{error}");
        assert_eq!(realm.moves(), ["start", "check", "old start"]);
        assert_eq!(realm.made_by(), "0.1.2");
        assert_eq!(fs::read_to_string(realm.data()).unwrap(), "old data");
        assert!(!realm.state_dir().join("backups").exists());
        require_finished(&realm.project("0.1.2")).unwrap();
    }

    struct Nobody;

    impl Prompt for Nobody {
        fn ask(&self, _question: &str) -> Result<String> {
            panic!("there is nobody to ask")
        }

        fn can_ask(&self) -> bool {
            false
        }
    }

    #[test]
    fn a_damaged_log_is_given_up_only_with_consent() {
        let (yes, no) = (ScriptedPrompt::new(&["yes"]), ScriptedPrompt::new(&["no"]));
        // The last one is a second Shard that refuses the rules.
        let cases: [(&dyn Prompt, bool, bool, bool); 5] = [
            (&yes, false, false, true),
            (&Nobody, true, false, true),
            (&no, false, false, false),
            (&Nobody, false, false, false),
            (&Nobody, true, true, false),
        ];
        for (prompt, answered, refused, goes_on) in cases {
            let realm = Realm::running(ClientBind::Loopback).of_the_line_before();
            let _ = realm.stack.clone().with_stderr(
                "convert",
                "north: the log is damaged after transaction 304. It goes on after that\n",
            );
            if refused {
                let _ = realm
                    .stack
                    .clone()
                    .fail_on("convert --check", "pkg_old_log");
            }

            let machine = FakeMachine::new();
            let result =
                realm.update_asking(&machine, "0.2.0", Publish::Works, false, prompt, answered);

            if goes_on {
                result.unwrap();
                assert_eq!(realm.moves(), ["start", "check", "convert", "start"]);
                continue;
            }
            let error = result.unwrap_err().to_string();
            let data = realm.state_dir().join("native-data");
            for part in [
                "error: the Realm is stopped",
                "\n  north: the log is damaged after transaction 304.",
                &format!("cp -a '{}'", data.display()),
                "\n  lyracore update ",
                "\n  lyracore start ",
            ] {
                assert!(error.contains(part), "{part}: {error}");
            }
            let nobody_was_asked = !prompt.can_ask() && !answered;
            assert_eq!(
                error.contains("Run the update again in a terminal and answer the question."),
                nobody_was_asked,
                "{error}"
            );
            assert_eq!(realm.moves(), ["start", "check"]);
            assert_eq!(realm.made_by(), "0.1.2");
            assert_eq!(fs::read_to_string(realm.data()).unwrap(), "old data");
            assert!(!realm.state_dir().join("backups").exists());
            require_finished(&realm.project("0.1.2")).unwrap();
        }
        assert_eq!((yes.asked().len(), no.asked().len()), (1, 1));
    }

    /// The Host has other lines too, such as those about a last write that is not complete.
    #[test]
    fn other_lines_of_the_host_ask_nothing() {
        let realm = Realm::running(ClientBind::Loopback).of_the_line_before();
        let _ = realm
            .stack
            .clone()
            .with_stderr("convert", "north: the last transaction is not complete\n");
        let (machine, prompt) = (FakeMachine::new(), &Nobody);
        realm
            .update_asking(&machine, "0.2.0", Publish::Works, false, prompt, false)
            .unwrap();
        realm.assert_updated("0.2.0");
    }

    #[test]
    fn a_failed_conversion_puts_the_data_back() {
        let realm = Realm::running(ClientBind::Loopback).of_the_line_before();
        let _ = realm
            .stack
            .clone()
            .fail_on("convert --data-dir", "the disk is full");

        let error = realm.update("0.2.0", Publish::Works).unwrap_err();

        assert!(
            error.to_string().contains("back at LyraCore 0.1.2"),
            "{error}"
        );
        assert_eq!(realm.moves(), ["start", "check", "convert", "old start"]);
        assert_eq!(realm.made_by(), "0.1.2");
        assert_eq!(fs::read_to_string(realm.data()).unwrap(), "old data");
        require_finished(&realm.project("0.1.2")).unwrap();
    }

    /// The journal says whether the database can still have the old rules.
    #[test]
    fn an_update_that_died_in_the_conversion_repeats_it_or_goes_back() {
        for fails in [false, true] {
            let realm = Realm::stopped().of_the_line_before();
            realm.update_that_dies("0.2.0");
            let project = realm.project("0.2.0");
            let journal = read_journal(&project).unwrap().unwrap();
            assert!(
                !journal.converts,
                "the Host started, so players can have played"
            );
            let journal = Journal {
                converts: true,
                ..journal
            };
            fs::write(
                journal_file(&project),
                serde_json::to_string(&journal).unwrap(),
            )
            .unwrap();
            if fails {
                let _ = realm
                    .stack
                    .clone()
                    .fail_on("convert --data-dir", "the disk is full");
            }

            let result = realm.update("0.2.0", Publish::Works);

            if fails {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("back at LyraCore 0.1.2"), "{error}");
                assert_eq!(realm.made_by(), "0.1.2");
                assert_eq!(fs::read_to_string(realm.data()).unwrap(), "old data");
            } else {
                result.unwrap();
                realm.assert_updated("0.2.0");
            }
            let moves = realm.moves();
            assert_eq!(
                moves[..5],
                ["start", "check", "convert", "start", "convert"]
            );
        }
    }

    #[test]
    fn an_update_that_died_after_the_conversion_does_not_repeat_it() {
        for version in ["0.2.0", "0.2.0-pr.7"] {
            let realm = Realm::stopped().of_the_line_before();
            realm.update_that_dies(version);
            realm.update(version, Publish::Works).unwrap();
            realm.assert_updated(version);
            assert_eq!(
                realm.moves(),
                ["start", "check", "convert", "start", "start"]
            );
        }
    }

    #[test]
    fn an_unfinished_update_inside_0_1_does_not_go_on_to_0_2() {
        let realm = Realm::stopped();
        realm.update_that_dies("0.1.2");
        let paused = ProjectRecord::read(&realm.folder).unwrap();
        let realm = realm.of_the_line_before();
        realm.write_record(&paused);

        let error = realm.update("0.2.0", Publish::Works).unwrap_err();

        assert!(
            error.to_string().contains("0.2.0 cannot finish it"),
            "{error}"
        );
        assert_eq!(realm.moves(), ["start", "start"]);
    }
}
