//! `lyracore packages build` — regenerate the Datascript typings, typecheck against them, then run
//! every enabled Package's Datascripts, compile its Runtime Scripts, and validate what came out.
//!
//! Inventory comes first. Empty/source-free builds skip Bun and schema generation. Runtime-script-
//! only builds skip schema generation and Datascript typechecking. Existing artifacts still validate.
//! With Datascripts, the version gate and subsequent steps run in this order:
//!
//! 0. `bun --version` must match the checkout's exact pin. A hard failure, unlike `doctor`'s Bun
//!    check: `doctor` only reports drift on a machine that may never run Bun at all, but this
//!    command is about to run `bun install` and the locked `tsc` for real, against whatever `bun`
//!    is on PATH. Verifying first means a stale or missing Bun fails with the exact reinstall
//!    command instead of a confusing `bun install` or `tsc` error two steps later.
//! 1. `spacetime generate --lang typescript` extracts the schema that the Module declares and writes
//!    it to `datascripts/generated/`. Offline: it builds the module and reads it, and touches no
//!    database.
//! 2. `bun install --frozen-lockfile` installs exactly what `datascripts/bun.lock` records. Frozen,
//!    not merely locked: a build that silently resolved a newer dependency would typecheck against
//!    a library the next author does not have.
//! 3. Bun runs the locked, project-local TypeScript compiler with `--noEmit`. Nothing is emitted —
//!    the answer is the exit code.
//! 4. The Base Snapshot check. Skipped entirely when no enabled Package carries a Datascript — a
//!    checkout with no Datascripts builds exactly as it did before this step existed. Otherwise,
//!    `datascripts/generated/base-snapshot.json` must already exist, or the build fails fast with
//!    the exact `lyracore-importer --spell-snapshot` command to build one, rather than letting every
//!    Datascript fail with the same confusing "cannot read" one at a time.
//! 5. Every enabled Package runs the `.ts` files in `datascripts/src/<package>/`, then in its own
//!    `datascripts/` directory, in name order, each as a `bun run` subprocess. The library hashes
//!    `Bun.main`, the running process's own entry script, into the artifact's `source_hash`;
//!    importing the script into one host process instead would hash the host, not the script. The
//!    first script to fail stops the build: later scripts, and later Packages, never run.
//! 6. Every enabled Package with an immediate `.ts` or `.lua` file under
//!    `packages/<package>/scripts/` compiles its Runtime Scripts into one Script Artifact, again one
//!    `bun run` subprocess per Package. A source-built artifact is removed when its last source
//!    disappears. A prebuilt artifact stays available until its source-built replacement passes
//!    step 7, and is restored if compilation or validation fails. See [`super::script`] for the
//!    source-free prebuilt mode.
//! 7. `cargo run -p lyracore-package-delta --bin lyracore-delta-check` traces every enabled
//!    Package's generated artifacts TOGETHER, in one invocation, Package Deltas and Script
//!    Artifacts alike. A Claim Conflict and a Runtime Script collision are both BETWEEN Packages,
//!    so checking one artifact at a time could only ever prove that one artifact parses. This is
//!    the authoritative Rust-side check — the same trace `packages apply` runs before it writes to
//!    a Shard — so what a build just emitted is validated by the code that also decides whether it
//!    may apply, not by a second, looser implementation of the same rules.
//! 8. A Build Identity sidecar (`packages::identity`) is written next to each source-built artifact
//!    that just validated: every input it was built from, so `packages check`, `preflight` and CI
//!    can tell later whether it is still current. A source-free prebuilt Script Artifact has no
//!    local author inputs or sidecar; the authoritative checker still parses and traces it. The
//!    sidecar persists before its prebuilt predecessor retires. Before compilation, the old
//!    entries gain unique same-directory hard-link backups, so an in-process failure restores them
//!    without rewriting their contents. A process interruption may leave a named backup and an
//!    inconsistent candidate; the next build refuses that stale backup without changing either,
//!    and `packages check` refuses an uncertified candidate.
//!
//! Steps 1-3 and 5-7 STREAM to the terminal rather than being captured. `tsc` writes its
//! diagnostics to stdout, so a captured run surfaced an empty error and lost the file and line this
//! command promises; a Datascript's own thrown error and the validator's own conflict report are the
//! same kind of thing. Step 0 captures instead: a `--version` banner is one line, and the gate needs
//! to read it, not relay it. So does step 6's first call, which reads the Event Binding catalogue.
//!
//! Generating FIRST among the streamed steps is what gives the gate teeth. The typings are derived
//! from the Module every run, so a Datascript naming a column the Module renamed fails here, at
//! author time, rather than surviving into a Package Delta.
//!
//! TYPECHECKING BEFORE EMISSION is the same reasoning one step further: a Datascript that does not
//! typecheck should not run at all, so step 3 gates step 5 the same way step 1 gates step 3.
//! Validation runs LAST, after every Package has emitted, because a Claim Conflict can only be seen
//! once every artifact exists.
//!
//! WHY THE TYPINGS ARE NOT COMMITTED: they are a 400-file, 2 MB projection of the Module's schema. A
//! committed copy would put a large mechanical diff in every schema change and, worse, would be a
//! second source of truth that can disagree with the Module. `generated/` is git-ignored and this
//! command reproduces it. The Base Snapshot rides the same git-ignore rule for a different reason:
//! it is the OPERATOR's own client-derived data, not something to commit — see step 4.
//!
//! Bun is needed HERE and nowhere else. An Operator applying a prebuilt Package Delta runs no part
//! of this, which is why `doctor`'s Bun check is a warning rather than a launch blocker.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::cmd::doctor::{self, BunVersionCheck};
use crate::cmd::packages::{artifact, identity, script};
use crate::proc::{CommandSpec, ProcessRunner};
use crate::project::ProjectLayout;
use crate::rules;
use crate::{Error, Result};

/// Extract the Module schema as TypeScript.
///
/// The same deploy feature set `preflight` and `publish` build under, so the typings describe the
/// module that actually ships rather than a plain-build variant of it. Installed Packages need no
/// mention: `module/build.rs` compiles every enabled Package into the same Module, so their tables
/// are in the schema this reads.
pub(crate) fn generate_typings(project: &ProjectLayout, runner: &dyn ProcessRunner) -> Result<()> {
    let out_dir = project.datascript_types_dir();
    rules::generate(project, runner, "spacetime", "typescript", &[], &out_dir)
}

/// Install exactly what the lockfile records, and fail rather than update it.
pub fn install_command(project: &ProjectLayout) -> CommandSpec {
    CommandSpec::new("bun")
        .arg("install")
        .arg("--frozen-lockfile")
        .cwd(project.datascripts_dir())
}

/// The gate. `--noEmit`: this build produces typings and a verdict, never JavaScript.
pub fn typecheck_command(project: &ProjectLayout) -> CommandSpec {
    CommandSpec::new("bun")
        // Do not use `bun x tsc`: bunx may fall back to npm/global cache when the local binary is
        // absent, and TypeScript's node shebang may then require an unreported Node runtime.
        .arg("./node_modules/typescript/bin/tsc")
        .arg("--noEmit")
        .cwd(project.datascripts_dir())
}

