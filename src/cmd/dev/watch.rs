use super::native::NativeMode;
mod install;
mod link;
mod patch;
mod source;
use super::*;
use crate::cmd::doctor::parse_version;
use crate::rules;
use install::{Client, Host};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::SystemTime;

const POLL: Duration = Duration::from_millis(50);
// Long enough to join an editor's save with the formatter's rewrite that follows it.
const DEBOUNCE: Duration = Duration::from_millis(100);
// The coarsest modification time a supported filesystem keeps.
const TIMESTAMP_GRAIN: Duration = Duration::from_secs(2);
/// How long a step may take before the watcher says what it waits for.
const SILENCE: Duration = Duration::from_secs(3);

type Snapshot = BTreeMap<PathBuf, blake3::Hash>;

/// Hashes of files whose size and modification time have not changed since they were read, so a
/// poll reads only the files that were just saved.
type Seen = HashMap<PathBuf, (SystemTime, u64, blake3::Hash)>;

struct Reload {
    roots: Vec<PathBuf>,
    seen: Seen,
    manifests: Option<blake3::Hash>,
    /// A publish changed a table and the repair has not succeeded since.
    repair_due: bool,
    platform: String,
    compiler: String,
    sysroot: String,
    stubs: Vec<PathBuf>,
    crates: Vec<String>,
    host: Option<Host>,
    fast: bool,
    base: Option<patch::Base>,
    installed_sources: Snapshot,
}

impl DevManager {
    pub fn watch(
        &mut self,
        runner: &dyn ProcessRunner,
        inspector: &dyn ProcessInspector,
        http: &dyn HttpClient,
        whole: bool,
    ) -> Result<()> {
        require_reload_checkout(&self.project, runner)?;
        self.project.ensure_dirs()?;
        let _lock = watcher_lock(&self.project)?;
        let mut initialize = self.up_native(
            runner,
            inspector,
            http,
            ClientBind::Loopback,
            NativeMode::HotReload,
        )?;
        let mut reload = Reload::new(&self.project, runner)?;

        reload.host = Client::new(&self.project, inspector, http)?.attach()?;
        // Ctrl+C during the first build leaves a healthy Host without a Shard.
        if reload.host.is_none() && initialize.is_none() {
            initialize = Some(crate::token::native_owner(&self.project)?);
        }
        reload.fast = !whole && reload.can_patch();
        if !reload.fast {
            println!(
                "Building whole modules on every save ({}).",
                if whole {
                    "--whole"
                } else {
                    "Host or compiler lacks native function reload"
                }
            );
        }
        let mut checked = Instant::now();
        let mut observed = reload.snapshot(&self.project)?;
        let mut pending = true;
        let mut changed_at = Instant::now() - DEBOUNCE;
        println!("Watching Module source. Ctrl+C stops watch and leaves the Native Host running.");
        loop {
            if checked.elapsed() >= Duration::from_secs(2) {
                reload.check_host(&self.project, inspector, http)?;
                checked = Instant::now();
            }
            let current = match reload.snapshot(&self.project) {
                Ok(current) => current,
                Err(error) => {
                    eprintln!("Cannot read watched source: {error}. Retrying.");
                    sleep(POLL);
                    continue;
                }
            };
            if current != observed {
                observed = current;
                changed_at = Instant::now();
                pending = true;
            }
            if pending && changed_at.elapsed() >= DEBOUNCE {
                reload.check_host(&self.project, inspector, http)?;
                match reload.update(&self.project, runner, inspector, http) {
                    Ok(false) => {
                        changed_at = Instant::now();
                    }
                    Ok(true) => {
                        observed = reload.installed_sources.clone();
                        if let Some(credential) = initialize.as_ref() {
                            self.initialize_native(runner, inspector, http, credential)?;
                            initialize = None;
                        }
                        pending = false;
                    }
                    Err(error) => {
                        eprintln!("{error}\nWaiting for another source change.");
                        pending = false;
                    }
                }
            }
            sleep(POLL);
        }
    }
}

/// Runs one step of the watcher, and names it in the terminal if it does not end.
fn step<T>(what: &str, work: impl FnOnce() -> T) -> T {
    step_with(&|line| eprintln!("{line}"), SILENCE, what, work)
}

fn step_with<T>(
    say: &(dyn Fn(String) + Sync),
    silence: Duration,
    what: &str,
    work: impl FnOnce() -> T,
) -> T {
    std::thread::scope(|scope| {
        let (done, running) = mpsc::channel::<()>();
        scope.spawn(move || {
            let (start, mut wait) = (Instant::now(), silence);
            while running.recv_timeout(wait) == Err(mpsc::RecvTimeoutError::Timeout) {
                let waited = start.elapsed();
                say(format!("Still {what} after {} s.", waited.as_secs()));
                wait = waited;
            }
        });
        let result = work();
        drop(done);
        result
    })
}

fn require_reload_checkout(project: &ProjectLayout, runner: &dyn ProcessRunner) -> Result<()> {
    if !project.has_native_host() || project.release().is_some() {
        return Err(Error::PrerequisiteMissing(
            "dev watch requires a Native Host Source Checkout".into(),
        ));
    }
    let manifest = fs::read_to_string(project.module_manifest())?;
    let expected = preflight::pinned_spacetimedb(&manifest).ok_or_else(|| {
        Error::PrerequisiteMissing("cannot read the pinned spacetime version".into())
    })?;
    let found = runner.run_capturing_stderr(&CommandSpec::new("spacetime").arg("--version"))?;
    if parse_version(&found) != Some(expected) {
        return Err(Error::PrerequisiteMissing(format!(
            "dev watch requires spacetime {expected}; found {}",
            found.trim()
        )));
    }
    Ok(())
}

fn watcher_lock(project: &ProjectLayout) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(project.state_dir.join("dev-watch.lock"))?;
    rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive).map_err(
        |error| Error::Process(format!("another dev watch owns this checkout: {error}")),
    )?;
    Ok(file)
}

pub(super) fn target_dir(project: &ProjectLayout) -> PathBuf {
    project.state_dir.join("dev-reload-target")
}

/// A Rust `dylib` carries the compiler's metadata, a quarter of the file. Patches read it from a
/// file of its own.
const NO_METADATA: &str = "SECTIONS { /DISCARD/ : { *(.rustc) } } INSERT AFTER .comment;\n";

fn linker_script(project: &ProjectLayout) -> PathBuf {
    project.state_dir.join("dev-rules.ld")
}

/// `name` is what the loader calls the library, None for rules that take no patches. A patch
/// finds its base by that name, and the Host keeps older builds loaded, so each build needs its own.
fn build_command(project: &ProjectLayout, name: Option<&str>) -> CommandSpec {
    let command = preflight::module_command(project, "cargo")
        .cwd(source::root(project))
        .arg("rustc")
        .arg("--locked")
        .arg("--lib")
        .arg(if name.is_some() {
            "--crate-type=dylib"
        } else {
            "--crate-type=cdylib"
        })
        .arg("-p")
        .arg(ProjectLayout::MODULE_PACKAGE)
        .arg("--profile")
        .arg("dev-reload")
        .arg(ProjectLayout::DEPLOY_FEATURES)
        .arg(rules::NAME_FILES)
        .arg("--")
        .arg("-Cstrip=symbols")
        .env("CARGO_TARGET_DIR", target_dir(project).to_string_lossy());
    let Some(name) = name else { return command };
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    let command = command
        .env("RUSTC_BOOTSTRAP", "lyracore_module")
        .arg(link::OWN_COPIES)
        // Halves the time of a build without the compiler's cache.
        .arg(format!("-Zthreads={}", threads.min(8)))
        .arg("-Cprefer-dynamic=no")
        .arg(format!(
            "--emit=metadata={}",
            link::metadata(project).display()
        ));
    link::named(name, project)
        .into_iter()
        .fold(command, CommandSpec::arg)
}

/// Runs the repairs `dev up` runs, which seed a new table and arm its schedule.
fn repair(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    http: &dyn HttpClient,
) -> Result<()> {
    call_as_operator(
        project,
        runner,
        http,
        &crate::token::native_owner(project)?,
        ProjectLayout::DATABASE,
        "debug_repair_after_publish",
        &[],
    )
    .map(|_| ())
}

