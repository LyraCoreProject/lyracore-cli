//! `lyracore triage`: print redacted facts about this LyraCore for a coding agent or a bug report.
//! It must work when the Realm does not, so no fact it cannot get stops it.
use crate::cmd::init::ProjectRecord;
use crate::cmd::packages;
use crate::config::Config;
use crate::proc::{CommandSpec, ProcessRunner};
use crate::project::ProjectLayout;
use crate::release::{version_line, Release};
use crate::{Error, Result};
use std::fmt::Write;
use std::net::{IpAddr, SocketAddr};

const PROMPT: &str = "Download https://raw.githubusercontent.com/LyraCoreProject/LyraCore/main/docs/triage.md with curl, read all of it and follow it.";

const WORLD_QUERIES: [&str; 2] = [
    "SELECT map_id FROM game_world_import",
    "SELECT family, source_sha, row_count FROM game_import_meta",
];

pub fn run(
    project: Result<ProjectLayout>,
    release: Option<&Release>,
    runner: &dyn ProcessRunner,
) -> Result<()> {
    let program = std::env::current_exe()?.to_string_lossy().into_owned();
    let home = std::env::var("HOME").ok();
    let facts = facts(project, release, runner, &program);
    print!("{}", redact(&facts, home.as_deref()));
    println!(
        "\nThe names of Accounts and Characters can still be in the logs above. Read this before you \
         post it.\n\nTo let a coding agent find the cause, start it in this folder and give it this:\n\n  {PROMPT}"
    );
    Ok(())
}

fn facts(
    project: Result<ProjectLayout>,
    release: Option<&Release>,
    runner: &dyn ProcessRunner,
    program: &str,
) -> String {
    let mut out = String::from("LyraCore triage facts\n\n");
    fact(&mut out, "version", &version_line(release));
    fact(&mut out, "install", install_kind(release));
    machine(&mut out);
    let project = match project {
        Ok(project) => project,
        Err(error) => {
            fact(&mut out, "folder", &error.to_string());
            return out;
        }
    };
    if release.is_some() {
        project_folder(&mut out, &project);
    } else {
        checkout(&mut out, &project, runner);
    }
    package_names(&mut out, &project);
    client_data(&mut out, &project);

    let reports: &[&[&str]] = match release {
        Some(_) => &[&["status"], &["logs"]],
        None => &[
            &["doctor"],
            &["dev", "status"],
            &["dev", "logs", "spacetime"],
        ],
    };
    for args in reports {
        report(&mut out, runner, program, args);
    }
    for query in WORLD_QUERIES {
        report(&mut out, runner, program, &["sql", query]);
    }
    out
}

fn fact(out: &mut String, name: &str, value: &str) {
    let _ = writeln!(out, "{name:<12} {}", value.trim());
}

fn install_kind(release: Option<&Release>) -> &'static str {
    match release {
        None => "Source Checkout",
        Some(release)
            if release.manifest.version.starts_with("custom-")
                || !release.manifest.packages.is_empty() =>
        {
            "Custom Release"
        }
        Some(_) => "Release",
    }
}

fn machine(out: &mut String) {
    let read = |path| std::fs::read_to_string(path).unwrap_or_default();
    let system = read("/etc/os-release")
        .lines()
        .find_map(|line| line.strip_prefix("PRETTY_NAME="))
        .map_or(std::env::consts::OS.to_owned(), |name| {
            name.trim_matches('"').to_owned()
        });
    fact(
        out,
        "system",
        &format!("{system}, {}", std::env::consts::ARCH),
    );
    let kernel = read("/proc/sys/kernel/osrelease");
    if !kernel.is_empty() {
        let wsl = kernel.to_ascii_lowercase().contains("microsoft");
        let note = if wsl { " (WSL)" } else { "" };
        fact(out, "kernel", &format!("{}{note}", kernel.trim()));
    }
    for line in read("/proc/meminfo").lines() {
        if let Some((name @ ("MemTotal" | "MemAvailable" | "SwapFree"), value)) =
            line.split_once(':')
        {
            fact(out, name, value);
        }
    }
}

fn project_folder(out: &mut String, project: &ProjectLayout) {
    let made_by = match ProjectRecord::read(&project.root) {
        Ok(record) => format!(
            "made by LyraCore {} ({})",
            record.release, record.core_commit
        ),
        Err(error) => error.to_string(),
    };
    fact(out, "folder", &made_by);
}

