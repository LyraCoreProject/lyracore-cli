//! Test doubles: a tiny in-memory stack shared by a runner and an inspector.
//!
//! These record intent and never touch the machine — the predecessor's "FakeProcessRunner" called
//! `spawn()` for real, so a unit test could launch a gateway.
//!
//! The runner and inspector share one state, so spawning a component actually makes its PID
//! visible and its port answer. That is what lets `up` tests exercise the real sequence instead of
//! a world where every port is magically already open.

use super::{CommandSpec, ProcessInspector, ProcessRunner};

use crate::{Error, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Wait(CommandSpec),
    Stream(CommandSpec),
    SecretStdin { spec: CommandSpec, secret: Vec<u8> },
    Spawn { spec: CommandSpec, log: PathBuf },
    Terminate(u32),
}

#[derive(Default)]
struct Inner {
    calls: Vec<Call>,
    processes: HashMap<u32, String>,
    legacy_identities: HashMap<u32, String>,
    /// Answering endpoints, as `host:port` — a fake gateway bound to a LAN address answers there
    /// and nowhere else, exactly like the real one.
    endpoints: HashSet<String>,
    /// Which spawned PID opened which endpoint, so terminating it closes the listener like a
    /// real one. (A pre-existing endpoint has no PID here and survives, also like a real one.)
    listeners: HashMap<u32, Vec<String>>,
    next_pid: u32,
    missing_world_challenge: bool,
    ignores_signals: bool,
    other_user: bool,
    fail_identity_after: Option<usize>,
    failures: HashMap<String, String>,
    failure_cures: Vec<(String, String)>,
    /// Canned stdout, keyed by a substring of the rendered command. Overrides the defaults below.
    stdouts: HashMap<String, String>,
    /// A spawned gateway's whole log file, in place of the one derived from its environment. For
    /// the case the derivation cannot express: a build that never logs its shard connections.
    log_override: Option<String>,
    /// The working copy a `git clone` on this stack produces. See [`FakeStack::with_git_clone`].
    git_clone: Option<PathBuf>,
    generated_bindings: HashMap<String, String>,
    /// A spawn whose render matches `needle` (0) models a version-manager shim's `exec` (#431):
    /// `identity()` reports `before` (1) on its first read for that PID and `after` (2) on every
    /// read after. See [`FakeStack::with_shim_exec`].
    shim: Option<(String, String, String)>,
    /// How many times `identity()` has been read for each PID currently modelling a shim.
    shim_reads: HashMap<u32, u32>,
    /// The endpoint a shimmed PID would have opened at spawn time, held back until its identity
    /// settles (its second read) — modelling how the shim's `exec` and the port opening land
    /// close together in practice, not before the parent's first identity poll.
    shim_pending_endpoint: HashMap<u32, String>,
}

/// A fake machine: which processes exist, which ports answer, and what was run.
#[derive(Clone, Default)]
pub struct FakeStack(Arc<Mutex<Inner>>);

impl FakeStack {
    pub fn with_generated_binding(self, name: &str, content: &str) -> Self {
        self.0
            .lock()
            .unwrap()
            .generated_bindings
            .insert(name.into(), content.into());
        self
    }

    pub fn without_world_challenge(self) -> Self {
        self.0.lock().unwrap().missing_world_challenge = true;
        self
    }

    /// Processes that outlive the signal to stop.
    pub fn ignoring_signals(self) -> Self {
        self.0.lock().unwrap().ignores_signals = true;
        self
    }

