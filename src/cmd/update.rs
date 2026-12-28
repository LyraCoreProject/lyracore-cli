//! Update Core without losing local commits or untracked files.
//! Ordinary updates must be fast-forwards. Rewritten mirror history requires an explicit reset,
//! which first retains HEAD on a recovery branch. Restarting the realm remains a separate action.

mod backup;
pub mod download;
pub mod project;

use crate::proc::{CommandSpec, ProcessRunner};
use crate::project::ProjectLayout;
use crate::{Error, Result};

const LYRACORE_CLI_PIN: &str = ".lyracore-cli-rev";

const RELEASE_API: &str = "https://api.github.com/repos/LyraCoreProject/LyraCore/releases";

#[derive(serde::Deserialize)]
struct PublishedRelease {
    tag_name: String,
    #[serde(default)]
    prerelease: bool,
}

/// Returns the body and the HTTP status.
fn ask_github(runner: &dyn ProcessRunner, suffix: &str) -> Result<(String, String)> {
    let response = runner.run_and_wait(
        &CommandSpec::new("curl")
            .arg("-q")
            .arg("-sSL")
            .arg("--max-time")
            .arg("30")
            .arg("--write-out")
            .arg("\n%{http_code}")
            .arg(format!("{RELEASE_API}{suffix}")),
    )?;
    let (body, status) = response
        .rsplit_once('\n')
        .ok_or_else(|| Error::Process("GitHub did not return a Release response.".into()))?;
    Ok((body.to_owned(), status.to_owned()))
}

fn published_releases(runner: &dyn ProcessRunner) -> Result<Vec<PublishedRelease>> {
    const PAGE: usize = 100;
    let mut releases = Vec::new();
    for page in 1.. {
        let (body, status) = ask_github(runner, &format!("?per_page={PAGE}&page={page}"))?;
        if status != "200" {
            return Err(Error::Process(format!(
                "GitHub could not list LyraCore Releases (HTTP {status}). It limits anonymous \
                 requests. To update within your line without the list, run \
                 `lyracore update --version VERSION`."
            )));
        }
        let more: Vec<PublishedRelease> = serde_json::from_str(&body)?;
        let last = more.len() < PAGE;
        releases.extend(more);
        if last {
            break;
        }
    }
    Ok(releases)
}

/// Whether a version can be part of a URL and a path.
fn is_release_version(version: &str) -> bool {
    version.starts_with(|c: char| c.is_ascii_digit())
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b))
}

fn latest_release(runner: &dyn ProcessRunner, prerelease: bool) -> Result<String> {
    let failed = |status| {
        Error::Process(format!(
            "GitHub could not list LyraCore Releases (HTTP {status})."
        ))
    };
    let tag = if prerelease {
        None
    } else {
        let (body, status) = ask_github(runner, "/latest")?;
        match status.as_str() {
            "200" => Some(serde_json::from_str::<PublishedRelease>(&body)?.tag_name),
            "404" => None,
            _ => return Err(failed(status)),
        }
    };
    let tag = match tag {
        Some(tag) => tag,
        None => {
            let (body, status) = ask_github(runner, "?per_page=1")?;
            if status != "200" {
                return Err(failed(status));
            }
            serde_json::from_str::<Vec<PublishedRelease>>(&body)?
                .into_iter()
                .next()
                .map(|release| release.tag_name)
                .ok_or_else(|| {
                    Error::Process("No LyraCore Release has been published yet.".into())
                })?
        }
    };
    if !tag.strip_prefix('v').is_some_and(is_release_version) {
        return Err(Error::Process(format!(
            "GitHub returned an invalid LyraCore Release tag {tag:?}."
        )));
    }
    Ok(tag)
}