/// Verify Bun before anything is installed or typechecked with it. Missing, mismatched, and
/// unparsable banners all take the exact wording `doctor`'s Bun check reports as a warning — this
/// caller's own wording is only "hard failure" versus "warning", not a second explanation.
fn verify_bun(project: &ProjectLayout, runner: &dyn ProcessRunner) -> Result<()> {
    let required = doctor::required_bun(project)?;
    let banner = runner
        .run_capturing_stderr(&CommandSpec::new("bun").arg("--version"))
        .ok();
    let install = doctor::bun_install_hint(required);
    match doctor::bun_version_check(banner.as_deref(), required) {
        BunVersionCheck::Pinned(_) => Ok(()),
        BunVersionCheck::Missing => Err(Error::PrerequisiteMissing(format!(
            "`bun` not found. `packages build` needs the pinned {} to install and typecheck \
             Datascripts; install it with `{install}`",
            required
        ))),
        BunVersionCheck::Mismatched(found) => Err(Error::PrerequisiteMissing(format!(
            "bun reports {found}, but this checkout's Datascript toolchain is pinned to {}. \
             `packages build` is not verified against a different Bun runtime; install the pinned \
             version with `{install}`",
            required
        ))),
        BunVersionCheck::Unparsable => Err(Error::PrerequisiteMissing(format!(
            "could not read a version from `bun --version`; expected exactly {}. Reinstall it \
             with `{install}`",
            required
        ))),
    }
}

// ---- Datascript emission and validation ----

/// Enabled Packages with entry scripts in either supported Datascript location.
pub(crate) fn packages_with_datascripts(project: &ProjectLayout) -> Result<Vec<String>> {
    let packages_dir = project.packages_dir();
    if !packages_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for entry in std::fs::read_dir(packages_dir)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if entry.path().is_dir() && !datascripts_of(project, &name)?.is_empty() {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// Legacy scripts run first, then Package-local scripts. Each directory sorts by file name.
fn datascripts_of(project: &ProjectLayout, package: &str) -> Result<Vec<PathBuf>> {
    let mut scripts = Vec::new();
    for dir in [
        project.datascripts_src_dir().join(package),
        project.packages_dir().join(package).join("datascripts"),
    ] {
        if !dir.is_dir() {
            continue;
        }
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            if path.is_file() && path.extension().is_some_and(|ext| ext == "ts") {
                entries.push(path);
            }
        }
        entries.sort();
        scripts.extend(entries);
    }
    Ok(scripts)
}

/// Extend Core's compiler options and includes with the enabled Package-local entry scripts.
fn typecheck_config(
    project: &ProjectLayout,
    packages: &[String],
) -> Result<Option<tempfile::NamedTempFile>> {
    let mut files = Vec::new();
    for package in packages {
        files.extend(
            datascripts_of(project, package)?
                .into_iter()
                .filter(|path| path.starts_with(project.packages_dir()))
                .map(|path| staged(project, &path)),
        );
    }
    if files.is_empty() {
        return Ok(None);
    }
    let mut config = tempfile::Builder::new()
        .prefix(".packages-tsconfig-")
        .suffix(".json")
        .tempfile_in(if project.release().is_some() {
            project.state_dir.clone()
        } else {
            project.datascripts_dir()
        })?;
    let mut value = serde_json::json!({
        "extends": project.datascripts_dir().join("tsconfig.json"),
        "files": files,
    });
    if project.release().is_some() {
        value["compilerOptions"] = serde_json::json!({
            "typeRoots": [project.datascripts_dir().join("node_modules/@types")],
        });
    }
    config.write_all(value.to_string().as_bytes())?;
    Ok(Some(config))
}

/// The Base Snapshot must exist before any Datascript runs — `lib/index.ts` throws a "cannot read"
/// error naming the same command if it does not, one script at a time. Failing here, once, before
/// the first `bun run`, gives the author the fix instead of a wall of identical errors.
fn verify_base_snapshot(project: &ProjectLayout, packages: &[String]) -> Result<()> {
    let snapshot = project.base_snapshot_file();
    if snapshot.is_file() {
        return Ok(());
    }
    Err(Error::PrerequisiteMissing(format!(
        "no Base Snapshot at {snapshot}. {n} enabled Package(s) carry a Datascript ({names}), and \
         a Datascript reads its base spell data only from it. Build one first, from the fetched vmangos SQLite snapshot and your 1.12.1 \
         client's Data/ directory:\n  \
         {importer_bin} --dump <vmangos SQLite from .import/vmangos/current.json> --dbc <client Data/ dir> --spell-snapshot {snapshot}\nNothing was run.",
        snapshot = snapshot.display(),
        n = packages.len(),
        names = packages.join(", "),
        importer_bin = project.importer_bin().display(),
    )))
}

/// One Datascript entry file, run as a SUBPROCESS. `LYRACORE_BASE_SNAPSHOT` and
/// `LYRACORE_PACKAGES_ROOT` are the two overrides `datascripts/lib/index.ts` reads; this checkout's
/// own layout is not their default by accident — `lyracore` may run from a checkout whose
/// `datascripts/` a Datascript's own path math would not otherwise find.
/// A Package Datascript imports `../../../datascripts/lib/`, which only a Source Checkout has
/// beside `packages/`. In a project folder the CLI runs a copy of each Package's `datascripts/`
/// next to a link to the Release's toolchain, under `.lyracore/datascript-stage/`.
fn stage_datascripts(project: &ProjectLayout, packages: &[String]) -> Result<()> {
    let Some(release) = project.release() else {
        return Ok(());
    };
    let stage = project.state_dir.join(DATASCRIPT_STAGE);
    if stage.exists() {
        std::fs::remove_dir_all(&stage)?;
    }
    std::fs::create_dir_all(&stage)?;
    std::os::unix::fs::symlink(
        release.datascripts_dir(),
        stage.join(ProjectLayout::DATASCRIPTS_DIR),
    )?;
    for package in packages {
        let source = project.packages_dir().join(package).join("datascripts");
        if source.is_dir() {
            crate::cmd::build::copy_tree(&source, &staged(project, &source))?;
        }
    }
    Ok(())
}

const DATASCRIPT_STAGE: &str = "datascript-stage";

/// Where `stage_datascripts` put a Package source file; the file itself in a Source Checkout.
fn staged(project: &ProjectLayout, path: &Path) -> PathBuf {
    match (project.release(), path.strip_prefix(&project.root)) {
        (Some(_), Ok(relative)) => project.state_dir.join(DATASCRIPT_STAGE).join(relative),
        _ => path.to_path_buf(),
    }
}

fn datascript_command(project: &ProjectLayout, script: &Path) -> CommandSpec {
    CommandSpec::new("bun")
        .arg("run")
        .arg(staged(project, script).to_string_lossy().to_string())
        .env(
            "LYRACORE_BASE_SNAPSHOT",
            project.base_snapshot_file().to_string_lossy().to_string(),
        )
        .env(
            "LYRACORE_PACKAGES_ROOT",
            project.packages_dir().to_string_lossy().to_string(),
        )
        .cwd(project.root.clone())
}

/// Run every enabled Package's Datascripts, fail-fast: the first script to throw stops the build
/// before any later script — in that Package or the next one — ever renders.
fn run_datascripts(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    packages: &[String],
) -> Result<()> {
    for package in packages {
        for script in datascripts_of(project, package)? {
            println!("running Datascript {} ({package})", script.display());
            runner
                .run_streaming(&datascript_command(project, &script))
                .map_err(|e| {
                    Error::Process(format!(
                        "Datascript {} ({package}) did not emit a Package Delta. Its own \
                         diagnostic is above — a script that throws writes nothing, so the \
                         Package's artifact is exactly what it was before this run.\n  ({e})",
                        script.display()
                    ))
                })?;
        }
    }
    Ok(())
}

/// The Rust-side authoritative check: every enabled Package's generated artifacts, of both kinds,
/// traced together in one `lyracore-delta-check` invocation. Discovered the same way `packages
/// apply` discovers them — a folder listing, not a re-parse by this command — so build-time
/// validation and apply-time preflight can never disagree about which files are in play.
///
/// Returns what it discovered and validated, so step 8 can write each artifact's Build Identity
/// without re-reading a tree this step just finished checking.
pub(crate) fn validate_generated_artifacts(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    transition: Option<&script::BuildArtifactTransition>,
) -> Result<artifact::Enabled> {
    let retiring = transition.map(script::BuildArtifactTransition::retiring);
    let enabled =
        artifact::read_enabled_except(&project.packages_dir(), retiring.as_deref().unwrap_or(&[]))?;
    if enabled.deltas.is_empty() && enabled.scripts.is_empty() {
        return Ok(enabled);
    }

    println!();
    println!(
        "checking {} generated Package Delta artifact(s) and {} Script Artifact(s)",
        enabled.deltas.len(),
        enabled.scripts.len()
    );
    let mut command = project.delta_check();
    for artifact in &enabled.deltas {
        command = command.arg(artifact.path.to_string_lossy().to_string());
    }
    for artifact in &enabled.scripts {
        command = command.arg(artifact.path.to_string_lossy().to_string());
    }

    runner.run_streaming(&command).map_err(|e| {
        Error::Process(format!(
            "the generated Package artifacts do not check out. The validator's own report is \
             above, naming the file and the exact claim or Runtime Script to fix.\n  ({e})"
        ))
    })?;
    Ok(enabled)
}

/// Run the authoritative core parser and tracer over prebuilt Script Artifacts.
///
/// This compiles only the pure Package Delta checker crate. It does not run Bun or build the
/// Module.
pub(crate) fn validate_script_artifacts(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    paths: &[PathBuf],
) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let mut command = project.delta_check();
    for path in paths {
        command = command.arg(path.to_string_lossy().to_string());
    }
    runner.run_streaming(&command).map_err(|e| {
        Error::Process(format!(
            "the Script Artifacts do not check out. The authoritative validator's report is \
             above, naming the malformed contract or conflicting Package.\n  ({e})"
        ))
    })
}