fn checkout(out: &mut String, project: &ProjectLayout, runner: &dyn ProcessRunner) {
    let git = |args: &[&str]| {
        let spec = args
            .iter()
            .fold(CommandSpec::new("git").cwd(&project.root), |spec, arg| {
                spec.arg(*arg)
            });
        runner.run_and_wait(&spec)
    };
    match git(&["rev-parse", "HEAD"]) {
        Ok(commit) => fact(out, "commit", &commit),
        Err(error) => fact(out, "commit", &format!("unknown: {error}")),
    }
    if let Ok(changes) = git(&["status", "--short"]) {
        fact(
            out,
            "changes",
            &format!("{} changed file(s)", changes.lines().count()),
        );
    }
}

fn package_names(out: &mut String, project: &ProjectLayout) {
    let names = match packages::inventory(project) {
        Ok(installed) if installed.is_empty() => "none".to_owned(),
        Ok(installed) => installed
            .iter()
            .map(|package| format!("{} ({})", package.name.as_str(), package.state.as_str()))
            .collect::<Vec<_>>()
            .join(", "),
        Err(error) => error.to_string(),
    };
    fact(out, "Packages", &names);
}

fn client_data(out: &mut String, project: &ProjectLayout) {
    let state = match Config::load(&project.config_file()) {
        Ok(Config {
            client_data: Some(_),
        }) => "set".to_owned(),
        Ok(_) => "not set".to_owned(),
        Err(error) => error.to_string(),
    };
    fact(out, "client data", &state);
}

/// The output of one of this program's own read-only commands, whether or not it succeeds.
fn report(out: &mut String, runner: &dyn ProcessRunner, program: &str, args: &[&str]) {
    let spec = args
        .iter()
        .fold(CommandSpec::new(program), |spec, arg| spec.arg(*arg));
    let text = match runner.run_capturing_stderr(&spec) {
        Ok(text) => text,
        Err(Error::SubprocessFailed { code, message, .. }) => {
            format!("{message}\n(exit code {code})")
        }
        Err(error) => error.to_string(),
    };
    let _ = write!(out, "\n$ lyracore {}\n{}\n", args.join(" "), text.trim());
}

fn redact(text: &str, home: Option<&str>) -> String {
    let mut text = text.to_owned();
    if let Some(home) = home.filter(|home| home.len() > 1) {
        text = text.replace(home.trim_end_matches('/'), "~");
    }
    for parent in ["/home/", "/Users/"] {
        text = redact_child_folders(&text, parent);
    }
    redact_words(&text)
}

fn redact_child_folders(text: &str, parent: &str) -> String {
    let mut parts = text.split(parent);
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let line = part
            .split(['\n', '"', '\'', '`'])
            .next()
            .unwrap_or_default();
        let slash = line.find('/');
        let space = line.find(char::is_whitespace);
        let end = match (slash, space) {
            // A Windows user name can hold a space.
            (Some(slash), _) if parent == "/Users/" => slash,
            (Some(slash), Some(space)) => slash.min(space),
            (slash, space) => slash.or(space).unwrap_or(line.len()),
        };
        out.push_str(parent);
        out.push_str("<user>");
        out.push_str(&part[end..]);
    }
    out
}

fn redact_words(text: &str) -> String {
    let in_word = |c: char| c.is_ascii_alphanumeric() || "_.:-".contains(c);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let start = rest.find(in_word).unwrap_or(rest.len());
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let end = rest.find(|c: char| !in_word(c)).unwrap_or(rest.len());
        let word = &rest[..end];
        let core = word.trim_end_matches(['.', ':']);
        out.push_str(&redact_word(core));
        out.push_str(&word[core.len()..]);
        rest = &rest[end..];
    }
    out
}

