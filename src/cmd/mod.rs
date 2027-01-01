pub mod account;
pub mod build;
pub mod character;
pub mod client;
pub mod config;
pub mod dev;
pub mod doctor;
pub mod editor;
mod gateway_log;
pub mod import;
pub mod init;
mod logs;
pub mod packages;
pub mod preflight;
pub mod production;
pub mod publish;
pub mod sql;
pub mod triage;
pub mod update;

use crate::project::{ClientBind, ProjectLayout};
use crate::{Error, Result};
use account::{AccountChange, PasswordSource};
use import::{ImportOptions, VmapOptions};

pub mod help;
pub use help::{RELEASE_USAGE, USAGE, USAGE_ALL};

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Version,
    Triage,
    Doctor,
    Preflight,
    Sql {
        query: String,
    },
    Editor,
    Publish {
        /// Empty names select the runtime defaults; see docs/commands.md.
        databases: Vec<String>,
        skip_preflight: bool,
        server: Option<String>,
    },
    DevUp {
        bind: ClientBind,
    },
    /// `whole` builds the whole Module on every change.
    DevWatch {
        whole: bool,
    },
    DevStatus,
    DevLogs {
        all: bool,
    },
    DevCheck,
    DevSmoke {
        account: String,
        character: String,
        source: PasswordSource,
    },
    ImportCheck {
        profile_shards: Vec<String>,
    },
    DevDown {
        forget: bool,
    },
    Account {
        change: AccountChange,
        user: String,
        source: PasswordSource,
    },
    ImportWorld(ImportOptions),
    ImportVmaps {
        options: VmapOptions,
    },
    ConfigShow,
    ConfigSetClientData {
        path: String,
    },
    ClientSync,
    ClientPack {
        out: String,
        zip: bool,
    },
    CharacterGm {
        name: String,
        enabled: bool,
    },
    PackagesAdd {
        /// The Package Source to install, as typed: a folder on this machine, a Git URL, or a bare
        /// name to resolve against the Official Package Collection. `packages::add` decides which
        /// and resolves it there, the earliest point the checkout it is being installed into is
        /// known.
        source: String,
        /// `--yes`: the install confirmation was answered in advance (scripted runs).
        yes: bool,
    },
    PackagesUpdate {
        /// The Package to advance. `None` means every Git-backed one.
        name: Option<String>,
        /// `--yes`: the update confirmation was answered in advance (scripted runs).
        yes: bool,
    },
    PackagesList,
    PackagesNew {
        name: String,
        from: String,
    },
    PackagesBuild,
    PackagesCheck,
    PackagesEnable {
        name: String,
    },
    PackagesDisable {
        name: String,
        /// `--yes`: the question before Package Teardown was answered in advance.
        yes: bool,
    },
    PackagesRemove {
        name: String,
        /// `--yes`: the deletion confirmation was answered in advance (scripted runs).
        yes: bool,
    },
    PackagesApply(packages::apply::ApplyOptions),
    PackagesWatch(packages::apply::ApplyOptions),
    PackagesConfig(packages::config::ConfigOptions),
    ProductionStatus(production::StatusOptions),
    Update {
        reset_mirror: bool,
        prerelease: bool,
        /// Print the steps of a project folder update and change nothing.
        check: bool,
        /// Confirm the next-line download in advance.
        yes: bool,
        /// The Release to move a project folder to.
        version: Option<String>,
    },
    Build(build::BuildOptions),
    Init {
        folder: String,
        http_port: u16,
    },
    Start {
        bind: ClientBind,
        foreground: bool,
    },
    Stop {
        forget: bool,
    },
    Status,
    Logs {
        all: bool,
    },
    Help,
    HelpAll,
    HelpTopic(String),
}

impl Command {
    pub fn parse(args: &[String]) -> Result<Self> {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        if args.len() > 1 && matches!(args.last(), Some(&"--help" | &"-h")) {
            let topic = args[..args.len() - 1].join(" ");
            help::topic(&topic)?;
            return Ok(Command::HelpTopic(topic));
        }
        match args.as_slice() {
            [] => Ok(Command::Help),
            ["-h"] | ["--help"] | ["help"] => Ok(Command::Help),
            ["help", "--all"] => Ok(Command::HelpAll),
            ["help", topic @ ..] => {
                let topic = topic.join(" ");
                help::topic(&topic)?;
                Ok(Command::HelpTopic(topic))
            },

            ["version"] | ["--version"] => Ok(Command::Version),
            ["triage"] => Ok(Command::Triage),
            ["triage", other, ..] => Err(Error::Usage(format!(
                "`triage` takes no arguments (got '{other}')"
            ))),
            ["doctor"] => Ok(Command::Doctor),
            ["build", rest @ ..] => parse_build(rest),
            ["init", folder] if !folder.starts_with('-') => Ok(Command::Init {
                folder: (*folder).to_string(),
                http_port: ProjectLayout::STDB_PORT,
            }),
            ["init", folder, "--http-port", port] if !folder.starts_with('-') => Ok(Command::Init {
                folder: (*folder).to_string(),
                http_port: init::validate_port(port.parse().map_err(|_| {
                    Error::Usage("--http-port needs a port number from 1 to 65535".into())
                })?)?,
            }),
            ["init", ..] => Err(Error::Usage("usage: lyracore init FOLDER [--http-port PORT]".into())),
            ["start", rest @ ..] => parse_start(rest),
            ["stop"] => Ok(Command::Stop { forget: false }),
            ["stop", "--forget"] => Ok(Command::Stop { forget: true }),
            ["stop", ..] => Err(Error::Usage("usage: lyracore stop [--forget]".into())),
            ["status"] => Ok(Command::Status),
            ["status", other, ..] => Err(Error::Usage(format!(
                "`status` takes no arguments (got '{other}')"
            ))),
            ["logs"] => Ok(Command::Logs { all: false }),
            ["logs", "--all"] => Ok(Command::Logs { all: true }),
            ["logs", ..] => Err(Error::Usage("usage: lyracore logs [--all]".into())),
            ["sql", query] if !query.trim().is_empty() => Ok(Command::Sql {
                query: (*query).to_string(),
            }),
            ["sql", ..] => Err(Error::Usage("usage: lyracore sql QUERY".into())),
            ["editor"] => Ok(Command::Editor),
            ["editor", other, ..] => Err(Error::Usage(format!(
                "`editor` takes no arguments (got '{other}')"
            ))),
            ["preflight"] => Ok(Command::Preflight),
            ["preflight", other, ..] => Err(Error::Usage(format!(
                "`preflight` takes no arguments (got '{other}')"
            ))),

            ["publish", rest @ ..] => {
                let mut skip_preflight = false;
                let mut server = None;
                let mut names = Vec::new();
                let mut args = rest.iter();
                while let Some(arg) = args.next() {
                    match *arg {
                        "--skip-preflight" => skip_preflight = true,
                        "--server" if server.is_none() => {
                            let value = args.next().ok_or_else(|| Error::Usage(
                                "publish --server requires a loopback HTTP URL".into()
                            ))?;
                            publish::validate_native_server(value)?;
                            server = Some((*value).to_string());
                        }
                        _ => names.push((*arg).to_string()),
                    }
                }
                publish::databases(&names).map(|databases| Command::Publish {
                    databases,
                    skip_preflight,
                    server,
                })
            }

            ["dev", "up", rest @ ..] => parse_dev_up(rest),
            ["dev", "watch"] => Ok(Command::DevWatch { whole: false }),
            ["dev", "watch", "--whole"] => Ok(Command::DevWatch { whole: true }),
            ["dev", "watch", ..] => Err(Error::Usage("usage: lyracore dev watch [--whole]".into())),
            ["dev", "status"] => Ok(Command::DevStatus),
            ["dev", "check"] => Ok(Command::DevCheck),
            ["dev", "smoke", account, character] if !account.trim().is_empty() && !character.trim().is_empty() && !account.starts_with('-') && !character.starts_with('-') => Ok(Command::DevSmoke {
                account: (*account).to_string(), character: (*character).to_string(), source: PasswordSource::Tty,
            }),
            ["dev", "smoke", account, character, "--password-stdin"] if !account.trim().is_empty() && !character.trim().is_empty() && !account.starts_with('-') && !character.starts_with('-') => Ok(Command::DevSmoke {
                account: (*account).to_string(), character: (*character).to_string(), source: PasswordSource::Stdin,
            }),
            ["dev", "smoke", ..] => Err(Error::Usage("`dev smoke` needs ACCOUNT CHARACTER [--password-stdin]".to_string())),
            ["dev", "down"] => Ok(Command::DevDown { forget: false }),
            ["dev", "down", "--forget"] => Ok(Command::DevDown { forget: true }),
            // The Host's log is the only one; the issue form of Core names it.
            ["dev", "logs"] | ["dev", "logs", "spacetime"] => Ok(Command::DevLogs { all: false }),
            ["dev", "logs", "--all"] | ["dev", "logs", "spacetime", "--all"] => {
                Ok(Command::DevLogs { all: true })
            }
            ["dev", "logs", ..] => Err(Error::Usage("usage: lyracore dev logs [--all]".into())),
            ["dev"] => Err(Error::Usage(
                "`dev` needs a subcommand: up, watch, status, check, logs, smoke, down".to_string(),
            )),
            ["dev", other, ..] => Err(Error::Usage(format!(
                "unknown `dev` subcommand '{other}'. Expected up, watch, status, check, logs, smoke, or down"
            ))),

            ["account", "create", rest @ ..] => parse_account(AccountChange::Create, rest),
            ["account", "password", rest @ ..] => parse_account(AccountChange::Password, rest),
            ["account", ..] => Err(Error::Usage(ACCOUNT_USAGE.into())),

            // Two verbs since #104: `world` (the full import) and `vmaps` (collision only). Bare
            // `import` is an ALIAS of `import world` rather than a separate arm: this parser is
            // literal slice-matching, so the alias is one line, the two spellings cannot drift,
            // and the command bare `import` has meant since it existed keeps meaning that.
            ["import", "check", rest @ ..] => parse_import_check(rest),
            ["import", "world", rest @ ..] => parse_import_world(rest),
            ["import", "vmaps", rest @ ..] => parse_import_vmaps(rest),
            // ...and `import` still takes no positional arguments. A bare path is the shape
            // somebody will type first (`lyracore import /games/wow/Data`), so it is refused by
            // NAME rather than as "unknown command".
            ["import", rest @ ..] => parse_import_world(rest),

            ["config"] => Ok(Command::ConfigShow),
            ["config", "set", "client-data", path] => Ok(Command::ConfigSetClientData {
                path: (*path).to_string(),
            }),
            ["config", "set", "client-data"] => Err(Error::Usage(
                "`config set client-data` needs a path".to_string(),
            )),
            ["config", ..] => Err(Error::Usage(
                "`config` supports: (bare, to show) or set client-data PATH".to_string(),
            )),

            ["client", "sync"] => Ok(Command::ClientSync),
            ["client", "sync", other, ..] => Err(Error::Usage(format!(
                "`client sync` takes no arguments (got '{other}')"
            ))),
            ["client", "pack", rest @ ..] => parse_client_pack(rest),
            ["client"] => Err(Error::Usage(
                "`client` needs a subcommand: sync or pack".to_string(),
            )),
            ["client", other, ..] => Err(Error::Usage(format!(
                "unknown `client` subcommand '{other}' — expected sync or pack"
            ))),

            // Only `gm` today, but the catch-all below names it as ONE arm among future
            // `character` verbs rather than "unknown command" — the shape this whole surface is
            // meant to grow into.
            ["character", "gm", name, "true"] => Ok(Command::CharacterGm {
                name: (*name).to_string(),
                enabled: true,
            }),
            ["character", "gm", name, "false"] => Ok(Command::CharacterGm {
                name: (*name).to_string(),
                enabled: false,
            }),
            ["character", "gm", _name, other] => Err(Error::Usage(format!(
                "`character gm` takes true or false (got '{other}')"
            ))),
            ["character", ..] => Err(Error::Usage(
                "`character` supports: gm NAME true|false".to_string(),
            )),

            // `add` takes exactly one positional: the Package Source. `--yes` may come on either
            // side of it, like every other flag on this surface.
            ["packages", "add", rest @ ..] => parse_packages_add(rest),
            ["packages", "update", rest @ ..] => parse_packages_update(rest),
            ["packages", "list"] => Ok(Command::PackagesList),
            ["packages", "list", other, ..] => Err(Error::Usage(format!(
                "`packages list` takes no arguments (got '{other}')"
            ))),
            ["packages", "new", rest @ ..] => parse_packages_new(rest),
            ["packages", "apply", rest @ ..] => parse_packages_apply(rest),
            ["packages", "watch", rest @ ..] => parse_packages_watch(rest),
            ["packages", "replay", ..] => Err(Error::Usage(
                "`packages replay` was renamed to `packages apply`. The new command also builds stale artifacts and publishes Rust Packages. Use `packages apply --check` to inspect its plan.".to_string()
            )),
            ["packages", "config", rest @ ..] => parse_packages_config(rest),
            ["packages", "build"] => Ok(Command::PackagesBuild),
            ["packages", "build", other, ..] => Err(Error::Usage(format!(
                "`packages build` takes no arguments (got '{other}')"
            ))),
            ["packages", "check"] => Ok(Command::PackagesCheck),
            ["packages", "check", other, ..] => Err(Error::Usage(format!(
                "`packages check` takes no arguments (got '{other}')"
            ))),
            ["packages", "enable", rest @ ..] => Ok(Command::PackagesEnable {
                name: parse_packages_move("enable", rest)?,
            }),
            ["packages", "disable", rest @ ..] => {
                let (name, yes) = parse_packages_name_and_yes("disable", rest)?;
                Ok(Command::PackagesDisable { name, yes })
            }
            ["packages", "remove", rest @ ..] => {
                let (name, yes) = parse_packages_name_and_yes("remove", rest)?;
                Ok(Command::PackagesRemove { name, yes })
            }
            ["packages", ..] => Err(Error::Usage(
                "unknown or incomplete packages command; run `lyracore packages --help`".into(),
            )),

            ["production", "status", rest @ ..] => parse_production_status(rest),
            ["production", ..] => Err(Error::Usage(
                "`production` supports: status --server URI --gateway-log PATH --realm-core DB \
                 DATABASE ..."
                    .to_string(),
            )),

            ["service", ..] => Err(Error::Usage(
                "host service administration moved to `lyracore-ops service reconcile`; it uses the checked-out unit without updating source".into(),
            )),

            ["update", flags @ ..] => {
                let mut reset_mirror = false;
                let mut prerelease = false;
                let mut check = false;
                let mut yes = false;
                let mut version = None;
                let mut flags = flags.iter();
                while let Some(flag) = flags.next() {
                    match *flag {
                        "--reset-mirror" if !reset_mirror => reset_mirror = true,
                        "--prerelease" if !prerelease => prerelease = true,
                        "--check" if !check => check = true,
                        "--yes" if !yes => yes = true,
                        "--version" if version.is_none() => {
                            let value = flags.next().ok_or_else(|| {
                                Error::Usage("`update --version` needs a Release version, such as 0.1.1".into())
                            })?;
                            version = Some(value.strip_prefix('v').unwrap_or(value).to_string());
                        }
                        other => return Err(Error::Usage(format!("`update` accepts --prerelease, --check, --yes and --version VERSION in a project folder, and --prerelease and --reset-mirror in a Source Checkout (got '{other}')"))),
                    }
                }
                Ok(Command::Update { reset_mirror, prerelease, check, yes, version })
            }

            [other, ..] => Err(Error::Usage(format!("unknown command '{other}'"))),
        }
    }
}

