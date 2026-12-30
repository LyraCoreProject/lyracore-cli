//! See docs/commands.md for publish targets, credentials and migration checks.

use crate::cmd::import;
use crate::cmd::preflight;
use crate::http::HttpClient;
use crate::proc::{ProcessInspector, ProcessRunner};
use crate::project::ProjectLayout;
use crate::rules;
use crate::state::RuntimeState;
use crate::{Error, Result};

/// Flags that would destroy data. They are refused by the general flag guard below; naming them
/// buys a message that says WHY rather than "that is not a database name".
const DESTRUCTIVE: [&str; 4] = ["-c", "--clear-database", "--delete-data", "--clear"];

/// The verb name this module's refusals quote back at the operator.
const VERB: &str = "publish";

/// Reject anything that is not a plain database name, on behalf of `verb`.
///
/// This is the whole safety contract of the commands that take a Shard list, so it lives in one
/// function that both argument parsing and command rendering go through — a database name cannot
/// reach a rendered subprocess without passing here. `verb` is the command doing the refusing, so
/// the operator is sent to the surface they actually typed.
pub fn validate_database(verb: &str, name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(Error::Usage(format!(
            "`lyracore {verb}` takes database NAMES; got an empty one. Refusing."
        )));
    }
    if DESTRUCTIVE.contains(&name) {
        return Err(Error::Usage(format!(
            "`lyracore {verb}` takes database NAMES, not flags (got '{name}'). Refusing.\n  \
             That flag is the DESTRUCTIVE wipe: it deletes every row and breaks login until the \
             realm is re-provisioned. This CLI has no path to it, by design."
        )));
    }
    if name.starts_with('-') {
        return Err(Error::Usage(format!(
            "`lyracore {verb}` takes database NAMES, not flags (got '{name}'). Refusing.\n  \
             Forwarding an unexamined flag to a subprocess is the one unrecoverable mistake \
             available here, so no flag is forwarded at all."
        )));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(Error::Usage(format!(
            "'{name}' is not a database name (expected letters, digits, `-` or `_`). Refusing."
        )));
    }
    Ok(())
}

/// Empty names select the runtime defaults in `run`; see docs/commands.md.
pub fn databases(args: &[String]) -> Result<Vec<String>> {
    for name in args {
        validate_database(VERB, name)?;
    }
    Ok(args.to_vec())
}

pub fn validate_native_server(server: &str) -> Result<()> {
    let valid = server
        .strip_prefix("http://")
        .and_then(|address| address.parse::<std::net::SocketAddr>().ok())
        .is_some_and(|address| address.ip().is_loopback() && address.port() != 0);
    if !valid {
        return Err(Error::Usage(
            "native publishing requires an explicit loopback HTTP address and nonzero port".into(),
        ));
    }
    Ok(())
}

fn database_list(databases: &[String]) -> String {
    if databases.is_empty() {
        "(none)".to_string()
    } else {
        databases.join(" ")
    }
}

fn require_native_configuration(project: &ProjectLayout, server: &str) -> Result<()> {
    validate_native_server(server)?;
    crate::token::require_publisher(project)?;
    let state = RuntimeState::load(&project.state_file())?;
    let port = server
        .strip_prefix("http://")
        .and_then(|address| address.parse::<std::net::SocketAddr>().ok())
        .map(|address| address.port());
    if port == Some(project.http_port)
        && (state.gateway.is_some() || (!state.native_runtime && state.spacetime.is_some()))
    {
        return Err(Error::Usage("this command cannot target the recorded legacy runtime; stop it with `lyracore dev down` and start a native Realm first".into()));
    }
    if port == Some(project.http_port) && (!state.native_runtime || state.spacetime.is_none()) {
        return Err(Error::Usage(format!(
            "this command on port {} requires a recorded Native Host; run `{}` first",
            project.http_port,
            project.start_command()
        )));
    }
    Ok(())
}

/// Refuses the project's own port unless its recorded Native Host holds it. Other ports pass, for
/// `publish --server`.
pub fn require_native_host(
    project: &ProjectLayout,
    inspector: &dyn ProcessInspector,
    target: &str,
) -> Result<()> {
    require_native_configuration(project, target)?;
    let address: std::net::SocketAddr = target
        .strip_prefix("http://")
        .and_then(|address| address.parse().ok())
        .ok_or_else(|| Error::Usage("invalid native publish address".into()))?;
    if address.port() == project.http_port {
        let state = RuntimeState::load(&project.state_file())?;
        let running = match &state.spacetime {
            Some(record) => {
                record.find(inspector)? == crate::state::RecordedProcess::Ours
                    && inspector.listens(record.pid, &address.ip().to_string(), address.port())
            }
            None => false,
        };
        if !running {
            return Err(Error::Usage(format!("this command on port {} requires the recorded Native Host to run and to hold that port; run `{}` first", project.http_port,project.start_command())));
        }
    }
    Ok(())
}