    /// Its listeners belong to another user of the machine.
    pub fn of_another_user(self) -> Self {
        self.0.lock().unwrap().other_user = true;
        self
    }

    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(Inner {
            next_pid: 4000,
            ..Default::default()
        })))
    }

    /// A process that already exists — e.g. one recorded by an earlier `dev up`.
    pub fn with_process(self, pid: u32, identity: &str) -> Self {
        self.0
            .lock()
            .unwrap()
            .processes
            .insert(pid, identity.to_string());
        self
    }

    /// What `ps` prints for a process that exists, as CLI 0.1.0 recorded it.
    pub fn with_legacy_identity(self, pid: u32, identity: &str) -> Self {
        self.0
            .lock()
            .unwrap()
            .legacy_identities
            .insert(pid, identity.to_string());
        self
    }

    /// Model the exact race #431 is shaped around: a spawn whose render contains `needle` is a
    /// version-manager shim, not the final process. `identity()` reports `before` (the shim) on
    /// the first read for that PID and `after` (the settled, post-`exec` process) on every read
    /// after that — and the endpoint it would open does not appear until that second read.
    ///
    /// Without this, `spawn_logged` inserts both the identity and the endpoint synchronously, so
    /// `wait_for_port`'s liveness poll never runs at all and the identity-changed branch it
    /// exists to guard is untested — which is why the bug shipped.
    pub fn with_shim_exec(self, needle: &str, before: &str, after: &str) -> Self {
        self.0.lock().unwrap().shim =
            Some((needle.to_string(), before.to_string(), after.to_string()));
        self
    }

    /// A loopback port already being served, by something this CLI did not start.
    pub fn with_port(self, port: u16) -> Self {
        self.with_endpoint("127.0.0.1", port)
    }

    /// The same, on a named host — for the `--lan` binds.
    pub fn with_endpoint(self, host: &str, port: u16) -> Self {
        self.0
            .lock()
            .unwrap()
            .endpoints
            .insert(format!("{host}:{port}"));
        self
    }

    /// Answer matching commands with this stdout. The longest matching needle wins.
    pub fn with_stdout(self, needle: &str, stdout: &str) -> Self {
        self.0
            .lock()
            .unwrap()
            .stdouts
            .insert(needle.to_string(), stdout.to_string());
        self
    }

    /// The tree any `git clone` on this stack writes into its destination, plus the `.git` a real
    /// clone always leaves behind.
    ///
    /// A fake that only recorded the call would leave everything an install does with a clone —
    /// hashing it, reviewing it, stripping its `.git`, copying it into an inventory — unexercisable.
    /// Calling this again re-points the same stack, which is how a test models a repository that
    /// moved on: install from one tree, then update to the next.
    pub fn with_git_clone(self, tree: &Path) -> Self {
        self.0.lock().unwrap().git_clone = Some(tree.to_path_buf());
        self
    }

    /// Write this, verbatim, as the log of any gateway spawned on this stack — instead of the one
    /// derived from the topology variables it was handed.
    pub fn with_gateway_log(self, text: &str) -> Self {
        self.0.lock().unwrap().log_override = Some(text.to_string());
        self
    }

    /// Make any command whose rendered form contains `needle` fail.
    pub fn fail_on(self, needle: &str, message: &str) -> Self {
        self.0
            .lock()
            .unwrap()
            .failures
            .insert(needle.to_string(), message.to_string());
        self
    }

    /// Fails `needle` until a command containing `cure` runs, like a tool that a later step installs.
    pub fn fail_until(self, needle: &str, message: &str, cure: &str) -> Self {
        self.0
            .lock()
            .unwrap()
            .failure_cures
            .push((cure.to_string(), needle.to_string()));
        self.fail_on(needle, message)
    }

    pub fn fail_identity_after(self, reads: usize) -> Self {
        self.0.lock().unwrap().fail_identity_after = Some(reads);
        self
    }

    pub fn runner(&self) -> FakeProcessRunner {
        FakeProcessRunner(self.0.clone())
    }

    pub fn inspector(&self) -> FakeProcessInspector {
        FakeProcessInspector(self.0.clone())
    }

    pub fn calls(&self) -> Vec<Call> {
        self.0.lock().unwrap().calls.clone()
    }

    /// Everything rendered — what a log line or an error message could have contained.
    pub fn rendered(&self) -> Vec<String> {
        self.calls()
            .iter()
            .map(|call| match call {
                Call::Wait(spec)
                | Call::Stream(spec)
                | Call::SecretStdin { spec, .. }
                | Call::Spawn { spec, .. } => spec.render(),
                Call::Terminate(pid) => format!("kill {pid}"),
            })
            .collect()
    }

    pub fn terminated(&self) -> Vec<u32> {
        self.calls()
            .iter()
            .filter_map(|call| match call {
                Call::Terminate(pid) => Some(*pid),
                _ => None,
            })
            .collect()
    }
}

