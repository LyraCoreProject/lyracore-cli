//! `lyracore packages enable`, `lyracore packages disable` and `lyracore packages remove`.
//!
//! ENABLED IS A LOCATION, not a recorded flag. `packages/` is what the server build discovers,
//! `.lyracore/packages-disabled/` is a directory the build cannot see, and enabling or disabling is
//! the one rename between them. Nothing can disagree with the filesystem about which Packages the
//! next build compiles; a state file, a stamp key or a config entry all could.
//!
//! Both directories are on the same filesystem, so the rename is atomic and its inverse is the
//! other command. The provenance stamp lives inside the folder, so a move carries it along
//! untouched. A re-enabled Package still says where it came from and what it looked like when it
//! was installed.
//!
//! The next build has no table of a disabled Package, and the Host removes a table only while it is
//! empty. So `disable` runs Package Teardown for a compiled Package of a Realm that has data, which needs
//! the Realm to run. That deletes rows, so `disable` asks first there. A Custom Release keeps the rules
//! that it was built with, so `disable` refuses a Package there that they contain. For every other
//! Package it only moves the folder.
//!
//! `remove` is the one that deletes, so it is the one with gates. It requires the Package to be
//! disabled already, because the build must stop compiling a Package before the folder goes. It
//! refuses a tree that no longer matches its stamp: an operator's own edits to an installed copy
//! exist nowhere else, and this command cannot get them back.
//!
//! None of the three publishes anything or synchronizes a client. The module on every database is
//! whatever was last published until the operator publishes again, and each command ends by naming
//! the steps it did not run.

use super::stamp::{self, SOURCE_GIT, SOURCE_LOCAL, SOURCE_OFFICIAL};
use super::teardown::{self, Realm};
use super::{
    collision, collision_reason, confirm, find, review::TrustReview, shard_list, shell_quote,
    InstalledPackage, PackageName, PackageState,
};
use crate::cmd::import::Prompt;
use crate::cmd::publish;
use crate::project::{Component, ProjectLayout};
use crate::state::RuntimeState;
use crate::{Error, Result};
use std::path::Path;

/// Move a disabled Package back into `packages/`, where the next build compiles it.
pub fn enable(project: &ProjectLayout, name: &str) -> Result<()> {
    let name = PackageName::parse(name)?;
    let package = find(project, &name)?;
    if package.state == PackageState::Enabled {
        return Err(Error::Usage(format!(
            "'{}' is already enabled, at {}. Nothing was moved.",
            name.as_str(),
            package.dir.display()
        )));
    }
    super::refuse_rust_in_release(project, name.as_str(), &package.dir)?;

    let destination = project.packages_dir().join(name.as_str());
    let moved = move_package(project, &package, &destination, "enable")?;

    println!();
    println!("enabled {}", name.as_str());
    print!("{moved}");
    print!("{}", super::provenance_report(package.stamp.as_ref()));

    println!();
    print!(
        "{}",
        super::activation_steps(&destination, project.release().is_some())
    );
    println!();
    println!(
        "undo this move with `lyracore packages disable {}`.",
        name.as_str()
    );
    Ok(())
}

