//! Package Teardown: how `packages disable` takes a Package with Rust out of a running Realm.
//!
//! A publish removes a table only while it is empty, and `teardown_package` empties the tables of a
//! Package on one Shard. Nothing brings those rows back. So everything that can refuse comes first: the
//! build without the Package, and the Host's plan for these rules on every Shard.

use super::{confirm, shard_list, PackageName};
use crate::cmd::dev::{call_as_operator, query_as_operator};
use crate::cmd::import::Prompt;
use crate::cmd::{preflight, publish};
use crate::http::HttpClient;
use crate::proc::{ProcessInspector, ProcessRunner};
use crate::project::ProjectLayout;
use crate::rules;
use crate::token::Credential;
use crate::{Error, Result};

/// Stops a Package on one Shard and empties its tables. A second call changes nothing.
const REDUCER: &str = "teardown_package";
/// The reducer's answer if the rules of a Shard do not contain the Package.
const NOT_THERE: &str = "is not a Package this build compiles";
/// How far each delivery stream of the outbox tables is.
const STREAMS: &str = "SELECT st_table.table_name, st_outbound_stream.next_seq, \
                       st_outbound_stream.ack_prefix FROM st_outbound_stream JOIN st_table \
                       ON st_outbound_stream.outbox_table_id = st_table.table_id";

/// What `disable` needs to reach the Realm.
pub struct Realm<'a> {
    pub runner: &'a dyn ProcessRunner,
    pub inspector: &'a dyn ProcessInspector,
    pub http: &'a dyn HttpClient,
    pub prompt: &'a dyn Prompt,
}

/// Empties the Package on every Shard, after the operator saw what goes, and returns these Shards. The
/// build must not see the folder of the Package any more. `tables` are the ones that the folder declares.
pub(super) fn run(
    project: &ProjectLayout,
    realm: &Realm,
    name: &PackageName,
    tables: &[String],
    yes: bool,
) -> Result<Vec<String>> {
    let credential = crate::token::native_owner(project)?;
    let server = project.stdb_uri();
    let own_host = || publish::require_native_host(project, realm.inspector, &server);
    let messages = |shard: &str| no_open_message(project, realm, &credential, name, tables, shard);
    let mut published = rules::databases(project, &server)?;
    if published.is_empty() {
        published.push(ProjectLayout::DATABASE.to_owned());
    }
    let mut shards = Vec::new();
    for shard in published {
        match messages(&shard) {
            // The record of the publishes keeps a database that was deleted since.
            Err(Error::Http(reason)) if reason.contains("answered HTTP 404") => {}
            answer => {
                answer?;
                shards.push(shard);
            }
        }
    }

    preflight::run(project, realm.runner)?;
    let digest = rules::prepare(project, realm.runner)?;
    let mut rows = String::new();
    for shard in &shards {
        own_host()?;
        let full = rules::tables_with_rows(project, realm.http, &server, shard, &digest)?;
        if let Some((table, _)) = full.iter().find(|(table, _)| !declares(tables, table)) {
            return Err(Error::Usage(format!(
                "the rules of this checkout also lack the table {table}, which has rows on '{shard}' and \
                 is not a table of '{0}'. A publish would refuse them after the teardown of '{0}' too. Bring \
                 that table back first: enable the Package that declares it, or restore its source.",
                name.as_str()
            )));
        }
        let full: Vec<_> = full
            .iter()
            .map(|(table, rows)| format!("{table} ({rows})"))
            .collect();
        let full = if full.is_empty() {
            "no rows".into()
        } else {
            full.join(", ")
        };
        rows.push_str(&format!("  {shard:<24} {full}\n"));
    }

    println!();
    print!("{}", notice(name, tables, &rows));
    confirm(
        realm.prompt,
        &format!(
            "Delete these rows and take '{}' out of the build?",
            name.as_str()
        ),
        "No row was deleted.",
        yes,
    )?;
    // The Package could send one during the build and the question.
    for shard in &shards {
        messages(shard)?;
    }

    // The second pass catches a Character that came from a Shard behind the first pass.
    let mut emptied = Vec::new();
    for pass in 0..2 {
        for shard in &shards {
            own_host()?;
            let arguments = [name.as_str().into()];
            match call_as_operator(project, realm.http, &credential, shard, REDUCER, &arguments) {
                Ok(_) if pass == 0 => emptied.push(shard.clone()),
                Ok(_) => {}
                Err(error) if error.to_string().contains(NOT_THERE) => {}
                Err(error) => return Err(stopped(name, shard, &emptied, &error)),
            }
        }
    }
    Ok(emptied)
}

