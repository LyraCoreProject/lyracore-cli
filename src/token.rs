//! See docs/commands.md for retained native and legacy Operator credentials.

use crate::http::{self, HttpClient};
use crate::proc::{CommandSpec, ProcessRunner};
use crate::{Error, Result};
use std::path::Path;

/// The variable the gateway reads it from (`gateway/src/config.rs`).
pub const TOKEN_VAR: &str = "LYRACORE_COORDINATOR_TOKEN";

/// Shortest thing we will believe is a token. Real ones are JWTs, i.e. hundreds of characters;
/// this only has to reject a stray word from a reworded banner or a truncated file.
const MIN_TOKEN_LEN: usize = 16;

/// The node endpoint that mints a server-issued identity.
const IDENTITY_PATH: &str = "/v1/identity";

/// Selects the global CLI login or authenticated HTTP for privileged calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Read from the retained credential file for this runtime.
    Persisted,
    /// The `spacetime` CLI's own login.
    SpacetimeLogin,
    /// Minted from the local node during this run.
    ServerIssued,
}

/// An Operator credential with redacted `Debug` output.
#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    token: String,
    pub source: Source,
}

impl Credential {
    pub fn token(&self) -> &str {
        &self.token
    }

    /// True when privileged calls must use this credential instead of the global CLI login.
    pub fn is_server_issued(&self) -> bool {
        matches!(self.source, Source::Persisted | Source::ServerIssued)
    }
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("source", &self.source)
            .field("token", &"<redacted>")
            .finish()
    }
}

pub fn token_command() -> CommandSpec {
    CommandSpec::new("spacetime")
        .arg("login")
        .arg("show")
        .arg("--token")
}

/// Prefers `store`, then the global CLI login, then mints from `node_uri`.
pub fn resolve_or_mint(
    runner: &dyn ProcessRunner,
    http: &dyn HttpClient,
    store: &Path,
    node_uri: &str,
) -> Result<Credential> {
    if let Some(credential) = existing(runner, store) {
        return Ok(credential);
    }
    // Nothing local and no login: mint an identity from the node this `dev up` just started.
    // Announced, because a contributor should be able to see WHY a credential file appeared.
    println!(
        "· no SpacetimeDB login found — minting a local identity from {node_uri} (no \
         spacetimedb.com account needed)..."
    );
    let token = mint(http, node_uri)?;
    persist(store, &token)?;
    Ok(Credential {
        token,
        source: Source::ServerIssued,
    })
}

/// A Release's ladder: the retained credential, else a minted one. It never adopts the user's own
/// `spacetime login`, which belongs to another server.
pub fn retained_or_mint(http: &dyn HttpClient, store: &Path, node_uri: &str) -> Result<Credential> {
    if let Some(token) = read_store(store) {
        return Ok(Credential {
            token,
            source: Source::Persisted,
        });
    }
    let token = mint(http, node_uri)?;
    persist(store, &token)?;
    Ok(Credential {
        token,
        source: Source::ServerIssued,
    })
}

/// The operator credential a command uses on this project's Realm. A Release has only its
/// retained one, because the user's own `spacetime login` belongs to another server.
pub fn operator(
    project: &crate::project::ProjectLayout,
    runner: &dyn ProcessRunner,
) -> Result<Credential> {
    if project.release().is_none() {
        return resolve_existing(runner, &project.token_file());
    }
    read_store(&project.token_file())
        .map(|token| Credential {
            token,
            source: Source::Persisted,
        })
        .ok_or_else(|| {
            Error::PrerequisiteMissing(format!(
                "no usable Operator credential at {}. For an existing Realm, restore its original \
                 credential before starting. Use `lyracore start` to create a credential for a new Realm.",
                project.token_file().display()
            ))
        })
}

