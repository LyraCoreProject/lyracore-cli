//! Checks the recorded Host again before each send of the Operator's token.
use crate::cmd::{editor, import, publish};
use crate::http::HttpClient;
use crate::proc::{CommandSpec, LoggedChild, ProcessInspector, ProcessRunner};
use crate::project::ProjectLayout;
use crate::Result;
use std::path::Path;

/// A command can build, download or ask a question for minutes after its own check. Another program
/// can take the port in that time.
pub struct OwnHost<'a, T> {
    pub inner: &'a T,
    pub inspector: &'a dyn ProcessInspector,
    pub project: &'a dyn Fn() -> Result<ProjectLayout>,
}

impl<T> OwnHost<'_, T> {
    fn check(&self, server: Option<&str>) -> Result<()> {
        let project = (self.project)()?;
        let own = project.stdb_uri();
        publish::require_native_host(&project, self.inspector, server.unwrap_or(&own))
    }

    fn check_command(&self, command: &CommandSpec) -> Result<()> {
        let args = command.args();
        let gets_token = args.iter().any(|arg| arg == "--config-path")
            || [import::SPACETIME_CONFIG_VAR, editor::TOKEN_FILE_VAR]
                .iter()
                .any(|name| command.env_value(name).is_some());
        if !gets_token {
            return Ok(());
        }
        let server = args
            .iter()
            .position(|arg| arg == "-s" || arg == "--server")
            .and_then(|at| args.get(at + 1));
        self.check(server.map(String::as_str))
    }
}

fn server_of(url: &str) -> &str {
    let path = url.find("/v1/").unwrap_or(url.len());
    &url[..path]
}

impl<T: HttpClient> HttpClient for OwnHost<'_, T> {
    fn post_json(&self, url: &str, bearer: Option<&str>, body: &str) -> Result<String> {
        if bearer.is_some() {
            self.check(Some(server_of(url)))?;
        }
        self.inner.post_json(url, bearer, body)
    }

    fn publish_module(&self, url: &str, bearer: &str, wasm: &[u8]) -> Result<()> {
        self.check(Some(server_of(url)))?;
        self.inner.publish_module(url, bearer, wasm)
    }
}

impl<T: ProcessRunner> ProcessRunner for OwnHost<'_, T> {
    fn run_and_wait(&self, cmd: &CommandSpec) -> Result<String> {
        self.check_command(cmd)?;
        self.inner.run_and_wait(cmd)
    }

    fn run_capturing_stderr(&self, cmd: &CommandSpec) -> Result<String> {
        self.check_command(cmd)?;
        self.inner.run_capturing_stderr(cmd)
    }

    fn run_with_secret_stdin(&self, cmd: &CommandSpec, secret: &[u8]) -> Result<String> {
        self.check_command(cmd)?;
        self.inner.run_with_secret_stdin(cmd, secret)
    }

    fn run_streaming(&self, cmd: &CommandSpec) -> Result<()> {
        self.check_command(cmd)?;
        self.inner.run_streaming(cmd)
    }

    fn run_streaming_observing_stderr(
        &self,
        cmd: &CommandSpec,
        observe: &mut dyn FnMut(&str),
    ) -> Result<()> {
        self.check_command(cmd)?;
        self.inner.run_streaming_observing_stderr(cmd, observe)
    }

    fn spawn_logged(&self, cmd: &CommandSpec, log: &Path) -> Result<LoggedChild> {
        self.check_command(cmd)?;
        self.inner.spawn_logged(cmd, log)
    }

    fn terminate(&self, pid: u32) -> Result<()> {
        self.inner.terminate(pid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::fake::FakeHttp;
    use crate::proc::fake::FakeStack;
    use crate::state::{ProcessRecord, RuntimeState};

    #[test]
    fn nothing_that_carries_the_token_goes_to_a_port_the_host_lost() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::create_dir_all(tmp.path().join("native-host")).unwrap();
        std::fs::write(tmp.path().join("native-host/prepare-host.py"), "").unwrap();
        let project = ProjectLayout::from_root(tmp.path()).unwrap();
        project.ensure_dirs().unwrap();
        std::fs::write(project.native_cli_config(), "spacetimedb_token = 'fixture'").unwrap();
        let mut state = RuntimeState::load(&project.state_file()).unwrap();
        state.native_runtime = true;
        state.spacetime = Some(ProcessRecord {
            pid: 42,
            identity: "host".into(),
        });
        state.save(&project.state_file()).unwrap();
        let find = || ProjectLayout::from_root(tmp.path());

        let with_token = [
            publish::publish_command(&project, "lyracore").unwrap(),
            import::sql_command(&project, "lyracore", "SELECT 1"),
            import::call_command(&project, "lyracore", "reducer"),
            import::importer_command(&project, "lyracore"),
            CommandSpec::new("meld").env(editor::TOKEN_FILE_VAR, "token"),
        ];
        let url = format!("{}/v1/database/lyracore/sql", project.stdb_uri());
        for holds_port in [true, false] {
            let mut stack = FakeStack::new().with_process(42, "host");
            if holds_port {
                stack = stack.with_port(project.http_port);
            }
            let inspector = stack.inspector();
            let runner = OwnHost {
                inner: &stack.runner(),
                inspector: &inspector,
                project: &find,
            };
            for command in &with_token {
                assert_eq!(runner.run_streaming(command).is_ok(), holds_port);
                assert_eq!(runner.run_and_wait(command).is_ok(), holds_port);
            }
            let sent = if holds_port { 2 * with_token.len() } else { 0 };
            assert_eq!(stack.calls().len(), sent);
            runner.run_and_wait(&CommandSpec::new("cargo")).unwrap();

            let http = OwnHost {
                inner: &FakeHttp::new(),
                inspector: &inspector,
                project: &find,
            };
            assert_eq!(http.post_json(&url, Some("t"), "").is_ok(), holds_port);
            assert_eq!(http.inner.requests().len(), usize::from(holds_port));
            http.post_json(&url, None, "").unwrap();
        }
    }
}