/// Whether the folder declares a table that the Host names. The Host writes `pkg_demo2_log` as
/// `pkg_demo_2_log`.
fn declares(tables: &[String], stored: &str) -> bool {
    let letters = |name: &str| name.replace('_', "").to_lowercase();
    tables.iter().any(|table| letters(table) == letters(stored))
}

/// Refuses while an outbox table of the Package has a message without an answer. The Host would look for
/// the removed table at its next start, and then deliver nothing from any outbox of the Shard.
fn no_open_message(
    project: &ProjectLayout,
    realm: &Realm,
    credential: &Credential,
    name: &PackageName,
    tables: &[String],
    shard: &str,
) -> Result<()> {
    publish::require_native_host(project, realm.inspector, &project.stdb_uri())?;
    let streams: Vec<(String, u64, u64)> =
        query_as_operator(project, realm.http, credential, shard, STREAMS)?;
    for (table, next, answered) in streams {
        let open = next.saturating_sub(answered + 1);
        if open > 0 && declares(tables, &table) {
            return Err(Error::Usage(format!(
                "'{}' waits for the answer to {open} message(s) from its table {table} on '{shard}'. \
                 Without that table, the Host would stop every outbox of '{shard}' at its next start. No \
                 row was deleted. Run this command again when the answers are there.",
                name.as_str()
            )));
        }
    }
    Ok(())
}

/// What goes, printed before the question that allows it.
fn notice(name: &PackageName, tables: &[String], rows: &str) -> String {
    let name = name.as_str();
    let tables = if tables.is_empty() {
        "It has no tables.".into()
    } else {
        format!(
            "The next publish removes its tables: {}.",
            tables.join(", ")
        )
    };
    format!(
        "Package Teardown stops '{name}' and deletes these rows for good:\n{rows}{tables}\nIts Package \
         Config goes too. Its Characters go offline and stay as Dormant Characters.\n"
    )
}