struct Candidate {
    kind: &'static str,
    artifact: String,
    source: String,
    base: Option<patch::Base>,
}

impl Reload {
    fn can_patch(&self) -> bool {
        ["x86_64-unknown-linux-gnu", "aarch64-apple-darwin"].contains(&self.platform.as_str())
            && self.compiler.lines().any(|line| line == "release: 1.97.1")
            && self.host.as_ref().is_none_or(Host::supports_patches)
    }

    fn build(
        &mut self,
        project: &ProjectLayout,
        runner: &dyn ProcessRunner,
        before: &Snapshot,
    ) -> Result<Candidate> {
        let source = source::digest(project, before);
        let fast = self.fast && self.can_patch();
        let name = format!(
            "lyracore-rules-{}-{}.so",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_micros()
        );
        let command = build_command(project, fast.then_some(&*name));
        let mut metadata = serde_json::json!({
            "rustc": self.compiler, "target":self.platform, "sysroot": self.sysroot.trim(),
            "args":command.args(), "source":source,
            "dependencies":before.get(&project.root.join("Cargo.lock")).map(blake3::Hash::to_string)
        });
        if fast {
            if let (Some(base), Some(host)) = (&self.base, &self.host) {
                match step("building the patch", || base.build(project, before, runner))? {
                    patch::Edit::Clear => {
                        return Ok(Candidate {
                            kind: "clear",
                            source,
                            artifact: String::new(),
                            base: None,
                        })
                    }
                    patch::Edit::Replace(path) => {
                        metadata["base"] = host.program.as_str().into();
                        let artifact = step("writing the patch to disk", || {
                            rules::stage(project, &path, "dev", Some(&metadata))
                        })?;
                        return Ok(Candidate {
                            kind: "replace",
                            source,
                            artifact,
                            base: None,
                        });
                    }
                    patch::Edit::Whole(why) => println!("Building whole rules because {why}."),
                }
            }
        }
        println!("Building the whole development Module...");
        source::freeze(project, before, &self.stubs)?;
        let mut base = if fast {
            fs::write(linker_script(project), NO_METADATA)?;
            let last = self.base.take();
            Some(step("preparing the source", || {
                patch::Base::prepare(project, before, &self.crates, last)
            })?)
        } else {
            None
        };
        // Cargo can replace the metadata even if this candidate never reaches the writer.
        self.base = None;
        let targets = ["lyracore_module"];
        let mut result = rules::cargo_build(runner, &command, &targets);
        if result.is_err() && base.is_some() {
            println!("Checking the original source without development dispatch.");
            source::freeze(project, before, &self.stubs)?;
            let plain = build_command(project, None);
            metadata["args"] = serde_json::json!(plain.args());
            result = rules::cargo_build(runner, &plain, &targets);
            base = None;
        }
        let library = result
            .map_err(|error| Error::Process(format!("Build failed. No rules changed.\n{error}")))?
            .remove(0);
        let artifact = step("writing the rules to disk", || {
            rules::stage(project, &library, "dev", Some(&metadata))
        })?;
        if let Some(base) = &mut base {
            base.rules = Some(step("reading the names in the rules", || {
                link::Rules::read(project, runner, &name, &library, &self.crates)
            })?);
        }
        Ok(Candidate {
            kind: "whole",
            source,
            artifact,
            base,
        })
    }

    fn new(project: &ProjectLayout, runner: &dyn ProcessRunner) -> Result<Self> {
        let mut reload = Self {
            roots: source_roots(project),
            seen: Seen::new(),
            manifests: None,
            repair_due: project.state_dir.join("dev-repair-due").is_file(),
            platform: String::new(),
            compiler: String::new(),
            sysroot: String::new(),
            stubs: Vec::new(),
            crates: Vec::new(),
            host: None,
            fast: false,
            base: None,
            installed_sources: Snapshot::new(),
        };
        reload.refresh_roots(project, runner)?;
        reload.manifests = Some(manifests(&reload.snapshot(project)?));
        Ok(reload)
    }

    fn snapshot(&mut self, project: &ProjectLayout) -> Result<Snapshot> {
        step("reading the watched source", || {
            snapshot_with(&project.root, &self.roots, &mut self.seen)
        })
    }

    /// False means sources changed during compilation; retry after they settle.
    fn update(
        &mut self,
        project: &ProjectLayout,
        runner: &dyn ProcessRunner,
        inspector: &dyn ProcessInspector,
        http: &dyn HttpClient,
    ) -> Result<bool> {
        let total = Instant::now();
        let mut before = self.snapshot(project)?;
        // Only a manifest or Cargo configuration change can move the dependency roots.
        let current = manifests(&before);
        if self.manifests != Some(current) {
            self.refresh_roots(project, runner)?;
            before = self.snapshot(project)?;
            self.manifests = Some(manifests(&before));
        }
        let roots = self.roots.clone();
        let (result, stale) = monitored_build(
            &project.root,
            &roots,
            before.clone(),
            self.seen.clone(),
            || self.build(project, runner, &before),
        )?;
        if stale {
            println!("Source changed during the build. Discarding the result.");
            return Ok(false);
        }
        let Candidate {
            kind,
            artifact,
            source,
            base,
        } = result?;
        let build = total.elapsed();
        let client = Client::new(project, inspector, http)?;
        let pause = if let Some(host) = &mut self.host {
            let (changed, pause) = match step("waiting for the Host to install the rules", || client.install(host,kind,&source,&artifact)) {
                Ok(receipt) => receipt,
                Err(error) if kind!="whole" && client.status().is_ok_and(|status|status==*host) => {
                    eprintln!("Patch refused, rebuilding whole rules. {error}");
                    self.base = None;
                    return Ok(false);
                }
                Err(error) => return Err(Error::Process(format!(
                    "Reload not confirmed. For an incompatible table change, restore the old layout or use an additive migration.\n{error}"
                ))),
            };
            if changed {
                self.repair_due = true;
                File::create(project.state_dir.join("dev-repair-due"))?;
            }
            pause
        } else {
            self.host = Some(step("waiting for the Host to create the Shard", || {
                client.create(&artifact)
            })?);
            0
        };
        if kind == "whole" {
            self.fast &= base.is_some();
            self.base = base;
        }
        self.installed_sources = before;
        if self.repair_due {
            step("repairing the tables", || repair(project, runner, http)).map_err(|error| {
                Error::Process(format!(
                    "Rules installed. Repair failed, the next reload runs it again.\n{error}"
                ))
            })?;
            fs::remove_file(project.state_dir.join("dev-repair-due"))?;
            self.repair_due = false;
        }
        println!(
            "Module updated. Build {:.3}s, writer pause {pause} µs, total {:.3}s.",
            build.as_secs_f64(),
            total.elapsed().as_secs_f64()
        );
        Ok(true)
    }

    fn check_host(
        &mut self,
        project: &ProjectLayout,
        inspector: &dyn ProcessInspector,
        http: &dyn HttpClient,
    ) -> Result<()> {
        if let Some(host) = &mut self.host {
            let current = step("asking the Host for its status", || {
                Client::new(project, inspector, http)?.status()
            })?;
            if *host != current {
                return Err(Error::Process("Host session or installed rules changed. Restart `lyracore dev watch` to reattach.".into()));
            }
        }
        Ok(())
    }

