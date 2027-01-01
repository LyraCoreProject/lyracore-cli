//! Checks the Host again before each send of the Operator's token.
use crate::cmd::{editor, import, publish};
use crate::http::HttpClient;
use crate::proc::{CommandSpec, LoggedChild, ProcessInspector, ProcessRunner};
use crate::project::ProjectLayout;
use crate::{Error, Result};
use std::path::Path;

/// A command can build, download or ask a question for minutes after its own check. Another program
/// can take the port in that time.
pub struct OwnHost<'a, T> {
    pub inner: &'a T,
    pub inspector: &'a dyn ProcessInspector,
    pub project: &'a dyn Fn() -> Result<ProjectLayout>,
    /// For `publish --server`, whose Operator names the node.
    pub any_port: bool,
}

impl<T> OwnHost<'_, T> {
    fn check(&self, server: Option<&str>) -> Result<()> {
        let project = (self.project)()?;
        let own = project.stdb_uri();
        let server = server.unwrap_or(&own);
        // The port in `project.json` can change after the command chose its address.
        if !self.any_port && server != own {
            return Err(Error::Usage(format!(
                "this command started with {server}, but the project now uses {own}. Run it again"
            )));
        }
        publish::require_own_realm(&project, self.inspector, server)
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
    fn get_json(&self, url: &str, bearer: &str) -> Result<String> {
        self.check(Some(server_of(url)))?;
        self.inner.get_json(url, bearer)
    }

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
    fn spawn_piped(&self, cmd: &CommandSpec) -> Result<std::process::Child> {
        self.check_command(cmd)?;
        self.inner.spawn_piped(cmd)
    }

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

    fn run_streaming_stderr(&self, cmd: &CommandSpec) -> Result<String> {
        self.check_command(cmd)?;
        self.inner.run_streaming_stderr(cmd)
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
    fn a_host_without_a_record_must_run_as_this_user() {
        let tmp = tempfile::TempDir::new().unwrap();
        let find = || ProjectLayout::from_root(tmp.path());
        let project = native_project(tmp.path());
        let command = import::sql_command(&project, "lyracore", "SELECT 1");
        let port = project.http_port;
        for (stack, allowed) in [
            (FakeStack::new().with_port(port), true),
            (FakeStack::new().with_port(port).of_another_user(), false),
            (FakeStack::new(), false),
        ] {
            let runner = OwnHost {
                inner: &stack.runner(),
                inspector: &stack.inspector(),
                project: &find,
                any_port: false,
            };
            assert_eq!(runner.run_and_wait(&command).is_ok(), allowed);
            assert_eq!(stack.calls().is_empty(), !allowed);
        }
    }

    fn native_project(root: &Path) -> ProjectLayout {
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        ProjectLayout::native_rules_for_test(root);
        let project = ProjectLayout::from_root(root).unwrap();
        project.ensure_dirs().unwrap();
        std::fs::write(project.native_cli_config(), "spacetimedb_token = 'fixture'").unwrap();
        project
    }

    #[test]
    fn nothing_that_carries_the_token_goes_to_a_port_the_host_lost() {
        let tmp = tempfile::TempDir::new().unwrap();
        let project = native_project(tmp.path());
        let mut state = RuntimeState::load(&project.state_file()).unwrap();
        state.native_runtime = true;
        state.spacetime = Some(ProcessRecord {
            pid: 42,
            identity: "host".into(),
        });
        state.save(&project.state_file()).unwrap();
        let find = || ProjectLayout::from_root(tmp.path());

        let with_token = [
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
                any_port: false,
            };
            for command in &with_token {
                let log = tmp.path().join("log");
                let sent = [
                    runner.run_and_wait(command).is_ok(),
                    runner.run_capturing_stderr(command).is_ok(),
                    runner.run_with_secret_stdin(command, b"").is_ok(),
                    runner.run_streaming(command).is_ok(),
                    runner
                        .run_streaming_observing_stderr(command, &mut |_| ())
                        .is_ok(),
                    runner.spawn_logged(command, &log).is_ok(),
                    runner.spawn_piped(command).is_ok(),
                ];
                assert_eq!(sent, [holds_port; 7], "{}", command.render());
            }
            assert_eq!(stack.calls().is_empty(), !holds_port);
            runner.run_and_wait(&CommandSpec::new("cargo")).unwrap();

            let http = OwnHost {
                inner: &FakeHttp::new(),
                inspector: &inspector,
                project: &find,
                any_port: false,
            };
            assert_eq!(http.post_json(&url, Some("t"), "").is_ok(), holds_port);
            let _ = http.publish_module(&url, "t", b"");
            assert_eq!(http.inner.requests().len(), 2 * usize::from(holds_port));
            http.post_json(&url, None, "").unwrap();

            // Another port is another program, unless the Operator named it.
            let other = "http://127.0.0.1:13000";
            let elsewhere = import::call_command_to(&project, other, "lyracore", "reducer");
            assert!(runner.run_and_wait(&elsewhere).is_err());
            assert!(http
                .post_json(&format!("{other}/v1/x"), Some("t"), "")
                .is_err());
            let named = OwnHost {
                any_port: true,
                ..runner
            };
            named.run_and_wait(&elsewhere).unwrap();
        }
    }
}
