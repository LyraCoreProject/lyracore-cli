use std::process::Command;

#[test]
fn focused_help_needs_no_checkout_and_performs_no_work() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        vec!["packages", "--help"],
        vec!["import", "--help"],
        vec!["dev", "up", "--help"],
        vec!["dev", "watch", "--help"],
        vec!["help", "packages", "apply"],
        vec!["update", "--help"],
        vec!["bindings", "--help"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_lyracore"))
            .args(&args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("USAGE:"));
    }
    let output = Command::new(env!("CARGO_BIN_EXE_lyracore-ops"))
        .args(["service", "reconcile", "--help"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    let output = Command::new(env!("CARGO_BIN_EXE_lyracore"))
        .args(["service", "reconcile"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("lyracore-ops service reconcile"));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn version_uses_the_checkout_pin_without_running_tools() {
    let dir = tempfile::tempdir().unwrap();
    let pin = "f".repeat(40);
    std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\n").unwrap();
    std::fs::write(dir.path().join(".lyracore-cli-rev"), &pin).unwrap();
    for arg in ["version", "--version"] {
        let output = Command::new(env!("CARGO_BIN_EXE_lyracore"))
            .arg(arg)
            .current_dir(dir.path())
            .env("PATH", dir.path())
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("lyracore-cli {} ({pin})\n", env!("CARGO_PKG_VERSION"))
        );
    }
}

#[test]
fn release_identifies_itself_before_looking_for_a_project_or_tools() {
    let dir = tempfile::tempdir().unwrap();
    let tools = dir.path().join("libexec");
    std::fs::create_dir(&tools).unwrap();
    let exe = tools.join("lyracore");
    std::fs::copy(env!("CARGO_BIN_EXE_lyracore"), &exe).unwrap();
    let commit = "a".repeat(40);
    std::fs::write(
        dir.path().join("release.json"),
        serde_json::json!({
            "version": "0.1.7", "core_commit": commit, "os": "linux", "arch": "x86_64",
            "module_features": [], "packages": []
        })
        .to_string(),
    )
    .unwrap();
    let run = |cwd: &std::path::Path, args: &[&str]| {
        Command::new(&exe)
            .args(args)
            .current_dir(cwd)
            .env("PATH", &tools)
            .output()
            .unwrap()
    };
    for arg in ["version", "--version"] {
        let output = run(dir.path(), &[arg]);
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("LyraCore 0.1.7 ({commit})\n")
        );
    }
    assert!(run(dir.path(), &["init", "realm"]).status.success());
    let realm = dir.path().join("realm");
    for cwd in [dir.path(), realm.as_path()] {
        let output = run(cwd, &["doctor"]);
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(String::from_utf8(output.stderr).unwrap(), "lyracore: `lyracore doctor` checks a Source Checkout. An Official Release needs no build tools; see the quickstart for what it needs at run time.\n");
    }
    for arg in ["start", "stop", "status"] {
        let output = run(&realm, &[arg]);
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&output.stderr).contains("procps-ng"));
    }
    assert!(!realm.join(".lyracore/start.lock").exists());
}
