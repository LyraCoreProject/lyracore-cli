//! Two installed Releases and one `lyracore`: a project folder keeps the Release that it names.
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Mutex, MutexGuard, PoisonError};
use tempfile::TempDir;

/// A program that one thread still writes cannot run while another thread's fork holds the file.
static ONE_MACHINE: Mutex<()> = Mutex::new(());

struct Machine {
    tmp: TempDir,
    _alone: MutexGuard<'static, ()>,
}

impl Machine {
    /// This CLI as 0.1.1, and a 0.1.0 whose launcher prints its arguments.
    fn new() -> Self {
        let machine = Self {
            tmp: TempDir::new().unwrap(),
            _alone: ONE_MACHINE.lock().unwrap_or_else(PoisonError::into_inner),
        };
        let new = machine.release("0.1.1", "b");
        std::fs::create_dir(new.join("libexec")).unwrap();
        std::fs::copy(env!("CARGO_BIN_EXE_lyracore"), new.join("libexec/lyracore")).unwrap();
        let old = machine.release("0.1.0", "a");
        std::fs::create_dir(old.join("bin")).unwrap();
        let launcher = old.join("bin/lyracore");
        std::fs::write(&launcher, "#!/bin/sh\necho \"0.1.0 ran: $*\"\nexit 7\n").unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        machine
    }

    fn releases(&self) -> PathBuf {
        self.tmp.path().join("releases")
    }

    fn release(&self, version: &str, commit: &str) -> PathBuf {
        let dir = self.releases().join(format!("lyracore-{version}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("release.json"),
            serde_json::json!({
                "version": version, "core_commit": commit.repeat(40), "os": "linux",
                "arch": "x86_64", "module_features": [], "packages": []
            })
            .to_string(),
        )
        .unwrap();
        dir
    }

    fn folder_of(&self, version: &str, commit: &str) -> PathBuf {
        let folder = self.tmp.path().join(format!("realm-{version}"));
        std::fs::create_dir_all(folder.join(".lyracore")).unwrap();
        std::fs::write(
            folder.join(".lyracore/project.json"),
            serde_json::json!({"release": version, "core_commit": commit.repeat(40)}).to_string(),
        )
        .unwrap();
        folder
    }

    fn run(&self, folder: &Path, args: &[&str]) -> Output {
        Command::new(self.releases().join("lyracore-0.1.1/libexec/lyracore"))
            .args(args)
            .current_dir(folder)
            .output()
            .unwrap()
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn a_folder_runs_the_installed_release_that_it_names() {
    let machine = Machine::new();
    let folder = machine.folder_of("0.1.0", "a");
    for args in [
        &["start", "--lan", "192.168.1.50"][..],
        &["stop"],
        &["status"],
        &["account", "create", "ALICE"],
        &["--version"],
    ] {
        let output = machine.run(&folder.join(".lyracore"), args);
        assert_eq!(
            text(&output.stdout),
            format!("0.1.0 ran: {}\n", args.join(" "))
        );
        assert_eq!(output.status.code(), Some(7), "{args:?}");
    }
}

#[test]
fn the_new_release_answers_for_an_update_help_and_its_own_folders() {
    let machine = Machine::new();
    let old = machine.folder_of("0.1.0", "a");
    for args in [&["update", "--check"][..], &["help"], &["update", "--help"]] {
        let output = machine.run(&old, args);
        assert!(!text(&output.stdout).contains("0.1.0 ran"), "{args:?}");
    }
    let new = machine.folder_of("0.1.1", "b");
    for folder in [new.as_path(), machine.tmp.path()] {
        let output = machine.run(folder, &["--version"]);
        assert!(text(&output.stdout).starts_with("LyraCore 0.1.1 "));
    }
}

#[test]
fn a_folder_whose_release_was_deleted_names_the_next_command() {
    let machine = Machine::new();
    let folder = machine.folder_of("0.1.0", "a");
    std::fs::remove_dir_all(machine.releases().join("lyracore-0.1.0")).unwrap();
    let output = machine.run(&folder, &["account", "create", "ALICE"]);
    assert!(!output.status.success());
    let error = text(&output.stderr);
    assert!(error.contains("is not installed"), "{error}");
    assert!(error.contains("run `lyracore update`"), "{error}");
}

#[test]
fn an_unfinished_update_keeps_the_old_release_out() {
    let machine = Machine::new();
    let folder = machine.folder_of("0.1.0", "a");
    std::fs::write(folder.join(".lyracore/update.json"), "{}").unwrap();
    let output = machine.run(&folder, &["start"]);
    assert!(output.stdout.is_empty());
    assert!(text(&output.stderr).contains("did not finish"));
}

#[test]
fn a_command_and_an_update_of_one_folder_keep_each_other_out() {
    use rustix::fs::{flock, FlockOperation};
    let machine = Machine::new();
    let folder = machine.folder_of("0.1.1", "b");
    let state = folder.join(".lyracore");
    let update = std::fs::File::create(state.join("update.lock")).unwrap();

    flock(&update, FlockOperation::NonBlockingLockExclusive).unwrap();
    for args in [&["import"][..], &["packages", "apply"], &["editor"]] {
        let error = text(&machine.run(&folder, args).stderr);
        assert!(
            error.contains("`lyracore update` runs"),
            "{args:?}: {error}"
        );
    }
    flock(&update, FlockOperation::Unlock).unwrap();

    // The command holds its lock until it ends: this `spacetime` waits for the file `go`.
    std::fs::write(state.join("native-cli.toml"), "").unwrap();
    let tool = machine.releases().join("lyracore-0.1.1/libexec/spacetime");
    std::fs::write(
        &tool,
        "#!/bin/sh\n: > .lyracore/started\nwhile [ ! -e .lyracore/go ]; do sleep 0.05; done\n",
    )
    .unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut sql = Command::new(machine.releases().join("lyracore-0.1.1/libexec/lyracore"))
        .args(["sql", "SELECT 1"])
        .current_dir(&folder)
        .spawn()
        .unwrap();
    while !state.join("started").exists() {
        assert!(sql.try_wait().unwrap().is_none(), "the command ended early");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let held = flock(&update, FlockOperation::NonBlockingLockExclusive).is_err();
    std::fs::write(state.join("go"), "").unwrap();
    assert!(sql.wait().unwrap().success());
    assert!(held, "an update could begin while the command ran");
    flock(&update, FlockOperation::NonBlockingLockExclusive).unwrap();
}
