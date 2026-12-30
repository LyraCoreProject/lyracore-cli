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
//! `disable` runs Package Teardown first when the project has a Realm: `teardown_package` on every
//! Shard, then once more on each. Teardown deletes the Package's data, so `disable` asks first, the way `remove`
//! does. `enable` destroys nothing and does not ask.
//!
//! The next build has no table of a disabled Package, and the Host refuses rules that remove a table.
//! So `disable` refuses a Package whose tables the Realm has, before it empties them. A Custom Release
//! keeps the rules that it was built with, so `disable` refuses a Package there that they contain.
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
use super::{
    collision, collision_reason, confirm, find, review::TrustReview, shard_list, shell_quote,
    InstalledPackage, PackageName, PackageState,
};
use crate::cmd::dev::{operator_call_failure, query_as_operator, reducer_url};
use crate::cmd::import::Prompt;
use crate::http::HttpClient;
use crate::proc::{ProcessInspector, ProcessRunner};
use crate::project::{Component, ProjectLayout};
use crate::state::RuntimeState;
use crate::{Error, Result};
use std::path::Path;

/// The Module reducer that stops a Package on one Shard. Idempotent.
const TEARDOWN_REDUCER: &str = "teardown_package";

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

/// What `disable` needs to reach the Realm for Package Teardown.
pub struct Realm<'a> {
    pub runner: &'a dyn ProcessRunner,
    pub inspector: &'a dyn ProcessInspector,
    pub http: &'a dyn HttpClient,
    pub prompt: &'a dyn Prompt,
}

/// Move an enabled Package out of `packages/`, so the build stops seeing it. Package Teardown runs
/// on every Shard first for a compiled Package when the project has a Realm.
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
             without its folder. After a Package Teardown, only rules without the Package can start it \
             again. Disable '{0}' in the Source Checkout that builds the Release, and build a new one. \
             Nothing was changed.",
            name.as_str()
        )));
    }
    let compiled = project.release().is_none() && package.dir.join("src/mod.rs").is_file();
    let started = RuntimeState::load(&project.state_file())?
        .record(Component::Spacetime)
        .is_some();
    if compiled && (started || project.has_data()) {
        // The folder can have changed since the publish, so only the Realm knows its tables.
        let tables =
            crate::cmd::publish::require_own_realm(project, realm.inspector, &project.stdb_uri())
                .and_then(|()| tables_of(project, realm, &name))
                .map_err(|error| {
                    Error::Usage(format!(
                "cannot disable '{}', because the tables that it has in the Realm are unknown: \
                 {error}. Nothing was emptied or moved.\n{}",
                name.as_str(),
                by_hand(project, &package)
            ))
                })?;
        if !tables.is_empty() {
            return Err(Error::Usage(format!(
                "cannot disable '{}' yet: the Realm has its table(s) {}, and the Native Host cannot \
                 remove a table from the data of a Realm. Without the Package, every later publish \
                 would fail. Nothing was emptied or moved.",
                name.as_str(),
                tables.join(", ")
            )));
        }
        let shards = [ProjectLayout::DATABASE.to_owned()];
        println!();
        print!("{}", teardown_notice(&name, &shards));
        confirm(
            realm.prompt,
            &format!(
                "Tear down '{}' on every Shard and move it out of the build?",
                name.as_str()
            ),
            "Nothing was torn down or moved.",
            yes,
        )?;
        teardown(project, realm, &package, &shards)?;
    }

    let destination = project.packages_disabled_dir().join(name.as_str());
    let moved = move_package(project, &package, &destination, "disable")?;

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
    println!(
        "re-enable the source with `lyracore packages enable {}`.",
        name.as_str()
    );
    if compiled {
        println!("Re-enabling does not restore data deleted by Package Teardown.");
    } else {
        println!("Disabling only moves the Package folder. Data and scripts already applied to the Realm remain in place.");
    }
    Ok(())
}

