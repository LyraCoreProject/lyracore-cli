//! See docs/commands.md for local Realm startup and process ownership.

pub(crate) mod native;
mod watch;

use crate::cmd::{account, import, preflight};
use crate::error::EXIT_REFUSED;
use crate::harness::{self, Harness};
use crate::http::HttpClient;
use crate::proc::{start_signature, CommandSpec, LoggedChild, ProcessInspector, ProcessRunner};
use crate::project::{ClientBind, Component, ProjectLayout};
use crate::rules;
use crate::state::{ProcessRecord, RecordedProcess, RuntimeState};
use crate::token::Credential;
use crate::{Error, Result};
use std::process::ExitStatus;
use std::thread::sleep;
use std::time::{Duration, Instant};

/// How long a start waits for the Host: from its process to its open database, and after the publish
/// to the game ports. Between them a Source Checkout builds the Module, which can take longer.
const NATIVE_STARTUP_TIMEOUT: Duration = Duration::from_secs(300);
const PROGRESS_INTERVAL: Duration = Duration::from_secs(10);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

/// How long `dev down` waits for a signalled process to exit and release its port. SpacetimeDB
/// answers its listener during graceful shutdown; returning before the port closes hands the race
/// to a scripted `dev down && dev up` (core #542).
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, PartialEq, Eq)]
pub enum ComponentStatus {
    /// Nothing recorded and nothing answering.
    Stopped,
    /// Our process is alive but does not hold its port yet.
    Starting,
    /// Our process is alive and holds its port.
    Healthy,
    /// Recorded, but wrong — with the reason.
    Unhealthy(String),
    /// Answering, but not started by us. Used, never owned, never stopped.
    External,
}

/// What `down` may do with a recorded process. Pure so every branch — including the refusal —
/// is unit-testable without a real process table.
#[derive(Debug, PartialEq, Eq)]
pub enum StopAction {
    NothingRecorded,
    Stop(u32),
    /// The PID is gone; just drop the record.
    AlreadyGone(u32),
    /// The PID exists but is not provably ours. Never signal it.
    Refuse {
        pid: u32,
        expected: String,
        found: String,
    },
}

/// Decide what `down` should do, given the record and who actually owns that PID now.
pub fn stop_action(recorded: Option<(&ProcessRecord, RecordedProcess)>) -> StopAction {
    match recorded {
        None => StopAction::NothingRecorded,
        Some((record, RecordedProcess::Gone)) => StopAction::AlreadyGone(record.pid),
        Some((record, RecordedProcess::Ours)) => StopAction::Stop(record.pid),
        Some((record, RecordedProcess::Foreign(found))) => StopAction::Refuse {
            pid: record.pid,
            expected: record.identity.clone(),
            found,
        },
    }
}

/// Tells systemd that a service of `Type=notify` is ready. Does nothing outside one.
fn notify_ready() -> Result<()> {
    std::env::var_os("NOTIFY_SOCKET").map_or(Ok(()), |socket| notify(&socket))
}

fn notify(socket: &std::ffi::OsStr) -> Result<()> {
    #[cfg(target_os = "linux")]
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::{ffi::OsStrExt, net};
    let address = match socket.as_bytes().strip_prefix(b"@") {
        #[cfg(target_os = "linux")]
        Some(name) => net::SocketAddr::from_abstract_name(name)?,
        _ => net::SocketAddr::from_pathname(socket)?,
    };
    net::UnixDatagram::unbound()?.send_to_addr(b"READY=1", &address)?;
    Ok(())
}

enum NativeStart {
    Started(LoggedChild),
    AlreadyRan,
    /// Another command stopped the new Host before the Realm was ready, and the Host saved.
    Stopped,
}

/// Tells the operator now and then what a wait is for.
struct Progress {
    since: Instant,
    told: Duration,
}

impl Progress {
    fn new(since: Instant) -> Self {
        Self {
            since,
            told: Duration::ZERO,
        }
    }

    fn tell(&mut self, what: &str) {
        let waited = self.since.elapsed();
        if waited >= self.told + PROGRESS_INTERVAL {
            println!("{what}, {} s so far", waited.as_secs());
            self.told = waited;
        }
    }
}

struct RealmStartLock(std::fs::File);

impl RealmStartLock {
    fn acquire(state_dir: &std::path::Path) -> Result<Self> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(state_dir.join("start.lock"))?;
        rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
            .map_err(|error| Error::Process(format!("could not lock Realm startup: {error}")))?;
        Ok(Self(file))
    }
}

impl Drop for RealmStartLock {
    fn drop(&mut self) {
        // A fork can retain the same open file description until exec closes its copy.
        let _ = rustix::fs::flock(&self.0, rustix::fs::FlockOperation::Unlock);
    }
}

pub struct DevManager {
    project: ProjectLayout,
    state: RuntimeState,
    /// How the client-facing listeners are (or are about to be) bound. Read from state, so
    /// `status`/`logs`/`smoke`/`down` all describe the stack that is actually running rather than
    /// assuming loopback; replaced by `up`'s argument once that is checked.
    bind: ClientBind,
    native_timeout: Duration,
    shutdown_timeout: Duration,
    // A startup check can reap the supervisor before cleanup runs.
    startup_status: Option<ExitStatus>,
    /// Whether `lyracore update` runs this, in a folder that is between two Releases.
    updating: bool,
}

impl DevManager {
    pub fn new(project: ProjectLayout) -> Result<Self> {
        let state = RuntimeState::load(&project.state_file())?;
        Ok(Self::with_state(project, state))
    }

    pub(crate) fn for_update(project: ProjectLayout) -> Result<Self> {
        let mut dev = Self::new(project)?;
        dev.updating = true;
        Ok(dev)
    }

    /// For `dev down --forget`, which exists to recover from bad state: a state file that cannot
    /// be read is treated as empty, and `down` rewrites it.
    pub fn new_forgetting(project: ProjectLayout) -> Self {
        let path = project.state_file();
        let state = RuntimeState::load(&path).unwrap_or_else(|error| {
            println!(
                "· {error}; forgetting it. Any process it recorded keeps running and is not stopped."
            );
            RuntimeState::default()
        });
        Self::with_state(project, state)
    }

    fn with_state(project: ProjectLayout, state: RuntimeState) -> Self {
        let bind = state.bind();
        Self {
            project,
            state,
            bind,
            native_timeout: NATIVE_STARTUP_TIMEOUT,
            shutdown_timeout: SHUTDOWN_TIMEOUT,
            startup_status: None,
            updating: false,
        }
    }

    fn recorded(
        &self,
        component: Component,
        inspector: &dyn ProcessInspector,
    ) -> Result<Option<(&ProcessRecord, RecordedProcess)>> {
        self.state
            .record(component)
            .map(|record| Ok((record, record.find(inspector)?)))
            .transpose()
    }

    fn status_for(
        &self,
        component: Component,
        inspector: &dyn ProcessInspector,
    ) -> Result<ComponentStatus> {
        let recorded = self.recorded(
            if self.state.native_runtime {
                Component::Spacetime
            } else {
                component
            },
            inspector,
        )?;
        let host = component.health_host(&self.bind);
        let port = component.health_port(&self.project);
        let serving = match &recorded {
            Some((record, RecordedProcess::Ours)) => inspector.listens(record.pid, &host, port),
            _ => inspector.serving(&host, port),
        };
        Ok(classify(&self.project, recorded, serving))
    }

    // ---- up ----

    /// Starts the Realm and stays until its Host ends. Fails unless the Host saved every Character.
    pub fn run_in_foreground(
        &mut self,
        runner: &dyn ProcessRunner,
        inspector: &dyn ProcessInspector,
        http: &dyn HttpClient,
        bind: ClientBind,
    ) -> Result<()> {
        let start = self.start_native(runner, inspector, http, bind);
        match Self::foreground_result(start, self.startup_status)? {
            NativeStart::Started(host) => {
                notify_ready()?;
                self.wait_for_end(host)
            }
            NativeStart::AlreadyRan => Err(Error::Process(format!(
                "the Realm already runs, so this command cannot watch its Host. Run `{}` first",
                self.project.stop_command()
            ))),
            // systemd starts a service again if it ends before it is ready, even with exit code 0.
            NativeStart::Stopped => notify_ready(),
        }
    }