/// `account create`: the same ladder WITHOUT the mint.
///
/// Minting here would be actively wrong: a fresh identity has not claimed the operator, so
/// `provision_account` would refuse it — after the password had already been read. The refusal
/// names the command that does mint and claim.
pub fn resolve_existing(runner: &dyn ProcessRunner, store: &Path) -> Result<Credential> {
    existing(runner, store).ok_or_else(|| {
        Error::PrerequisiteMissing(format!(
            "no coordinator credential — {} does not exist and `spacetime login show --token` \
             printed no token. Run `lyracore dev up` first (`lyracore start` in a project folder): it mints a server-issued identity from \
             the local node and claims it as the operator (no spacetimedb.com account needed).",
            store.display()
        ))
    })
}

/// Steps 1 and 2 of the ladder: a credential that already exists somewhere.
fn existing(runner: &dyn ProcessRunner, store: &Path) -> Option<Credential> {
    if let Some(token) = read_store(store) {
        return Some(Credential {
            token,
            source: Source::Persisted,
        });
    }
    // A `spacetime` CLI that is missing, broken, or logged out is not an error here — it is just
    // an absent credential, and the caller decides whether that is fatal.
    let output = runner.run_and_wait(&token_command()).ok()?;
    parse(&output).map(|token| Credential {
        token,
        source: Source::SpacetimeLogin,
    })
}

/// Ask the local node for a server-issued identity: `POST /v1/identity` -> `{identity, token}`.
pub fn mint(http: &dyn HttpClient, node_uri: &str) -> Result<String> {
    let url = format!("{node_uri}{IDENTITY_PATH}");
    let body = http.post_json(&url, None, "").map_err(|e| {
        Error::PrerequisiteMissing(format!(
            "could not mint a local identity from the SpacetimeDB node ({e}). The node must be \
             running before a coordinator credential can be issued — check `lyracore status` \
             (`lyracore dev status` in a Source Checkout) and its logs."
        ))
    })?;

    // The body carries the token, so nothing here may quote it — not even on the failure path.
    http::json_field(&body, "token")
        .filter(|token| token.len() >= MIN_TOKEN_LEN)
        .ok_or_else(|| {
            Error::PrerequisiteMissing(format!(
                "{url} did not return an identity token. That endpoint is how a local SpacetimeDB \
                 node issues one; a different service answering on that port would explain it."
            ))
        })
}

/// Read a persisted token, treating an unreadable or implausible file as absent.
fn read_store(path: &Path) -> Option<String> {
    let token = std::fs::read_to_string(path).ok()?.trim().to_string();
    (token.len() >= MIN_TOKEN_LEN).then_some(token)
}

pub(crate) fn retain_native_owner(
    project: &crate::project::ProjectLayout,
    credential: Credential,
) -> Result<Credential> {
    persist(&project.token_file(), credential.token())?;
    let value = serde_json::to_string(credential.token())?;
    persist(
        &project.native_cli_config(),
        &format!("spacetimedb_token = {value}"),
    )?;
    Ok(Credential {
        source: Source::Persisted,
        ..credential
    })
}

fn publisher_holds_token(project: &crate::project::ProjectLayout) -> bool {
    std::fs::read_to_string(project.native_cli_config())
        .is_ok_and(|text| text.contains("spacetimedb_token"))
}

/// The token in that configuration, which is TOML, if a shell command can read it too. Every token of a
/// Host is that plain. An empty value or a string with an escape is not, and a key that comes twice is
/// no TOML.
fn token_in(config: &str) -> Option<&str> {
    // A line of a longer string can look like the key.
    if config.contains("\"\"\"") || config.contains("'''") {
        return None;
    }
    let mut keys = config
        .lines()
        .map(str::trim_start)
        .take_while(|line| !line.starts_with('['))
        .filter(|line| !line.starts_with('#') && line.contains("spacetimedb_token"));
    let (Some(line), None) = (keys.next(), keys.next()) else {
        return None;
    };
    let value = line.strip_prefix("spacetimedb_token")?.trim_start();
    let value = value.strip_prefix('=')?.trim_start();
    let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let (token, _) = value[1..].split_once(quote)?;
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    (token.len() >= MIN_TOKEN_LEN && token.chars().all(plain)).then_some(token)
}