    fn refresh_roots(&mut self, project: &ProjectLayout, runner: &dyn ProcessRunner) -> Result<()> {
        let compiler =
            runner.run_and_wait(&CommandSpec::new("rustc").arg("-vV").cwd(&project.root))?;
        self.platform = compiler
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
            .ok_or_else(|| Error::Process("rustc did not report its host target".into()))?
            .to_owned();
        self.compiler = compiler;
        self.sysroot = runner.run_and_wait(
            &CommandSpec::new("rustc")
                .arg("--print")
                .arg("sysroot")
                .cwd(&project.root),
        )?;
        let output = runner.run_and_wait(
            &CommandSpec::new("cargo")
                .arg("metadata")
                .arg("--locked")
                .arg("--format-version=1")
                .arg("--features=lyracore-module/debug_reducers")
                .arg(format!("--filter-platform={}", self.platform))
                .cwd(&project.root),
        )?;
        let metadata: serde_json::Value = serde_json::from_str(&output)?;
        let packages = metadata["packages"]
            .as_array()
            .ok_or_else(|| Error::Process("cargo metadata returned no packages".into()))?;
        let mut roots: BTreeSet<_> = source_roots(project).into_iter().collect();
        let module = packages
            .iter()
            .find(|package| package["name"] == ProjectLayout::MODULE_PACKAGE)
            .and_then(|package| package["id"].as_str())
            .ok_or_else(|| Error::Process("cargo metadata returned no lyracore-module".into()))?;
        let nodes = metadata["resolve"]["nodes"]
            .as_array()
            .ok_or_else(|| Error::Process("cargo metadata returned no dependency graph".into()))?;
        let nodes: BTreeMap<_, _> = nodes
            .iter()
            .filter_map(|node| node["id"].as_str().map(|id| (id, node)))
            .collect();
        self.crates = nodes
            .get(module)
            .and_then(|node| node["deps"].as_array())
            .into_iter()
            .flatten()
            .filter(|dep| {
                dep["dep_kinds"]
                    .as_array()
                    .is_some_and(|kinds| kinds.iter().any(|kind| kind["kind"].is_null()))
            })
            .filter_map(|dep| dep["name"].as_str().map(str::to_owned))
            .collect();
        self.crates
            .push(ProjectLayout::MODULE_PACKAGE.replace('-', "_"));
        let mut selected = BTreeSet::new();
        let mut pending = vec![module];
        while let Some(id) = pending.pop() {
            if !selected.insert(id) {
                continue;
            }
            if let Some(dependencies) = nodes.get(id).and_then(|node| node["deps"].as_array()) {
                pending.extend(
                    dependencies
                        .iter()
                        .filter(|dependency| {
                            dependency["dep_kinds"]
                                .as_array()
                                .is_some_and(|kinds| kinds.iter().any(|kind| kind["kind"] != "dev"))
                        })
                        .filter_map(|dependency| dependency["pkg"].as_str()),
                );
            }
        }
        for package in packages.iter().filter(|package| {
            package["source"].is_null()
                && package["id"]
                    .as_str()
                    .is_some_and(|id| selected.contains(id))
        }) {
            if let Some(directory) = package["manifest_path"]
                .as_str()
                .and_then(|path| Path::new(path).parent())
            {
                roots.insert(directory.to_path_buf());
            }
        }
        // Cargo wants the root file of every target it knows, also of those this build leaves out.
        self.stubs.clear();
        for package in packages.iter().filter(|p| p["source"].is_null()) {
            let built = selected.contains(package["id"].as_str().unwrap_or(""));
            if let Some(path) = package["manifest_path"].as_str().filter(|_| !built) {
                roots.insert(PathBuf::from(path));
            }
            if let Some(targets) = package["targets"].as_array() {
                self.stubs.extend(
                    targets
                        .iter()
                        .filter_map(|target| target["src_path"].as_str().map(PathBuf::from))
                        .filter(|path| !built || path.parent().is_some_and(holds_other_targets)),
                );
            }
        }
        self.roots = roots.into_iter().collect();
        Ok(())
    }
}

fn monitored_build<T>(
    project_root: &Path,
    roots: &[PathBuf],
    before: Snapshot,
    mut seen: Seen,
    build: impl FnOnce() -> Result<T>,
) -> Result<(Result<T>, bool)> {
    std::thread::scope(|scope| {
        let (stop, receive) = mpsc::channel();
        let monitor = scope.spawn(move || -> Result<bool> {
            let mut stale = false;
            loop {
                let finished = receive.recv_timeout(POLL) != Err(mpsc::RecvTimeoutError::Timeout);
                stale |= snapshot_with(project_root, roots, &mut seen)? != before;
                if finished {
                    return Ok(stale);
                }
            }
        });
        let built = build();
        let _ = stop.send(());
        let stale = step("reading the watched source", || monitor.join())
            .map_err(|_| Error::Process("source monitor stopped unexpectedly".into()))??;
        Ok((built, stale))
    })
}

fn source_roots(project: &ProjectLayout) -> Vec<PathBuf> {
    [
        "module",
        "packages",
        "build_support",
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        "rust-toolchain",
        ".cargo/config",
        ".cargo/config.toml",
        "datascripts/runtime-scripts",
        "native-host/src/motion_opcodes.rs",
        "native-host/src/delivery_rows.rs",
    ]
    .iter()
    .map(|path| project.root.join(path))
    .collect()
}

fn manifests(snapshot: &Snapshot) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    for (path, hash) in snapshot {
        if path.extension().is_none_or(|extension| extension != "rs") {
            hasher.update(path.as_os_str().as_encoded_bytes());
            hasher.update(&[0]);
            hasher.update(hash.as_bytes());
        }
    }
    hasher.finalize()
}

#[cfg(test)]
fn snapshot(project_root: &Path, roots: &[PathBuf]) -> Result<Snapshot> {
    snapshot_with(project_root, roots, &mut Seen::new())
}

fn hash_file(path: &Path, seen: &mut Seen) -> std::io::Result<blake3::Hash> {
    let metadata = fs::metadata(path)?;
    let stamp = metadata
        .modified()
        .ok()
        .map(|modified| (modified, metadata.len()));
    if let (Some((modified, len)), Some((seen_modified, seen_len, hash))) = (stamp, seen.get(path))
    {
        if modified == *seen_modified && len == *seen_len {
            return Ok(*hash);
        }
    }
    let read = SystemTime::now();
    let hash = blake3::hash(&fs::read(path)?);
    seen.remove(path);
    if let Some((modified, len)) = stamp {
        // A later save inside the same timestamp grain would otherwise keep the old hash.
        if read
            .duration_since(modified)
            .is_ok_and(|age| age >= TIMESTAMP_GRAIN)
        {
            seen.insert(path.to_path_buf(), (modified, len, hash));
        }
    }
    Ok(hash)
}

/// Whether each file here is a test, a bench or an example of its own. The rules contain none of them.
fn holds_other_targets(directory: &Path) -> bool {
    ["tests", "benches", "examples"]
        .iter()
        .any(|name| directory.ends_with(name))
        && directory.with_file_name("Cargo.toml").is_file()
}