/// The Shards do not share a transaction, so a refusal of a later one leaves the first ones empty.
fn stopped(name: &PackageName, shard: &str, emptied: &[String], error: &Error) -> Error {
    let name = name.as_str();
    let state = if matches!(error, Error::NoAnswer(_)) {
        format!("The rows of '{name}' can be gone there, and on every Shard before it.")
    } else if emptied.is_empty() {
        "No Shard has lost a row.".into()
    } else {
        format!(
            "'{name}' is already stopped, and its rows are gone, on: {}. It stays stopped there until a \
             publish without it.",
            shard_list(emptied)
        )
    };
    Error::Process(format!(
        "{error}\n  Package Teardown stopped at '{shard}'. {state}\n  Remove the cause, then run `lyracore \
         packages disable {name}` again. It finishes every Shard."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::packages::lifecycle::tests::{installed, record_host};
    use crate::cmd::packages::lifecycle::{disable, enable};
    use crate::cmd::packages::tests::checkout;
    use crate::proc::fake::FakeStack;
    use std::cell::{Cell, RefCell};
    use tempfile::TempDir;

    const SHARDS: [&str; 2] = ["lyracore", "lyracore-kalimdor"];
    const FULL: [(&str, u64); 1] = [("pkg_greeter_log", 12)];

    type Rows = [Vec<(&'static str, u64)>; 2];

    /// Two Shards that answer as the Host does, and the operator who sees them.
    struct Shards {
        rows: RefCell<Rows>,
        /// The rows when `disable` started.
        before: RefCell<Rows>,
        streams: Cell<&'static str>,
        /// Every publish without the Package gets this answer, whatever the tables hold.
        misfit: Cell<Option<&'static str>>,
        /// `teardown_package` answers this on the second Shard.
        busy: Cell<Option<&'static str>>,
        answer: &'static str,
        calls: RefCell<Vec<String>>,
    }

    impl Shards {
        fn new(answer: &'static str) -> Self {
            Self {
                rows: RefCell::new([FULL.to_vec(), FULL.to_vec()]),
                before: RefCell::default(),
                streams: Cell::new("[]"),
                misfit: Cell::new(None),
                busy: Cell::new(None),
                answer,
                calls: RefCell::new(Vec::new()),
            }
        }

        fn disable(&self, project: &ProjectLayout, stack: &FakeStack) -> Result<()> {
            self.before.replace(self.rows.borrow().clone());
            let realm = Realm {
                runner: &stack.runner(),
                inspector: &stack.inspector(),
                http: self,
                prompt: self,
            };
            disable(project, &realm, "greeter", false)
        }

        fn keeps_its_rows(&self) -> bool {
            *self.rows.borrow() == *self.before.borrow()
        }
    }

    impl Prompt for Shards {
        fn ask(&self, question: &str) -> Result<String> {
            self.calls.borrow_mut().push("question".into());
            assert!(question.contains("Delete these rows"), "{question}");
            assert!(self.keeps_its_rows(), "a row went before the question");
            Ok(self.answer.into())
        }
    }

    impl HttpClient for Shards {
        fn post_json(&self, url: &str, bearer: Option<&str>, body: &str) -> Result<String> {
            assert!(bearer.is_some());
            let refuse = |reason: &str| Err(Error::Http(format!("{url} answered {reason}")));
            let (_, path) = url.split_once("/v1/database/").unwrap();
            let (shard, what) = path.split_once('/').unwrap();
            let Some(index) = SHARDS.iter().position(|known| *known == shard) else {
                return refuse("HTTP 404: no such database");
            };
            let rows = &mut self.rows.borrow_mut()[index];
            if what == "sql" {
                return Ok(format!(r#"[{{"rows":{}}}]"#, self.streams.get()));
            }
            if what.starts_with("pre_publish?") {
                if let Some(reason) = self.misfit.get() {
                    return refuse(&format!("HTTP 400: {reason}"));
                }
                if !rows.is_empty() {
                    let rows: Vec<_> = rows.iter().map(|(t, n)| format!("{t} ({n})")).collect();
                    let rows = rows.join(", ");
                    return refuse(&format!("HTTP 400: {}{rows}", rules::TABLES_WITH_ROWS));
                }
                return Ok(r#"{"AutoMigrate":{"break_clients":false,"token":"plan"}}"#.into());
            }
            assert_eq!(
                (what, body),
                ("call/teardown_package", r#"["greeter"]"#),
                "{url}"
            );
            self.calls.borrow_mut().push(shard.into());
            if let Some(reason) = self.busy.get().filter(|_| index == 1) {
                return refuse(&format!("HTTP 530: {reason}"));
            }
            rows.clear();
            Ok(String::new())
        }

        fn publish_module(&self, url: &str, _: &str, _: &[u8]) -> Result<()> {
            panic!("published to {url}")
        }
    }

    /// A checkout with the Package `greeter`, which a recorded Host runs on both Shards.
    fn realm(tmp: &TempDir) -> (ProjectLayout, FakeStack) {
        let project = checkout(tmp);
        installed(tmp, &project, "greeter");
        ProjectLayout::native_rules_for_test(&project.root);
        crate::token::keep_for_test(&project);
        record_host(&project);
        for shard in SHARDS {
            rules::replacing(&project, &project.stdb_uri(), shard, "old", || Ok(())).unwrap();
        }
        let stack = FakeStack::new()
            .with_process(42, "native host")
            .with_port(3000);
        (project, stack)
    }

    fn is_enabled(project: &ProjectLayout) -> bool {
        let there = |dir: std::path::PathBuf| dir.join("greeter/src/mod.rs").is_file();
        let enabled = there(project.packages_dir());
        assert_ne!(enabled, there(project.packages_disabled_dir()));
        enabled
    }

    #[test]
    fn every_shard_is_emptied_twice_after_one_question() {
        let tmp = TempDir::new().unwrap();
        let (project, stack) = realm(&tmp);
        // A publish named this database, and it is gone.
        let server = project.stdb_uri();
        rules::replacing(&project, &server, "deleted", "old", || Ok(())).unwrap();
        let shards = Shards::new("yes");

        shards.disable(&project, &stack).unwrap();

        let [east, west] = SHARDS;
        assert_eq!(*shards.calls.borrow(), ["question", east, west, east, west]);
        assert_eq!(*shards.rows.borrow(), [vec![], vec![]]);
        assert!(!is_enabled(&project));
    }

    #[test]
    fn nothing_changes_before_every_shard_and_the_operator_agree() {
        type Change = fn(&Shards);
        let cases: [(&str, &'static str, Change); 5] = [
            ("only 'yes' is consent", "no", |_| {}),
            ("a column changed", "yes", |shards| {
                shards.misfit.set(Some("a column changed"));
            }),
            ("lack the table pkg_other", "yes", |shards| {
                shards.misfit.set(Some(
                    "these tables have rows, and the new rules do not declare them: \
                     pkg_greeter_log (12), pkg_other (1)",
                ));
            }),
            (
                "3 message(s) from its table pkg_greeter_log",
                "yes",
                |shards| {
                    shards
                        .streams
                        .set(r#"[["pkg_other",9,1],["pkg_greeter_log",5,1]]"#);
                },
            ),
            ("cannot build", "yes", |_| {}),
        ];
        for (reason, answer, change) in cases {
            let tmp = TempDir::new().unwrap();
            let (project, mut stack) = realm(&tmp);
            if reason == "cannot build" {
                stack = stack.fail_on("cargo build --locked --release --lib", reason);
            }
            let shards = Shards::new(answer);
            change(&shards);

            let error = shards.disable(&project, &stack).unwrap_err().to_string();

            assert!(error.contains(reason), "{error}");
            assert!(shards.keeps_its_rows(), "{reason}");
            assert!(is_enabled(&project), "{reason}");
            let asked = shards.calls.borrow().join(" ");
            assert_eq!(asked, if answer == "no" { "question" } else { "" });
        }
    }

    #[test]
    fn a_refusal_of_the_second_shard_names_the_first_and_another_run_finishes() {
        let tmp = TempDir::new().unwrap();
        let (project, stack) = realm(&tmp);
        let shards = Shards::new("yes");
        shards
            .busy
            .set(Some("Character 7 is crossing between Shards"));

        let error = shards.disable(&project, &stack).unwrap_err().to_string();

        assert!(error.contains("Character 7 is crossing"), "{error}");
        assert!(error.contains("stopped at 'lyracore-kalimdor'"), "{error}");
        assert!(error.contains("rows are gone, on: lyracore."), "{error}");
        assert_eq!(*shards.rows.borrow(), [vec![], FULL.to_vec()]);
        assert!(is_enabled(&project));

        shards.busy.set(None);
        shards.disable(&project, &stack).unwrap();
        assert!(!is_enabled(&project));
    }

    #[test]
    fn only_a_shard_that_answered_is_sure_to_keep_its_rows() {
        let name = PackageName::parse("greeter").unwrap();
        let text = |error: Error| stopped(&name, "lyracore", &[], &error).to_string();
        let kept = "No Shard has lost a row";
        assert!(text(Error::Http("HTTP 530: refused".into())).contains(kept));
        let unknown = text(Error::NoAnswer("request timed out".into()));
        assert!(unknown.contains("can be gone") && !unknown.contains(kept));
    }

    #[test]
    fn a_package_that_no_shard_runs_only_moves() {
        let tmp = TempDir::new().unwrap();
        let (project, stack) = realm(&tmp);
        let shards = Shards::new("yes");
        shards
            .busy
            .set(Some("greeter is not a Package this build compiles"));

        shards.disable(&project, &stack).unwrap();

        assert!(!is_enabled(&project));
        enable(&project, "greeter").unwrap();
    }

    #[test]
    fn the_host_and_the_folder_can_write_a_table_differently() {
        let tables = ["pkg_demo2_log".to_string()];
        assert!(declares(&tables, "pkg_demo_2_log"));
        assert!(!declares(&tables, "pkg_demo_2_logs"));
    }

    #[test]
    fn the_notice_names_the_rows_of_each_shard_and_the_tables() {
        let name = PackageName::parse("greeter").unwrap();
        let tables = ["pkg_greeter_log".to_string(), "pkg_greeter_seen".into()];
        let text = notice(&name, &tables, "  lyracore   pkg_greeter_log (12)\n");
        assert!(text.contains("deletes these rows for good:\n  lyracore   pkg_greeter_log (12)\n"));
        assert!(text.contains("removes its tables: pkg_greeter_log, pkg_greeter_seen."));
    }
}
