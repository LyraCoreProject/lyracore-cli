use lyracore_cli::cmd::update::project::{require_finished, use_folder, Lock};
use lyracore_cli::cmd::{self, Command};
use lyracore_cli::error::{EXIT_FAILURE, EXIT_OK};
use lyracore_cli::http::LoopbackHttpClient;
use lyracore_cli::own_host::OwnHost;
use lyracore_cli::proc::{RealProcessInspector, RealProcessRunner};
use lyracore_cli::project::ProjectLayout;
use lyracore_cli::release::Release;
use lyracore_cli::Result;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `dev watch` has rustc run this binary as its linker.
    if let Some(lld) = std::env::var_os(cmd::dev::patch::LINKER) {
        if args
            .first()
            .is_some_and(|arg| arg == "-flavor" || arg.starts_with('@'))
        {
            std::process::exit(cmd::dev::patch::link::run(&lld, args));
        }
    }
    // `dev up` is the one command whose failures are usually a missing prerequisite rather than a
    // bug — so on failure only (never on success, and never for any other command) it gets one
    // extra line pointing at `doctor`. Parsed here, ahead of `run`, so a bad-flags usage error
    // (which never reaches `dev up`'s own logic) doesn't earn the hint.
    let command = Command::parse(&args);
    let is_dev_up = matches!(&command, Ok(Command::DevUp { .. }));
    let is_start_or_import = matches!(
        &command,
        Ok(Command::Start { .. } | Command::ImportWorld(_))
    );
    std::process::exit(match command.and_then(|command| run(command, &args)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("lyracore: {e}");
            if is_dev_up && e.exit_code() != lyracore_cli::error::EXIT_USAGE {
                eprintln!(
                    "lyracore: if this looks like a missing prerequisite, run `lyracore doctor`"
                );
            }
            if is_start_or_import && e.exit_code() == EXIT_FAILURE {
                eprintln!(
                    "lyracore: `lyracore triage` prints the facts for a bug report, and a sentence that lets a coding agent find the cause"
                );
            }
            e.exit_code()
        }
    });
}