pub(super) struct Watch {
    cache: PathBuf,
    compiler: script::Compiler,
    pub(super) cold: bool,
}

impl Watch {
    pub(super) fn new(project: &ProjectLayout) -> Result<Self> {
        // Ctrl+C ends the command without a cleanup, so each start removes what the last one left.
        let cache = project.state_dir.join("package-watch");
        if cache.exists() {
            std::fs::remove_dir_all(&cache)?;
        }
        crate::project::create_private_dir(&cache)?;
        Ok(Self {
            cache,
            compiler: script::Compiler::default(),
            cold: project.release().is_some(),
        })
    }
}

fn prepare_toolchain(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    typecheck: bool,
    watch: Option<&Watch>,
    generate: bool,
) -> Result<()> {
    let datascripts = project.datascripts_dir();
    let required = if !typecheck {
        &["package.json", "bun.lock"][..]
    } else {
        &["package.json", "bun.lock", "tsconfig.json"][..]
    };
    let missing = required
        .iter()
        .copied()
        .filter(|name| !datascripts.join(name).is_file())
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return Err(Error::PrerequisiteMissing(format!(
            "the Datascript project at {} is incomplete (missing {}). `packages build` needs the \
             checked-in Bun project to compile enabled Package sources. Restore the missing \
             files from this checkout's branch.",
            datascripts.display(),
            missing.join(", ")
        )));
    }

    verify_bun(project, runner)?;

    // A Release carries its toolchain installed, with the typings of its own Module.
    if project.release().is_none() {
        if generate && typecheck {
            println!(
                "regenerating Module schema typings -> {}",
                project.datascript_types_dir().display()
            );
            generate_typings(project, runner).map_err(|e| {
                Error::Process(format!(
                    "could not extract the Module schema as TypeScript. This builds the Module and \
                     asks it for its schema — the same step `lyracore preflight` runs — so a module \
                     that does not compile fails here first. Nothing was typechecked.\n  ({e})"
                ))
            })?;
        }
        println!("installing the pinned Datascript dependencies (bun.lock)");
        runner
            .run_streaming(&install_command(project))
            .map_err(|e| {
                Error::Process(format!(
                    "`bun install --frozen-lockfile` failed in {}. The lockfile is the pin: if a \
                     dependency in package.json changed, run `bun install` there yourself and \
                     commit the updated bun.lock. Nothing was typechecked.\n  ({e})",
                    datascripts.display()
                ))
            })?;
    }
    if typecheck {
        let all = packages_with_datascripts(project)?;
        stage_datascripts(project, &all)?;
        let config = typecheck_config(project, &all)?;
        let mut typecheck = typecheck_command(project);
        if let Some(config) = &config {
            typecheck = typecheck
                .arg("--project")
                .arg(config.path().to_string_lossy().to_string());
        }
        if let Some(watch) = watch {
            typecheck = typecheck.arg("--incremental").arg("--tsBuildInfoFile").arg(
                watch
                    .cache
                    .join("datascripts.tsbuildinfo")
                    .to_string_lossy(),
            );
        }
        println!("typechecking the Datascripts against the regenerated typings");
        runner.run_streaming(&typecheck).map_err(|e| {
            Error::Process(format!(
                "the Datascripts do not typecheck against the current Module schema. This is the \
                 gate doing its job — the errors above name the file, line and column to fix. A \
                 column the Module renamed, retyped or removed shows up there.\n  ({e})"
            ))
        })?;

        println!();
        println!("Datascripts typecheck against the current Module schema.");
    }
    Ok(())
}

pub fn run(project: &ProjectLayout, runner: &dyn ProcessRunner) -> Result<()> {
    super::refuse_enabled_rust_in_release(project)?;
    script::refuse_stale_transition(project)?;
    let datascript_packages = packages_with_datascripts(project)?;
    let script_packages = script::packages_with_scripts(project)?;
    compile(
        project,
        runner,
        &datascript_packages,
        &script_packages,
        None,
        true,
    )
    .map(|_| ())
}