fn parse_build(args: &[&str]) -> Result<Command> {
    let mut version = None;
    let mut out = None;
    let mut editor = None;
    let mut tuned = false;
    let mut rest = args;
    while let Some((flag, tail)) = rest.split_first() {
        let slot = match *flag {
            "--version" => &mut version,
            "--out" => &mut out,
            "--editor" => &mut editor,
            "--tuned" => {
                tuned = true;
                rest = tail;
                continue;
            }
            other => {
                return Err(Error::Usage(format!(
                    "unknown `build` option '{other}'; usage: lyracore build --version VERSION \
                     [--out DIR] [--editor DIR] [--tuned]"
                )))
            }
        };
        match tail.split_first() {
            Some((value, after)) if slot.is_none() && !value.starts_with('-') => {
                *slot = Some((*value).to_string());
                rest = after;
            }
            _ => {
                return Err(Error::Usage(format!(
                    "`build {flag}` needs one value, given once"
                )))
            }
        }
    }
    let version = version.ok_or_else(|| {
        Error::Usage(
            "`lyracore build` needs --version. `lyracore update` uses the version to find later \
             Releases for your Realm.\nTry `lyracore build --version 0.2.0+myname`."
                .into(),
        )
    })?;
    Ok(Command::Build(build::BuildOptions {
        version,
        out,
        editor,
        tuned,
    }))
}

/// Where a command may run.
#[derive(Debug, PartialEq, Eq)]
pub enum Place {
    /// Anywhere, including outside any Realm.
    Anywhere,
    /// In a Source Checkout or a project folder.
    Either,
    SourceCheckout,
    /// In a project folder. The Source Checkout's own command for the same job.
    ProjectFolder(&'static str),
}

impl Command {
    pub fn place(&self) -> Place {
        match self {
            Command::Version
            | Command::Triage
            | Command::Help
            | Command::HelpAll
            | Command::HelpTopic(_)
            | Command::Init { .. }
            | Command::ProductionStatus(_) => Place::Anywhere,
            Command::Start { .. } => Place::ProjectFolder("lyracore dev up"),
            Command::Stop { .. } => Place::ProjectFolder("lyracore dev down"),
            Command::Status => Place::ProjectFolder("lyracore dev status"),
            Command::Logs { .. } => Place::ProjectFolder("lyracore dev logs"),
            Command::Account { .. }
            | Command::CharacterGm { .. }
            | Command::Sql { .. }
            | Command::ImportWorld(_)
            | Command::ImportCheck { .. }
            | Command::ImportVmaps { .. }
            | Command::Editor
            | Command::ConfigShow
            | Command::ConfigSetClientData { .. }
            | Command::PackagesAdd { .. }
            | Command::PackagesUpdate { .. }
            | Command::PackagesList
            | Command::PackagesBuild
            | Command::PackagesCheck
            | Command::PackagesEnable { .. }
            | Command::PackagesDisable { .. }
            | Command::PackagesRemove { .. }
            | Command::PackagesApply(_)
            | Command::PackagesWatch(_)
            | Command::PackagesConfig(_)
            | Command::Update { .. } => Place::Either,
            Command::Doctor
            | Command::Preflight
            | Command::Publish { .. }
            | Command::DevUp { .. }
            | Command::DevWatch { .. }
            | Command::DevStatus
            | Command::DevLogs { .. }
            | Command::DevCheck
            | Command::DevSmoke { .. }
            | Command::DevDown { .. }
            | Command::ClientSync
            | Command::ClientPack { .. }
            | Command::PackagesNew { .. }
            | Command::Build(_) => Place::SourceCheckout,
        }
    }

    /// Whether this command does nothing without the project's Realm, and always sends it the
    /// Operator's token. Commands that find the Realm themselves are not here.
    pub fn needs_the_realm(&self) -> bool {
        matches!(
            self,
            Command::Sql { .. }
                | Command::Account { .. }
                | Command::CharacterGm { .. }
                | Command::ImportWorld(_)
                | Command::ImportCheck { .. }
                | Command::ImportVmaps { .. }
                | Command::DevCheck
                | Command::DevSmoke { .. }
                | Command::PackagesConfig(_)
        )
    }

