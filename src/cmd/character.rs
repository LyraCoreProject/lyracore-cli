//! `lyracore character gm NAME true|false` — grant or revoke GM level for a character.
//!
//! The server side already exists: `Character.gm_level: u8` and the operator-gated
//! `set_gm_level(character_name, level)` reducer (`module/src/gm.rs`) unlock the full `.commands`
//! dot-command kit at any nonzero level. This is the missing CLI verb — `true` maps to level 3,
//! `false` to level 0.
//!
//! `set_gm_level` is `require_operator`-gated, so the call goes over the SAME bearer-token HTTP path
//! `dev up`'s `claim_operator` uses, never `spacetime call`: the credential that claimed the operator
//! may not be the `spacetime` CLI's own identity.

use crate::cmd::dev::{operator_call_failure, reducer_url};
use crate::http::HttpClient;
use crate::proc::ProcessRunner;
use crate::project::ProjectLayout;
use crate::{Error, Result};

pub fn gm(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    http: &dyn HttpClient,
    name: &str,
    enabled: bool,
) -> Result<()> {
    let level = if enabled { 3 } else { 0 };
    let credential = crate::token::operator(project, runner)?;
    // Serialized rather than concatenated: hand-escaping a character name would be one more place
    // to forget an edge case.
    let arguments = serde_json::to_string(&(name, level))?;

    let shard = ProjectLayout::DATABASE;
    match http.post_json(
        &reducer_url(project, shard, "set_gm_level"),
        Some(credential.token()),
        &arguments,
    ) {
        Ok(_) => {
            println!("✓ set gm_level {level} for '{name}' on {shard}");
            Ok(())
        }
        Err(e) if e.to_string().contains("no player named") => Err(Error::Process(format!(
            "the Realm has no player named '{name}'"
        ))),
        Err(e) => Err(operator_call_failure(project, shard, e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::fake::FakeHttp;
    use crate::proc::fake::FakeStack;
    use tempfile::TempDir;

    fn project(tmp: &TempDir) -> ProjectLayout {
        std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        ProjectLayout::from_root(tmp.path()).unwrap()
    }

    /// A checkout with a persisted coordinator credential, so `resolve_existing` succeeds without
    /// touching the `spacetime` CLI.
    fn with_credential(project: &ProjectLayout) {
        crate::token::resolve_or_mint(
            &FakeStack::new()
                .fail_on("login show", "not logged in")
                .runner(),
            &FakeHttp::new(),
            &project.token_file(),
            "http://127.0.0.1:3000",
        )
        .unwrap();
    }

    #[test]
    fn true_maps_to_level_3_and_false_to_level_0() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        with_credential(&project);

        let http = FakeHttp::new();
        gm(&project, &FakeStack::new().runner(), &http, "Ginger", true).unwrap();
        assert_eq!(http.requests()[0].body, r#"["Ginger",3]"#);

        let http = FakeHttp::new();
        gm(&project, &FakeStack::new().runner(), &http, "Ginger", false).unwrap();
        assert_eq!(http.requests()[0].body, r#"["Ginger",0]"#);
    }

    #[test]
    fn a_name_with_special_characters_is_json_escaped_not_concatenated() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        with_credential(&project);

        let http = FakeHttp::new();
        gm(
            &project,
            &FakeStack::new().runner(),
            &http,
            "Weird\"Name",
            true,
        )
        .unwrap();
        assert_eq!(http.requests()[0].body, r#"["Weird\"Name",3]"#);
    }

    #[test]
    fn a_name_that_the_realm_does_not_have_is_named_in_one_error() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        with_credential(&project);

        let http = FakeHttp::failing("no player named 'Nobody' here");
        let error = gm(&project, &FakeStack::new().runner(), &http, "Nobody", true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("no player named 'Nobody'"), "{error}");
        assert_eq!(http.requests().len(), 1);
    }

    #[test]
    fn operator_not_claimed_is_distinguished_from_a_miss_and_stops_immediately() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        with_credential(&project);

        let http = FakeHttp::failing("operator not claimed");
        let error = gm(&project, &FakeStack::new().runner(), &http, "Ginger", true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("dev up"), "{error}");
        // A refusal that is not a miss must stop the walk rather than trying every shard.
        assert_eq!(http.requests().len(), 1);
    }

    #[test]
    fn operator_only_is_distinguished_from_a_miss_and_names_the_remedy() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        with_credential(&project);

        let http = FakeHttp::failing("operator only");
        let error = gm(&project, &FakeStack::new().runner(), &http, "Ginger", true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("different Operator identity"), "{error}");
        assert!(
            error.contains("Restore the original Operator credential"),
            "{error}"
        );
        assert_eq!(http.requests().len(), 1);
    }

    #[test]
    fn an_unrecognized_failure_gets_an_actionable_hint_and_stops_immediately() {
        // A connection-refused (or any other error this function does not specifically
        // recognise) must not be swallowed into a bare "no player named" retry loop — the
        // operator needs something to check, and the module's own message is kept.
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        with_credential(&project);

        let http = FakeHttp::failing("connection refused");
        let error = gm(&project, &FakeStack::new().runner(), &http, "Ginger", true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("connection refused"), "{error}");
        assert!(error.contains("lyracore dev status"), "{error}");
        assert_eq!(http.requests().len(), 1, "must not try every shard");
    }

    #[test]
    fn the_token_reaches_the_request_as_a_bearer_and_never_as_an_argument() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        with_credential(&project);

        let stack = FakeStack::new();
        let http = FakeHttp::new();
        gm(&project, &stack.runner(), &http, "Ginger", true).unwrap();

        let request = &http.requests()[0];
        assert!(request.bearer.is_some());
        assert!(!request.url.contains(request.bearer.as_deref().unwrap()));
        assert!(!request.body.contains(request.bearer.as_deref().unwrap()));
        for rendered in stack.rendered() {
            assert!(
                !rendered.contains(request.bearer.as_deref().unwrap()),
                "leaked into: {rendered}"
            );
        }
    }

    #[test]
    fn no_credential_at_all_refuses_and_makes_no_request() {
        let tmp = TempDir::new().unwrap();
        let project = project(&tmp);
        let stack = FakeStack::new().fail_on("login show", "You are not logged in");
        let http = FakeHttp::new();

        let error = gm(&project, &stack.runner(), &http, "Ginger", true).unwrap_err();
        assert!(error.to_string().contains("lyracore dev up"), "{error}");
        assert!(http.requests().is_empty());
    }
}
