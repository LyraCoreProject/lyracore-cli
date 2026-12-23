//! `lyracore editor`: build the pinned Meld world editor once, then run it against the local
//! Native Host. The `MELD_*` variables are Meld's launch contract; see docs/commands.md#editor.
use crate::cmd::client;
use crate::config::Config;
use crate::proc::{CommandSpec, ProcessInspector, ProcessRunner};
use crate::project::ProjectLayout;
use crate::{Error, Result};
use std::path::{Path, PathBuf};

const MELD_REPOSITORY: &str = "https://github.com/LyraCoreProject/Meld.git";

const MELD_BINARY: &str = "build/bin/Meld";

/// Meld's Makefile target that builds the frontend and the program into `MELD_BINARY`.
#[cfg(target_os = "macos")]
const MAKE_TARGET: &str = "build-darwin";
#[cfg(not(target_os = "macos"))]
const MAKE_TARGET: &str = "build";

pub fn run(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    inspector: &dyn ProcessInspector,
) -> Result<()> {
    let rev = read_pin(project)?;
    if !project.has_native_host() {
        return Err(Error::Usage(
            "lyracore editor needs a Native Host checkout (native-host/prepare-host.py)".into(),
        ));
    }
    crate::cmd::publish::require_native_host(project, inspector, &project.stdb_uri()).map_err(
        |error| {
            Error::Usage(format!(
                "lyracore editor needs the local Native Host running; run `lyracore dev up` \
                 first ({error})"
            ))
        },
    )?;
    crate::token::native_owner(project)?;
    let wow_path = wow_client_folder(project)?;

    let install = project.editor_install(&rev);
    if !install.join(MELD_BINARY).is_file() {
        build(runner, &rev, &install)?;
    }

    let token_file = project.token_file();
    let token_file = std::fs::canonicalize(&token_file).unwrap_or(token_file);
    let mut launch = CommandSpec::new(install.join(MELD_BINARY).to_string_lossy())
        .cwd(install.clone())
        .env("MELD_LYRACORE_URL", project.stdb_uri())
        .env("MELD_LYRACORE_DATABASE", ProjectLayout::DATABASE)
        .env("MELD_LYRACORE_TOKEN_FILE", token_file.to_string_lossy());
    if let Some(wow_path) = wow_path {
        launch = launch.env("MELD_WOW_PATH", wow_path.to_string_lossy());
    }
    println!(
        "starting Meld on {} (close it or press Ctrl+C to stop)",
        project.stdb_uri()
    );
    runner.run_streaming(&launch)
}

fn read_pin(project: &ProjectLayout) -> Result<String> {
    let pin = project.editor_pin();
    let refuse = || {
        Error::Usage(format!(
            "{} must hold one 40-character lowercase hex Meld commit SHA",
            pin.display()
        ))
    };
    let text = std::fs::read_to_string(&pin).map_err(|_| refuse())?;
    let rev = text.lines().next().unwrap_or("");
    if rev.len() != 40 || !rev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(refuse());
    }
    Ok(rev.to_string())
}

/// `client-data` names the client's `Data/` folder; Meld wants the folder that contains it.
fn wow_client_folder(project: &ProjectLayout) -> Result<Option<PathBuf>> {
    let Some(raw) = Config::load(&project.config_file())?.client_data else {
        return Ok(None);
    };
    let data = client::configured_client_data(project, &raw)?;
    data.parent()
        .map(|root| Some(root.to_path_buf()))
        .ok_or_else(|| {
            Error::State(format!(
                "client-data {} has no parent folder",
                data.display()
            ))
        })
}

