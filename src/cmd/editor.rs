//! `lyracore editor`: run the bundled or locally built Meld World Editor against the local
//! Native Host. The `MELD_*` variables are Meld's launch contract; see docs/commands.md#editor.
use crate::cmd::{client, import};
use crate::config::Config;
use crate::proc::{CommandSpec, ProcessInspector, ProcessRunner};
use crate::project::ProjectLayout;
use crate::release::Release;
use crate::{Error, Result};
use std::path::{Path, PathBuf};

const MELD_REPOSITORY: &str = "https://github.com/LyraCoreProject/Meld.git";

pub(crate) const TOKEN_FILE_VAR: &str = "MELD_LYRACORE_TOKEN_FILE";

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
    run_with_notices(project, runner, inspector, |line| println!("{line}"))
}

fn run_with_notices(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    inspector: &dyn ProcessInspector,
    mut notice: impl FnMut(&str),
) -> Result<()> {
    let (binary, cwd, rev) = if let Some(release) = project.release() {
        let binary = release.dir.join(Release::EDITOR);
        if !binary.is_file() {
            return Err(Error::Usage(
                "This Release was built without the World Editor.".into(),
            ));
        }
        (binary, project.root.clone(), None)
    } else {
        let rev = read_pin(project)?;
        let install = project.editor_install(&rev);
        (install.join(MELD_BINARY), install, Some(rev))
    };
    if !project.has_native_host() {
        return Err(Error::Usage(
            "lyracore editor needs a Native Host checkout (native-host/prepare-host.py)".into(),
        ));
    }
    crate::cmd::publish::require_native_host(project, inspector, &project.stdb_uri()).map_err(
        |error| {
            Error::Usage(format!(
                "lyracore editor needs the local Native Host running. Run `{}` first ({error})",
                project.start_command(),
            ))
        },
    )?;
    crate::token::native_owner(project)?;
    let wow_path = wow_client_folder(project)?;

    if let Some(rev) = rev.filter(|_| !binary.is_file()) {
        build(runner, &rev, &cwd)?;
    }
    #[cfg(target_os = "linux")]
    require_libraries(runner, &binary)?;

    let token_file = project.token_file();
    let token_file = std::fs::canonicalize(&token_file).unwrap_or(token_file);
    let mut launch = CommandSpec::new(binary.to_string_lossy())
        .cwd(cwd)
        .env("MELD_LYRACORE_URL", project.stdb_uri())
        .env("MELD_LYRACORE_DATABASE", ProjectLayout::DATABASE)
        .env(
            "MELD_LYRACORE_PROJECT",
            project.editor_project()?.to_string_lossy(),
        )
        .env(TOKEN_FILE_VAR, token_file.to_string_lossy());
    if let Some(wow_path) = wow_path {
        launch = launch.env("MELD_WOW_PATH", wow_path.to_string_lossy());
    } else {
        notice(
            "No client folder is set for this Realm. Meld will use the one it already knows. \
             To set it for this Realm, run `lyracore config set client-data PATH`.",
        );
    }
    if project.release().is_some() {
        launch = release_spell_env(
            project,
            launch,
            |name| std::env::var_os(name).is_some(),
            &mut notice,
        );
    }
    println!(
        "starting Meld on {} (close it or press Ctrl+C to stop)",
        project.stdb_uri()
    );
    runner.run_streaming(&launch)
}

fn release_spell_env(
    project: &ProjectLayout,
    mut launch: CommandSpec,
    env_is_set: impl Fn(&str) -> bool,
    mut notice: impl FnMut(&str),
) -> CommandSpec {
    const COMPILER: &str = "MELD_LYRACORE_SPELL_COMPILER";
    const WORLD_SOURCE: &str = "MELD_LYRACORE_WORLD_SOURCE";

    if !env_is_set(COMPILER) {
        launch = launch.env(COMPILER, project.importer_bin().to_string_lossy());
    }
    if !env_is_set(WORLD_SOURCE) {
        // Only spell edits read the World Source, so a missing one must not stop the editor.
        let sqlite = import::world_snapshot(project).and_then(|snapshot| {
            project
                .root
                .join(snapshot.sqlite_path)
                .canonicalize()
                .map_err(Error::from)
        });
        match sqlite {
            Ok(path) => launch = launch.env(WORLD_SOURCE, path.to_string_lossy()),
            Err(error) => notice(&format!("spells cannot be edited: {error}")),
        }
    }
    launch
}

