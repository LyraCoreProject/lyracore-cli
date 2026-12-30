//! The Operator's token, which the Host writes at its first start. See docs/commands.md.

use crate::{Error, Result};
use std::path::Path;

/// Shortest thing we will believe is a token. Real ones are JWTs, i.e. hundreds of characters;
/// this only has to reject a truncated file.
const MIN_TOKEN_LEN: usize = 16;

/// An Operator credential with redacted `Debug` output.
#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    token: String,
}

impl Credential {
    pub fn token(&self) -> &str {
        &self.token
    }
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("token", &"<redacted>")
            .finish()
    }
}

/// The Operator of this project's Realm. The user's own `spacetime login` belongs to another server.
pub fn operator(project: &crate::project::ProjectLayout) -> Result<Credential> {
    read_store(&project.token_file())
        .map(|token| Credential { token })
        .ok_or_else(|| {
            Error::PrerequisiteMissing(format!(
                "no usable Operator credential at {}. For an existing Realm, restore its original \
                 credential before starting. Use `{}` to create a credential for a new Realm.",
                project.token_file().display(),
                project.start_command()
            ))
        })
}

/// Read a persisted token, treating an unreadable or implausible file as absent.
fn read_store(path: &Path) -> Option<String> {
    let token = std::fs::read_to_string(path).ok()?.trim().to_string();
    (token.len() >= MIN_TOKEN_LEN).then_some(token)
}

/// Keeps a token as a first start does.
#[cfg(test)]
pub(crate) fn keep_for_test(project: &crate::project::ProjectLayout) -> &'static str {
    let token = crate::proc::fake::FAKE_TOKEN;
    persist(&project.token_file(), token).unwrap();
    retain_native_owner(project).unwrap();
    token
}

/// Gives `spacetime` the Operator's token too.
pub(crate) fn retain_native_owner(project: &crate::project::ProjectLayout) -> Result<Credential> {
    let credential = operator(project)?;
    let value = serde_json::to_string(credential.token())?;
    persist(
        &project.native_cli_config(),
        &format!("spacetimedb_token = {value}"),
    )?;
    Ok(credential)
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
    let config = std::fs::read_to_string(project.native_cli_config()).map_err(|_| {
        Error::Usage("cannot read native publisher configuration; restore the matching private configuration and retained token".into())
    })?;
    if token_in(&config) != Some(&token) {
        return Err(Error::Usage("native publisher files disagree; restore the matching private configuration and retained token".into()));
    }
    Ok(Credential { token })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc::fake::FAKE_TOKEN;
    use tempfile::TempDir;

    fn project(tmp: &TempDir) -> crate::project::ProjectLayout {
        std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        crate::project::ProjectLayout::from_root(tmp.path()).unwrap()
    }

    #[test]
    fn the_command_for_a_lost_token_file_writes_the_token_or_nothing() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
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
        let project = project(&tmp);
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
    fn both_files_keep_the_same_token_for_their_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        // A file that others can read is tightened when it is written again.
        std::fs::create_dir_all(&project.state_dir).unwrap();
        std::fs::write(project.native_cli_config(), "").unwrap();
        std::fs::set_permissions(
            project.native_cli_config(),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();

        let token = keep_for_test(&project);

        assert_eq!(operator(&project).unwrap().token(), token);
        assert_eq!(native_owner(&project).unwrap().token(), token);
        for path in [project.token_file(), project.native_cli_config()] {
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{} is {mode:o}", path.display());
        }
    }

    #[test]
    fn any_format_of_the_publisher_configuration_can_match() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        keep_for_test(&project);
        for (config, matches) in [
            (format!("spacetimedb_token=\"{FAKE_TOKEN}\"\n"), true),
            (
                format!("# mine\n  spacetimedb_token = '{FAKE_TOKEN}' # kept\n"),
                true,
            ),
            (
                format!("default_host = \"local\"\nspacetimedb_token = \"{FAKE_TOKEN}\""),
                true,
            ),
            (format!("spacetimedb_token=\"{FAKE_TOKEN}x\""), false),
            (format!("# spacetimedb_token = \"{FAKE_TOKEN}\""), false),
            // `spacetime` reads only the key outside a table.
            (
                format!("[mine]\nspacetimedb_token = \"{FAKE_TOKEN}\""),
                false,
            ),
            (format!("spacetimedb_token = '{FAKE_TOKEN}'\nspacetimedb_token = 'another-token-of-mine'"), false),
            ("spacetimedb_token = \"\"".to_owned(), false),
        ] {
            std::fs::write(project.native_cli_config(), &config).unwrap();
            assert_eq!(native_owner(&project).is_ok(), matches, "{config}");
        }
    }

    #[test]
    fn a_credential_does_not_print_its_token() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        let token = keep_for_test(&project);
        let debug = format!("{:?}", operator(&project).unwrap());
        assert!(!debug.contains(token), "{debug}");
        assert!(debug.contains("redacted"), "{debug}");
    }

    #[test]
    fn a_missing_or_truncated_token_file_names_the_file_and_the_first_start() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        std::fs::create_dir_all(&project.state_dir).unwrap();
        for truncated in [false, true] {
            if truncated {
                std::fs::write(project.token_file(), "eyJ\n").unwrap();
            }
            let error = operator(&project).unwrap_err();
            assert_eq!(error.exit_code(), crate::error::EXIT_FAILURE);
            let error = error.to_string();
            assert!(error.contains("lyracore dev up"), "{error}");
            assert!(
                error.contains(&project.token_file().display().to_string()),
                "{error}"
            );
        }
    }
}
