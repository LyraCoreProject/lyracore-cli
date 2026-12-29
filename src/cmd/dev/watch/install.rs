use super::*;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::io::Write;

pub(super) fn stage(
    project: &ProjectLayout,
    path: &Path,
    platform: &str,
    build: &serde_json::Value,
) -> Result<String> {
    let root = rules_dir(project);
    crate::project::create_private_dir(&root)?;
    #[cfg(unix)]
    crate::project::restrict_state_dir(&root)?;
    let dir = tempfile::Builder::new()
        .prefix(".stage-")
        .tempdir_in(&root)?;
    #[cfg(unix)]
    crate::project::restrict_state_dir(dir.path())?;
    fs::write(
        dir.path().join("build.json"),
        serde_json::to_vec_pretty(build)?,
    )?;
    let target = dir
        .path()
        .join("rules")
        .with_extension(std::env::consts::DLL_EXTENSION);
    let mut library = File::create(&target)?;
    let mut hash = Sha256::new();
    let mut input = std::io::BufReader::new(File::open(path)?);
    use std::io::BufRead;
    loop {
        let bytes = input.fill_buf()?;
        if bytes.is_empty() {
            break;
        }
        hash.update(bytes);
        library.write_all(bytes)?;
        let count = bytes.len();
        input.consume(count);
    }
    let mut permissions = library.metadata()?.permissions();
    permissions.set_readonly(true);
    library.set_permissions(permissions)?;
    let digest = format!("{:x}", hash.finalize());
    let receipt = json!({"sha256": digest, "abi": 1, "version": "dev", "platform": platform});
    fs::write(dir.path().join("receipt.json"), receipt.to_string())?;
    let destination = root.join(&digest);
    if !destination.exists() {
        library.sync_all()?;
        fs::rename(dir.path(), &destination)?;
    }
    Ok(digest)
}

#[derive(Deserialize, PartialEq, Debug)]
pub(super) struct Host {
    protocol: u32,
    kinds: Vec<String>,
    session: String,
    shard: String,
    generation: u64,
    patch_revision: u64,
    program: String,
    #[serde(default)]
    patch_panicked: bool,
}

impl Host {
    pub(super) fn cleared_after_panic(&self, last: &Self) -> bool {
        self.patch_panicked
            && self.session == last.session
            && self.shard == last.shard
            && self.program == last.program
            && self.generation == last.generation
            && self.patch_revision == last.patch_revision + 1
    }

    pub(super) fn patch_program(&self) -> Option<&str> {
        ["replace", "clear"]
            .iter()
            .all(|kind| self.kinds.iter().any(|k| k == kind))
            .then_some(self.program.as_str())
    }
}

#[derive(Deserialize)]
struct Receipt {
    session: String,
    shard: String,
    request_id: String,
    generation: u64,
    patch_revision: u64,
    program: String,
    source: String,
    artifact: String,
    columns_changed: bool,
    pause_us: u64,
}

pub(super) struct Client<'a> {
    url: String,
    credential: Credential,
    http: &'a dyn HttpClient,
}

impl<'a> Client<'a> {
    pub(super) fn new(
        project: &ProjectLayout,
        inspector: &dyn ProcessInspector,
        http: &'a dyn HttpClient,
    ) -> Result<Self> {
        publish::require_native_host(project, inspector, &project.stdb_uri())?;
        if !RuntimeState::load(&project.state_file())?.native_hot_reload {
            return Err(Error::Usage(
                "dev watch requires Development reload. Run `lyracore dev down` first.".into(),
            ));
        }
        Ok(Self {
            url: format!(
                "{}/v1/database/{}",
                project.stdb_uri(),
                ProjectLayout::DATABASE
            ),
            credential: crate::token::native_owner(project)?,
            http,
        })
    }

    fn endpoint(&self) -> String {
        format!("{}/native/reload", self.url)
    }

    pub(super) fn status(&self) -> Result<Host> {
        let response = self
            .http
            .get_json(&self.endpoint(), self.credential.token())?;
        let host: Host = serde_json::from_str(&response)?;
        if host.protocol != 1 || !host.kinds.iter().any(|kind| kind == "whole") {
            return Err(Error::Process(
                "Native Host lacks whole reload protocol 1. Rebuild the Host.".into(),
            ));
        }
        Ok(host)
    }

    pub(super) fn attach(&self) -> Result<Option<Host>> {
        match self.status() {
            Ok(host) => Ok(Some(host)),
            Err(Error::Http(reason)) if reason.contains("answered HTTP 404") => {
                // A missing route on an older Host must never trigger a publish over a live Shard.
                match self.http.get_json(&self.url, self.credential.token()) {
                    Err(Error::Http(missing)) if missing.contains("answered HTTP 404") => Ok(None),
                    _ => Err(Error::Http(reason)),
                }
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn create(&self, artifact: &str) -> Result<Host> {
        if self.attach()?.is_some() {
            return Err(Error::Process(
                "A Shard appeared during the build. Restart dev watch.".into(),
            ));
        }
        let url = format!(
            "{}?host_type=Native&clear=false&policy=Compatible",
            self.url
        );
        let created = self
            .http
            .publish_module(&url, self.credential.token(), artifact.as_bytes());
        // Creation has no request ID. Never repeat a PUT after a lost reply.
        self.status()
            .map_err(|error| created.err().unwrap_or(error))
    }

    pub(super) fn install(
        &self,
        host: &mut Host,
        kind: &str,
        source: &str,
        artifact: &str,
    ) -> Result<(bool, u64)> {
        let token = self.credential.token();
        let endpoint = self.endpoint();
        let id = format!(
            "{:x}",
            Sha256::digest(format!(
                "{}-{:?}-{source}",
                std::process::id(),
                SystemTime::now()
            ))
        );
        let request = json!({
            "protocol": host.protocol, "shard": host.shard, "session": host.session,
            "generation": host.generation, "patch_revision": host.patch_revision,
            "kind": kind, "request_id": id, "source": source, "artifact": artifact
        });
        let (generation, revision) = if kind == "whole" {
            (host.generation + 1, 0)
        } else {
            (host.generation, host.patch_revision + 1)
        };
        let decode = |body: String| -> Result<Receipt> {
            let reply: Receipt = serde_json::from_str(&body)?;
            if reply.session != host.session
                || reply.shard != host.shard
                || reply.request_id != id
                || reply.generation != generation
                || reply.patch_revision != revision
                || (kind != "whole" && (reply.program != host.program || reply.columns_changed))
                || reply.source != source
                || reply.artifact != artifact
                || reply.program.is_empty()
            {
                return Err(Error::Http("unexpected reload receipt".into()));
            }
            Ok(reply)
        };
        let reply = self
            .http
            .post_json(&endpoint, Some(token), &request.to_string())
            .and_then(decode)
            .or_else(|first| {
                self.http
                    .get_json(&format!("{endpoint}?request_id={id}"), token)
                    .and_then(decode)
                    .map_err(|_| first)
            })?;
        host.generation = reply.generation;
        host.patch_revision = reply.patch_revision;
        host.program = reply.program;
        host.patch_panicked = false;
        Ok((reply.columns_changed, reply.pause_us))
    }
}