/// [`require_native_host`], or a Host that this user runs as a service of their own. A program of the
/// same user can read the token file anyway.
pub fn require_own_realm(
    project: &ProjectLayout,
    inspector: &dyn ProcessInspector,
    target: &str,
) -> Result<()> {
    if target == project.stdb_uri() {
        let state = RuntimeState::load(&project.state_file())?;
        let recorded = state.spacetime.is_some() || state.gateway.is_some();
        if !recorded && inspector.this_user_listens("127.0.0.1", project.http_port) {
            return crate::token::require_publisher(project);
        }
    }
    require_native_host(project, inspector, target)
}

/// Stops at the first failed publish and reports completed and unattempted targets.
pub fn run(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    inspector: &dyn ProcessInspector,
    http: &dyn HttpClient,
    databases: &[String],
    skip_preflight: bool,
    server: Option<&str>,
) -> Result<()> {
    if let Some(server) = server {
        validate_native_server(server)?;
    }
    let databases = if databases.is_empty() {
        vec![ProjectLayout::DATABASE.to_owned()]
    } else {
        databases.to_vec()
    };
    for database in &databases {
        validate_database(VERB, database)?;
    }

    let target = server
        .map(str::to_owned)
        .unwrap_or_else(|| project.stdb_uri());
    require_native_host(project, inspector, &target)?;

    if skip_preflight {
        println!("· skipping preflight (--skip-preflight)");
    } else {
        preflight::run(project, runner)?;
    }

    let digest = rules::prepare(project, runner)?;
    rules::require_fit(project, http, &target, &databases, &digest)?;
    for (index, database) in databases.iter().enumerate() {
        println!();
        println!("==> publishing to {database}");
        if let Err(error) = rules::publish(project, http, &target, database, &digest) {
            return Err(Error::Process(format!(
                "{error}\n  publish stopped at: {database}\n  completed: {}\n  not attempted: {}",
                database_list(&databases[..index]),
                database_list(&databases[index + 1..])
            )));
        }
        if let Err(error) = repair_after_publish(project, runner, database, &target) {
            return Err(Error::Process(format!(
                "{error}\n  publish stopped at: {database}\n  completed: {}\n  not attempted: {}",
                database_list(&databases[..index]),
                database_list(&databases[index + 1..])
            )));
        }
    }

    println!();
    println!("published to: {}", databases.join(" "));
    Ok(())
}

/// Call after [`rules::require_fit`]; publish and repair precede activation.
pub(crate) fn publish_and_repair(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    inspector: &dyn ProcessInspector,
    http: &dyn HttpClient,
    digest: &str,
    database: &str,
) -> Result<()> {
    let server = project.stdb_uri();
    require_native_host(project, inspector, &server)?;
    rules::publish(project, http, &server, database, digest).map_err(|error| {
        Error::Process(format!("Module publish failed at '{database}': {error}"))
    })?;
    repair_after_publish(project, runner, database, &server)
}