/// Builds in a sibling `.partial` folder and renames it into place, so an interrupted build is
/// never mistaken for an installed one.
fn build(runner: &dyn ProcessRunner, rev: &str, install: &Path) -> Result<()> {
    let staging = install.with_extension("partial");
    if let Some(parent) = install.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(install.with_extension("lock"))?;
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive)
        .map_err(std::io::Error::from)?;
    if install.join(MELD_BINARY).is_file() {
        return Ok(());
    }

    require_prerequisites(runner)?;
    println!("preparing Meld (this may take a few minutes)...");
    std::fs::create_dir_all(&staging)?;
    fetch_and_build(runner, rev, &staging)?;
    if !staging.join(MELD_BINARY).is_file() {
        return Err(Error::Process(format!(
            "`make {MAKE_TARGET}` reported success but left no {MELD_BINARY}"
        )));
    }
    if install.exists() {
        std::fs::remove_dir_all(install)?;
    }
    std::fs::rename(&staging, install)?;
    Ok(())
}

fn fetch_and_build(runner: &dyn ProcessRunner, rev: &str, staging: &Path) -> Result<()> {
    let git = |command: CommandSpec| -> Result<()> {
        runner
            .run_and_wait(&command.cwd(staging).env("GIT_TERMINAL_PROMPT", "0"))
            .map(drop)
            .map_err(|error| {
                Error::Process(format!(
                    "could not fetch Meld {rev} from {MELD_REPOSITORY}: {error}"
                ))
            })
    };
    // A failed build stays in staging. Reuse it only if its checkout is at the pinned commit.
    let head = CommandSpec::new("git")
        .arg("--git-dir=.git")
        .arg("rev-parse")
        .arg("--verify")
        .arg("HEAD")
        .cwd(staging);
    if !runner
        .run_and_wait(&head)
        .is_ok_and(|sha| sha.trim() == rev)
    {
        git(CommandSpec::new("git").arg("init").arg("--quiet"))?;
        git(CommandSpec::new("git")
            .arg("fetch")
            .arg("--quiet")
            .arg("--depth")
            .arg("1")
            .arg("--")
            .arg(MELD_REPOSITORY)
            .arg(rev))?;
        git(CommandSpec::new("git")
            .arg("checkout")
            .arg("--detach")
            .arg("FETCH_HEAD"))?;
    }

    let build = CommandSpec::new("make").cwd(staging).arg(MAKE_TARGET);
    runner
        .run_streaming(&build)
        .map_err(|error| Error::Process(format!("building Meld failed: {error}")))
}

