//! A single command catalogue for full and focused help.
use crate::{Error, Result};

pub const USAGE: &str = "\
lyracore: run a local LyraCore vanilla WoW Realm

USAGE:
  lyracore version         show the CLI version and commit (--version)
  lyracore doctor          check the prerequisites for `dev up`
  lyracore dev up          publish and start the local Realm for setup
  lyracore account create USER   create an Account with your chosen password
  lyracore import          import world content from public game data and
                           your own 1.12.1 client before play
  lyracore dev check       check imported content on every playable Shard
  lyracore dev watch       rebuild and reload Module source in a local Native Host
  lyracore dev status      report the running processes and published Shards
  lyracore dev down        stop the local Realm

Run `lyracore help --all` to see every command.";

pub const RELEASE_USAGE: &str = "\
lyracore: run a LyraCore vanilla WoW Realm from this Release

USAGE:
  lyracore version         show the Release version and Core commit (--version)
  lyracore init FOLDER     make a project folder, then run the rest inside it
  lyracore start           start the Realm
  lyracore account create USER
                           provision an Account with your chosen password
  lyracore import          import world content from public game data and
                           your own 1.12.1 client before play
  lyracore editor          run the World Editor if included in this Release
  lyracore packages add NAME
                           install a script or data Package
  lyracore status          report the Realm's processes and Shard
  lyracore stop            stop the Realm
  lyracore triage          print facts for a coding agent or a bug report
  lyracore update          move the Realm to the newest release of its line

Run `lyracore help --all` to see every command.";