pub struct FakeProcessRunner(Arc<Mutex<Inner>>);

/// Asks the real SpacetimeDB CLI whether it takes this command. CI names one in the variable.
fn check_spacetime(cmd: &CommandSpec) {
    static ASKED: Mutex<Option<HashSet<Vec<String>>>> = Mutex::new(None);
    let Some(real) = std::env::var_os("LYRACORE_TEST_SPACETIME") else {
        return;
    };
    if Path::new(cmd.program()).file_name() != Some("spacetime".as_ref()) {
        return;
    }
    let mut args = cmd.args().to_vec();
    // Flags and plain words make the command. Paths, addresses and queries are only its values.
    let words = |arg: &&String| {
        arg.chars()
            .all(|c| c.is_ascii_lowercase() || "-=_".contains(c))
    };
    let kind = args.iter().filter(words).cloned().collect();
    let mut asked = ASKED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !asked.get_or_insert_default().insert(kind) {
        return;
    }
    assert!(!args.iter().any(|arg| arg == "--"), "{}", cmd.render());
    let home = tempfile::tempdir().unwrap();
    // `generate` only reads and writes files, so it runs. The help of the others needs no Host.
    if let Some(out) = args.iter().position(|arg| arg == "--out-dir") {
        args[out + 1] = home.path().join("out").to_string_lossy().into_owned();
    } else {
        args.push("--help".into());
    }
    let mut command = std::process::Command::new(real);
    command
        .args(args)
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path());
    if let Some(folder) = cmd.cwd_value().filter(|folder| folder.is_dir()) {
        command.current_dir(folder);
    }
    let output = command.output().unwrap();
    let answer = String::from_utf8_lossy(&output.stderr);
    println!("asked SpacetimeDB: {}", cmd.render());
    assert!(output.status.success(), "{}: {answer}", cmd.render());
}

impl FakeProcessRunner {
    fn record(&self, call: Call, render: &str) -> Result<()> {
        if let Call::Wait(spec)
        | Call::Stream(spec)
        | Call::SecretStdin { spec, .. }
        | Call::Spawn { spec, .. } = &call
        {
            check_spacetime(spec);
        }
        let mut inner = self.0.lock().unwrap();
        inner.calls.push(call);
        let cured: Vec<String> = inner
            .failure_cures
            .iter()
            .filter(|(cure, _)| render.contains(cure.as_str()))
            .map(|(_, needle)| needle.clone())
            .collect();
        for needle in cured {
            inner.failures.remove(&needle);
        }
        for (needle, message) in &inner.failures {
            if render.contains(needle.as_str()) {
                return Err(Error::SubprocessFailed {
                    command: render.to_string(),
                    code: 1,
                    message: message.clone(),
                });
            }
        }
        Ok(())
    }
}

/// Which endpoint a spawned command starts serving, so a fake spawn behaves like a real one.
///
/// The gateway's is read out of the bind it was actually given, not assumed to be loopback —
/// otherwise every `--lan` test would pass against a fake that cannot represent the bug.
fn endpoint_for(cmd: &CommandSpec) -> Option<String> {
    let render = cmd.render();
    if render.contains("spacetime start") || render.contains("spacetimedb-standalone start") {
        return cmd
            .args()
            .windows(2)
            .find(|a| a[0] == "--listen-addr")
            .map(|a| a[1].clone());
    }
    if render.contains("gateway") {
        return cmd.env_value("LYRACORE_WORLD_BIND").map(str::to_string);
    }
    None
}