/// Refuses what would start a Realm that has a database, but no token file. The Host would make a new
/// Operator, who does not own the Realm. The other copies of the token only decide what this advises.
pub(crate) fn require_kept(project: &crate::project::ProjectLayout) -> Result<()> {
    use crate::cmd::packages::shell_quote;
    let file = project.token_file();
    if read_store(&file).is_some() || !project.has_database()? {
        return Ok(());
    }
    let (token, config) = (shell_quote(&file), project.native_cli_config());
    let mut copies = Vec::new();
    if let Some(token) = token_in(&std::fs::read_to_string(&config).unwrap_or_default()) {
        copies.push((config.clone(), token.to_owned()));
    }
    for copy in ["backups/update", "backups/previous"] {
        let copy = project.state_dir.join(copy).join("native-owner-token");
        if let Some(token) = read_store(&copy) {
            copies.push((copy, token));
        }
    }
    let advice = if copies.iter().any(|(_, token)| *token != copies[0].1) {
        let names = copies.iter().map(|(copy, _)| copy.display().to_string());
        format!(
            "find the token of this Realm. These copies hold different ones:\n      {}\nA start or an update \
             replaces them, so first copy all of them to another folder. Then put the token of one into {}. \
             If the start fails at its publish, that token was the wrong one.",
            names.collect::<Vec<_>>().join("\n      "),
            file.display()
        )
    } else if copies.first().is_some_and(|(copy, _)| *copy == config) {
        // It writes nothing unless it finds exactly one token.
        format!(
            "write the file again:\n      (umask 077; set -- $(sed -n \"/^[[:space:]]*\\[/q; \
             s/^[[:space:]]*spacetimedb_token[[:space:]]*=[[:space:]]*[\\\"']\\([[:alnum:]_.-]*\\)[\\\"'].*/\\1/p\" {}); \
             [ $# = 1 ] && echo \"$1\" > {token})",
            shell_quote(&config)
        )
    } else if let Some((backup, _)) = copies.first() {
        format!(
            "take the file from the backup again:\n      cp -p {} {token}",
            shell_quote(backup)
        )
    } else {
        format!(
            "restore the file from a copy of your own. If {} exists, it can hold the token too.",
            config.display()
        )
    };
    Err(Error::Usage(format!(
        "{} holds no Operator token, and this Realm has a database. A start now would make a new Operator, \
         who does not own the Realm. Before you start it, {advice}",
        file.display(),
    )))
}

/// Refuses when the configuration that `spacetime` gets holds no token. `spacetime` would then write a
/// file without one and report only that something is forbidden.
pub(crate) fn require_publisher(project: &crate::project::ProjectLayout) -> Result<()> {
    if publisher_holds_token(project) {
        return Ok(());
    }
    let config = project.native_cli_config();
    // A start without the token makes a new Operator, who does not own an existing Realm.
    let remedy = if read_store(&project.token_file()).is_some() {
        format!(
            "Run `{}`, then `{}`, to write it again",
            project.stop_command(),
            project.start_command()
        )
    } else {
        format!(
            "For an existing Realm, restore {} from a copy. For a new Realm, run `{}` first",
            project.token_file().display(),
            project.start_command()
        )
    };
    Err(Error::Usage(format!(
        "{} holds no Operator token, and this command requires that private publisher \
         configuration. {remedy}.",
        config.display()
    )))
}

pub(crate) fn native_owner(project: &crate::project::ProjectLayout) -> Result<Credential> {
    let token = read_store(&project.token_file()).ok_or_else(|| {
        Error::Usage(format!(
            "no usable Native Host owner token at {}. Restore the original token for an existing \
             Realm. For a new Realm, run `{}` first.",
            project.token_file().display(),
            project.start_command(),
        ))
    })?;
    let expected = format!("spacetimedb_token = {}", serde_json::to_string(&token)?);
    let config = std::fs::read_to_string(project.native_cli_config()).map_err(|_| {
        Error::Usage("cannot read native publisher configuration; restore the matching private configuration and retained token".into())
    })?;
    if config.trim() != expected {
        return Err(Error::Usage("native publisher files disagree; restore the matching private configuration and retained token".into()));
    }
    Ok(Credential {
        token,
        source: Source::Persisted,
    })
}

