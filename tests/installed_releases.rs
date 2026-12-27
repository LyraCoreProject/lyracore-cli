//! Two installed Releases and one `lyracore`: a project folder keeps the Release that it names.
use lyracore_cli::proc::{ProcessInspector, RealProcessInspector};
use sha2::{Digest, Sha256};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Mutex, MutexGuard, PoisonError};
use tempfile::TempDir;

/// A program that one thread still writes cannot run while another thread's fork holds the file.
static ONE_MACHINE: Mutex<()> = Mutex::new(());

const NEW: &str = "lyracore-0.1.2-linux-x86_64";

fn manifest(version: &str, commit: &str) -> serde_json::Value {
    serde_json::json!({
        "version": version, "core_commit": commit.repeat(40), "os": "linux",
        "arch": "x86_64", "module_features": [], "packages": []
    })
}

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
            manifest(version, commit).to_string(),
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

    /// Publishes a 0.1.2 whose launcher has this body, and links `lyracore` to 0.1.1.
    fn publish(&self, launcher: &str) {
        let name = format!("{NEW}.tar.gz");
        let served = self.served();
        let release = served.join(NEW);
        std::fs::create_dir_all(release.join("bin")).unwrap();
        std::fs::write(
            release.join("release.json"),
            manifest("0.1.2", "c").to_string(),
        )
        .unwrap();
        let path = release.join("bin/lyracore");
        std::fs::write(&path, format!("#!/bin/sh\n{launcher}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let packed = Command::new("tar")
            .args(["-czf", &name, NEW])
            .current_dir(&served)
            .status()
            .unwrap();
        assert!(packed.success());
        let digest: String = Sha256::digest(std::fs::read(served.join(&name)).unwrap())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        std::fs::write(
            served.join(format!("{name}.sha256")),
            format!("{digest}  {name}\n"),
        )
        .unwrap();
        std::fs::create_dir_all(self.link().parent().unwrap()).unwrap();
        symlink(self.launcher("lyracore-0.1.1"), self.link()).unwrap();
    }

    fn served(&self) -> PathBuf {
        self.tmp.path().join("served")
    }

    fn link(&self) -> PathBuf {
        self.tmp.path().join(".local/bin/lyracore")
    }

    fn launcher(&self, release: &str) -> PathBuf {
        self.releases().join(release).join("bin/lyracore")
    }

    /// The installed Releases, without the lock file of a download.
    fn installed(&self) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(self.releases())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != ".download.lock")
            .collect();
        names.sort();
        names
    }

    fn run(&self, folder: &Path, args: &[&str]) -> Output {
        Command::new(self.releases().join("lyracore-0.1.1/libexec/lyracore"))
            .args(args)
            .current_dir(folder)
            .env("HOME", self.tmp.path())
            .env(
                "LYRACORE_DOWNLOAD_URL",
                format!("file://{}", self.served().display()),
            )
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
fn an_update_downloads_the_release_and_hands_over_to_it() {
    let machine = Machine::new();
    machine.publish("[ \"$1\" = --help ] && exit 0\necho \"0.1.2 ran: $*\"\nexit 7");
    let folder = machine.folder_of("0.1.1", "b");
    // A download that was killed.
    std::fs::create_dir(machine.releases().join(".download")).unwrap();

    let output = machine.run(&folder, &["update", "--version", "0.1.2", "--check"]);
    let shown = text(&output.stdout);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(
        shown.contains("to 0.1.2, which is not installed"),
        "{shown}"
    );
    assert!(!machine.releases().join(NEW).exists());

    let output = machine.run(&folder, &["update", "--version", "0.1.2"]);
    let shown = text(&output.stdout);
    assert!(
        shown.ends_with("0.1.2 ran: update --version 0.1.2\n"),
        "{shown}{}",
        text(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(
        machine.installed(),
        ["lyracore-0.1.0", "lyracore-0.1.1", NEW]
    );
    assert_eq!(
        std::fs::read_link(machine.link()).unwrap(),
        machine.launcher(NEW)
    );

    // Now it is installed, so the next update needs neither a version nor a network.
    std::fs::remove_dir_all(machine.served()).unwrap();
    let output = machine.run(&folder, &["update", "--check"]);
    assert_eq!(
        text(&output.stdout),
        "0.1.2 ran: update --version 0.1.2 --check\n"
    );
}

#[test]
fn a_download_that_cannot_be_used_changes_nothing() {
    let works = "exit 0";
    let refuses = "echo 'this machine has glibc 2.31' >&2\nexit 1";
    for (launcher, damage, expected) in [
        (works, "digest", "SHA-256"),
        (works, "archive", "cannot download"),
        (refuses, "", "this machine has glibc 2.31"),
    ] {
        let machine = Machine::new();
        machine.publish(launcher);
        let archive = machine.served().join(format!("{NEW}.tar.gz"));
        match damage {
            "digest" => std::fs::write(archive, "not the published archive").unwrap(),
            "archive" => std::fs::remove_file(archive).unwrap(),
            _ => {}
        }
        let folder = machine.folder_of("0.1.1", "b");

        let output = machine.run(&folder, &["update", "--version", "0.1.2"]);

        assert!(!output.status.success());
        let error = text(&output.stderr);
        assert!(error.contains(expected), "{error}");
        assert!(error.contains("this Realm was not changed"), "{error}");
        assert_eq!(machine.installed(), ["lyracore-0.1.0", "lyracore-0.1.1"]);
        assert_eq!(
            std::fs::read_link(machine.link()).unwrap(),
            machine.launcher("lyracore-0.1.1")
        );
        let record = std::fs::read_to_string(folder.join(".lyracore/project.json")).unwrap();
        assert!(record.contains("0.1.1"));
    }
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
    // It runs only for a recorded Host that holds the port, which is this test.
    let host = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let pid = std::process::id();
    let write = |name: &str, value: serde_json::Value| {
        std::fs::write(state.join(name), value.to_string()).unwrap();
    };
    write(
        "project.json",
        serde_json::json!({
            "release": "0.1.1", "core_commit": "b".repeat(40),
            "http_port": host.local_addr().unwrap().port()
        }),
    );
    write(
        "state.json",
        serde_json::json!({
            "native_runtime": true,
            "spacetime": {"pid": pid, "identity": RealProcessInspector.identity(pid).unwrap()}
        }),
    );
    std::fs::write(
        state.join("native-cli.toml"),
        "spacetimedb_token = 'fixture'",
    )
    .unwrap();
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

#[test]
fn a_check_of_an_unfinished_update_shows_how_to_return_to_the_copy() {
    let machine = Machine::new();
    let folder = machine.folder_of("0.1.0", "a");
    let state = folder.join(".lyracore");
    std::fs::create_dir_all(state.join("backups/update")).unwrap();
    std::fs::write(
        state.join("update.json"),
        serde_json::json!({
            "from": {"release": "0.1.0", "core_commit": "a".repeat(40)},
            "to": "0.1.1", "running": false, "client_host": "", "copied": ["native-data"]
        })
        .to_string(),
    )
    .unwrap();

    let output = machine.run(&folder, &["update", "--check"]);

    let shown = text(&output.stdout);
    assert!(output.status.success(), "{shown}{output:?}");
    for expected in [
        "1. Stop the Realm",
        "mv project.json ../../",
        "4. Start the Realm",
    ] {
        assert!(shown.contains(expected), "{expected}: {shown}");
    }
}
