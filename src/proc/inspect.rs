//! Process identity and liveness, portably.
//!
//! A bare PID is not an identity: PIDs are reused, and stopping a recycled one kills a stranger's
//! process. Linux pairs the PID with the boot ID and the start time in clock ticks. Other systems
//! have no `/proc`, so there it is the start time and command name that POSIX `ps` prints.

use crate::{Error, Result};
use std::io::Read;
use std::net::{Ipv4Addr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitStatus, Output};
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
    fn reap_exited(&self, pid: u32) -> Option<ExitStatus>;

    /// Is something accepting connections on `host:port`? The host matters since `--lan`: a
    /// gateway bound to a LAN address does not answer on loopback.
    fn serving(&self, host: &str, port: u16) -> bool;

    /// Whether process `pid` holds the listener that answers on `host:port`.
    fn listens(&self, pid: u32, host: &str, port: u16) -> bool;

    /// Whether this user holds the listener that answers on `host:port`. Always false off Linux.
    fn this_user_listens(&self, host: &str, port: u16) -> bool;

    fn world_ready(&self, host: &str, port: u16) -> bool;

    /// `false` only when the system says that no interface of this machine has `ip`.
    fn has_address(&self, ip: Ipv4Addr) -> bool;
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
    let process = Stat::parse(&String::from_utf8_lossy(&stat))
        .ok_or_else(|| Error::Process(format!("could not read /proc/{pid}/stat")))?;
    // An ended process keeps its PID and start time until its parent reaps it.
    Ok((!process.ended).then(|| format!("{EXACT_PREFIX}{}:{}", boot.trim(), process.start_ticks)))
}

#[cfg(not(target_os = "linux"))]
fn current_identity(pid: u32) -> Result<Option<String>> {
    read_identity(pid, ps(pid).env("TZ", "UTC").env("LC_ALL", "C").output())
}

#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
struct Stat {
    ended: bool,
    start_ticks: u64,
}

#[cfg(target_os = "linux")]
impl Stat {
    /// Reads `/proc/<pid>/stat`. Field 2, the command name, can contain spaces and brackets.
    fn parse(stat: &str) -> Option<Self> {
        let (_, after_name) = stat.rsplit_once(')')?;
        let fields: Vec<_> = after_name.split_whitespace().collect();
        let field = |number: usize| fields.get(number - 3).copied();
        // The first thread can end before the others, which still hold the files and the port.
        let threads: u64 = field(20)?.parse().ok()?;
        Some(Self {
            ended: matches!(field(3)?, "Z" | "X") && threads <= 1,
            start_ticks: field(22)?.parse().ok()?,
        })
    }
}

/// Finds the listener's socket in the kernel's tables, then the same socket among the files of `pid`.
#[cfg(target_os = "linux")]
fn holds_listener(pid: u32, address: std::net::SocketAddr) -> std::io::Result<bool> {
    let sockets = answering(&all_listeners()?, address);
    if sockets.is_empty() {
        return Ok(false);
    }
    let held: Vec<_> = std::fs::read_dir(format!("/proc/{pid}/fd"))?
        .filter_map(|file| std::fs::read_link(file.ok()?.path()).ok())
        .collect();
    Ok(sockets.iter().all(|Socket { inode, .. }| {
        let socket = format!("socket:[{inode}]");
        held.iter().any(|file| file.as_os_str() == socket.as_str())
    }))
}

#[cfg(target_os = "linux")]
fn user_holds_listener(user: u32, address: std::net::SocketAddr) -> std::io::Result<bool> {
    let sockets = answering(&all_listeners()?, address);
    Ok(!sockets.is_empty() && sockets.iter().all(|socket| socket.user == user))
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Socket {
    user: u32,
    inode: u64,
}

#[cfg(target_os = "linux")]
fn all_listeners() -> std::io::Result<Vec<(std::net::SocketAddr, Socket)>> {
    let tables = [
        std::fs::read_to_string("/proc/net/tcp")?,
        // Absent on a machine without IPv6.
        std::fs::read_to_string("/proc/net/tcp6").unwrap_or_default(),
    ];
    Ok(tables.iter().flat_map(|table| listeners(table)).collect())
}

/// Each listening socket in a `/proc/net/tcp` or `/proc/net/tcp6` table.
#[cfg(target_os = "linux")]
fn listeners(table: &str) -> impl Iterator<Item = (std::net::SocketAddr, Socket)> + '_ {
    const LISTEN: &str = "0A";
    table.lines().skip(1).filter_map(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        if *fields.get(3)? != LISTEN {
            return None;
        }
        let (ip, port) = fields[1].split_once(':')?;
        // The kernel prints each 32-bit word of the address in the byte order of the machine.
        let bytes: Vec<u8> = (0..ip.len() / 8)
            .filter_map(|word| u32::from_str_radix(ip.get(word * 8..word * 8 + 8)?, 16).ok())
            .flat_map(u32::to_ne_bytes)
            .collect();
        let ip = match <[u8; 4]>::try_from(bytes.as_slice()) {
            Ok(v4) => std::net::IpAddr::from(v4),
            Err(_) => std::net::IpAddr::from(<[u8; 16]>::try_from(bytes).ok()?).to_canonical(),
        };
        let port = u16::from_str_radix(port, 16).ok()?;
        let socket = Socket {
            user: fields.get(7)?.parse().ok()?,
            inode: fields.get(9)?.parse().ok()?,
        };
        Some(((ip, port).into(), socket))
    })
}

