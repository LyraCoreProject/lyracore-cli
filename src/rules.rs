//! The native rules library: how a checkout builds it, how it gets to the Host, and how its schema
//! is read. The Host's side is in native-host/tests/life.md of LyraCore.
use crate::cmd::preflight::module_command;
use crate::http::HttpClient;
use crate::proc::{CommandSpec, ProcessRunner};
use crate::project::ProjectLayout;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::env::consts;
use std::fs::{self, File, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// `rules.so` or `rules.dylib`, the name that the Host looks for.
pub fn file_name() -> String {
    format!("rules.{}", consts::DLL_EXTENSION)
}

/// The target that the Host demands in a receipt.
fn platform() -> String {
    let system = if cfg!(target_os = "macos") {
        "apple-darwin"
    } else {
        "unknown-linux-gnu"
    };
    format!("{}-{system}", consts::ARCH)
}

pub(crate) fn build_command(project: &ProjectLayout) -> CommandSpec {
    module_command(project, "cargo")
        .arg("build")
        .arg("--locked")
        .arg("--release")
        .arg("--lib")
        .arg("-p")
        .arg(ProjectLayout::MODULE_PACKAGE)
        .arg(ProjectLayout::DEPLOY_FEATURES)
        .arg(NAME_FILES)
}

/// Makes Cargo name the files that it builds. The user's Cargo configuration can put them anywhere.
pub(crate) const NAME_FILES: &str = "--message-format=json-render-diagnostics";

/// Runs a Cargo build that has [`NAME_FILES`]. Returns the program or shared library of each target.
pub(crate) fn cargo_build(
    runner: &dyn ProcessRunner,
    command: &CommandSpec,
    targets: &[&str],
) -> Result<Vec<PathBuf>> {
    let messages = runner.run_streaming_stderr(command)?;
    let built: Vec<(String, PathBuf)> = messages
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|message| message["reason"] == "compiler-artifact")
        .filter_map(|artifact| {
            let mut files = artifact["filenames"].as_array()?.iter();
            let file = artifact["executable"].as_str().or_else(|| {
                files.find_map(|file| file.as_str().filter(|f| f.ends_with(consts::DLL_SUFFIX)))
            })?;
            // Older versions of Cargo write the hyphens of the Package into the name of its library.
            let name = artifact["target"]["name"].as_str()?.replace('-', "_");
            Some((name, file.into()))
        })
        .collect();
    targets
        .iter()
        .map(|target| {
            let name = target.replace('-', "_");
            let file = built.iter().rfind(|(built, _)| *built == name);
            file.map(|(_, file)| file.clone())
                .ok_or_else(|| Error::Process(format!("`{}` named no {target}", command.render())))
        })
        .collect()
}

/// Builds the rules of a checkout as a Realm runs them.
pub(crate) fn build(project: &ProjectLayout, runner: &dyn ProcessRunner) -> Result<PathBuf> {
    Ok(cargo_build(runner, &build_command(project), &["lyracore_module"])?.remove(0))
}

/// Where [`build_tuned`] leaves the library and the profile that it used.
pub(crate) const TUNED_DIR: &str = "target/release-rules";

/// The name that Cargo gives to the library.
pub(crate) fn cargo_name() -> String {
    format!("liblyracore_module{}", consts::DLL_SUFFIX)
}

/// Builds the rules twice: with counters, which `host` runs under a load, and then for what the counters
/// say. The script of the checkout knows the load. docs/releasing.md of LyraCore explains it.
pub(crate) fn build_tuned(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    host: &Path,
) -> Result<PathBuf> {
    let dir = project.root.join(TUNED_DIR);
    let library = dir.join(cargo_name());
    if library.exists() {
        fs::remove_file(&library)?;
    }
    runner.run_streaming(
        &module_command(project, "python3")
            .arg("scripts/build-release-rules.py")
            .arg(dir.to_string_lossy())
            .arg("--host")
            .arg(host.to_string_lossy()),
    )?;
    Ok(library)
}

/// Puts the rules of this project where its Host finds them. The digest names them in a publish.
pub(crate) fn prepare(project: &ProjectLayout, runner: &dyn ProcessRunner) -> Result<String> {
    // A publish needs this, and a build takes minutes.
    crate::token::native_owner(project)?;
    let Some(release) = project.release() else {
        return stage(project, &build(project, runner)?, "source", None);
    };
    let digest = release.check_rules()?;
    let version = &release.manifest.version;
    place(project, &release.rules(), &digest, version, None)?;
    Ok(digest)
}