fn require_prerequisites(runner: &dyn ProcessRunner) -> Result<()> {
    for (program, arg, hint) in [
        ("git", "--version", "install Git with your package manager"),
        (
            "make",
            "--version",
            "install make with your package manager",
        ),
        ("go", "version", "install Go from https://go.dev/dl/"),
        (
            "bun",
            "--version",
            "install Bun with `curl -fsSL https://bun.sh/install | bash`",
        ),
    ] {
        if runner
            .run_capturing_stderr(&CommandSpec::new(program).arg(arg))
            .is_err()
        {
            return Err(Error::PrerequisiteMissing(format!(
                "`{program}` is needed to build Meld; {hint}"
            )));
        }
    }
    #[cfg(target_os = "linux")]
    for (command, needed, debian, fedora, arch) in [
        (
            CommandSpec::new("cc").arg("--version"),
            "a C compiler (`cc`)",
            "build-essential",
            "gcc",
            "gcc",
        ),
        (
            CommandSpec::new("pkg-config").arg("--version"),
            "`pkg-config`",
            "pkg-config",
            "pkgconf-pkg-config",
            "pkgconf",
        ),
        (
            CommandSpec::new("pkg-config")
                .arg("--exists")
                .arg("gtk+-3.0"),
            "`gtk+-3.0`",
            "libgtk-3-dev",
            "gtk3-devel",
            "gtk3",
        ),
        (
            CommandSpec::new("pkg-config")
                .arg("--exists")
                .arg("webkit2gtk-4.1"),
            "`webkit2gtk-4.1`",
            "libwebkit2gtk-4.1-dev",
            "webkit2gtk4.1-devel",
            "webkit2gtk-4.1",
        ),
    ] {
        if runner.run_capturing_stderr(&command).is_err() {
            return Err(Error::PrerequisiteMissing(format!(
                "Meld needs {needed} to build. Install `{debian}` on Debian/Ubuntu, `{fedora}` on Fedora, or `{arch}` on Arch."
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc::fake::{Call, FakeStack};
    use crate::state::{ProcessRecord, RuntimeState};
    use tempfile::TempDir;

    const REV: &str = "0123456789abcdef0123456789abcdef01234567";
    const TOKEN: &str = "eyJmYWtl.owner-token-must-stay-in-its-file.SIG";

    struct Fixture {
        tmp: TempDir,
        project: ProjectLayout,
        stack: FakeStack,
    }

    impl Fixture {
        /// A Native Host checkout with a running Host, its owner token and a valid pin.
        fn new() -> Self {
            let tmp = TempDir::new().unwrap();
            std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
            std::fs::create_dir_all(tmp.path().join("native-host")).unwrap();
            std::fs::write(tmp.path().join("native-host/prepare-host.py"), "").unwrap();
            let project = ProjectLayout::from_root(tmp.path()).unwrap();
            std::fs::write(project.editor_pin(), format!("{REV}\n")).unwrap();
            std::fs::create_dir_all(&project.state_dir).unwrap();
            std::fs::write(project.token_file(), TOKEN).unwrap();
            std::fs::write(
                project.native_cli_config(),
                format!("spacetimedb_token = \"{TOKEN}\""),
            )
            .unwrap();
            RuntimeState {
                native_runtime: true,
                spacetime: Some(ProcessRecord {
                    pid: 42,
                    identity: "native host".into(),
                }),
                ..Default::default()
            }
            .save(&project.state_file())
            .unwrap();
            let meld = tmp.path().join("meld-source");
            std::fs::create_dir_all(meld.join(MELD_BINARY).parent().unwrap()).unwrap();
            std::fs::write(meld.join(MELD_BINARY), "").unwrap();
            let stack = FakeStack::new()
                .with_process(42, "native host")
                .with_port(ProjectLayout::STDB_PORT)
                .with_git_clone(&meld);
            Self {
                tmp,
                project,
                stack,
            }
        }

        fn run(&self) -> Result<()> {
            run(&self.project, &self.stack.runner(), &self.stack.inspector())
        }

        fn install(&self) -> PathBuf {
            self.project.editor_install(REV)
        }

        fn installed(&self) -> &Self {
            std::fs::create_dir_all(self.install().join(MELD_BINARY).parent().unwrap()).unwrap();
            std::fs::write(self.install().join(MELD_BINARY), "").unwrap();
            self
        }

        fn launch(&self) -> CommandSpec {
            self.stack
                .calls()
                .into_iter()
                .find_map(|call| match call {
                    Call::Stream(spec) if spec.program().ends_with("Meld") => Some(spec),
                    _ => None,
                })
                .expect("Meld was launched")
        }
    }

    #[test]
    fn a_missing_or_malformed_pin_is_refused_before_any_process_runs() {
        for pin in [
            None,
            Some(""),
            Some("0123456789abcdef"),
            Some("0123456789ABCDEF0123456789ABCDEF01234567"),
            Some("main"),
        ] {
            let fixture = Fixture::new();
            match pin {
                Some(text) => std::fs::write(fixture.project.editor_pin(), text).unwrap(),
                None => std::fs::remove_file(fixture.project.editor_pin()).unwrap(),
            }

            let error = fixture.run().unwrap_err();

            assert!(
                error
                    .to_string()
                    .contains(".lyracore-editor-rev must hold one"),
                "{pin:?}: {error}"
            );
            assert_eq!(error.exit_code(), crate::error::EXIT_USAGE);
            assert!(fixture.stack.calls().is_empty(), "{pin:?}");
        }
    }

    #[test]
    fn a_stopped_native_host_points_at_dev_up_and_fetches_nothing() {
        let fixture = Fixture::new();
        let stack = FakeStack::new();

        let error = run(&fixture.project, &stack.runner(), &stack.inspector())
            .unwrap_err()
            .to_string();

        assert!(error.contains("run `lyracore dev up` first"), "{error}");
        assert!(stack.calls().is_empty());
        assert!(!fixture.project.state_dir.join("editor").exists());
    }

    #[test]
    fn a_missing_owner_token_points_at_dev_up_and_fetches_nothing() {
        let fixture = Fixture::new();
        std::fs::remove_file(fixture.project.token_file()).unwrap();

        let error = fixture.run().unwrap_err().to_string();

        assert!(error.contains("run `lyracore dev up` first"), "{error}");
        assert!(fixture.stack.calls().is_empty());
    }

    #[test]
    fn a_missing_prerequisite_is_named_before_anything_is_fetched() {
        for (needle, named) in [
            ("git --version", "`git`"),
            ("go version", "`go`"),
            ("make --version", "`make`"),
            ("bun --version", "`bun`"),
        ] {
            let mut fixture = Fixture::new();
            fixture.stack = fixture.stack.clone().fail_on(needle, "not found");

            let error = fixture.run().unwrap_err().to_string();

            assert!(error.contains(named), "{needle}: {error}");
            assert!(
                !fixture
                    .stack
                    .rendered()
                    .iter()
                    .any(|command| command.contains("fetch")),
                "{needle}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn missing_linux_build_dependencies_name_each_distributions_package_before_fetch() {
        for (command, names) in [
            (
                "cc --version",
                ["C compiler", "`build-essential`", "`gcc`", "`gcc`"],
            ),
            (
                "pkg-config --version",
                [
                    "`pkg-config`",
                    "`pkg-config`",
                    "`pkgconf-pkg-config`",
                    "`pkgconf`",
                ],
            ),
            (
                "pkg-config --exists gtk+-3.0",
                ["`gtk+-3.0`", "`libgtk-3-dev`", "`gtk3-devel`", "`gtk3`"],
            ),
            (
                "pkg-config --exists webkit2gtk-4.1",
                [
                    "`webkit2gtk-4.1`",
                    "`libwebkit2gtk-4.1-dev`",
                    "`webkit2gtk4.1-devel`",
                    "`webkit2gtk-4.1`",
                ],
            ),
        ] {
            let fixture = Fixture::new();
            fixture.stack.clone().fail_on(command, "not found");

            let error = fixture.run().unwrap_err().to_string();

            let [needed, debian, fedora, arch] = names;
            for expected in [
                needed.to_owned(),
                format!("{debian} on Debian/Ubuntu"),
                format!("{fedora} on Fedora"),
                format!("{arch} on Arch"),
            ] {
                assert!(error.contains(&expected), "{command}: {error}");
            }
            assert!(!fixture
                .stack
                .rendered()
                .iter()
                .any(|cmd| cmd.starts_with("git fetch")));
        }
    }

    #[test]
    fn the_first_run_fetches_the_pinned_commit_builds_it_and_launches_it() {
        let fixture = Fixture::new();

        fixture.run().unwrap();

        let staging = fixture.install().with_extension("partial");
        let rendered = fixture.stack.rendered();
        let work: Vec<&String> = rendered
            .iter()
            .filter(|command| !command.contains("version") && !command.starts_with("pkg-config "))
            .collect();
        assert_eq!(
            work,
            vec![
                "git --git-dir=.git rev-parse --verify HEAD",
                "git init --quiet",
                &format!(
                    "git fetch --quiet --depth 1 -- https://github.com/LyraCoreProject/Meld.git {REV}"
                ),
                "git checkout --detach FETCH_HEAD",
                &format!("make {MAKE_TARGET}"),
                &fixture.install().join(MELD_BINARY).to_string_lossy(),
            ]
        );
        let fetch = fixture
            .stack
            .calls()
            .into_iter()
            .find_map(|call| match call {
                Call::Wait(spec) if spec.render().contains("fetch") => Some(spec),
                _ => None,
            })
            .unwrap();
        assert_eq!(fetch.cwd_value(), Some(staging.as_path()));
        assert!(fixture.install().join(MELD_BINARY).is_file());
        assert!(!staging.exists());
    }

    #[test]
    fn an_installed_build_is_launched_without_fetching_or_building() {
        let fixture = Fixture::new();
        fixture.installed();

        fixture.run().unwrap();

        assert_eq!(
            fixture.stack.rendered(),
            vec![fixture
                .install()
                .join(MELD_BINARY)
                .to_string_lossy()
                .into_owned()]
        );
    }

    #[test]
    fn a_failed_build_keeps_the_checkout_for_a_retry() {
        let mut fixture = Fixture::new();
        fixture.stack = fixture.stack.clone().fail_on("make build", "compile error");

        let error = fixture.run().unwrap_err().to_string();

        assert!(error.contains("building Meld failed"), "{error}");
        assert!(!fixture.install().exists());
        assert!(fixture.install().with_extension("partial").is_dir());

        fixture.stack = FakeStack::new()
            .with_process(42, "native host")
            .with_port(ProjectLayout::STDB_PORT)
            .with_stdout(
                "git --git-dir=.git rev-parse --verify HEAD",
                &format!("{REV}\n"),
            );
        fixture.run().unwrap();

        assert!(fixture.install().join(MELD_BINARY).is_file());
        assert!(!fixture
            .stack
            .rendered()
            .iter()
            .any(|command| command.starts_with("git fetch")));
    }

    #[test]
    fn a_build_without_the_meld_binary_is_not_installed() {
        let mut fixture = Fixture::new();
        let empty = fixture.tmp.path().join("empty-source");
        std::fs::create_dir_all(&empty).unwrap();
        fixture.stack = fixture.stack.clone().with_git_clone(&empty);

        let error = fixture.run().unwrap_err().to_string();

        assert!(error.contains("left no"), "{error}");
        assert!(!fixture.install().exists());
    }

    #[test]
    fn meld_gets_the_realm_address_and_the_token_file_but_never_the_token() {
        let fixture = Fixture::new();
        fixture.installed();
        let data = fixture.tmp.path().join("wow/Data");
        std::fs::create_dir_all(&data).unwrap();
        for archive in ["dbc.MPQ", "terrain.MPQ", "model.MPQ", "wmo.MPQ"] {
            std::fs::write(data.join(archive), "").unwrap();
        }
        Config {
            client_data: Some(data.to_string_lossy().into_owned()),
        }
        .save(&fixture.project.config_file())
        .unwrap();

        fixture.run().unwrap();

        let launch = fixture.launch();
        let token_file = std::fs::canonicalize(fixture.project.token_file()).unwrap();
        let wow = std::fs::canonicalize(fixture.tmp.path().join("wow")).unwrap();
        assert_eq!(
            launch.env_value("MELD_LYRACORE_URL"),
            Some("http://127.0.0.1:3000")
        );
        assert_eq!(launch.env_value("MELD_LYRACORE_DATABASE"), Some("lyracore"));
        assert_eq!(
            launch.env_value("MELD_LYRACORE_TOKEN_FILE"),
            Some(token_file.to_string_lossy().as_ref())
        );
        assert_eq!(
            launch.env_value("MELD_WOW_PATH"),
            Some(wow.to_string_lossy().as_ref())
        );
        assert!(launch.args().is_empty());
        assert!(!format!("{launch:?}").contains(TOKEN));
    }

    #[test]
    fn meld_gets_no_wow_path_when_client_data_is_unset() {
        let fixture = Fixture::new();
        fixture.installed();

        fixture.run().unwrap();

        assert_eq!(fixture.launch().env_value("MELD_WOW_PATH"), None);
    }
}