/// What a spawned gateway writes to its log — modelled from the ENVIRONMENT it was handed, the
/// same way the real one derives it (`ShardMap::from_env` → `Coordinator::connect`).
///
/// This is the point of the fake, not decoration. The failure #11 is shaped around is that a wrong
/// topology variable produces a gateway that starts, binds, answers, and serves ONE database — so a
/// fake that always logged every shard would make every silent-collapse test pass against a world
/// where the collapse cannot happen. Reproduced here, rule for rule:
///
/// - a shard-map rule that is not `<map|*>:<bucket|*>=<db>` is DROPPED (`ShardMap::parse` logs and
///   skips it), and so is `<map>=<db>` shorthand's malformed cousin;
/// - `LYRACORE_REALM_CORE` that is blank, absent, or EQUAL to the default database reads as
///   unconfigured (`with_realm_core`);
/// - an empty `LYRACORE_SHARD_MAP` is still SET, and therefore suppresses `LYRACORE_SHARD_MAP_FILE`.
///
/// Every one of those is silent in the real gateway's behaviour and visible only as a database
/// missing from this list.
///
/// `LYRACORE_REGION_SHARDS` is deliberately NOT read: the project retired region
/// sharding and the gateway stopped reading it, so a fake that still connected the databases it
/// names would model a gateway nobody runs.
fn gateway_log(cmd: &CommandSpec) -> String {
    let default_db = cmd.env_value("LYRACORE_DATABASE").unwrap_or("lyracore");
    let mut dbs = vec![default_db.to_string()];

    // `LYRACORE_SHARD_MAP` wins over `_FILE` even when empty; the fake never reads a file.
    for raw in cmd
        .env_value("LYRACORE_SHARD_MAP")
        .unwrap_or("")
        .split(['\n', ',', ';'])
    {
        let rule = raw.split('#').next().unwrap_or("").trim();
        if rule.is_empty() {
            continue;
        }
        // `<map|*>:<bucket|*>=<db>`, or the `<map|*>=<db>` shorthand.
        let Some((selector, db)) = rule.split_once('=') else {
            continue; // malformed: logged and dropped
        };
        let (map, bucket) = selector.split_once(':').unwrap_or((selector, "*"));
        let parses = |field: &str| field == "*" || field.parse::<u64>().is_ok();
        if db.trim().is_empty() || !parses(map.trim()) || !parses(bucket.trim()) {
            continue; // malformed: logged and dropped
        }
        let db = db.trim().to_string();
        if !dbs.contains(&db) {
            dbs.push(db);
        }
    }

    // Blank, absent or default-equal all mean "unconfigured".
    let realm_core = cmd
        .env_value("LYRACORE_REALM_CORE")
        .map(str::trim)
        .filter(|n| !n.is_empty() && *n != default_db);

    dbs.extend(realm_core.map(str::to_string));

    let mut log = format!(
        "gateway starting: logon={} world={} db={default_db}\n",
        cmd.env_value("LYRACORE_LOGON_BIND").unwrap_or("?"),
        cmd.env_value("LYRACORE_WORLD_BIND").unwrap_or("?"),
    );
    for db in dbs {
        log.push_str(&format!("coordinator connected to shard {db}\n"));
    }
    log
}

/// The auth token a `FakeStack`'s `spacetime` CLI hands out. A distinctive literal, so a test can
/// assert it is absent from everything rendered, logged or serialized.
pub const FAKE_TOKEN: &str = "eyJmYWtl.TOKEN-must-never-be-rendered.SIG";

/// The versions a `FakeStack`'s toolchain reports. A fixture checkout that pins these is a machine
/// whose tools match — the ordinary case; a fixture pinning anything else models the drift that
/// `lyracore preflight`'s check 0 exists to catch.
pub const FAKE_RUST_VERSION: &str = "1.93.0";
pub const FAKE_SPACETIME_VERSION: &str = "2.7.1";
pub const FAKE_BUN_VERSION: &str = "1.3.7";

