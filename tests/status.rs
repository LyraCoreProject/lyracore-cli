//! `lyracore status` in a project folder, with the real binary.
use std::process::Command;
use tempfile::TempDir;

#[test]
fn status_repeats_the_low_disk_warning_of_the_daily_host_log() {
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
            "module_features": [], "packages": []
        })
        .to_string(),
    )
    .unwrap();
    let state = tmp.path().join("realm/.lyracore");
    std::fs::create_dir_all(state.join("logs/realm")).unwrap();
    std::fs::write(
        state.join("project.json"),
        // Port 1 keeps the test away from a Realm on this machine.
        serde_json::json!({"release": "0.1.1", "core_commit": commit, "http_port": 1}).to_string(),
    )
    .unwrap();
    let status = || {
        let output = Command::new(&cli)
            .arg("status")
            .current_dir(tmp.path().join("realm"))
            .output()
            .unwrap();
        let shown = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(output.status.success(), "{shown}{output:?}");
        shown
    };
    std::fs::write(
        state.join("logs/realm/host.2026-12-26.log"),
        "WARN Replica 1 is low on disk space: 5 MiB free, 999999999999 MiB needed. Free some\n",
    )
    .unwrap();

    // The Host has made no data folder yet, so there is nothing to compare with.
    assert!(!status().contains("low disk space"));
    std::fs::create_dir(state.join("native-data")).unwrap();
    assert!(status().contains("999999999999 MiB needed"));
    std::fs::create_dir(state.join("native-data/replicas")).unwrap();
    assert!(status().contains("999999999999 MiB needed"));
}