/// The command as typed, without its operands, for refusals.
fn command_name(args: &[String]) -> String {
    let groups = [
        "dev",
        "packages",
        "client",
        "import",
        "account",
        "character",
        "config",
        "production",
    ];
    let words = match args.first() {
        Some(first) if groups.contains(&first.as_str()) => 2,
        _ => 1,
    };
    args.iter()
        .take(words)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The installed Release that the current project folder names, if it is not this one. A new Release
/// thus changes nothing for a folder until `lyracore update` runs there.
fn release_of_the_folder(command: &Command, release: &Release) -> Option<Release> {
    let wanted = match command {
        Command::Update { .. } => false,
        Command::Version => true,
        _ => command.place() != cmd::Place::Anywhere,
    };
    if !wanted {
        return None;
    }
    // The command itself reports a folder that cannot be read.
    let project = ProjectLayout::discover().ok()?;
    cmd::init::other_release_of(&project, release)
}

/// Becomes the other Release's `lyracore`, with the same arguments. Returns only a failure.
fn hand_over(release: &Release, args: &[String]) -> lyracore_cli::Error {
    use std::os::unix::process::CommandExt;
    let launcher = release.dir.join(Release::LAUNCHER);
    let error = std::process::Command::new(&launcher).args(args).exec();
    lyracore_cli::Error::Process(format!("cannot run {}: {error}", launcher.display()))
}

/// Refuse a command in the wrong kind of folder, and a project folder another Release made.
/// The result keeps an update of the folder out while the command runs.
fn check_place(
    command: &Command,
    args: &[String],
    release: Option<&Release>,
) -> Result<Option<Lock>> {
    if command.place() == cmd::Place::Anywhere {
        return Ok(None);
    }
    if matches!(command, Command::Doctor) {
        if release.is_some() || ProjectLayout::discover().is_err() {
            return Err(lyracore_cli::Error::Usage(
                "`lyracore doctor` checks a Source Checkout. An Official Release needs no build tools; see the quickstart for what it needs at run time.".into(),
            ));
        }
        return Ok(None);
    }
    let project = ProjectLayout::discover()?;
    command.check_place(&project, &command_name(args))?;
    if let Some(release) = release {
        if !matches!(
            command,
            Command::Stop { .. } | Command::Status | Command::Logs { .. } | Command::Update { .. }
        ) {
            let in_use = match command {
                Command::Start { .. } => require_finished(&project).map(|()| None),
                _ => use_folder(&project).map(Some),
            }?;
            cmd::init::require_made_by(&project, release)?;
            return Ok(in_use);
        }
    }
    Ok(None)
}

fn run(command: Command, args: &[String]) -> Result<i32> {
    let inspector = RealProcessInspector;
    let any_port = matches!(
        command,
        Command::Publish {
            server: Some(_),
            ..
        }
    );
    let runner = OwnHost {
        inner: &RealProcessRunner,
        inspector: &inspector,
        project: &ProjectLayout::discover,
        any_port,
    };
    let http = OwnHost {
        inner: &LoopbackHttpClient,
        inspector: &inspector,
        project: &ProjectLayout::discover,
        any_port,
    };
    let release = Release::current()?;
    if let Some(release) = &release {
        if let Some(other) = release_of_the_folder(&command, release) {
            return Err(hand_over(&other, args));
        }
        release.put_tools_first_on_path();
    }
    let _in_use = check_place(&command, args, release.as_ref())?;
    if matches!(
        command,
        Command::Start { .. }
            | Command::Stop { .. }
            | Command::Status
            | Command::DevUp { .. }
            | Command::DevDown { .. }
            | Command::DevStatus
            | Command::DevWatch { .. }
    ) || (release.is_some() && matches!(command, Command::Update { .. }))
    {
        lyracore_cli::proc::require_process_tools()?;
    }

    if command.needs_the_realm() {
        let project = ProjectLayout::discover()?;
        cmd::publish::require_own_realm(&project, &inspector, &project.stdb_uri())?;
    }

    match command {
        Command::Init { folder, http_port } => {
            cmd::init::run_with_port(std::path::Path::new(&folder), release.as_ref(), http_port)
                .map(|_| EXIT_OK)
        }
        Command::Build(options) => {
            cmd::build::run(&ProjectLayout::discover()?, &runner, &options).map(|_| EXIT_OK)
        }
        Command::Start {
            bind,
            foreground: true,
        } => {
            let mut dev = cmd::dev::DevManager::new(ProjectLayout::discover()?)?;
            dev.run_in_foreground(&runner, &inspector, &http, bind)
                .map(|_| EXIT_OK)
        }
        Command::Start {
            bind,
            foreground: false,
        } => {
            let mut dev = cmd::dev::DevManager::new(ProjectLayout::discover()?)?;
            dev.up(
                &runner,
                &inspector,
                &http,
                bind,
                lyracore_cli::project::Topology::Single,
            )
            .map(|_| EXIT_OK)
        }
        Command::Stop { forget } => {
            let project = ProjectLayout::discover()?;
            let mut dev = if forget {
                cmd::dev::DevManager::new_forgetting(project)
            } else {
                cmd::dev::DevManager::new(project)?
            };
            dev.down(&runner, &inspector, forget).map(|_| EXIT_OK)
        }
        Command::Status => {
            let dev = cmd::dev::DevManager::new(ProjectLayout::discover()?)?;
            dev.status(&runner, &inspector).map(|_| EXIT_OK)
        }
        Command::Logs { all } => {
            let dev = cmd::dev::DevManager::new(ProjectLayout::discover()?)?;
            dev.logs(None, all).map(|_| EXIT_OK)
        }
        Command::Version => {
            println!("{}", lyracore_cli::release::version_line(release.as_ref()));
            Ok(EXIT_OK)
        }
        Command::Help => {
            match release {
                Some(_) => println!("{}", cmd::RELEASE_USAGE),
                None => println!("{}", cmd::USAGE),
            }
            Ok(EXIT_OK)
        }
        Command::HelpTopic(topic) => {
            println!("{}", cmd::help::topic(&topic)?);
            Ok(EXIT_OK)
        }
        Command::HelpAll => {
            println!("{}", cmd::USAGE_ALL);
            Ok(EXIT_OK)
        }
        Command::Triage => {
            cmd::triage::run(ProjectLayout::discover(), release.as_ref(), &runner).map(|_| EXIT_OK)
        }
        Command::Doctor => {
            let checks = cmd::doctor::run(&ProjectLayout::discover());
            let blocking = cmd::doctor::report(&checks);
            Ok(if blocking { EXIT_FAILURE } else { EXIT_OK })
        }
        Command::Bindings { check } => {
            let project = ProjectLayout::discover()?;
            if check {
                let prepared = cmd::bindings::check(&project)?;
                println!(
                    "{}",
                    serde_json::to_string(&prepared)
                        .map_err(|e| lyracore_cli::Error::Process(e.to_string()))?
                );
            } else {
                cmd::bindings::ensure(&project, &runner)?;
                println!("Gateway bindings are ready.");
            }
            Ok(EXIT_OK)
        }
        Command::Preflight => {
            cmd::preflight::run(&ProjectLayout::discover()?, &runner).map(|_| EXIT_OK)
        }
        Command::Sql { query } => {
            cmd::sql::run(&ProjectLayout::discover()?, &runner, &query).map(|_| EXIT_OK)
        }
        Command::Editor => {
            cmd::editor::run(&ProjectLayout::discover()?, &runner, &inspector).map(|_| EXIT_OK)
        }
        Command::Publish {
            databases,
            skip_preflight,
            server,
        } => cmd::publish::run(
            &ProjectLayout::discover()?,
            &runner,
            &inspector,
            &databases,
            skip_preflight,
            server.as_deref(),
        )
        .map(|_| EXIT_OK),
        Command::DevUp { bind, topology } => {
            let mut dev = cmd::dev::DevManager::new(ProjectLayout::discover()?)?;
            dev.up(&runner, &inspector, &http, bind, topology)
                .map(|_| EXIT_OK)
        }
        Command::DevWatch { whole } => {
            let mut dev = cmd::dev::DevManager::new(ProjectLayout::discover()?)?;
            dev.watch(&runner, &inspector, &http, whole)
                .map(|_| EXIT_OK)
        }
        Command::DevStatus => {
            let dev = cmd::dev::DevManager::new(ProjectLayout::discover()?)?;
            dev.status(&runner, &inspector).map(|_| EXIT_OK)
        }
        Command::DevCheck => {
            let dev = cmd::dev::DevManager::new(ProjectLayout::discover()?)?;
            dev.check(&runner, &http).map(|_| EXIT_OK)
        }
        Command::DevSmoke {
            account,
            character,
            source,
        } => {
            let dev = cmd::dev::DevManager::new(ProjectLayout::discover()?)?;
            dev.smoke(&runner, &inspector, &http, &account, &character, || {
                cmd::account::read_password(source)
            })
            .map(|_| EXIT_OK)
        }
        Command::DevLogs { component, all } => {
            let dev = cmd::dev::DevManager::new(ProjectLayout::discover()?)?;
            dev.logs(component, all).map(|_| EXIT_OK)
        }
        Command::DevDown { forget } => {
            let project = ProjectLayout::discover()?;
            let mut dev = if forget {
                cmd::dev::DevManager::new_forgetting(project)
            } else {
                cmd::dev::DevManager::new(project)?
            };
            dev.down(&runner, &inspector, forget).map(|_| EXIT_OK)
        }
        Command::ImportCheck { profile_shards } => {
            cmd::import::run_check(&ProjectLayout::discover()?, &runner, &http, &profile_shards)
                .map(|_| EXIT_OK)
        }
        Command::ImportWorld(options) => cmd::import::run_world(
            &ProjectLayout::discover()?,
            &runner,
            &http,
            &cmd::import::TtyPrompt::import_world(),
            &options,
        )
        .map(|_| EXIT_OK),
        Command::ImportVmaps { options } => cmd::import::run_vmaps(
            &ProjectLayout::discover()?,
            &runner,
            &cmd::import::TtyPrompt::import_vmaps(),
            &options,
        )
        .map(|_| EXIT_OK),
        Command::Account {
            change,
            user,
            source,
        } => {
            let project = ProjectLayout::discover()?;
            cmd::account::apply(&project, change, &user, source, &runner, &http).map(|_| EXIT_OK)
        }
        Command::ConfigShow => cmd::config::show(&ProjectLayout::discover()?).map(|_| EXIT_OK),
        Command::ConfigSetClientData { path } => {
            cmd::config::set_client_data(&ProjectLayout::discover()?, &path).map(|_| EXIT_OK)
        }
        Command::ClientSync => {
            cmd::client::sync(&ProjectLayout::discover()?, &runner).map(|_| EXIT_OK)
        }
        Command::ClientPack { out, zip } => {
            cmd::client::pack(&ProjectLayout::discover()?, &runner, &out, zip).map(|_| EXIT_OK)
        }
        Command::PackagesAdd { source, yes } => cmd::packages::add(
            &ProjectLayout::discover()?,
            &runner,
            &cmd::import::TtyPrompt::packages_add(),
            &source,
            yes,
        )
        .map(|_| EXIT_OK),
        Command::PackagesUpdate { name, yes } => cmd::packages::git::update(
            &ProjectLayout::discover()?,
            &runner,
            &cmd::import::TtyPrompt::packages_update(),
            name.as_deref(),
            yes,
        )
        .map(|_| EXIT_OK),
        Command::PackagesList => cmd::packages::list(&ProjectLayout::discover()?).map(|_| EXIT_OK),
        Command::PackagesNew { name, from } => {
            cmd::packages::new(&ProjectLayout::discover()?, &runner, &name, &from).map(|_| EXIT_OK)
        }
        Command::PackagesBuild => {
            cmd::packages::build::run(&ProjectLayout::discover()?, &runner).map(|_| EXIT_OK)
        }
        Command::PackagesCheck => {
            cmd::packages::check::run(&ProjectLayout::discover()?, &runner).map(|_| EXIT_OK)
        }
        // The lifecycle verbs take no process runner: they move or delete a directory and print
        // what is left to run, so there is nothing for them to execute.
        Command::PackagesEnable { name } => {
            cmd::packages::lifecycle::enable(&ProjectLayout::discover()?, &name).map(|_| EXIT_OK)
        }
        Command::PackagesDisable { name, yes } => cmd::packages::lifecycle::disable(
            &ProjectLayout::discover()?,
            &cmd::packages::lifecycle::Realm {
                runner: &runner,
                inspector: &inspector,
                http: &http,
                prompt: &cmd::import::TtyPrompt::packages_disable(),
            },
            &name,
            yes,
        )
        .map(|_| EXIT_OK),
        Command::PackagesApply(options) => cmd::packages::apply::run(
            &ProjectLayout::discover()?,
            &runner,
            &inspector,
            &cmd::import::TtyPrompt::packages_apply(),
            &options,
        )
        .map(|_| EXIT_OK),
        Command::PackagesConfig(options) => {
            cmd::packages::config::run(&ProjectLayout::discover()?, &runner, &http, &options)
                .map(|_| EXIT_OK)
        }
        Command::PackagesRemove { name, yes } => cmd::packages::lifecycle::remove(
            &ProjectLayout::discover()?,
            &cmd::import::TtyPrompt::packages_remove(),
            &name,
            yes,
        )
        .map(|_| EXIT_OK),
        Command::CharacterGm { name, enabled } => {
            let project = ProjectLayout::discover()?;
            cmd::character::gm(&project, &runner, &http, &name, enabled).map(|_| EXIT_OK)
        }
        Command::ProductionStatus(options) => {
            let status = cmd::production::inspect(&options, &runner);
            cmd::production::report(&status);
            Ok(if status.blocking() {
                EXIT_FAILURE
            } else {
                EXIT_OK
            })
        }
        Command::Update {
            reset_mirror,
            prerelease,
            check,
            yes,
            version,
        } => {
            let project = ProjectLayout::discover()?;
            match &release {
                Some(_) if reset_mirror => Err(lyracore_cli::Error::Usage(
                    "`lyracore update --reset-mirror` is for a Source Checkout.".into(),
                )),
                Some(release) => {
                    use cmd::update::{download, project};
                    let site = download::Site::of_this_user();
                    let wish = download::Wish {
                        version,
                        prerelease,
                        check,
                        yes,
                    };
                    match download::next(
                        &project,
                        release,
                        &runner,
                        &project::RealMachine,
                        &site,
                        &cmd::import::TtyPrompt::update_download(),
                        &wish,
                    )? {
                        download::Next::Nothing => Ok(()),
                        download::Next::Other(other) => {
                            let mut args = vec!["update", "--version", &other.manifest.version];
                            if check {
                                args.push("--check");
                            }
                            let args: Vec<_> = args.into_iter().map(String::from).collect();
                            Err(hand_over(&other, &args))
                        }
                        download::Next::This => project::run(
                            &project,
                            release,
                            &project::Tools {
                                runner: &runner,
                                inspector: &inspector,
                                http: &http,
                                prompt: &cmd::import::TtyPrompt::packages_apply(),
                                machine: &project::RealMachine,
                            },
                            check,
                        ),
                    }
                }
                None if check || version.is_some() || yes => Err(lyracore_cli::Error::Usage(
                    "`lyracore update` accepts --check, --version and --yes only in a project folder."
                        .into(),
                )),
                None => cmd::update::run(&project, &runner, reset_mirror, prerelease),
            }
            .map(|_| EXIT_OK)
        }
    }
}