fn canned_stdout(render: &str) -> String {
    if render == "openssl version" {
        "OpenSSL 3.0.0\n".into()
    } else if render.starts_with("openssl genpkey ") {
        "fake native JWT private key\n".into()
    } else if render.starts_with("openssl pkey ") && render.ends_with(" -pubout") {
        "fake native JWT public key\n".into()
    } else if render.contains("login show") {
        format!("You are logged in as fake-identity\nYour auth token (don't share this!) is {FAKE_TOKEN}\n")
    } else if render == "python3 --version" {
        "Python 3.12.3\n".into()
    } else if let Some(toolchain) = render
        .strip_prefix("cargo +")
        .and_then(|rest| rest.strip_suffix(" --version"))
    {
        format!("cargo {toolchain} (0000000 2026-01-01)\n")
    } else if render.starts_with("rustc --version") {
        format!("rustc {FAKE_RUST_VERSION} (0000000 2026-01-01)\n")
    } else if render.starts_with("spacetime --version") {
        format!(
            "spacetimedb tool version {FAKE_SPACETIME_VERSION}; spacetime-lib version \
             {FAKE_SPACETIME_VERSION}\n"
        )
    } else if render.starts_with("bun --version") {
        format!("{FAKE_BUN_VERSION}\n")
    } else {
        String::new()
    }
}

/// `spacetime generate` writes a module's bindings into its `--out-dir`. A fake that only recorded
/// the call would leave the RLS-identifier check (which READS those bindings) unexercisable.
fn materialize_generated_bindings(cmd: &CommandSpec, extra: &HashMap<String, String>) {
    let args = cmd.args();
    let Some(index) = args.iter().position(|a| a == "--out-dir") else {
        return;
    };
    let Some(out) = args.get(index + 1) else {
        return;
    };
    let out = Path::new(out);
    if std::fs::create_dir_all(out).is_err() {
        return;
    }
    let _ = std::fs::write(out.join("mod.rs"), "pub mod character_type;\n");
    for (name, content) in extra {
        let _ = std::fs::write(out.join(name), content);
    }
    let _ = std::fs::write(
        out.join("game_character_table.rs"),
        "use super::character_type::Character;\n\
         /// Table handle for the table `game_character`.\n\
         impl __sdk::Table for GameCharacterTableHandle<'_> {\n\
             type Row = Character;\n\
         }\n",
    );
    let _ = std::fs::write(
        out.join("character_type.rs"),
        "pub struct Character {\n    pub guid: u64,\n    pub owner_identity: Identity,\n}\n",
    );
}

/// `cargo build` leaves the rules in its target folder and names its files: the library, or the
/// program of each Package.
fn materialize_build(cmd: &CommandSpec) -> Result<String> {
    use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
    let target = cmd.cwd_value().unwrap().join("target/release");
    if cmd.args().iter().any(|arg| arg == "--lib") {
        std::fs::create_dir_all(&target)?;
        let library = target.join(format!("{DLL_PREFIX}lyracore_module{DLL_SUFFIX}"));
        std::fs::write(&library, "rules")?;
        return Ok(built_library(&library));
    }
    let packages = cmd.args().windows(2).filter(|pair| pair[0] == "-p");
    Ok(packages
        .map(|pair| match pair[1].as_str() {
            "lyracore-package-delta" => "lyracore-delta-check",
            package => package,
        })
        .map(|program| {
            serde_json::json!({
                "reason": "compiler-artifact",
                "target": {"name": program},
                "filenames": [target.join(program)],
                "executable": target.join(program),
            })
            .to_string()
                + "\n"
        })
        .collect())
}

/// How Cargo names the rules that it built.
pub(crate) fn built_library(library: &Path) -> String {
    let rlib = library.with_extension("rlib");
    serde_json::json!({
        "reason": "compiler-artifact",
        "target": {"name": "lyracore_module"},
        "filenames": [library, rlib],
        "executable": null,
    })
    .to_string()
        + "\n"
}

/// Materialize a cloned or fetched working copy. The `.git` is part of it: stripping
/// that directory is the step that turns a clone into an installable Package tree, and a fake that
/// never created one could not prove it happens.
fn materialize_clone(destination: &Path, tree: &Path) {
    if copy_tree(tree, destination).is_err() {
        return;
    }
    let _ = std::fs::create_dir_all(destination.join(".git"));
    let _ = std::fs::write(
        destination.join(".git/HEAD"),
        "ref: refs/heads/main\n".as_bytes(),
    );
}

fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