/// Move an enabled Package out of `packages/`, so the build stops seeing it. A compiled Package of a
/// Realm that has data goes through Package Teardown.
pub fn disable(project: &ProjectLayout, realm: &Realm, name: &str, yes: bool) -> Result<()> {
    let name = PackageName::parse(name)?;
    let package = find(project, &name)?;
    if package.state == PackageState::Disabled {
        return Err(Error::Usage(format!(
            "'{}' is already disabled, at {}. Nothing was moved.",
            name.as_str(),
            package.dir.display()
        )));
    }

    if project
        .release()
        .is_some_and(|release| release.compiles_in(name.as_str()))
    {
        return Err(Error::Usage(format!(
            "cannot disable '{0}': this Custom Release has its Rust built in, so it runs with or \
             without its folder. A new Release without '{0}' cannot take over a Realm that has rows in \
             its tables. Nothing was changed. Keep the Package, or make a new Realm with a Release that \
             was built without it.",
            name.as_str()
        )));
    }
    let compiled = project.release().is_none() && package.dir.join("src/mod.rs").is_file();
    let started = RuntimeState::load(&project.state_file())?
        .record(Component::Spacetime)
        .is_some();
    let destination = project.packages_disabled_dir().join(name.as_str());
    let in_realm = compiled && (started || project.has_data());
    if in_realm {
        publish::require_native_host(project, realm.inspector, &project.stdb_uri()).map_err(
            |error| {
                Error::Usage(format!(
                    "cannot disable '{}': {error}. The Realm has data, so its rules have to empty the tables \
                     of the Package while it runs. Nothing was changed.\nIf you never published this \
                     Package, move its folder yourself:\n      mkdir -p {} && mv {} {}",
                    name.as_str(),
                    shell_quote(&project.packages_disabled_dir()),
                    shell_quote(&package.dir),
                    shell_quote(&destination),
                ))
            },
        )?;
    }
    let tables = TrustReview::scan(&project.datascripts_dir(), &package.dir)?.tables;
    let moved = move_package(project, &package, &destination, "disable")?;

    let mut torn_down = Vec::new();
    if in_realm {
        println!(
            "Checking first that every Shard takes rules without '{0}'. This builds them, and the Realm does \
             not change. If you interrupt it, run `lyracore packages enable {0}`.",
            name.as_str()
        );
        torn_down = teardown::run(project, realm, &name, &tables, yes).inspect_err(|_| {
            // The Realm keeps the rules that have the Package, so the folder has to stay with them.
            match super::rename_no_replace(&destination, &package.dir) {
                Ok(()) => println!("'{}' is still enabled.", name.as_str()),
                Err(cause) => eprintln!(
                    "Could not move the folder back: {cause}. Run `lyracore packages enable {}`.",
                    name.as_str()
                ),
            }
        })?;
    }

    println!();
    println!("disabled {}", name.as_str());
    print!("{moved}");
    print!("{}", super::provenance_report(package.stamp.as_ref()));

    println!();
    print!(
        "{}",
        super::activation_steps(&destination, project.release().is_some())
    );
    println!();
    if torn_down.is_empty() {
        println!(
            "re-enable the source with `lyracore packages enable {}`.",
            name.as_str()
        );
        println!("Disabling only moves the Package folder. Data and scripts already applied to a Realm remain in place.");
    } else {
        println!(
            "The Realm still runs the old rules, with '{0}' stopped and empty. `lyracore packages apply {1}` \
             publishes without it. If you enable '{0}' again before that, it stays stopped.",
            name.as_str(),
            shard_list(&torn_down)
        );
    }
    Ok(())
}

/// Delete a disabled Package from this checkout, after the operator confirms it.
pub fn remove(project: &ProjectLayout, prompt: &dyn Prompt, name: &str, yes: bool) -> Result<()> {
    let name = PackageName::parse(name)?;
    let package = find(project, &name)?;
    if package.state == PackageState::Enabled {
        return Err(Error::Usage(format!(
            "cannot remove '{}': it is enabled, at {}. Run `lyracore packages disable {}` first, \
             so the build stops compiling the Package before the folder is deleted, and publish \
             that change. Nothing was deleted.",
            name.as_str(),
            package.dir.display(),
            name.as_str()
        )));
    }
    check_recorded_and_clean(&package)?;

    println!();
    println!("{}  {}", name.as_str(), package.state.as_str());
    print!("{}", super::provenance_report(package.stamp.as_ref()));
    println!(
        "  content   {}",
        TrustReview::scan(&project.datascripts_dir(), &package.dir)?.kinds_summary()
    );
    println!();
    print!("{}", recovery_note(&package.name, package.stamp.as_ref()));

    confirm(
        prompt,
        &format!(
            "Permanently delete '{}' and everything in {}?",
            name.as_str(),
            package.dir.display()
        ),
        "Nothing was deleted.",
        yes,
    )?;
    std::fs::remove_dir_all(&package.dir).map_err(|error| {
        Error::Process(format!(
            "could not delete {}: {error}. Whatever is left of the Package is still there, and \
             this command cannot finish the deletion. Remove it by hand with:\n      rm -rf -- {}",
            package.dir.display(),
            shell_quote(&package.dir)
        ))
    })?;

    println!();
    println!("removed {} from {}", name.as_str(), package.dir.display());
    println!();
    println!(
        "disabling '{}' already took it out of the build, so deleting it changes nothing the \
         module compiles. Two steps may still be outstanding from that disable, and this command \
         ran neither:",
        name.as_str()
    );
    println!(
        "  lyracore publish       publish the module WITHOUT the Package to every database of \
         this realm"
    );
    println!(
        "  lyracore client sync   repack the client; it warns about an addon this Package left \
         behind"
    );
    Ok(())
}