struct Entry {
    path: &'static str,
    usage: &'static str,
    summary: &'static str,
}
macro_rules! commands {
    ($( $path:literal, $usage:literal, $summary:literal; )*) => {
        const ENTRIES: &[Entry] = &[$(Entry { path: $path, usage: $usage, summary: $summary },)*];
        pub const COMMAND_REFERENCE: &str = concat!("lyracore help [--all | COMMAND ...]\n", $("lyracore ", $usage, "\n",)*);
        pub const USAGE_ALL: &str = concat!(
            "lyracore: local Realm development\n\nUSAGE:\n",
            $("  lyracore ", $usage, "\n    ", $summary, "\n\n",)*
            "Use `lyracore COMMAND --help` for focused help.\nHost administration: lyracore-ops service reconcile.\nFull reference: https://github.com/LyraCoreProject/lyracore-cli/blob/main/docs/commands.md"
        );
    }
}
commands! {
    "version", "version", "Show the Release version and Core commit, or the CLI version and its pinned commit in a Source Checkout. In a project folder, that is the Release that the folder names. Also accepts --version.";
    "triage", "triage", "Print facts about this install, the Realm and its newest logs for a coding agent or a bug report, without home folders and network addresses. Changes nothing and sends nothing. Works when the Realm does not start.";
    "doctor", "doctor", "Check prerequisites for dev up.";
    "build", "build --version VERSION [--out DIR] [--editor DIR] [--tuned]", "Make a Release for this machine from a Source Checkout: the Native Host, the Module with debug_reducers and the enabled Packages' Rust, the importer, Bun and a private SpacetimeDB CLI. Use a version such as 0.2.0+myname so a later Release can update your Realm. Writes a .tar.gz under target/lyracore-release/ unless --out names another folder. --editor DIR includes a prebuilt Meld binary and its licences. --tuned measures which rules run often and builds faster ones from that, which adds 4 to 8 minutes on a GitHub runner.";
    "init", "init FOLDER [--http-port PORT]", "Make a project folder for this Release. HTTP listens on loopback only (default port 3000). Run the Release commands inside it.";
    "start", "start [--lan IP | --vpn IP] [--foreground]", "Start a Release's Realm from its project folder, with the Release's prebuilt Native Host and Module. --lan serves game clients on a private address, --vpn on a VPN address in 100.64.0.0/10. --foreground stays until the Native Host ends, for a service.";
    "stop", "stop [--forget]", "Stop the Realm that start started. --forget drops the process records without signalling them.";
    "status", "status", "Report the Realm's Native Host, listeners and Shard.";
    "logs", "logs [--all]", "Show the last 100 lines (up to 64 KiB) of the Native Host log. --all streams the complete file.";
    "preflight", "preflight", "Validate the deploy build, schema, filters and artifact identities offline.";
    "publish", "publish [DATABASE ...] [--skip-preflight] [--server URL]", "Publish the rules to the Native Host, with the kept Operator token. --server names another Host on this machine by its loopback HTTP URL. --skip-preflight skips the offline checks. Data-wiping flags are refused.";
    "dev up", "dev up [--lan IP | --vpn IP]", "Start the local Realm. --lan serves game clients on a private address, --vpn on a VPN address in 100.64.0.0/10.";
    "dev watch", "dev watch [--whole]", "Start or reuse a local Native Host with Development reload and watch Module source. Patches changed function bodies on Linux x86-64 and on macOS with Apple Silicon. Other edits and --whole build the entire native Module. Requires reload protocol 1. The Host refuses changes it cannot apply under open World Sessions. Ctrl+C leaves the Host running; dev down stops it.";
    "dev status", "dev status", "Report local processes, listeners and published Shards.";
    "dev logs", "dev logs [--all]", "Show the last 100 lines (up to 64 KiB) of the Native Host log. --all streams the complete file.";
    "dev check", "dev check", "Alias for import check on the local Realm.";
    "dev smoke", "dev smoke ACCOUNT CHARACTER [--password-stdin]", "Check content, then exercise login/world entry through the pinned Headless Client. Passwords use a hidden prompt or one stdin line.";
    "dev down", "dev down [--forget]", "Stop only processes this CLI owns. --forget drops their records without signalling them.";
    "account create", "account create USER [--password-stdin]", "Create an Account using a hidden password prompt or one stdin line; never a password argument. Refuses a name that exists.";
    "account password", "account password USER [--password-stdin]", "Set a new password for an Account that exists, read the same way.";
    "character gm", "character gm NAME true|false", "Grant or revoke GM commands on the world shard holding the Character.";
    "sql", "sql QUERY", "Run SQL on the local Realm's database as its publisher. Reads private tables and changes rows in the live database.";
    "editor", "editor", "Run the Meld World Editor against the local Native Host. An Official Release ships Meld. A Custom Release can include it with build --editor. A Source Checkout builds the pinned Meld commit on first use with git, make, Go and Bun. Linux source builds also need a C compiler, pkg-config, GTK 3 and WebKitGTK 4.1 development files.";
    "import", "import [--accept] [--client-data PATH] [--world-profile NAME] [--latest] [--no-vmap-approval] [--profile-shard PROFILE=SHARD ...]", "Import full-world on one Shard. Use --world-profile alliance-single for a quick look. Uses the vmangos snapshot that this version was tested with. --latest takes the newest one, which is not tested. --no-vmap-approval leaves collision off on a new Release Realm.";
    "import world", "import world [--accept] [--client-data PATH] [--world-profile NAME] [--latest] [--no-vmap-approval] [--profile-shard PROFILE=SHARD ...]", "One Shard defaults to full-world, including Eastern Kingdoms and Kalimdor. --world-profile alliance-single selects the Alliance early game. Uses the vmangos snapshot that this version was tested with. --latest takes the newest one, which is not tested. --no-vmap-approval leaves collision off on a new Release Realm. --accept answers consent. Explicit profiles require a complete assignment.";
    "import check", "import check [--profile-shard PROFILE=SHARD ...]", "Check content readiness at the import destinations without changing their content.";
    "import vmaps", "import vmaps [--client-data PATH] [--profile-shard PROFILE=SHARD ...]", "Refresh collision geometry on each populated World Shard. Reads your client archives; clears content readiness until a full world import completes.";
    "config", "config", "Show the persisted client-data path.";
    "config set client-data", "config set client-data PATH", "Validate and remember your client Data directory for import and client sync.";
    "client sync", "client sync", "Pack and install patch-3.MPQ and enabled addons into the configured client. Reports leftover addons; does not delete them.";
    "client pack", "client pack --out DIR [--zip]", "Build a distributable artifact of package-authored content. --zip also writes DIR.zip; never installs into the configured client.";
    "packages add", "packages add FOLDER|GIT-URL|NAME [--yes]", "Review and install source; --yes confirms installation. Server content runs preflight; client-only content is validated when packed. Does not activate it.";
    "packages update", "packages update [NAME] [--yes]", "Update Git/official sources with drift protection and rollback. Disabled and client-only changes skip module preflight. Does not activate them.";
    "packages enable", "packages enable NAME", "Return disabled source to the build. Run packages apply to activate server content, client sync for client content.";
    "packages disable", "packages disable NAME [--yes]", "Exclude the source of a Package from the build. If the Package has Rust and the Realm has data, the Realm must run: Package Teardown deletes the rows of the Package after a question. --yes confirms it.";
    "packages remove", "packages remove NAME [--yes]", "Delete a disabled Package after drift checks and confirmation. Disable it first; --yes confirms deletion.";
    "packages apply", "packages apply [DATABASE ...] [--check] [--yes] [--force-all] [--client-data PATH]", "Prepare sources, publish Rust Packages and apply artifacts. --check may build local files but performs no Realm writes. --force-all reapplies matching artifacts; --yes confirms Realm writes.";
    "packages watch", "packages watch [DATABASE ...] [--yes] [--client-data PATH]", "Apply the spells and scripts of enabled Packages to the running Realm now and after each save. Players stay online. Does not build or publish Rust. Ctrl+C ends it; the Realm goes on.";
    "packages config", "packages config NAME [KEY [VALUE]] [--new] [--database NAME ...]", "Read or write Package settings on the local Realm or on named Shards. --new permits a key the Package did not seed.";
    "packages build", "packages build", "Build enabled Package sources. Datascripts require schema typings and typechecking; runtime scripts need only their builder. Empty/source-free inventories need no Bun.";
    "packages check", "packages check", "Check existing artifacts against their Build Identity without rebuilding artifacts. Distinct from packages apply --check, which prepares an activation plan.";
    "packages list", "packages list", "List enabled and disabled Packages, origins and source drift.";
    "packages new", "packages new NAME [--from RUNG]", "Scaffold a compatible Reference Package. Defaults to example-script; --from selects a different reference.";
    "production status", "production status --server URI --gateway-log PATH --realm-core DB DATABASE ...", "Read-only verification of the complete explicit topology and latest gateway startup. Include realm-core in DATABASE ...; gateway-log is a local file.";
    "update", "update [--check] [--version VERSION] [--prerelease] [--yes] [--reset-mirror]", "In a project folder: update within the Realm's line first and keep Accounts, Characters and world. A failed update within the line puts the data back. When the Realm is up to date, offer the next line, where the Realm keeps its database. --version selects a Release. --yes confirms the download of the next line. --prerelease includes prereleases. --check prints what would happen and changes nothing. In a Source Checkout: check out the latest published Core Release. --prerelease includes prereleases when a full Release exists. --reset-mirror saves the old revision on a recovery branch before switching. This does not restart the Realm.";
}