#[cfg(target_os = "linux")]
fn require_libraries(runner: &dyn ProcessRunner, binary: &Path) -> Result<()> {
    let output = runner.run_capturing_stderr(
        &CommandSpec::new("ldd")
            .arg(binary.to_string_lossy())
            .env("LC_ALL", "C"),
    )?;
    let missing: Vec<_> = output
        .lines()
        .filter_map(|line| {
            let (library, target) = line.split_once("=>")?;
            (target.trim() == "not found").then(|| library.trim())
        })
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(Error::PrerequisiteMissing(format!(
        "the World Editor is missing shared libraries: {}. For WebKitGTK 4.1, install \
         `libwebkit2gtk-4.1-0` on Debian/Ubuntu, `webkit2gtk-4.1` on Arch, or \
         `webkit2gtk4.1` on Fedora.",
        missing.join(", ")
    )))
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
            let stack = running_host(&project);
            let meld = tmp.path().join("meld-source");
            std::fs::create_dir_all(meld.join(MELD_BINARY).parent().unwrap()).unwrap();
            std::fs::write(meld.join(MELD_BINARY), "").unwrap();
            let stack = stack.with_git_clone(&meld);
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

    fn running_host(project: &ProjectLayout) -> FakeStack {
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
        FakeStack::new()
            .with_process(42, "native host")
            .with_port(project.http_port)
    }

    fn release_project(tmp: &TempDir) -> (ProjectLayout, Release) {
        let release = crate::release::tests::release(
            &tmp.path().join("release"),
            &crate::release::tests::manifest(),
        );
        let folder =
            crate::cmd::init::run_with_port(&tmp.path().join("realm"), Some(&release), 13001)
                .unwrap();
        let project = ProjectLayout::from_project_folder(&folder, release.clone()).unwrap();
        (project, release)
    }

    fn assert_editor_project(launch: &CommandSpec, path: &Path) {
        assert!(path.is_absolute());
        assert_eq!(
            launch.env_value("MELD_LYRACORE_PROJECT"),
            Some(path.to_string_lossy().as_ref())
        );
        assert!(!path.exists(), "only Meld should create the editor project");
    }

    #[test]
    fn a_release_uses_its_bundled_editor_and_the_project_folders_port_and_client_data() {
        let tmp = TempDir::new().unwrap();
        let (project, release) = release_project(&tmp);
        let binary = release.dir.join(Release::EDITOR);
        std::fs::write(&binary, "").unwrap();
        let stack = running_host(&project);
        let data = project.root.join("wow/Data");
        std::fs::create_dir_all(&data).unwrap();
        for archive in ["dbc.MPQ", "terrain.MPQ", "model.MPQ", "wmo.MPQ"] {
            std::fs::write(data.join(archive), "").unwrap();
        }
        Config {
            client_data: Some("wow/Data".into()),
        }
        .save(&project.config_file())
        .unwrap();

        run(&project, &stack.runner(), &stack.inspector()).unwrap();

        #[cfg(target_os = "linux")]
        assert!(matches!(stack.calls().first(), Some(Call::Wait(spec)) if spec.program() == "ldd"));
        let calls = stack.calls();
        let Some(Call::Stream(launch)) = calls.last() else {
            panic!("Meld was not launched");
        };
        assert_eq!(launch.program(), binary.to_string_lossy());
        assert_eq!(launch.cwd_value(), Some(project.root.as_path()));
        assert_editor_project(launch, &project.root.join("editor"));
        assert_eq!(
            launch.env_value("MELD_LYRACORE_URL"),
            Some("http://127.0.0.1:13001")
        );
        assert_eq!(launch.env_value("MELD_LYRACORE_DATABASE"), Some("lyracore"));
        let token = project.token_file().canonicalize().unwrap();
        assert_eq!(
            launch.env_value("MELD_LYRACORE_TOKEN_FILE"),
            Some(token.to_string_lossy().as_ref())
        );
        let wow = data.parent().unwrap().canonicalize().unwrap();
        assert_eq!(
            launch.env_value("MELD_WOW_PATH"),
            Some(wow.to_string_lossy().as_ref())
        );
        assert!(calls.iter().all(|call| match call {
            Call::Wait(spec) => spec.program() == "ldd",
            Call::Stream(spec) => spec.program() == binary.to_string_lossy(),
            _ => false,
        }));
        assert!(!project.editor_pin().exists());
        assert!(!project.state_dir.join("editor").exists());
    }

    #[test]
    fn a_release_editor_gets_the_project_even_without_client_data() {
        let tmp = TempDir::new().unwrap();
        let (project, release) = release_project(&tmp);
        std::fs::write(release.dir.join(Release::EDITOR), "").unwrap();
        let stack = running_host(&project);

        run(&project, &stack.runner(), &stack.inspector()).unwrap();

        let calls = stack.calls();
        let Some(Call::Stream(launch)) = calls.last() else {
            panic!("Meld was not launched");
        };
        assert_eq!(launch.env_value("MELD_WOW_PATH"), None);
        assert_editor_project(launch, &project.root.join("editor"));
    }

    #[test]
    fn a_release_without_an_editor_says_so_before_checking_the_host() {
        let tmp = TempDir::new().unwrap();
        let (project, _) = release_project(&tmp);
        let stack = FakeStack::new();

        let error = run(&project, &stack.runner(), &stack.inspector()).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("This Release was built without the World Editor"),
            "{error}"
        );
        assert!(stack.calls().is_empty());
    }

    #[test]
    fn a_release_editor_with_a_stopped_host_points_to_start() {
        let tmp = TempDir::new().unwrap();
        let (project, release) = release_project(&tmp);
        std::fs::write(release.dir.join(Release::EDITOR), "").unwrap();
        let stack = FakeStack::new();

        let error = run(&project, &stack.runner(), &stack.inspector())
            .unwrap_err()
            .to_string();

        assert!(error.contains("Run `lyracore start` first"), "{error}");
        assert!(!error.contains("dev up"), "{error}");
        assert!(stack.calls().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_release_editor_names_missing_libraries_and_the_runtime_packages() {
        let tmp = TempDir::new().unwrap();
        let (project, release) = release_project(&tmp);
        let binary = release.dir.join(Release::EDITOR);
        std::fs::write(&binary, "").unwrap();
        let stack = running_host(&project).with_stdout(
            "ldd ",
            "\tlibwebkit2gtk-4.1.so.0 => not found\n\tlibgtk-3.so.0 => /lib/libgtk-3.so.0 (0x123)\n",
        );

        let error = run(&project, &stack.runner(), &stack.inspector())
            .unwrap_err()
            .to_string();

        for expected in [
            "libwebkit2gtk-4.1.so.0",
            "`libwebkit2gtk-4.1-0` on Debian/Ubuntu",
            "`webkit2gtk-4.1` on Arch",
            "`webkit2gtk4.1` on Fedora",
        ] {
            assert!(error.contains(expected), "{error}");
        }
        assert!(!error.contains("libgtk-3"), "{error}");
        assert_eq!(stack.rendered(), [format!("ldd {}", binary.display())]);
    }

    #[test]
    fn release_spell_defaults_use_the_bundled_importer_and_respect_overrides() {
        let tmp = TempDir::new().unwrap();
        let (project, release) = release_project(&tmp);
        let compiler = "MELD_LYRACORE_SPELL_COMPILER";
        let source = "MELD_LYRACORE_WORLD_SOURCE";

        let mut notices = Vec::new();
        let launch = release_spell_env(
            &project,
            CommandSpec::new("meld"),
            |_| false,
            |line| {
                notices.push(line.to_owned());
            },
        );
        assert!(matches!(notices.as_slice(), [line]
            if line.starts_with("spells cannot be edited:") && line.contains("`lyracore import`")));

        assert_eq!(
            launch.env_value(compiler),
            Some(release.importer_bin().to_string_lossy().as_ref())
        );
        assert_eq!(launch.env_value(source), None);

        import::stage_test_snapshot(&project);
        let sqlite = project.world_source_dir().join("fixture.sqlite");

        let launch = release_spell_env(
            &project,
            CommandSpec::new("meld"),
            |name| name == compiler,
            |line| panic!("{line}"),
        );
        let sqlite = sqlite.canonicalize().unwrap();
        assert_eq!(launch.env_value(compiler), None);
        assert_eq!(
            launch.env_value(source),
            Some(sqlite.to_string_lossy().as_ref())
        );

        let launch = release_spell_env(
            &project,
            CommandSpec::new("meld"),
            |name| name == source,
            |line| panic!("{line}"),
        );
        assert_eq!(
            launch.env_value(compiler),
            Some(release.importer_bin().to_string_lossy().as_ref())
        );
        assert_eq!(launch.env_value(source), None);

        // A fetch report whose database is gone leaves spells out and still starts the editor.
        std::fs::remove_file(&sqlite).unwrap();
        let launch = release_spell_env(&project, CommandSpec::new("meld"), |_| false, |_| {});
        assert_eq!(launch.env_value(source), None);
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
            .filter(|command| {
                !command.contains("version")
                    && !command.starts_with("pkg-config ")
                    && !command.starts_with("ldd ")
            })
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
            [
                #[cfg(target_os = "linux")]
                format!("ldd {}", fixture.install().join(MELD_BINARY).display()),
                fixture
                    .install()
                    .join(MELD_BINARY)
                    .to_string_lossy()
                    .into_owned(),
            ]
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
        assert_editor_project(
            &launch,
            &fixture.project.root.join(".lyracore/editor-project"),
        );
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

        let mut notices = Vec::new();
        run_with_notices(
            &fixture.project,
            &fixture.stack.runner(),
            &fixture.stack.inspector(),
            |line| notices.push(line.to_owned()),
        )
        .unwrap();

        assert!(matches!(notices.as_slice(), [line]
            if line.contains("No client folder is set for this Realm")
                && line.contains("Meld will use the one it already knows")
                && line.contains("`lyracore config set client-data PATH`")));
        let launch = fixture.launch();
        assert_eq!(launch.env_value("MELD_WOW_PATH"), None);
        assert_editor_project(
            &launch,
            &fixture.project.root.join(".lyracore/editor-project"),
        );
    }
}
