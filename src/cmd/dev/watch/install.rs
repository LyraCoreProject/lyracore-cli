use super::*;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

/// How long the watcher keeps asking a Host that gives no answer.
const PATIENCE: Duration = Duration::from_secs(180);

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
    // A filesystem that can share blocks between files does so here.
    fs::copy(path, &target)?;
    let library = File::open(&target)?;
    let mut hash = Sha256::new();
    std::io::copy(
        &mut std::io::BufReader::with_capacity(1 << 20, &library),
        &mut hash,
    )?;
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
    pub(super) program: String,
    #[serde(default)]
    patch_abi: u32,
}

impl Host {
    pub(super) fn supports_patches(&self) -> bool {
        self.patch_abi == 2
            && ["replace", "clear"]
                .iter()
                .all(|kind| self.kinds.iter().any(|k| k == kind))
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

    /// Asks until the Host answers. Each request goes out on a new connection and may arrive twice: a
    /// GET changes nothing, and the Host installs a request ID once.
    fn ask(&self, request: impl Fn() -> Result<String>) -> Result<String> {
        let start = Instant::now();
        loop {
            match request() {
                Err(Error::NoAnswer(reason)) if start.elapsed() < PATIENCE => {
                    eprintln!("{reason}. Asking the Host again on a new connection.");
                    sleep(POLL);
                }
                answer => return answer,
            }
        }
    }

    fn get(&self, url: &str) -> Result<String> {
        self.ask(|| self.http.get_json(url, self.credential.token()))
    }

    fn endpoint(&self) -> String {
        format!("{}/native/reload", self.url)
    }

    pub(super) fn status(&self) -> Result<Host> {
        let host: Host = serde_json::from_str(&self.get(&self.endpoint())?)?;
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
                match self.get(&self.url) {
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
        let request = request.to_string();
        let answer = self.ask(|| self.http.post_json(&endpoint, Some(token), &request))?;
        let reply: Receipt = serde_json::from_str(&answer)?;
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
        host.generation = reply.generation;
        host.patch_revision = reply.patch_revision;
        host.program = reply.program;
        Ok((reply.columns_changed, reply.pause_us))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{fake::FakeHttp, LoopbackHttpClient};
    use std::io::{BufRead, BufReader, Write};

    #[test]
    fn a_host_that_ignores_a_status_request_is_asked_again_on_a_new_connection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let host = std::thread::spawn(move || {
            let _ignored = listener.accept().unwrap();
            let (mut second, _) = listener.accept().unwrap();
            let mut lines = BufReader::new(second.try_clone().unwrap()).lines();
            while !lines.next().unwrap().unwrap().is_empty() {}
            let body = r#"{"protocol":1,"kinds":["whole"],"session":"s","shard":"s","generation":0,"patch_revision":0,"program":"p"}"#;
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
            second.write_all((head + body).as_bytes()).unwrap();
        });
        let store = tempfile::TempDir::new().unwrap();
        let token = store.path().join("token");
        let client = Client {
            credential: crate::token::retained_or_mint(&FakeHttp::new(), &token, &url).unwrap(),
            url,
            http: &LoopbackHttpClient,
        };
        assert_eq!(client.status().unwrap().program, "p");
        host.join().unwrap();
    }
}