    fn foreground_result<T>(result: Result<T>, status: Option<ExitStatus>) -> Result<T> {
        if status.and_then(|status| status.code()) == Some(EXIT_REFUSED) {
            let reason = result.err().map_or_else(
                || "The Native Host refused to restart. Run `lyracore logs`.".into(),
                |error| error.to_string(),
            );
            return Err(Error::HostRefused(reason));
        }
        result
    }

    fn wait_for_end(&self, host: LoggedChild) -> Result<()> {
        let ended = host.wait()?;
        let saved = self
            .previous_native_stop()
            .map_err(|error| Error::Process(format!("{error}. It ended with {ended}")));
        Self::foreground_result(saved, Some(ended))?;
        println!("The Realm stopped cleanly.");
        Ok(())
    }

    fn start_native(
        &mut self,
        runner: &dyn ProcessRunner,
        inspector: &dyn ProcessInspector,
        http: &dyn HttpClient,
        bind: ClientBind,
    ) -> Result<NativeStart> {
        self.startup_status = None;
        self.project.ensure_dirs()?;
        // A second start must not rotate the log while the first is launching its Host.
        let _lock = RealmStartLock::acquire(&self.project.state_dir)?;
        // An update can have run since this command looked at the folder.
        if let Some(release) = self.project.release().filter(|_| !self.updating) {
            crate::cmd::update::project::require_finished(&self.project)?;
            crate::cmd::init::require_made_by(&self.project, release)?;
        }
        let mut spawned = None;
        let result = self.up_native_tracking_spawn(
            runner,
            inspector,
            http,
            bind,
            native::NativeMode::Normal,
            &mut spawned,
        );
        let Err(error) = result else {
            return Ok(spawned.map_or(NativeStart::AlreadyRan, NativeStart::Started));
        };
        let Some(child) = spawned else {
            return Err(error);
        };
        // Read this before the cleanup below sends a signal of its own.
        let stopped = self.stop_was_logged();
        if stopped {
            eprintln!("The Realm was stopped before it was ready.");
        } else {
            eprintln!("Startup failed. Stopping the Native Host launched by this start.");
        }
        if self.startup_status.is_none() {
            self.startup_status = child.stop(self.shutdown_timeout).map_err(|cleanup| {
                Error::Process(format!("{error}\nNative Host cleanup: {cleanup}"))
            })?;
        }
        self.state.spacetime = None;
        if let Err(cleanup) = self.state.save(&self.project.state_file()) {
            return Err(Error::Process(format!("{error}\nThe Native Host exited, but its process record could not be cleared: {cleanup}")));
        }
        if let Err(cleanup) = self.check_native_save() {
            return Err(Error::Process(format!(
                "{error}\nNative Host cleanup: {cleanup}"
            )));
        }
        if stopped {
            Ok(NativeStart::Stopped)
        } else {
            Err(error)
        }
    }

    pub fn up(
        &mut self,
        runner: &dyn ProcessRunner,
        inspector: &dyn ProcessInspector,
        http: &dyn HttpClient,
        bind: ClientBind,
    ) -> Result<()> {
        match self.start_native(runner, inspector, http, bind)? {
            NativeStart::Started(_) | NativeStart::AlreadyRan => Ok(()),
            NativeStart::Stopped => Err(Error::Process(
                "the Realm does not run, because another command stopped it".into(),
            )),
        }
    }

    fn require_local_address(&self, inspector: &dyn ProcessInspector) -> Result<()> {
        match self.bind.option() {
            Some((option, ip)) if !inspector.has_address(ip) => Err(Error::Process(format!(
                "{option}: {ip} is not an address of this machine now. Compare it with `ip addr` \
                 (Linux) or `ifconfig` (macOS). If it is a VPN address, connect the VPN first."
            ))),
            _ => Ok(()),
        }
    }

    /// The offline checks, then the publish. A Release passed the checks when it was built.
    fn publish(&self, runner: &dyn ProcessRunner, http: &dyn HttpClient) -> Result<()> {
        if self.project.release().is_none() {
            println!("· preflight (offline: build, schema, visibility filters)...");
            preflight::run(&self.project, runner)?;
        }
        let digest = rules::prepare(&self.project, runner)?;
        println!("· publishing {}...", ProjectLayout::DATABASE);
        let server = self.project.stdb_uri();
        rules::publish(
            &self.project,
            http,
            &server,
            ProjectLayout::DATABASE,
            &digest,
        )
    }

    /// Claim the Operator as the identity that makes every later call. A claim is final.
    fn claim_operator(&self, http: &dyn HttpClient, credential: &Credential) -> Result<()> {
        let database = ProjectLayout::DATABASE;
        println!("· claiming the operator identity on {database}...");
        http.post_json(
            &reducer_url(&self.project, database, "claim_operator"),
            Some(credential.token()),
            "[]",
        )
        .map(|_| ())
        .map_err(|error| operator_call_failure(&self.project, database, error))
    }

    /// The Operator owns the name, type and time zone. A start changes only the address.
    fn provision_realm(&self, http: &dyn HttpClient, credential: &Credential) -> Result<()> {
        let shard = ProjectLayout::DATABASE;
        let call = |reducer: &str, args: &[serde_json::Value]| {
            call_as_operator(&self.project, http, credential, shard, reducer, args)
        };
        let address = serde_json::json!(ProjectLayout::realm_address(&self.bind));
        let result = match call("set_realm_address", std::slice::from_ref(&address)) {
            Err(error) if error.to_string().contains("no game_realm row") => call(
                "provision_realm",
                &[
                    serde_json::json!(1),
                    serde_json::json!("LyraCore"),
                    address,
                    serde_json::json!(0),
                    serde_json::json!(1),
                ],
            ),
            result => result,
        };
        result.map_err(|error| operator_call_failure(&self.project, shard, error))?;
        Ok(())
    }

    pub fn check(&self, http: &dyn HttpClient) -> Result<()> {
        import::run_check(&self.project, http, &[])
    }

    fn spawn_recorded(
        &mut self,
        component: Component,
        cmd: &CommandSpec,
        runner: &dyn ProcessRunner,
        inspector: &dyn ProcessInspector,
    ) -> Result<(ProcessRecord, LoggedChild)> {
        let child = runner.spawn_logged(cmd, &self.project.log_file(component))?;
        let pid = child.id();
        match inspector.identity(pid) {
            Ok(Some(identity)) => Ok((ProcessRecord { pid, identity }, child)),
            result => {
                let error = result
                    .err()
                    .unwrap_or_else(|| self.startup_exit(component, pid));
                self.startup_status = child.stop(self.shutdown_timeout).map_err(|cleanup| {
                    Error::Process(format!("{error}\nChild cleanup: {cleanup}"))
                })?;
                Err(error)
            }
        }
    }

    /// The Host writes this and ends, if a database still has a WASM Module.
    const RULES_OF_0_1: &str =
        "this Realm still has the rules of LyraCore 0.1 and must be converted first";

    fn startup_exit(&self, component: Component, pid: u32) -> Error {
        let path = self.project.log_file(component);
        let mut message = format!(
            "{} exited during startup (PID {pid}). See {}",
            component.as_str(),
            path.display()
        );
        if self.project.release().is_some() {
            message.push_str(". Run `lyracore logs` for Host tracing.");
        }
        let mut log = Vec::new();
        if crate::cmd::logs::show(&path, false, &mut log).is_ok() {
            let text = String::from_utf8_lossy(&log);
            let lines = text.lines().rev().take(10).collect::<Vec<_>>();
            for line in lines.iter().rev() {
                message.push('\n');
                message.push_str(line);
            }
            if lines.iter().any(|line| line.contains(Self::RULES_OF_0_1)) {
                message.push_str(
                    "\nKeep using the matching 0.1 Release or checkout here. `lyracore update` converts \
                     the project folder of a Release. For a new Realm, take another folder.",
                );
            }
        }
        Error::Process(message)
    }