// Create private credential files at mode 0600, including before their first write.
fn persist(path: &Path, token: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    use std::io::Write;
    file.write_all(token.as_bytes())?;
    file.write_all(b"\n")?;
    Ok(())
}

/// Pull the token out of the CLI's human-readable banner:
///
/// ```text
/// You are logged in as <identity>
/// Your auth token (don't share this!) is <token>
/// ```
///
/// The token is the last field of the line that mentions the auth token, which survives a
/// reworded sentence around it. Anything that does not look like a token at all reads as absent,
/// so "not logged in" falls through to the mint instead of becoming a bogus credential.
pub fn parse(output: &str) -> Option<String> {
    let token = output
        .lines()
        .find(|line| line.contains("auth token"))?
        .split_whitespace()
        .last()?;
    (token.len() >= MIN_TOKEN_LEN).then(|| token.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::fake::{FakeHttp, MINTED_TOKEN};
    use crate::proc::fake::{FakeStack, FAKE_TOKEN};
    use tempfile::TempDir;

    /// Verbatim from `spacetime login show --token` on 2.7.1.
    const REAL_BANNER: &str = "You are logged in as some-identity\n\
                               Your auth token (don't share this!) is eyJhbGciOiJFUzI1NiJ9.PAYLOAD.SIG\n";

    const NODE: &str = "http://127.0.0.1:3000";

    fn store(tmp: &TempDir) -> std::path::PathBuf {
        tmp.path().join(".lyracore/coordinator-token")
    }

    /// A machine with no SpacetimeDB login at all — the fresh-host case #297 is about.
    fn logged_out() -> FakeStack {
        FakeStack::new().fail_on("login show", "You are not logged in")
    }

    #[test]
    fn the_command_for_a_lost_token_file_writes_the_token_or_nothing() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        let project = crate::project::ProjectLayout::from_root(tmp.path()).unwrap();
        std::fs::create_dir_all(&project.state_dir).unwrap();
        // Without a database, the first start makes the token.
        std::fs::write(project.native_cli_config(), "spacetimedb_token = \"\"").unwrap();
        require_kept(&project).unwrap();
        std::fs::create_dir_all(project.state_dir.join("native-data/replicas/1")).unwrap();
        let refusal = || require_kept(&project).unwrap_err().to_string();
        let run = |message: &str| {
            let (_, command) = message.rsplit_once("again:\n").unwrap();
            let mut shell = std::process::Command::new("sh");
            shell.args(["-c", command]).status().unwrap().success()
        };

        for config in [
            format!("spacetimedb_token = \"{FAKE_TOKEN}\"\n"),
            format!("spacetimedb_token=\"{FAKE_TOKEN}\""),
            format!("# mine\n\tspacetimedb_token\t= '{FAKE_TOKEN}' # \"kept\"\n"),
            format!("spacetimedb_token = '{FAKE_TOKEN}'\n [mine]\nspacetimedb_token = 'another'\n"),
        ] {
            std::fs::write(project.native_cli_config(), &config).unwrap();
            assert!(run(&refusal()), "{config}");
            let written = std::fs::read_to_string(project.token_file()).unwrap();
            assert_eq!(written, format!("{FAKE_TOKEN}\n"), "{config}");
            std::fs::remove_file(project.token_file()).unwrap();
        }

        let message = refusal();
        for config in [
            "spacetimedb_token = \"\"",
            "spacetimedb_token = \"\"\"\na-token-on-its-own-line\"\"\"",
            "spacetimedb_token = 'the-first-of-two-tokens'\nspacetimedb_token = 'the-second-of-two'",
        ] {
            std::fs::write(project.native_cli_config(), config).unwrap();
            assert!(!refusal().contains("again"), "{config}");
            // The file changed after the message.
            assert!(!run(&message), "{config}");
            assert!(!project.token_file().exists(), "{config}");
        }
        let config = "note = '''\nspacetimedb_token = \"a-token-in-a-longer-string\"\n'''";
        std::fs::write(project.native_cli_config(), config).unwrap();
        assert!(!refusal().contains("again"));
    }

    #[test]
    fn copies_with_different_tokens_are_named_and_none_is_recommended() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        let project = crate::project::ProjectLayout::from_root(tmp.path()).unwrap();
        let backups = project.state_dir.join("backups");
        for folder in [
            "native-data/replicas/1",
            "backups/update",
            "backups/previous",
        ] {
            std::fs::create_dir_all(project.state_dir.join(folder)).unwrap();
        }
        let config = project.native_cli_config();
        let [update, previous] =
            ["update", "previous"].map(|copy| backups.join(copy).join("native-owner-token"));
        let other = "the-token-of-another-realm";
        for (kept, first, second) in [
            (Some(other), FAKE_TOKEN, FAKE_TOKEN),
            (Some(FAKE_TOKEN), FAKE_TOKEN, other),
            (None, FAKE_TOKEN, other),
        ] {
            let kept = kept.map_or(String::new(), |kept| {
                format!("spacetimedb_token = '{kept}'")
            });
            std::fs::write(&config, &kept).unwrap();
            std::fs::write(&update, first).unwrap();
            std::fs::write(&previous, second).unwrap();

            let message = require_kept(&project).unwrap_err().to_string();

            assert!(!message.contains("again:"), "{message}");
            assert!(
                !message.contains(FAKE_TOKEN) && !message.contains(other),
                "{message}"
            );
            for (copy, has_token) in [
                (&config, !kept.is_empty()),
                (&update, true),
                (&previous, true),
            ] {
                let copy = copy.display().to_string();
                assert_eq!(message.contains(&copy), has_token, "{message}");
            }
        }
        // Copies that agree still give the command.
        std::fs::write(&previous, FAKE_TOKEN).unwrap();
        let message = require_kept(&project).unwrap_err().to_string();
        assert!(message.contains("again:"), "{message}");
    }

    #[test]
    fn the_token_is_read_out_of_the_real_banner() {
        assert_eq!(
            parse(REAL_BANNER).as_deref(),
            Some("eyJhbGciOiJFUzI1NiJ9.PAYLOAD.SIG")
        );
    }

    #[test]
    fn a_logged_out_cli_yields_no_token_rather_than_a_word_from_its_banner() {
        for banner in [
            "You are not logged in\n",
            "",
            // The line is there but the value is missing or junk — a short trailing word must not
            // be handed to the gateway as a credential.
            "Your auth token (don't share this!) is\n",
            "Your auth token (don't share this!) is none\n",
        ] {
            assert_eq!(parse(banner), None, "{banner:?} must not yield a token");
        }
    }

    // ---- the resolution ladder ----

    #[test]
    fn an_existing_spacetime_login_is_preferred_over_minting_a_second_identity() {
        let tmp = TempDir::new().unwrap();
        let stack = FakeStack::new();
        let http = FakeHttp::new();

        let credential = resolve_or_mint(&stack.runner(), &http, &store(&tmp), NODE).unwrap();

        assert_eq!(credential.source, Source::SpacetimeLogin);
        assert_eq!(credential.token(), FAKE_TOKEN);
        assert!(
            http.requests().is_empty(),
            "a logged-in machine must not be given a second identity: {:?}",
            http.requests()
        );
        assert!(
            !store(&tmp).exists(),
            "the contributor's own login must not be copied into the checkout"
        );
    }

    #[test]
    fn a_logged_out_host_mints_a_server_issued_identity_from_the_local_node() {
        let tmp = TempDir::new().unwrap();
        let http = FakeHttp::new();

        let credential =
            resolve_or_mint(&logged_out().runner(), &http, &store(&tmp), NODE).unwrap();

        assert_eq!(credential.source, Source::ServerIssued);
        assert_eq!(credential.token(), MINTED_TOKEN);
        // Minted from the node, unauthenticated, and with nothing in the URL.
        let mints = http.mints();
        assert_eq!(mints.len(), 1, "{mints:?}");
        assert_eq!(mints[0].url, "http://127.0.0.1:3000/v1/identity");
        assert_eq!(mints[0].bearer, None);
    }

    #[test]
    fn a_second_run_reuses_the_same_identity_rather_than_minting_a_new_one() {
        // The lock-out this prevents: `claim_operator` is idempotent for the same identity and
        // refuses a different one, so a fresh identity per run would leave the second `dev up`
        // unable to claim — and unable to provision through an operator it does not own.
        let tmp = TempDir::new().unwrap();
        let http = FakeHttp::new();

        let first = resolve_or_mint(&logged_out().runner(), &http, &store(&tmp), NODE).unwrap();
        let second = resolve_or_mint(&logged_out().runner(), &http, &store(&tmp), NODE).unwrap();

        assert_eq!(first.token(), second.token());
        assert_eq!(second.source, Source::Persisted);
        assert_eq!(
            http.mints().len(),
            1,
            "the node was asked for a second identity"
        );
    }

    #[test]
    fn a_persisted_identity_outranks_a_later_spacetime_login() {
        // A contributor who logs in AFTER a `dev up` has already claimed the operator: the login
        // is a different identity, and using it would hit "operator only" on every provision.
        let tmp = TempDir::new().unwrap();
        let http = FakeHttp::new();
        resolve_or_mint(&logged_out().runner(), &http, &store(&tmp), NODE).unwrap();

        let credential =
            resolve_or_mint(&FakeStack::new().runner(), &http, &store(&tmp), NODE).unwrap();

        assert_eq!(credential.source, Source::Persisted);
        assert_eq!(credential.token(), MINTED_TOKEN);
    }

    #[test]
    fn the_ladder_is_persisted_then_login_then_mint() {
        // The order in one place, so a reordering has to break a test that says why.
        let tmp = TempDir::new().unwrap();
        let http = FakeHttp::new();

        // Nothing anywhere -> mint.
        assert_eq!(
            resolve_or_mint(&logged_out().runner(), &http, &store(&tmp), NODE)
                .unwrap()
                .source,
            Source::ServerIssued
        );
        // Persisted present -> persisted, whatever the login says.
        assert_eq!(
            resolve_or_mint(&FakeStack::new().runner(), &http, &store(&tmp), NODE)
                .unwrap()
                .source,
            Source::Persisted
        );
        // Persisted gone, login present -> login.
        std::fs::remove_file(store(&tmp)).unwrap();
        assert_eq!(
            resolve_or_mint(&FakeStack::new().runner(), &http, &store(&tmp), NODE)
                .unwrap()
                .source,
            Source::SpacetimeLogin
        );
    }

    // ---- the secret contract ----

    #[cfg(unix)]
    #[test]
    fn the_persisted_token_is_owner_read_write_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let http = FakeHttp::new();
        resolve_or_mint(&logged_out().runner(), &http, &store(&tmp), NODE).unwrap();

        let mode = std::fs::metadata(store(&tmp)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "credential file is {mode:o}, must be 600");
    }

    #[cfg(unix)]
    #[test]
    fn a_pre_existing_world_readable_file_is_tightened_when_rewritten() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let path = store(&tmp);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "short").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        // "short" is not a plausible token, so this run mints and rewrites the file.
        resolve_or_mint(&logged_out().runner(), &FakeHttp::new(), &path, NODE).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "credential file is {mode:o}, must be 600");
    }

    #[test]
    fn resolving_never_renders_the_credential_it_gets_back() {
        let stack = FakeStack::new();
        let tmp = TempDir::new().unwrap();
        let http = FakeHttp::new();
        let credential = resolve_or_mint(&stack.runner(), &http, &store(&tmp), NODE).unwrap();

        // One read-only query, and the token is not in it — the value arrives on the child's
        // stdout, so nothing loggable ever carried it.
        assert_eq!(
            stack.rendered(),
            vec!["spacetime login show --token".to_string()]
        );
        for rendered in stack.rendered() {
            assert!(
                !rendered.contains(credential.token()),
                "leaked into: {rendered}"
            );
        }
        // ...and the redacted Debug is what a stray `{:?}` would print.
        let debug = format!("{credential:?}");
        assert!(!debug.contains(credential.token()), "{debug}");
        assert!(debug.contains("redacted"), "{debug}");
    }

    #[test]
    fn a_minted_credential_is_not_rendered_either() {
        let tmp = TempDir::new().unwrap();
        let stack = logged_out();
        let http = FakeHttp::new();
        let credential = resolve_or_mint(&stack.runner(), &http, &store(&tmp), NODE).unwrap();

        for rendered in stack.rendered() {
            assert!(
                !rendered.contains(credential.token()),
                "leaked into: {rendered}"
            );
        }
        for request in http.requests() {
            assert!(!request.url.contains(credential.token()), "{}", request.url);
            assert!(
                !request.body.contains(credential.token()),
                "{}",
                request.body
            );
        }
        assert!(!format!("{credential:?}").contains(credential.token()));
    }

    // ---- failures ----

    #[test]
    fn a_node_that_cannot_mint_is_a_prerequisite_error_that_says_where_to_look() {
        let tmp = TempDir::new().unwrap();
        let http = FakeHttp::failing("service unavailable");
        let error = resolve_or_mint(&logged_out().runner(), &http, &store(&tmp), NODE).unwrap_err();

        assert_eq!(error.exit_code(), crate::error::EXIT_FAILURE);
        assert!(error.to_string().contains("SpacetimeDB node"), "{error}");
        assert!(error.to_string().contains("lyracore status"), "{error}");
        assert!(!store(&tmp).exists(), "a failed mint must persist nothing");
    }

    #[test]
    fn account_create_refuses_rather_than_minting_an_identity_that_is_not_the_operator() {
        let tmp = TempDir::new().unwrap();
        let error = resolve_existing(&logged_out().runner(), &store(&tmp)).unwrap_err();

        assert_eq!(error.exit_code(), crate::error::EXIT_FAILURE);
        assert!(
            error.to_string().contains("lyracore dev up"),
            "the refusal must name the command that mints and claims: {error}"
        );
        assert!(
            error.to_string().contains("coordinator-token"),
            "and the file it looked for: {error}"
        );
    }

    #[test]
    fn account_create_uses_whatever_dev_up_persisted() {
        let tmp = TempDir::new().unwrap();
        resolve_or_mint(&logged_out().runner(), &FakeHttp::new(), &store(&tmp), NODE).unwrap();

        let credential = resolve_existing(&logged_out().runner(), &store(&tmp)).unwrap();
        assert_eq!(credential.source, Source::Persisted);
        assert_eq!(credential.token(), MINTED_TOKEN);
    }

    #[test]
    fn a_truncated_credential_file_is_treated_as_absent() {
        // Half a token is worse than none: the gateway would start and die 15s later.
        let tmp = TempDir::new().unwrap();
        let path = store(&tmp);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "eyJ\n").unwrap();

        assert_eq!(read_store(&path), None);
        assert_eq!(
            resolve_or_mint(&FakeStack::new().runner(), &FakeHttp::new(), &path, NODE)
                .unwrap()
                .source,
            Source::SpacetimeLogin
        );
    }

    #[test]
    fn a_persisted_token_round_trips_without_its_trailing_newline() {
        let tmp = TempDir::new().unwrap();
        let path = store(&tmp);
        persist(&path, "eyJhbGciOiJFUzI1NiJ9.PAYLOAD.SIG").unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().ends_with('\n'));
        assert_eq!(
            read_store(&path).as_deref(),
            Some("eyJhbGciOiJFUzI1NiJ9.PAYLOAD.SIG")
        );
    }

    #[test]
    fn a_mint_response_without_a_token_is_refused() {
        struct Empty;
        impl HttpClient for Empty {
            fn publish_module(&self, _: &str, _: &str, _: &[u8]) -> Result<()> {
                panic!("publication is not part of this fixture")
            }
            fn post_json(&self, _url: &str, _bearer: Option<&str>, _body: &str) -> Result<String> {
                Ok(r#"{"identity":"c200"}"#.to_string())
            }
        }
        let error = mint(&Empty, NODE).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("did not return an identity token"),
            "{error}"
        );
    }
}
