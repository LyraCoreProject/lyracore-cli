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
use crate::cmd::packages::{build, confirm, inventory, refuse_enabled_rust_in_release, shard_list};
use crate::cmd::publish;
use crate::http::HttpClient;
use crate::proc::{ProcessInspector, ProcessRunner};
use crate::project::ProjectLayout;
use crate::Result;

/// A save counts when two scans in a row see the same files, so an editor can finish its write.
const POLL: Duration = Duration::from_millis(15);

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
    let mut watch = build::Watch::new(project)?;
    let mut edits = Edits::default();
    loop {
        let started = Instant::now();
        let files = scan(project);
        // A scan of many files takes longer. This keeps the idle command below a tenth of one core.
        let pause = POLL.max(started.elapsed() * 10);
        if let Some(changed) = edits.settled(files) {
            for path in &changed {
                println!(
                    "\nchanged: {}",
                    path.strip_prefix(&project.root).unwrap_or(path).display()
                );
            }
            let started = Instant::now();
            match apply::run_round(
                project,
                runner,
                inspector,
                http,
                prompt,
                &options,
                Some(&mut watch),
            ) {
                Ok(()) => println!("Done in {:.1} s.", started.elapsed().as_secs_f64()),
                Err(error) => eprintln!("lyracore: {error}"),
            }
            println!("Waiting for the next save. Ctrl+C ends this command; the Realm goes on.");
        }
        sleep(pause);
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
pub(super) fn scan(project: &ProjectLayout) -> Files {
    let mut files = Files::new();
    for root in [
        project.datascripts_src_dir(),
        project.datascripts_lib_dir(),
        project.runtime_scripts_dir(),
    ] {
        visit(&root, &mut files);
    }
    for name in ["package.json", "tsconfig.json", "bun.lock"] {
        record(project.datascripts_dir().join(name), &mut files);
    }
    record(project.base_snapshot_file(), &mut files);
    for package in entries(&project.packages_dir()) {
        if package.is_symlink() || !package.is_dir() {
            continue;
        }
        // A prebuilt Package can contain only hidden generated artifacts.
        files.insert(package.clone(), (None, 0));
        for path in entries(&package) {
            if path.ends_with("src")
                || path.ends_with("client")
                || path.ends_with("script-ids.json")
            {
                continue;
            }
            record(path, &mut files);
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
        record(path, files);
    }
}

fn record(path: PathBuf, files: &mut Files) {
    if let Ok(metadata) = fs::symlink_metadata(&path) {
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
            project.packages_dir().join("greeter"),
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

    #[test]
    fn disabling_a_prebuilt_package_starts_a_round() {
        let (_tmp, project) = project();
        write(&project, "prebuilt/data/.generated/script.json", "{}");
        let before = scan(&project);
        fs::rename(
            project.packages_dir().join("prebuilt"),
            project.root.join("disabled"),
        )
        .unwrap();
        assert_ne!(before, scan(&project));
    }

    #[test]
    #[ignore = "set LYRACORE_TEST_RELEASE and put its libexec on PATH"]
    fn watched_artifacts_match_full_builds_through_edits_and_refusals() {
        use crate::cmd::import::TtyPrompt;
        use crate::cmd::packages::{check, tree};
        use crate::proc::RealProcessRunner;
        use crate::release::Release;

        let tmp = TempDir::new().unwrap();
        let release = Release::load(Path::new(
            &std::env::var_os("LYRACORE_TEST_RELEASE").unwrap(),
        ))
        .unwrap();
        let folder = |name: &str| {
            let root = crate::cmd::init::run(&tmp.path().join(name), Some(&release)).unwrap();
            let project = ProjectLayout::from_project_folder(&root, release.clone()).unwrap();
            fs::write(
                project.base_snapshot_file(),
                r#"{"version":1,"game_spell":[],"game_spell_effect":[]}"#,
            )
            .unwrap();
            project
        };
        let watched = folder("watched");
        let full = folder("full");
        let mut watch = build::Watch::new(&watched).unwrap();
        let contents = |project: &ProjectLayout| {
            tree::collect(&project.packages_dir())
                .unwrap()
                .into_iter()
                .filter(|file| file.kind == tree::EntryKind::File)
                .map(|file| (file.relative, fs::read(file.path).unwrap()))
                .collect::<BTreeMap<_, _>>()
        };
        let mut edit = |change: &dyn Fn(&ProjectLayout), valid| {
            change(&watched);
            change(&full);
            let prepared = check::prepare(
                &watched,
                &RealProcessRunner,
                &TtyPrompt::packages_watch(),
                None,
                Some(&mut watch),
            );
            let built = build::run(&full, &RealProcessRunner);
            assert_eq!(prepared.is_ok(), valid, "{prepared:?}");
            assert_eq!(built.is_ok(), valid, "{built:?}");
            assert_eq!(contents(&watched), contents(&full));
        };

        const SCRIPT: &str = "hello/scripts/welcome.ts";
        const SPELL: &str = "data/datascripts/main.ts";
        const GREET: &str = "function greet(e: PlayerLoginEvent): void { send_chat(e.player, 'hello'); }\nevents.player.onLogin(greet);";
        const DATA: &str = "import { run } from '../../../datascripts/lib/index.ts';\nawait run('data', () => {});";
        for p in [&watched, &full] {
            fs::create_dir_all(p.state_dir.join("packages-disabled")).unwrap();
            write(p, SCRIPT, GREET);
            write(p, SPELL, DATA);
            write(
                p,
                "other/scripts/foo.lua",
                "-- @event on_login\n-- @id 100098\nreturn 0",
            );
        }
        let set = |path: &'static str, text: String| {
            move |p: &ProjectLayout| {
                write(p, path, &text);
            }
        };
        let rename = |from: &'static str, to: &'static str| {
            move |p: &ProjectLayout| {
                fs::rename(p.packages_dir().join(from), p.packages_dir().join(to)).unwrap();
            }
        };
        let remove = |path: &'static str| {
            move |p: &ProjectLayout| {
                fs::remove_file(p.packages_dir().join(path)).unwrap();
            }
        };
        edit(&|_| {}, true);
        edit(&set(SCRIPT, GREET.replace("hello", "again")), true);
        edit(&set("hello/scripts/extra.ts", GREET.into()), true);
        edit(
            &rename("hello/scripts/extra.ts", "hello/scripts/second.ts"),
            true,
        );
        edit(&remove("hello/scripts/second.ts"), true);
        edit(
            &rename("other", "../.lyracore/packages-disabled/other"),
            true,
        );
        edit(&set(SCRIPT, GREET.replace("e.player", "e.wrong")), false);
        edit(&set(SCRIPT, GREET.replace("onLogin", "onUnknown")), false);
        edit(&set(SCRIPT, GREET.into()), true);
        edit(
            &set(SPELL, format!("{DATA}\nconst bad: number = 'x';")),
            false,
        );
        edit(
            &set(SPELL, format!("{DATA}\nconst fixed: number = 1;")),
            true,
        );
        edit(&set("data/datascripts/extra.ts", "export {};".into()), true);
        edit(
            &rename("data/datascripts/extra.ts", "data/datascripts/helper.ts"),
            true,
        );
        edit(
            &set("data/datascripts/values.ts", "export const ID = 1;".into()),
            true,
        );
        edit(
            &set(
                "importer/datascripts/main.ts",
                "import { run } from '../../../datascripts/lib/index.ts';\nimport { ID } from '../../data/datascripts/values.ts';\nawait run(`importer`, () => { if (ID !== 1) throw new Error('moved'); });".into(),
            ),
            true,
        );
        edit(
            &set(
                "data/datascripts/values.ts",
                "export const ID = 2 as number;".into(),
            ),
            false,
        );
        edit(
            &set(
                "data/datascripts/values.ts",
                "export const ID = 1 as number;".into(),
            ),
            true,
        );
        edit(&remove("data/datascripts/helper.ts"), true);
        edit(&remove(SCRIPT), true);
    }
}