    /// Refuse a command run in the wrong kind of folder, naming the command that fits.
    pub fn check_place(&self, project: &ProjectLayout, name: &str) -> Result<()> {
        match (self.place(), project.release().is_some()) {
            (Place::SourceCheckout, true) => Err(Error::Usage(match self {
                Command::DevUp { .. }
                | Command::DevDown { .. }
                | Command::DevStatus
                | Command::DevLogs { .. } => format!(
                    "`lyracore {name}` is for a Source Checkout. In a project folder, use \
                     `lyracore start`, `stop`, `status` and `logs`."
                ),
                Command::Build(_) => "`lyracore build` makes a Release from a Source Checkout; \
                     clone LyraCore to build one."
                    .to_string(),
                _ => format!(
                    "`lyracore {name}` needs a Source Checkout; a project folder runs a Release's \
                     prebuilt Module."
                ),
            })),
            (Place::ProjectFolder(checkout), false) => Err(Error::Usage(format!(
                "`lyracore {name}` runs a Release's project folder. In a Source Checkout, use \
                 `{checkout}`."
            ))),
            // A checkout that lost its native rules can still have a Realm that runs. And one of 0.1 can
            // get its own CLI.
            (_, false)
                if !matches!(
                    self,
                    Command::DevDown { .. }
                        | Command::DevStatus
                        | Command::DevLogs { .. }
                        | Command::Update { .. }
                ) =>
            {
                project.require_native_rules()
            }
            _ => Ok(()),
        }
    }
}

fn parse_production_status(args: &[&str]) -> Result<Command> {
    let mut server = None;
    let mut gateway_log = None;
    let mut realm_core = None;
    let mut names = Vec::new();
    let mut rest = args;
    while let Some((head, tail)) = rest.split_first() {
        match *head {
            "--server" => match tail.split_first() {
                Some((value, after)) if !value.starts_with('-') => {
                    if server.is_some() {
                        return Err(Error::Usage(
                            "`production status --server` may be supplied only once".into(),
                        ));
                    }
                    server = Some((*value).to_string());
                    rest = after;
                }
                _ => {
                    return Err(Error::Usage(
                        "`production status --server` needs a nickname, host, or URL".into(),
                    ))
                }
            },
            "--gateway-log" => match tail.split_first() {
                Some((path, after)) if !path.starts_with('-') => {
                    if gateway_log.is_some() {
                        return Err(Error::Usage(
                            "`production status --gateway-log` may be supplied only once".into(),
                        ));
                    }
                    gateway_log = Some((*path).to_string());
                    rest = after;
                }
                _ => {
                    return Err(Error::Usage(
                        "`production status --gateway-log` needs a path".into(),
                    ))
                }
            },
            "--realm-core" => match tail.split_first() {
                Some((database, after)) if !database.starts_with('-') => {
                    if realm_core.is_some() {
                        return Err(Error::Usage(
                            "`production status --realm-core` may be supplied only once".into(),
                        ));
                    }
                    realm_core = Some((*database).to_string());
                    rest = after;
                }
                _ => {
                    return Err(Error::Usage(
                        "`production status --realm-core` needs a database name".into(),
                    ))
                }
            },
            option if option.starts_with('-') => {
                return Err(Error::Usage(format!(
                    "unknown `production status` option '{option}'"
                )))
            }
            database => {
                names.push(database.to_string());
                rest = tail;
            }
        }
    }

    let server = server.ok_or_else(|| {
        Error::Usage("`production status` needs --server NICKNAME|HOST|URL".to_string())
    })?;
    let gateway_log = gateway_log
        .ok_or_else(|| Error::Usage("`production status` needs --gateway-log PATH".to_string()))?;
    let realm_core = realm_core.ok_or_else(|| {
        Error::Usage("`production status` needs --realm-core DATABASE".to_string())
    })?;
    if names.is_empty() {
        return Err(Error::Usage(
            "`production status` needs the complete production database list".to_string(),
        ));
    }
    let databases = publish::databases(&names)?;
    if databases
        .iter()
        .any(|name| databases.iter().filter(|other| *other == name).count() > 1)
    {
        return Err(Error::Usage(
            "`production status` database names must be unique".to_string(),
        ));
    }
    if !databases.contains(&realm_core) {
        return Err(Error::Usage(format!(
            "realm-core '{realm_core}' is not in the production database list"
        )));
    }
    Ok(Command::ProductionStatus(production::StatusOptions {
        server,
        gateway_log: gateway_log.into(),
        realm_core,
        databases,
    }))
}

/// `packages add FOLDER|GIT-URL|NAME [--yes]`.
///
/// `--yes` answers the install confirmation in advance, the same way `import --accept` answers the
/// consent question: a scripted install must be possible, and a prompt read from `/dev/tty` cannot
/// be answered by a pipeline. It is a separate flag from the Package Source so a path that happens
/// to start with `-` is still refused rather than read as an option.
fn parse_packages_add(args: &[&str]) -> Result<Command> {
    let mut source: Option<String> = None;
    let mut yes = false;
    for arg in args {
        match *arg {
            "--yes" => yes = true,
            option if option.starts_with('-') => {
                return Err(Error::Usage(format!(
                    "unknown `packages add` option '{option}' — the only one is --yes"
                )))
            }
            candidate if source.is_none() => source = Some(candidate.to_string()),
            extra => {
                return Err(Error::Usage(format!(
                    "`packages add` installs one Package at a time (got a second: '{extra}')"
                )))
            }
        }
    }
    match source {
        Some(source) => Ok(Command::PackagesAdd { source, yes }),
        None => Err(Error::Usage(
            "`packages add` needs the folder, repository URL, or Official Package Collection \
             name to install, e.g. `packages add ~/src/my-package`"
                .to_string(),
        )),
    }
}

/// `packages update [NAME] [--yes]`, in either order.
///
/// The name is optional because "every Git-backed Package" is the ordinary intent: an operator who
/// installed three Packages from repositories wants all three current, and naming them one at a
/// time is the exception.
fn parse_packages_update(args: &[&str]) -> Result<Command> {
    let mut name: Option<String> = None;
    let mut yes = false;
    for arg in args {
        match *arg {
            "--yes" => yes = true,
            option if option.starts_with('-') => {
                return Err(Error::Usage(format!(
                    "unknown `packages update` option '{option}' — the only one is --yes"
                )))
            }
            candidate if name.is_none() => name = Some(candidate.to_string()),
            extra => {
                return Err(Error::Usage(format!(
                    "`packages update` takes at most one Package name (got a second: '{extra}'). \
                     With no name it updates every Git-backed Package."
                )))
            }
        }
    }
    Ok(Command::PackagesUpdate { name, yes })
}

/// `packages apply [DATABASE ...] [--check] [--yes] [--force-all] [--client-data PATH]`.
///
/// Flags and Shard names interleave freely, but a Shard name is validated the moment it is taken:
/// anything flag-shaped that is not one of this verb's own options is REFUSED rather than passed on
/// to a subprocess, exactly as `publish` refuses it.
fn parse_packages_apply(args: &[&str]) -> Result<Command> {
    let mut options = packages::apply::ApplyOptions::default();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match *arg {
            "--check" => options.check = true,
            "--yes" => options.yes = true,
            "--force-all" => options.force_all = true,
            "--client-data" => {
                options.client_data =
                    Some(rest.next().map(|path| (*path).to_string()).ok_or_else(|| {
                        Error::Usage(
                            "`--client-data` needs a path, e.g. `--client-data \
                                 /games/WoW-1.12.1/Data`"
                                .to_string(),
                        )
                    })?);
            }
            option if option.starts_with("--") => {
                return Err(Error::Usage(format!(
                    "unknown `packages apply` option '{option}' — the options are --check, --yes, \
                     --force-all and --client-data PATH"
                )))
            }
            name => {
                publish::validate_database(packages::apply::VERB, name)?;
                options.databases.push(name.to_string());
            }
        }
    }
    Ok(Command::PackagesApply(options))
}

/// `packages watch [DATABASE ...] [--yes] [--client-data PATH]`.
fn parse_packages_watch(args: &[&str]) -> Result<Command> {
    if let Some(option) = args
        .iter()
        .find(|arg| matches!(**arg, "--check" | "--force-all"))
    {
        return Err(Error::Usage(format!(
            "`packages watch` does not take {option}; use it with `packages apply`"
        )));
    }
    match parse_packages_apply(args)? {
        Command::PackagesApply(options) => Ok(Command::PackagesWatch(options)),
        other => Ok(other),
    }
}

fn parse_packages_new(args: &[&str]) -> Result<Command> {
    let mut name = None;
    let mut from = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match *arg {
            "--from" if from.is_none() => {
                from = Some(
                    args.next()
                        .filter(|value| !value.starts_with('-'))
                        .ok_or_else(|| {
                            Error::Usage("`--from` needs a Reference Package name".to_string())
                        })?
                        .to_string(),
                );
            }
            option if option.starts_with('-') => {
                return Err(Error::Usage(format!(
                    "unknown or repeated `packages new` option '{option}'; use NAME [--from RUNG]"
                )))
            }
            value if name.is_none() => name = Some(value.to_string()),
            value => {
                return Err(Error::Usage(format!(
                    "`packages new` takes one name, got '{value}' too"
                )))
            }
        }
    }
    Ok(Command::PackagesNew {
        name: name.ok_or_else(|| Error::Usage("`packages new` needs a name".to_string()))?,
        from: from.unwrap_or_else(|| packages::DEFAULT_REFERENCE.to_string()),
    })
}

/// `client pack --out DIR [--zip]`.
///
/// `--out` and `--zip` interleave freely, the same as `packages apply`'s options — but this verb
/// has no bare positional of its own, so anything that is not one of the two options is refused as
/// an extra argument rather than folded into a Shard-name-shaped list.
fn parse_client_pack(args: &[&str]) -> Result<Command> {
    let mut out: Option<String> = None;
    let mut zip = false;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match *arg {
            "--out" => {
                out = Some(rest.next().map(|path| (*path).to_string()).ok_or_else(|| {
                    Error::Usage(
                        "`--out` needs a directory, e.g. `--out ./client-pack`".to_string(),
                    )
                })?);
            }
            "--zip" => zip = true,
            option if option.starts_with("--") => {
                return Err(Error::Usage(format!(
                    "unknown `client pack` option '{option}' — the options are --out DIR and --zip"
                )))
            }
            other => {
                return Err(Error::Usage(format!(
                    "`client pack` takes no arguments other than --out DIR and --zip (got \
                     '{other}')"
                )))
            }
        }
    }
    let out = out.ok_or_else(|| {
        Error::Usage(
            "`client pack` needs --out DIR, e.g. `client pack --out ./client-pack`".to_string(),
        )
    })?;
    Ok(Command::ClientPack { out, zip })
}

/// `packages config NAME [KEY [VALUE]] [--new]`.
///
/// How many positional arguments there are IS the action: a name lists, a name and a key gets, a
/// name, a key and a value sets. `--new` is consent for the set, so it is refused on the read forms
/// rather than accepted and ignored.
///
/// A VALUE is taken verbatim, dashes and all. An argument that starts with `-` is only read as an
/// option while the value slot is still empty — a config value of `-5` is an ordinary thing to
/// write, and refusing it as an unknown option would be a rule nobody could work around.
fn parse_packages_config(args: &[&str]) -> Result<Command> {
    let mut allow_new = false;
    let mut databases: Vec<String> = Vec::new();
    let mut positional: Vec<String> = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match *arg {
            "--new" => allow_new = true,
            "--database" => match args.next() {
                Some(name) if !name.starts_with('-') => databases.push((*name).to_string()),
                _ => {
                    return Err(Error::Usage(
                        "`--database` needs a Shard name, e.g. `--database lyracore-world-1`; \
                         repeat it for every Shard"
                            .to_string(),
                    ))
                }
            },
            option if option.starts_with('-') && positional.len() < 2 => {
                return Err(Error::Usage(format!(
                    "unknown `packages config` option '{option}' — the options are --new and \
                     --database NAME"
                )))
            }
            other => positional.push((*other).to_string()),
        }
    }

    let (package, rest) = positional.split_first().ok_or_else(|| {
        Error::Usage(
            "`packages config` needs a Package name, e.g. `packages config my-package` to list \
             its keys"
                .to_string(),
        )
    })?;
    let action = match rest {
        [] => packages::config::ConfigAction::List,
        [key] => packages::config::ConfigAction::Get { key: key.clone() },
        [key, value] => packages::config::ConfigAction::Set {
            key: key.clone(),
            value: value.clone(),
            allow_new,
        },
        [_, _, extra, ..] => {
            return Err(Error::Usage(format!(
                "`packages config` sets one key at a time (got a fourth argument: '{extra}'). A \
                 value with spaces has to be quoted."
            )))
        }
    };
    if allow_new && !matches!(action, packages::config::ConfigAction::Set { .. }) {
        return Err(Error::Usage(
            "`--new` is the consent to create a key the Package never seeded, so it only applies \
             to a write: `packages config NAME KEY VALUE --new`."
                .to_string(),
        ));
    }
    Ok(Command::PackagesConfig(packages::config::ConfigOptions {
        package: package.clone(),
        action,
        databases,
    }))
}

/// `packages enable NAME`: one Package name, no options.
///
/// Enabling destroys nothing, so it has no confirmation to answer in advance. `--yes` would be a
/// flag that did nothing.
fn parse_packages_move(verb: &str, args: &[&str]) -> Result<String> {
    match args {
        [name] if !name.starts_with('-') => Ok((*name).to_string()),
        [] => Err(Error::Usage(format!(
            "`packages {verb}` needs a name, e.g. `packages {verb} my-package`"
        ))),
        [_name, other, ..] => Err(Error::Usage(format!(
            "`packages {verb}` takes one name (got a second argument: '{other}')"
        ))),
        [option] => Err(Error::Usage(format!(
            "`packages {verb}` takes a Package name, not an option ('{option}')"
        ))),
    }
}