    /// The version-manager shim can change the command name at startup without changing the PID.
    fn still_running(
        &mut self,
        component: Component,
        inspector: &dyn ProcessInspector,
    ) -> Result<()> {
        let Some(record) = self.state.record(component) else {
            return Ok(());
        };
        let live = inspector.identity(record.pid)?;
        // Reap last. A child can exit while we read its identity, and ps can still show it.
        self.startup_status = inspector.reap_exited(record.pid);
        let alive = self.startup_status.is_none()
            && live.is_some_and(|live| start_signature(&live) == start_signature(&record.identity));
        if alive {
            Ok(())
        } else {
            Err(self.startup_exit(component, record.pid))
        }
    }

    fn wait_for_port(
        &mut self,
        component: Component,
        inspector: &dyn ProcessInspector,
    ) -> Result<()> {
        let timeout = if self.state.native_runtime {
            self.native_timeout
        } else {
            STARTUP_TIMEOUT
        };
        let started = Instant::now();
        let mut progress = Progress::new(started);
        let host = component.health_host(&self.bind);
        while started.elapsed() < timeout {
            self.still_running(component, inspector)?;
            let port = component.health_port(&self.project);
            // Only the component's own listener counts, because the caller sends it the token next.
            if self
                .state
                .record(component)
                .is_some_and(|record| inspector.listens(record.pid, &host, port))
            {
                // The process may have `exec`'d since we captured its identity right after
                // spawning it (see `still_running`) — SpacetimeDB's
                // version-manager shim keeps the PID and start time but replaces `comm`. Refresh
                // the persisted identity to the settled one now, so a later `dev down`/`dev
                // status` — which reads `comm` long after the exec has happened — compares
                // against the process that is actually running rather than a shim that no longer
                // exists (#431).
                if let Some(record) = self.state.record(component) {
                    if let Some(settled) = inspector.identity(record.pid)? {
                        if settled != record.identity {
                            let pid = record.pid;
                            self.state.set(
                                component,
                                Some(ProcessRecord {
                                    pid,
                                    identity: settled,
                                }),
                            );
                        }
                    }
                }
                return Ok(());
            }
            progress.tell("the Realm is starting");
            sleep(Duration::from_millis(200));
        }
        Err(Error::Process(format!(
            "{} did not answer on {}:{} within {}s; see {}",
            component.as_str(),
            host,
            component.health_port(&self.project),
            timeout.as_secs(),
            self.project.log_file(component).display()
        )))
    }

    // ---- status ----

    pub fn status(
        &self,
        runner: &dyn ProcessRunner,
        inspector: &dyn ProcessInspector,
    ) -> Result<()> {
        let recorded = self.state.spacetime.is_some() || self.state.gateway.is_some();
        if recorded && !self.state.native_runtime {
            println!(
                "A runtime of an older checkout is recorded here. Stop it with `{}`.",
                self.project.stop_command()
            );
            return Ok(());
        }
        self.print_native_status(runner, inspector)
    }

    /// `describe` reads the published schema: it proves that the database exists on this Host, and it
    /// reads no rows, so row-level visibility cannot confuse it.
    fn database_health(
        &self,
        runner: &dyn ProcessRunner,
        spacetime: &ComponentStatus,
        database: &str,
    ) -> String {
        if matches!(
            spacetime,
            ComponentStatus::Stopped | ComponentStatus::Unhealthy(_)
        ) {
            return "not checked — SpacetimeDB is not serving".to_string();
        }
        // The probe carries the Operator's token, so it goes to the Host of this project only.
        if *spacetime != ComponentStatus::Healthy {
            return "not checked — the recorded Native Host is not serving".to_string();
        }
        if let Err(error) = crate::token::require_publisher(&self.project) {
            return format!("not checked — {error}");
        }
        if let Err(error) = runner.run_and_wait(&describe_in(&self.project, database)) {
            if error.to_string().contains("403 Forbidden") {
                return format!(
                    "not checked — the Host refused the token in {}, which is not its Operator's",
                    self.project.native_cli_config().display()
                );
            }
            return format!(
                "UNREACHABLE on {} — run `{}` to publish it",
                self.project.stdb_uri(),
                self.project.start_command()
            );
        }
        "published".to_string()
    }

    // ---- smoke ----

    /// Check imported content, then run login and world entry through the pinned Headless Client.
    /// Request the Account password only after the local processes, content and client build pass.
    pub fn smoke(
        &self,
        runner: &dyn ProcessRunner,
        inspector: &dyn ProcessInspector,
        http: &dyn HttpClient,
        account_name: &str,
        character: &str,
        password: impl FnOnce() -> Result<zeroize::Zeroizing<Vec<u8>>>,
    ) -> Result<()> {
        for component in Component::ALL {
            match self.status_for(component, inspector)? {
                ComponentStatus::Healthy | ComponentStatus::External => {}
                other => {
                    return Err(Error::Process(format!(
                        "{} is {} — `lyracore dev smoke` needs a running stack; run \
                         `lyracore dev up` first",
                        component.as_str(),
                        match other {
                            ComponentStatus::Stopped => "stopped".to_string(),
                            ComponentStatus::Starting => "still starting".to_string(),
                            ComponentStatus::Unhealthy(why) => format!("unhealthy ({why})"),
                            _ => unreachable!("healthy and external are handled above"),
                        }
                    )))
                }
            }
        }

        self.check(http)?;

        // Resolved AFTER the stack check, so a `dev smoke` against a stopped stack does not clone
        // a harness release to tell you to run `dev up`.
        let harness = harness::resolve(
            &self.project,
            runner,
            harness::override_from_env().as_deref(),
            &harness::remote_from_env(),
        )?;
        println!("· building the wire client from the pinned harness...");
        runner.run_and_wait(&client_build_command(&harness))?;

        println!("· running the pinned Headless Client's login smoke...");
        let password = password()?;
        account::validate(&password)?;
        let output = runner
            .run_with_secret_stdin(
                &smoke_command(&harness, &self.bind, account_name, character),
                &password,
            )
            .map_err(|error| {
                Error::Process(format!(
                    "{error}\n  Check the Account credentials and imported start content. \
             Provision the Account with `lyracore account create {account_name}`."
                ))
            })?;
        print!("{output}");
        println!("✓ smoke passed.");
        Ok(())
    }

    // ---- logs ----