/// Rename one Package directory into the other inventory, refusing every collision first.
///
/// Returns the `from`/`to` report lines, so the caller prints one shape whichever way it moved.
fn move_package(
    project: &ProjectLayout,
    package: &InstalledPackage,
    destination: &Path,
    verb: &str,
) -> Result<String> {
    // The Package being moved is still in the inventory it is leaving, hence `ignoring`. What is
    // left to catch is the other inventory holding a DIFFERENT folder that folds onto the same
    // generated module, which the destination path alone would not reveal.
    if let Some(existing) = collision(project, &package.name, Some(&package.dir))? {
        return Err(Error::Usage(format!(
            "cannot {verb} '{}': {}. It is at {}. Nothing was moved.",
            package.name.as_str(),
            collision_reason(&existing, &package.name),
            existing.dir.display()
        )));
    }
    let parent = destination.parent().ok_or_else(|| {
        Error::State(format!(
            "Package destination {} has no parent directory",
            destination.display()
        ))
    })?;
    std::fs::create_dir_all(parent)?;
    super::rename_no_replace(&package.dir, destination).map_err(|error| {
        if error == rustix::io::Errno::EXIST {
            Error::Usage(format!(
                "cannot {verb} '{}': {} appeared while this command was running. Nothing was \
                 merged or overwritten.",
                package.name.as_str(),
                destination.display()
            ))
        } else {
            Error::Process(format!(
                "could not move {} to {}: {error}. The Package is still where it was, so nothing \
                 the build sees has changed.",
                package.dir.display(),
                destination.display()
            ))
        }
    })?;
    Ok(format!(
        "  from      {}\n  to        {}\n",
        package.dir.display(),
        destination.display()
    ))
}

/// Refuse a Package whose tree is not the one its stamp recorded.
///
/// Two refusals, one reason: `remove` may only delete content that exists somewhere else as well.
/// A tree that has drifted from its stamp holds the operator's own edits, and a tree with no
/// readable stamp cannot be shown to hold anything but them.
fn check_recorded_and_clean(package: &InstalledPackage) -> Result<()> {
    let recorded = package
        .stamp
        .as_ref()
        .filter(|stamp| !stamp.content_identity.is_empty())
        .ok_or_else(|| {
            Error::Usage(format!(
                "cannot remove '{}': it has no readable provenance stamp recording a content \
                 identity, so this command cannot tell installed content from local work. It was \
                 created by hand, predates `lyracore packages add`, or its stamp was edited. \
                 Delete it by hand if you are sure:\n      rm -rf -- {}\nNothing was deleted.",
                package.name.as_str(),
                shell_quote(&package.dir)
            ))
        })?;
    let current = stamp::content_identity(&package.dir)?;
    if current != recorded.content_identity {
        return Err(Error::Usage(format!(
            "cannot remove '{}': the folder no longer matches what was installed (stamp {}, on \
             disk {current}). Those local changes exist only here, and this command cannot get \
             them back. Copy them somewhere outside the checkout first, then remove it. Nothing \
             was deleted.",
            package.name.as_str(),
            recorded.content_identity
        )));
    }
    Ok(())
}