/// The sockets that can answer on `address`: those bound to it, or else those bound to every address.
#[cfg(target_os = "linux")]
fn answering(
    listeners: &[(std::net::SocketAddr, Socket)],
    address: std::net::SocketAddr,
) -> Vec<Socket> {
    let matching = |accepts: &dyn Fn(std::net::IpAddr) -> bool| -> Vec<Socket> {
        listeners
            .iter()
            .filter(|(bound, _)| bound.port() == address.port() && accepts(bound.ip()))
            .map(|(_, socket)| *socket)
            .collect()
    };
    let exact = matching(&|ip| ip == address.ip());
    if exact.is_empty() {
        matching(&|ip| ip.is_unspecified())
    } else {
        exact
    }
}

/// macOS has no `/proc` and ships `lsof`.
#[cfg(any(test, not(target_os = "linux")))]
fn lsof_holds_listener(pid: u32, address: std::net::SocketAddr) -> std::io::Result<bool> {
    // An absolute path first: `sbin` is not on every PATH.
    let tool = ["/usr/sbin/lsof", "/usr/bin/lsof"]
        .into_iter()
        .find(|path| std::path::Path::new(path).exists())
        .unwrap_or("lsof");
    let output = Command::new(tool)
        .args(["-nP", "-a", "-p", &pid.to_string(), "-sTCP:LISTEN", "-Fn"])
        .arg(format!("-iTCP:{}", address.port()))
        .output()?;
    let (exact, every) = (format!("n{address}"), format!("n*:{}", address.port()));
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|line| line == exact || line == every))
}

#[cfg(not(target_os = "linux"))]
use lsof_holds_listener as holds_listener;

// A native watchdog starts the same executable as its only direct child.
#[cfg(target_os = "linux")]
fn native_child(pid: u32) -> Option<u32> {
    let exe = |pid| std::fs::read_link(format!("/proc/{pid}/exe")).ok();
    let parent = exe(pid)?;
    if parent.file_name()? != "spacetimedb-standalone" {
        return None;
    }
    let children = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).ok()?;
    let child = children.trim().parse().ok()?;
    (exe(child)? == parent).then_some(child)
}

#[cfg(not(target_os = "linux"))]
fn native_child(pid: u32) -> Option<u32> {
    let output = Command::new("ps")
        .args(["-axo", "pid=,ppid=,comm="])
        .output()
        .ok()?;
    let text = std::str::from_utf8(&output.stdout).ok()?;
    let processes = text
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((
                fields.next()?.parse::<u32>().ok()?,
                fields.next()?.parse::<u32>().ok()?,
                fields.collect::<Vec<_>>().join(" "),
            ))
        })
        .collect::<Vec<_>>();
    let (_, _, name) = processes.iter().find(|(id, _, _)| *id == pid)?;
    if std::path::Path::new(name).file_name()? != "spacetimedb-standalone" {
        return None;
    }
    let mut matching = processes
        .iter()
        .filter(|(_, parent, command)| *parent == pid && command == name);
    let child = matching.next()?.0;
    matching.next().is_none().then_some(child)
}

impl ProcessInspector for RealProcessInspector {
    fn has_address(&self, ip: Ipv4Addr) -> bool {
        !TcpListener::bind((ip, 0))
            .is_err_and(|error| error.kind() == std::io::ErrorKind::AddrNotAvailable)
    }

    fn listens(&self, pid: u32, host: &str, port: u16) -> bool {
        let Ok(mut addresses) = (host, port).to_socket_addrs() else {
            return false;
        };
        addresses.any(|address| {
            holds_listener(pid, address).unwrap_or(false)
                || native_child(pid).is_some_and(|child| {
                    holds_listener(child, address).unwrap_or(false)
                        && native_child(pid) == Some(child)
                })
        })
    }

    #[cfg(target_os = "linux")]
    fn this_user_listens(&self, host: &str, port: u16) -> bool {
        let user = rustix::process::geteuid().as_raw();
        let Ok(mut addresses) = (host, port).to_socket_addrs() else {
            return false;
        };
        addresses.any(|address| user_holds_listener(user, address).unwrap_or(false))
    }

    #[cfg(not(target_os = "linux"))]
    fn this_user_listens(&self, _host: &str, _port: u16) -> bool {
        false
    }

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

