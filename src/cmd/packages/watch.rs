//! `lyracore packages watch`: runs the artifact half of `packages apply` after each save.
//!
//! It never publishes, because a publish logs every player out.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime};

use crate::cmd::import::Prompt;
use crate::cmd::packages::apply::{self, ApplyOptions};
use crate::cmd::packages::{confirm, inventory, refuse_enabled_rust_in_release, shard_list};
use crate::cmd::publish;
use crate::http::HttpClient;
use crate::proc::{ProcessInspector, ProcessRunner};
use crate::project::ProjectLayout;
use crate::Result;

/// A save counts when two scans in a row see the same files, so a formatter can still finish its rewrite.
const POLL: Duration = Duration::from_millis(250);

type Files = BTreeMap<PathBuf, (Option<SystemTime>, u64)>;

pub fn run(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    inspector: &dyn ProcessInspector,
    http: &dyn HttpClient,
    prompt: &dyn Prompt,
    options: &ApplyOptions,
) -> Result<()> {
    let options = start(project, inspector, prompt, options)?;
    let mut edits = Edits::default();
    loop {
        if let Some(changed) = edits.settled(scan(project)) {
            round(project, runner, inspector, http, prompt, &options, &changed);
        }
        sleep(POLL);
    }
}

/// Checks what no later save can repair, and asks once for all rounds.
fn start(
    project: &ProjectLayout,
    inspector: &dyn ProcessInspector,
    prompt: &dyn Prompt,
    options: &ApplyOptions,
) -> Result<ApplyOptions> {
    let shards = apply::shards(options)?;
    refuse_enabled_rust_in_release(project)?;
    publish::require_native_host(project, inspector, &project.stdb_uri())?;
    if inventory(project)?
        .iter()
        .any(|package| package.dir.join("src/mod.rs").is_file())
    {
        println!(
            "This command applies spells and scripts. It does not change the rules of a Package \
             with Rust. For those, run `lyracore packages apply`."
        );
    }
    confirm(
        prompt,
        &format!(
            "Apply the spells and scripts of every enabled Package to {} now, and again after \
             each save. Players who are online see each change at once. Proceed?",
            shard_list(&shards)
        ),
        "Nothing was applied.",
        options.yes,
    )?;
    Ok(ApplyOptions {
        watching: true,
        ..options.clone()
    })
}

/// A mistake in one save must not end the command, so an error is only shown.
fn round(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    inspector: &dyn ProcessInspector,
    http: &dyn HttpClient,
    prompt: &dyn Prompt,
    options: &ApplyOptions,
    changed: &[PathBuf],
) {
    for path in changed {
        println!(
            "\nchanged: {}",
            path.strip_prefix(&project.root).unwrap_or(path).display()
        );
    }
    let started = Instant::now();
    match apply::run(project, runner, inspector, http, prompt, options) {
        Ok(()) => println!("Done in {:.1} s.", started.elapsed().as_secs_f64()),
        Err(error) => eprintln!("lyracore: {error}"),
    }
    println!("Waiting for the next save. Ctrl+C ends this command; the Realm goes on.");
}

#[derive(Default)]
struct Edits {
    /// What the last round started from. None before the first round.
    applied: Option<Files>,
    last: Option<Files>,
}

impl Edits {
    /// The changed files, when a round is due. The first round has none.
    fn settled(&mut self, now: Files) -> Option<Vec<PathBuf>> {
        let still = self.last.as_ref() == Some(&now);
        self.last = Some(now.clone());
        if !still || self.applied.as_ref() == Some(&now) {
            return None;
        }
        let changed = match self.applied.as_ref() {
            None => Vec::new(),
            Some(before) => before
                .keys()
                .filter(|path| !now.contains_key(*path))
                .chain(
                    now.iter()
                        .filter(|(path, file)| before.get(*path) != Some(*file))
                        .map(|(path, _)| path),
                )
                .cloned()
                .collect(),
        };
        self.applied = Some(now);
        Some(changed)
    }
}

/// The sources that `packages build` reads. Rust and client files are not among them.
fn scan(project: &ProjectLayout) -> Files {
    let mut files = Files::new();
    for root in [
        project.packages_dir(),
        project.datascripts_src_dir(),
        project.datascripts_lib_dir(),
    ] {
        visit(&root, &mut files);
    }
    for package in entries(&project.packages_dir()) {
        // The build writes `script-ids.json` again each time.
        for other in ["src", "client", "script-ids.json"] {
            let other = package.join(other);
            files.retain(|path, _| !path.starts_with(&other));
        }
    }
    files
}

/// Leaves out hidden names: editors write their temporary files there, and builds write `.generated`.
fn entries(folder: &Path) -> Vec<PathBuf> {
    // An editor can replace a file or a folder during a scan. The next scan sees the result.
    fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            !name.to_string_lossy().starts_with('.') && name != "node_modules"
        })
        .map(|entry| entry.path())
        .collect()
}

fn visit(folder: &Path, files: &mut Files) {
    for path in entries(folder) {
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            visit(&path, files);
        } else {
            files.insert(path, (metadata.modified().ok(), metadata.len()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn project() -> (TempDir, ProjectLayout) {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        let project = ProjectLayout::from_root(tmp.path()).unwrap();
        (tmp, project)
    }

    fn write(project: &ProjectLayout, path: &str, text: &str) -> PathBuf {
        let path = project.packages_dir().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn a_round_starts_once_for_each_settled_change() {
        let (_tmp, project) = project();
        let script = write(&project, "greeter/scripts/hello.ts", "one");
        let mut edits = Edits::default();
        assert_eq!(edits.settled(scan(&project)), None);
        assert_eq!(edits.settled(scan(&project)), Some(Vec::new()));
        assert_eq!(edits.settled(scan(&project)), None);

        write(&project, "greeter/scripts/hello.ts", "longer");
        assert_eq!(edits.settled(scan(&project)), None, "the save can go on");
        write(&project, "greeter/scripts/hello.ts", "longer still");
        assert_eq!(edits.settled(scan(&project)), None, "the save went on");
        assert_eq!(edits.settled(scan(&project)), Some(vec![script.clone()]));
        assert_eq!(edits.settled(scan(&project)), None);

        fs::remove_file(&script).unwrap();
        edits.settled(scan(&project));
        assert_eq!(edits.settled(scan(&project)), Some(vec![script]));
    }

    #[test]
    fn a_save_during_a_round_starts_another_one() {
        let (_tmp, project) = project();
        write(&project, "greeter/scripts/hello.ts", "one");
        let mut edits = Edits::default();
        edits.settled(scan(&project));
        assert!(edits.settled(scan(&project)).is_some());
        let script = write(&project, "greeter/scripts/hello.ts", "during the round");
        assert_eq!(edits.settled(scan(&project)), None);
        assert_eq!(edits.settled(scan(&project)), Some(vec![script]));
    }

    #[test]
    fn only_the_sources_of_artifacts_start_a_round() {
        let (_tmp, project) = project();
        let mut watched = vec![
            write(&project, "greeter/datascripts/index.ts", ""),
            write(&project, "greeter/scripts/src/hello.ts", ""),
        ];
        for other in [
            "greeter/data/.generated/spell.json",
            "greeter/script-ids.json",
            "greeter/scripts/.hello.ts.swp",
            "greeter/src/mod.rs",
            "greeter/client/Interface/icon.blp",
            "greeter/node_modules/lib/index.ts",
        ] {
            write(&project, other, "");
        }
        watched.sort();
        assert_eq!(scan(&project).into_keys().collect::<Vec<_>>(), watched);
    }
}