pub fn topic(topic: &str) -> Result<String> {
    let selected: Vec<_> = ENTRIES
        .iter()
        .filter(|entry| entry.path == topic || entry.path.starts_with(&format!("{topic} ")))
        .collect();
    if selected.is_empty() {
        return Err(Error::Usage(format!(
            "unknown help topic '{topic}'; use `lyracore help --all`"
        )));
    }
    let mut text = String::from("USAGE:\n");
    for entry in selected {
        text.push_str(&format!(
            "  lyracore {}\n    {}\n\n",
            entry.usage, entry.summary
        ));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::Command;
    #[test]
    fn every_registered_command_has_focused_help_without_execution() {
        for entry in ENTRIES {
            let mut args: Vec<_> = entry.path.split_whitespace().map(str::to_string).collect();
            args.push("--help".into());
            assert_eq!(
                Command::parse(&args).unwrap(),
                Command::HelpTopic(entry.path.into())
            );
            assert!(topic(entry.path).unwrap().contains(entry.usage));
        }
    }
    #[test]
    fn command_reference_matches_the_help_catalogue() {
        let reference = include_str!("../../docs/commands.md");
        let block = reference
            .split("<!-- command-reference:start -->\n```text\n")
            .nth(1)
            .unwrap()
            .split("```\n<!-- command-reference:end -->")
            .next()
            .unwrap();
        assert_eq!(
            block, COMMAND_REFERENCE,
            "update the command list from the help catalogue"
        );
    }
    #[test]
    fn group_help_does_not_include_other_groups() {
        let help = topic("packages").unwrap();
        assert!(help.contains("packages apply"));
        assert!(!help.contains("lyracore dev up"));
        assert!(topic("packages invented").is_err());
    }
}