impl ProcessRunner for FakeProcessRunner {
    fn run_and_wait(&self, cmd: &CommandSpec) -> Result<String> {
        let render = cmd.render();
        self.record(Call::Wait(cmd.clone()), &render)?;
        if render.contains("spacetime generate") {
            let source = cmd.cwd_value().unwrap().join("spacetimedb");
            assert!(source.is_dir(), "Could not find module source");
        }
        if render.contains("spacetime generate --lang rust") {
            materialize_generated_bindings(cmd, &self.0.lock().unwrap().generated_bindings);
        }
        let git_destination = if render.starts_with("git clone") {
            cmd.args().last().map(Path::new)
        } else if render.starts_with("git checkout --detach FETCH_HEAD") {
            cmd.cwd_value()
        } else {
            None
        };
        if let Some(destination) = git_destination {
            if let Some(tree) = self.0.lock().unwrap().git_clone.clone() {
                materialize_clone(destination, &tree);
            }
        }
        let canned = {
            let inner = self.0.lock().unwrap();
            inner
                .stdouts
                .iter()
                .filter(|(needle, _)| render.contains(needle.as_str()))
                .max_by(|(left, _), (right, _)| {
                    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
                })
                .map(|(_, stdout)| stdout.clone())
        };
        Ok(canned.unwrap_or_else(|| match cmd.cwd_value() {
            Some(root) if render.starts_with("cargo metadata") => {
                serde_json::json!({ "target_directory": root.join("target") }).to_string()
            }
            _ => canned_stdout(&render),
        }))
    }

    fn run_capturing_stderr(&self, cmd: &CommandSpec) -> Result<String> {
        // A fake has one output stream; which of a real tool's two a banner lands on is exactly
        // what the real runner's separate implementation exists to paper over.
        self.run_and_wait(cmd)
    }

    fn run_streaming(&self, cmd: &CommandSpec) -> Result<()> {
        let render = cmd.render();
        self.record(Call::Stream(cmd.clone()), &render)?;
        if render.contains("--example native_schema") {
            let schema = r#"{"V10":{"sections":[]}}"#;
            std::fs::write(cmd.args().last().unwrap(), schema)?;
        }
        Ok(())
    }

    fn run_streaming_stderr(&self, cmd: &CommandSpec) -> Result<String> {
        self.record(Call::Stream(cmd.clone()), &cmd.render())?;
        materialize_build(cmd)
    }

    fn run_with_secret_stdin(&self, cmd: &CommandSpec, secret: &[u8]) -> Result<String> {
        self.record(
            Call::SecretStdin {
                spec: cmd.clone(),
                secret: secret.to_vec(),
            },
            &cmd.render(),
        )?;
        Ok(String::new())
    }

    fn spawn_logged(&self, cmd: &CommandSpec, log: &Path) -> Result<crate::proc::LoggedChild> {
        let render = cmd.render();
        self.record(
            Call::Spawn {
                spec: cmd.clone(),
                log: log.to_path_buf(),
            },
            &render,
        )?;

        // A spawned gateway writes a log, because reading that log back is how `dev up` checks the
        // realised topology. `log_override` models the one case the derivation cannot: a gateway
        // build that does not log its shard connections at all.
        if render.contains("gateway") {
            let text = self
                .0
                .lock()
                .unwrap()
                .log_override
                .clone()
                .unwrap_or_else(|| gateway_log(cmd));
            if let Some(parent) = log.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(log, text);
        }

        let endpoint = endpoint_for(cmd);
        let mut inner = self.0.lock().unwrap();
        inner.next_pid += 1;
        let pid = inner.next_pid;

        let is_shim = inner
            .shim
            .as_ref()
            .is_some_and(|(needle, ..)| render.contains(needle.as_str()));
        if is_shim {
            // Identity and endpoint are held back — `FakeProcessInspector::identity` supplies
            // them once the shim has "settled", per `with_shim_exec`.
            inner.shim_reads.insert(pid, 0);
            if let Some(endpoint) = endpoint {
                inner.shim_pending_endpoint.insert(pid, endpoint);
            }
        } else {
            inner.processes.insert(pid, format!("fake-start {render}"));
            if let Some(endpoint) = endpoint {
                inner.endpoints.insert(endpoint.clone());
                inner.listeners.insert(pid, vec![endpoint]);
            }
        }
        for variable in ["LYRACORE_NATIVE_WORLD_ADDR", "LYRACORE_NATIVE_LOGON_ADDR"] {
            if let Some(endpoint) = cmd.env_value(variable) {
                inner.endpoints.insert(endpoint.into());
                inner
                    .listeners
                    .entry(pid)
                    .or_default()
                    .push(endpoint.into());
            }
        }
        Ok(super::LoggedChild::Fake(
            pid,
            FakeProcessRunner(self.0.clone()),
        ))
    }