pub fn run(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    reset_mirror: bool,
    prerelease: bool,
) -> Result<()> {
    let git = || CommandSpec::new("git").cwd(project.root.clone());
    refuse_if_dirty(&runner.run_and_wait(&git().arg("status").arg("--porcelain"))?)?;
    let branch = runner.run_and_wait(&git().arg("rev-parse").arg("--abbrev-ref").arg("HEAD"))?;
    let branch = branch.trim();
    if branch != "HEAD" {
        let upstream = runner.run_and_wait(
            &git()
                .arg("for-each-ref")
                .arg("--format=%(upstream:short)")
                .arg("refs/heads/main"),
        )?;
        if branch != "main" || upstream.trim() != "origin/main" {
            return Err(Error::Process(format!(
                "The checkout is on branch {branch:?}. Switch to a Release tag or manage this branch with Git. Nothing was updated."
            )));
        }
    }
    let head = runner.run_and_wait(&git().arg("rev-parse").arg("HEAD"))?;
    let head = head.trim();
    let tags = runner.run_and_wait(
        &git()
            .arg("tag")
            .arg("--points-at")
            .arg(head)
            .arg("--list")
            .arg("v[0-9]*")
            .arg("--sort=-version:refname"),
    )?;
    let current_tag = tags.lines().next();
    let current = current_tag.unwrap_or_else(|| short(head));
    let target = latest_release(runner, prerelease)?;
    println!("· fetching Release {target} from origin...");
    let tag_ref = format!("refs/tags/{target}");
    runner.run_and_wait(
        &git()
            .arg("fetch")
            .arg("--no-tags")
            .arg("origin")
            .arg(format!("{tag_ref}:{tag_ref}")),
    )?;
    let upstream =
        runner.run_and_wait(&git().arg("rev-parse").arg(format!("{tag_ref}^{{commit}}")))?;
    let upstream = upstream.trim();
    if head == upstream && branch == "HEAD" {
        println!("already up to date at {target}.");
        return Ok(());
    }

    let local = runner.run_and_wait(
        &git()
            .arg("rev-list")
            .arg("--count")
            .arg(format!("{upstream}..{head}")),
    )?;
    let count = local
        .trim()
        .parse::<u64>()
        .map_err(|_| Error::Process("could not count local commits; nothing was updated".into()))?;
    if count != 0 {
        let published_base = if !reset_mirror {
            false
        } else if branch == "main" {
            runner
                .run_and_wait(&git().arg("rev-parse").arg("origin/main"))?
                .trim()
                == head
        } else if let Some(tag) = current_tag {
            let reference = format!("refs/tags/{tag}");
            let refs = runner.run_and_wait(
                &git()
                    .arg("ls-remote")
                    .arg("--tags")
                    .arg("origin")
                    .arg(&reference)
                    .arg(format!("{reference}^{{}}")),
            )?;
            refs.lines()
                .any(|line| line.split_whitespace().next() == Some(head))
        } else {
            false
        };
        if !published_base {
            return Err(Error::Process(format!(
                "{current} has {count} commit(s) absent from Release {target}. Nothing was updated. \
                 Reconcile local commits with Git. For rewritten mirror history, `--reset-mirror` \
                 requires a checkout at an origin tag or at the tracked origin/main commit."
            )));
        }
    }
    // Check untracked and ignored paths before switching,
    // including untracked directories that an incoming tracked file would replace. Reset affects
    // the whole repository, even when the selected workspace is nested below its root.
    let untracked = runner.run_and_wait(
        &git()
            .arg("ls-files")
            .arg("--others")
            .arg("--directory")
            .arg("--full-name")
            .arg("-z")
            .arg("--")
            .arg(":/"),
    )?;
    let incoming = runner.run_and_wait(
        &git()
            .arg("ls-tree")
            .arg("-r")
            .arg("--full-tree")
            .arg("--name-only")
            .arg("-z")
            .arg(upstream),
    )?;
    for path in untracked.split('\0').filter(|p| !p.is_empty()) {
        let path = path.trim_end_matches('/');
        if incoming
            .split('\0')
            .filter(|p| !p.is_empty())
            .any(|tracked| {
                tracked == path
                    || tracked.starts_with(&format!("{path}/"))
                    || path.starts_with(&format!("{tracked}/"))
            })
        {
            return Err(Error::Process(format!("untracked or ignored path {path:?} overlaps Release {target}. Move it aside before updating; nothing was updated.")));
        }
    }
    if reset_mirror {
        let backup = format!("lyracore-backup/{head}");
        // Never overwrite a recovery branch: users may have advanced it or checked it out.
        // Refusing an existing name also prevents reset from moving the backup itself.
        runner.run_and_wait(&git().arg("branch").arg("--").arg(&backup).arg(head))?;
        println!("saved the previous revision on branch {backup}");
    }
    let old_pin = read_pin(project);
    refuse_if_dirty(&runner.run_and_wait(&git().arg("status").arg("--porcelain"))?)?;
    runner.run_and_wait(
        &git()
            .arg("checkout")
            .arg("--no-overwrite-ignore")
            .arg("--detach")
            .arg(upstream),
    )?;
    println!(
        "updated {current} ({}) → {target} ({})",
        short(head),
        short(upstream)
    );
    if old_pin != read_pin(project) {
        println!(
            "the CLI pin changed; the next `lyracore` invocation installs the pinned revision."
        );
    }
    println!("this does not restart anything. To rebuild and republish the local realm, run:");
    println!("  ./lyracore dev down && ./lyracore dev up");
    Ok(())
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

fn refuse_if_dirty(porcelain: &str) -> Result<()> {
    let dirty: Vec<_> = porcelain
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with("??"))
        .collect();
    if dirty.is_empty() {
        return Ok(());
    }
    Err(Error::Process(format!(
        "commit or stash tracked edits before updating:\n{}",
        dirty.join("\n")
    )))
}

pub(crate) fn read_pin(project: &ProjectLayout) -> Option<String> {
    std::fs::read_to_string(project.root.join(LYRACORE_CLI_PIN))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    fn project(tmp: &TempDir) -> ProjectLayout {
        std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        ProjectLayout::from_root(tmp.path()).unwrap()
    }
    #[test]
    fn refuse_if_dirty_treats_only_non_double_question_mark_lines_as_dirty() {
        assert!(refuse_if_dirty("?? new.txt\n?? another.txt\n").is_ok());
        assert!(refuse_if_dirty("").is_ok());
        assert!(refuse_if_dirty(" M changed.rs\n").is_err());
        assert!(refuse_if_dirty("A  staged.rs\n").is_err());
        assert!(refuse_if_dirty(" D removed.rs\n").is_err());
        assert!(refuse_if_dirty("?? untracked.rs\n M changed.rs\n").is_err());
    }

    #[test]
    fn the_pin_is_read_trimmed_or_reads_as_absent() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        assert_eq!(read_pin(&project), None);
        std::fs::write(project.root.join(LYRACORE_CLI_PIN), "abc123\n").unwrap();
        assert_eq!(read_pin(&project).as_deref(), Some("abc123"));
    }

    #[test]
    fn short_truncates_a_full_sha_to_seven_characters() {
        assert_eq!(
            short("aaaa1111111111111111111111111111111111111"),
            "aaaa111"
        );
    }

    #[test]
    fn short_leaves_anything_already_seven_characters_or_shorter_alone() {
        assert_eq!(short("abc"), "abc");
        assert_eq!(short(""), "");
        assert_eq!(short("1234567"), "1234567");
    }
}