/// `packages remove NAME [--yes]` and `packages disable NAME [--yes]`, in either order.
///
/// `--yes` answers the confirmation in advance, like `packages add`'s. A name is a Package folder
/// name, so it can never start with `-`; an option-looking argument is refused rather than taken
/// as one.
fn parse_packages_name_and_yes(verb: &str, args: &[&str]) -> Result<(String, bool)> {
    let mut name: Option<String> = None;
    let mut yes = false;
    for arg in args {
        match *arg {
            "--yes" => yes = true,
            option if option.starts_with('-') => {
                return Err(Error::Usage(format!(
                    "unknown `packages {verb}` option '{option}' — the only one is --yes"
                )))
            }
            candidate if name.is_none() => name = Some(candidate.to_string()),
            extra => {
                return Err(Error::Usage(format!(
                    "`packages {verb}` takes one Package at a time (got a second: '{extra}')"
                )))
            }
        }
    }
    name.map(|name| (name, yes)).ok_or_else(|| {
        Error::Usage(format!(
            "`packages {verb}` needs a Package name, e.g. `packages {verb} my-package`"
        ))
    })
}

const ACCOUNT_USAGE: &str =
    "`account` supports: create USER [--password-stdin], password USER [--password-stdin]";

fn parse_account(change: AccountChange, args: &[&str]) -> Result<Command> {
    let (user, source) = match args {
        [user] => (user, PasswordSource::Tty),
        [user, "--password-stdin"] => (user, PasswordSource::Stdin),
        _ => return Err(Error::Usage(ACCOUNT_USAGE.into())),
    };
    Ok(Command::Account {
        change,
        user: (*user).to_string(),
        source,
    })
}

fn parse_import_check(args: &[&str]) -> Result<Command> {
    let mut profile_shards = Vec::new();
    let mut rest = args;
    while let ["--profile-shard", assignment, tail @ ..] = rest {
        if assignment.starts_with('-') {
            break;
        }
        profile_shards.push((*assignment).to_string());
        rest = tail;
    }
    if !rest.is_empty() {
        return Err(Error::Usage(
            "`import check` accepts only --profile-shard PROFILE=SHARD".to_string(),
        ));
    }
    Ok(Command::ImportCheck { profile_shards })
}

fn parse_start(args: &[&str]) -> Result<Command> {
    let mut bind = ClientBind::Loopback;
    let mut foreground = false;
    let mut rest = args;
    loop {
        rest = match rest {
            [] => return Ok(Command::Start { bind, foreground }),
            ["--foreground", tail @ ..] => {
                foreground = true;
                tail
            }
            ["--lan", ip, tail @ ..] if bind == ClientBind::Loopback => {
                bind = ClientBind::parse_lan(ip)?;
                tail
            }
            ["--vpn", ip, tail @ ..] if bind == ClientBind::Loopback => {
                bind = ClientBind::parse_vpn(ip)?;
                tail
            }
            _ => {
                return Err(Error::Usage(
                    "usage: lyracore start [--lan IP | --vpn IP] [--foreground]".into(),
                ))
            }
        };
    }
}

fn parse_dev_up(args: &[&str]) -> Result<Command> {
    let mut bind = ClientBind::Loopback;
    let mut rest = args;
    while let Some((head, tail)) = rest.split_first() {
        match *head {
            // The one Shard is all there is; scripts from before still name it.
            "--single" => rest = tail,
            "--lan" | "--vpn" if bind != ClientBind::Loopback => {
                return Err(Error::Usage(
                    "`dev up` takes one address, from either --lan or --vpn".to_string(),
                ))
            }
            "--vpn" => match tail.split_first() {
                Some((ip, after)) if !ip.starts_with('-') => {
                    bind = ClientBind::parse_vpn(ip)?;
                    rest = after;
                }
                _ => {
                    return Err(Error::Usage(
                        "`dev up --vpn` needs this machine's VPN address, e.g. \
                         `dev up --vpn 100.101.102.103`"
                            .to_string(),
                    ))
                }
            },
            "--lan" => match tail.split_first() {
                Some((ip, after)) if !ip.starts_with('-') => {
                    bind = ClientBind::parse_lan(ip)?;
                    rest = after;
                }
                _ => {
                    return Err(Error::Usage(
                        "`dev up --lan` needs this machine's private-LAN IPv4 address, e.g. \
                         `dev up --lan 192.168.1.50`"
                            .to_string(),
                    ))
                }
            },
            other => {
                return Err(Error::Usage(format!(
                "unknown `dev up` option '{other}' — the only ones are --lan <IP> and --vpn <IP>"
            )))
            }
        }
    }
    Ok(Command::DevUp { bind })
}

fn parse_import_world(args: &[&str]) -> Result<Command> {
    let mut options = ImportOptions::default();
    let mut pinned = false;
    let mut rest = args;
    while let Some((head, tail)) = rest.split_first() {
        match *head {
            "--no-vmap-approval" => {
                options.no_vmap_approval = true;
                rest = tail;
            }
            "--latest" => {
                options.latest = true;
                rest = tail;
            }
            // Commands written for 0.1.0 can carry this flag. The locked snapshot is now the default.
            "--pinned" => {
                pinned = true;
                rest = tail;
            }
            "--world-profile" => match tail.split_first() {
                Some((&name, after))
                    if options.world_profile.is_none()
                        && matches!(name, "alliance-single" | "full-world") =>
                {
                    options.world_profile = Some(name.to_string());
                    rest = after;
                }
                _ => {
                    return Err(Error::Usage(
                        "give --world-profile full-world or alliance-single once".into(),
                    ))
                }
            },
            "--accept" => {
                options.accept = true;
                rest = tail;
            }
            "--client-data" => match tail.split_first() {
                Some((path, after)) if !path.starts_with('-') => {
                    options.client_data = Some((*path).to_string());
                    rest = after;
                }
                _ => {
                    return Err(Error::Usage(
                        "`import --client-data` needs the path to your 1.12.1 client's Data/ \
                         directory, e.g. `--client-data /games/WoW-1.12.1/Data`"
                            .to_string(),
                    ))
                }
            },
            "--profile-shard" => match tail.split_first() {
                Some((assignment, after)) if !assignment.starts_with('-') => {
                    options.profile_shards.push((*assignment).to_string());
                    rest = after;
                }
                _ => {
                    return Err(Error::Usage(
                        "`import --profile-shard` needs PROFILE=SHARD, e.g. \
                         `--profile-shard alliance-kalimdor=lyracore-world-1`"
                            .to_string(),
                    ))
                }
            },
            other if other.starts_with('-') => {
                return Err(Error::Usage(format!(
                    "unknown `import` option '{other}' — the options are --accept, --client-data \
                     PATH, --latest, --no-vmap-approval, --world-profile NAME, and --profile-shard PROFILE=SHARD"
                )))
            }
            other => {
                return Err(Error::Usage(format!(
                    "`import` takes no positional arguments other than the verbs world and vmaps \
                     (got '{other}'). Name the client directory with --client-data {other}"
                )))
            }
        }
    }
    if pinned && options.latest {
        return Err(Error::Usage(
            "`import` takes --pinned or --latest, not both. --pinned selects the tested snapshot, \
             which is the default. --latest selects the newest one"
                .to_string(),
        ));
    }
    Ok(Command::ImportWorld(options))
}

/// `import vmaps [--client-data PATH]`. No `--accept`, deliberately: there is no consent question
/// to answer in advance — the vmaps import fetches nothing and reads only the operator's own
/// client, so a flag that implied otherwise would misdescribe the command.
fn parse_import_vmaps(args: &[&str]) -> Result<Command> {
    let mut options = VmapOptions::default();
    let mut rest = args;
    while let Some((head, tail)) = rest.split_first() {
        match *head {
            "--client-data" => match tail.split_first() {
                Some((path, after)) if !path.starts_with('-') => {
                    options.client_data = Some((*path).to_string());
                    rest = after;
                }
                _ => {
                    return Err(Error::Usage(
                        "`import vmaps --client-data` needs the path to your 1.12.1 client's \
                         Data/ directory, e.g. `--client-data /games/WoW-1.12.1/Data`"
                            .to_string(),
                    ))
                }
            },
            "--profile-shard" => match tail.split_first() {
                Some((assignment, after)) if !assignment.starts_with('-') => {
                    options.profile_shards.push((*assignment).to_string());
                    rest = after;
                }
                _ => {
                    return Err(Error::Usage(
                        "`import vmaps --profile-shard` needs PROFILE=SHARD, e.g. \
                         `--profile-shard alliance-kalimdor=lyracore-world-1`"
                            .to_string(),
                    ))
                }
            },
            other if other.starts_with('-') => {
                return Err(Error::Usage(format!(
                    "unknown `import vmaps` option '{other}' — the options are --client-data PATH \
                     and --profile-shard PROFILE=SHARD (there is no consent to --accept: nothing \
                     is fetched)"
                )))
            }
            other => {
                return Err(Error::Usage(format!(
                    "`import vmaps` takes no positional arguments (got '{other}'). Name the \
                     client directory with --client-data {other}"
                )))
            }
        }
    }
    Ok(Command::ImportVmaps { options })
}

#[cfg(test)]
mod tests {
    fn command(args: &[&str]) -> Command {
        Command::parse(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn a_project_folder_refuses_source_checkout_commands_and_names_the_release_ones() {
        let tmp = tempfile::TempDir::new().unwrap();
        let release = crate::release::tests::release(
            &tmp.path().join("release"),
            &crate::release::tests::manifest(),
        );
        let folder = init::run(&tmp.path().join("realm"), Some(&release)).unwrap();
        let project = ProjectLayout::from_project_folder(&folder, release).unwrap();
        let error = command(&["dev", "up"])
            .check_place(&project, "dev up")
            .unwrap_err();
        assert!(error.to_string().contains("`lyracore start`"), "{error}");
        for args in [
            &["build", "--version", "0.2.0+myname"][..],
            &["publish"],
            &["preflight"],
            &["packages", "new", "x"],
        ] {
            let error = command(args).check_place(&project, args[0]).unwrap_err();
            assert_eq!(error.exit_code(), crate::error::EXIT_USAGE, "{args:?}");
        }
        for args in [
            &["start"][..],
            &["stop"],
            &["status"],
            &["logs"],
            &["import", "--accept"],
            &["account", "create", "ALICE"],
            &["editor"],
            &["packages", "apply"],
            &["update"],
        ] {
            command(args).check_place(&project, args[0]).unwrap();
        }
    }

    #[test]
    fn a_source_checkout_refuses_the_release_commands_and_names_dev() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        let project = ProjectLayout::from_root(tmp.path()).unwrap();
        for (args, named) in [
            (&["start"][..], "lyracore dev up"),
            (&["stop"], "lyracore dev down"),
            (&["status"], "lyracore dev status"),
            (&["logs"], "lyracore dev logs"),
        ] {
            let error = command(args).check_place(&project, args[0]).unwrap_err();
            assert!(error.to_string().contains(named), "{error}");
        }
    }

    #[test]
    fn a_checkout_without_native_rules_can_only_stop_its_realm_and_update_its_cli() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        // LyraCore 0.1.1 has a Native Host too. It runs a WASM Module.
        std::fs::create_dir(tmp.path().join("native-host")).unwrap();
        std::fs::write(tmp.path().join("native-host/prepare-host.py"), "").unwrap();
        let project = ProjectLayout::from_root(tmp.path()).unwrap();
        let every = [
            &["build", "--version", "0.1.0"][..],
            &["dev", "up"],
            &["publish"],
            &["preflight"],
            &["packages", "apply"],
        ];
        for args in every {
            let error = command(args).check_place(&project, args[0]).unwrap_err();
            assert_eq!(error.exit_code(), crate::error::EXIT_USAGE, "{args:?}");
            assert!(error.to_string().contains("has no native rules"), "{error}");
        }
        for args in [
            &["dev", "down"][..],
            &["dev", "status"],
            &["dev", "logs"],
            &["update"],
        ] {
            command(args).check_place(&project, args[0]).unwrap();
        }
        ProjectLayout::native_rules_for_test(tmp.path());
        for args in every {
            command(args).check_place(&project, args[0]).unwrap();
        }
    }

