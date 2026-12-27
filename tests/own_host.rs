//! With the real binary: a command that sends the Operator's token sends it to the project's own Host.
use lyracore_cli::proc::{ProcessInspector, RealProcessInspector};
use std::io::Write;
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tempfile::TempDir;

#[test]
fn a_command_reaches_only_the_recorded_host() {
    let tmp = TempDir::new().unwrap();
    let release = tmp.path().join("releases/lyracore-0.1.1");
    let cli = release.join("libexec/lyracore");
    std::fs::create_dir_all(cli.parent().unwrap()).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_lyracore"), &cli).unwrap();
    let commit = "b".repeat(40);
    std::fs::write(
        release.join("release.json"),
        serde_json::json!({
            "version": "0.1.1", "core_commit": commit, "os": "linux", "arch": "x86_64",
            "module_features": [], "packages": ["greeter"]
        })
        .to_string(),
    )
    .unwrap();
    let other = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = other.local_addr().unwrap().port();
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    std::thread::spawn(move || {
        for _ in other.incoming() {
            counted.fetch_add(1, Ordering::SeqCst);
        }
    });
    let state = tmp.path().join("realm/.lyracore");
    std::fs::create_dir_all(&state).unwrap();
    let project = serde_json::json!({"release": "0.1.1", "core_commit": commit, "http_port": port});
    std::fs::write(state.join("project.json"), project.to_string()).unwrap();
    let token = "a-token-long-enough-to-be-one";
    std::fs::write(state.join("native-owner-token"), token).unwrap();
    std::fs::write(
        state.join("native-cli.toml"),
        format!("spacetimedb_token = \"{token}\""),
    )
    .unwrap();

    let package = tmp.path().join("realm/packages/greeter");
    std::fs::create_dir_all(package.join("src")).unwrap();
    std::fs::write(package.join("src/mod.rs"), "").unwrap();
    let run = |command: &str| {
        let output = Command::new(&cli)
            .args(command.split(' '))
            .current_dir(tmp.path().join("realm"))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        // Not even a connection, so no byte of the token.
        assert_eq!(calls.load(Ordering::SeqCst), 0, "{command}");
        output
    };
    let refused = |command: &str| {
        let output = run(command);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{command}");
        assert!(error.contains("recorded Native Host"), "{command}: {error}");
    };
    let commands = [
        "sql SELECT",
        "account create somebody --password-stdin",
        "character gm Somebody true",
        "import",
        "import check",
        "import vmaps",
        "packages config some-package",
    ];
    // The recorded process ended, and another program holds the port.
    let gone = serde_json::json!({
        "native_runtime": true, "spacetime": {"pid": u32::MAX / 2, "identity": "gone"}
    });
    std::fs::write(state.join("state.json"), gone.to_string()).unwrap();
    commands.into_iter().for_each(refused);

    // The recorded process lives, but another program holds the port.
    let mut host = Command::new("sleep").arg("60").spawn().unwrap();
    let identity = RealProcessInspector.identity(host.id()).unwrap();
    let recorded = serde_json::json!({
        "native_runtime": true,
        "spacetime": {"pid": host.id(), "identity": identity}
    });
    std::fs::write(state.join("state.json"), recorded.to_string()).unwrap();
    commands.into_iter().for_each(refused);
    refused("packages disable greeter --yes");
    let crashed = String::from_utf8(run("packages disable greeter --yes").stderr).unwrap();
    assert!(crashed.contains("without a teardown"), "{crashed}");
    assert!(package.is_dir(), "a refused command moves nothing");
    let status = run("status");
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(text.contains("Native Host: Starting"), "{text}");
    host.kill().unwrap();
    host.wait().unwrap();

    // The Host holds the port when `account create` starts, and loses it before the password comes.
    // This test is the Host. Another program is recorded in its place, which has the same effect.
    let ours = std::process::id();
    let record = |pid: u32| {
        let identity = RealProcessInspector.identity(pid).unwrap();
        let recorded = serde_json::json!({
            "native_runtime": true, "spacetime": {"pid": pid, "identity": identity}
        });
        std::fs::write(state.join("state.json"), recorded.to_string()).unwrap();
    };
    record(ours);
    let mut account = Command::new(&cli)
        .args(["account", "create", "somebody", "--password-stdin"])
        .current_dir(tmp.path().join("realm"))
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(account.try_wait().unwrap().is_none(), "it ended early");
    let mut host = Command::new("sleep").arg("60").spawn().unwrap();
    record(host.id());
    let mut password = account.stdin.take().unwrap();
    password.write_all(b"secret\n").unwrap();
    drop(password);
    let output = account.wait_with_output().unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("recorded Native Host"), "{error}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    host.kill().unwrap();
    host.wait().unwrap();

    // Without a record, a Host that the same user runs as a service gets the request.
    std::fs::remove_file(state.join("state.json")).unwrap();
    Command::new(&cli)
        .args(["character", "gm", "Somebody", "true"])
        .current_dir(tmp.path().join("realm"))
        .output()
        .unwrap();
    let expected = usize::from(cfg!(target_os = "linux"));
    assert_eq!(calls.load(Ordering::SeqCst), expected);
}