/// The tables of the Package that the Realm has. The Module refuses other names for them, but
/// `pkg_a_b_c` can also belong to the Package `a_b`. Then this names one table too many.
fn tables_of(project: &ProjectLayout, realm: &Realm, name: &PackageName) -> Result<Vec<String>> {
    let credential = crate::token::operator(project, realm.runner)?;
    let tables: Vec<(String,)> = query_as_operator(
        project,
        realm.http,
        &credential,
        ProjectLayout::DATABASE,
        "SELECT table_name FROM st_table",
    )?;
    if tables.is_empty() {
        return Err(Error::Http("the Realm names no tables".into()));
    }
    let prefix = format!("pkg_{}_", name.rust_ident());
    let tables = tables.into_iter().map(|(table,)| table);
    Ok(tables.filter(|table| table.starts_with(&prefix)).collect())
}

/// The way out for a Package that the Realm never had.
fn by_hand(project: &ProjectLayout, package: &InstalledPackage) -> String {
    let disabled = project.packages_disabled_dir();
    format!(
        "If you never published this Package, move its folder yourself, because `{}` would publish \
         it:\n      mkdir -p {} && mv {} {}",
        project.start_command(),
        shell_quote(&disabled),
        shell_quote(&package.dir),
        shell_quote(&disabled.join(package.name.as_str())),
    )
}

/// Run `teardown_package` for `package` on every Shard, then once more on each. The second pass
/// catches a Character that crossed into a Shard the first pass had already torn down.
fn teardown(
    project: &ProjectLayout,
    realm: &Realm,
    package: &InstalledPackage,
    shards: &[String],
) -> Result<()> {
    let name = &package.name;
    let credential = crate::token::operator(project, realm.runner)?;
    let arguments = serde_json::to_string(&(name.as_str(),))?;
    for _pass in 0..2 {
        for shard in shards {
            realm
                .http
                .post_json(
                    &reducer_url(project, shard, TEARDOWN_REDUCER),
                    Some(credential.token()),
                    &arguments,
                )
                .map_err(|error| {
                    Error::Process(format!(
                        "{}\n  Package Teardown stopped at {shard}. Nothing was moved. Teardown is \
                         idempotent: fix the cause and re-run `lyracore packages disable {}`.\n{}",
                        operator_call_failure(project, shard, error),
                        name.as_str(),
                        by_hand(project, package)
                    ))
                })?;
        }
    }
    println!("torn down {} on: {}", name.as_str(), shard_list(shards));
    Ok(())
}