    #[test]
    fn build_takes_a_version_output_folder_and_editor_folder_once_each() {
        assert_eq!(
            command(&[
                "build",
                "--out",
                "dist",
                "--version",
                "0.1.0-alpha.1",
                "--editor",
                "meld",
                "--tuned"
            ]),
            Command::Build(build::BuildOptions {
                version: "0.1.0-alpha.1".into(),
                out: Some("dist".into()),
                editor: Some("meld".into()),
                tuned: true,
            })
        );
        let args = |args: &[&str]| args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        for bad in [
            &["build", "--version"][..],
            &["build", "--version", "1", "--version", "2"],
            &["build", "--version", "1", "--target", "x"],
            &["build", "--version", "1", "--editor"],
            &[
                "build",
                "--version",
                "1",
                "--editor",
                "one",
                "--editor",
                "two",
            ],
        ] {
            assert!(Command::parse(&args(bad)).is_err(), "{bad:?}");
        }
    }

    use super::*;

    fn parse(line: &str) -> Result<Command> {
        let args: Vec<String> = line.split_whitespace().map(String::from).collect();
        Command::parse(&args)
    }

    #[test]
    fn check_and_smoke_require_explicit_valid_arguments() {
        for command in [
            "dev check extra",
            "dev smoke",
            "dev smoke ALICE",
            "dev smoke --bad Ginger",
            "import check --accept",
            "import check --profile-shard",
        ] {
            assert!(parse(command).is_err(), "{command}");
        }
        assert_eq!(
            parse("import check --profile-shard instances=pool").unwrap(),
            Command::ImportCheck {
                profile_shards: vec!["instances=pool".into()]
            }
        );
        assert_eq!(
            parse("dev smoke ALICE Ginger --password-stdin").unwrap(),
            Command::DevSmoke {
                account: "ALICE".into(),
                character: "Ginger".into(),
                source: PasswordSource::Stdin,
            }
        );
    }

    #[test]
    fn watch_accepts_no_publish_or_target_overrides() {
        for flags in [
            "--yes",
            "--server http://127.0.0.1:3001",
            "-c",
            "lyracore",
            "--lan 192.168.1.20",
            "--single",
        ] {
            assert!(parse(&format!("dev watch {flags}")).is_err());
        }
    }

    #[test]
    fn the_documented_surface_parses() {
        assert_eq!(parse("doctor").unwrap(), Command::Doctor);
        assert_eq!(
            parse("dev up").unwrap(),
            Command::DevUp {
                bind: ClientBind::Loopback,
            }
        );
        assert_eq!(
            parse("dev watch").unwrap(),
            Command::DevWatch { whole: false }
        );
        assert_eq!(
            parse("dev watch --whole").unwrap(),
            Command::DevWatch { whole: true }
        );
        assert_eq!(parse("dev status").unwrap(), Command::DevStatus);
        assert_eq!(parse("dev check").unwrap(), Command::DevCheck);
        assert_eq!(
            parse("dev smoke ALICE Ginger").unwrap(),
            Command::DevSmoke {
                account: "ALICE".into(),
                character: "Ginger".into(),
                source: PasswordSource::Tty,
            }
        );
        assert_eq!(parse("dev logs").unwrap(), Command::DevLogs { all: false });
        assert_eq!(
            parse("dev down").unwrap(),
            Command::DevDown { forget: false }
        );
        assert_eq!(
            parse("account create TEST --password-stdin").unwrap(),
            Command::Account {
                change: AccountChange::Create,
                user: "TEST".to_string(),
                source: PasswordSource::Stdin,
            }
        );
    }

    #[test]
    fn account_create_without_the_flag_prompts_instead() {
        assert_eq!(
            parse("account create TEST").unwrap(),
            Command::Account {
                change: AccountChange::Create,
                user: "TEST".to_string(),
                source: PasswordSource::Tty,
            }
        );
    }

    #[test]
    fn account_password_is_its_own_command() {
        for (line, source) in [
            ("account password TEST", PasswordSource::Tty),
            (
                "account password TEST --password-stdin",
                PasswordSource::Stdin,
            ),
        ] {
            assert_eq!(
                parse(line).unwrap(),
                Command::Account {
                    change: AccountChange::Password,
                    user: "TEST".to_string(),
                    source,
                }
            );
        }
        assert!(parse("account password TEST hunter2").is_err());
    }

    #[test]
    fn dev_logs_takes_the_name_of_the_one_log() {
        assert_eq!(
            parse("dev logs spacetime").unwrap(),
            parse("dev logs").unwrap()
        );
        assert!(parse("dev logs gateway").is_err());
    }

    #[test]
    fn start_takes_lan_and_foreground_in_any_order() {
        let lan = || ClientBind::parse_lan("192.168.1.50").unwrap();
        for (line, bind, foreground) in [
            ("start", ClientBind::Loopback, false),
            ("start --foreground", ClientBind::Loopback, true),
            ("start --lan 192.168.1.50", lan(), false),
            ("start --lan 192.168.1.50 --foreground", lan(), true),
            ("start --foreground --lan 192.168.1.50", lan(), true),
        ] {
            assert_eq!(
                parse(line).unwrap(),
                Command::Start { bind, foreground },
                "{line}"
            );
        }
        for line in ["start --lan", "start --lan 8.8.8.8", "start now"] {
            assert!(parse(line).is_err(), "{line}");
        }
    }

    #[test]
    fn vpn_takes_a_shared_range_address_and_excludes_lan() {
        let host = |line: &str| match parse(line) {
            Ok(Command::Start { bind, .. } | Command::DevUp { bind, .. }) => bind.host(),
            other => panic!("`{line}`: {other:?}"),
        };
        for line in [
            "start --vpn 100.101.102.103",
            "start --foreground --vpn 100.101.102.103",
            "dev up --vpn 100.101.102.103",
        ] {
            assert_eq!(host(line), "100.101.102.103", "{line}");
        }
        for start in ["start", "dev up"] {
            for options in [
                "--vpn",
                "--vpn 0.0.0.0",
                "--vpn 203.0.113.7",
                "--lan 100.101.102.103",
                "--lan 192.168.1.50 --vpn 100.101.102.103",
                "--vpn 100.101.102.103 --lan 192.168.1.50",
            ] {
                let line = format!("{start} {options}");
                let error = parse(&line).unwrap_err();
                assert_eq!(error.exit_code(), crate::error::EXIT_USAGE, "{line}");
            }
        }
    }

    #[test]
    fn stop_takes_forget_and_nothing_else() {
        assert_eq!(parse("stop").unwrap(), Command::Stop { forget: false });
        assert_eq!(
            parse("stop --forget").unwrap(),
            Command::Stop { forget: true }
        );
        assert!(parse("stop --all").is_err());
    }

    #[test]
    fn down_takes_forget() {
        assert_eq!(
            parse("dev down --forget").unwrap(),
            Command::DevDown { forget: true }
        );
    }

    #[test]
    fn no_arguments_shows_help_rather_than_failing() {
        assert_eq!(parse("").unwrap(), Command::Help);
    }

    #[test]
    fn lan_needs_a_private_address_and_no_other_option_is_invented() {
        assert_eq!(
            parse("dev up --lan 192.168.1.50").unwrap(),
            Command::DevUp {
                bind: ClientBind::parse_lan("192.168.1.50").unwrap(),
            }
        );
        for line in [
            "dev up --lan",             // no address
            "dev up --lan 203.0.113.7", // outside private ranges
            "dev up --lan 0.0.0.0",     // every interface
            "dev up --public",          // not a flag this CLI has
            "dev up --sharded",
            "dev up --lan 10.0.0.1 extra",
            "dev up --lan --single", // an option is not an address
        ] {
            let error = parse(line).unwrap_err();
            assert_eq!(
                error.exit_code(),
                crate::error::EXIT_USAGE,
                "`{line}` should be a usage error"
            );
        }
    }

    #[test]
    fn a_script_that_still_names_the_single_shard_works() {
        assert_eq!(parse("dev up --single").unwrap(), parse("dev up").unwrap());
    }

    #[test]
    fn publish_with_no_names_parses_to_an_empty_list_and_takes_names_verbatim() {
        assert_eq!(
            parse("publish").unwrap(),
            Command::Publish {
                databases: vec![],
                skip_preflight: false,
                server: None,
            }
        );
        assert_eq!(
            parse("publish lyracore lyracore-world-1").unwrap(),
            Command::Publish {
                databases: vec!["lyracore".to_string(), "lyracore-world-1".to_string()],
                skip_preflight: false,
                server: None,
            }
        );
    }

    #[test]
    fn publish_accepts_skip_preflight_with_or_without_names() {
        assert_eq!(
            parse("publish --skip-preflight").unwrap(),
            Command::Publish {
                databases: vec![],
                skip_preflight: true,
                server: None,
            }
        );
        assert_eq!(
            parse("publish --skip-preflight realm-core").unwrap(),
            Command::Publish {
                databases: vec!["realm-core".to_string()],
                skip_preflight: true,
                server: None,
            }
        );
    }

    #[test]
    fn publish_refuses_the_destructive_flag_at_the_command_line() {
        // The one unrecoverable mistake available here. Exit 2, before anything runs.
        for line in [
            "publish -c",
            "publish --delete-data",
            "publish lyracore -c",
            "publish --clear",
        ] {
            let error = parse(line).unwrap_err();
            assert_eq!(
                error.exit_code(),
                crate::error::EXIT_USAGE,
                "`{line}` should be refused"
            );
            assert!(error.to_string().contains("Refusing"), "`{line}`: {error}");
        }
    }

    #[test]
    fn publish_parses_an_explicit_native_target() {
        assert_eq!(
            parse("publish --server http://127.0.0.1:13000 lyracore --skip-preflight").unwrap(),
            Command::Publish {
                databases: vec!["lyracore".into()],
                skip_preflight: true,
                server: Some("http://127.0.0.1:13000".into())
            }
        );
        for command in [
            "publish --server",
            "publish --server local",
            "publish --server http://127.0.0.1:13000 --server http://127.0.0.1:14000",
            "publish --server http://127.0.0.1:13000 -c",
        ] {
            assert!(parse(command).is_err(), "{command}");
        }
    }

