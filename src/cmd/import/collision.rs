//! First collision rollout for a single-Shard Release import.

use crate::cmd::dev::call_as_operator;
use crate::http::HttpClient;
use crate::proc::ProcessRunner;
use crate::project::ProjectLayout;
use crate::token::Credential;
use crate::{Error, Result};
use std::path::Path;

enum Decision {
    Initial,
    Manual(&'static str),
    PreviouslyDisabled,
}

pub(super) struct Rollout<'a> {
    project: &'a ProjectLayout,
    database: &'a str,
    http: &'a dyn HttpClient,
    credential: &'a Credential,
    call: String,
    decision: Decision,
    active: Vec<u64>,
}

impl<'a> Rollout<'a> {
    pub(super) fn prepare(
        project: &'a ProjectLayout,
        database: &'a str,
        http: &'a dyn HttpClient,
        credential: &'a Credential,
        options: &super::ImportOptions,
    ) -> Result<Option<Self>> {
        fn quoted(path: &Path) -> String {
            format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
        }
        let Some(release) = project
            .release()
            .filter(|_| options.profile_shards.is_empty())
        else {
            return Ok(None);
        };
        let spacetime = release.tools_dir().join("spacetime");
        let call = format!(
            "{} --config-path {} call --server {} {database} --",
            quoted(&spacetime),
            quoted(&project.native_cli_config()),
            project.stdb_uri()
        );
        let mut rollout = Self {
            project,
            database,
            http,
            credential,
            call,
            decision: Decision::PreviouslyDisabled,
            active: Vec::new(),
        };
        // The Module refuses geometry writes while enabled. Stop before begin_world_import
        // clears readiness, and never turn off an Operator's live checks for them.
        let config = rollout.query::<(bool, bool)>(
            "SELECT vmap_enabled, vmap_enable_on_first_approval FROM game_config WHERE id = 0",
        )?;
        rollout.decision = match config.as_slice() {
            [(true, _)] => return Err(Error::Process(format!(
                "Collision is enabled. Before reimporting, schedule maintenance and run {} set_vmap_enabled false", rollout.call
            ))),
            [] | [(false, false)] => Decision::PreviouslyDisabled,
            [(false, true)] if options.no_vmap_approval => Decision::Manual("--no-vmap-approval"),
            [(false, true)] if !rollout.query::<(u64,)>("SELECT id FROM game_vmap_generation")?.is_empty() =>
                Decision::Manual("previous geometry import"),
            [(false, true)] if rollout.has_players()? => Decision::Manual("existing Characters"),
            [(false, true)] => Decision::Initial,
            _ => return Err(Error::Http("unexpected collision configuration".into())),
        };
        Ok(Some(rollout))
    }

    fn query<T: serde::de::DeserializeOwned>(&self, sql: &str) -> Result<Vec<T>> {
        #[derive(serde::Deserialize)]
        struct Reply<T> {
            rows: Vec<T>,
        }

        let url = format!(
            "{}/v1/database/{}/sql",
            self.project.stdb_uri(),
            self.database
        );
        let body = self
            .http
            .post_json(&url, Some(self.credential.token()), sql)?;
        let [reply]: [Reply<T>; 1] = serde_json::from_str(&body)?;
        Ok(reply.rows)
    }

    fn has_players(&self) -> Result<bool> {
        // An older Module seeds Tester. Once played, even this Character requires manual review.
        let counts = self.query::<(u64,)>(
            "SELECT COUNT(*) AS n FROM game_character WHERE guid <> 1 OR name <> 'Tester' \
             OR first_login = false OR online = true OR played_total_secs <> 0",
        )?;
        match counts.as_slice() {
            [(n,)] => Ok(*n != 0),
            _ => Err(Error::Http(
                "missing Character count for collision approval".into(),
            )),
        }
    }

    pub(super) fn geometry_imported(&mut self) -> Result<()> {
        if matches!(self.decision, Decision::PreviouslyDisabled) {
            return Ok(());
        }
        // Capture ACTIVE immediately. The reducer rejects a changed set or pending writes
        // between this point and the end of content verification.
        self.active = self
            .query::<(u64,)>("SELECT id FROM game_vmap_generation WHERE state = 2")?
            .into_iter()
            .map(|(id,)| id)
            .collect();
        self.active.sort_unstable();
        Ok(())
    }

    pub(super) fn finish(self, runner: &dyn ProcessRunner) -> Result<()> {
        let call = &self.call;
        let reason = match self.decision {
            Decision::PreviouslyDisabled => {
                println!("Collision left off (existing setting). After review, enable with {call} set_vmap_enabled true");
                return Ok(());
            }
            _ if self.active.is_empty() => return Err(Error::Process(
                "No active collision generations from this import. Check the collision stage before approval.".into(),
            )),
            Decision::Manual(reason) => Some(reason),
            Decision::Initial if self.has_players()? => Some("existing Characters"),
            Decision::Initial => None,
        };
        let ids = serde_json::json!(self.active);
        if let Some(reason) = reason {
            println!("Collision left off ({reason}). After reviewing the active generations, run {call} approve_initial_vmap_import '{ids}'");
        } else {
            call_as_operator(
                self.project,
                runner,
                self.http,
                self.credential,
                self.database,
                "approve_initial_vmap_import",
                &[ids],
            )
            .map_err(|error| {
                Error::Process(format!(
                    "World verified. Check collision status before retrying approval: {error}"
                ))
            })?;
            println!("Collision enabled. To turn it off, run {call} set_vmap_enabled false");
        }
        Ok(())
    }
}