    pub fn logs(&self, all: bool) -> Result<()> {
        let path = self.project.log_file(Component::Spacetime);
        println!("=== Native Host — {} ===", path.display());
        match super::logs::show(&path, all, &mut std::io::stdout().lock()) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => println!(
                "(no log yet — `{}` has not started the Host)",
                self.project.start_command()
            ),
            result => result?,
        }
        if self.project.release().is_some() {
            let directory = self.project.logs_dir.join(native::RELEASE_LOG_SUBDIR);
            let files = super::logs::rolling_files(&directory)?;
            let from = if all {
                0
            } else {
                files.len().saturating_sub(1)
            };
            for path in &files[from..] {
                println!("=== Native Host — {} ===", path.display());
                match super::logs::show(path, all, &mut std::io::stdout().lock()) {
                    // The oldest file may have expired between listing and opening it.
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    result => result?,
                }
            }
        }
        Ok(())
    }

    // ---- down ----

    fn check_native_save(&self) -> Result<()> {
        // The Native Host has this file while it runs, and removes it once every
        // Character is saved. One from before the file leaves none.
        if self.project.state_dir.join("native-data/unsaved").exists() {
            return Err(Error::Process(format!(
                "the Realm stopped, but the Native Host did not confirm that it saved \
                 every Character. At the next start a Character can be back at its last \
                 save, up to a minute and a half earlier: its position, health and \
                 power. Items, money and quests are kept. The reason can be in {}",
                self.project.log_file(Component::Spacetime).display()
            )));
        }
        Ok(())
    }

    pub fn down(
        &mut self,
        runner: &dyn ProcessRunner,
        inspector: &dyn ProcessInspector,
        forget: bool,
    ) -> Result<()> {
        // Gateway first: it holds connections to the database.
        let mut failure = None;
        let mut native_already_stopped = false;
        for component in [Component::Gateway, Component::Spacetime] {
            let action = stop_action(self.recorded(component, inspector)?);
            if component == Component::Spacetime
                && (self.state.native_runtime || self.project.release().is_some())
                && matches!(
                    action,
                    StopAction::NothingRecorded | StopAction::AlreadyGone(_)
                )
            {
                self.state.set(component, None);
                match self.previous_native_stop() {
                    Ok(()) => native_already_stopped = true,
                    Err(error) => {
                        failure.get_or_insert(error);
                    }
                }
                continue;
            }
            match action {
                StopAction::NothingRecorded => {}
                StopAction::AlreadyGone(pid) => {
                    println!(
                        "· {} PID {pid} is already gone — clearing it.",
                        component.as_str()
                    );
                    self.state.set(component, None);
                }
                StopAction::Stop(pid) => {
                    println!("· stopping {} (PID {pid})...", component.as_str());
                    runner.terminate(pid)?;
                    // Wait for the process to actually exit AND release its port. `terminate` only
                    // delivers SIGTERM; SpacetimeDB keeps its listener answering while it shuts
                    // down, so a scripted `dev down && dev up` used to probe :3000 mid-shutdown,
                    // classify the dying node External, "reuse" it — and publish against a corpse
                    // (core #542). "Stopped" must mean gone, not signalled.
                    let host = component.health_host(&self.bind);
                    let deadline = Instant::now() + self.shutdown_timeout;
                    let running = || -> Result<bool> {
                        Ok(inspector.reap_exited(pid).is_none()
                            && self
                                .recorded(component, inspector)?
                                .is_some_and(|(_, process)| process == RecordedProcess::Ours))
                    };
                    while (running()?
                        || inspector.serving(&host, component.health_port(&self.project)))
                        && Instant::now() < deadline
                    {
                        sleep(Duration::from_millis(100));
                    }
                    if running()? {
                        failure.get_or_insert(Error::Process(format!(
                            "{} (PID {pid}) still runs {} s after the signal to stop. Run `{}` \
                             again to wait for it.",
                            component.as_str(),
                            self.shutdown_timeout.as_secs(),
                            self.project.stop_command()
                        )));
                        continue;
                    }
                    self.state.set(component, None);
                    if self.state.native_runtime {
                        if let Err(error) = self.check_native_save() {
                            failure.get_or_insert(error);
                        }
                    }
                }
                StopAction::Refuse {
                    pid,
                    expected,
                    found,
                } => {
                    if forget {
                        println!(
                            "· forgetting {} PID {pid} (now {found}) without signalling it.",
                            component.as_str()
                        );
                        self.state.set(component, None);
                    } else {
                        failure.get_or_insert(Error::ForeignProcess {
                            component: component.as_str(),
                            pid,
                            explanation: foreign_process(&self.project, pid, &expected, &found),
                        });
                    }
                }
            }
        }

        if self.state.record(Component::Gateway).is_none() {
            // The bind belonged to that process. Leaving it recorded would make the next
            // `dev up` refuse a mode change that nothing is holding any more.
            self.state.client_host = String::new();
            self.bind = ClientBind::Loopback;
        }
        self.state.save(&self.project.state_file())?;
        match failure {
            Some(error) => Err(error),
            None => {
                if native_already_stopped {
                    println!("The Realm already stopped cleanly.");
                } else {
                    println!("✓ the Realm stopped.");
                }
                Ok(())
            }
        }
    }
}

/// An operator-gated reducer over the node's HTTP API, which is the only way to call one as an
/// identity the `spacetime` CLI does not hold — and the way `dev up` calls `claim_operator`,
/// because a claim made by one identity and a write made by another is the lock-out this path
/// exists to avoid. `lyracore character gm` reaches `set_gm_level` the same way.
pub(crate) fn reducer_url(project: &ProjectLayout, database: &str, reducer: &str) -> String {
    format!(
        "{}/v1/database/{database}/call/{reducer}",
        project.stdb_uri()
    )
}

/// The rows of one SQL query, also from private tables.
pub(crate) fn query_as_operator<T: serde::de::DeserializeOwned>(
    project: &ProjectLayout,
    http: &dyn HttpClient,
    credential: &Credential,
    shard: &str,
    sql: &str,
) -> Result<Vec<T>> {
    #[derive(serde::Deserialize)]
    struct Reply<T> {
        rows: Vec<T>,
    }

    let url = format!("{}/v1/database/{shard}/sql", project.stdb_uri());
    let body = http.post_json(&url, Some(credential.token()), sql)?;
    let [reply]: [Reply<T>; 1] = serde_json::from_str(&body)?;
    Ok(reply.rows)
}

pub(crate) fn call_as_operator(
    project: &ProjectLayout,
    http: &dyn HttpClient,
    credential: &Credential,
    shard: &str,
    reducer: &str,
    args: &[serde_json::Value],
) -> Result<String> {
    let body = serde_json::to_string(args).map_err(|error| Error::Process(error.to_string()))?;
    http.post_json(
        &reducer_url(project, shard, reducer),
        Some(credential.token()),
        &body,
    )
}

/// What to do about a failed call to an operator-gated reducer, keeping the node's own message.
///
/// The two refusals worth distinguishing are the ones a contributor cannot diagnose from the node's
/// wording alone: an unclaimed operator (nothing has run `dev up` here) and a claim held by another
/// identity (the credential on disk is not the one that claimed it). Anything else keeps its own
/// message and gets pointed at `dev status`, because the usual cause is a node that is not up.
pub(crate) fn operator_call_failure(
    project: &ProjectLayout,
    database: &str,
    error: Error,
) -> Error {
    let message = error.to_string();
    if message.contains("operator not claimed") {
        Error::Process(format!(
            "{error}\n  the operator identity is not claimed on {database} — run `{}` first (it \
             mints and claims one automatically).",
            project.start_command()
        ))
    } else if message.contains("operator only") || message.contains("operator already claimed") {
        Error::Process(format!(
            "{error}\n  {database} already has a different Operator identity. Keep the token file \
             at {}. Restore the original Operator credential from a backup before retrying. \
             A newly issued token does not recover access to an existing Realm.",
            project.token_file().display(),
        ))
    } else {
        Error::Process(format!(
            "{error}\n  — is the stack up? check `{}`",
            project.status_command()
        ))
    }
}

/// The database-health probe: schema only, no rows, no writes. A Native Host answers only its
/// Operator, so the probe asks as the project's own publisher, never as the user's `spacetime login`.
fn describe_in(project: &ProjectLayout, database: &str) -> CommandSpec {
    CommandSpec::new("spacetime")
        .arg("--config-path")
        .arg(project.native_cli_config().to_string_lossy().to_string())
        .arg("describe")
        .arg("--json")
        .arg("-s")
        .arg(project.stdb_uri())
        .arg(database)
}

/// Build the harness's wire client from ITS manifest, never from this checkout's workspace —
/// `--manifest-path` so the cwd cannot decide which `Cargo.toml` wins.
fn client_build_command(harness: &Harness) -> CommandSpec {
    CommandSpec::new("cargo")
        .arg("build")
        .arg("-q")
        .arg("--manifest-path")
        .arg(harness.manifest().to_string_lossy().to_string())
        .arg("--bin")
        .arg(ProjectLayout::HARNESS_CLIENT_BIN)
}

/// The Headless Client takes the Account password through stdin. Suite scripts can restore
/// fixture content, so local smoke uses the client directly with explicit Account credentials.
fn smoke_command(
    harness: &Harness,
    bind: &ClientBind,
    account_name: &str,
    character: &str,
) -> CommandSpec {
    CommandSpec::new(harness.client_bin().to_string_lossy().to_string())
        .arg("smoke")
        .arg("--account")
        .arg(account_name)
        .arg("--character")
        .arg(character)
        .arg("--password-stdin")
        .arg("--host")
        .arg(bind.host())
}