/// What Package Teardown will do, printed before the question that allows it.
fn teardown_notice(name: &PackageName, shards: &[String]) -> String {
    format!(
        "Before the move, Package Teardown stops '{}' on {} Shard(s): {}\n  It empties the \
         Package's tables and deletes its Package Config. Its Characters go offline and stay\n  as \
         Dormant Characters. Enabling the Package again starts it with empty tables.\n",
        name.as_str(),
        shards.len(),
        shard_list(shards)
    )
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
        TrustReview::scan(&project.root, &package.dir)?.kinds_summary()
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

    /// `disable` in a checkout with no recorded dev stack, where no teardown runs.
    pub(crate) fn disable_without_stack(project: &ProjectLayout, name: &str) -> Result<()> {
        let stack = FakeStack::new();
        let runner = stack.runner();
        let realm = Realm {
            runner: &runner,
            inspector: &stack.inspector(),
            http: &FakeHttp::failing("no stack is recorded, so nothing may call the Realm"),
            prompt: &Answer("no"),
        };
        disable(project, &realm, name, false)
    }

    /// A running Realm and its Operator.
    fn with_stack(project: &ProjectLayout) -> FakeStack {
        crate::token::keep_for_test(project);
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
        FakeStack::new()
            .with_process(42, "native host")
            .with_port(3000)
    }

    /// The answer of a Realm that has these tables.
    fn tables(names: &[&str]) -> [String; 1] {
        let rows: Vec<_> = names.iter().map(|name| [name]).collect();
        [serde_json::json!([{"schema": {}, "rows": rows}]).to_string()]
    }

    fn teardown_calls(http: &FakeHttp) -> Vec<String> {
        http.requests()
            .into_iter()
            .filter(|request| request.url.ends_with("/call/teardown_package"))
            .map(|request| {
                assert_eq!(request.body, r#"["greeter"]"#);
                assert!(request.bearer.is_some(), "teardown is an Operator call");
                request.url
            })
            .collect()
    }

    #[test]
    fn with_a_running_realm_disable_tears_down_twice_before_the_move() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        installed(&tmp, &project, "greeter");
        let stack = with_stack(&project);
        let runner = stack.runner();
        let http = FakeHttp::answering("/sql", &tables(&["game_config", "pkg_greetings_log"]));
        let realm = Realm {
            runner: &runner,
            inspector: &stack.inspector(),
            http: &http,
            prompt: &Answer("yes"),
        };

        disable(&project, &realm, "greeter", false).unwrap();

        let calls = teardown_calls(&http);
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(calls
            .iter()
            .all(|call| call.contains("/database/lyracore/")));
        assert!(project.packages_disabled_dir().join("greeter").is_dir());
    }

    #[test]
    fn disabling_a_data_package_with_a_running_stack_only_moves_the_folder() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = project.packages_dir().join("greeter/data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("sample.json"), "{}").unwrap();
        let stack = with_stack(&project);
        let http = FakeHttp::failing("data-only disable must not reach the Realm");
        let realm = Realm {
            runner: &stack.runner(),
            inspector: &stack.inspector(),
            http: &http,
            prompt: &Answer("no"),
        };

        disable(&project, &realm, "greeter", false).unwrap();

        assert!(http.requests().is_empty());
        assert!(!data.exists());
        assert!(project
            .packages_disabled_dir()
            .join("greeter/data/sample.json")
            .is_file());
    }

    #[test]
    fn a_refused_teardown_moves_nothing() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        installed(&tmp, &project, "greeter");
        let stack = with_stack(&project);
        let runner = stack.runner();
        let http = FakeHttp::refusing("teardown_package", "Character 7 is crossing between Shards")
            .answer("/sql", &tables(&["game_config"]));
        let realm = Realm {
            runner: &runner,
            inspector: &stack.inspector(),
            http: &http,
            prompt: &Answer("yes"),
        };

        let error = disable(&project, &realm, "greeter", true)
            .unwrap_err()
            .to_string();

        assert!(error.contains("crossing between Shards"), "{error}");
        assert!(error.contains("Nothing was moved"), "{error}");
        assert_eq!(
            teardown_calls(&http).len(),
            1,
            "teardown stops at the first Refusal"
        );
        assert!(project.packages_dir().join("greeter").is_dir());
    }

    #[test]
    fn an_answer_other_than_yes_tears_down_nothing_and_moves_nothing() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        installed(&tmp, &project, "greeter");
        let stack = with_stack(&project);
        let runner = stack.runner();
        let http = FakeHttp::answering("/sql", &tables(&["game_config"]));
        let realm = Realm {
            runner: &runner,
            inspector: &stack.inspector(),
            http: &http,
            prompt: &Answer("no"),
        };

        assert!(disable(&project, &realm, "greeter", false).is_err());

        assert!(teardown_calls(&http).is_empty());
        assert!(project.packages_dir().join("greeter").is_dir());
    }

    /// Install `name` from a folder outside the checkout, the way an operator would, so every
    /// lifecycle test starts from a real stamped Package rather than a hand-built directory.
    fn installed(tmp: &TempDir, project: &ProjectLayout, name: &str) {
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

        disable_without_stack(&project, "greeter").unwrap();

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

        disable_without_stack(&project, "greeter").unwrap();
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

        disable_without_stack(&project, "greeter").unwrap();
        let error = disable_without_stack(&project, "greeter").unwrap_err();
        assert!(error.to_string().contains("already disabled"), "{error}");
    }

    #[test]
    fn an_unknown_name_names_the_folded_near_miss_rather_than_acting_on_it() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        installed(&tmp, &project, "greeter");

        let error = disable_without_stack(&project, "absent").unwrap_err();
        assert!(error.to_string().contains("packages list"), "{error}");

        std::fs::rename(
            project.packages_dir().join("greeter"),
            project.packages_dir().join("my-package"),
        )
        .unwrap();
        let error = disable_without_stack(&project, "my_package").unwrap_err();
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
        let stack = with_stack(&project);
        let http = FakeHttp::new();
        let realm = Realm {
            runner: &stack.runner(),
            inspector: &stack.inspector(),
            http: &http,
            prompt: &Answer("yes"),
        };

        let error = disable(&project, &realm, "greeter", true)
            .unwrap_err()
            .to_string();

        assert!(error.contains("build a new one"), "{error}");
        assert!(http.requests().is_empty(), "{:?}", http.requests());
        assert!(rust.is_file());
        disable(&project, &realm, "scripts", true).unwrap();
        assert!(project.packages_disabled_dir().join("scripts").is_dir());
    }

    #[test]
    fn a_package_stays_whole_when_the_realm_has_its_tables_or_cannot_tell() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        installed(&tmp, &project, "greeter");
        std::fs::create_dir_all(project.data_dir()).unwrap();
        // The tables are gone from the folder, and nobody published that.
        let rust = project.packages_dir().join("greeter/src/mod.rs");
        std::fs::write(&rust, "pub fn install() {}\n").unwrap();
        let refused = |stack: &FakeStack, http: &FakeHttp| {
            let realm = Realm {
                runner: &stack.runner(),
                inspector: &stack.inspector(),
                http,
                prompt: &Answer("yes"),
            };
            let error = disable(&project, &realm, "greeter", true).unwrap_err();
            assert!(teardown_calls(http).is_empty());
            assert!(rust.is_file());
            let error = error.to_string();
            assert!(error.contains("Nothing was emptied or moved"), "{error}");
            error
        };

        let error = refused(&FakeStack::new(), &FakeHttp::new());
        assert!(error.contains("are unknown"), "{error}");
        assert!(error.contains("If you never published"), "{error}");
        let stack = with_stack(&project);
        for http in [
            FakeHttp::refusing("/sql", "the database is closed"),
            FakeHttp::answering("/sql", &tables(&[])),
        ] {
            let error = refused(&stack, &http);
            assert!(error.contains("are unknown"), "{error}");
        }
        let http = FakeHttp::answering("/sql", &tables(&["game_config", "pkg_greeter_log"]));
        let error = refused(&stack, &http);
        assert!(error.contains("pkg_greeter_log"), "{error}");
    }

    #[test]
    fn removing_deletes_a_confirmed_disabled_package_and_nothing_else() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        installed(&tmp, &project, "greeter");
        installed(&tmp, &project, "keeper");
        let source = tmp.path().join("sources/greeter");
        disable_without_stack(&project, "greeter").unwrap();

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
        disable_without_stack(&project, "greeter").unwrap();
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
        disable_without_stack(&project, "greeter").unwrap();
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
        // The whole surface, driven end to end: every remaining step is PRINTED, never run. These
        // commands take no ProcessRunner at all, which is the structural half of that promise;
        // this pins the behavioural half.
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

        disable_without_stack(&project, "greeter").unwrap();
        enable(&project, "greeter").unwrap();
        disable_without_stack(&project, "greeter").unwrap();
        remove(&project, &Answer("yes"), "greeter", true).unwrap();

        assert_eq!(
            stack.rendered().len(),
            calls_after_add,
            "a lifecycle verb ran a process: {:?}",
            stack.rendered()
        );
    }
}
