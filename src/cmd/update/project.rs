//! `lyracore update` in a project folder: move the Realm to this Release, or leave it as it was.
//! docs/commands.md#update-a-project-folder has the order and what each interruption leaves.

use super::backup::{self, Backup};
use crate::cmd::dev::{foreign_process, stop_action, DevManager, StopAction};
use crate::cmd::import::{self, Prompt};
use crate::cmd::init::{refusal, Fit, ProjectRecord};
use crate::cmd::packages::{self, apply::ApplyOptions, PackageState};
use crate::http::HttpClient;
use crate::proc::{CommandSpec, ProcessInspector, ProcessRunner};
use crate::project::{ClientBind, Component, ProjectLayout, Topology};
use crate::release::{Release, Version};
use crate::state::RuntimeState;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
/// For the history and the snapshot that the publish and the first start write.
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
    pub machine: &'a dyn Machine,
}

/// `.lyracore/update.json`. It exists from the moment the copy is complete until the folder runs one
/// Release again. `project.json` and the copy show the rest of how far the update came.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Journal {
    from: ProjectRecord,
    to: String,
    /// Whether the Realm ran before the update, and on which address.
    running: bool,
    client_host: String,
    copied: Vec<String>,
    /// Whether the new Release opened the Realm: its Module is published and the data is repaired.
    /// What players do from then on is worth more than the copy, if the update dies.
    #[serde(default)]
    opened: bool,
}

impl Journal {
    /// What `project.json` says during the update. The CLI of 0.1.0 does not know this journal, but
    /// it refuses a folder that names another Release, and it prints that name.
    fn paused(&self) -> ProjectRecord {
        ProjectRecord {
            release: format!(
                "{} (its update to {} did not finish: run `lyracore update` of {})",
                self.from.release, self.to, self.to
            ),
            ..self.from.clone()
        }
    }
}

fn journal_file(project: &ProjectLayout) -> PathBuf {
    project.state_dir.join("update.json")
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
        "another `lyracore update` runs in this folder.",
    )?;
    match read_journal(project)? {
        Some(journal) => update.resume(&journal),
        None => update.begin(),
    }
}

/// The version that an unfinished update of this folder goes to.
pub(super) fn unfinished(project: &ProjectLayout) -> Result<Option<String>> {
    Ok(read_journal(project)?.map(|journal| journal.to))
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

pub(super) struct Lock(std::fs::File);

impl Lock {
    pub(super) fn acquire(file: &Path, held: &str) -> Result<Self> {
        let file = std::fs::File::create(file)?;
        rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
            .map_err(|_| Error::Process(held.into()))?;
        Ok(Self(file))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = rustix::fs::flock(&self.0, rustix::fs::FlockOperation::Unlock);
    }
}

struct Update<'a> {
    project: &'a ProjectLayout,
    release: &'a Release,
    tools: &'a Tools<'a>,
    backup: Backup,
}