/// What a PID that is not provably ours can be, and the safe way out of each case.
pub(crate) fn foreign_process(
    project: &ProjectLayout,
    pid: u32,
    recorded: &str,
    found: &str,
) -> String {
    let stop = project.stop_command();
    format!(
        "PID {pid} was recorded as `{recorded}` and is now `{found}`. The same process can show \
         another start time in another time zone or language, or after a clock correction. If it \
         is that process, run `kill {pid}`, wait until it ends, then run `{stop}`. If it is \
         another program, run `{stop} --forget`"
    )
}

fn classify(
    project: &ProjectLayout,
    recorded: Option<(&ProcessRecord, RecordedProcess)>,
    port_serving: bool,
) -> ComponentStatus {
    match recorded {
        None if port_serving => ComponentStatus::External,
        None => ComponentStatus::Stopped,
        Some((record, RecordedProcess::Gone)) => ComponentStatus::Unhealthy(format!(
            "recorded PID {} is gone; run `{}` then `{}`",
            record.pid,
            project.stop_command(),
            project.start_command()
        )),
        Some((record, RecordedProcess::Foreign(found))) => ComponentStatus::Unhealthy(
            foreign_process(project, record.pid, &record.identity, &found),
        ),
        Some((_, RecordedProcess::Ours)) if port_serving => ComponentStatus::Healthy,
        Some((_, RecordedProcess::Ours)) => ComponentStatus::Starting,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::fake::FakeHttp;
    use crate::proc::fake::{Call, FakeStack};
    use tempfile::TempDir;

    #[test]
    fn realm_start_unlocks_even_if_a_fork_still_holds_the_descriptor() {
        let realm = TempDir::new().unwrap();
        let other_realm = TempDir::new().unwrap();
        let first = RealmStartLock::acquire(realm.path()).unwrap();
        // A duplicate models the child's inherited descriptor without racing a real fork.
        let inherited = first.0.try_clone().unwrap();
        assert!(RealmStartLock::acquire(realm.path()).is_err());
        let _other = RealmStartLock::acquire(other_realm.path()).unwrap();

        drop(first);

        let _next = RealmStartLock::acquire(realm.path()).unwrap();
        drop(inherited);
    }

    fn record(pid: u32, identity: &str) -> ProcessRecord {
        ProcessRecord {
            pid,
            identity: identity.to_string(),
        }
    }

    const HARNESS_SHA: &str = "30e18083c8df705a484f157bd16a3f12b1aeb5ba";

    /// A checkout the internal preflight passes, so `up` tests exercise `up`.
    pub(super) fn project(tmp: &TempDir) -> ProjectLayout {
        let root = tmp.path();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(
            root.join(ProjectLayout::RUST_TOOLCHAIN),
            format!(
                "[toolchain]\nchannel = \"{}\"\n",
                crate::proc::fake::FAKE_RUST_VERSION
            ),
        )
        .unwrap();
        std::fs::create_dir_all(root.join("module/src")).unwrap();
        std::fs::write(
            root.join("module/Cargo.toml"),
            format!(
                "spacetimedb = {{ version = \"={}\" }}\n",
                crate::proc::fake::FAKE_SPACETIME_VERSION
            ),
        )
        .unwrap();
        std::fs::write(
            root.join("module/src/lib.rs"),
            "#[client_visibility_filter]\nconst RLS: Filter =\n    \
             Filter::Sql(\"SELECT * FROM game_character WHERE owner_identity = :sender\");\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::create_dir_all(root.join("native-host")).unwrap();
        ProjectLayout::native_rules_for_test(root);
        std::fs::write(
            root.join("native-host/rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.97.1\"\n",
        )
        .unwrap();
        ProjectLayout::from_root(root).unwrap()
    }

    // ---- the stop-safety contract ----

    #[test]
    fn an_unrecorded_component_is_never_signalled() {
        assert_eq!(stop_action(None), StopAction::NothingRecorded);
    }

    #[test]
    fn a_matching_identity_is_stopped() {
        let ours = record(42, "Mon Aug 4 10:00 2026 spacetime");
        assert_eq!(
            stop_action(Some((&ours, RecordedProcess::Ours))),
            StopAction::Stop(42)
        );
    }

    #[test]
    fn a_dead_pid_is_cleared_not_signalled() {
        let ours = record(42, "Mon Aug 4 10:00 2026 spacetime");
        assert_eq!(
            stop_action(Some((&ours, RecordedProcess::Gone))),
            StopAction::AlreadyGone(42)
        );
    }

    #[test]
    fn a_reused_pid_is_refused() {
        // The whole reason identity exists: PID 42 is now somebody's editor.
        let ours = record(42, "Mon Aug 4 10:00 2026 spacetime");
        assert_eq!(
            stop_action(Some((
                &ours,
                RecordedProcess::Foreign("Tue Aug 5 09:00 2026 vim".into())
            ))),
            StopAction::Refuse {
                pid: 42,
                expected: "Mon Aug 4 10:00 2026 spacetime".to_string(),
                found: "Tue Aug 5 09:00 2026 vim".to_string(),
            }
        );
    }

    #[test]
    fn down_refuses_a_foreign_pid_and_kills_nothing() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        dev.state.set(Component::Gateway, Some(record(42, "ours")));

        let stack = FakeStack::new().with_process(42, "somebody-elses-vim");

        let error = dev
            .down(&stack.runner(), &stack.inspector(), false)
            .unwrap_err();
        assert!(matches!(error, Error::ForeignProcess { pid: 42, .. }));
        let error = error.to_string();
        for expected in [
            "`ours`",
            "`somebody-elses-vim`",
            "time zone",
            "`kill 42`",
            "--forget",
        ] {
            assert!(error.contains(expected), "{expected}: {error}");
        }
        assert!(
            stack.terminated().is_empty(),
            "a foreign PID must never be signalled"
        );
        // The record survives so the refusal is not silently lost.
        assert!(dev.state.record(Component::Gateway).is_some());
    }

    #[test]
    fn down_forget_clears_a_foreign_pid_without_signalling_it() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        dev.state.set(Component::Gateway, Some(record(42, "ours")));

        let stack = FakeStack::new().with_process(42, "somebody-elses-vim");

        dev.down(&stack.runner(), &stack.inspector(), true).unwrap();
        assert!(stack.terminated().is_empty());
        assert!(dev.state.record(Component::Gateway).is_none());
    }

    #[test]
    fn down_forget_recovers_from_a_truncated_state_file() {
        let tmp = TempDir::new().unwrap();
        let state_file = project(&tmp).state_file();
        std::fs::create_dir_all(state_file.parent().unwrap()).unwrap();
        std::fs::write(&state_file, r#"{"spacetime":"#).unwrap();
        assert!(DevManager::new(project(&tmp)).is_err());

        let mut dev = DevManager::new_forgetting(project(&tmp));
        let stack = FakeStack::new();
        dev.down(&stack.runner(), &stack.inspector(), true).unwrap();

        assert_eq!(
            RuntimeState::load(&state_file).unwrap(),
            RuntimeState::default()
        );
        DevManager::new(project(&tmp)).unwrap();
    }

    #[test]
    fn a_start_that_finds_the_rules_of_0_1_names_the_way_on() {
        let tmp = TempDir::new().unwrap();
        let dev = DevManager::new(project(&tmp)).unwrap();
        let log = dev.project.log_file(Component::Spacetime);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let ended = |text: &str| {
            std::fs::write(&log, text).unwrap();
            dev.startup_exit(Component::Spacetime, 42).to_string()
        };
        let way = "matching 0.1 Release or checkout";
        let old = format!("Error: {}: lyracore", DevManager::RULES_OF_0_1);
        assert!(ended(&old).contains(way));
        assert!(!ended("Error: failed to bind HTTP").contains(way));
    }

    #[test]
    fn native_start_reaps_a_child_that_exits_before_http_and_shows_its_log() {
        use crate::proc::{RealProcessInspector, RealProcessRunner};
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        dev.state.native_runtime = true;
        dev.native_timeout = Duration::from_secs(3);
        dev.project.http_port = 0;
        let component = Component::Spacetime;
        let command = CommandSpec::new("sh")
            .arg("-c")
            .arg("echo 'failed to bind HTTP' >&2; exit 78");
        let pid = RealProcessRunner
            .spawn_logged(&command, &dev.project.log_file(component))
            .unwrap()
            .id();
        // The child can end before this reads it, so a missing identity is as good as any.
        let identity = RealProcessInspector
            .identity(pid)
            .unwrap()
            .unwrap_or_else(|| "ended".into());
        dev.state.spacetime = Some(ProcessRecord { pid, identity });
        let error = dev
            .wait_for_port(component, &RealProcessInspector)
            .unwrap_err()
            .to_string();
        assert!(error.contains("exited during startup"), "{error}");
        assert!(error.contains("failed to bind HTTP"), "{error}");
        assert_eq!(dev.startup_status.unwrap().code(), Some(78));
        assert!(
            RealProcessInspector.reap_exited(pid).is_none(),
            "the wait must have reaped it"
        );
    }

    /// The Host ends right after the first question about it.
    struct EndsMeanwhile(std::cell::Cell<Option<std::process::Child>>);

    impl EndsMeanwhile {
        fn end(&self) {
            use rustix::process::{waitid, Pid, WaitId, WaitIdOptions};
            if let Some(mut host) = self.0.take() {
                host.kill().unwrap();
                // Leaves the child for the CLI to reap.
                let ended = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
                waitid(WaitId::Pid(Pid::from_child(&host)), ended).unwrap();
            }
        }
    }

    impl ProcessInspector for EndsMeanwhile {
        fn identity(&self, pid: u32) -> Result<Option<String>> {
            let found = crate::proc::RealProcessInspector.identity(pid);
            self.end();
            found
        }
        fn reap_exited(&self, pid: u32) -> Option<ExitStatus> {
            let reaped = crate::proc::RealProcessInspector.reap_exited(pid);
            self.end();
            reaped
        }
        fn legacy_identity(&self, _: u32) -> Result<Option<String>> {
            unreachable!()
        }
        fn serving(&self, _: &str, _: u16) -> bool {
            unreachable!()
        }
        fn listens(&self, _: u32, _: &str, _: u16) -> bool {
            unreachable!()
        }
        fn this_user_listens(&self, _: &str, _: u16) -> bool {
            unreachable!()
        }
        fn world_ready(&self, _: &str, _: u16) -> bool {
            unreachable!()
        }
        fn has_address(&self, _: std::net::Ipv4Addr) -> bool {
            unreachable!()
        }
    }

    #[test]
    fn a_host_that_ends_while_the_start_looks_at_it_is_reaped() {
        use crate::proc::RealProcessInspector;
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        let mut sleep = std::process::Command::new("sleep");
        let host = sleep.arg("60").spawn().unwrap();
        let pid = host.id();
        let identity = RealProcessInspector.identity(pid).unwrap().unwrap();
        dev.state.spacetime = Some(ProcessRecord { pid, identity });

        let inspector = EndsMeanwhile(Some(host).into());
        let error = dev.still_running(Component::Spacetime, &inspector);

        assert!(error
            .unwrap_err()
            .to_string()
            .contains("exited during startup"));
        assert!(RealProcessInspector.reap_exited(pid).is_none());
    }

    #[test]
    fn a_start_waits_for_its_own_host_and_not_for_another_listener() {
        use crate::proc::RealProcessInspector;
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        dev.state.native_runtime = true;
        dev.native_timeout = Duration::from_millis(500);
        let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        other.set_nonblocking(true).unwrap();
        dev.project.http_port = other.local_addr().unwrap().port();
        let mut host = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let mut wait_as = |pid: u32| {
            let identity = RealProcessInspector.identity(pid).unwrap().unwrap();
            dev.state.spacetime = Some(ProcessRecord { pid, identity });
            dev.wait_for_port(Component::Spacetime, &RealProcessInspector)
        };
        let error = wait_as(host.id()).unwrap_err().to_string();
        assert!(error.contains("did not answer"), "{error}");
        assert!(
            other.accept().is_err(),
            "the other program got a connection"
        );
        wait_as(std::process::id()).unwrap();
        host.kill().unwrap();
        host.wait().unwrap();
    }

    #[test]
    fn down_stops_our_own_processes_gateway_first() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        dev.state
            .set(Component::Spacetime, Some(record(10, "stdb")));
        dev.state.set(Component::Gateway, Some(record(20, "gw")));

        let stack = FakeStack::new()
            .with_process(10, "stdb")
            .with_process(20, "gw");

        dev.down(&stack.runner(), &stack.inspector(), false)
            .unwrap();
        assert_eq!(stack.terminated(), vec![20, 10]);
        assert!(dev.state.record(Component::Spacetime).is_none());
    }

    #[test]
    fn down_on_a_stopped_stack_succeeds() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        let stack = FakeStack::new();
        assert!(dev.down(&stack.runner(), &stack.inspector(), false).is_ok());
        assert!(stack.terminated().is_empty());
    }

    // ---- --lan ----

    fn lan() -> ClientBind {
        ClientBind::parse_lan("192.168.1.50").unwrap()
    }

    // ---- smoke ----

    /// A checkout with a harness pin, and that pinned release already in the `.lyracore/` cache.
    fn project_with_harness(tmp: &TempDir) -> ProjectLayout {
        let layout = project(tmp);
        std::fs::write(
            layout.wire_harness_pin(),
            format!("v0.1.0-alpha.2 {HARNESS_SHA}\n"),
        )
        .unwrap();
        let cached = layout.harness_cache().join(HARNESS_SHA);
        std::fs::create_dir_all(cached.join(".git")).unwrap();
        std::fs::create_dir_all(cached.join("src")).unwrap();
        std::fs::create_dir_all(cached.join("adapters/lyracore")).unwrap();
        std::fs::write(cached.join("Cargo.toml"), "[package]\n").unwrap();
        std::fs::write(
            cached.join(ProjectLayout::HARNESS_SMOKE_SEAM),
            "#!/bin/sh\n",
        )
        .unwrap();
        layout
    }

    /// A stack whose `git rev-parse` answers the pinned sha, so harness resolution succeeds.
    fn harness_stack() -> FakeStack {
        FakeStack::new().with_stdout("rev-parse HEAD", HARNESS_SHA)
    }

    fn resolved_harness(project: &ProjectLayout, stack: &FakeStack) -> Harness {
        harness::resolve(project, &stack.runner(), None, harness::DEFAULT_REMOTE).unwrap()
    }

    #[test]
    fn smoke_runs_the_pinned_headless_client_with_explicit_credentials() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project_with_harness(&tmp)).unwrap();
        let stack = harness_stack();
        dev.up(
            &stack.runner(),
            &stack.inspector(),
            &FakeHttp::new(),
            ClientBind::Loopback,
        )
        .unwrap();

        dev.smoke(
            &stack.runner(),
            &stack.inspector(),
            &FakeHttp::new(),
            "ALICE",
            "Ginger",
            || Ok(zeroize::Zeroizing::new(b"test-secret".to_vec())),
        )
        .unwrap();

        let smoke: Vec<CommandSpec> = stack
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::SecretStdin { spec, secret } => {
                    assert_eq!(secret, b"test-secret");
                    Some(spec)
                }
                _ => None,
            })
            .collect();
        assert_eq!(smoke.len(), 1, "exactly one harness run: {smoke:?}");
        let rendered = smoke[0].render();
        assert!(
            rendered.contains(&format!("wire-harness/{HARNESS_SHA}")),
            "the seam must come from the pinned cache: {rendered}"
        );
        assert!(
            rendered.contains(ProjectLayout::HARNESS_CLIENT_BIN),
            "{rendered}"
        );
        assert!(
            !rendered.starts_with(&tmp.path().join("adapters").display().to_string()),
            "nothing may be resolved out of the server repo's adapters/: {rendered}"
        );
        assert!(rendered.contains("--host 127.0.0.1"), "{rendered}");
        // The client is built from the HARNESS's manifest, never this workspace's.
        let built = stack
            .rendered()
            .into_iter()
            .find(|r| r.contains("cargo build") && r.contains(ProjectLayout::HARNESS_CLIENT_BIN))
            .expect("the wire client must be built");
        assert!(
            built.contains(&format!("wire-harness/{HARNESS_SHA}")),
            "{built}"
        );
    }

    #[test]
    fn smoke_never_runs_a_suite_that_can_restore_fixture_content() {
        let tmp = TempDir::new().unwrap();
        let project = project_with_harness(&tmp);
        let cached = project.harness_cache().join(HARNESS_SHA);
        std::fs::write(cached.join("adapters/lyracore/run-suite.sh"), "#!/bin/sh\n").unwrap();
        let mut dev = DevManager::new(project).unwrap();
        let stack = harness_stack();
        dev.up(
            &stack.runner(),
            &stack.inspector(),
            &FakeHttp::new(),
            ClientBind::Loopback,
        )
        .unwrap();

        dev.smoke(
            &stack.runner(),
            &stack.inspector(),
            &FakeHttp::new(),
            "ALICE",
            "Ginger",
            || Ok(zeroize::Zeroizing::new(b"test-secret".to_vec())),
        )
        .unwrap();
        let harness = resolved_harness(&dev.project, &stack);
        let rendered = smoke_command(&harness, &dev.bind, "ALICE", "Ginger").render();
        assert!(!rendered.contains("run-suite.sh"), "{rendered}");
        assert!(
            rendered.contains("smoke --account ALICE --character Ginger --password-stdin"),
            "{rendered}"
        );
    }

    #[test]
    fn smoke_in_lan_mode_connects_to_the_lan_address() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project_with_harness(&tmp)).unwrap();
        let stack = harness_stack();
        dev.up(&stack.runner(), &stack.inspector(), &FakeHttp::new(), lan())
            .unwrap();

        dev.smoke(
            &stack.runner(),
            &stack.inspector(),
            &FakeHttp::new(),
            "ALICE",
            "Ginger",
            || Ok(zeroize::Zeroizing::new(b"test-secret".to_vec())),
        )
        .unwrap();
        let harness = resolved_harness(&dev.project, &stack);
        assert!(smoke_command(&harness, &dev.bind, "ALICE", "Ginger")
            .render()
            .contains("--host 192.168.1.50"));
    }

    #[test]
    fn smoke_refuses_a_stack_that_is_not_up_and_says_what_to_run() {
        let tmp = TempDir::new().unwrap();
        let dev = DevManager::new(project_with_harness(&tmp)).unwrap();
        let stack = harness_stack();

        let error = dev
            .smoke(
                &stack.runner(),
                &stack.inspector(),
                &FakeHttp::new(),
                "ALICE",
                "Ginger",
                || Ok(zeroize::Zeroizing::new(b"test-secret".to_vec())),
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("lyracore dev up"),
            "must name the fix: {error}"
        );
        assert!(
            stack.calls().is_empty(),
            "nothing may be run — not even a harness clone — against a stack that is not up"
        );
    }

    #[test]
    fn smoke_on_a_checkout_with_no_harness_pin_fails_cleanly() {
        let tmp = TempDir::new().unwrap();
        // `project()` writes no `.wire-harness-rev`.
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        let stack = FakeStack::new();
        dev.up(
            &stack.runner(),
            &stack.inspector(),
            &FakeHttp::new(),
            ClientBind::Loopback,
        )
        .unwrap();
        let error = dev
            .smoke(
                &stack.runner(),
                &stack.inspector(),
                &FakeHttp::new(),
                "ALICE",
                "Ginger",
                || Ok(zeroize::Zeroizing::new(b"test-secret".to_vec())),
            )
            .unwrap_err();
        assert!(
            error.to_string().contains(ProjectLayout::WIRE_HARNESS_PIN),
            "{error}"
        );
    }

    #[test]
    fn a_failing_smoke_names_the_selected_account() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project_with_harness(&tmp)).unwrap();
        let stack = harness_stack();
        dev.up(
            &stack.runner(),
            &stack.inspector(),
            &FakeHttp::new(),
            ClientBind::Loopback,
        )
        .unwrap();

        let failing = harness_stack()
            .with_process(4001, "x")
            .fail_on("smoke --account", "logon failed");
        // Reuse the running stack's view of the world, but a runner that fails the harness.
        let error = dev
            .smoke(
                &failing.runner(),
                &stack.inspector(),
                &FakeHttp::new(),
                "ALICE",
                "Ginger",
                || Ok(zeroize::Zeroizing::new(b"test-secret".to_vec())),
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("account create ALICE"),
            "the diagnostic must name the selected Account: {error}"
        );
    }

    #[test]
    fn smoke_stops_before_password_or_client_build_when_content_is_missing() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project_with_harness(&tmp)).unwrap();
        let stack = harness_stack();
        dev.up(
            &stack.runner(),
            &stack.inspector(),
            &FakeHttp::new(),
            ClientBind::Loopback,
        )
        .unwrap();
        let started = stack.rendered().len();
        let missing = FakeHttp::refusing(
            "check_world_content",
            "missing imported Hearthstone item 6948",
        );
        let error = dev
            .smoke(
                &stack.runner(),
                &stack.inspector(),
                &missing,
                "ALICE",
                "Ginger",
                || panic!("password must not be requested"),
            )
            .unwrap_err();
        assert!(error.to_string().contains("Hearthstone item 6948"));
        assert!(!stack
            .rendered()
            .iter()
            .skip(started)
            .any(|command| command.contains("cargo build")));
    }

    #[test]
    fn up_creates_the_realm_row_only_when_the_database_has_none() {
        for (refusal, created) in [
            ("no game_realm row on this database", true),
            ("operator only", false),
        ] {
            let tmp = TempDir::new().unwrap();
            let mut dev = DevManager::new(project(&tmp)).unwrap();
            let stack = FakeStack::new();
            let http = FakeHttp::refusing("set_realm_address", refusal);
            let result = dev.up(&stack.runner(), &stack.inspector(), &http, lan());
            assert_eq!(result.is_ok(), created);
            let bodies: Vec<String> = calls_to(&http, "provision_realm")
                .into_iter()
                .map(|call| call.body)
                .collect();
            let expected = [r#"[1,"LyraCore","192.168.1.50:8085",0,1]"#];
            assert_eq!(bodies, &expected[..usize::from(created)]);
        }
    }

    // ---- database health ----

    #[test]
    fn a_release_probes_as_its_own_publisher() {
        let tmp = TempDir::new().unwrap();
        let release = crate::release::tests::release(
            &tmp.path().join("release"),
            &crate::release::tests::manifest(),
        );
        let folder = crate::cmd::init::run(&tmp.path().join("realm"), Some(&release)).unwrap();
        let project = ProjectLayout::from_project_folder(&folder, release).unwrap();
        assert_eq!(
            describe_in(&project, "lyracore").render(),
            format!(
                "spacetime --config-path {} describe --json -s {} lyracore",
                project.native_cli_config().display(),
                project.stdb_uri()
            )
        );
    }

    #[test]
    fn a_native_checkout_probes_as_its_own_publisher() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        assert_eq!(
            describe_in(&project, "lyracore").render(),
            format!(
                "spacetime --config-path {} describe --json -s {} lyracore",
                project.native_cli_config().display(),
                project.stdb_uri()
            )
        );
    }

    #[test]
    fn a_native_project_probes_only_its_own_running_host_with_a_token() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        let dev = DevManager::new(project).unwrap();
        for host in [ComponentStatus::External, ComponentStatus::Starting] {
            let stack = FakeStack::new();
            let line = dev.database_health(&stack.runner(), &host, ProjectLayout::DATABASE);
            assert!(line.contains("not checked"), "{host:?}: {line}");
            assert!(stack.calls().is_empty(), "{host:?}: {:?}", stack.rendered());
        }
        let probe = |stack: &FakeStack| {
            let healthy = ComponentStatus::Healthy;
            dev.database_health(&stack.runner(), &healthy, ProjectLayout::DATABASE)
        };
        let config = dev.project.native_cli_config();
        let stack = FakeStack::new();
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        for empty in [false, true] {
            if empty {
                std::fs::write(&config, "").unwrap();
            }
            let line = probe(&stack);
            assert!(line.contains("holds no Operator token"), "{line}");
            assert!(stack.calls().is_empty(), "{:?}", stack.rendered());
        }
        std::fs::write(&config, "spacetimedb_token = 'fixture'").unwrap();
        assert_eq!(probe(&stack), "published");
        let refused = probe(&FakeStack::new().fail_on("describe", "403 Forbidden"));
        assert!(refused.contains("not its Operator's"), "{refused}");
    }

    #[test]
    fn a_stopped_database_is_reported_as_unchecked_not_as_broken() {
        let tmp = TempDir::new().unwrap();
        let dev = DevManager::new(project(&tmp)).unwrap();
        let stack = FakeStack::new();
        let line = dev.database_health(
            &stack.runner(),
            &ComponentStatus::Stopped,
            ProjectLayout::DATABASE,
        );
        assert!(line.contains("not checked"), "{line}");
        assert!(
            stack.calls().is_empty(),
            "no node to ask — the probe must not be attempted"
        );
    }

    // ---- the four status states ----

    #[test]
    fn status_distinguishes_all_four_states() {
        let tmp = TempDir::new().unwrap();
        let layout = project(&tmp);
        let ours = record(7, "ours");
        assert_eq!(classify(&layout, None, false), ComponentStatus::Stopped);
        assert_eq!(
            classify(&layout, Some((&ours, RecordedProcess::Ours)), false),
            ComponentStatus::Starting
        );
        assert_eq!(
            classify(&layout, Some((&ours, RecordedProcess::Ours)), true),
            ComponentStatus::Healthy
        );
        assert!(matches!(
            classify(&layout, Some((&ours, RecordedProcess::Gone)), false),
            ComponentStatus::Unhealthy(_)
        ));
        assert!(matches!(
            classify(
                &layout,
                Some((&ours, RecordedProcess::Foreign("theirs".into()))),
                true
            ),
            ComponentStatus::Unhealthy(_)
        ));
        assert_eq!(classify(&layout, None, true), ComponentStatus::External);
    }

    #[test]
    fn unhealthy_diagnostics_name_the_next_command() {
        let tmp = TempDir::new().unwrap();
        let layout = project(&tmp);
        let ours = record(7, "ours");
        let ComponentStatus::Unhealthy(why) =
            classify(&layout, Some((&ours, RecordedProcess::Gone)), false)
        else {
            panic!("expected unhealthy");
        };
        assert!(
            why.contains("lyracore dev"),
            "diagnostic must be actionable: {why}"
        );
    }

    fn calls_to(http: &FakeHttp, reducer: &str) -> Vec<crate::http::fake::Request> {
        http.requests()
            .into_iter()
            .filter(|r| r.url.contains(&format!("/call/{reducer}")))
            .collect()
    }

    #[test]
    fn the_token_of_the_host_claims_the_operator() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        let stack = FakeStack::new();
        let http = FakeHttp::new();

        dev.up(
            &stack.runner(),
            &stack.inspector(),
            &http,
            ClientBind::Loopback,
        )
        .unwrap();

        assert!(
            !stack
                .rendered()
                .iter()
                .any(|r| r.contains("claim_operator")),
            "the claim must not be shelled out as the `spacetime` CLI's identity: {:?}",
            stack.rendered()
        );
        let claims: Vec<_> = http
            .requests()
            .into_iter()
            .filter(|r| r.url.ends_with("/call/claim_operator"))
            .collect();
        assert_eq!(claims.len(), 1, "{claims:?}");
        assert_eq!(
            claims[0].url,
            "http://127.0.0.1:3000/v1/database/lyracore/call/claim_operator"
        );
        assert_eq!(
            claims[0].bearer.as_deref(),
            Some(crate::token::operator(&dev.project).unwrap().token())
        );
        assert_eq!(claims[0].body, "[]", "claim_operator takes no arguments");
    }

    #[test]
    fn the_operator_survives_into_the_next_run() {
        // `claim_operator` refuses a second identity, so the credential MUST be stable across
        // invocations — including a fresh process that reloads everything from `.lyracore/`.
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        let http = FakeHttp::new();
        let first = {
            let mut dev = DevManager::new(project(&tmp)).unwrap();
            let stack = FakeStack::new();
            dev.up(
                &stack.runner(),
                &stack.inspector(),
                &http,
                ClientBind::Loopback,
            )
            .unwrap();
            dev.down(&stack.runner(), &stack.inspector(), false)
                .unwrap();
            crate::token::operator(&dev.project).unwrap()
        };
        let mut dev = DevManager::new(ProjectLayout::from_root(&root).unwrap()).unwrap();
        let stack = FakeStack::new();
        dev.up(
            &stack.runner(),
            &stack.inspector(),
            &http,
            ClientBind::Loopback,
        )
        .unwrap();

        assert_eq!(crate::token::native_owner(&dev.project).unwrap(), first);
        assert!(http
            .requests()
            .iter()
            .all(|request| request.bearer.as_deref() == Some(first.token())));
    }

    #[test]
    fn a_database_claimed_by_another_identity_points_to_the_original_credential() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        let stack = FakeStack::new();
        let error = dev
            .up(
                &stack.runner(),
                &stack.inspector(),
                &FakeHttp::refusing("/call/claim_operator", "operator already claimed"),
                ClientBind::Loopback,
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("operator already claimed"),
            "the node's own reason must survive: {error}"
        );
        assert!(
            error.to_string().contains("native-owner-token"),
            "and the way out must be named: {error}"
        );
        assert!(
            error
                .to_string()
                .contains("Restore the original Operator credential"),
            "{error}"
        );
        // A node failure wrapped in a node failure would print "process error: process error: …",
        // which is the only thing anyone would notice about the message.
        assert_eq!(
            error.to_string().matches("process error:").count(),
            1,
            "the wrapped error double-prefixed itself: {error}"
        );
    }

    #[test]
    fn up_never_wipes_a_database_or_reselects_the_server() {
        let tmp = TempDir::new().unwrap();
        let mut dev = DevManager::new(project(&tmp)).unwrap();
        // Nothing running: `up` must start both, and spawning is what opens their ports.
        let stack = FakeStack::new();
        dev.up(
            &stack.runner(),
            &stack.inspector(),
            &FakeHttp::new(),
            ClientBind::Loopback,
        )
        .unwrap();

        for rendered in stack.rendered() {
            let args: Vec<&str> = rendered.split_whitespace().collect();
            assert!(
                !args.contains(&"-c"),
                "a -c wipe must never be rendered: {rendered}"
            );
            assert!(!args.contains(&"--clear-database"), "no wipe: {rendered}");
            assert!(
                !rendered.contains("server set-default"),
                "the selected server must never be changed: {rendered}"
            );
            assert!(
                !rendered.contains("delete"),
                "no database deletion: {rendered}"
            );
        }
    }

    #[test]
    fn up_refuses_to_publish_a_checkout_the_gate_rejects() {
        // The deploy-time break class: green under `cargo test`, fatal on publish.
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        std::fs::write(
            project.module_sources().join("lib.rs"),
            "#[client_visibility_filter]\nconst RLS: Filter =\n    \
             Filter::Sql(\"SELECT * FROM game_character WHERE no_such_column = :sender\");\n",
        )
        .unwrap();
        let mut dev = DevManager::new(project).unwrap();
        let stack = FakeStack::new();
        let http = FakeHttp::new();

        let error = dev
            .up(
                &stack.runner(),
                &stack.inspector(),
                &http,
                ClientBind::Loopback,
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("Nothing was published"),
            "{error}"
        );
        assert!(http.published().is_empty(), "{:?}", http.published());
    }

    #[test]
    fn logs_report_the_file_and_survive_a_missing_one() {
        let tmp = TempDir::new().unwrap();
        let dev = DevManager::new(project(&tmp)).unwrap();
        // No log files exist yet — this must not error.
        assert!(dev.logs(false).is_ok());
    }
}
