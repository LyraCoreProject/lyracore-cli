use super::CommandSpec;
use crate::{Error, Result};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
#[cfg(test)]
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{ExitStatus, Stdio};

pub enum LoggedChild {
    Real(std::process::Child),
    #[cfg(test)]
    Fake(u32, super::fake::FakeProcessRunner),
}

impl LoggedChild {
    pub fn id(&self) -> u32 {
        match self {
            Self::Real(child) => child.id(),
            #[cfg(test)]
            Self::Fake(pid, _) => *pid,
        }
    }

    /// Waits for the process to end and says how it ended.
    pub(crate) fn wait(self) -> Result<ExitStatus> {
        match self {
            Self::Real(mut child) => Ok(child.wait()?),
            #[cfg(test)]
            Self::Fake(..) => Ok(ExitStatus::from_raw(9)),
        }
    }

    /// Only an unreaped child still owns its PID. Never signal it after a startup check reaps it.
    pub(crate) fn stop(self, timeout: std::time::Duration) -> Result<Option<ExitStatus>> {
        match self {
            Self::Real(mut child) => stop_child(&mut child, timeout),
            #[cfg(test)]
            Self::Fake(pid, runner) => runner.terminate(pid).map(|()| None),
        }
    }
}

fn stop_child(
    child: &mut std::process::Child,
    timeout: std::time::Duration,
) -> Result<Option<ExitStatus>> {
    use rustix::process::{kill_process, Pid, Signal};
    match child.try_wait() {
        Ok(Some(status)) => return Ok(Some(status)),
        Err(error) if error.raw_os_error() == Some(rustix::io::Errno::CHILD.raw_os_error()) => {
            return Ok(None)
        }
        Err(error) => return Err(error.into()),
        Ok(None) => {}
    }
    // Give the Host its normal opportunity to save before forcing a failed start to end.
    if kill_process(Pid::from_child(child), Signal::TERM).is_ok() {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if let Some(status) = child.try_wait()? {
                return Ok(Some(status));
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    child.kill()?;
    Ok(Some(child.wait()?))
}

pub trait ProcessRunner {
    fn spawn_piped(&self, _cmd: &CommandSpec) -> Result<std::process::Child> {
        Err(Error::Process("this runner cannot start a compiler".into()))
    }

    /// Run to completion, returning stdout.
    fn run_and_wait(&self, cmd: &CommandSpec) -> Result<String>;

    /// Run to completion, returning stdout AND stderr together.
    ///
    /// For `--version` banners only: `rustc` prints its to stdout and `spacetime` prints parts of
    /// its to stderr, so a version gate that read one stream would report "unknown version" for a
    /// perfectly good tool — and the shell preflight this ports (`2>&1`) never had that hazard.
    fn run_capturing_stderr(&self, cmd: &CommandSpec) -> Result<String>;

    /// Run to completion, feeding `secret` to the child's stdin. The secret is never an argument,
    /// never rendered, and never logged.
    fn run_with_secret_stdin(&self, cmd: &CommandSpec, secret: &[u8]) -> Result<String>;

    /// Run to completion with the child's output going straight to this terminal.
    ///
    /// For the long, chatty child (`dev smoke`'s harness run) whose progress is the point:
    /// capturing it would hold every line back until the run ended.
    fn run_streaming(&self, cmd: &CommandSpec) -> Result<()>;

    /// Run to completion, returning stdout while stderr goes straight to this terminal. For Cargo,
    /// which can name its files on stdout and shows its progress on stderr.
    fn run_streaming_stderr(&self, cmd: &CommandSpec) -> Result<String>;

    /// Stream output as usual and let the caller retain selected stderr lines.
    fn run_streaming_observing_stderr(
        &self,
        cmd: &CommandSpec,
        _observe: &mut dyn FnMut(&str),
    ) -> Result<()> {
        self.run_streaming(cmd)
    }

    /// Start a background process with stdout+stderr appended to `log`, retaining ownership during startup.
    fn spawn_logged(&self, cmd: &CommandSpec, log: &Path) -> Result<LoggedChild>;

    /// Ask a process to stop (SIGTERM). Callers MUST validate process identity first.
    fn terminate(&self, pid: u32) -> Result<()>;
}

pub struct RealProcessRunner;

fn relay_stderr(
    mut source: impl BufRead,
    mut terminal: impl Write,
    observe: &mut dyn FnMut(&str),
) -> std::io::Result<()> {
    let mut line = Vec::new();
    while source.read_until(b'\n', &mut line)? != 0 {
        terminal.write_all(&line)?;
        if let Ok(text) = std::str::from_utf8(&line) {
            observe(text.trim_end());
        }
        line.clear();
    }
    Ok(())
}

impl RealProcessRunner {
    fn stream_status(cmd: &CommandSpec, status: std::process::ExitStatus) -> Result<()> {
        if status.success() {
            return Ok(());
        }
        Err(Error::SubprocessFailed {
            command: cmd.render(),
            code: status.code().unwrap_or(1),
            message: "see the output above".to_string(),
        })
    }

    fn finish(cmd: &CommandSpec, output: std::process::Output) -> Result<String> {
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        Err(Error::SubprocessFailed {
            command: cmd.render(),
            code: output.status.code().unwrap_or(1),
            message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        })
    }
}

impl ProcessRunner for RealProcessRunner {
    fn spawn_piped(&self, cmd: &CommandSpec) -> Result<std::process::Child> {
        Ok(cmd
            .build()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?)
    }

    fn run_and_wait(&self, cmd: &CommandSpec) -> Result<String> {
        let output = cmd.build().stdin(Stdio::null()).output()?;
        Self::finish(cmd, output)
    }

    fn run_capturing_stderr(&self, cmd: &CommandSpec) -> Result<String> {
        let output = cmd.build().stdin(Stdio::null()).output()?;
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        if output.status.success() {
            return Ok(text);
        }
        Err(Error::SubprocessFailed {
            command: cmd.render(),
            code: output.status.code().unwrap_or(1),
            message: text.trim().to_string(),
        })
    }

    fn run_with_secret_stdin(&self, cmd: &CommandSpec, secret: &[u8]) -> Result<String> {
        let mut child = cmd
            .build()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        {
            let mut stdin = child.stdin.take().ok_or_else(|| {
                Error::Process("child did not expose a stdin pipe for the password".to_string())
            })?;
            stdin.write_all(secret)?;
            // The reader stops at the newline; dropping the pipe then signals EOF.
            stdin.write_all(b"\n")?;
        }
        let output = child.wait_with_output()?;
        Self::finish(cmd, output)
    }

    fn run_streaming(&self, cmd: &CommandSpec) -> Result<()> {
        // stdin is /dev/null: the harness must never be able to sit waiting on a prompt inside
        // what a contributor started as a one-shot check.
        let status = cmd.build().stdin(Stdio::null()).status()?;
        Self::stream_status(cmd, status)
    }

    fn run_streaming_stderr(&self, cmd: &CommandSpec) -> Result<String> {
        let output = cmd
            .build()
            .stdin(Stdio::null())
            .stderr(Stdio::inherit())
            .output()?;
        Self::stream_status(cmd, output.status)?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn run_streaming_observing_stderr(
        &self,
        cmd: &CommandSpec,
        observe: &mut dyn FnMut(&str),
    ) -> Result<()> {
        let mut child = cmd
            .build()
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let stderr = child.stderr.take().expect("stderr was piped");
        let streamed = relay_stderr(BufReader::new(stderr), std::io::stderr().lock(), observe);
        let status = child.wait()?;
        streamed?;
        Self::stream_status(cmd, status)
    }

    fn spawn_logged(&self, cmd: &CommandSpec, log: &Path) -> Result<LoggedChild> {
        if let Some(parent) = log.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut options = OpenOptions::new();
        // Keep the default file permissions on platforms without Unix modes.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.create(true).append(true).open(log)?;
        let errors = file.try_clone()?;
        let child = cmd
            .build()
            .stdin(Stdio::null())
            .stdout(Stdio::from(file))
            .stderr(Stdio::from(errors))
            .spawn()?;
        Ok(LoggedChild::Real(child))
    }

    fn terminate(&self, pid: u32) -> Result<()> {
        // POSIX `kill` rather than a libc dependency; default signal is TERM.
        let status = std::process::Command::new("kill")
            .arg(pid.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|_| super::inspect::tool_error("kill"))?;
        if status.success() {
            Ok(())
        } else {
            Err(Error::Process(format!("could not signal PID {pid}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_is_forwarded_byte_for_byte_even_for_non_utf8_diagnostics() {
        let input = b"progress\r\nwarning: \xff";
        let mut output = Vec::new();
        let mut found = Vec::new();
        relay_stderr(&input[..], &mut output, &mut |line| {
            found.push(line.to_owned())
        })
        .unwrap();
        assert_eq!(output.as_slice(), input);
        assert_eq!(found, ["progress"]);
    }
}
