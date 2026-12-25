//! Process identity and liveness, portably.
//!
//! A bare PID is not an identity: PIDs are reused, and stopping a recycled one kills a stranger's
//! process. Linux pairs the PID with the boot ID and the start time in clock ticks. Other systems
//! have no `/proc`, so there it is the start time and command name that POSIX `ps` prints.

use crate::{Error, Result};
use std::io::Read;
use std::net::{TcpStream, ToSocketAddrs};
use std::process::{Command, Output};
use std::time::Duration;

/// The portion of an `identity()` string that survives an `exec` in the same process.
///
/// A Linux identity has no command name, so all of it survives. Elsewhere,
/// `identity()` joins `lstart` and `comm` into one whitespace-separated string, with `comm` last
/// (it is a single token — executable names never contain spaces). SpacetimeDB's version-manager
/// shim keeps its PID and start time across the `exec` into the versioned binary, but that `exec`
/// **replaces** `comm` (`spacetime` -> kernel-truncated `spacetimedb-sta`). A caller pinned to the
/// startup window — before the process has settled into whatever it is going to run as — must
/// compare only this prefix, or an ordinary `exec` reads as the process having died (#431).
pub fn start_signature(identity: &str) -> &str {
    identity
        .rsplit_once(' ')
        .map_or(identity, |(start, _comm)| start)
}

const EXACT_PREFIX: &str = "boot:";

/// Whether this identity can belong to only one process, so that a mismatch proves the end of it.
pub fn is_exact(identity: &str) -> bool {
    identity.starts_with(EXACT_PREFIX)
}

pub trait ProcessInspector {
    /// A stable identity for a live PID, or `None` if no such process exists.
    fn identity(&self, pid: u32) -> Result<Option<String>>;

    /// The identity that CLI 0.1.0 recorded: `ps` in this terminal's time zone and language.
    fn legacy_identity(&self, pid: u32) -> Result<Option<String>>;

    /// Reap a child that exited while this CLI was waiting for it to start.
    fn reap_exited(&self, pid: u32) -> bool;

    /// Is something accepting connections on `host:port`? The host matters since `--lan`: a
    /// gateway bound to a LAN address does not answer on loopback.
    fn serving(&self, host: &str, port: u16) -> bool;

    fn world_ready(&self, host: &str, port: u16) -> bool;
}

pub struct RealProcessInspector;

pub(super) fn tool_error(tool: &str) -> Error {
    Error::PrerequisiteMissing(format!(
        "cannot use `{tool}`. Install procps on Debian or Ubuntu, or procps-ng on Fedora."
    ))
}

fn ps(pid: u32) -> Command {
    let mut command = Command::new("ps");
    command.args(["-p", &pid.to_string(), "-o", "lstart=,comm="]);
    command
}

pub fn require_process_tools() -> Result<()> {
    check_tools(Command::output)
}

fn check_tools(run: impl Fn(&mut Command) -> std::io::Result<Output>) -> Result<()> {
    // Probe a known live PID with the exact fields we need. Signal zero sends no signal.
    let pid = std::process::id();
    read_identity(pid, run(&mut ps(pid)))?.ok_or_else(|| tool_error("ps"))?;
    if !run(Command::new("kill").args(["-0", &pid.to_string()]))
        .is_ok_and(|output| output.status.success())
    {
        return Err(tool_error("kill"));
    }
    Ok(())
}

fn read_identity(pid: u32, output: std::io::Result<Output>) -> Result<Option<String>> {
    use rustix::process::{test_kill_process, Pid};
    let output = output.map_err(|_| tool_error("ps"))?;
    let identity = String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    // ps also returns 1 for some errors. Only the kernel can confirm a missing PID.
    if identity.is_empty()
        && output.stderr.is_empty()
        && matches!(output.status.code(), Some(0 | 1))
    {
        if let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) {
            if test_kill_process(pid) == Err(rustix::io::Errno::SRCH) {
                return Ok(None);
            }
        }
    }
    if !output.status.success() || !identity.contains(' ') {
        return Err(tool_error("ps"));
    }
    Ok(Some(identity))
}

#[cfg(target_os = "linux")]
fn current_identity(pid: u32) -> Result<Option<String>> {
    use std::io::ErrorKind;
    // Read first: without a mounted /proc, every process would look gone.
    let path = "/proc/sys/kernel/random/boot_id";
    let boot = std::fs::read_to_string(path)
        .map_err(|error| Error::Process(format!("could not read {path}: {error}")))?;
    let stat = match std::fs::read(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        // `hidepid` hides only the processes of other users.
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::PermissionDenied
            ) || error.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()) =>
        {
            return Ok(None)
        }
        Err(error) => return Err(error.into()),
    };
    let ticks = start_ticks(&String::from_utf8_lossy(&stat)).ok_or_else(|| {
        Error::Process(format!("could not read the start time in /proc/{pid}/stat"))
    })?;
    Ok(Some(format!("{EXACT_PREFIX}{}:{ticks}", boot.trim())))
}

#[cfg(not(target_os = "linux"))]
fn current_identity(pid: u32) -> Result<Option<String>> {
    read_identity(pid, ps(pid).env("TZ", "UTC").env("LC_ALL", "C").output())
}

/// Field 22 of `/proc/<pid>/stat`. Field 2, the command name, can contain spaces and brackets.
#[cfg(target_os = "linux")]
fn start_ticks(stat: &str) -> Option<u64> {
    let (_, after_name) = stat.rsplit_once(')')?;
    after_name.split_whitespace().nth(19)?.parse().ok()
}

impl ProcessInspector for RealProcessInspector {
    fn identity(&self, pid: u32) -> Result<Option<String>> {
        if pid == 0 {
            return Ok(None);
        }
        current_identity(pid)
    }