    #[test]
    fn sql_takes_exactly_one_non_empty_query() {
        assert_eq!(
            Command::parse(&["sql".into(), "SELECT 1".into()]).unwrap(),
            Command::Sql {
                query: "SELECT 1".into()
            }
        );
        assert!(Command::parse(&["sql".into()]).is_err());
        assert!(Command::parse(&["sql".into(), " ".into()]).is_err());
        assert!(Command::parse(&["sql".into(), "SELECT".into(), "1".into()]).is_err());
    }

    #[test]
    fn editor_takes_no_arguments() {
        assert_eq!(parse("editor").unwrap(), Command::Editor);
        assert!(parse("editor --wow /games").is_err());
    }

    #[test]
    fn preflight_takes_no_arguments() {
        assert_eq!(parse("preflight").unwrap(), Command::Preflight);
        assert!(parse("preflight lyracore").is_err());
    }

    #[test]
    fn release_import_and_http_options() {
        assert_eq!(
            parse("init realm --http-port 13001").unwrap(),
            Command::Init {
                folder: "realm".into(),
                http_port: 13001
            }
        );
        for port in ["0", "3724", "8085", "65536", "0.0.0.0:4000"] {
            assert!(parse(&format!("init realm --http-port {port}")).is_err());
        }
        assert_eq!(
            parse("import --pinned --world-profile alliance-single").unwrap(),
            Command::ImportWorld(ImportOptions {
                world_profile: Some("alliance-single".into()),
                ..Default::default()
            })
        );
        assert!(parse("import --world-profile instances").is_err());
        assert_eq!(parse("import --pinned").unwrap(), parse("import").unwrap());
        for both in ["import --pinned --latest", "import world --latest --pinned"] {
            assert!(matches!(parse(both), Err(Error::Usage(_))), "{both}");
        }
        assert_eq!(
            parse("import --latest").unwrap(),
            Command::ImportWorld(ImportOptions {
                latest: true,
                ..Default::default()
            })
        );
        for command in ["import", "import world"] {
            assert_eq!(
                parse(&format!("{command} --no-vmap-approval")).unwrap(),
                Command::ImportWorld(ImportOptions {
                    no_vmap_approval: true,
                    ..Default::default()
                })
            );
        }
        assert!(parse("import vmaps --no-vmap-approval").is_err());
    }

    #[test]
    fn import_parses_its_options_in_any_order() {
        assert_eq!(
            parse("import").unwrap(),
            Command::ImportWorld(import::ImportOptions::default())
        );
        assert_eq!(
            parse("import --accept").unwrap(),
            Command::ImportWorld(import::ImportOptions {
                accept: true,
                world_profile: None,
                latest: false,
                no_vmap_approval: false,
                client_data: None,
                profile_shards: vec![],
            })
        );
        assert_eq!(
            parse("import --client-data /games/wow/Data --accept").unwrap(),
            Command::ImportWorld(import::ImportOptions {
                accept: true,
                world_profile: None,
                latest: false,
                no_vmap_approval: false,
                client_data: Some("/games/wow/Data".to_string()),
                profile_shards: vec![],
            })
        );
        assert_eq!(
            parse("import --accept --client-data /games/wow/Data").unwrap(),
            Command::ImportWorld(import::ImportOptions {
                accept: true,
                world_profile: None,
                latest: false,
                no_vmap_approval: false,
                client_data: Some("/games/wow/Data".to_string()),
                profile_shards: vec![],
            })
        );
    }

    #[test]
    fn import_parses_profile_shards_for_world_and_vmaps() {
        let profile_shards = vec![
            "alliance-eastern=lyracore".to_string(),
            "alliance-kalimdor=lyracore-world-1".to_string(),
            "instances=lyracore-instances".to_string(),
        ];
        assert_eq!(
            parse("import world --profile-shard alliance-eastern=lyracore --profile-shard alliance-kalimdor=lyracore-world-1 --profile-shard instances=lyracore-instances").unwrap(),
            Command::ImportWorld(import::ImportOptions {
                accept: false,
                world_profile: None,
                latest: false,
                no_vmap_approval: false,
                client_data: None,
                profile_shards: profile_shards.clone(),
            })
        );
        assert_eq!(
            parse("import vmaps --profile-shard alliance-eastern=lyracore --profile-shard alliance-kalimdor=lyracore-world-1 --profile-shard instances=lyracore-instances").unwrap(),
            Command::ImportVmaps {
                options: import::VmapOptions {
                    client_data: None,
                    profile_shards,
                },
            }
        );
    }

    #[test]
    fn bare_import_is_an_alias_of_import_world() {
        // One command, two spellings — the parser routes both through the same arm, so the two
        // cannot drift apart.
        for line in ["", " --accept", " --accept --client-data /games/wow/Data"] {
            assert_eq!(
                parse(&format!("import{line}")).unwrap(),
                parse(&format!("import world{line}")).unwrap(),
                "`import{line}`"
            );
        }
    }

    #[test]
    fn import_vmaps_takes_client_data_and_profile_shards() {
        assert_eq!(
            parse("import vmaps").unwrap(),
            Command::ImportVmaps {
                options: import::VmapOptions::default()
            }
        );
        assert_eq!(
            parse("import vmaps --client-data /games/wow/Data").unwrap(),
            Command::ImportVmaps {
                options: import::VmapOptions {
                    client_data: Some("/games/wow/Data".to_string()),
                    profile_shards: vec![],
                },
            }
        );
    }

    #[test]
    fn import_vmaps_refuses_accept_because_it_has_no_consent_question() {
        let error = parse("import vmaps --accept").unwrap_err();
        assert_eq!(error.exit_code(), crate::error::EXIT_USAGE);
        assert!(error.to_string().contains("--client-data"), "{error}");
    }

    #[test]
    fn import_vmaps_refuses_a_bare_path_by_naming_the_flag_it_wanted() {
        for line in ["import vmaps /games/wow/Data", "import vmaps --client-data"] {
            let error = parse(line).unwrap_err();
            assert_eq!(error.exit_code(), crate::error::EXIT_USAGE, "{line}");
        }
    }

    #[test]
    fn import_refuses_a_bare_path_by_naming_the_flag_it_wanted() {
        let error = parse("import /games/wow/Data").unwrap_err();
        assert_eq!(error.exit_code(), crate::error::EXIT_USAGE);
        assert!(error.to_string().contains("--client-data"), "{error}");
    }

    #[test]
    fn import_rejects_an_empty_or_flag_shaped_client_data_value() {
        for line in [
            "import --client-data",
            "import --client-data --accept",
            "import --nonsense",
        ] {
            let error = parse(line).unwrap_err();
            assert_eq!(
                error.exit_code(),
                crate::error::EXIT_USAGE,
                "`{line}` should be a usage error"
            );
        }
    }

    #[test]
    fn the_help_text_documents_import() {
        // `import` is one of the first-five-minutes commands, so the short help names it too —
        // but its options and verbs are contributor-depth detail and only show up in the full
        // listing.
        assert!(USAGE.contains("lyracore import"), "{USAGE}");
        assert!(USAGE_ALL.contains("lyracore import"), "{USAGE_ALL}");
        assert!(USAGE_ALL.contains("lyracore import world"), "{USAGE_ALL}");
        assert!(USAGE_ALL.contains("lyracore import vmaps"), "{USAGE_ALL}");
        assert!(USAGE_ALL.contains("--client-data"), "{USAGE_ALL}");
        assert!(USAGE_ALL.contains("--accept"), "{USAGE_ALL}");
        assert!(USAGE.contains("before play"), "{USAGE}");
        assert!(
            USAGE_ALL.contains("Eastern Kingdoms and Kalimdor"),
            "{USAGE_ALL}"
        );
        for option in ["full-world", "--world-profile alliance-single", "--latest"] {
            assert!(USAGE_ALL.contains(option), "{USAGE_ALL}");
        }
        assert!(USAGE_ALL.contains("populated World Shard"), "{USAGE_ALL}");
    }

    #[test]
    fn unknown_commands_are_usage_errors() {
        for line in [
            "nonsense",
            "dev",
            "dev sideways",
            "account",
            "account create",
            "account password",
        ] {
            let error = parse(line).unwrap_err();
            assert_eq!(
                error.exit_code(),
                crate::error::EXIT_USAGE,
                "`{line}` should be a usage error"
            );
        }
    }

    #[test]
    fn production_status_requires_an_explicit_topology_and_log() {
        assert_eq!(
            parse(
                "production status --server http://127.0.0.1:3000 --gateway-log /tmp/gw.log \
                 --realm-core lyracore-realm \
                 lyracore lyracore-world-1 lyracore-instances lyracore-realm"
            )
            .unwrap(),
            Command::ProductionStatus(production::StatusOptions {
                server: "http://127.0.0.1:3000".into(),
                gateway_log: "/tmp/gw.log".into(),
                realm_core: "lyracore-realm".into(),
                databases: vec![
                    "lyracore".into(),
                    "lyracore-world-1".into(),
                    "lyracore-instances".into(),
                    "lyracore-realm".into(),
                ],
            })
        );
    }