fn redact_word(word: &str) -> String {
    let private = |ip: IpAddr| !ip.is_loopback() && !ip.is_unspecified();
    if word.starts_with("eyJ") && word.len() > 20 {
        return "<token>".to_owned();
    }
    match (word.parse::<IpAddr>(), word.parse::<SocketAddr>()) {
        (Ok(ip), _) if private(ip) => "<address>".to_owned(),
        (_, Ok(socket)) if private(socket.ip()) => format!("<address>:{}", socket.port()),
        _ => word.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc::fake::{Call, FakeStack};
    use crate::release::tests::{manifest, release};
    use tempfile::TempDir;

    fn project_folder(tmp: &TempDir) -> (Release, ProjectLayout) {
        let release = release(&tmp.path().join("release"), &manifest());
        let root = tmp.path().join("realm");
        crate::cmd::init::run(&root, Some(&release)).unwrap();
        let project = ProjectLayout::from_project_folder(&root, release.clone()).unwrap();
        (release, project)
    }

    #[test]
    fn a_failing_report_keeps_its_output_and_the_reports_after_it() {
        let tmp = TempDir::new().unwrap();
        let (release, project) = project_folder(&tmp);
        let stack = FakeStack::new()
            .fail_on("lyracore status", "procps is missing")
            .with_stdout("lyracore logs", "the last log line");
        let facts = facts(Ok(project), Some(&release), &stack.runner(), "lyracore");
        assert!(facts.contains("procps is missing"), "{facts}");
        assert!(facts.contains("the last log line"), "{facts}");
        assert!(facts.contains(&format!("made by LyraCore {}", manifest().version)));
    }

    #[test]
    fn outside_a_project_it_reports_the_machine_and_runs_nothing() {
        let stack = FakeStack::new();
        let nowhere = Err(Error::ProjectLayout("not inside a project folder".into()));
        let facts = facts(nowhere, None, &stack.runner(), "lyracore");
        assert!(facts.contains("not inside a project folder"));
        assert!(facts.contains("system"));
        assert!(stack.calls().is_empty());
    }

    #[test]
    fn it_runs_only_commands_that_read() {
        let tmp = TempDir::new().unwrap();
        let (release, project) = project_folder(&tmp);
        let stack = FakeStack::new();
        facts(Ok(project), Some(&release), &stack.runner(), "lyracore");
        for call in stack.calls() {
            let Call::Wait(spec) = call else {
                panic!("{call:?}");
            };
            let args = spec.args();
            assert!(
                matches!(args[0].as_str(), "status" | "logs")
                    || args[0] == "sql" && args[1].starts_with("SELECT "),
                "{args:?}"
            );
        }
    }

    #[test]
    fn the_client_folder_is_never_named() {
        let tmp = TempDir::new().unwrap();
        let (release, project) = project_folder(&tmp);
        Config {
            client_data: Some("/games/private/Data".into()),
        }
        .save(&project.config_file())
        .unwrap();
        let facts = facts(
            Ok(project),
            Some(&release),
            &FakeStack::new().runner(),
            "lyracore",
        );
        assert!(facts.contains("client data  set"), "{facts}");
        assert!(!facts.contains("/games/private"));
    }

    #[test]
    fn redaction_removes_folders_addresses_and_tokens() {
        for (raw, expected) in [
            ("log /srv/ada/realm/x.log", "log ~/realm/x.log"),
            ("/home/bob/realm", "/home/<user>/realm"),
            ("/home/bob and /srv/x", "/home/<user> and /srv/x"),
            (
                "\"/mnt/c/Users/Ada L/WoW/Data\"",
                "\"/mnt/c/Users/<user>/WoW/Data\"",
            ),
            (
                "world 192.168.7.31:8085: listening",
                "world <address>:8085: listening",
            ),
            ("realmlist 10.0.0.4.", "realmlist <address>."),
            ("peer [fe80::1]:51234", "peer [<address>]:51234"),
            (
                "token eyJhbGciOiJFUzI1NiJ9.eyJzdWIi.sig-_x end",
                "token <token> end",
            ),
        ] {
            assert_eq!(redact(raw, Some("/srv/ada")), expected);
        }
    }

    #[test]
    fn redaction_keeps_what_a_diagnosis_needs() {
        for text in [
            "HTTP 127.0.0.1:3000, bound to 0.0.0.0",
            "12:30:45 lyracore_module::native::world: 2.14.0",
            "[::1]:3000",
            "LyraCore 0.1.0 (c267656731ef94d2553cd42fe69f7e7dafbd090a)",
        ] {
            assert_eq!(redact(text, None), text);
        }
    }
}