    fn legacy_identity(&self, pid: u32) -> Result<Option<String>> {
        if pid == 0 {
            return Ok(None);
        }
        read_identity(pid, ps(pid).output())
    }

    fn reap_exited(&self, pid: u32) -> bool {
        use rustix::process::{waitpid, Pid, WaitOptions};
        let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
            return false;
        };
        // A host inherited from an earlier CLI is not our child. Its identity
        // and start time are still checked separately.
        matches!(waitpid(Some(pid), WaitOptions::NOHANG), Ok(Some(_)))
    }

    fn world_ready(&self, host: &str, port: u16) -> bool {
        let Ok(addresses) = (host, port).to_socket_addrs() else {
            return false;
        };
        for address in addresses {
            let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_secs(2))
            else {
                continue;
            };
            if stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .is_err()
            {
                continue;
            }
            let mut packet = [0u8; 8];
            // Build 5875 sends an unencrypted SMSG_AUTH_CHALLENGE with a four-byte seed.
            if stream.read_exact(&mut packet).is_ok() && packet[..4] == [0, 6, 0xec, 1] {
                return true;
            }
        }
        false
    }

    fn serving(&self, host: &str, port: u16) -> bool {
        // `to_socket_addrs` rather than a parsed literal: every host this CLI probes is one it
        // chose itself (loopback, or the `--lan` address it validated), so this is a formatting
        // convenience, not a name-resolution feature.
        let Ok(mut addrs) = (host, port).to_socket_addrs() else {
            return false;
        };
        addrs.any(|addr| TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn preflight_requires_both_working_tools() {
        use std::os::unix::process::ExitStatusExt;
        for tool in ["ps", "kill"] {
            for missing in [true, false] {
                let error = check_tools(|command| {
                    let failed = command.get_program() == tool;
                    if failed && missing {
                        return Err(std::io::ErrorKind::NotFound.into());
                    }
                    Ok(Output {
                        status: std::process::ExitStatus::from_raw(if failed { 256 } else { 0 }),
                        stdout: if failed {
                            vec![]
                        } else {
                            b"Thu Aug 7 10:23:45 2026 lyracore".to_vec()
                        },
                        stderr: vec![],
                    })
                })
                .unwrap_err()
                .to_string();
                for expected in [tool, "procps", "Debian", "Ubuntu", "procps-ng", "Fedora"] {
                    assert!(error.contains(expected), "{error}");
                }
            }
        }
    }

    #[test]
    fn our_own_pid_has_an_identity_and_a_bogus_one_does_not() {
        let inspector = RealProcessInspector;
        let ours = std::process::id();
        assert!(
            inspector.identity(ours).unwrap().is_some(),
            "the running test process must be visible"
        );
        // PID 0 is never a real user process.
        assert_eq!(inspector.identity(0).unwrap(), None);
    }

    #[test]
    fn identity_is_stable_across_reads() {
        let inspector = RealProcessInspector;
        let ours = std::process::id();
        assert_eq!(
            inspector.identity(ours).unwrap(),
            inspector.identity(ours).unwrap()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_start_time_is_read_past_a_command_name_with_spaces_and_brackets() {
        let fields = (4..=52).map(|n| n.to_string()).collect::<Vec<_>>();
        let stat = format!("42 (a b) R (c)) S {}\n", fields.join(" "));
        assert_eq!(start_ticks(&stat), Some(22));
        assert_eq!(start_ticks("42 (short) S 1 2"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_linux_identity_is_exact_and_survives_an_exec() {
        let identity = RealProcessInspector
            .identity(std::process::id())
            .unwrap()
            .unwrap();
        assert!(is_exact(&identity), "{identity}");
        assert_eq!(start_signature(&identity), identity);
        assert!(!is_exact("Thu Aug 7 10:23:45 2026 spacetime"));
    }

    #[test]
    fn start_signature_ignores_only_the_trailing_comm_token() {
        // The exact shape #431 is about: same start time, `comm` replaced by an `exec`.
        assert_eq!(
            start_signature("Thu Aug  7 10:23:45 2026 spacetime"),
            start_signature("Thu Aug  7 10:23:45 2026 spacetimedb-sta")
        );
        // A different start time is a different process (dead PID reused by someone else), even
        // with the same `comm` — this must NOT collapse to equal.
        assert_ne!(
            start_signature("Thu Aug  7 10:23:45 2026 spacetime"),
            start_signature("Fri Aug  8 09:00:00 2026 spacetime")
        );
    }

    #[test]
    fn a_listener_is_seen_on_the_host_it_bound_and_not_on_another() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let inspector = RealProcessInspector;
        assert!(inspector.serving("127.0.0.1", port));
        // Nothing is listening on this address here, and an unroutable/unassigned host must read
        // as "not serving" rather than hanging or panicking.
        assert!(!inspector.serving("192.0.2.1", port));
        assert!(!inspector.serving("not a host", port));
    }
}

#[cfg(test)]
mod world_readiness_tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    #[test]
    fn readiness_requires_the_complete_world_authentication_challenge() {
        for (packet, expected) in [
            (vec![0, 6, 0xec, 1, 1, 2, 3, 4], true),
            (vec![0, 6, 0xed, 1, 1, 2, 3, 4], false),
            (vec![0, 6, 0xec, 1], false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let writer = std::thread::spawn(move || {
                listener.accept().unwrap().0.write_all(&packet).unwrap();
            });
            assert_eq!(
                RealProcessInspector.world_ready("127.0.0.1", port),
                expected
            );
            writer.join().unwrap();
        }
    }
}