    fn reap_exited(&self, pid: u32) -> Option<ExitStatus> {
        use rustix::process::{waitpid, Pid, WaitOptions};
        let pid = Pid::from_raw(i32::try_from(pid).ok()?)?;
        // A Host from an earlier command is not our child. Its identity still needs a check.
        let (_, status) = waitpid(Some(pid), WaitOptions::NOHANG).ok()??;
        Some(ExitStatus::from_raw(status.as_raw()))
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

    #[test]
    fn only_an_address_of_this_machine_can_be_bound() {
        assert!(RealProcessInspector.has_address(Ipv4Addr::LOCALHOST));
        // TEST-NET-3, which no machine should have.
        assert!(!RealProcessInspector.has_address(Ipv4Addr::new(203, 0, 113, 7)));
    }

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
        let stat = Stat::parse(&stat_line("S", 20)).unwrap();
        assert_eq!(stat.start_ticks, 22);
        assert_eq!(Stat::parse("42 (short) S 1 2"), None);
    }

    /// Each field after the state holds its own number, except the thread count.
    #[cfg(target_os = "linux")]
    fn stat_line(state: &str, threads: u32) -> String {
        let after = (21..=52).map(|n| n.to_string()).collect::<Vec<_>>();
        let before = (4..=19).map(|n| n.to_string()).collect::<Vec<_>>();
        format!(
            "42 (a b) R (c)) {state} {} {threads} {}\n",
            before.join(" "),
            after.join(" ")
        )
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_has_ended_when_its_last_thread_has() {
        for (state, threads, ended) in [
            ("Z", 1, true),
            ("X", 0, true),
            ("Z", 2, false),
            ("S", 1, false),
            ("D", 1, false),
        ] {
            let stat = Stat::parse(&stat_line(state, threads)).unwrap();
            assert_eq!(stat.ended, ended, "{state} with {threads} threads");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_ended_child_that_nobody_reaped_has_no_identity() {
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        assert!(RealProcessInspector.identity(child.id()).unwrap().is_some());
        child.kill().unwrap();
        // `child` reaps only in `wait`, so until then the kernel keeps the PID.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while RealProcessInspector.identity(child.id()).unwrap().is_some() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(std::path::Path::new(&format!("/proc/{}/stat", child.id())).exists());
        child.wait().unwrap();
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

    #[test]
    fn a_listener_belongs_to_the_process_that_holds_it() {
        use std::net::TcpListener;
        let ours = std::process::id();
        let mut other = Command::new("sleep").arg("60").spawn().unwrap();
        for bind in ["127.0.0.1:0", "0.0.0.0:0"] {
            let listener = TcpListener::bind(bind).unwrap();
            let address: std::net::SocketAddr =
                ([127, 0, 0, 1], listener.local_addr().unwrap().port()).into();
            assert!(RealProcessInspector.listens(ours, "127.0.0.1", address.port()));
            assert!(!RealProcessInspector.listens(other.id(), "127.0.0.1", address.port()));
            if Command::new("lsof").arg("-v").output().is_ok() {
                assert!(lsof_holds_listener(ours, address).unwrap(), "{bind}");
                assert!(!lsof_holds_listener(other.id(), address).unwrap(), "{bind}");
            }
            drop(listener);
            assert!(!RealProcessInspector.listens(ours, "127.0.0.1", address.port()));
        }
        other.kill().unwrap();
        other.wait().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_listener_belongs_to_the_user_that_opened_it() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let user = rustix::process::geteuid().as_raw();
        assert!(RealProcessInspector.this_user_listens("127.0.0.1", address.port()));
        assert!(!user_holds_listener(user + 1, address).unwrap());
        drop(listener);
        // A process that another test starts holds the socket until it runs its program.
        let closed = (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(10));
            !RealProcessInspector.this_user_listens("127.0.0.1", address.port())
        });
        assert!(closed);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_socket_bound_to_the_address_answers_before_one_bound_to_every_address() {
        // What the kernel prints for an address on this machine.
        let word = |text: u32| format!("{:08X}", u32::from_ne_bytes(text.to_be_bytes()));
        let row = |ip: String, state: &str, inode: u32| {
            format!("   0: {ip}:0BB8 00000000:0000 {state} 0:0 00:0 0 1000 0 {inode} 1 x\n")
        };
        let v6 = |last: u32, mapped: u32| [0, 0, mapped, last].map(word).concat();
        let table = [
            "  sl  local_address\n".to_string(),
            row(word(0x7f00_0001), "0A", 1),
            row(word(0), "0A", 2),
            row(word(0x7f00_0001), "01", 3),
            row(v6(0, 0), "0A", 4),
            row(v6(0x7f00_0002, 0xffff), "0A", 5),
        ]
        .concat();
        let all: Vec<_> = listeners(&table).collect();
        assert!(all.iter().all(|(_, socket)| socket.user == 1000));
        let at = |address: &str| -> Vec<u64> {
            let sockets = answering(&all, address.parse().unwrap());
            sockets.iter().map(|socket| socket.inode).collect()
        };
        assert_eq!(at("127.0.0.1:3000"), [1]);
        assert_eq!(at("127.0.0.2:3000"), [5]);
        assert_eq!(at("127.0.0.3:3000"), [2, 4]);
        assert!(at("127.0.0.1:3001").is_empty());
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
