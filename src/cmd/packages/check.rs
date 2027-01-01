//! `lyracore packages check` — is every enabled Package's generated artifact still current?
//!
//! `packages build` records a Build Identity next to each artifact it emits (see [`super::
//! identity`]). This verb recomputes every recorded input from the checkout ON DISK right now and
//! refuses, naming the specific input, the moment one no longer matches — the same report `preflight`
//! folds into its own gate on `publish`'s behalf, so a stale artifact never reaches a Shard.
//!
//! Both artifact kinds are checked, each against its own sidecar: a Package Delta against the
//! Datascript inputs, a Script Artifact against its `scripts/` sources and the Runtime Script
//! toolchain.
//!
//! # What "current" means here
//!
//! `datascripts/generated/` is regenerated FRESH, every run, with the same `spacetime generate`
//! invocation `packages build`'s typegen step uses — so a Module schema change makes a committed
//! artifact stale even on a clean checkout that never ran `packages build` itself. It is an input of
//! a Package Delta alone, so a checkout shipping only Runtime Scripts skips that step. Nothing else
//! is regenerated: this verb never runs Bun and never re-emits anything, so it needs neither Bun nor
//! a Base Snapshot to do its job. Every Script Artifact still passes through the authoritative
//! Rust parser and tracer, including source-free prebuilt artifacts that have no sidecar.
//!
//! A missing Base Snapshot is reported as UNVERIFIABLE, not stale: the snapshot is the Operator's own
//! client-derived data, and a CI machine holding none cannot regenerate one to compare against. A
//! Base Snapshot that IS present and no longer matches its recorded hash is a real mismatch and fails
//! like any other input.
//!
//! A source-built artifact without a sidecar is stale. A source-free artifact without one is
//! prebuilt Lua: there is no source tree in this checkout to compare, and an Operator can install
//! and apply it without Bun.

use crate::cmd::packages::artifact::{self, Artifact};
use crate::cmd::packages::build;
use crate::cmd::packages::{identity, script};
use crate::proc::ProcessRunner;
use crate::project::ProjectLayout;
use crate::{Error, Result};

/// Prepare installed sources before applying them. Source-free Deltas must already have a
/// current Build Identity; rebuilding another Package must not certify stale imported artifacts.
pub(super) fn prepare(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    prompt: &dyn crate::cmd::import::Prompt,
    client_data: Option<&str>,
    watch: Option<&mut build::Watch>,
) -> Result<artifact::Enabled> {
    use crate::cmd::import;
    use crate::proc::CommandSpec;

    super::inventory(project)?;
    script::refuse_stale_transition(project)?;
    let enabled = artifact::read_enabled(&project.packages_dir())?;
    let sources = build::packages_with_datascripts(project)?;
    let mut datascripts = sources.clone();
    let mut scripts = script::packages_with_scripts(project)?;
    if (!enabled.deltas.is_empty() || !datascripts.is_empty()) && project.release().is_none() {
        build::generate_typings(project, runner)?;
    }
    for delta in &enabled.deltas {
        let (problems, _) = check_one(project, delta)?;
        if problems.is_empty() {
            datascripts.retain(|name| *name != delta.package);
        } else if !datascripts.contains(&delta.package) {
            return Err(Error::Process(format!(
                "cannot rebuild Package '{}': no Datascript source is installed.\n{}\n\
                 Install current source or a current artifact before applying.",
                delta.package,
                problems.join("\n")
            )));
        }
    }
    // A Datascript can import a file of another Package, and its Build Identity does not name it.
    if !datascripts.is_empty() {
        datascripts = sources;
    }
    let mut retire = false;
    for artifact in &enabled.scripts {
        if script::stale(project, std::slice::from_ref(&artifact.path))?.is_empty() {
            scripts.retain(|name| *name != artifact.package);
        } else if !scripts.contains(&artifact.package) {
            retire = true;
        }
    }
    if datascripts.is_empty()
        && scripts.is_empty()
        && !retire
        && !watch.as_ref().is_some_and(|w| w.cold)
    {
        return build::validate_generated_artifacts(project, runner, None);
    }
    if !datascripts.is_empty() && !project.base_snapshot_file().is_file() {
        let data = import::resolve_client_data(project, prompt, client_data)?;
        let snapshot = import::world_snapshot(project)?;
        import::prepare_importer(project, runner)?;
        runner.run_streaming(
            &CommandSpec::new(project.importer_bin().display().to_string())
                .arg("--dump")
                .arg(snapshot.sqlite_path)
                .arg("--dbc")
                .arg(data.display().to_string())
                .arg("--spell-snapshot")
                .arg(project.base_snapshot_file().display().to_string())
                .cwd(project.root.clone()),
        )?;
    }
    println!("preparing installed Package sources");
    let built = build::compile(project, runner, &datascripts, &scripts, watch, false)?;
    for (names, emitted) in [
        (
            &datascripts,
            built.deltas.iter().map(|a| &a.package).collect::<Vec<_>>(),
        ),
        (
            &scripts,
            built.scripts.iter().map(|a| &a.package).collect::<Vec<_>>(),
        ),
    ] {
        for name in names {
            if !emitted.contains(&name) {
                return Err(Error::Process(format!(
                    "Package '{name}' built without emitting its artifact. Nothing was applied."
                )));
            }
        }
    }
    // A newly extracted Base Snapshot can reveal drift in a source-free Delta.
    let mut problems = script::stale(project, &built.script_paths())?;
    for delta in &built.deltas {
        problems.extend(check_one(project, delta)?.0);
    }
    if !problems.is_empty() {
        return Err(Error::Process(problems.join("\n")));
    }
    Ok(built)
}