    #[test]
    fn production_status_refuses_implicit_or_ambiguous_topology() {
        for line in [
            "production status --server local --realm-core lyracore-realm lyracore lyracore-realm",
            "production status --server local --gateway-log /tmp/gw.log lyracore lyracore-realm",
            "production status --server local --gateway-log /tmp/gw.log --realm-core lyracore-realm lyracore",
            "production status --server local --gateway-log /tmp/gw.log --realm-core lyracore-realm lyracore-realm lyracore-realm",
            "production status --server local --gateway-log /tmp/one.log --gateway-log /tmp/two.log --realm-core lyracore-realm lyracore lyracore-realm",
            "production status --server local --gateway-log /tmp/gw.log --realm-core one --realm-core two lyracore one two",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }

    #[test]
    fn production_status_requires_one_explicit_spacetime_server() {
        assert!(parse(
            "production status --server http://127.0.0.1:3000 --gateway-log /tmp/gw.log \
             --realm-core lyracore-realm lyracore lyracore-realm"
        )
        .is_ok());
        assert!(parse(
            "production status --gateway-log /tmp/gw.log --realm-core lyracore-realm \
             lyracore lyracore-realm"
        )
        .is_err());
        assert!(parse(
            "production status --server local --server http://127.0.0.1:3000 \
             --gateway-log /tmp/gw.log --realm-core lyracore-realm lyracore lyracore-realm"
        )
        .is_err());
    }

    #[test]
    fn a_trailing_password_argument_is_refused() {
        // The old `gateway provision USER PASSWORD` shape must not be silently accepted here,
        // or the password would land in argv again.
        assert!(parse("account create TEST hunter2").is_err());
    }

    // ---- config ----

    #[test]
    fn bare_config_shows_and_set_client_data_takes_a_path() {
        assert_eq!(parse("config").unwrap(), Command::ConfigShow);
        assert_eq!(
            parse("config set client-data /games/wow/Data").unwrap(),
            Command::ConfigSetClientData {
                path: "/games/wow/Data".to_string(),
            }
        );
    }

    #[test]
    fn config_set_client_data_without_a_path_is_a_usage_error() {
        let error = parse("config set client-data").unwrap_err();
        assert_eq!(error.exit_code(), crate::error::EXIT_USAGE);
    }

    #[test]
    fn an_unknown_config_key_names_client_data_as_the_only_one() {
        for line in ["config set nonsense value", "config wipe"] {
            let error = parse(line).unwrap_err().to_string();
            assert!(error.contains("client-data"), "{line}: {error}");
        }
    }

    #[test]
    fn the_help_text_documents_config() {
        assert!(USAGE_ALL.contains("lyracore config"), "{USAGE_ALL}");
        assert!(USAGE_ALL.contains("client-data"), "{USAGE_ALL}");
    }

    // ---- client sync ----

    #[test]
    fn client_sync_takes_no_arguments() {
        assert_eq!(parse("client sync").unwrap(), Command::ClientSync);
        assert!(parse("client sync extra").is_err());
    }

    #[test]
    fn client_without_a_recognised_verb_names_the_ones_that_exist() {
        for line in ["client", "client install"] {
            let error = parse(line).unwrap_err().to_string();
            assert!(error.contains("sync"), "{line}: {error}");
            assert!(error.contains("pack"), "{line}: {error}");
        }
    }

    #[test]
    fn the_help_text_documents_client_sync() {
        assert!(USAGE_ALL.contains("lyracore client sync"), "{USAGE_ALL}");
    }

    // ---- client pack ----

    #[test]
    fn client_pack_takes_out_and_an_optional_zip_in_either_order() {
        assert_eq!(
            parse("client pack --out ./client-pack").unwrap(),
            Command::ClientPack {
                out: "./client-pack".to_string(),
                zip: false,
            }
        );
        assert_eq!(
            parse("client pack --out ./client-pack --zip").unwrap(),
            Command::ClientPack {
                out: "./client-pack".to_string(),
                zip: true,
            }
        );
        assert_eq!(
            parse("client pack --zip --out ./client-pack").unwrap(),
            Command::ClientPack {
                out: "./client-pack".to_string(),
                zip: true,
            }
        );
    }

    #[test]
    fn client_pack_without_out_is_a_usage_error_naming_out() {
        let error = parse("client pack").unwrap_err();
        assert_eq!(error.exit_code(), crate::error::EXIT_USAGE);
        assert!(error.to_string().contains("--out"), "{error}");

        let error = parse("client pack --zip").unwrap_err();
        assert!(error.to_string().contains("--out"), "{error}");
    }

    #[test]
    fn client_pack_rejects_an_unknown_flag_distinctly_from_a_missing_out() {
        let error = parse("client pack --out ./client-pack --bogus").unwrap_err();
        assert!(error.to_string().contains("--bogus"), "{error}");
        assert!(error.to_string().contains("unknown"), "{error}");
    }

    #[test]
    fn client_pack_rejects_an_extra_positional_distinctly_from_an_unknown_flag() {
        let error = parse("client pack --out ./client-pack extra").unwrap_err();
        assert!(error.to_string().contains("extra"), "{error}");
        assert!(!error.to_string().contains("unknown"), "{error}");
    }

    #[test]
    fn client_pack_out_with_no_value_is_a_usage_error() {
        let error = parse("client pack --out").unwrap_err();
        assert!(error.to_string().contains("--out"), "{error}");
    }

    #[test]
    fn the_help_text_documents_client_pack() {
        assert!(
            USAGE_ALL.contains("lyracore client pack --out DIR [--zip]"),
            "{USAGE_ALL}"
        );
    }

    // ---- character gm ----

    #[test]
    fn character_gm_parses_true_and_false() {
        assert_eq!(
            parse("character gm Ginger true").unwrap(),
            Command::CharacterGm {
                name: "Ginger".to_string(),
                enabled: true,
            }
        );
        assert_eq!(
            parse("character gm Ginger false").unwrap(),
            Command::CharacterGm {
                name: "Ginger".to_string(),
                enabled: false,
            }
        );
    }

    #[test]
    fn character_gm_refuses_anything_but_true_or_false() {
        for line in ["character gm Ginger 1", "character gm Ginger yes"] {
            let error = parse(line).unwrap_err();
            assert_eq!(error.exit_code(), crate::error::EXIT_USAGE, "{line}");
        }
    }

    #[test]
    fn character_without_a_recognised_verb_names_gm_as_the_one_that_exists() {
        for line in [
            "character",
            "character gm",
            "character gm Ginger",
            "character sideways",
        ] {
            let error = parse(line).unwrap_err().to_string();
            assert!(error.contains("gm"), "{line}: {error}");
        }
    }

    #[test]
    fn the_help_text_documents_character_gm() {
        assert!(USAGE_ALL.contains("character gm"), "{USAGE_ALL}");
    }

    // ---- packages ----

    #[test]
    fn packages_add_takes_one_package_source_and_the_confirmation_flag_in_either_order() {
        assert_eq!(
            parse("packages add /src/greeter").unwrap(),
            Command::PackagesAdd {
                source: "/src/greeter".to_string(),
                yes: false,
            }
        );
        for line in [
            "packages add /src/greeter --yes",
            "packages add --yes /src/greeter",
        ] {
            assert_eq!(
                parse(line).unwrap(),
                Command::PackagesAdd {
                    source: "/src/greeter".to_string(),
                    yes: true,
                },
                "`{line}`"
            );
        }
    }

    #[test]
    fn a_git_url_reaches_add_verbatim() {
        // Parsing never decides what a Package Source IS: `packages::add` does, against the
        // filesystem. A URL mangled here (a stripped suffix, a normalised host) would be a URL
        // nobody typed being cloned.
        for url in [
            "https://example.invalid/greeter.git",
            "ssh://git@example.invalid/greeter.git",
            "git://example.invalid/greeter",
            "git@example.invalid:team/greeter.git",
        ] {
            assert_eq!(
                parse(&format!("packages add {url}")).unwrap(),
                Command::PackagesAdd {
                    source: url.to_string(),
                    yes: false,
                },
                "{url}"
            );
        }
    }

    #[test]
    fn packages_add_refuses_no_source_two_sources_and_invented_options() {
        for line in [
            "packages add",
            "packages add --yes",
            "packages add /src/one /src/two",
            "packages add /src/greeter --force",
        ] {
            let error = parse(line).unwrap_err();
            assert_eq!(error.exit_code(), crate::error::EXIT_USAGE, "{line}");
        }
    }

    #[test]
    fn packages_update_takes_an_optional_name_and_the_confirmation_flag() {
        assert_eq!(
            parse("packages update").unwrap(),
            Command::PackagesUpdate {
                name: None,
                yes: false
            }
        );
        assert_eq!(
            parse("packages update --yes").unwrap(),
            Command::PackagesUpdate {
                name: None,
                yes: true
            }
        );
        for line in [
            "packages update greeter --yes",
            "packages update --yes greeter",
        ] {
            assert_eq!(
                parse(line).unwrap(),
                Command::PackagesUpdate {
                    name: Some("greeter".to_string()),
                    yes: true
                },
                "{line}"
            );
        }
        for line in ["packages update one two", "packages update greeter --force"] {
            let error = parse(line).unwrap_err();
            assert_eq!(error.exit_code(), crate::error::EXIT_USAGE, "{line}");
        }
    }

    #[test]
    fn packages_list_takes_no_arguments() {
        assert_eq!(parse("packages list").unwrap(), Command::PackagesList);
        assert!(parse("packages list --all").is_err());
    }

    #[test]
    fn packages_new_takes_one_name() {
        assert_eq!(
            parse("packages new greeter").unwrap(),
            Command::PackagesNew {
                name: "greeter".to_string(),
                from: packages::DEFAULT_REFERENCE.to_string(),
            }
        );
    }

    #[test]
    fn packages_new_accepts_from_on_either_side_of_the_name() {
        for line in [
            "packages new greeter --from example-rust",
            "packages new --from example-rust greeter",
        ] {
            assert_eq!(
                parse(line).unwrap(),
                Command::PackagesNew {
                    name: "greeter".to_string(),
                    from: "example-rust".to_string(),
                }
            );
        }
    }

    #[test]
    fn packages_new_refuses_no_name_and_a_second_argument() {
        for line in [
            "packages new",
            "packages new greeter extra",
            "packages new greeter --from",
            "packages new greeter --from --bad",
            "packages new greeter --from example-rust --from example-data",
            "packages new --bad greeter",
        ] {
            let error = parse(line).unwrap_err();
            assert_eq!(error.exit_code(), crate::error::EXIT_USAGE, "{line}");
        }
    }

    #[test]
    fn packages_build_takes_no_arguments() {
        assert_eq!(parse("packages build").unwrap(), Command::PackagesBuild);
        for line in ["packages build --watch", "packages build my-package"] {
            assert!(parse(line).is_err(), "{line}");
        }
    }

    #[test]
    fn packages_check_takes_no_arguments() {
        assert_eq!(parse("packages check").unwrap(), Command::PackagesCheck);
        for line in ["packages check --watch", "packages check my-package"] {
            assert!(parse(line).is_err(), "{line}");
        }
    }

    #[test]
    fn packages_apply_takes_shard_names_and_its_own_options_in_any_order() {
        assert_eq!(
            parse("packages apply").unwrap(),
            Command::PackagesApply(packages::apply::ApplyOptions::default())
        );
        assert_eq!(
            parse("packages apply lyracore --check lyracore-kalimdor --force-all --yes").unwrap(),
            Command::PackagesApply(packages::apply::ApplyOptions {
                databases: vec!["lyracore".to_string(), "lyracore-kalimdor".to_string()],
                client_data: None,
                check: true,
                yes: true,
                force_all: true,
                watching: false,
            })
        );
        assert_eq!(
            parse("packages apply --client-data /games/Data lyracore").unwrap(),
            Command::PackagesApply(packages::apply::ApplyOptions {
                databases: vec!["lyracore".to_string()],
                client_data: Some("/games/Data".to_string()),
                ..Default::default()
            })
        );
    }

    #[test]
    fn packages_watch_takes_the_options_of_apply_that_fit_every_round() {
        assert_eq!(
            parse("packages watch lyracore --yes").unwrap(),
            Command::PackagesWatch(packages::apply::ApplyOptions {
                databases: vec!["lyracore".to_string()],
                yes: true,
                ..Default::default()
            })
        );
        for line in [
            "packages watch --check",
            "packages watch --force-all",
            "packages watch --delete-data",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }

    /// The same guard `publish` has: a Shard list is names only, and a flag hidden among them is
    /// refused at parse time rather than forwarded to the importer.
    #[test]
    fn packages_apply_refuses_a_flag_shaped_shard_name() {
        for line in [
            "packages apply -c",
            "packages apply lyracore --delete-data",
            "packages apply --unknown",
            "packages apply --client-data",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }

    /// How many positional arguments there are IS the action.
    #[test]
    fn packages_config_reads_its_action_from_the_number_of_arguments() {
        use packages::config::{ConfigAction, ConfigOptions};

        assert_eq!(
            parse("packages config greeter").unwrap(),
            Command::PackagesConfig(ConfigOptions {
                package: "greeter".to_string(),
                action: ConfigAction::List,
                databases: vec![],
            })
        );
        assert_eq!(
            parse("packages config greeter greeting").unwrap(),
            Command::PackagesConfig(ConfigOptions {
                package: "greeter".to_string(),
                action: ConfigAction::Get {
                    key: "greeting".to_string()
                },
                databases: vec![],
            })
        );
        assert_eq!(
            parse("packages config greeter greeting Hello").unwrap(),
            Command::PackagesConfig(ConfigOptions {
                package: "greeter".to_string(),
                action: ConfigAction::Set {
                    key: "greeting".to_string(),
                    value: "Hello".to_string(),
                    allow_new: false,
                },
                databases: vec![],
            })
        );
    }

    #[test]
    fn packages_config_takes_the_new_consent_in_any_position_of_a_write() {
        use packages::config::{ConfigAction, ConfigOptions};

        let expected = Command::PackagesConfig(ConfigOptions {
            package: "greeter".to_string(),
            action: ConfigAction::Set {
                key: "greeting".to_string(),
                value: "Hello".to_string(),
                allow_new: true,
            },
            databases: vec![],
        });
        for line in [
            "packages config greeter greeting Hello --new",
            "packages config --new greeter greeting Hello",
            "packages config greeter --new greeting Hello",
        ] {
            assert_eq!(parse(line).unwrap(), expected, "{line}");
        }
    }

    /// `--database` names each Shard, once per Shard.
    #[test]
    fn packages_config_takes_explicit_shard_names() {
        use packages::config::{ConfigAction, ConfigOptions};

        assert_eq!(
            parse("packages config greeter --database lyracore --database lyracore-world-1")
                .unwrap(),
            Command::PackagesConfig(ConfigOptions {
                package: "greeter".to_string(),
                action: ConfigAction::List,
                databases: vec!["lyracore".to_string(), "lyracore-world-1".to_string()],
            })
        );
        for line in [
            "packages config greeter --database",
            "packages config greeter --database --new",
        ] {
            let error = parse(line).unwrap_err();
            assert_eq!(error.exit_code(), crate::error::EXIT_USAGE, "{line}");
            assert!(
                error.to_string().contains("needs a Shard name"),
                "{line}: {error}"
            );
        }
    }

    /// `--new` is consent for a write. On a read it would be a flag that did nothing, so it is
    /// refused rather than accepted and dropped.
    #[test]
    fn packages_config_refuses_the_new_consent_on_a_read() {
        for line in [
            "packages config greeter --new",
            "packages config greeter greeting --new",
        ] {
            let error = parse(line).unwrap_err();
            assert_eq!(error.exit_code(), crate::error::EXIT_USAGE, "{line}");
            assert!(
                error.to_string().contains("only applies to a write"),
                "{line}: {error}"
            );
        }
    }

    /// A config value is arbitrary Operator text. `-5` is an ordinary thing to write, and reading it
    /// as an unknown option would be a rule with no way around it.
    #[test]
    fn packages_config_takes_a_dash_leading_value_verbatim() {
        use packages::config::{ConfigAction, ConfigOptions};

        assert_eq!(
            parse("packages config greeter offset -5").unwrap(),
            Command::PackagesConfig(ConfigOptions {
                package: "greeter".to_string(),
                action: ConfigAction::Set {
                    key: "offset".to_string(),
                    value: "-5".to_string(),
                    allow_new: false,
                },
                databases: vec![],
            })
        );
    }

    #[test]
    fn packages_config_refuses_no_name_a_fourth_argument_and_invented_options() {
        for line in [
            "packages config",
            "packages config --new",
            "packages config greeter greeting Hello there",
            "packages config greeter --force",
            "packages config --force greeter",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }

    #[test]
    fn packages_enable_and_disable_each_take_one_name() {
        assert_eq!(
            parse("packages enable greeter").unwrap(),
            Command::PackagesEnable {
                name: "greeter".to_string()
            }
        );
        for (line, yes) in [
            ("packages disable greeter", false),
            ("packages disable greeter --yes", true),
            ("packages disable --yes greeter", true),
        ] {
            assert_eq!(
                parse(line).unwrap(),
                Command::PackagesDisable {
                    name: "greeter".to_string(),
                    yes,
                },
                "{line}"
            );
        }
        // Enabling destroys nothing, so it has no confirmation for --yes to answer.
        for line in [
            "packages enable",
            "packages enable greeter extra",
            "packages enable --yes",
            "packages disable",
            "packages disable greeter extra",
            "packages disable --all",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }

    #[test]
    fn packages_remove_takes_one_name_and_the_confirmation_flag_in_either_order() {
        assert_eq!(
            parse("packages remove greeter").unwrap(),
            Command::PackagesRemove {
                name: "greeter".to_string(),
                yes: false
            }
        );
        for line in [
            "packages remove greeter --yes",
            "packages remove --yes greeter",
        ] {
            assert_eq!(
                parse(line).unwrap(),
                Command::PackagesRemove {
                    name: "greeter".to_string(),
                    yes: true
                },
                "{line}"
            );
        }
        for line in [
            "packages remove",
            "packages remove --yes",
            "packages remove one two",
            "packages remove greeter --force",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }

    #[test]
    fn unknown_packages_commands_point_to_the_catalogue_help() {
        for line in ["packages", "packages invented", "packages --bogus"] {
            let error = parse(line).unwrap_err();
            assert_eq!(error.exit_code(), crate::error::EXIT_USAGE);
            assert!(
                error.to_string().contains("lyracore packages --help"),
                "{error}"
            );
        }
    }

    #[test]
    fn the_help_text_documents_packages() {
        for verb in [
            "add", "build", "check", "disable", "enable", "list", "new", "remove", "update",
            "apply", "config",
        ] {
            assert!(
                USAGE_ALL.contains(&format!("lyracore packages {verb}")),
                "{USAGE_ALL}"
            );
        }
    }

    // ---- service ----

    #[test]
    fn service_reconcile_takes_no_arguments() {
        assert!(parse("service reconcile")
            .unwrap_err()
            .to_string()
            .contains("lyracore-ops service reconcile"));
        for line in [
            "service reconcile --force",
            "service reconcile spacetimedb-standalone.service",
        ] {
            let error = parse(line).unwrap_err();
            assert_eq!(error.exit_code(), crate::error::EXIT_USAGE, "{line}");
        }
    }

    #[test]
    fn service_without_a_recognised_verb_names_reconcile_as_the_one_that_exists() {
        for line in [
            "service",
            "service install",
            "service restart",
            "service --bogus",
        ] {
            let error = parse(line).unwrap_err();
            assert_eq!(error.exit_code(), crate::error::EXIT_USAGE, "{line}");
            assert!(error.to_string().contains("reconcile"), "{line}: {error}");
        }
    }

    #[test]
    fn developer_help_points_to_the_separate_host_tool() {
        assert!(USAGE_ALL.contains("lyracore-ops"));
        assert!(!USAGE_ALL.contains("lyracore service reconcile"));
    }

    // ---- update ----

    #[test]
    fn update_defaults_to_stable_and_accepts_its_options() {
        assert_eq!(
            parse("update").unwrap(),
            Command::Update {
                reset_mirror: false,
                prerelease: false,
                check: false,
                yes: false,
                version: None,
            }
        );
        assert_eq!(
            parse("update --prerelease --reset-mirror").unwrap(),
            Command::Update {
                reset_mirror: true,
                prerelease: true,
                check: false,
                yes: false,
                version: None,
            }
        );
        assert_eq!(
            parse("update --check").unwrap(),
            Command::Update {
                reset_mirror: false,
                prerelease: false,
                check: true,
                yes: false,
                version: None,
            }
        );
        assert_eq!(
            parse("update --yes --version v0.1.2 --check").unwrap(),
            Command::Update {
                reset_mirror: false,
                prerelease: false,
                check: true,
                yes: true,
                version: Some("0.1.2".into()),
            }
        );
        assert!(parse("update --version").is_err());
        assert!(parse("update --version 0.1.1 --version 0.1.2").is_err());
        assert!(parse("update --check --check").is_err());
        assert!(parse("update --yes --yes").is_err());
        assert!(parse("update origin").is_err());
    }

    #[test]
    fn the_help_text_documents_update() {
        assert!(USAGE_ALL.contains("lyracore update"), "{USAGE_ALL}");
    }

    #[test]
    fn update_help_explains_mirror_reset_and_restart() {
        let help = help::topic("update").unwrap();
        assert!(help.contains("--reset-mirror"));
        assert!(help.contains("recovery branch"));
        assert!(help.contains("does not restart"));
    }

    // ---- help ----

    #[test]
    fn help_all_parses_and_bare_help_still_shows_the_short_form() {
        assert_eq!(parse("help").unwrap(), Command::Help);
        assert_eq!(parse("-h").unwrap(), Command::Help);
        assert_eq!(parse("--help").unwrap(), Command::Help);
        assert_eq!(parse("help --all").unwrap(), Command::HelpAll);
    }

    #[test]
    fn help_rejects_anything_else() {
        for line in ["help --bogus", "help --all extra", "help me"] {
            let error = parse(line).unwrap_err();
            assert_eq!(error.exit_code(), crate::error::EXIT_USAGE, "{line}");
        }
    }

    #[test]
    fn the_short_help_covers_only_the_first_five_minutes() {
        for command in [
            "doctor",
            "dev up",
            "account create",
            "dev status",
            "dev down",
            "lyracore import",
        ] {
            assert!(USAGE.contains(command), "{USAGE}");
        }
        assert!(USAGE.contains("lyracore help --all"), "{USAGE}");
        // account create is required to log in at all — it's step 2 of the documented
        // quickstart, not a contributor-only command — so it belongs in the short form even
        // though `--password-stdin` (its scripted-run variant) does not.
        assert!(!USAGE.contains("--password-stdin"), "{USAGE}");
        // The contributor-facing surface must not leak into the short form.
        for absent in [
            "preflight",
            "lyracore publish",
            "lyracore config",
            "character gm",
            "lyracore service",
            "lyracore update",
            "dev logs",
            "dev smoke",
            "--single",
        ] {
            assert!(!USAGE.contains(absent), "{USAGE}");
        }
        assert!(USAGE.lines().count() <= 15, "{USAGE}");
    }

    #[test]
    fn the_full_help_still_covers_everything() {
        for command in [
            "lyracore doctor",
            "lyracore preflight",
            "lyracore publish",
            "lyracore dev up",
            "lyracore dev status",
            "lyracore dev logs",
            "lyracore dev smoke",
            "lyracore dev down",
            "lyracore account create",
            "lyracore import",
            "lyracore config",
            "lyracore client sync",
            "lyracore packages add",
            "lyracore packages build",
            "lyracore packages check",
            "lyracore packages disable",
            "lyracore packages enable",
            "lyracore packages list",
            "lyracore packages new",
            "lyracore packages remove",
            "lyracore character gm",
            "lyracore update",
            "--password-stdin",
        ] {
            assert!(USAGE_ALL.contains(command), "{USAGE_ALL}");
        }
    }

    #[test]
    fn the_full_help_no_longer_carries_the_insider_asides() {
        // These phrases assumed the reader is working ON this project (danger-zone doc,
        // PR etiquette, shard-seam jargon) rather than someone running a server with it.
        for gone in ["say why in the PR", "no seam, no realm-core"] {
            assert!(!USAGE_ALL.contains(gone), "{USAGE_ALL}");
        }
    }
}