pub(super) fn compile(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    datascript_packages: &[String],
    script_packages: &[String],
    mut watch: Option<&mut Watch>,
    generate: bool,
) -> Result<artifact::Enabled> {
    let cold = watch.as_ref().is_some_and(|w| w.cold);
    let typecheck = !datascript_packages.is_empty()
        || (cold && !packages_with_datascripts(project)?.is_empty());
    let warm_scripts =
        cold && script_packages.is_empty() && !script::packages_with_scripts(project)?.is_empty();
    let before = watch.as_ref().map(|_| super::watch::scan(project));
    if typecheck || !script_packages.is_empty() || warm_scripts {
        prepare_toolchain(project, runner, typecheck, watch.as_deref(), generate)?;
    }
    if let Some(watch) = watch.as_deref_mut() {
        if warm_scripts {
            script::run_builds(project, runner, &[], Some(&mut watch.compiler))?;
        }
        watch.cold = false;
    }
    for path in script::remove_artifacts_without_sources(project)? {
        println!(
            "removed source-built Script Artifact with no Runtime Script sources: {}",
            path.display()
        );
    }
    if datascript_packages.is_empty() && script_packages.is_empty() {
        println!("no enabled Package sources to build.");
        return if project.packages_dir().is_dir() {
            validate_generated_artifacts(project, runner, None)
        } else {
            Ok(artifact::Enabled::default())
        };
    }

    if !datascript_packages.is_empty() {
        verify_base_snapshot(project, datascript_packages)?;

        println!();
        println!(
            "running Datascripts for {} enabled Package(s): {}",
            datascript_packages.len(),
            datascript_packages.join(", ")
        );
        run_datascripts(project, runner, datascript_packages)?;
    }

    let transition = script::BuildArtifactTransition::capture(project, script_packages)?;
    if !script_packages.is_empty() {
        println!();
        println!(
            "compiling Runtime Scripts for {} enabled Package(s): {}",
            script_packages.len(),
            script_packages.join(", ")
        );
        if let Err(error) = script::run_builds(
            project,
            runner,
            script_packages,
            watch.map(|w| &mut w.compiler),
        ) {
            transition.rollback()?;
            return Err(error);
        }
    }

    let enabled = match validate_generated_artifacts(project, runner, Some(&transition)) {
        Ok(enabled) => enabled,
        Err(error) => {
            transition.rollback()?;
            return Err(error);
        }
    };
    let compiled = enabled
        .scripts
        .iter()
        .filter(|script| script_packages.contains(&script.package))
        .map(|script| script.path.clone())
        .collect::<Vec<_>>();
    let identities = enabled
        .deltas
        .iter()
        .filter(|delta| datascript_packages.contains(&delta.package))
        .map(|delta| identity::render(project, delta))
        .collect::<Result<Vec<_>>>()
        .and_then(|deltas| Ok((deltas, identity::render_scripts(project, &compiled)?)));
    let (deltas, scripts) = match identities {
        Ok(identities) => identities,
        Err(error) => {
            transition.rollback()?;
            return Err(error);
        }
    };
    // This scan comes after the identities, so they cannot name a save that the build did not see.
    if before.is_some_and(|inputs| inputs != super::watch::scan(project)) {
        transition.rollback()?;
        return Err(Error::Process(
            "Package sources changed during the build. Building again.".into(),
        ));
    }
    for (path, text) in deltas {
        if let Err(error) = std::fs::write(path, text) {
            transition.rollback()?;
            return Err(error.into());
        }
    }
    transition.certify(&scripts)?;

    println!();
    println!("Package artifacts emitted and validated.");
    Ok(enabled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc::fake::FakeStack;
    use tempfile::TempDir;

    /// A checkout carrying the committed Datascript project.
    fn checkout(tmp: &TempDir) -> ProjectLayout {
        let root = tmp.path().join("checkout");
        std::fs::create_dir_all(root.join("datascripts/src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(
            root.join("datascripts/package.json"),
            r#"{"engines":{"bun":"1.3.7"}}"#,
        )
        .unwrap();
        std::fs::write(root.join("datascripts/bun.lock"), "{}\n").unwrap();
        std::fs::write(root.join("datascripts/tsconfig.json"), "{}\n").unwrap();
        ProjectLayout::from_root(&root).unwrap()
    }

    #[test]
    fn a_project_folder_runs_package_datascripts_against_the_releases_toolchain() {
        let tmp = TempDir::new().unwrap();
        let release = crate::release::tests::release(
            &tmp.path().join("release"),
            &crate::release::tests::manifest(),
        );
        let toolchain = release.datascripts_dir();
        std::fs::create_dir_all(toolchain.join("lib")).unwrap();
        std::fs::write(
            toolchain.join("package.json"),
            r#"{"engines":{"bun":"1.3.7"}}"#,
        )
        .unwrap();
        for file in ["bun.lock", "tsconfig.json", "lib/index.ts"] {
            std::fs::write(toolchain.join(file), "{}\n").unwrap();
        }
        let folder = crate::cmd::init::run(&tmp.path().join("realm"), Some(&release)).unwrap();
        let project = ProjectLayout::from_project_folder(&folder, release.clone()).unwrap();
        let source = project.packages_dir().join("welcome/datascripts");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(
            source.join("welcome.ts"),
            "import { run } from \"../../../datascripts/lib/index.ts\";\n",
        )
        .unwrap();
        let stack = FakeStack::new();

        prepare_toolchain(&project, &stack.runner(), true, None, true).unwrap();

        let rendered = stack.rendered();
        assert!(
            rendered
                .iter()
                .all(|call| !call.contains("generate") && !call.contains("bun install")),
            "{rendered:?}"
        );
        let stage = project.state_dir.join(DATASCRIPT_STAGE);
        let staged_script = stage.join("packages/welcome/datascripts/welcome.ts");
        assert_eq!(
            std::fs::read_to_string(&staged_script).unwrap(),
            std::fs::read_to_string(source.join("welcome.ts")).unwrap()
        );
        assert_eq!(
            stage
                .join("packages/welcome/datascripts/../../../datascripts/lib/index.ts")
                .canonicalize()
                .unwrap(),
            toolchain.join("lib/index.ts").canonicalize().unwrap()
        );
        let typecheck = rendered.iter().find(|call| call.contains("tsc")).unwrap();
        assert!(typecheck.contains("--project"), "{typecheck}");
        assert_eq!(
            datascript_command(&project, &source.join("welcome.ts")).args()[1],
            staged_script.to_string_lossy()
        );
        assert_eq!(
            project.delta_check().program(),
            release.delta_check_bin().to_string_lossy()
        );
    }

    /// Any enabled Package that carries no Datascript — the ordinary shape most Packages have.
    fn with_package(project: &ProjectLayout, name: &str) {
        std::fs::create_dir_all(project.packages_dir().join(name)).unwrap();
    }

    /// An enabled Package carrying one Datascript, at `datascripts/src/<package>/<script>.ts`.
    fn with_datascript(project: &ProjectLayout, package: &str, script: &str) {
        with_package(project, package);
        let src_dir = project.datascripts_src_dir().join(package);
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join(format!("{script}.ts")), "// a Datascript\n").unwrap();
    }

    fn with_local_datascript(project: &ProjectLayout, package: &str, script: &str) {
        let dir = project.packages_dir().join(package).join("datascripts");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{script}.ts")), "// a Datascript\n").unwrap();
    }

    fn with_base_snapshot(project: &ProjectLayout) {
        std::fs::create_dir_all(project.datascript_types_dir()).unwrap();
        std::fs::write(project.base_snapshot_file(), "{}\n").unwrap();
    }

    const ARTIFACT_HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// The artifact a Datascript's own `bun run` would have written. `FakeStack` records a `bun
    /// run` call but does not execute Bun, so a test that needs one on disk (to exercise step 6,
    /// the validator) writes it directly — the same way `packages/apply.rs`'s tests do.
    fn with_generated_artifact(project: &ProjectLayout, package: &str) {
        let dir = project.packages_dir().join(package).join("data/.generated");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("spell.json"),
            format!(
                r#"{{"version":1,"package":"{package}","source_hash":"{ARTIFACT_HASH}","claims":[{{"table":"game_spell","key":{{"spell_id":133}},"operation":"update","fields":{{"gcd_ms":{{"type":"u32","value":1500}}}}}}]}}"#
            ),
        )
        .unwrap();
    }

    #[test]
    fn an_empty_inventory_needs_no_toolchain_or_datascript_project() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        let project = ProjectLayout::from_root(tmp.path()).unwrap();
        let stack = FakeStack::new()
            .fail_on("bun", "unavailable")
            .fail_on("spacetime", "unavailable");
        run(&project, &stack.runner()).unwrap();
        assert!(stack.rendered().is_empty());
    }

    #[test]
    fn a_build_verifies_bun_generates_typings_installs_the_lockfile_then_typechecks_in_that_order()
    {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_datascript(&project, "example", "main");
        with_base_snapshot(&project);
        with_generated_artifact(&project, "example");
        let stack = FakeStack::new();

        run(&project, &stack.runner()).unwrap();

        let calls = stack.rendered();
        assert_eq!(calls.len(), 7, "{calls:?}");
        assert!(calls[0].starts_with("bun --version"), "{calls:?}");
        assert!(calls[1].contains("--example native_schema"), "{calls:?}");
        assert!(calls[2].contains("spacetime generate"), "{calls:?}");
        assert!(calls[2].contains("--lang typescript"), "{calls:?}");
        assert!(
            calls[3].contains("bun install --frozen-lockfile"),
            "{calls:?}"
        );
        assert_eq!(
            calls[4], "bun ./node_modules/typescript/bin/tsc --noEmit",
            "{calls:?}"
        );
    }

    #[test]
    fn the_typings_are_generated_into_the_stable_author_facing_location() {
        // Datascripts import from this path by name. Moving it silently would break every one.
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);

        let stack = FakeStack::new();
        generate_typings(&project, &stack.runner()).unwrap();
        let rendered = stack.rendered().join("\n");

        assert!(rendered.contains("datascripts/generated"), "{rendered}");
        assert!(rendered.contains("--no-config"), "{rendered}");
        // The deploy feature set, so the typings describe the module that actually publishes.
        assert!(
            rendered.contains(ProjectLayout::DEPLOY_FEATURES),
            "{rendered}"
        );
    }

    #[test]
    fn bun_runs_inside_the_datascript_project_not_the_callers_directory() {
        // `lyracore` runs from any subdirectory of a checkout; a bun that inherited the caller's
        // cwd would read whatever package.json happened to be above it.
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);

        for cmd in [install_command(&project), typecheck_command(&project)] {
            assert_eq!(cmd.cwd_value(), Some(project.datascripts_dir().as_path()));
        }
    }

    #[test]
    fn a_failed_typegen_stops_before_anything_is_typechecked() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_datascript(&project, "example", "main");
        with_base_snapshot(&project);
        with_generated_artifact(&project, "example");
        let stack = FakeStack::new().fail_on("spacetime generate", "the module does not compile");

        let error = run(&project, &stack.runner()).unwrap_err();

        assert!(error.to_string().contains("Module schema"), "{error}");
        for call in stack.rendered() {
            assert!(!call.contains("tsc"), "{call}");
        }
    }

    #[test]
    fn a_lockfile_that_no_longer_matches_package_json_fails_with_the_fix() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_datascript(&project, "example", "main");
        with_base_snapshot(&project);
        with_generated_artifact(&project, "example");
        let stack = FakeStack::new().fail_on("bun install", "lockfile had changes");

        let error = run(&project, &stack.runner()).unwrap_err();

        // The author is holding a lockfile that does not match; the exact command is the one
        // thing they need, and `packages build` deliberately does not run it for them.
        assert!(error.to_string().contains("commit the"), "{error}");
        assert!(error.to_string().contains("bun.lock"), "{error}");
        for call in stack.rendered() {
            assert!(!call.contains("tsc"), "{call}");
        }
    }

    #[test]
    fn a_datascript_naming_a_renamed_column_fails_the_build() {
        // The acceptance behaviour, at this seam: whatever `tsc` refuses, `packages build` refuses.
        // `tsc`'s own diagnostics reach the terminal directly — it writes them to stdout, and this
        // step streams — so the error here supplies the reading, not a copy of the transcript.
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_datascript(&project, "example", "main");
        with_base_snapshot(&project);
        with_generated_artifact(&project, "example");
        let stack = FakeStack::new().fail_on("tsc", "exit status 1");

        let error = run(&project, &stack.runner()).unwrap_err();

        assert!(error.to_string().contains("do not typecheck"), "{error}");
        assert!(error.to_string().contains("errors above"), "{error}");
    }

    #[test]
    fn a_checkout_without_the_datascript_project_is_an_operational_failure() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("bare");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        let project = ProjectLayout::from_root(&root).unwrap();
        with_datascript(&project, "example", "main");
        let stack = FakeStack::new();

        let error = run(&project, &stack.runner()).unwrap_err();

        assert_eq!(error.exit_code(), crate::error::EXIT_FAILURE, "{error}");
        assert!(error.to_string().contains("package.json"), "{error}");
        assert!(error.to_string().contains("bun.lock"), "{error}");
        assert!(error.to_string().contains("tsconfig.json"), "{error}");
        assert!(stack.rendered().is_empty(), "{error}");
    }

    #[test]
    fn every_required_datascript_project_file_is_checked_before_typegen() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_datascript(&project, "example", "main");
        with_base_snapshot(&project);
        with_generated_artifact(&project, "example");
        std::fs::remove_file(project.datascripts_dir().join("tsconfig.json")).unwrap();
        let stack = FakeStack::new();

        let error = run(&project, &stack.runner()).unwrap_err();

        assert!(error.to_string().contains("tsconfig.json"), "{error}");
        assert!(stack.rendered().is_empty(), "{error}");
    }

    // ---- the Bun version gate ----

    #[test]
    fn a_missing_bun_fails_before_anything_is_generated_or_installed() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_datascript(&project, "example", "main");
        with_base_snapshot(&project);
        with_generated_artifact(&project, "example");
        let stack = FakeStack::new().fail_on("bun --version", "command not found");

        let error = run(&project, &stack.runner()).unwrap_err();

        assert_eq!(error.exit_code(), crate::error::EXIT_FAILURE, "{error}");
        assert!(error.to_string().contains("bun-v1.3.7"), "{error}");
        assert!(stack.rendered().iter().all(|call| call == "bun --version"));
    }

    #[test]
    fn a_bun_older_than_the_pin_fails_the_build() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_datascript(&project, "example", "main");
        with_base_snapshot(&project);
        with_generated_artifact(&project, "example");
        let stack = FakeStack::new().with_stdout("bun --version", "1.3.6");

        let error = run(&project, &stack.runner()).unwrap_err();

        assert!(error.to_string().contains("1.3.7"), "{error}");
        for call in stack.rendered() {
            assert!(!call.contains("spacetime generate"), "{call}");
        }
    }

    #[test]
    fn a_bun_newer_than_the_pin_also_fails_the_build() {
        // The pin is exact, not a floor: a Datascript's typecheck is only verified against 1.3.7.
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_datascript(&project, "example", "main");
        with_base_snapshot(&project);
        with_generated_artifact(&project, "example");
        let stack = FakeStack::new().with_stdout("bun --version", "1.4.0");

        let error = run(&project, &stack.runner()).unwrap_err();

        assert!(error.to_string().contains("bun-v1.3.7"), "{error}");
    }

    #[test]
    fn a_malformed_bun_banner_fails_the_build_rather_than_guessing() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_datascript(&project, "example", "main");
        with_base_snapshot(&project);
        with_generated_artifact(&project, "example");
        let stack = FakeStack::new().with_stdout("bun --version", "bun 1.3.7");

        let error = run(&project, &stack.runner()).unwrap_err();

        assert!(
            error.to_string().contains("could not read a version"),
            "{error}"
        );
        assert!(error.to_string().contains("bun-v1.3.7"), "{error}");
    }

    #[test]
    fn the_pinned_bun_lets_the_build_proceed() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_datascript(&project, "example", "main");
        with_base_snapshot(&project);
        with_generated_artifact(&project, "example");
        let stack = FakeStack::new().with_stdout("bun --version", "1.3.7");

        run(&project, &stack.runner()).unwrap();
    }

    #[test]
    fn the_build_never_publishes_and_never_touches_a_database() {
        // `packages build` is author-time only: it produces typings and a verdict, nothing else —
        // true with a plain build and true once Datascripts are running and being validated too.
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_datascript(&project, "fire_nova", "spells");
        with_base_snapshot(&project);
        with_generated_artifact(&project, "fire_nova");
        let stack = FakeStack::new();

        run(&project, &stack.runner()).unwrap();

        assert!(
            stack.rendered().iter().any(|c| c.contains("bun run")),
            "the Datascript stages must actually have run: {:?}",
            stack.rendered()
        );
        for call in stack.rendered() {
            assert!(!call.contains("spacetime publish"), "{call}");
            assert!(!call.contains("spacetime call"), "{call}");
            assert!(!call.contains("spacetime sql"), "{call}");
        }
    }

    // ---- Datascript emission and validation ----

    #[test]
    fn enabled_packages_run_legacy_and_local_datascripts_in_order() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_datascript(&project, "greeter", "legacy");
        with_local_datascript(&project, "greeter", "welcome");
        with_local_datascript(&project, "disabled", "unused");
        std::fs::create_dir_all(project.packages_disabled_dir()).unwrap();
        std::fs::rename(
            project.packages_dir().join("disabled"),
            project.packages_disabled_dir().join("disabled"),
        )
        .unwrap();
        with_base_snapshot(&project);
        with_generated_artifact(&project, "greeter");
        let stack = FakeStack::new();

        run(&project, &stack.runner()).unwrap();

        let scripts: Vec<String> = stack
            .rendered()
            .into_iter()
            .filter(|call| call.starts_with("bun run"))
            .collect();
        assert_eq!(scripts.len(), 2, "{scripts:?}");
        assert!(
            scripts[0].ends_with("datascripts/src/greeter/legacy.ts"),
            "{scripts:?}"
        );
        assert!(
            scripts[1].ends_with("packages/greeter/datascripts/welcome.ts"),
            "{scripts:?}"
        );
        assert!(project
            .packages_dir()
            .join("greeter/data/.generated/spell.identity")
            .is_file());
    }

    #[test]
    fn local_datascripts_require_a_base_snapshot_before_emission() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_local_datascript(&project, "greeter", "welcome");
        let stack = FakeStack::new();

        let error = run(&project, &stack.runner()).unwrap_err();

        assert!(error.to_string().contains("no Base Snapshot"), "{error}");
        assert!(stack
            .rendered()
            .iter()
            .all(|call| !call.starts_with("bun run")));
    }

    #[test]
    fn a_local_datascript_type_error_stops_before_emission() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_local_datascript(&project, "greeter", "welcome");
        with_base_snapshot(&project);
        let stack = FakeStack::new().fail_on("tsc", "welcome.ts does not typecheck");

        let error = run(&project, &stack.runner()).unwrap_err();

        assert!(error.to_string().contains("do not typecheck"), "{error}");
        let calls = stack.rendered();
        assert!(
            calls.iter().any(|call| call.contains("--project")),
            "{calls:?}"
        );
        assert!(
            calls.iter().all(|call| !call.starts_with("bun run")),
            "{calls:?}"
        );
        assert!(std::fs::read_dir(project.datascripts_dir())
            .unwrap()
            .all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".packages-tsconfig-")
            }));
    }

    #[test]
    fn a_build_typegens_installs_typechecks_emits_then_validates_in_that_order() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_datascript(&project, "fire_nova", "spells");
        with_base_snapshot(&project);
        with_generated_artifact(&project, "fire_nova");
        let stack = FakeStack::new();

        run(&project, &stack.runner()).unwrap();

        let calls = stack.rendered();
        assert_eq!(calls.len(), 7, "{calls:?}");
        assert!(calls[0].starts_with("bun --version"), "{calls:?}");
        assert!(calls[1].contains("--example native_schema"), "{calls:?}");
        assert!(calls[2].contains("spacetime generate"), "{calls:?}");
        assert!(
            calls[3].contains("bun install --frozen-lockfile"),
            "{calls:?}"
        );
        assert!(
            calls[4].starts_with("bun ./node_modules/typescript/bin/tsc"),
            "{calls:?}"
        );
        assert!(calls[5].starts_with("bun run"), "{calls:?}");
        assert!(calls[5].contains("fire_nova/spells.ts"), "{calls:?}");
        assert!(calls[6].contains("cargo run"), "{calls:?}");
        assert!(calls[6].contains("lyracore-package-delta"), "{calls:?}");
        assert!(calls[6].contains("lyracore-delta-check"), "{calls:?}");
        assert!(
            calls[6].contains("fire_nova/data/.generated/spell.json"),
            "{calls:?}"
        );
    }

    #[test]
    fn a_successful_build_writes_a_build_identity_sidecar_next_to_each_validated_artifact() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_datascript(&project, "fire_nova", "spells");
        with_base_snapshot(&project);
        with_generated_artifact(&project, "fire_nova");
        let stack = FakeStack::new();

        run(&project, &stack.runner()).unwrap();

        let sidecar = project
            .packages_dir()
            .join("fire_nova/data/.generated")
            .join(crate::cmd::packages::identity::IDENTITY_FILE);
        assert!(sidecar.is_file(), "no sidecar written next to the artifact");
        let artifacts = artifact::read_enabled(&project.packages_dir())
            .unwrap()
            .deltas;
        let identity = crate::cmd::packages::identity::Identity::parse(
            &std::fs::read_to_string(&sidecar).unwrap(),
            &sidecar,
        )
        .unwrap();
        assert_eq!(identity.artifact_hash, artifacts[0].artifact_hash);
    }

    #[test]
    fn a_validator_failure_writes_no_identity_sidecar() {
        // The invariant the ordering exists for: a sidecar must never describe an artifact this
        // build itself would have refused.
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_datascript(&project, "fire_nova", "spells");
        with_base_snapshot(&project);
        with_generated_artifact(&project, "fire_nova");
        let stack = FakeStack::new().fail_on(
            "lyracore-delta-check",
            "1 claim conflict(s) between the named Packages",
        );

        assert!(run(&project, &stack.runner()).is_err());

        let sidecar = project
            .packages_dir()
            .join("fire_nova/data/.generated")
            .join(crate::cmd::packages::identity::IDENTITY_FILE);
        assert!(
            !sidecar.exists(),
            "a failed validation must write no sidecar"
        );
    }

    #[test]
    fn the_datascript_subprocess_carries_the_base_snapshot_and_packages_root_overrides() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_datascript(&project, "fire_nova", "spells");
        with_base_snapshot(&project);
        with_generated_artifact(&project, "fire_nova");
        let stack = FakeStack::new();

        run(&project, &stack.runner()).unwrap();

        let run_call = stack
            .calls()
            .into_iter()
            .find_map(|call| match call {
                crate::proc::fake::Call::Stream(spec) if spec.render().starts_with("bun run") => {
                    Some(spec)
                }
                _ => None,
            })
            .expect("the Datascript ran");
        assert_eq!(
            run_call.env_value("LYRACORE_BASE_SNAPSHOT"),
            Some(project.base_snapshot_file().to_string_lossy().as_ref())
        );
        assert_eq!(
            run_call.env_value("LYRACORE_PACKAGES_ROOT"),
            Some(project.packages_dir().to_string_lossy().as_ref())
        );
    }

    // ---- Runtime Scripts ----

    /// An enabled Package carrying one Runtime Script source, and the Script Artifact its build
    /// writes. `FakeStack` records the `bun run` but does not execute Bun, so the artifact is put
    /// on disk directly — the same way the Datascript tests supply theirs.
    fn with_runtime_script(project: &ProjectLayout, package: &str) {
        with_package(project, package);
        let scripts = project.package_scripts_dir(package);
        std::fs::create_dir_all(&scripts).unwrap();
        std::fs::write(
            scripts.join("greet.ts"),
            "// @event on_login\n// @id 100200\n",
        )
        .unwrap();
        std::fs::create_dir_all(project.runtime_scripts_dir()).unwrap();
        std::fs::write(project.script_builder_file(), "// the builder\n").unwrap();

        let dir = project.packages_dir().join(package).join("data/.generated");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{package}.script.json")),
            concat!(
                r#"{"kind":"script","version":1,"package":"fire_nova","#,
                r#""source_hash":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","#,
                r#""scripts":[]}"#,
            ),
        )
        .unwrap();
    }

    #[test]
    fn a_package_shipping_only_runtime_scripts_still_compiles_and_validates_them() {
        // No Datascript anywhere, so no Base Snapshot and no `datascripts/src/` folder: the
        // Runtime Script half must not be gated on the Datascript half.
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_runtime_script(&project, "fire_nova");
        let stack = FakeStack::new().with_stdout("--print-events", "on_login\n");

        run(&project, &stack.runner()).unwrap();

        let calls = stack.rendered();
        assert!(!calls
            .iter()
            .any(|call| call.contains("spacetime generate") || call.contains("tsc")));
        assert_eq!(calls.len(), 5, "{calls:?}");
        assert!(calls[2].contains("--print-events"), "{calls:?}");
        assert!(calls[3].contains("build-scripts.ts"), "{calls:?}");
        assert!(calls[3].ends_with("fire_nova"), "{calls:?}");
        assert!(calls[4].contains("lyracore-delta-check"), "{calls:?}");
        assert!(
            calls[4].contains("fire_nova/data/.generated/fire_nova.script.json"),
            "{calls:?}"
        );
    }

    #[test]
    fn a_build_accepts_the_checkouts_bun_pin() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_runtime_script(&project, "fire_nova");
        std::fs::write(
            project.datascripts_dir().join("package.json"),
            r#"{"engines":{"bun":"1.4.3"}}"#,
        )
        .unwrap();
        let stack = FakeStack::new()
            .with_stdout("bun --version", "1.4.3\n")
            .with_stdout("--print-events", "on_login\n");

        run(&project, &stack.runner()).unwrap();
        super::super::check::run(&project, &stack.runner()).unwrap();
    }

    #[test]
    fn an_invalid_bun_pin_fails_before_running_any_tools() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_runtime_script(&project, "fire_nova");
        std::fs::write(
            project.datascripts_dir().join("package.json"),
            r#"{"engines":{"bun":"^1.4.3"}}"#,
        )
        .unwrap();
        let stack = FakeStack::new();
        let error = run(&project, &stack.runner()).unwrap_err();
        assert!(error.to_string().contains("engines.bun"), "{error}");
        assert!(stack.rendered().is_empty());
    }

    #[test]
    fn a_rebuild_refreshes_stale_script_toolchain_and_lockfile_identities() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_runtime_script(&project, "fire_nova");
        let stack = FakeStack::new().with_stdout("--print-events", "on_login\n");
        run(&project, &stack.runner()).unwrap();
        std::fs::write(
            project.datascripts_dir().join("package.json"),
            r#"{"engines":{"bun":"1.4.3"}}"#,
        )
        .unwrap();
        std::fs::write(project.script_builder_file(), "// changed builder\n").unwrap();
        std::fs::write(
            project.datascripts_dir().join("bun.lock"),
            "changed lockfile",
        )
        .unwrap();

        let error = super::super::check::run(&project, &stack.runner()).unwrap_err();
        assert!(error.to_string().contains("toolchain"), "{error}");
        assert!(error.to_string().contains("bun.lock"), "{error}");
        assert!(error.to_string().contains("Bun version"), "{error}");

        let stack = FakeStack::new()
            .with_stdout("bun --version", "1.4.3")
            .with_stdout("--print-events", "on_login\n");
        run(&project, &stack.runner()).unwrap();
        super::super::check::run(&project, &stack.runner()).unwrap();
    }

    #[test]
    fn a_validated_script_artifact_gets_its_own_build_identity_sidecar() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_runtime_script(&project, "fire_nova");
        let stack = FakeStack::new().with_stdout("--print-events", "on_login\n");

        run(&project, &stack.runner()).unwrap();

        let sidecar = project
            .packages_dir()
            .join("fire_nova/data/.generated")
            .join(identity::SCRIPT_IDENTITY_FILE);
        assert!(sidecar.is_file(), "no Script Artifact sidecar was written");
    }

    #[test]
    fn removing_the_last_script_source_retires_the_artifact_and_check_stays_clean() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_runtime_script(&project, "fire_nova");
        let stack = FakeStack::new().with_stdout("--print-events", "on_login\n");

        run(&project, &stack.runner()).unwrap();
        let generated = project.packages_dir().join("fire_nova/data/.generated");
        assert!(generated.join("fire_nova.script.json").is_file());
        assert!(generated.join(identity::SCRIPT_IDENTITY_FILE).is_file());

        std::fs::remove_dir_all(project.package_scripts_dir("fire_nova")).unwrap();
        run(&project, &stack.runner()).unwrap();

        assert!(!generated.join("fire_nova.script.json").exists());
        assert!(!generated.join(identity::SCRIPT_IDENTITY_FILE).exists());
        super::super::check::run(&project, &stack.runner()).unwrap();
        let enabled = artifact::read_enabled(&project.packages_dir()).unwrap();
        assert!(
            enabled.scripts.is_empty(),
            "a later apply must see no old Lua"
        );
    }

    #[test]
    fn a_source_free_prebuilt_script_artifact_survives_build_and_passes_check() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_package(&project, "playerbots");
        let generated = project.packages_dir().join("playerbots/data/.generated");
        std::fs::create_dir_all(&generated).unwrap();
        let artifact = generated.join("personality.json");
        std::fs::write(
            &artifact,
            concat!(
                r#"{"kind":"script","version":1,"package":"playerbots","#,
                r#""source_hash":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","#,
                r#""scripts":[]}"#,
            ),
        )
        .unwrap();
        let stack = FakeStack::new()
            .fail_on("bun", "unavailable")
            .fail_on("spacetime", "unavailable");

        run(&project, &stack.runner()).unwrap();
        super::super::check::run(&project, &stack.runner()).unwrap();

        assert!(artifact.is_file());
        assert!(!generated.join(identity::SCRIPT_IDENTITY_FILE).exists());
    }

    #[test]
    fn a_refused_runtime_script_stops_the_build_and_writes_no_sidecar() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_runtime_script(&project, "fire_nova");
        let stack = FakeStack::new()
            .with_stdout("--print-events", "on_login\n")
            .fail_on("build-scripts.ts", "unknown @event");

        let error = run(&project, &stack.runner()).unwrap_err();

        assert!(error.to_string().contains("fire_nova"), "{error}");
        assert!(
            !project
                .packages_dir()
                .join("fire_nova/data/.generated")
                .join(identity::SCRIPT_IDENTITY_FILE)
                .exists(),
            "a refused build must write no sidecar"
        );
    }

    #[test]
    fn a_build_with_no_datascript_anywhere_stays_exactly_as_it_was() {
        // Packages without Datascripts must keep building — the emission and validation stages do
        // not exist for a checkout that never uses them.
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_package(&project, "example"); // a Rust-only Package, no Datascript
        let stack = FakeStack::new();

        run(&project, &stack.runner()).unwrap();

        let calls = stack.rendered();
        assert!(calls.is_empty(), "{calls:?}");
    }

    #[test]
    fn a_missing_base_snapshot_fails_with_the_remediation_command_before_any_datascript_runs() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_datascript(&project, "fire_nova", "spells");
        // No with_base_snapshot(): the snapshot is missing.
        let stack = FakeStack::new();

        let error = run(&project, &stack.runner()).unwrap_err();

        assert_eq!(error.exit_code(), crate::error::EXIT_FAILURE, "{error}");
        assert!(error.to_string().contains("no Base Snapshot"), "{error}");
        assert!(error.to_string().contains("fire_nova"), "{error}");
        assert!(error.to_string().contains("--spell-snapshot"), "{error}");
        assert!(
            error
                .to_string()
                .contains("datascripts/generated/base-snapshot.json"),
            "{error}"
        );
        for call in stack.rendered() {
            assert!(!call.contains("bun run"), "{call}");
        }
    }

    #[test]
    fn a_mid_loop_script_failure_stops_the_build_and_a_later_package_never_runs() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        // Folder-name order runs "alpha" before "zeta".
        with_datascript(&project, "alpha", "spells");
        with_datascript(&project, "zeta", "spells");
        with_base_snapshot(&project);
        let stack = FakeStack::new().fail_on("alpha/spells.ts", "the script threw");

        let error = run(&project, &stack.runner()).unwrap_err();

        assert!(error.to_string().contains("alpha"), "{error}");
        for call in stack.rendered() {
            assert!(!call.contains("zeta"), "{call}");
        }
    }

    #[test]
    fn a_validator_failure_fails_the_build() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        with_datascript(&project, "fire_nova", "spells");
        with_base_snapshot(&project);
        with_generated_artifact(&project, "fire_nova");
        let stack = FakeStack::new().fail_on(
            "lyracore-delta-check",
            "1 claim conflict(s) between the named Packages",
        );

        let error = run(&project, &stack.runner()).unwrap_err();

        assert_eq!(error.exit_code(), crate::error::EXIT_FAILURE, "{error}");
        assert!(error.to_string().contains("do not check out"), "{error}");
    }

    #[test]
    fn a_disabled_packages_datascript_never_runs() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        // `ghost` sits in `datascripts/src/` (the checkout-wide toolchain) but is NOT enabled: its
        // folder lives under `.lyracore/packages-disabled/`, not `packages/`.
        let ghost_src = project.datascripts_src_dir().join("ghost");
        std::fs::create_dir_all(&ghost_src).unwrap();
        std::fs::write(ghost_src.join("spells.ts"), "// a Datascript\n").unwrap();
        std::fs::create_dir_all(project.packages_disabled_dir().join("ghost")).unwrap();
        // An unrelated enabled Package with no Datascript, so the build still has work to skip
        // cleanly through rather than trivially having nothing enabled at all.
        with_package(&project, "example");
        let stack = FakeStack::new();

        run(&project, &stack.runner()).unwrap();

        for call in stack.rendered() {
            assert!(!call.contains("ghost"), "{call}");
        }
    }
}
