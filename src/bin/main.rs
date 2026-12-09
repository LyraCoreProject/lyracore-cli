use lyracore_cli::cmd::{self, Command};
use lyracore_cli::error::{EXIT_FAILURE, EXIT_OK};
use lyracore_cli::http::LoopbackHttpClient;
use lyracore_cli::proc::{RealProcessInspector, RealProcessRunner};
use lyracore_cli::project::ProjectLayout;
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
    std::process::exit(match command.and_then(run) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("lyracore: {e}");
            if is_dev_up {
                eprintln!(
                    "lyracore: if this looks like a missing prerequisite, run `lyracore doctor`"
                );
            }
            e.exit_code()
        }
    });
}

fn run(command: Command) -> Result<i32> {
    let runner = RealProcessRunner;
    let inspector = RealProcessInspector;
    // Only ever pointed at the loopback node: minting an identity and claiming the operator as it.
    let http = LoopbackHttpClient;

    match command {
        Command::Help => {
            println!("{}", cmd::USAGE);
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
        // `doctor` reports a broken layout as a check rather than failing before it can print —
        // diagnosing "am I in the right place?" is exactly what it is for.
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
        Command::AccountCreate { user, source } => {
            let project = ProjectLayout::discover()?;
            cmd::account::create(&project, &user, source, &runner, &http).map(|_| EXIT_OK)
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
        Command::Update { reset_mirror } => {
            cmd::update::run(&ProjectLayout::discover()?, &runner, reset_mirror).map(|_| EXIT_OK)
        }
    }
}