    fn terminate(&self, pid: u32) -> Result<()> {
        self.record(Call::Terminate(pid), "kill")?;
        let mut inner = self.0.lock().unwrap();
        if inner.ignores_signals {
            return Ok(());
        }
        inner.processes.remove(&pid);
        inner.shim_reads.remove(&pid);
        inner.shim_pending_endpoint.remove(&pid);
        if let Some(endpoints) = inner.listeners.remove(&pid) {
            for endpoint in endpoints {
                inner.endpoints.remove(&endpoint);
            }
        }
        Ok(())
    }
}

pub struct FakeProcessInspector(Arc<Mutex<Inner>>);

#[test]
fn specific_stdout_overrides_the_command_default() {
    let stack = FakeStack::new()
        .with_stdout("spacetime sql", "default rows")
        .with_stdout("SELECT skin_loot_id", "no skinning rows");
    let command = CommandSpec::new("spacetime")
        .arg("sql")
        .arg("SELECT skin_loot_id FROM game_skinning_loot");
    assert_eq!(
        stack.runner().run_and_wait(&command).unwrap(),
        "no skinning rows"
    );
}

impl ProcessInspector for FakeProcessInspector {
    fn reap_exited(&self, _pid: u32) -> bool {
        false
    }

    fn identity(&self, pid: u32) -> Result<Option<String>> {
        let mut inner = self.0.lock().unwrap();
        if let Some(remaining) = &mut inner.fail_identity_after {
            if *remaining == 0 {
                return Err(super::inspect::tool_error("ps"));
            }
            *remaining -= 1;
        }
        if let Some(reads) = inner.shim_reads.get_mut(&pid) {
            *reads += 1;
            let settled = *reads > 1;
            let (_, before, after) = inner
                .shim
                .clone()
                .expect("a PID in shim_reads implies with_shim_exec was called");
            if !settled {
                return Ok(Some(before));
            }
            if let Some(endpoint) = inner.shim_pending_endpoint.remove(&pid) {
                inner.listeners.insert(pid, vec![endpoint.clone()]);
                inner.endpoints.insert(endpoint);
            }
            return Ok(Some(after));
        }
        Ok(inner.processes.get(&pid).cloned())
    }

    fn legacy_identity(&self, pid: u32) -> Result<Option<String>> {
        let inner = self.0.lock().unwrap();
        let live = inner.processes.get(&pid);
        Ok(live.map(|live| inner.legacy_identities.get(&pid).unwrap_or(live).clone()))
    }

    /// An endpoint that no fake process holds, from `with_port`, belongs to whichever is asked about.
    fn listens(&self, pid: u32, host: &str, port: u16) -> bool {
        let endpoint = format!("{host}:{port}");
        let inner = self.0.lock().unwrap();
        inner.endpoints.contains(&endpoint)
            && inner
                .listeners
                .iter()
                .all(|(holder, held)| *holder == pid || !held.contains(&endpoint))
    }

    fn this_user_listens(&self, host: &str, port: u16) -> bool {
        self.serving(host, port) && !self.0.lock().unwrap().other_user
    }

    fn world_ready(&self, host: &str, port: u16) -> bool {
        let missing = self.0.lock().unwrap().missing_world_challenge;
        !missing && self.serving(host, port)
    }

    fn serving(&self, host: &str, port: u16) -> bool {
        self.0
            .lock()
            .unwrap()
            .endpoints
            .contains(&format!("{host}:{port}"))
    }
}