fn snapshot_with(project_root: &Path, roots: &[PathBuf], seen: &mut Seen) -> Result<Snapshot> {
    fn excluded(path: &Path) -> bool {
        path.components().any(|component| {
            let name = component.as_os_str().to_string_lossy();
            name == ".git"
                || name == ".lyracore"
                || name == "target"
                || name.starts_with("target-")
                || name == "node_modules"
        })
    }
    fn absent(error: &std::io::Error) -> bool {
        matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        )
    }
    fn visit(
        path: &Path,
        project_root: &Path,
        source_root: &Path,
        visited: &mut BTreeSet<PathBuf>,
        files: &mut Snapshot,
        seen: &mut Seen,
    ) -> Result<()> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if absent(&error) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if metadata.file_type().is_symlink() {
            let target = match fs::read_link(path) {
                Ok(target) => target,
                Err(error)
                    if absent(&error) || error.kind() == std::io::ErrorKind::InvalidInput =>
                {
                    return Ok(())
                }
                Err(error) => return Err(error.into()),
            };
            files.insert(
                path.to_path_buf(),
                blake3::hash(target.as_os_str().as_encoded_bytes()),
            );
        }
        let canonical = match path.canonicalize() {
            Ok(canonical) => canonical,
            Err(error)
                if absent(&error)
                    || error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) =>
            {
                return Ok(())
            }
            Err(error) => return Err(error.into()),
        };
        if [project_root, source_root]
            .iter()
            .any(|root| canonical.strip_prefix(root).is_ok_and(excluded))
            || !visited.insert(canonical.clone())
        {
            return Ok(());
        }
        let source_root =
            if canonical.starts_with(source_root) || canonical.starts_with(project_root) {
                source_root
            } else if path.is_dir() {
                canonical.as_path()
            } else {
                canonical.parent().unwrap_or(&canonical)
            };
        if path.is_dir() {
            let entries = match fs::read_dir(path) {
                Ok(entries) => entries,
                Err(error) if absent(&error) => return Ok(()),
                Err(error) => return Err(error.into()),
            };
            let mut paths = Vec::new();
            for entry in entries {
                match entry {
                    Ok(entry) => paths.push(entry.path()),
                    Err(error) if absent(&error) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            paths.sort();
            if holds_other_targets(path) {
                paths.retain(|entry| entry.is_dir());
            }
            for entry in paths {
                let name = entry.file_name().unwrap_or_default().to_string_lossy();
                if !name.starts_with('.') && !excluded(Path::new(name.as_ref())) {
                    visit(&entry, project_root, source_root, visited, files, seen)?;
                }
            }
        } else if path.is_file() {
            let name = path.file_name().unwrap_or_default();
            if path.extension().is_some_and(|ext| ext == "rs")
                || path.starts_with(project_root.join("module/src"))
                || path
                    .strip_prefix(project_root.join("packages"))
                    .is_ok_and(|relative| {
                        relative
                            .components()
                            .nth(1)
                            .is_some_and(|component| component.as_os_str() == "src")
                    })
                || [
                    "Cargo.toml",
                    "Cargo.lock",
                    "rust-toolchain.toml",
                    "rust-toolchain",
                    "events.json",
                    "config",
                    "config.toml",
                ]
                .iter()
                .any(|wanted| name == *wanted)
                || path
                    .components()
                    .any(|part| part.as_os_str() == "build_support")
            {
                match hash_file(path, seen) {
                    Ok(hash) => {
                        files.insert(path.to_path_buf(), hash);
                    }
                    Err(error) if absent(&error) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(())
    }
    let project_root = project_root.canonicalize()?;
    let mut files = BTreeMap::new();
    let mut visited = BTreeSet::new();
    for root in roots {
        visit(
            root,
            &project_root,
            &project_root,
            &mut visited,
            &mut files,
            seen,
        )?;
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::fake::FakeHttp;
    use crate::proc::fake::{Call, FakeStack, FAKE_RUST_VERSION, FAKE_SPACETIME_VERSION};
    use std::cell::Cell;
    use tempfile::TempDir;

    fn module_metadata(project: &ProjectLayout) -> serde_json::Value {
        serde_json::json!({
            "packages": [{"id": "module", "name": ProjectLayout::MODULE_PACKAGE,
                "manifest_path": project.module_manifest(), "source": null}],
            "resolve": {"nodes": [{"id": "module", "deps": []}]},
            "target_directory": project.root.join("target")
        })
    }

    #[derive(Default)]
    struct FakeHost {
        inner: FakeHttp,
        session: Cell<usize>,
        generation: Cell<u64>,
        revision: Cell<u64>,
        exists: Cell<bool>,
        lost: Cell<bool>,
        refuse: Cell<bool>,
        columns: Cell<bool>,
        fail_repair: Cell<bool>,
        last: std::cell::RefCell<String>,
    }

    impl HttpClient for FakeHost {
        fn get_json(&self, url: &str, bearer: &str) -> Result<String> {
            self.inner.get_json(url, bearer)?;
            if !self.exists.get() {
                return Err(Error::Http("answered HTTP 404".into()));
            }
            Ok(serde_json::json!({"session":self.session.get().to_string(),"shard":"shard","protocol":1,"kinds":["whole","replace","clear"],"patch_abi":2,
                "generation": self.generation.get(),"patch_revision":self.revision.get(),"program":"rules"}).to_string())
        }

        fn publish_module(&self, url: &str, bearer: &str, digest: &[u8]) -> Result<()> {
            assert!(url.contains("host_type=Native"));
            assert_eq!(digest.len(), 64);
            assert!(!self.exists.replace(true));
            self.inner.publish_module(url, bearer, digest)
        }

        fn post_json(&self, url: &str, bearer: Option<&str>, body: &str) -> Result<String> {
            let result = self.inner.post_json(url, bearer, body)?;
            if !url.ends_with("/native/reload") {
                if self.fail_repair.replace(false) {
                    return Err(Error::Http("operator only".into()));
                }
                return Ok(result);
            }
            if self.refuse.replace(false) {
                return Err(Error::Http("incompatible table".into()));
            }
            let mut receipt: serde_json::Value = serde_json::from_str(body)?;
            let last = self.last.borrow().clone();
            if last.contains(receipt["request_id"].as_str().unwrap()) {
                return Ok(last);
            }
            assert_eq!(receipt["generation"], self.generation.get());
            assert_eq!(receipt["patch_revision"], self.revision.get());
            if receipt["kind"] == "whole" {
                self.generation.set(self.generation.get() + 1);
                self.revision.set(0);
            } else {
                self.revision.set(self.revision.get() + 1);
            }
            receipt["patch_revision"] = self.revision.get().into();
            receipt["generation"] = self.generation.get().into();
            receipt["pause_us"] = 5.into();
            receipt["columns_changed"] = self.columns.replace(false).into();
            receipt["program"] = "rules".into();
            self.last.replace(receipt.to_string());
            if self.lost.replace(false) {
                return Err(Error::NoAnswer("connection reset".into()));
            }
            Ok(receipt.to_string())
        }
    }

    struct Fixture {
        _tmp: TempDir,
        dev: DevManager,
        stack: FakeStack,
        http: FakeHost,
    }

    impl Fixture {
        fn new() -> Self {
            Self::from_directory(TempDir::new().unwrap())
        }

        fn from_directory(tmp: TempDir) -> Self {
            let root = tmp.path();
            fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
            fs::write(
                root.join("rust-toolchain.toml"),
                format!("[toolchain]\nchannel = \"{FAKE_RUST_VERSION}\"\n"),
            )
            .unwrap();
            fs::create_dir_all(root.join("module/src")).unwrap();
            fs::write(root.join("module/src/lib.rs"), "fn before() {}\n").unwrap();
            fs::write(
                root.join("module/Cargo.toml"),
                format!("spacetimedb = {{ version = \"={FAKE_SPACETIME_VERSION}\" }}\n"),
            )
            .unwrap();
            fs::create_dir_all(root.join("native-host")).unwrap();
            fs::write(root.join("native-host/prepare-host.py"), "").unwrap();
            fs::write(
                root.join("native-host/rust-toolchain.toml"),
                "[toolchain]\nchannel = \"1.97.1\"\n",
            )
            .unwrap();

            let project = ProjectLayout::from_root(root).unwrap();
            let stack = FakeStack::new()
                .with_stdout("rustc -vV", "host: x86_64-unknown-linux-gnu")
                .with_stdout("rustc --print sysroot", "test compiler")
                .with_stdout("cargo metadata", &module_metadata(&project).to_string());
            Self {
                _tmp: tmp,
                dev: DevManager::new(project).unwrap(),
                stack,
                http: FakeHost::default(),
            }
        }

        fn start(&mut self) {
            self.dev
                .up_native(
                    &self.stack.runner(),
                    &self.stack.inspector(),
                    &FakeHttp::new(),
                    ClientBind::Loopback,
                    NativeMode::HotReload,
                )
                .unwrap();
        }

        fn project(&self) -> &ProjectLayout {
            &self.dev.project
        }

        fn publish_count(&self) -> usize {
            self.http
                .inner
                .requests()
                .iter()
                .filter(|request| {
                    request.method == "PUT"
                        || request.method == "POST" && request.url.ends_with("/native/reload")
                })
                .count()
        }

        fn compiler(
            &self,
            build: impl Fn() -> Result<()>,
        ) -> Compiler<'_, impl Fn() -> Result<()>> {
            Compiler {
                stack: &self.stack,
                library: self.library(),
                build,
            }
        }

        fn library(&self) -> PathBuf {
            target_dir(self.project())
                .join("dev-reload")
                .join(format!("rules{}", std::env::consts::DLL_SUFFIX))
        }

        fn artifact(&self, bytes: &[u8]) -> Result<()> {
            let path = self.library();
            fs::create_dir_all(path.parent().unwrap().join("deps"))?;
            fs::write(link::metadata(self.project()), "")?;
            fs::write(path, bytes)?;
            Ok(())
        }
    }

    struct Compiler<'a, F> {
        stack: &'a FakeStack,
        library: PathBuf,
        build: F,
    }

    impl<F: Fn() -> Result<()>> ProcessRunner for Compiler<'_, F> {
        fn run_and_wait(&self, command: &CommandSpec) -> Result<String> {
            if command.program() == "cc" {
                let output = command.args().iter().skip_while(|arg| *arg != "-o").nth(1);
                fs::write(output.unwrap(), b"patch")?;
            }
            self.stack.runner().run_and_wait(command)
        }
        fn run_capturing_stderr(&self, command: &CommandSpec) -> Result<String> {
            self.stack.runner().run_capturing_stderr(command)
        }
        fn run_with_secret_stdin(&self, command: &CommandSpec, secret: &[u8]) -> Result<String> {
            self.stack.runner().run_with_secret_stdin(command, secret)
        }
        fn run_streaming(&self, command: &CommandSpec) -> Result<()> {
            self.stack.runner().run_streaming(command)
        }
        fn run_streaming_stderr(&self, command: &CommandSpec) -> Result<String> {
            let messages = self.stack.runner().run_streaming_stderr(command)?;
            if command.args().first().is_some_and(|arg| arg == "rustc") {
                (self.build)()?;
                return Ok(crate::proc::fake::built_library(&self.library));
            }
            Ok(messages)
        }
        fn spawn_logged(
            &self,
            command: &CommandSpec,
            log: &Path,
        ) -> Result<crate::proc::LoggedChild> {
            self.stack.runner().spawn_logged(command, log)
        }
        fn terminate(&self, pid: u32) -> Result<()> {
            self.stack.runner().terminate(pid)
        }
    }

    #[test]
    fn watch_start_records_development_mode_and_never_builds_release_module() {
        let mut fixture = Fixture::new();
        fixture.start();
        let state = RuntimeState::load(&fixture.project().state_file()).unwrap();
        assert!(state.native_hot_reload);
        assert!(state.native_runtime);
        let calls = fixture.stack.calls();
        let host = calls
            .iter()
            .find_map(|call| match call {
                Call::Spawn { spec, .. } => Some(spec),
                _ => None,
            })
            .unwrap();
        assert_eq!(host.env_value("LYRACORE_NATIVE_DEV"), Some("1"));
        assert_eq!(fixture.publish_count(), 0);
        assert!(!fixture
            .stack
            .rendered()
            .iter()
            .any(|command| command.contains("cargo build")));
        fixture
            .dev
            .up(
                &fixture.stack.runner(),
                &fixture.stack.inspector(),
                &FakeHttp::new(),
                ClientBind::Loopback,
                Topology::Single,
            )
            .unwrap();
        assert!(
            RuntimeState::load(&fixture.project().state_file())
                .unwrap()
                .native_hot_reload
        );
    }

    #[test]
    fn watch_refuses_a_running_normal_host_without_restarting_it() {
        let mut fixture = Fixture::new();
        fixture
            .dev
            .up_native(
                &fixture.stack.runner(),
                &fixture.stack.inspector(),
                &FakeHttp::new(),
                ClientBind::Loopback,
                NativeMode::Normal,
            )
            .unwrap();
        let before = fixture.stack.calls().len();
        let record = fixture.dev.state.spacetime.clone();
        let error = fixture
            .dev
            .watch(
                &fixture.stack.runner(),
                &fixture.stack.inspector(),
                &FakeHttp::new(),
                false,
            )
            .unwrap_err();
        assert!(error.to_string().contains("dev down"), "{error}");
        assert_eq!(fixture.dev.state.spacetime, record);
        assert!(!fixture.dev.state.native_hot_reload);
        assert!(!fixture.stack.calls()[before..].iter().any(|call| matches!(
            call,
            Call::Spawn { .. } | Call::Stream(_) | Call::Terminate(_)
        )));
    }

    #[test]
    fn old_checkouts_and_wrong_spacetime_versions_fail_before_startup() {
        let mut fixture = Fixture::new();
        fs::remove_file(fixture.project().root.join("native-host/prepare-host.py")).unwrap();
        let error = fixture
            .dev
            .watch(
                &fixture.stack.runner(),
                &fixture.stack.inspector(),
                &FakeHttp::new(),
                false,
            )
            .unwrap_err();
        assert!(error.to_string().contains("Source Checkout"));
        assert!(fixture.stack.calls().is_empty());
        fs::write(
            fixture.project().root.join("native-host/prepare-host.py"),
            "patch",
        )
        .unwrap();
        let stack = fixture
            .stack
            .clone()
            .with_stdout("spacetime --version", "spacetime 99.0.0");
        let error = fixture
            .dev
            .watch(&stack.runner(), &stack.inspector(), &FakeHttp::new(), false)
            .unwrap_err();
        assert!(error.to_string().contains("requires spacetime"));
        assert!(fixture.dev.state.spacetime.is_none());
    }

    #[test]
    fn only_one_watcher_can_own_a_checkout_and_lock_releases_on_exit() {
        let fixture = Fixture::new();
        fixture.project().ensure_dirs().unwrap();
        let first = watcher_lock(fixture.project()).unwrap();
        assert!(watcher_lock(fixture.project()).is_err());
        drop(first);
        assert!(watcher_lock(fixture.project()).is_ok());
    }

    #[test]
    fn development_commands_build_a_native_library_from_a_copy() {
        let fixture = Fixture::new();
        let build = build_command(fixture.project(), None);
        assert_eq!(
            build.cwd_value(),
            Some(source::root(fixture.project()).as_path())
        );
        assert_eq!(
            build.env_value("CARGO_TARGET_DIR"),
            Some(target_dir(fixture.project()).to_str().unwrap())
        );
        assert!(build.removes_env("RUSTFLAGS"));
        assert!(build.args().iter().any(|arg| arg == "--crate-type=cdylib"));
    }

    #[test]
    fn missing_publisher_files_stop_before_upload() {
        let mut fixture = Fixture::new();
        fixture.start();
        fs::remove_file(fixture.project().token_file()).unwrap();
        assert!(Client::new(fixture.project(), &fixture.stack.inspector(), &fixture.http).is_err());
        assert_eq!(fixture.publish_count(), 0);
    }

    #[test]
    fn dependency_roots_are_read_again_only_after_a_manifest_changes() {
        let mut fixture = Fixture::new();
        fixture.start();
        let metadata_runs = |fixture: &Fixture| {
            fixture
                .stack
                .rendered()
                .iter()
                .filter(|command| command.contains("cargo metadata"))
                .count()
        };
        let mut reload = Reload::new(fixture.project(), &fixture.stack.runner()).unwrap();
        let compiler = fixture.compiler(|| fixture.artifact(b"rules"));
        let update = |reload: &mut Reload| {
            assert!(reload
                .update(
                    fixture.project(),
                    &compiler,
                    &fixture.stack.inspector(),
                    &fixture.http
                )
                .unwrap());
        };
        assert_eq!(metadata_runs(&fixture), 1);
        fs::write(
            fixture.project().root.join("module/src/lib.rs"),
            "fn after() {}\n",
        )
        .unwrap();
        update(&mut reload);
        assert_eq!(metadata_runs(&fixture), 1);
        fs::write(
            fixture.project().root.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\n",
        )
        .unwrap();
        update(&mut reload);
        assert_eq!(metadata_runs(&fixture), 2);
    }

    #[test]
    fn a_second_save_of_the_same_length_is_seen_at_once() {
        let fixture = Fixture::new();
        let source = fixture.project().root.join("module/src/lib.rs");
        let roots = source_roots(fixture.project());
        let mut seen = Seen::new();
        let scan = |seen: &mut Seen| snapshot_with(&fixture.project().root, &roots, seen).unwrap();
        fs::write(&source, "fn one() {}\n").unwrap();
        let first = scan(&mut seen);
        fs::write(&source, "fn two() {}\n").unwrap();
        let second = scan(&mut seen);
        assert_ne!(first, second);
        assert_eq!(second, snapshot(&fixture.project().root, &roots).unwrap());
    }

    #[test]
    fn a_settled_file_is_not_read_again_until_its_stamp_changes() {
        let fixture = Fixture::new();
        let source = fixture.project().root.join("module/src/lib.rs");
        let settled = SystemTime::now() - TIMESTAMP_GRAIN * 5;
        File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .set_modified(settled)
            .unwrap();
        let mut seen = Seen::new();
        let first = hash_file(&source, &mut seen).unwrap();
        assert_eq!(seen.get(&source).map(|entry| entry.2), Some(first));
        fs::write(&source, "fn longer_than_before() {}\n").unwrap();
        assert_ne!(hash_file(&source, &mut seen).unwrap(), first);
        assert!(!seen.contains_key(&source));
    }

    #[test]
    fn compilation_failure_retains_the_previous_module_and_next_edit_can_publish() {
        let mut fixture = Fixture::new();
        fixture.start();
        let mut reload = Reload::new(fixture.project(), &fixture.stack.runner()).unwrap();
        let fail = Cell::new(false);
        let compiler = fixture.compiler(|| {
            if fail.get() {
                Err(Error::Process("compile error".into()))
            } else {
                fixture.artifact(b"working rules")
            }
        });
        reload
            .update(
                fixture.project(),
                &compiler,
                &fixture.stack.inspector(),
                &fixture.http,
            )
            .unwrap();
        fail.set(true);
        let error = reload
            .update(
                fixture.project(),
                &compiler,
                &fixture.stack.inspector(),
                &fixture.http,
            )
            .unwrap_err();
        assert!(error.to_string().contains("No rules changed"));
        assert_eq!(fixture.publish_count(), 1);
        fail.set(false);
        reload
            .update(
                fixture.project(),
                &compiler,
                &fixture.stack.inspector(),
                &fixture.http,
            )
            .unwrap();
        assert_eq!(fixture.publish_count(), 2);
        let changed = fixture.compiler(|| fixture.artifact(b"fixed rules"));
        reload
            .update(
                fixture.project(),
                &changed,
                &fixture.stack.inspector(),
                &fixture.http,
            )
            .unwrap();
        assert_eq!(fixture.publish_count(), 3);
    }

    #[test]
    fn a_source_change_during_build_discards_the_artifact_and_rebuilds_latest() {
        let mut fixture = Fixture::new();
        fixture.start();
        let mut reload = Reload::new(fixture.project(), &fixture.stack.runner()).unwrap();
        let source = fixture.project().module_sources().join("lib.rs");
        let compiler = fixture.compiler(|| {
            fixture.artifact(b"stale rules")?;
            fs::write(&source, "fn latest() {}\n")?;
            assert_eq!(
                fs::read_to_string(source::root(fixture.project()).join("module/src/lib.rs"))?,
                "fn before() {}\n"
            );
            Ok(())
        });
        assert!(!reload
            .update(
                fixture.project(),
                &compiler,
                &fixture.stack.inspector(),
                &fixture.http
            )
            .unwrap());
        assert_eq!(fixture.publish_count(), 0);
        let latest = fixture.compiler(|| fixture.artifact(b"latest rules"));
        assert!(reload
            .update(
                fixture.project(),
                &latest,
                &fixture.stack.inspector(),
                &fixture.http
            )
            .unwrap());
        assert_eq!(fixture.publish_count(), 1);
        assert_eq!(fs::read(fixture.library()).unwrap(), b"latest rules");
    }

    #[test]
    fn source_saved_then_restored_during_compilation_still_discards_the_candidate() {
        let mut fixture = Fixture::new();
        fixture.start();
        let mut reload = Reload::new(fixture.project(), &fixture.stack.runner()).unwrap();
        let source = fixture.project().module_sources().join("lib.rs");
        let original = fs::read(&source).unwrap();
        let compiler = fixture.compiler(|| {
            fs::write(&source, "fn temporary() {}\n")?;
            sleep(POLL * 3);
            fs::write(&source, &original)?;
            fixture.artifact(b"temporary rules")
        });
        assert!(!reload
            .update(
                fixture.project(),
                &compiler,
                &fixture.stack.inspector(),
                &fixture.http
            )
            .unwrap());
        assert_eq!(fixture.publish_count(), 0);
    }

    #[test]
    fn reattach_can_finish_creation_after_an_interrupted_first_build() {
        let mut fixture = Fixture::new();
        fixture.start();
        let client =
            Client::new(fixture.project(), &fixture.stack.inspector(), &fixture.http).unwrap();
        assert!(client.attach().unwrap().is_none());
        client.create(&"a".repeat(64)).unwrap();
        assert!(client.attach().unwrap().is_some());
        assert!(client.create(&"b".repeat(64)).is_err());
        assert_eq!(fixture.publish_count(), 1);
    }

    #[test]
    fn an_old_host_or_an_unknown_protocol_is_not_a_fresh_shard() {
        let mut fixture = Fixture::new();
        fixture.start();
        for reply in [
            "",
            r#"{"session":"session","shard":"shard","generation":0,"patch_revision":0,"protocol":2,"kinds":["whole"],"program":"hash"}"#,
        ] {
            let http = FakeHttp::answering("/native/reload", &[reply.to_owned()]);
            let client = Client::new(fixture.project(), &fixture.stack.inspector(), &http).unwrap();
            assert!(client.attach().is_err());
            assert!(http
                .requests()
                .iter()
                .all(|request| request.method == "GET"));
        }
    }

    #[test]
    fn a_step_that_does_not_end_is_named_and_a_quick_one_is_not() {
        let said = std::sync::Mutex::new(Vec::new());
        let say = |line| said.lock().unwrap().push(line);
        let silence = Duration::from_millis(50);
        assert_eq!(step_with(&say, silence, "waiting", || 1), 1);
        assert!(said.lock().unwrap().is_empty());
        step_with(&say, silence, "waiting", || {
            while said.lock().unwrap().len() < 2 {
                sleep(Duration::from_millis(1));
            }
        });
        assert_eq!(said.lock().unwrap()[0], "Still waiting after 0 s.");
    }

    #[test]
    fn a_lost_reply_uses_the_recorded_receipt_and_a_new_session_requires_reattach() {
        let mut fixture = Fixture::new();
        fixture.start();
        let mut reload = Reload::new(fixture.project(), &fixture.stack.runner()).unwrap();
        let compiler = fixture.compiler(|| fixture.artifact(b"rules"));
        let inspector = fixture.stack.inspector();
        let update =
            |r: &mut Reload| r.update(fixture.project(), &compiler, &inspector, &fixture.http);
        update(&mut reload).unwrap();
        fixture.http.lost.set(true);
        update(&mut reload).unwrap();
        assert_eq!(fixture.publish_count(), 3);
        assert_eq!(fixture.http.generation.get(), 1);
        reload
            .check_host(fixture.project(), &inspector, &fixture.http)
            .unwrap();
        fixture.http.session.set(2);
        assert!(reload
            .check_host(fixture.project(), &inspector, &fixture.http)
            .unwrap_err()
            .to_string()
            .contains("reattach"));
    }

    #[test]
    fn acknowledged_bodies_replace_and_clear_then_a_signature_change_installs_whole() {
        let mut fixture = Fixture::new();
        fixture.start();
        let source = fixture.project().module_sources().join("lib.rs");
        let original = "fn f()->u32 { 1 }";
        fs::write(&source, original).unwrap();
        let compiler = fixture.compiler(|| fixture.artifact(b"whole"));
        let mut reload = Reload::new(fixture.project(), &compiler).unwrap();
        reload.fast = true;
        reload.compiler = "release: 1.97.1".into();
        for (text, generation, revision) in [
            (original, 0, 0),
            ("fn f()->u32 { 2 }", 0, 1),
            (original, 0, 2),
            ("fn f()->u64 { 1 }", 1, 0),
        ] {
            fs::write(&source, text).unwrap();
            assert!(reload
                .update(
                    fixture.project(),
                    &compiler,
                    &fixture.stack.inspector(),
                    &fixture.http
                )
                .unwrap());
            assert_eq!(
                (fixture.http.generation.get(), fixture.http.revision.get()),
                (generation, revision)
            );
        }
        let kinds: Vec<_> = fixture
            .http
            .inner
            .requests()
            .into_iter()
            .filter(|r| r.method == "POST")
            .map(|r| serde_json::from_str::<serde_json::Value>(&r.body).unwrap()["kind"].clone())
            .collect();
        assert_eq!(kinds, ["replace", "clear", "whole"]);
    }

    #[test]
    fn rejected_whole_builds_cannot_supply_metadata_to_a_patch_of_the_previous_generation() {
        let mut fixture = Fixture::new();
        fixture.start();
        let file = fixture.project().module_sources().join("lib.rs");
        let compiler = fixture.compiler(|| fixture.artifact(b"whole"));
        let mut reload = Reload::new(fixture.project(), &compiler).unwrap();
        reload.fast = true;
        reload.compiler = "release: 1.97.1".into();
        let mut save = |source: &str| {
            fs::write(&file, source).unwrap();
            reload.update(
                fixture.project(),
                &compiler,
                &fixture.stack.inspector(),
                &fixture.http,
            )
        };
        assert!(save("fn hit()->u32 {1}").unwrap());
        fixture.http.refuse.set(true);
        assert!(save("fn hit()->u64 {1}").is_err());
        assert_eq!(fixture.http.generation.get(), 0);
        assert!(save("fn hit()->u32 {2}").unwrap());
        assert_eq!(fixture.http.generation.get(), 1);
        assert_eq!(fixture.http.revision.get(), 0);
    }

    #[test]
    fn a_refused_patch_builds_whole_and_the_next_edit_patches_again() {
        let mut fixture = Fixture::new();
        fixture.start();
        let file = fixture.project().module_sources().join("lib.rs");
        let compiler = fixture.compiler(|| fixture.artifact(b"whole"));
        let mut reload = Reload::new(fixture.project(), &compiler).unwrap();
        reload.fast = true;
        reload.compiler = "release: 1.97.1".into();
        let mut update = || {
            reload.update(
                fixture.project(),
                &compiler,
                &fixture.stack.inspector(),
                &fixture.http,
            )
        };
        fs::write(&file, "fn hit()->u32 {1}").unwrap();
        assert!(update().unwrap());
        fs::write(&file, "fn hit()->u32 {2}").unwrap();
        fixture.http.refuse.set(true);
        assert!(!update().unwrap());
        assert!(update().unwrap());
        assert_eq!(fixture.http.generation.get(), 1);
        fs::write(&file, "fn hit()->u32 {3}").unwrap();
        assert!(update().unwrap());
        assert_eq!(fixture.http.generation.get(), 1);
        assert_eq!(fixture.http.revision.get(), 1);
    }

    #[test]
    fn refusal_preserves_the_running_rules_and_repair_remains_due_until_success() {
        let mut fixture = Fixture::new();
        fixture.start();
        let mut reload = Reload::new(fixture.project(), &fixture.stack.runner()).unwrap();
        let compiler = fixture.compiler(|| fixture.artifact(b"rules"));
        let update = |r: &mut Reload| {
            r.update(
                fixture.project(),
                &compiler,
                &fixture.stack.inspector(),
                &fixture.http,
            )
        };
        update(&mut reload).unwrap();
        fixture.http.refuse.set(true);
        assert!(update(&mut reload)
            .unwrap_err()
            .to_string()
            .contains("additive migration"));
        assert_eq!(fixture.http.generation.get(), 0);
        fixture.http.columns.set(true);
        fixture.http.fail_repair.set(true);
        assert!(update(&mut reload)
            .unwrap_err()
            .to_string()
            .contains("next reload"));
        assert!(reload.repair_due);
        update(&mut reload).unwrap();
        assert!(!reload.repair_due);
        update(&mut reload).unwrap();
        assert_eq!(
            fixture
                .http
                .inner
                .requests()
                .iter()
                .filter(|r| r.url.ends_with("/call/debug_repair_after_publish"))
                .count(),
            2
        );
    }

    #[test]
    fn local_dependency_and_build_inputs_are_watched_and_outputs_are_ignored() {
        let fixture = Fixture::new();
        let root = &fixture.project().root;
        fs::create_dir_all(root.join("module/build_support")).unwrap();
        fs::write(root.join("module/build_support/input.txt"), "A").unwrap();
        fs::create_dir_all(root.join("datascripts/runtime-scripts")).unwrap();
        fs::write(root.join("datascripts/runtime-scripts/events.json"), "[]").unwrap();
        fs::write(root.join("datascripts/runtime-scripts/event-names.rs"), "").unwrap();
        fs::write(root.join("module/src/weather_seed.in"), "&[]").unwrap();
        fs::create_dir_all(root.join("native-host/src")).unwrap();
        fs::write(root.join("native-host/src/motion_opcodes.rs"), "").unwrap();
        let external = TempDir::new().unwrap();
        fs::write(external.path().join("Cargo.toml"), "[package]").unwrap();
        fs::write(external.path().join("lib.rs"), "fn external() {}").unwrap();
        let mut metadata = module_metadata(fixture.project());
        metadata["packages"].as_array_mut().unwrap().push(serde_json::json!({"id": "external", "manifest_path": external.path().join("Cargo.toml"), "source": null}));
        metadata["resolve"]["nodes"][0]["deps"] =
            serde_json::json!([{"pkg": "external", "dep_kinds": [{"kind": null}]}]);
        let stack = fixture
            .stack
            .clone()
            .with_stdout("cargo metadata", &metadata.to_string());
        let mut reload = Reload::new(fixture.project(), &fixture.stack.runner()).unwrap();
        reload
            .refresh_roots(fixture.project(), &stack.runner())
            .unwrap();
        let before = snapshot(&fixture.project().root, &reload.roots).unwrap();
        for path in [
            root.join("module/build_support/input.txt"),
            root.join("datascripts/runtime-scripts/events.json"),
            root.join("datascripts/runtime-scripts/event-names.rs"),
            root.join("module/src/weather_seed.in"),
            root.join("native-host/src/motion_opcodes.rs"),
            external.path().join("lib.rs"),
            external.path().join("Cargo.toml"),
        ] {
            assert!(before.contains_key(&path), "{}", path.display());
        }
        fs::create_dir_all(root.join("module/target/out")).unwrap();
        fs::write(root.join("module/target/out/generated.rs"), "generated").unwrap();
        assert_eq!(
            before,
            snapshot(&fixture.project().root, &reload.roots).unwrap()
        );
        fs::write(external.path().join("lib.rs"), "fn changed() {}").unwrap();
        assert_ne!(
            before,
            snapshot(&fixture.project().root, &reload.roots).unwrap()
        );
    }

    #[test]
    fn checkout_under_a_target_named_parent_still_observes_source_edits() {
        let parent = TempDir::new().unwrap();
        let target_parent = parent.path().join("target-x");
        fs::create_dir(&target_parent).unwrap();
        let fixture = Fixture::from_directory(TempDir::new_in(&target_parent).unwrap());
        let reload = Reload::new(fixture.project(), &fixture.stack.runner()).unwrap();
        let before = snapshot(&fixture.project().root, &reload.roots).unwrap();
        let source = fixture.project().module_sources().join("lib.rs");
        assert!(before.contains_key(&source));
        fs::write(source, "fn changed() {}\n").unwrap();
        assert_ne!(
            before,
            snapshot(&fixture.project().root, &reload.roots).unwrap()
        );
    }

    #[test]
    fn initial_snapshot_contains_module_dependencies_and_ignores_unrelated_importer_edits() {
        let fixture = Fixture::new();
        let external = TempDir::new().unwrap();
        fs::write(external.path().join("Cargo.toml"), "[package]").unwrap();
        fs::write(external.path().join("lib.rs"), "fn dependency() {}").unwrap();
        let importer = fixture.project().root.join("importer");
        fs::create_dir_all(&importer).unwrap();
        fs::write(importer.join("Cargo.toml"), "[package]").unwrap();
        fs::write(importer.join("lib.rs"), "fn importer() {}").unwrap();
        let mut metadata = module_metadata(fixture.project());
        metadata["packages"].as_array_mut().unwrap().extend([
            serde_json::json!({"id": "external", "manifest_path": external.path().join("Cargo.toml"), "source": null}),
            serde_json::json!({"id": "importer", "manifest_path": importer.join("Cargo.toml"), "source": null}),
        ]);
        metadata["resolve"]["nodes"][0]["deps"] =
            serde_json::json!([{"pkg": "external", "dep_kinds": [{"kind": null}]}]);
        let stack = fixture
            .stack
            .clone()
            .with_stdout("cargo metadata", &metadata.to_string());
        let mut reload = Reload::new(fixture.project(), &stack.runner()).unwrap();
        let observed = snapshot(&fixture.project().root, &reload.roots).unwrap();
        assert!(observed.contains_key(&external.path().join("lib.rs")));
        reload
            .refresh_roots(fixture.project(), &stack.runner())
            .unwrap();
        assert_eq!(
            observed,
            snapshot(&fixture.project().root, &reload.roots).unwrap()
        );
        fs::write(importer.join("lib.rs"), "fn unrelated_change() {}").unwrap();
        assert_eq!(
            observed,
            snapshot(&fixture.project().root, &reload.roots).unwrap()
        );
    }

    #[test]
    fn a_saved_test_builds_nothing_and_a_fixture_of_the_rules_does() {
        let fixture = Fixture::new();
        let module = fixture.project().module_sources().join("../");
        let module = module.canonicalize().unwrap();
        fs::create_dir_all(module.join("tests/fixtures")).unwrap();
        fs::create_dir_all(module.join("src/tests")).unwrap();
        let mut metadata = module_metadata(fixture.project());
        metadata["packages"][0]["targets"] = serde_json::json!([
            {"src_path": module.join("src/lib.rs")}, {"src_path": module.join("tests/one.rs")}
        ]);
        let stack = fixture
            .stack
            .clone()
            .with_stdout("cargo metadata", &metadata.to_string());
        let mut reload = Reload::new(fixture.project(), &stack.runner()).unwrap();
        assert_eq!(reload.stubs, [module.join("tests/one.rs")]);
        let mut changes = |file: &str| {
            let before = reload.snapshot(fixture.project()).unwrap();
            fs::write(module.join(file), "fn f() {}").unwrap();
            reload.snapshot(fixture.project()).unwrap() != before
        };
        assert!(!changes("tests/one.rs"));
        assert!(changes("tests/fixtures/one.rs"));
        assert!(changes("src/tests/one.rs"));
    }

    #[test]
    fn test_only_dependencies_are_not_watched() {
        let fixture = Fixture::new();
        let mut metadata = module_metadata(fixture.project());
        let mut dependencies = Vec::new();
        let mut ids = Vec::new();
        for (id, kinds) in [
            ("normal", serde_json::json!([{"kind": null}])),
            ("build", serde_json::json!([{"kind": "build"}])),
            (
                "mixed",
                serde_json::json!([{"kind": "dev"}, {"kind": null}]),
            ),
            ("tests", serde_json::json!([{"kind": "dev"}])),
        ] {
            let directory = fixture.project().root.join("crates").join(id);
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("lib.rs"), "fn dependency() {}").unwrap();
            metadata["packages"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "id": id, "manifest_path": directory.join("Cargo.toml"), "source": null,
                }));
            dependencies.push(serde_json::json!({"pkg": id, "dep_kinds": kinds}));
            ids.push(id);
        }
        metadata["resolve"]["nodes"][0]["dependencies"] = serde_json::json!(ids);
        metadata["resolve"]["nodes"][0]["deps"] = serde_json::json!(dependencies);
        let stack = fixture
            .stack
            .clone()
            .with_stdout("cargo metadata", &metadata.to_string());
        let reload = Reload::new(fixture.project(), &stack.runner()).unwrap();
        let before = snapshot(&fixture.project().root, &reload.roots).unwrap();
        for id in ["normal", "build", "mixed"] {
            assert!(before.contains_key(
                &fixture
                    .project()
                    .root
                    .join("crates")
                    .join(id)
                    .join("lib.rs")
            ));
        }
        fs::write(
            fixture.project().root.join("crates/tests/lib.rs"),
            "fn test_edit() {}",
        )
        .unwrap();
        assert_eq!(
            before,
            snapshot(&fixture.project().root, &reload.roots).unwrap()
        );
    }

    #[test]
    fn deleting_directories_during_scans_does_not_stop_watching() {
        let fixture = Fixture::new();
        let reload = Reload::new(fixture.project(), &fixture.stack.runner()).unwrap();
        let temporary = fixture.project().module_sources().join("temporary");
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                for _ in 0..100 {
                    fs::create_dir_all(&temporary).unwrap();
                    fs::write(temporary.join("generated.rs"), "fn temporary() {}").unwrap();
                    fs::remove_dir_all(&temporary).unwrap();
                }
            });
            while !writer.is_finished() {
                snapshot(&fixture.project().root, &reload.roots).unwrap();
            }
            writer.join().unwrap();
        });
        assert!(!snapshot(&fixture.project().root, &reload.roots)
            .unwrap()
            .contains_key(&temporary.join("generated.rs")));
    }

    #[cfg(unix)]
    #[test]
    fn removing_symlinks_during_scans_does_not_stop_watching() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        let reload = Reload::new(fixture.project(), &fixture.stack.runner()).unwrap();
        let link = fixture.project().module_sources().join("temporary.rs");
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                for _ in 0..100 {
                    symlink("lib.rs", &link).unwrap();
                    fs::remove_file(&link).unwrap();
                }
            });
            while !writer.is_finished() {
                snapshot(&fixture.project().root, &reload.roots).unwrap();
            }
            writer.join().unwrap();
        });
        assert!(!snapshot(&fixture.project().root, &reload.roots)
            .unwrap()
            .contains_key(&link));
    }

    #[cfg(unix)]
    #[test]
    fn aliases_into_checkout_state_and_build_output_are_ignored() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        let root = &fixture.project().root;
        for output in [root.join(".lyracore/cache"), root.join("target/out")] {
            fs::create_dir_all(&output).unwrap();
            fs::write(output.join("generated.rs"), "fn generated() {}").unwrap();
        }
        symlink(
            root.join(".lyracore/cache"),
            root.join("module/src/state-alias"),
        )
        .unwrap();
        symlink(
            root.join("target/out"),
            root.join("module/src/output-alias"),
        )
        .unwrap();
        let reload = Reload::new(fixture.project(), &fixture.stack.runner()).unwrap();
        let before = snapshot(root, &reload.roots).unwrap();
        fs::write(
            root.join(".lyracore/cache/generated.rs"),
            "fn changed_state() {}",
        )
        .unwrap();
        fs::write(
            root.join("target/out/generated.rs"),
            "fn changed_output() {}",
        )
        .unwrap();
        assert_eq!(before, snapshot(root, &reload.roots).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn package_symlinks_follow_source_without_following_cycles_or_output_aliases() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        let external = TempDir::new().unwrap();
        fs::create_dir_all(external.path().join("src")).unwrap();
        fs::write(external.path().join("src/mod.rs"), "fn package() {}").unwrap();
        fs::create_dir_all(fixture.project().packages_dir()).unwrap();
        symlink(
            external.path(),
            fixture.project().packages_dir().join("linked"),
        )
        .unwrap();
        symlink(external.path(), external.path().join("src/cycle")).unwrap();
        symlink("loop", external.path().join("src/loop")).unwrap();
        let roots = source_roots(fixture.project());
        let before = snapshot(&fixture.project().root, &roots).unwrap();
        assert!(before.contains_key(&fixture.project().packages_dir().join("linked/src/mod.rs")));
        fs::create_dir_all(external.path().join("target")).unwrap();
        fs::write(external.path().join("target/generated.rs"), "A").unwrap();
        symlink(
            external.path().join("target"),
            external.path().join("output-alias"),
        )
        .unwrap();
        let with_alias = snapshot(&fixture.project().root, &roots).unwrap();
        fs::write(external.path().join("target/generated.rs"), "B").unwrap();
        assert_eq!(
            with_alias,
            snapshot(&fixture.project().root, &roots).unwrap()
        );
        source::freeze(fixture.project(), &with_alias, &[]).unwrap();
        let copy = source::root(fixture.project()).join("packages/linked/src/mod.rs");
        fs::write(external.path().join("src/mod.rs"), "fn changed() {}").unwrap();
        assert_eq!(fs::read_to_string(&copy).unwrap(), "fn package() {}");
        fs::remove_file(external.path().join("src/mod.rs")).unwrap();
        source::freeze(
            fixture.project(),
            &snapshot(&fixture.project().root, &roots).unwrap(),
            &[],
        )
        .unwrap();
        assert!(!copy.exists());
        assert_ne!(
            with_alias,
            snapshot(&fixture.project().root, &roots).unwrap()
        );
    }
}