/// What still holds a copy of a Package about to be deleted.
///
/// The stamp is the only record of that, and it is the difference between a deletion the operator
/// can undo with one `packages add` and one they cannot undo at all.
fn recovery_note(name: &PackageName, stamp: Option<&stamp::ProvenanceStamp>) -> String {
    match stamp {
        Some(recorded) if recorded.source_kind == SOURCE_LOCAL && !recorded.source.is_empty() => {
            format!(
                "This command does not touch the Package Source it was installed from, so it can \
                 be\ninstalled again with:\n      lyracore packages add {}\n",
                shell_quote(Path::new(&recorded.source))
            )
        }
        Some(recorded) if recorded.source_kind == SOURCE_GIT && !recorded.source.is_empty() => {
            format!(
                "This command does not touch the Git Package Source it was installed from \
                 ({}, revision {}), so it can be\ninstalled again with:\n      lyracore packages \
                 add {}\n",
                recorded.source,
                recorded.revision,
                shell_quote(Path::new(&recorded.source))
            )
        }
        Some(recorded)
            if recorded.source_kind == SOURCE_OFFICIAL && !recorded.source.is_empty() =>
        {
            format!(
                "This command does not touch the Official Package Source it was installed from \
                 ({}, revision {}), so it can be\ninstalled again with:\n      lyracore packages \
                 add {}\n",
                recorded.source,
                recorded.revision,
                name.as_str()
            )
        }
        // A scaffold, or a stamp that records no usable source: nothing outside this checkout is
        // known to hold the folder.
        _ => "Nothing outside this checkout is recorded as holding a copy of this Package. \
              Deleting it is final.\n"
            .to_string(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::stamp::ProvenanceStamp;
    use super::*;
    use crate::cmd::packages::tests::{candidate, checkout, Answer};
    use crate::cmd::packages::{add, inventory};
    use crate::http::fake::FakeHttp;
    use crate::proc::fake::FakeStack;
    use crate::state::ProcessRecord;
    use tempfile::TempDir;

    /// `disable` where it must not reach a Realm, build anything or ask.
    pub(crate) fn disable_without_realm(project: &ProjectLayout, name: &str) -> Result<()> {
        let stack = FakeStack::new();
        let http = FakeHttp::failing("no Realm is needed");
        let realm = Realm {
            runner: &stack.runner(),
            inspector: &stack.inspector(),
            http: &http,
            prompt: &Answer("no"),
        };
        let result = disable(project, &realm, name, false);
        assert!(http.requests().is_empty() && stack.rendered().is_empty());
        result
    }

    /// Records a Host that this folder started.
    pub(crate) fn record_host(project: &ProjectLayout) {
        RuntimeState {
            native_runtime: true,
            spacetime: Some(ProcessRecord {
                pid: 42,
                identity: "native host".to_string(),
            }),
            ..Default::default()
        }
        .save(&project.state_file())
        .unwrap();
    }

    #[test]
    fn disabling_a_data_package_of_a_realm_with_data_only_moves_the_folder() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = project.packages_dir().join("greeter/data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("sample.json"), "{}").unwrap();
        std::fs::create_dir_all(project.data_dir()).unwrap();
        record_host(&project);

        disable_without_realm(&project, "greeter").unwrap();

        assert!(!data.exists());
        assert!(project
            .packages_disabled_dir()
            .join("greeter/data/sample.json")
            .is_file());
    }

    /// Install `name` from a folder outside the checkout, the way an operator would, so every
    /// lifecycle test starts from a real stamped Package rather than a hand-built directory.
    pub(crate) fn installed(tmp: &TempDir, project: &ProjectLayout, name: &str) {
        let source = candidate(tmp, name);
        add(
            project,
            &FakeStack::new().runner(),
            &Answer("yes"),
            source.to_str().unwrap(),
            true,
        )
        .unwrap();
    }

    #[test]
    fn disabling_moves_the_folder_out_of_the_build_and_enabling_moves_it_back() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        installed(&tmp, &project, "greeter");
        let enabled = project.packages_dir().join("greeter");
        let disabled = project.packages_disabled_dir().join("greeter");

        disable_without_realm(&project, "greeter").unwrap();

        assert!(!enabled.exists(), "the build must not still see it");
        assert!(disabled.join("src/mod.rs").is_file());
        assert_eq!(
            inventory(&project).unwrap()[0].state,
            PackageState::Disabled
        );

        enable(&project, "greeter").unwrap();

        assert!(enabled.join("src/mod.rs").is_file());
        assert!(!disabled.exists());
        assert_eq!(inventory(&project).unwrap()[0].state, PackageState::Enabled);
    }

    #[test]
    fn a_move_carries_the_provenance_stamp_and_the_content_with_it() {
        // The stamp lives inside the folder for exactly this reason. If a move rewrote or dropped
        // it, a re-enabled Package would report itself as unrecorded or as locally drifted.
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        installed(&tmp, &project, "greeter");
        let before = ProvenanceStamp::read(&project.packages_dir().join("greeter")).unwrap();

        disable_without_realm(&project, "greeter").unwrap();
        let disabled = project.packages_disabled_dir().join("greeter");
        assert_eq!(ProvenanceStamp::read(&disabled), Some(before.clone()));
        assert_eq!(
            stamp::content_identity(&disabled).unwrap(),
            before.content_identity,
            "a disabled Package must not read as locally drifted"
        );

        enable(&project, "greeter").unwrap();
        let enabled = project.packages_dir().join("greeter");
        assert_eq!(ProvenanceStamp::read(&enabled), Some(before.clone()));
        assert_eq!(
            stamp::content_identity(&enabled).unwrap(),
            before.content_identity
        );
    }

    #[test]
    fn enabling_a_name_the_enabled_inventory_folds_onto_moves_nothing() {
        // `packages/foo-bar` and a disabled `foo_bar` both generate `pkg_foo_bar`. The destination
        // paths differ, so only the fold check catches this.
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        std::fs::create_dir_all(project.packages_dir().join("foo-bar/src")).unwrap();
        let disabled = project.packages_disabled_dir().join("foo_bar");
        std::fs::create_dir_all(disabled.join("src")).unwrap();

        let error = enable(&project, "foo_bar").unwrap_err();

        assert_eq!(error.exit_code(), crate::error::EXIT_USAGE, "{error}");
        assert!(error.to_string().contains("pkg_foo_bar"), "{error}");
        assert!(disabled.is_dir(), "nothing may move: {error}");
        assert!(!project.packages_dir().join("foo_bar").exists(), "{error}");
    }

    #[test]
    fn a_package_that_is_already_in_the_destination_state_is_refused() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        installed(&tmp, &project, "greeter");

        let error = enable(&project, "greeter").unwrap_err();
        assert!(error.to_string().contains("already enabled"), "{error}");

        disable_without_realm(&project, "greeter").unwrap();
        let error = disable_without_realm(&project, "greeter").unwrap_err();
        assert!(error.to_string().contains("already disabled"), "{error}");
    }

    #[test]
    fn an_unknown_name_names_the_folded_near_miss_rather_than_acting_on_it() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        installed(&tmp, &project, "greeter");

        let error = disable_without_realm(&project, "absent").unwrap_err();
        assert!(error.to_string().contains("packages list"), "{error}");

        std::fs::rename(
            project.packages_dir().join("greeter"),
            project.packages_dir().join("my-package"),
        )
        .unwrap();
        let error = disable_without_realm(&project, "my_package").unwrap_err();
        assert!(error.to_string().contains("'my-package'"), "{error}");
        assert!(
            project.packages_dir().join("my-package").is_dir(),
            "the near miss must not be moved: {error}"
        );
    }

    #[test]
    fn a_custom_release_keeps_the_package_that_it_has_built_in() {
        use crate::release::tests::{manifest, release};
        let tmp = TempDir::new().unwrap();
        let mut manifest = manifest();
        manifest.packages = vec!["greeter".into()];
        let release = release(&tmp.path().join("release"), &manifest);
        let folder = crate::cmd::init::run(&tmp.path().join("realm"), Some(&release)).unwrap();
        let project = ProjectLayout::from_project_folder(&folder, release).unwrap();
        for folder in ["greeter/src", "scripts/data"] {
            std::fs::create_dir_all(project.packages_dir().join(folder)).unwrap();
        }
        let rust = project.packages_dir().join("greeter/src/mod.rs");
        std::fs::write(&rust, "pub fn install() {}\n").unwrap();
        record_host(&project);

        let error = disable_without_realm(&project, "greeter")
            .unwrap_err()
            .to_string();

        assert!(error.contains("cannot take over a Realm"), "{error}");
        assert!(rust.is_file());
        disable_without_realm(&project, "scripts").unwrap();
        assert!(project.packages_disabled_dir().join("scripts").is_dir());
    }

    #[test]
    fn a_compiled_package_of_a_realm_that_does_not_run_stays_whole() {
        for started in [true, false] {
            let tmp = TempDir::new().unwrap();
            let project = checkout(&tmp);
            installed(&tmp, &project, "greeter");
            let rust = project.packages_dir().join("greeter/src/mod.rs");
            std::fs::write(&rust, "pub fn install() {}\n").unwrap();
            if started {
                record_host(&project);
            } else {
                std::fs::create_dir_all(project.data_dir()).unwrap();
            }

            let error = disable_without_realm(&project, "greeter")
                .unwrap_err()
                .to_string();

            assert!(error.contains("The Realm has data"), "{error}");
            assert!(rust.is_file());
            // The command for a Package that was never published moves the folder.
            let (_, command) = error.rsplit_once(":\n").unwrap();
            let mut shell = std::process::Command::new("sh");
            assert!(shell.args(["-c", command]).status().unwrap().success());
            assert_eq!(
                inventory(&project).unwrap()[0].state,
                PackageState::Disabled
            );
        }
    }

    #[test]
    fn removing_deletes_a_confirmed_disabled_package_and_nothing_else() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        installed(&tmp, &project, "greeter");
        installed(&tmp, &project, "keeper");
        let source = tmp.path().join("sources/greeter");
        disable_without_realm(&project, "greeter").unwrap();

        remove(&project, &Answer("yes"), "greeter", false).unwrap();

        assert!(!project.packages_disabled_dir().join("greeter").exists());
        assert!(
            project.packages_dir().join("keeper/src/mod.rs").is_file(),
            "removing one Package must not touch another"
        );
        assert!(
            source.join("src/mod.rs").is_file(),
            "the Package Source is not this command's to delete"
        );
    }

    #[test]
    fn removing_an_enabled_package_is_refused_and_points_at_disable() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        installed(&tmp, &project, "greeter");

        let error = remove(&project, &Answer("yes"), "greeter", true).unwrap_err();

        assert_eq!(error.exit_code(), crate::error::EXIT_USAGE, "{error}");
        assert!(
            error.to_string().contains("packages disable greeter"),
            "{error}"
        );
        assert!(project.packages_dir().join("greeter").is_dir(), "{error}");
    }

    #[test]
    fn removing_a_locally_changed_package_is_refused_before_the_question_is_asked() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        installed(&tmp, &project, "greeter");
        disable_without_realm(&project, "greeter").unwrap();
        let disabled = project.packages_disabled_dir().join("greeter");
        std::fs::write(disabled.join("src/mod.rs"), "// hours of local work\n").unwrap();

        // `--yes`, so a refusal cannot be the prompt's doing: the drift check is what stops it.
        let error = remove(&project, &Answer("yes"), "greeter", true).unwrap_err();

        assert_eq!(error.exit_code(), crate::error::EXIT_USAGE, "{error}");
        assert!(error.to_string().contains("no longer matches"), "{error}");
        assert!(disabled.join("src/mod.rs").is_file(), "{error}");
    }

    #[test]
    fn removing_a_package_with_no_recorded_identity_is_refused() {
        // A folder somebody dropped into the inventory by hand: nothing says which of its bytes
        // were ever installed from anywhere, so all of them have to be treated as local work.
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let handmade = project.packages_disabled_dir().join("handmade");
        std::fs::create_dir_all(handmade.join("src")).unwrap();
        std::fs::write(handmade.join("src/mod.rs"), "pub fn helper() {}\n").unwrap();

        let error = remove(&project, &Answer("yes"), "handmade", true).unwrap_err();

        assert!(error.to_string().contains("provenance stamp"), "{error}");
        assert!(
            error.to_string().contains(&shell_quote(&handmade)),
            "the by-hand remedy must name the exact path: {error}"
        );
        assert!(handmade.join("src/mod.rs").is_file(), "{error}");
    }

    #[test]
    fn an_answer_other_than_yes_deletes_nothing() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        installed(&tmp, &project, "greeter");
        disable_without_realm(&project, "greeter").unwrap();
        let disabled = project.packages_disabled_dir().join("greeter");

        let error = remove(&project, &Answer("no"), "greeter", false).unwrap_err();

        assert_eq!(error.exit_code(), crate::error::EXIT_USAGE, "{error}");
        assert!(error.to_string().contains("Nothing was deleted"), "{error}");
        assert!(disabled.join("src/mod.rs").is_file(), "{error}");
    }

    #[test]
    fn recovery_note_names_the_local_folder_unchanged() {
        let local = ProvenanceStamp::local(Path::new("/home/dev/src/greeter"), String::new(), 0);
        assert_eq!(
            recovery_note(&PackageName::parse("greeter").unwrap(), Some(&local)),
            "This command does not touch the Package Source it was installed from, so it can \
             be\ninstalled again with:\n      lyracore packages add '/home/dev/src/greeter'\n"
        );
    }

    #[test]
    fn recovery_note_names_the_git_package_source_and_recorded_revision() {
        let git = ProvenanceStamp::git(
            "https://example.test/greeter.git",
            "1a2b3c4d5e6f".to_string(),
            String::new(),
            0,
        );
        let note = recovery_note(&PackageName::parse("greeter").unwrap(), Some(&git));

        assert!(note.contains("Git Package Source"), "{note}");
        assert!(note.contains("https://example.test/greeter.git"), "{note}");
        assert!(note.contains("revision 1a2b3c4d5e6f"), "{note}");
        assert!(
            note.contains("lyracore packages add 'https://example.test/greeter.git'"),
            "{note}"
        );
    }

    #[test]
    fn recovery_note_names_the_official_package_source_and_bare_package_name() {
        let official = ProvenanceStamp::official(
            "https://github.com/LyraCoreProject/packages",
            "1a2b3c4d5e6f".to_string(),
            String::new(),
            0,
        );
        let note = recovery_note(&PackageName::parse("greeter").unwrap(), Some(&official));

        assert!(note.contains("Official Package Source"), "{note}");
        assert!(
            note.contains("https://github.com/LyraCoreProject/packages"),
            "{note}"
        );
        assert!(note.contains("revision 1a2b3c4d5e6f"), "{note}");
        assert!(note.contains("lyracore packages add greeter"), "{note}");
    }

    #[test]
    fn recovery_note_is_final_for_missing_or_unknown_package_sources() {
        let missing_kind = ProvenanceStamp {
            source: "somewhere".to_string(),
            ..Default::default()
        };
        let unknown = ProvenanceStamp {
            source_kind: "unknown".to_string(),
            source: "somewhere".to_string(),
            ..Default::default()
        };

        // A scaffold was copied out of this checkout and renamed. Re-adding it would not bring
        // back the Package that is being deleted.
        let scaffold =
            ProvenanceStamp::scaffolded("example-script", "abcdef".to_string(), String::new(), 0);
        let name = PackageName::parse("greeter").unwrap();
        assert!(recovery_note(&name, Some(&scaffold)).contains("final"));
        assert!(recovery_note(&name, Some(&missing_kind)).contains("final"));
        assert!(recovery_note(&name, Some(&unknown)).contains("final"));
        assert!(recovery_note(&name, None).contains("final"));
    }

    #[test]
    fn no_lifecycle_verb_publishes_or_synchronizes_a_client() {
        // The whole surface, driven end to end: every remaining step is PRINTED, never run.
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let stack = FakeStack::new();
        let source = candidate(&tmp, "greeter");
        add(
            &project,
            &stack.runner(),
            &Answer("yes"),
            source.to_str().unwrap(),
            true,
        )
        .unwrap();
        let calls_after_add = stack.rendered().len();

        disable_without_realm(&project, "greeter").unwrap();
        enable(&project, "greeter").unwrap();
        disable_without_realm(&project, "greeter").unwrap();
        remove(&project, &Answer("yes"), "greeter", true).unwrap();

        assert_eq!(
            stack.rendered().len(),
            calls_after_add,
            "a lifecycle verb ran a process: {:?}",
            stack.rendered()
        );
    }
}