impl Update<'_> {
    fn begin(&self) -> Result<()> {
        let from = ProjectRecord::read(&self.project.root)?;
        let to = &self.release.manifest.version;
        match from.fit(self.release) {
            Fit::Updates => {}
            Fit::Runs => {
                println!("This folder already runs LyraCore {to}, the Release that is installed.");
                return Ok(());
            }
            fit => return Err(refusal(&from, to, fit)),
        }
        self.backup.require_spare_copy()?;
        self.backup.discard()?;
        if !self.backup.has_data()? {
            self.commit()?;
            println!("This Realm never started. The folder now runs LyraCore {to}.");
            return Ok(());
        }
        let host = self.host()?;
        self.require_possible(host)?;
        let clone = self.require_space()?;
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
        let journal = match self.copy(clone, running, &client_host) {
            Ok(journal) => journal,
            Err(error) => {
                // A journal says that the copy is complete, so the journal goes first.
                let cleaned = self.remove_journal().and_then(|()| self.backup.discard());
                let error = match cleaned {
                    Ok(()) => error,
                    Err(cleanup) => Error::Process(format!("{error}\nCleanup: {cleanup}")),
                };
                return Err(self.nothing_updated(&error, &from, running, &client_host));
            }
        };
        self.forward(&journal)
    }

    /// Ends an update that was interrupted after its copy was complete.
    fn resume(&self, journal: &Journal) -> Result<()> {
        println!(
            "The last update of this folder, from LyraCore {} to {}, did not finish.",
            journal.from.release, journal.to
        );
        if self.committed(journal)? {
            return self.finish(journal);
        }
        let interrupted = |why: &str| Error::Process(format!("it was interrupted{why}"));
        if self.backup.restore_begun(&journal.copied)? {
            return Err(self.undo(journal, &interrupted("")));
        }
        let this = &self.release.manifest.version;
        let too_old = match (Version::parse(this), Version::parse(&journal.to)) {
            (Some(this), Some(to)) => this < to,
            _ => *this != journal.to,
        };
        if too_old || journal.from.fit(self.release) != Fit::Updates {
            if journal.opened {
                return Err(Error::ProjectLayout(format!(
                    "LyraCore {this} cannot finish it. This Realm already ran LyraCore {}, so its data \
                     stays as it is. Install LyraCore {} or a later release of its line, then run \
                     `lyracore update` again.",
                    journal.to, journal.to
                )));
            }
            let why = format!(", and LyraCore {this} cannot finish it");
            return Err(self.undo(journal, &interrupted(&why)));
        }
        // Forward, because players can have used the new Release since the interruption.
        self.stop_whatever_runs()?;
        println!("Finishing it with LyraCore {this}.");
        self.forward(journal)
    }

    /// A failure puts the copy back, except after an interruption of a Realm that was open: then the
    /// data stays, because players can have used it since.
    fn forward(&self, journal: &Journal) -> Result<()> {
        let mut left = None;
        let moved = self.open(journal).and_then(|()| {
            match self.update_content() {
                Err(error) if journal.opened => left = Some(error),
                result => result?,
            }
            self.commit()
        });
        if let Err(error) = moved {
            if !self.committed(journal)? {
                return Err(if journal.opened {
                    self.stays_open(journal, &error)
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

    /// Publishes the Module, repairs the data and lets players in.
    fn open(&self, journal: &Journal) -> Result<()> {
        {
            let _starting = self.lock_start()?;
            self.write_record(&journal.paused())?;
            // A start that finds a running Host neither publishes nor repairs.
            if let Some(pid) = self.host()? {
                return Err(Error::Process(format!(
                    "another command started this Realm during the update (PID {pid})"
                )));
            }
        }
        self.start(&journal.client_host)?;
        if journal.opened {
            return Ok(());
        }
        self.write_journal(&Journal {
            opened: true,
            ..journal.clone()
        })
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
            packages::apply::run(self.project, runner, inspector, prompt, &options)?;
        }
        import::run_check(self.project, runner, http, &[])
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
        Ok(record != journal.from && record != journal.paused())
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
                return Error::Process(format!(
                "the update to LyraCore {to} failed: {error}\nThe data from before the update is \
                     not back yet: {restore}\nWhat is missing is safe in {}, so do not delete that \
                     folder. Run `lyracore update` again to continue.",
                self.backup.copy().display()
            ))
            }
        };
        let left = left.map_or_else(String::new, |left| {
            format!(
                "\nThe data that the update left is in {}. It has everything that players did after \
                 the copy, also after an interruption. No update deletes it, so delete it yourself \
                 when you do not need it.",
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

    fn stays_open(&self, journal: &Journal, error: &Error) -> Error {
        Error::Process(format!(
            "the update to LyraCore {} did not finish: {error}\nThis Realm already ran the new Release \
             before the interruption, so its data stays as it is, with everything that players did \
             since. The logs are in {}. When you have solved the problem, run `lyracore update` again. \
             The data from before the update is still in {}.",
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
        if !running {
            return "The Realm is stopped, as it was before.".into();
        }
        if let Ok(Some(pid)) = self.host() {
            return format!(
                "The Native Host (PID {pid}) still runs, but it can have the signal to stop already. \
                 Look at `lyracore status`. When the Realm has stopped, run `lyracore start`."
            );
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
        if let ClientBind::Lan(ip) = ClientBind::from_recorded(client_host) {
            command = command.arg("--lan").arg(ip.to_string());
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
        if read_journal(self.project)?.is_some() {
            println!(
                "The last update of this folder did not finish. `lyracore update` finishes it, or puts \
                 the data from before it back."
            );
            return Ok(());
        }
        let from = ProjectRecord::read(&self.project.root)?;
        let to = &self.release.manifest.version;
        match from.fit(self.release) {
            Fit::Updates => {}
            Fit::Runs => {
                println!("This folder already runs LyraCore {to}, the Release that is installed.");
                return Ok(());
            }
            fit => return Err(refusal(&from, to, fit)),
        }
        self.backup.require_spare_copy()?;
        if !self.backup.has_data()? {
            println!("This Realm never started. `lyracore update` only records LyraCore {to}.");
            return Ok(());
        }
        let host = self.host()?;
        self.require_possible(host)?;
        let mut steps = Vec::new();
        if host.is_some() {
            steps.push("Stop the Realm, which saves every Character.".to_owned());
        }
        steps.push(format!(
            "Copy the Realm's data and keys ({}) to {}. This disk has {} free.",
            amount(self.backup.size()?),
            self.backup.copy().display(),
            amount(self.tools.machine.free_bytes(&self.project.state_dir)?)
        ));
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
                service.map_or(Ok(()), |service| Err(service.refusal()))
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

    /// Returns whether the copy can share its blocks with the data.
    fn require_space(&self) -> Result<bool> {
        let state_dir = &self.project.state_dir;
        let clone = self.tools.machine.clones_files(state_dir);
        let copy = if clone { 0 } else { self.backup.size()? };
        let needed = copy + WORKING_SPACE;
        let free = self.tools.machine.free_bytes(state_dir)?;
        if free >= needed {
            return Ok(clone);
        }
        let failed: Vec<_> = self
            .backup
            .failed()?
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        let hint = if failed.is_empty() {
            String::new()
        } else {
            format!(
                " The data that failed updates left is in {}. Delete it if you do not need it.",
                failed.join(" and ")
            )
        };
        Err(Error::Process(format!(
            "the update needs {} of free disk for a copy of the Realm and for the start, but {} has {}. \
             Nothing was changed.{hint}",
            amount(needed),
            state_dir.display(),
            amount(free)
        )))
    }

    fn copy(&self, clone: bool, running: bool, client_host: &str) -> Result<Journal> {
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
            opened: false,
        };
        self.write_journal(&journal)?;
        Ok(journal)
    }

    /// The lock that `lyracore start` holds, also the one of 0.1.0.
    fn lock_start(&self) -> Result<Lock> {
        Lock::acquire(
            &self.project.state_dir.join("start.lock"),
            "another command starts this Realm.",
        )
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
        DevManager::new(ProjectLayout::from_project_folder(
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
            Topology::Single,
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

    fn refusal(&self) -> Error {
        let Self { unit, user } = self;
        let systemctl = if *user {
            "systemctl --user"
        } else {
            "sudo systemctl"
        };
        Error::Usage(format!(
            "the service {unit} runs this Realm, so nothing was changed. Run these commands instead:\n  \
             {systemctl} stop {unit}\n  lyracore update\n  {systemctl} start {unit}\nIf you started the \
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
    use crate::cmd::import::TtyPrompt;
    use crate::http::fake::FakeHttp;
    use crate::proc::fake::{Call, FakeProcessRunner, FakeStack};
    use crate::proc::LoggedChild;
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
        cgroups: HashMap<u32, String>,
    }

    impl FakeMachine {
        fn new() -> Self {
            Self {
                free: 100 * GIB,
                cgroups: HashMap::new(),
            }
        }
    }

    impl Machine for FakeMachine {
        fn free_bytes(&self, _dir: &Path) -> Result<u64> {
            Ok(self.free)
        }

        fn clones_files(&self, _dir: &Path) -> bool {
            false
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
    }

    /// A node that can kill the update when it checks the world.
    struct Node {
        inner: FakeHttp,
        then: Publish,
    }

    impl HttpClient for Node {
        fn post_json(&self, url: &str, bearer: Option<&str>, body: &str) -> Result<String> {
            if self.then == Publish::WorksButTheCheckKills && url.contains("check_world_content") {
                panic!("the update dies here");
            }
            self.inner.post_json(url, bearer, body)
        }

        fn publish_module(&self, url: &str, bearer: &str, wasm: &[u8]) -> Result<()> {
            self.inner.publish_module(url, bearer, wasm)
        }
    }

    struct Publisher {
        inner: FakeProcessRunner,
        data: PathBuf,
        then: Publish,
        lock: RefCell<Option<fs::File>>,
    }

    impl ProcessRunner for Publisher {
        fn run_and_wait(&self, cmd: &CommandSpec) -> Result<String> {
            self.inner.run_and_wait(cmd)
        }

        fn run_capturing_stderr(&self, cmd: &CommandSpec) -> Result<String> {
            self.inner.run_capturing_stderr(cmd)
        }

        fn run_with_secret_stdin(&self, cmd: &CommandSpec, secret: &[u8]) -> Result<String> {
            self.inner.run_with_secret_stdin(cmd, secret)
        }

        fn run_streaming(&self, cmd: &CommandSpec) -> Result<()> {
            if cmd.render().contains(" publish ") {
                fs::write(&self.data, "new data").unwrap();
                if self.then == Publish::FailsAndLocksTheData {
                    *self.lock.borrow_mut() =
                        Some(lock(&self.data.with_file_name("spacetime.pid")));
                }
                match self.then {
                    Publish::Works | Publish::WorksButTheCheckKills => {}
                    Publish::Fails | Publish::FailsAndLocksTheData => {
                        return Err(Error::Process("cannot remove a table".into()))
                    }
                    Publish::KillsTheUpdate => panic!("the update dies here"),
                }
            }
            self.inner.run_streaming(cmd)
        }

        fn spawn_logged(&self, cmd: &CommandSpec, log: &Path) -> Result<LoggedChild> {
            self.inner.spawn_logged(cmd, log)
        }

        fn terminate(&self, pid: u32) -> Result<()> {
            self.inner.terminate(pid)
        }
    }

    fn lock(path: &Path) -> fs::File {
        let file = fs::File::create(path).unwrap();
        rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive).unwrap();
        file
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
                    Topology::Single,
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
            let runner = Publisher {
                inner: self.stack.runner(),
                data: self.data(),
                then,
                lock: RefCell::new(None),
            };
            let http = Node {
                inner: self.http.clone(),
                then,
            };
            run(
                &self.project(version),
                &self.release(version),
                &Tools {
                    runner: &runner,
                    inspector: &self.stack.inspector(),
                    http: &http,
                    prompt: &TtyPrompt::packages_apply(),
                    machine,
                },
                check,
            )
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

        /// The update died after it opened the Realm, and then players used it.
        fn played_after_an_update_that_died(&self, version: &str) {
            fs::write(
                self.state_dir().join("world-import.json"),
                r#"["full-world",[0]]"#,
            )
            .unwrap();
            self.update_that_dies_at(version, Publish::WorksButTheCheckKills);
            fs::write(self.data(), "played data").unwrap();
        }

        fn state_dir(&self) -> PathBuf {
            self.folder.join(".lyracore")
        }

        fn data(&self) -> PathBuf {
            self.state_dir().join("native-data/commitlog")
        }

        fn saved(&self, name: &str) -> String {
            let file = format!("backups/{name}/native-data/commitlog");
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
            "publish.log",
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
            .refusal()
            .to_string()
            .contains("sudo systemctl stop realm.service"));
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
    fn an_update_that_died_can_still_go_back_when_the_next_run_fails() {
        let realm = Realm::running(ClientBind::Loopback);
        realm.update_that_dies("0.1.1");
        realm.update("0.1.1", Publish::Fails).unwrap_err();
        realm.assert_back_at_the_old_release();
        assert_eq!(realm.old_starts(), ["start"]);
    }

    #[test]
    fn an_update_that_died_goes_back_when_an_older_release_finds_it() {
        let realm = Realm::running(ClientBind::Loopback);
        realm.update_that_dies("0.1.2");
        let error = realm.update("0.1.1", Publish::Works).unwrap_err();
        assert!(error.to_string().contains("cannot finish it"), "{error}");
        realm.assert_back_at_the_old_release();
    }

    #[test]
    fn a_restore_that_died_goes_on_going_back() {
        let realm = Realm::running(ClientBind::Loopback);
        realm.update_that_dies("0.1.1");
        fs::rename(
            realm.state_dir().join("native-data"),
            realm.state_dir().join("backups/update/failed/native-data"),
        )
        .unwrap();

        let error = realm.update("0.1.1", Publish::Works).unwrap_err();

        assert!(error.to_string().contains("it was interrupted"), "{error}");
        realm.assert_back_at_the_old_release();
        assert_eq!(realm.saved("failed"), "new data");
        assert_eq!(realm.old_starts(), ["start"]);
    }

    #[test]
    fn an_update_that_died_after_the_folder_changed_only_cleans_up() {
        for backup_was_kept in [false, true] {
            let realm = Realm::stopped();
            realm.update_that_dies("0.1.1");
            let project = realm.project("0.1.1");
            let record = ProjectRecord::of(&realm.release("0.1.1"), project.http_port);
            fs::write(
                realm.folder.join(ProjectLayout::PROJECT_FILE),
                serde_json::to_string(&record).unwrap(),
            )
            .unwrap();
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
        realm.played_after_an_update_that_died("0.1.1");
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
        let realm = Realm::stopped();
        realm.played_after_an_update_that_died("0.1.1");

        let error = realm
            .update("0.1.1", Publish::Fails)
            .unwrap_err()
            .to_string();

        assert!(error.contains("its data stays as it is"), "{error}");
        assert!(error.contains("backups/update"), "{error}");
        assert!(require_finished(&realm.project("0.1.1")).is_err());
        assert_eq!(fs::read_to_string(realm.data()).unwrap(), "new data");
        assert_eq!(realm.saved("update"), "old data");

        realm.update("0.1.1", Publish::Works).unwrap();
        realm.assert_updated("0.1.1");
        assert_eq!(realm.state().spacetime, None);
    }

    #[test]
    fn an_older_release_does_not_touch_a_realm_that_was_open() {
        let realm = Realm::running(ClientBind::Loopback);
        realm.played_after_an_update_that_died("0.1.2");
        let error = realm.update("0.1.1", Publish::Works).unwrap_err();
        assert!(error.to_string().contains("Install LyraCore 0.1.2"));
        assert_eq!(fs::read_to_string(realm.data()).unwrap(), "played data");
        assert_eq!(realm.saved("update"), "old data");
    }

    #[test]
    fn a_check_that_fails_in_one_run_puts_the_data_back() {
        let realm = Realm {
            http: FakeHttp::refusing("check_world_content", "a map is missing"),
            ..Realm::stopped()
        };
        fs::write(
            realm.state_dir().join("world-import.json"),
            r#"["full-world",[0]]"#,
        )
        .unwrap();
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
        assert!(error.contains("not back yet"), "{error}");
        assert_eq!(realm.saved("update"), "old data");
        assert_eq!(fs::read_to_string(realm.data()).unwrap(), "new data");
        assert!(require_finished(&realm.project("0.1.1")).is_err());
    }

    #[test]
    fn a_second_update_in_the_same_folder_is_refused() {
        let realm = Realm::running(ClientBind::Loopback);
        let first = lock(&realm.state_dir().join("update.lock"));
        let error = realm.update("0.1.1", Publish::Works).unwrap_err();
        assert!(error.to_string().contains("another `lyracore update`"));
        assert!(realm.stack.terminated().is_empty());
        drop(first);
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
            opened: false,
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
            assert!(error.contains("migration guide"), "{error}");
        }
        assert_eq!(realm.spawns(), 1);
    }
}