pub(crate) fn file_digest(path: &Path) -> std::io::Result<String> {
    let mut hash = Sha256::new();
    let mut file = std::io::BufReader::with_capacity(1 << 20, File::open(path)?);
    std::io::copy(&mut file, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

/// Puts a library into a folder that its digest names.
pub(crate) fn stage(
    project: &ProjectLayout,
    library: &Path,
    version: &str,
    build: Option<&Value>,
) -> Result<String> {
    let digest = file_digest(library).map_err(|error| {
        Error::Process(format!(
            "cannot read the rules {}: {error}",
            library.display()
        ))
    })?;
    place(project, library, &digest, version, build)?;
    Ok(digest)
}

/// The same type as in the Host, native-host/src/native/publish.rs, so both read the same receipts.
#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Receipt {
    sha256: String,
    version: String,
    platform: String,
    abi: u32,
}

impl Receipt {
    fn new(digest: &str, version: &str) -> Self {
        Self {
            sha256: digest.into(),
            version: version.into(),
            platform: platform(),
            abi: 1,
        }
    }
}

/// Whether the Host takes the rules in `dir`: the same questions as it asks for a reload, which has the
/// strictest ones.
fn is_placed(dir: &Path, digest: &str) -> bool {
    let mine = |path: &Path, is_kind: fn(&fs::Metadata) -> bool, others: u32| {
        fs::symlink_metadata(path).is_ok_and(|found| {
            is_kind(&found)
                && found.uid() == rustix::process::geteuid().as_raw()
                && found.mode() & others == 0
        })
    };
    let (library, receipt) = (dir.join(file_name()), dir.join("receipt.json"));
    mine(dir, fs::Metadata::is_dir, 0o077)
        && mine(&library, fs::Metadata::is_file, 0o022)
        && mine(&receipt, fs::Metadata::is_file, 0o022)
        && fs::read(receipt)
            .ok()
            .and_then(|receipt| serde_json::from_slice::<Receipt>(&receipt).ok())
            .is_some_and(|found| {
                !found.version.is_empty() && found == Receipt::new(digest, &found.version)
            })
        && file_digest(&library).is_ok_and(|found| found == digest)
}

/// Creates the folder, and keeps it for one command until the handle closes.
fn lock(root: &Path) -> Result<File> {
    crate::project::create_private_dir(root)?;
    crate::project::restrict_state_dir(root)?;
    let folder = File::open(root)?;
    rustix::fs::flock(&folder, rustix::fs::FlockOperation::LockExclusive)
        .map_err(std::io::Error::from)?;
    Ok(folder)
}

/// Copies a library, unless a good copy is there. A database keeps the receipt of its rules, so a good
/// folder stays as it is. The Host never sees a half-written one.
fn place(
    project: &ProjectLayout,
    library: &Path,
    digest: &str,
    version: &str,
    build: Option<&Value>,
) -> Result<()> {
    let root = project.rules_dir();
    let folder = lock(&root)?;
    let place = root.join(digest);
    // Good rules that others can read need no new copy, and a copy can have another version.
    let _ = crate::project::restrict_state_dir(&place);
    if is_placed(&place, digest) {
        // `forget_unnamed` spares it until the publish names it.
        File::open(&place)?.set_modified(SystemTime::now())?;
        return Ok(());
    }
    let dir = tempfile::Builder::new()
        .prefix(".stage-")
        .tempdir_in(&root)?;
    crate::project::restrict_state_dir(dir.path())?;
    if let Some(build) = build {
        fs::write(
            dir.path().join("build.json"),
            serde_json::to_vec_pretty(build)?,
        )?;
    }
    let target = dir.path().join(file_name());
    // A filesystem that can share blocks between files does so here.
    fs::copy(library, &target).map_err(|error| {
        Error::Process(format!(
            "cannot copy the rules {} to {}: {error}",
            library.display(),
            root.display()
        ))
    })?;
    if file_digest(&target)? != digest {
        return Err(Error::Process(format!(
            "the rules {} changed during the copy. Nothing was published.",
            library.display()
        )));
    }
    fs::write(
        dir.path().join("receipt.json"),
        serde_json::to_vec(&Receipt::new(digest, version))?,
    )?;
    for file in fs::read_dir(dir.path())? {
        let file = File::open(file?.path())?;
        file.set_permissions(Permissions::from_mode(0o400))?;
        file.sync_all()?;
    }
    File::open(dir.path())?.sync_all()?;
    let damaged = tempfile::Builder::new()
        .prefix(".stage-")
        .tempdir_in(&root)?;
    // The Host refuses what is there, so a moment without it changes nothing.
    if fs::symlink_metadata(&place).is_ok() {
        fs::rename(&place, damaged.path().join("rules"))?;
    }
    fs::rename(dir.path(), &place)?;
    folder.sync_all()?;
    Ok(())
}

/// Moves the rules of an older `dev watch` to the others, while no Host runs. A Shard whose rules are
/// missing stays closed, so rules that the Host would refuse stay where they are.
pub(crate) fn take_over_dev_rules(project: &ProjectLayout) -> Result<()> {
    let (old, rules) = (
        project.state_dir.join("dev-native-rules"),
        project.rules_dir(),
    );
    crate::project::create_private_dir(&rules)?;
    if !old.is_dir() {
        return Ok(());
    }
    // One of the two can be a link to the other.
    let same = fs::canonicalize(&old)? == fs::canonicalize(&rules)?;
    let mut refused = Vec::new();
    for entry in fs::read_dir(&old)? {
        let entry = entry?;
        let place = rules.join(entry.file_name());
        // An older `dev watch` left folders that others can read.
        let _ = crate::project::restrict_state_dir(&entry.path());
        if !is_placed(&entry.path(), &entry.file_name().to_string_lossy()) {
            refused.push(entry.path().display().to_string());
            continue;
        }
        if same {
            continue;
        }
        // The Host used the old folder until now, so a database holds the receipt from there.
        if place.exists() {
            fs::remove_dir_all(&place)?;
        }
        fs::rename(entry.path(), place)?;
    }
    if !refused.is_empty() {
        eprintln!(
            "The Host cannot use these rules of an older `dev watch`, so they stay where they are:\n  {}\n\
             If the Realm starts, it does not need them, and you can delete them.",
            refused.join("\n  ")
        );
    } else if old.is_symlink() {
        fs::remove_file(old)?;
    } else if !same {
        fs::remove_dir(old)?;
    }
    Ok(())
}

/// How long another command can need between the copy of its library and its publish.
const UNNAMED: Duration = Duration::from_secs(600);

/// Runs `publish`, which makes a database run the rules `digest`. After it, each database of this folder
/// keeps the library that it runs and the one before it, and the others go.
pub(crate) fn replacing<T>(
    project: &ProjectLayout,
    server: &str,
    database: &str,
    digest: &str,
    publish: impl FnOnce() -> Result<T>,
) -> Result<T> {
    // A publish can fail after the Host stored the digest, so it is named before.
    name(project, server, database, digest, usize::MAX)?;
    let published = publish()?;
    let cleaned = name(project, server, database, digest, 2)
        .and_then(|named| forget_unnamed(&project.rules_dir(), &named));
    if let Err(error) = cleaned {
        eprintln!(
            "Old rules stay in {}: {error}",
            project.rules_dir().display()
        );
    }
    Ok(published)
}

/// The rules that each database can hold, the last ones first.
type Named = BTreeMap<String, Vec<String>>;
const NAMED: &str = "databases.json";

/// Notes that a database holds the rules `digest`, and at most `keep` rules in all.
fn name(
    project: &ProjectLayout,
    server: &str,
    database: &str,
    digest: &str,
    keep: usize,
) -> Result<Named> {
    let root = project.rules_dir();
    let _lock = lock(&root)?;
    let mut named = named(&root)?;
    let rules = named.entry(format!("{server}/{database}")).or_default();
    rules.retain(|other| other != digest);
    rules.insert(0, digest.into());
    rules.truncate(keep);
    let mut new = tempfile::NamedTempFile::new_in(&root)?;
    serde_json::to_writer_pretty(&mut new, &named)?;
    new.as_file().sync_all()?;
    new.persist(root.join(NAMED)).map_err(|error| error.error)?;
    Ok(named)
}

fn named(root: &Path) -> Result<Named> {
    let file = root.join(NAMED);
    match fs::read(&file) {
        Ok(text) => serde_json::from_slice(&text).map_err(|error| {
            Error::Process(format!(
                "cannot read {}: {error}. Delete it. Then the libraries that it names go after the next \
                 publish, except the new one.",
                file.display()
            ))
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Named::new()),
        Err(error) => Err(error.into()),
    }
}

/// The databases at `server` that this folder published to.
pub(crate) fn databases(project: &ProjectLayout, server: &str) -> Result<Vec<String>> {
    let named = named(&project.rules_dir())?;
    let here = named
        .keys()
        .filter_map(|place| place.strip_prefix(server)?.strip_prefix('/'));
    Ok(here.map(str::to_owned).collect())
}

/// Deletes the libraries that no database holds. The patches of `dev watch` are among them: a Host
/// that runs one has it open.
fn forget_unnamed(root: &Path, named: &Named) -> Result<()> {
    let _lock = lock(root)?;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let found = entry.metadata()?;
        let is_rules = found.is_dir() && name.len() == 64;
        let held = named.values().flatten().any(|digest| *digest == name);
        let age = found.modified()?.elapsed().unwrap_or_default();
        // A command that died left a `.stage-` folder. A living one has the lock.
        if name.starts_with(".stage-") || (is_rules && !held && age > UNNAMED) {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

/// What a publish changes in the tables of a database, if it closes the connections of clients.
struct ClosesConnections {
    changes: String,
    approval: String,
}

/// Asks the Host whether a database takes the rules `digest`. Changes nothing.
fn plan(
    http: &dyn HttpClient,
    token: &str,
    server: &str,
    database: &str,
    digest: &str,
) -> Result<Option<ClosesConnections>> {
    let url = format!("{server}/v1/database/{database}/pre_publish?host_type=Native&style=NoColor");
    let answer = match http.post_json(&url, Some(token), digest) {
        Ok(answer) => serde_json::from_str::<Value>(&answer)?,
        // A publish creates the database.
        Err(Error::Http(reason)) if reason.contains("answered HTTP 404") => return Ok(None),
        Err(error) => {
            let mut refusal = format!(
                "'{database}' does not take these rules, and it keeps its old ones: {error}"
            );
            if refusal.contains(TABLES_WITH_ROWS) {
                refusal.push_str(
                    "\nIf a Package with these tables left the build, put it back with `lyracore packages \
                     enable NAME`. Then `lyracore packages disable NAME` empties them, while the Realm runs.",
                );
            }
            return Err(Error::Process(refusal));
        }
    };
    if let Some(reason) = answer["ManualMigrate"]["reason"].as_str() {
        return Err(Error::Process(format!(
            "these rules do not fit the saved tables of '{database}', and it keeps its old ones.\n\
             {reason}"
        )));
    }
    let plan = &answer["AutoMigrate"];
    let (Some(breaks_clients), Some(approval)) =
        (plan["break_clients"].as_bool(), plan["token"].as_str())
    else {
        return Err(Error::Http(format!(
            "the Host sent no migration plan for '{database}', and it keeps its old rules."
        )));
    };
    Ok(breaks_clients.then(|| ClosesConnections {
        changes: plan["migrate_plan"].as_str().unwrap_or_default().into(),
        approval: approval.into(),
    }))
}

/// How the Host, native-host/src/native/publish.rs, starts the list `table (rows), table (rows)`.
pub(crate) const TABLES_WITH_ROWS: &str =
    "these tables have rows, and the new rules do not declare them: ";

/// The tables whose rows keep a database from taking the rules `digest`. Every other refusal is an error.
pub(crate) fn tables_with_rows(
    project: &ProjectLayout,
    http: &dyn HttpClient,
    server: &str,
    database: &str,
    digest: &str,
) -> Result<Vec<(String, u64)>> {
    let credential = crate::token::native_owner(project)?;
    let Err(error) = plan(http, credential.token(), server, database, digest) else {
        return Ok(Vec::new());
    };
    named_rows(&error.to_string()).ok_or(error)
}

fn named_rows(refusal: &str) -> Option<Vec<(String, u64)>> {
    let (_, tables) = refusal.split_once(TABLES_WITH_ROWS)?;
    let mut rows = Vec::new();
    for table in tables.lines().next()?.split(", ") {
        let (name, count) = table.strip_suffix(')')?.split_once(" (")?;
        rows.push((name.to_owned(), count.parse().ok()?));
    }
    rows.sort();
    Some(rows)
}

/// Asks every database whether it takes the rules, before the first one changes.
pub(crate) fn require_fit(
    project: &ProjectLayout,
    http: &dyn HttpClient,
    server: &str,
    databases: &[String],
    digest: &str,
) -> Result<()> {
    let credential = crate::token::native_owner(project)?;
    for database in databases {
        plan(http, credential.token(), server, database, digest)
            .map_err(|error| Error::Process(format!("{error}\nNothing was published.")))?;
    }
    Ok(())
}

/// Makes a database run the rules `digest`. The Host creates the database if it does not exist, and
/// refuses a change that would lose rows.
pub(crate) fn publish(
    project: &ProjectLayout,
    http: &dyn HttpClient,
    server: &str,
    database: &str,
    digest: &str,
) -> Result<()> {
    let credential = crate::token::native_owner(project)?;
    let token = credential.token();
    let mut url = format!("{server}/v1/database/{database}?host_type=Native");
    if let Some(plan) = plan(http, token, server, database, digest)? {
        println!("{}", plan.changes);
        url.push_str(&format!("&policy=BreakClients&token={}", plan.approval));
    }
    replacing(project, server, database, digest, || {
        http.publish_module(&url, token, digest.as_bytes())
    })
}

/// The program that writes the schema that the Module declares. The profile does not change it.
fn schema_command(project: &ProjectLayout, definition: &Path) -> CommandSpec {
    module_command(project, "cargo")
        .arg("run")
        .arg("--locked")
        .arg("-p")
        .arg(ProjectLayout::MODULE_PACKAGE)
        .arg("--example")
        .arg("native_schema")
        .arg(ProjectLayout::DEPLOY_FEATURES)
        .arg("--")
        .arg(definition.to_string_lossy())
}

/// Generates bindings from the schema of the checkout's Module. It needs no Host and no database.
/// The SpacetimeDB CLI refuses the same mistakes here as the Host in a publish, such as a wrong
/// `#[default]`.
pub(crate) fn generate(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    spacetime: &str,
    language: &str,
    options: &[&str],
    out_dir: &Path,
) -> Result<()> {
    crate::project::create_private_dir(&project.state_dir)?;
    let scratch = tempfile::Builder::new()
        .prefix("schema-")
        .tempdir_in(&project.state_dir)?;
    let definition = scratch.path().join("definition.json");
    // The SpacetimeDB CLI wants this folder even when it reads the schema from a file.
    std::fs::create_dir(scratch.path().join("spacetimedb"))?;
    runner.run_streaming(&schema_command(project, &definition))?;
    let mut command = CommandSpec::new(spacetime)
        .arg("generate")
        .arg("--lang")
        .arg(language)
        .arg("--module-def")
        .arg(definition.to_string_lossy())
        .arg("--out-dir")
        .arg(out_dir.to_string_lossy())
        // Ignore any spacetime.json above this folder; its generate entries could change the output.
        .arg("--no-config")
        .arg("-y")
        .cwd(scratch.path());
    for option in options {
        command = command.arg(*option);
    }
    runner.run_and_wait(&command)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::fake::FakeHttp;
    use crate::proc::fake::FakeStack;
    use serde_json::json;
    use tempfile::TempDir;

    const SERVER: &str = "http://127.0.0.1:3000";
    const DATABASE: &str = "http://127.0.0.1:3000/v1/database/lyracore?host_type=Native";

    fn checkout(tmp: &TempDir) -> ProjectLayout {
        fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        ProjectLayout::native_rules_for_test(tmp.path());
        let project = ProjectLayout::from_root(tmp.path()).unwrap();
        crate::token::keep_for_test(&project);
        project
    }

    #[test]
    fn a_checkout_builds_its_rules_and_stages_them_under_their_digest() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let stack = FakeStack::new();
        let digest = prepare(&project, &stack.runner()).unwrap();
        assert_eq!(
            stack.rendered()[0],
            "cargo build --locked --release --lib -p lyracore-module --features=debug_reducers \
             --message-format=json-render-diagnostics"
        );
        let image = project.rules_dir().join(&digest);
        assert_eq!(digest, format!("{:x}", Sha256::digest("rules")));
        assert_eq!(
            fs::read_to_string(image.join(file_name())).unwrap(),
            "rules"
        );
        let receipt: Value =
            serde_json::from_slice(&fs::read(image.join("receipt.json")).unwrap()).unwrap();
        assert_eq!(
            receipt,
            json!({"sha256": digest, "abi": 1, "version": "source", "platform": platform()})
        );
        // The Host refuses rules that another user could change.
        for path in [
            project.rules_dir(),
            image.join(file_name()),
            image.join("receipt.json"),
            image,
        ] {
            assert_eq!(fs::metadata(path).unwrap().mode() & 0o077, 0);
        }
    }

    #[test]
    fn a_link_in_place_of_the_older_rules_loses_nothing() {
        // Where the link leads, and whether other users could read the rules.
        for (separate, mode) in [(false, 0o700), (false, 0o755), (true, 0o700)] {
            let tmp = TempDir::new().unwrap();
            let project = checkout(&tmp);
            let library = tmp.path().join("library");
            fs::write(&library, "rules").unwrap();
            let digest = stage(&project, &library, "development", None).unwrap();
            let (rules, other) = (project.rules_dir(), tmp.path().join("other"));
            let old = project.state_dir.join("dev-native-rules");
            let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
            fs::set_permissions(rules.join(&digest), mode).unwrap();
            if separate {
                fs::rename(&rules, &other).unwrap();
                std::os::unix::fs::symlink(&other, &old).unwrap();
            } else {
                std::os::unix::fs::symlink(&rules, &old).unwrap();
            }

            for start in ["first", "second"] {
                take_over_dev_rules(&project).unwrap_or_else(|error| panic!("{start}: {error}"));
                assert!(is_placed(&rules.join(&digest), &digest), "{start}");
                assert!(!old.is_symlink(), "{start}");
            }
        }
    }

    #[test]
    fn rules_that_are_there_need_no_second_copy() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let library = tmp.path().join("rules");
        fs::write(&library, "rules").unwrap();
        let digest = stage(&project, &library, "0.2.0", None).unwrap();
        let receipt = project.rules_dir().join(&digest).join("receipt.json");
        let before = fs::read(&receipt).unwrap();
        // Nothing can write into this folder, so a copy would fail.
        fs::set_permissions(project.rules_dir(), Permissions::from_mode(0o500)).unwrap();
        let again = stage(&project, &library, "0.2.1", None);
        fs::set_permissions(project.rules_dir(), Permissions::from_mode(0o700)).unwrap();
        assert_eq!(again.unwrap(), digest);
        // A reload refuses a folder that others can read.
        let dir = receipt.parent().unwrap();
        fs::set_permissions(dir, Permissions::from_mode(0o755)).unwrap();
        assert!(!is_placed(dir, &digest));
        stage(&project, &library, "0.2.1", None).unwrap();
        assert!(is_placed(dir, &digest));
        // A database can hold the old receipt already.
        assert_eq!(fs::read(receipt).unwrap(), before);
    }

    #[test]
    fn a_database_keeps_the_rules_that_it_runs_and_the_ones_before() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let there = |digest: &String| project.rules_dir().join(digest).is_dir();
        let staged = |text: &str| {
            let library = tmp.path().join("rules");
            fs::write(&library, text).unwrap();
            stage(&project, &library, "0.2.0", None).unwrap()
        };
        let age = |digest: &String| {
            let folder = File::open(project.rules_dir().join(digest)).unwrap();
            let old = SystemTime::now() - 2 * UNNAMED;
            folder.set_modified(old).unwrap();
        };
        let publish = |database: &str, digest: &String, http: &FakeHttp| {
            publish(&project, http, "http://127.0.0.1:3000", database, digest)
        };
        let works = FakeHttp::new();
        let [first, second, third, other, failed, patch, new] =
            ["1", "2", "3", "other", "failed", "patch", "new"].map(staged);
        fs::create_dir(project.rules_dir().join(".stage-of-a-killed-command")).unwrap();
        publish("other", &other, &works).unwrap();
        publish("lyracore", &first, &works).unwrap();
        for digest in [&first, &second, &third, &other, &failed, &patch] {
            assert!(there(digest), "another command can still publish it");
            age(digest);
        }
        publish("other", &other, &works).unwrap();
        assert!([&first, &other, &new].into_iter().all(there));
        assert!(![&second, &third, &failed, &patch].into_iter().any(there));
        assert!(!project
            .rules_dir()
            .join(".stage-of-a-killed-command")
            .exists());

        // The Host can have stored rules whose publish fails.
        let [second, third, failed] = ["2", "3", "failed"].map(staged);
        publish("lyracore", &second, &works).unwrap();
        for digest in [&first, &second, &failed] {
            age(digest);
        }
        publish("lyracore", &failed, &FakeHttp::refusing("lyracore?", "no")).unwrap_err();
        assert!([&first, &second, &failed].into_iter().all(there));
        publish("lyracore", &third, &works).unwrap();
        assert!([&third, &failed, &other].into_iter().all(there));
        assert!(![&first, &second].into_iter().any(there));
    }

    #[test]
    fn a_damaged_folder_is_replaced() {
        type Damage = fn(&Path);
        let damages: [(&str, Damage); 8] = [
            ("other bytes", |dir| {
                fs::remove_file(dir.join(file_name())).unwrap();
                fs::write(dir.join(file_name()), "rule").unwrap();
            }),
            ("no library", |dir| {
                fs::remove_file(dir.join(file_name())).unwrap()
            }),
            ("no receipt", |dir| {
                fs::remove_file(dir.join("receipt.json")).unwrap()
            }),
            ("half a receipt", |dir| {
                fs::remove_file(dir.join("receipt.json")).unwrap();
                fs::write(dir.join("receipt.json"), "{\"sha256\":").unwrap();
            }),
            ("a receipt of other rules", |dir| {
                fs::remove_file(dir.join("receipt.json")).unwrap();
                let other = serde_json::to_vec(&Receipt::new("0", "0.2.0")).unwrap();
                fs::write(dir.join("receipt.json"), other).unwrap();
            }),
            ("a receipt that names a field twice", |dir| {
                let receipt = dir.join("receipt.json");
                let twice = fs::read_to_string(&receipt).unwrap();
                fs::remove_file(&receipt).unwrap();
                fs::write(receipt, twice.replacen('{', "{\"abi\":1,", 1)).unwrap();
            }),
            ("others can write", |dir| {
                fs::set_permissions(dir, Permissions::from_mode(0o722)).unwrap()
            }),
            ("a file", |dir| {
                fs::remove_dir_all(dir).unwrap();
                fs::write(dir, "").unwrap();
            }),
        ];
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let library = tmp.path().join("rules");
        fs::write(&library, "rules").unwrap();
        for (what, damage) in damages {
            let digest = stage(&project, &library, "0.2.0", None).unwrap();
            let dir = project.rules_dir().join(&digest);
            assert!(is_placed(&dir, &digest), "{what}");
            damage(&dir);
            assert!(!is_placed(&dir, &digest), "{what}");
            assert_eq!(stage(&project, &library, "0.2.0", None).unwrap(), digest);
            assert!(is_placed(&dir, &digest), "{what}");
        }
    }

    #[test]
    fn the_rules_come_from_where_the_users_cargo_puts_them() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let write = |file: &str, text: &str| {
            let path = tmp.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write(
            "Cargo.toml",
            "[workspace]\n[package]\nname = \"lyracore-module\"\nversion = \"0.0.0\"\n\
             edition = \"2021\"\n[lib]\ncrate-type = [\"cdylib\", \"rlib\"]\n\
             [features]\ndebug_reducers = []\n",
        );
        write(
            "Cargo.lock",
            "version = 3\n[[package]]\nname = \"lyracore-module\"\nversion = \"0.0.0\"\n",
        );
        write("src/lib.rs", "");
        write(
            ".cargo/config.toml",
            &format!("[build]\ntarget = \"{}\"\n", platform()),
        );
        let library = build(&project, &crate::proc::RealProcessRunner).unwrap();
        let folder = format!("{}/release", platform());
        assert!(library.parent().unwrap().ends_with(folder), "{library:?}");
        assert!(library.is_file());
    }

    #[test]
    fn a_release_without_its_rules_names_the_missing_file() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let missing = tmp.path().join("share/rules.so");
        let error = stage(&project, &missing, "0.2.0", None).unwrap_err();
        assert!(error.to_string().contains("share/rules.so"), "{error}");
        assert!(!project.rules_dir().exists());
    }

    #[test]
    fn only_a_refusal_for_rows_names_tables() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let ask = |refusal: &str| {
            let http = FakeHttp::refusing("/pre_publish?", refusal);
            tables_with_rows(&project, &http, SERVER, "lyracore", "digest")
        };
        let rows = |table: &str, rows| (table.to_string(), rows);
        assert_eq!(
            ask(&format!("{TABLES_WITH_ROWS}pkg_b (20), pkg_a (1)")).unwrap(),
            [rows("pkg_a", 1), rows("pkg_b", 20)]
        );
        for other in ["a column changed", &format!("{TABLES_WITH_ROWS}pkg_a")] {
            let error = ask(other).unwrap_err().to_string();
            assert!(error.contains(other), "{error}");
        }
        let fits = FakeHttp::new();
        assert!(
            tables_with_rows(&project, &fits, SERVER, "lyracore", "digest")
                .unwrap()
                .is_empty()
        );
    }

    fn planned(plan: &str) -> FakeHttp {
        FakeHttp::answering("/pre_publish?", &[plan.into()])
    }

    #[test]
    fn a_publish_approves_exactly_the_plan_that_closes_connections() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        for (breaks, url) in [
            (false, DATABASE.to_string()),
            (
                true,
                format!("{DATABASE}&policy=BreakClients&token=approved"),
            ),
        ] {
            let plan = json!({"AutoMigrate": {
                "migrate_plan": "add a column", "break_clients": breaks, "token": "approved"
            }});
            let http = planned(&plan.to_string());
            publish(&project, &http, SERVER, "lyracore", "digest").unwrap();
            assert_eq!(http.published(), [url]);
            assert!(http
                .requests()
                .iter()
                .all(|request| request.body == "digest"));
        }
    }

    #[test]
    fn rules_that_do_not_fit_the_tables_are_never_sent() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        for (answer, expected) in [
            (
                r#"{"ManualMigrate":{"reason":"a column changed its type"}}"#,
                "a column changed its type",
            ),
            (r#"{"AutoMigrate":{}}"#, "no migration plan"),
        ] {
            let http = planned(answer);
            let error = publish(&project, &http, SERVER, "lyracore", "digest").unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
            assert!(error.to_string().contains("'lyracore'"), "{error}");
            assert!(error.to_string().contains("keeps its old"), "{error}");
            assert!(http.published().is_empty());
        }
        let http = FakeHttp::refusing("/pre_publish?", "non-additive native migration");
        let error = publish(&project, &http, SERVER, "lyracore", "digest").unwrap_err();
        assert!(error.to_string().contains("non-additive"), "{error}");
        assert!(http.published().is_empty());
    }

    /// A Host without the database, which answers 404 to a plan and creates it in a publish.
    struct NewHost(FakeHttp);

    impl HttpClient for NewHost {
        fn post_json(&self, url: &str, _: Option<&str>, _: &str) -> Result<String> {
            Err(Error::Http(format!("{url} answered HTTP 404: not found")))
        }
        fn publish_module(&self, url: &str, bearer: &str, module: &[u8]) -> Result<()> {
            self.0.publish_module(url, bearer, module)
        }
    }

    #[test]
    fn a_database_that_does_not_exist_is_created() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let host = NewHost(FakeHttp::new());
        publish(&project, &host, SERVER, "lyracore", "digest").unwrap();
        assert_eq!(host.0.published(), [DATABASE]);
    }

    #[test]
    fn ambient_rust_flags_reach_neither_the_rules_nor_their_schema() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        for command in [
            build_command(&project),
            schema_command(&project, Path::new("definition.json")),
        ] {
            for variable in [
                "RUSTFLAGS",
                "CARGO_ENCODED_RUSTFLAGS",
                "CARGO_BUILD_RUSTFLAGS",
            ] {
                assert!(command.removes_env(variable), "{}", command.render());
            }
        }
    }
}