/// One artifact's problems, and whether its Base Snapshot comparison had to be skipped.
fn check_one(project: &ProjectLayout, artifact: &Artifact) -> Result<(Vec<String>, bool)> {
    let sidecar_path = artifact.path.with_file_name(identity::IDENTITY_FILE);
    let text = match std::fs::read_to_string(&sidecar_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((
                vec![format!(
                    "`{}`: no Build Identity sidecar next to {} (predates identity tracking, or \
                     was removed). Rebuild with `lyracore packages build`.",
                    artifact.package,
                    artifact.path.display()
                )],
                false,
            ))
        }
        Err(error) => {
            return Err(Error::Process(format!(
                "cannot read Package Delta Build Identity {}: {error}",
                sidecar_path.display()
            )))
        }
    };
    let recorded = identity::Identity::parse(&text, &sidecar_path)?;
    let dir = identity::package_dir(project, &artifact.path)?;
    let (current, snapshot_available) = identity::compute(project, &dir, &artifact.artifact_hash)?;

    let problems = recorded
        .changed_against(&current, snapshot_available)
        .into_iter()
        .map(|input| {
            format!(
                "`{}`: {} changed. Rebuild with `lyracore packages build`.",
                artifact.package,
                input.description()
            )
        })
        .collect();
    Ok((problems, !snapshot_available))
}