/// A republish does not re-arm the schedules or re-seed the fixtures, so every publish needs this.
fn repair_after_publish(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    database: &str,
    server: &str,
) -> Result<()> {
    let repair = import::call_command_to(project, server, database, "debug_repair_after_publish");
    runner.run_and_wait(&repair).map_err(|error| {
        let command = std::iter::once(repair.program())
            .chain(repair.args().iter().map(String::as_str))
            .map(|arg| super::packages::shell_quote(std::path::Path::new(arg)))
            .collect::<Vec<_>>()
            .join(" ");
        Error::Process(format!(
            "'{database}' was published, but schedule repair failed: {error}\n  \
             Repair schedules with: {command}"
        ))
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::fake::FakeHttp;
    use crate::proc::fake::FakeStack;
    use tempfile::TempDir;

    #[test]
    fn native_repair_advice_preserves_shell_metacharacters_as_one_argument() {
        let tmp = tempfile::Builder::new()
            .prefix("native user's $(printf bad) ")
            .tempdir()
            .unwrap();
        let project = healthy(&tmp);
        std::fs::create_dir_all(&project.state_dir).unwrap();
        crate::token::keep_for_test(&project);
        RuntimeState {
            native_runtime: true,
            spacetime: Some(crate::state::ProcessRecord {
                pid: 42,
                identity: "native host".into(),
            }),
            ..Default::default()
        }
        .save(&project.state_file())
        .unwrap();
        let stack = FakeStack::new()
            .with_process(42, "native host")
            .with_port(3000)
            .fail_on("debug_repair_after_publish", "operator only");
        let error = publish_and_repair(
            &project,
            &stack.runner(),
            &stack.inspector(),
            &FakeHttp::new(),
            "digest",
            "lyracore",
        )
        .unwrap_err()
        .to_string();
        let command = error.split_once("Repair schedules with: ").unwrap().1;
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("set -- {command}; printf '%s\\0' \"$@\""))
            .output()
            .unwrap();
        assert!(output.status.success());
        let arguments = output.stdout.split(|byte| *byte == 0).collect::<Vec<_>>();
        assert_eq!(
            arguments,
            vec![
                b"spacetime".as_slice(),
                b"--config-path",
                project.native_cli_config().to_str().unwrap().as_bytes(),
                b"call",
                b"--server",
                b"http://127.0.0.1:3000",
                b"lyracore",
                b"debug_repair_after_publish",
                b"",
            ]
        );
    }

    #[test]
    fn native_publish_uses_the_selected_node_and_private_publisher() {
        let tmp = TempDir::new().unwrap();
        let project = healthy(&tmp);
        std::fs::create_dir_all(&project.state_dir).unwrap();
        let token = crate::token::keep_for_test(&project);
        let stack = FakeStack::new();
        let http = FakeHttp::new();
        run(
            &project,
            &stack.runner(),
            &stack.inspector(),
            &http,
            &[],
            true,
            Some(NODE),
        )
        .unwrap();
        assert_eq!(
            http.published(),
            ["http://127.0.0.1:13000/v1/database/lyracore?host_type=Native"]
        );
        assert!(http
            .requests()
            .iter()
            .all(|request| request.bearer.as_deref() == Some(token)));
        let repair = stack.rendered().pop().unwrap();
        assert!(
            repair.contains("call --server http://127.0.0.1:13000 lyracore debug_repair"),
            "the repair must reach the same node: {repair}"
        );
        assert!(repair.contains(&format!(
            "--config-path {}",
            project.native_cli_config().display()
        )));
    }

    #[test]
    fn a_shard_that_refuses_the_rules_keeps_every_shard_on_the_old_ones() {
        let tmp = TempDir::new().unwrap();
        let project = healthy(&tmp);
        crate::token::keep_for_test(&project);
        let stack = FakeStack::new();
        let http = FakeHttp::refusing("/two/pre_publish?", "non-additive native migration");
        let error = run(
            &project,
            &stack.runner(),
            &stack.inspector(),
            &http,
            &names(&["one", "two", "three"]),
            true,
            Some(NODE),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("'two'"), "{error}");
        assert!(error.contains("non-additive"), "{error}");
        assert!(error.contains("Nothing was published"), "{error}");
        assert!(http.published().is_empty());
        assert!(!stack
            .rendered()
            .iter()
            .any(|call| call.contains("debug_repair_after_publish")));
    }

    #[test]
    fn native_default_and_explicit_publish_refuse_missing_credentials_and_legacy_state() {
        let tmp = TempDir::new().unwrap();
        let project = healthy(&tmp);
        let stack = FakeStack::new();
        let mut state = RuntimeState {
            spacetime: Some(crate::state::ProcessRecord {
                pid: 42,
                identity: "legacy".into(),
            }),
            ..Default::default()
        };
        state.save(&project.state_file()).unwrap();
        for target in [
            None,
            Some("http://127.0.0.1:3000"),
            Some("http://[::1]:3000"),
            Some(NODE),
        ] {
            let error = run(
                &project,
                &stack.runner(),
                &stack.inspector(),
                &FakeHttp::new(),
                &[],
                false,
                target,
            )
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("private publisher configuration"),
                "{error}"
            );
        }
        crate::token::keep_for_test(&project);
        for target in [
            None,
            Some("http://127.0.0.1:3000"),
            Some("http://[::1]:3000"),
        ] {
            let error = run(
                &project,
                &stack.runner(),
                &stack.inspector(),
                &FakeHttp::new(),
                &[],
                false,
                target,
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("recorded legacy runtime"),
                "{error}"
            );
        }
        assert!(stack.rendered().is_empty());
        run(
            &project,
            &stack.runner(),
            &stack.inspector(),
            &FakeHttp::new(),
            &[],
            true,
            Some(NODE),
        )
        .unwrap();
        state.native_runtime = true;
        state.spacetime.as_mut().unwrap().identity = "native host".into();
        let stack = stack.with_process(42, "native host").with_port(3000);
        state.save(&project.state_file()).unwrap();
        let http = FakeHttp::new();
        run(
            &project,
            &stack.runner(),
            &stack.inspector(),
            &http,
            &[],
            true,
            None,
        )
        .unwrap();
        assert_eq!(
            http.published(),
            ["http://127.0.0.1:3000/v1/database/lyracore?host_type=Native"]
        );
    }

    #[test]
    fn native_default_target_requires_its_live_record_even_when_another_node_answers() {
        let tmp = TempDir::new().unwrap();
        let project = healthy(&tmp);
        std::fs::create_dir_all(&project.state_dir).unwrap();
        crate::token::keep_for_test(&project);
        let stack = FakeStack::new()
            .with_port(3000)
            .with_process(99, "other native host");
        for record in [
            None,
            Some(crate::state::ProcessRecord {
                pid: 42,
                identity: "exited native host".into(),
            }),
            Some(crate::state::ProcessRecord {
                pid: 99,
                identity: "reused pid".into(),
            }),
        ] {
            RuntimeState {
                native_runtime: true,
                spacetime: record,
                ..Default::default()
            }
            .save(&project.state_file())
            .unwrap();
            for server in [None, Some("http://127.0.0.1:3000")] {
                let error = run(
                    &project,
                    &stack.runner(),
                    &stack.inspector(),
                    &FakeHttp::new(),
                    &[],
                    false,
                    server,
                )
                .unwrap_err();
                assert!(error.to_string().contains("requires"), "{error}");
                assert!(stack.rendered().is_empty());
            }
        }
    }

    #[test]
    fn native_target_refuses_non_loopback_and_ambiguous_addresses() {
        for target in [
            "local",
            "http://localhost:13000",
            "https://127.0.0.1:13000",
            "http://127.0.0.1:0",
            "http://203.0.113.7:13000",
            "http://user:secret@127.0.0.1:13000",
            "http://127.0.0.1:13000/path",
        ] {
            assert!(validate_native_server(target).is_err(), "{target}");
        }
        assert!(validate_native_server("http://127.0.0.1:13000").is_ok());
        assert!(validate_native_server("http://[::1]:13000").is_ok());
    }

    fn names(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    // ---- the guard contract, case for case with the shell script's CI job ----

    #[test]
    fn a_bare_dash_c_is_refused_rather_than_forwarded() {
        // `spacetime publish -c` is the destructive wipe. This is the single reason the wrapper
        // exists, so it is asserted FUNCTIONALLY: the refusal happens before any process starts.
        let error = databases(&names(&["-c"])).unwrap_err();
        assert_eq!(error.exit_code(), crate::error::EXIT_USAGE);
        assert!(error.to_string().contains("Refusing"), "{error}");
        assert!(error.to_string().contains("DESTRUCTIVE"), "{error}");
    }

    #[test]
    fn every_other_flag_shaped_argument_is_refused_the_same_way() {
        for flag in [
            "--clear",
            "--delete-data",
            "--clear-database",
            "-y",
            "--anything",
            "-",
        ] {
            let error = databases(&names(&[flag])).unwrap_err();
            assert_eq!(
                error.exit_code(),
                crate::error::EXIT_USAGE,
                "{flag} must be a usage error"
            );
            assert!(error.to_string().contains("Refusing"), "{flag}: {error}");
        }
    }

    #[test]
    fn a_flag_hidden_after_a_valid_database_is_still_refused() {
        // The dangerous shape: `lyracore publish lyracore -c` — one good argument in front of a
        // wipe. Nothing may be published before the whole list has been checked.
        let error = databases(&names(&["lyracore", "-c"])).unwrap_err();
        assert_eq!(error.exit_code(), crate::error::EXIT_USAGE);
        assert!(error.to_string().contains("Refusing"), "{error}");
    }

    #[test]
    fn plain_database_names_are_accepted() {
        assert_eq!(
            databases(&names(&["lyracore-world-1", "realm_core"])).unwrap(),
            names(&["lyracore-world-1", "realm_core"])
        );
    }

    #[test]
    fn no_arguments_validate_to_an_empty_list_rather_than_a_guessed_default() {
        assert_eq!(databases(&[]).unwrap(), Vec::<String>::new());
    }

    // ---- the run ----

    /// A checkout `preflight` passes, so these tests exercise `publish`'s own behaviour.
    fn healthy(tmp: &TempDir) -> ProjectLayout {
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
        std::fs::create_dir_all(root.join("native-host")).unwrap();
        std::fs::write(root.join("native-host/prepare-host.py"), "").unwrap();
        ProjectLayout::from_root(root).unwrap()
    }

    /// A node of the Operator's own, so that no recorded Host is needed.
    const NODE: &str = "http://127.0.0.1:13000";

    fn publish(
        project: &ProjectLayout,
        stack: &FakeStack,
        http: &FakeHttp,
        databases: &[&str],
        skip_preflight: bool,
    ) -> Result<()> {
        crate::token::keep_for_test(project);
        run(
            project,
            &stack.runner(),
            &stack.inspector(),
            http,
            &names(databases),
            skip_preflight,
            Some(NODE),
        )
    }

    fn repaired(stack: &FakeStack) -> Vec<String> {
        stack
            .rendered()
            .iter()
            .filter_map(|call| call.split_once(" debug_repair_after_publish"))
            .map(|(call, _)| call.rsplit(' ').next().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn several_databases_are_published_and_repaired_in_order() {
        let tmp = TempDir::new().unwrap();
        let (stack, http) = (FakeStack::new(), FakeHttp::new());
        publish(
            &healthy(&tmp),
            &stack,
            &http,
            &["one", "two", "three"],
            true,
        )
        .unwrap();
        assert_eq!(
            http.published(),
            ["one", "two", "three"]
                .map(|name| format!("{NODE}/v1/database/{name}?host_type=Native"))
        );
        assert_eq!(repaired(&stack), ["one", "two", "three"]);
    }

    #[test]
    fn every_name_is_checked_before_anything_runs() {
        let tmp = TempDir::new().unwrap();
        let (stack, http) = (FakeStack::new(), FakeHttp::new());
        for wrong in ["-c", "a database"] {
            let error = publish(&healthy(&tmp), &stack, &http, &["one", wrong], true).unwrap_err();
            assert_eq!(error.exit_code(), crate::error::EXIT_USAGE, "{wrong}");
        }
        assert!(stack.calls().is_empty() && http.requests().is_empty());
    }

    #[test]
    fn a_failed_shard_stops_the_run_and_the_others_are_named() {
        let tmp = TempDir::new().unwrap();
        let stack = FakeStack::new();
        let http = FakeHttp::refusing("/two?host_type=Native", "the disk is full");
        let error = publish(
            &healthy(&tmp),
            &stack,
            &http,
            &["one", "two", "three"],
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("publish stopped at: two"), "{error}");
        assert!(error.contains("completed: one\n"), "{error}");
        assert!(error.contains("not attempted: three"), "{error}");
        assert_eq!(repaired(&stack), ["one"]);
    }

    #[test]
    fn a_failed_repair_fails_the_publish_and_names_the_remaining_databases() {
        let tmp = TempDir::new().unwrap();
        let stack = FakeStack::new().fail_on("debug_repair_after_publish", "operator only");
        let http = FakeHttp::new();
        let error = publish(&healthy(&tmp), &stack, &http, &["one", "two"], true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("schedule repair failed"), "{error}");
        assert!(error.contains("not attempted: two"), "{error}");
        assert_eq!(http.published().len(), 1);
    }

    #[test]
    fn a_failing_preflight_publishes_nothing_unless_it_is_skipped() {
        let tmp = TempDir::new().unwrap();
        let project = healthy(&tmp);
        let http = FakeHttp::new();
        let stack = FakeStack::new().fail_on("cargo check", "invalid native build");
        let error = publish(&project, &stack, &http, &["one"], false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("Nothing was published"), "{error}");
        assert!(http.requests().is_empty());

        let stack = FakeStack::new().fail_on("cargo check", "invalid native build");
        publish(&project, &stack, &http, &["one"], true).unwrap();
        assert!(!stack.rendered().iter().any(|r| r.contains("cargo check")));
        assert_eq!(http.published().len(), 1);
    }

    #[test]
    fn publish_refuses_a_stale_package_delta_artifact() {
        // A generated artifact without a Build Identity sidecar is stale by definition.
        let tmp = TempDir::new().unwrap();
        let project = healthy(&tmp);
        let generated = project.packages_dir().join("fire_nova/data/.generated");
        std::fs::create_dir_all(&generated).unwrap();
        std::fs::write(
            generated.join("spell.json"),
            format!(
                r#"{{"version":1,"package":"fire_nova","source_hash":"{}","claims":[{{"table":"game_spell","key":{{"spell_id":133}},"operation":"update","fields":{{"gcd_ms":{{"type":"u32","value":1500}}}}}}]}}"#,
                "a".repeat(64)
            ),
        )
        .unwrap();
        let http = FakeHttp::new();
        let error = publish(&project, &FakeStack::new(), &http, &["one"], false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("Nothing was published"), "{error}");
        assert!(http.requests().is_empty());
    }
}