/// Verify every enabled Package's generated artifact against its recorded Build Identity.
///
/// A checkout with no Packages at all, or none carrying a generated artifact, is a clean no-op —
/// nothing is regenerated and nothing is read beyond the enabled Package Inventory listing.
pub fn run(project: &ProjectLayout, runner: &dyn ProcessRunner) -> Result<()> {
    if !project.packages_dir().is_dir() {
        println!(
            "no {} directory; nothing to check.",
            ProjectLayout::PACKAGES_DIR
        );
        return Ok(());
    }
    let enabled = artifact::read_enabled(&project.packages_dir())?;
    let checked = enabled.deltas.len() + enabled.scripts.len();
    if checked == 0 {
        println!("no Package claims a generated artifact; nothing to check.");
        return Ok(());
    }

    let mut problems = Vec::new();
    let mut snapshot_unverifiable = false;

    // The shared core parser owns Script Artifact structure, Event Binding contracts, and the
    // one-artifact-per-Package rule. This Rust-only check needs neither Bun nor the Module.
    build::validate_script_artifacts(project, runner, &enabled.script_paths())?;

    // The typings are an input of a Package Delta only, so a checkout that ships Runtime Scripts
    // and no Datascript is checked without building the Module at all.
    if !enabled.deltas.is_empty() {
        if project.release().is_none() {
            println!(
                "regenerating Module schema typings -> {} (so a schema change is visible even on \
                 a clean checkout)",
                project.datascript_types_dir().display()
            );
            build::generate_typings(project, runner).map_err(|e| {
                Error::Process(format!(
                    "could not extract the Module schema as TypeScript, so `packages check` \
                     cannot tell whether the generated typings are current. Nothing was \
                     checked.\n  ({e})"
                ))
            })?;
        }

        for artifact in &enabled.deltas {
            let (found, unverifiable) = check_one(project, artifact)?;
            problems.extend(found);
            snapshot_unverifiable |= unverifiable;
        }
    }

    problems.extend(script::stale(project, &enabled.script_paths())?);

    if snapshot_unverifiable {
        println!(
            "no Base Snapshot at {} — snapshot drift cannot be checked here (it is the Operator's \
             own client-derived data). This does not fail `packages check`.",
            project.base_snapshot_file().display()
        );
    }

    if problems.is_empty() {
        println!("{checked} generated Package artifact(s) are current.");
        return Ok(());
    }

    Err(Error::Process(format!(
        "{} of {checked} generated Package artifact(s) are stale:\n{}",
        problems.len(),
        problems
            .iter()
            .map(|p| format!("  {p}"))
            .collect::<Vec<_>>()
            .join("\n")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc::fake::FakeStack;
    use tempfile::TempDir;

    const HASH_A: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn artifact_json(package: &str) -> String {
        format!(
            r#"{{"version":1,"package":"{package}","source_hash":"{HASH_A}","claims":[{{"table":"game_spell","key":{{"spell_id":133}},"operation":"update","fields":{{"gcd_ms":{{"type":"u32","value":1500}}}}}}]}}"#
        )
    }

    /// A checkout carrying one enabled Package with a committed, CURRENT artifact + sidecar — the
    /// state `packages build` leaves behind on success.
    fn checked_out(tmp: &TempDir) -> ProjectLayout {
        std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        let project = ProjectLayout::from_root(tmp.path()).unwrap();

        std::fs::create_dir_all(project.datascripts_src_dir().join("fire_nova")).unwrap();
        std::fs::write(
            project
                .datascripts_src_dir()
                .join("fire_nova")
                .join("spells.ts"),
            "// a Datascript\n",
        )
        .unwrap();
        std::fs::create_dir_all(project.datascript_types_dir()).unwrap();
        std::fs::write(
            project.datascript_types_dir().join("types.ts"),
            "export type Spell = { spellId: number };\n",
        )
        .unwrap();
        std::fs::write(project.base_snapshot_file(), "{\"spells\":[]}\n").unwrap();
        std::fs::create_dir_all(project.datascripts_lib_dir()).unwrap();
        std::fs::write(
            project.datascripts_lib_dir().join("index.ts"),
            "// the authoring library\n",
        )
        .unwrap();
        std::fs::write(project.datascripts_dir().join("tsconfig.json"), "{}\n").unwrap();
        std::fs::write(
            project.datascripts_dir().join("package.json"),
            r#"{"engines":{"bun":"1.3.7"}}"#,
        )
        .unwrap();
        std::fs::write(project.datascripts_dir().join("bun.lock"), "{}\n").unwrap();

        let generated = project
            .packages_dir()
            .join("fire_nova")
            .join("data/.generated");
        std::fs::create_dir_all(&generated).unwrap();
        std::fs::write(generated.join("spell.json"), artifact_json("fire_nova")).unwrap();

        let artifacts = artifact::read_enabled(&project.packages_dir())
            .unwrap()
            .deltas;
        identity::write_all(&project, &artifacts).unwrap();
        project
    }

    /// A Runtime Script source, its Script Artifact and the sidecar `packages build` would leave
    /// behind, beside the Package Delta `checked_out` already wrote.
    fn with_built_script_artifact(project: &ProjectLayout) -> std::path::PathBuf {
        let scripts = project.package_scripts_dir("fire_nova");
        std::fs::create_dir_all(&scripts).unwrap();
        std::fs::write(
            scripts.join("greet.ts"),
            "// @event on_login\n// @id 100001\n",
        )
        .unwrap();
        std::fs::create_dir_all(project.runtime_scripts_dir()).unwrap();
        std::fs::write(project.script_builder_file(), "// the builder\n").unwrap();

        let path = project
            .packages_dir()
            .join("fire_nova/data/.generated/script.json");
        std::fs::write(
            &path,
            concat!(
                r#"{"kind":"script","version":1,"package":"fire_nova","#,
                r#""source_hash":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","#,
                r#""scripts":[{"script_id":100001,"name":"fire_nova.greet","event":"on_login","#,
                r#""priority":0,"enabled":true,"source":"grant_xp(event.actor, 10)"}]}"#,
            ),
        )
        .unwrap();
        identity::write_script_identities(project, std::slice::from_ref(&path)).unwrap();
        path
    }

    fn with_prebuilt_script_artifact(
        project: &ProjectLayout,
        package: &str,
        name: &str,
        body: &str,
    ) -> std::path::PathBuf {
        let generated = project.packages_dir().join(package).join("data/.generated");
        std::fs::create_dir_all(&generated).unwrap();
        let path = generated.join(name);
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn a_datascript_edit_does_not_compile_current_runtime_scripts() {
        let tmp = TempDir::new().unwrap();
        let project = checked_out(&tmp);
        with_built_script_artifact(&project);
        std::fs::write(
            project.datascripts_src_dir().join("fire_nova/spells.ts"),
            "// edited",
        )
        .unwrap();
        let stack = FakeStack::new().fail_on("build-scripts.ts", "compiler offline");
        let enabled = prepare(
            &project,
            &stack.runner(),
            &crate::cmd::import::TtyPrompt::packages_watch(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(enabled.deltas.len(), 1);
        assert_eq!(enabled.scripts.len(), 1);
        run(&project, &stack.runner()).unwrap();
    }

    // ---- the clean pass ----

    #[test]
    fn a_datascript_edit_runs_the_datascripts_of_every_package() {
        let tmp = TempDir::new().unwrap();
        let project = checked_out(&tmp);
        let importer = project.packages_dir().join("importer");
        std::fs::create_dir_all(importer.join("datascripts")).unwrap();
        std::fs::write(
            importer.join("datascripts/main.ts"),
            "import '../../fire_nova/datascripts/values.ts';",
        )
        .unwrap();
        std::fs::create_dir_all(importer.join("data/.generated")).unwrap();
        std::fs::write(
            importer.join("data/.generated/spell.json"),
            artifact_json("importer"),
        )
        .unwrap();
        let artifacts = artifact::read_enabled(&project.packages_dir())
            .unwrap()
            .deltas;
        identity::write_all(&project, &artifacts).unwrap();
        let stack = FakeStack::new();
        let round = || {
            prepare(
                &project,
                &stack.runner(),
                &crate::cmd::import::TtyPrompt::packages_watch(),
                None,
                None,
            )
            .unwrap()
        };
        let runs = || {
            stack
                .rendered()
                .iter()
                .filter(|call| call.contains("importer/datascripts/main.ts"))
                .count()
        };
        round();
        assert_eq!(runs(), 0);
        std::fs::write(
            project.datascripts_src_dir().join("fire_nova/spells.ts"),
            "// edited",
        )
        .unwrap();
        round();
        assert_eq!(runs(), 1);
    }

    #[test]
    fn a_save_during_a_watched_build_is_not_certified() {
        let tmp = TempDir::new().unwrap();
        let project = checked_out(&tmp);
        let script = with_built_script_artifact(&project);
        let spell_source = project.datascripts_src_dir().join("fire_nova/spells.ts");
        let script_source = project.package_scripts_dir("fire_nova").join("greet.ts");
        for source in [&spell_source, &script_source] {
            std::fs::write(source, "// first save").unwrap();
            let stack =
                FakeStack::new().saving_during("delta-check", source, "// second, later save");
            let mut watch = build::Watch::new(&project).unwrap();
            let error = prepare(
                &project,
                &stack.runner(),
                &crate::cmd::import::TtyPrompt::packages_watch(),
                None,
                Some(&mut watch),
            )
            .unwrap_err();
            assert!(error.to_string().contains("changed during"), "{error}");
        }
        let enabled = artifact::read_enabled(&project.packages_dir()).unwrap();
        assert!(!check_one(&project, &enabled.deltas[0])
            .unwrap()
            .0
            .is_empty());
        assert!(!script::stale(&project, &[script]).unwrap().is_empty());
    }

    #[test]
    fn a_current_checkout_passes_and_regenerates_typings_first() {
        let tmp = TempDir::new().unwrap();
        let project = checked_out(&tmp);
        let stack = FakeStack::new();

        run(&project, &stack.runner()).unwrap();

        let calls = stack.rendered();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(calls[0].contains("--example native_schema"), "{calls:?}");
        assert!(calls[1].contains("spacetime generate"), "{calls:?}");
        assert!(calls[1].contains("--lang typescript"), "{calls:?}");
    }

    /// A Package may ship both kinds into one generated directory. Each is checked against its own
    /// Build Identity, and a current pair passes.
    #[test]
    fn a_script_artifact_beside_the_delta_is_checked_on_its_own_terms() {
        let tmp = TempDir::new().unwrap();
        let project = checked_out(&tmp);
        with_built_script_artifact(&project);
        let stack = FakeStack::new();

        run(&project, &stack.runner()).unwrap();
    }

    #[test]
    fn a_source_free_prebuilt_artifact_uses_only_the_authoritative_rust_checker() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        let project = ProjectLayout::from_root(tmp.path()).unwrap();
        with_prebuilt_script_artifact(
            &project,
            "playerbots",
            "personality.json",
            &format!(
                r#"{{"kind":"script","version":1,"package":"playerbots","source_hash":"{HASH_A}","scripts":[]}}"#
            ),
        );
        let stack = FakeStack::new();

        run(&project, &stack.runner()).unwrap();

        let calls = stack.rendered();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(calls[0].contains("lyracore-delta-check"), "{calls:?}");
        assert!(!calls[0].contains("spacetime generate"), "{calls:?}");
        assert!(!calls[0].contains("bun"), "{calls:?}");
    }

    /// Structure is the CLI's own refusal: the enabled Package Inventory is read before anything
    /// is run, so a file no Shard could apply never reaches the authoritative checker.
    #[test]
    fn a_malformed_prebuilt_artifact_is_refused_before_the_authoritative_checker_runs() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        let project = ProjectLayout::from_root(tmp.path()).unwrap();
        let path = with_prebuilt_script_artifact(
            &project,
            "playerbots",
            "personality.json",
            r#"{"kind":"script","version":99}"#,
        );
        let stack = FakeStack::new();

        let error = run(&project, &stack.runner()).unwrap_err();

        assert!(
            error.to_string().contains(path.to_string_lossy().as_ref()),
            "{error}"
        );
        assert!(error.to_string().contains("version 99"), "{error}");
        assert!(stack.rendered().is_empty(), "{:?}", stack.rendered());
    }

    /// Two artifacts naming one Package is the plan the module refuses; the CLI names both files
    /// rather than letting the pair reach a Shard.
    #[test]
    fn duplicate_prebuilt_artifacts_are_refused_before_the_authoritative_check() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        let project = ProjectLayout::from_root(tmp.path()).unwrap();
        let first = with_prebuilt_script_artifact(
            &project,
            "playerbots",
            "one.json",
            &format!(
                r#"{{"kind":"script","version":1,"package":"playerbots","source_hash":"{HASH_A}","scripts":[]}}"#
            ),
        );
        let second = with_prebuilt_script_artifact(
            &project,
            "playerbots",
            "two.json",
            &format!(
                r#"{{"kind":"script","version":1,"package":"playerbots","source_hash":"{HASH_A}","scripts":[]}}"#
            ),
        );
        let stack = FakeStack::new();

        let error = run(&project, &stack.runner()).unwrap_err();

        assert!(error.to_string().contains("appears twice"), "{error}");
        assert!(
            error.to_string().contains(first.to_string_lossy().as_ref()),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .contains(second.to_string_lossy().as_ref()),
            "{error}"
        );
        assert!(stack.rendered().is_empty(), "{:?}", stack.rendered());
    }

    #[test]
    fn a_script_artifact_without_a_sidecar_is_stale() {
        let tmp = TempDir::new().unwrap();
        let project = checked_out(&tmp);
        let path = with_built_script_artifact(&project);
        std::fs::remove_file(path.with_file_name(identity::SCRIPT_IDENTITY_FILE)).unwrap();
        let stack = FakeStack::new();

        let error = run(&project, &stack.runner()).unwrap_err();

        assert!(error.to_string().contains("script.json"), "{error}");
        assert!(
            error.to_string().contains("no Build Identity sidecar"),
            "{error}"
        );
    }

    #[test]
    fn an_edited_runtime_script_source_makes_its_script_artifact_stale() {
        let tmp = TempDir::new().unwrap();
        let project = checked_out(&tmp);
        with_built_script_artifact(&project);
        std::fs::write(
            project.package_scripts_dir("fire_nova").join("greet.ts"),
            "// @event on_death\n// @id 100001\n",
        )
        .unwrap();
        let stack = FakeStack::new();

        let error = run(&project, &stack.runner()).unwrap_err();

        assert!(
            error.to_string().contains("Runtime Script sources"),
            "{error}"
        );
    }

    #[test]
    fn an_edited_script_id_ledger_makes_its_script_artifact_stale() {
        let tmp = TempDir::new().unwrap();
        let project = checked_out(&tmp);
        let ledger = project.packages_dir().join("fire_nova/script-ids.json");
        std::fs::write(
            &ledger,
            "{\"version\":1,\"package\":\"fire_nova\",\"ids\":{\"greet\":100001}}\n",
        )
        .unwrap();
        with_built_script_artifact(&project);
        std::fs::write(
            ledger,
            "{\"version\":1,\"package\":\"fire_nova\",\"ids\":{\"greet\":100002}}\n",
        )
        .unwrap();
        let stack = FakeStack::new();

        let error = run(&project, &stack.runner()).unwrap_err();

        assert!(error.to_string().contains("script-ids.json"), "{error}");
    }

    // ---- no-op checkouts ----

    #[test]
    fn no_packages_directory_is_a_clean_no_op() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        let project = ProjectLayout::from_root(tmp.path()).unwrap();
        let stack = FakeStack::new();

        run(&project, &stack.runner()).unwrap();

        assert!(stack.rendered().is_empty(), "{:?}", stack.rendered());
    }

    #[test]
    fn no_datascript_anywhere_is_a_clean_no_op() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        let project = ProjectLayout::from_root(tmp.path()).unwrap();
        std::fs::create_dir_all(project.packages_dir().join("example")).unwrap();
        let stack = FakeStack::new();

        run(&project, &stack.runner()).unwrap();

        assert!(stack.rendered().is_empty(), "{:?}", stack.rendered());
    }

    // ---- staleness ----

    #[test]
    fn a_missing_sidecar_is_stale_and_names_the_rebuild_command() {
        let tmp = TempDir::new().unwrap();
        let project = checked_out(&tmp);
        std::fs::remove_file(
            project
                .packages_dir()
                .join("fire_nova/data/.generated")
                .join(identity::IDENTITY_FILE),
        )
        .unwrap();
        let stack = FakeStack::new();

        let error = run(&project, &stack.runner()).unwrap_err();

        assert!(error.to_string().contains("fire_nova"), "{error}");
        assert!(
            error.to_string().contains("no Build Identity sidecar"),
            "{error}"
        );
        assert!(
            error.to_string().contains("lyracore packages build"),
            "{error}"
        );
    }

    #[test]
    fn an_edited_datascript_source_is_stale_and_names_that_input() {
        let tmp = TempDir::new().unwrap();
        let project = checked_out(&tmp);
        std::fs::write(
            project
                .datascripts_src_dir()
                .join("fire_nova")
                .join("spells.ts"),
            "// changed after the build\n",
        )
        .unwrap();
        let stack = FakeStack::new();

        let error = run(&project, &stack.runner()).unwrap_err();

        assert!(error.to_string().contains("fire_nova"), "{error}");
        assert!(error.to_string().contains("Datascript source"), "{error}");
        assert!(
            error.to_string().contains("lyracore packages build"),
            "{error}"
        );
    }

    #[test]
    fn a_hand_edited_artifact_is_stale() {
        let tmp = TempDir::new().unwrap();
        let project = checked_out(&tmp);
        std::fs::write(
            project
                .packages_dir()
                .join("fire_nova/data/.generated/spell.json"),
            artifact_json("fire_nova").replace("1500", "9999"),
        )
        .unwrap();
        let stack = FakeStack::new();

        let error = run(&project, &stack.runner()).unwrap_err();

        assert!(error.to_string().contains("fire_nova"), "{error}");
        assert!(error.to_string().contains("hand-edited"), "{error}");
    }

    // ---- the missing-snapshot contract ----

    #[test]
    fn a_missing_base_snapshot_is_reported_unverifiable_not_stale() {
        let tmp = TempDir::new().unwrap();
        let project = checked_out(&tmp);
        std::fs::remove_file(project.base_snapshot_file()).unwrap();
        let stack = FakeStack::new();

        run(&project, &stack.runner()).unwrap();
    }

    #[test]
    fn a_mismatched_snapshot_that_is_present_locally_still_fails() {
        let tmp = TempDir::new().unwrap();
        let project = checked_out(&tmp);
        std::fs::write(project.base_snapshot_file(), "{\"spells\":[{}]}\n").unwrap();
        let stack = FakeStack::new();

        let error = run(&project, &stack.runner()).unwrap_err();

        assert!(error.to_string().contains("Base Snapshot"), "{error}");
    }

    // ---- typegen failure ----

    #[test]
    fn a_failed_typegen_fails_the_check_before_any_artifact_is_read() {
        let tmp = TempDir::new().unwrap();
        let project = checked_out(&tmp);
        let stack = FakeStack::new().fail_on("spacetime generate", "the module does not compile");

        let error = run(&project, &stack.runner()).unwrap_err();

        assert!(error.to_string().contains("Module schema"), "{error}");
    }
}
