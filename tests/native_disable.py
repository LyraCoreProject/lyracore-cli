"""Take a Package with rows out of a Realm of two Shards, against a copy of Core and a prebuilt Native Host."""
import argparse
import json
import os
from pathlib import Path
import pty
import shutil
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).resolve().parent))
from native_watch import project, request

SHARDS = ["lyracore", "second"]
# The Host stores `pkg_leave_v2_log` as `pkg_leave_v_2_log`. The message goes to a database that is not there,
# so it never gets an answer.
PACKAGE = """
use crate::remote_bindings::peer as remote;
use spacetimedb::{reducer, table, ReducerContext, ScheduleAt, Table};

#[table(accessor = pkg_leave_v2_log)]
pub struct Log {
    #[primary_key]
    pub id: u32,
}

#[table(accessor = pkg_leave_timer, scheduled(leave_fire))]
pub struct Timer {
    #[primary_key]
    #[auto_inc]
    pub scheduled_id: u64,
    pub scheduled_at: ScheduleAt,
}

#[table(accessor = pkg_leave_out, outbox(remote::idc_realm_instance_entry))]
pub struct Out {
    #[primary_key]
    #[auto_inc]
    pub id: u64,
    #[target]
    pub database: remote::Identity,
    pub request: Vec<u8>,
}

#[reducer]
pub fn leave_fire(ctx: &ReducerContext, _timer: Timer) {
    ctx.db.pkg_leave_v2_log().insert(Log { id: 1000 });
}

#[reducer]
pub fn leave_put(ctx: &ReducerContext, id: u32) {
    ctx.db.pkg_leave_v2_log().insert(Log { id });
    let hour = std::time::Duration::from_secs(3600);
    ctx.db.pkg_leave_timer().insert(Timer { scheduled_id: 0, scheduled_at: (ctx.timestamp + hour).into() });
}

#[reducer]
pub fn leave_send(ctx: &ReducerContext) {
    let database = remote::Identity(spacetimedb::Identity::from_byte_array([7; 32]));
    ctx.db.pkg_leave_out().insert(Out { id: 0, database, request: Vec::new() });
}
"""
TABLES = ["pkg_leave_v_2_log", "pkg_leave_timer", "pkg_leave_out"]


class Realm:
    def __init__(self, cli, root):
        self.cli, self.root = cli, root

    def run(self, *command, answer=None, fails=False):
        """Runs one CLI command on a terminal of its own, and returns what it says."""
        print(f"$ lyracore {' '.join(command)}", flush=True)
        started = time.monotonic()
        child, terminal = pty.fork()
        if child == 0:
            os.chdir(self.root)
            os.execv(self.cli, [str(self.cli), *command])
        text, asked = "", 0
        while True:
            try:
                data = os.read(terminal, 65536)
            except OSError:  # Linux: the child closed the terminal.
                break
            if not data:
                break
            text += data.decode(errors="replace")
            if text.count("Type 'yes' to continue: ") > asked:
                asked += 1
                assert answer, f"an unexpected question:\n{text}"
                self.at_question()
                os.write(terminal, answer.encode() + b"\n")
        status = os.waitstatus_to_exitcode(os.waitpid(child, 0)[1])
        text = text.replace("\r\n", "\n")
        print(text, f"[exit {status} after {time.monotonic() - started:.0f} s]", sep="\n", flush=True)
        assert (status != 0) == fails, status
        assert asked == (1 if answer else 0), f"{asked} questions"
        return text

    def at_question(self):
        pass

    def request(self, shard, suffix, body):
        token = (self.root / ".lyracore/native-owner-token").read_text().strip()
        return request(SimpleNamespace(http_port=3000, database=shard, token=token), suffix, body)

    def call(self, shard, reducer, *arguments):
        self.request(shard, f"call/{reducer}", json.dumps(arguments))

    def rows(self, shard, query):
        return json.loads(self.request(shard, "sql", query))[0]["rows"]

    def tables(self, shard):
        names = [name for [name] in self.rows(shard, "SELECT table_name FROM st_table")]
        return sorted(set(names) & set(TABLES))

    def state(self):
        """What must not change: the rows of the Package on both Shards, its folder and the running rules."""
        packages = [self.rows(shard, f"SELECT * FROM {table}") for shard in SHARDS for table in TABLES]
        rules = [self.rows(shard, "SELECT program_hash FROM st_module") for shard in SHARDS]
        folder = (self.root / "packages/leave/src/mod.rs").is_file()
        marks = [self.rows(shard, "SELECT * FROM game_package_teardown") for shard in SHARDS]
        return packages, rules, folder, marks


def check(realm):
    first, second = SHARDS
    realm.run("dev", "up")
    # The second Shard has no Operator yet, so the repair after its publish fails.
    realm.run("publish", second, fails=True)
    realm.call(second, "claim_operator")
    realm.call(second, "install_guid_range", 1_000_000_000)
    realm.run("publish", second)
    for shard, count in [(first, 3), (second, 2)]:
        for number in range(count):
            realm.call(shard, "leave_put", number)
    before = realm.state()
    assert before[2] and all(realm.tables(shard) == sorted(TABLES) for shard in SHARDS)

    def unchanged():
        assert realm.state() == before, realm.state()

    def at_question():
        # The build must not see the folder before the answer.
        packages, rules, _, marks = before
        assert realm.state() == (packages, rules, False, marks), realm.state()

    realm.at_question = at_question
    text = realm.run("packages", "disable", "leave", answer="no", fails=True)
    unchanged()
    for line in ["pkg_leave_timer (3), pkg_leave_v_2_log (3)", "pkg_leave_timer (2), pkg_leave_v_2_log (2)",
                 "'leave' is still enabled"]:
        assert line in text, line

    # A publish would refuse this change of another table, so nothing may go.
    probe = realm.root / "module/src/watch_fixture.rs"
    source = probe.read_text()
    probe.write_text(source.replace("pub text: String,", "pub text: u64,").replace(
        "text: String::new()", "text: 0").replace(
        'crate::pkg_watch_test::shown(chat::normalized_message(" test ").unwrap())', "1"))
    text = realm.run("packages", "disable", "leave", "--yes", fails=True)
    assert "do not fit the saved tables of 'lyracore'" in text and "rows for good" not in text
    probe.write_text(source)
    unchanged()

    # Without its Operator, the second Shard refuses the teardown after the first one is empty.
    [operator] = realm.rows(second, "SELECT * FROM game_operator")
    realm.request(second, "sql", "DELETE FROM game_operator WHERE id = 0")
    text = realm.run("packages", "disable", "leave", answer="yes", fails=True)
    assert "stopped at 'second'" in text and "its rows are gone, on: lyracore." in text
    now = realm.state()
    assert now[0] == [[]] * 3 + before[0][3:] and now[1:3] == before[1:3], now
    assert now[3] == [[["leave"]], []], now
    realm.call(second, "claim_operator")
    assert realm.rows(second, "SELECT * FROM game_operator") == [operator]

    before = realm.state()
    text = realm.run("packages", "disable", "leave", answer="yes")
    assert "packages apply lyracore second" in text
    now = realm.state()
    assert now == ([[]] * 6, before[1], False, [[["leave"]]] * 2), now
    assert all(realm.tables(shard) == sorted(TABLES) for shard in SHARDS)

    realm.run("packages", "apply", *SHARDS, "--yes")
    assert not any(realm.tables(shard) for shard in SHARDS)
    assert realm.rows(second, "SELECT * FROM game_operator") == [operator]
    realm.run("dev", "down")
    realm.run("dev", "up")
    assert not any(realm.tables(shard) for shard in SHARDS)

    # The Package can come back, with empty tables. A message without an answer keeps it.
    realm.run("packages", "enable", "leave")
    realm.run("packages", "apply", *SHARDS, "--yes")
    realm.call(first, "leave_put", 9)
    assert realm.rows(first, "SELECT * FROM pkg_leave_v_2_log") == [[9]]
    assert not realm.rows(second, "SELECT * FROM pkg_leave_v_2_log")
    realm.call(second, "leave_send")
    before = realm.state()
    text = realm.run("packages", "disable", "leave", "--yes", fails=True)
    assert "1 message(s) from its table pkg_leave_out on 'second'" in text
    unchanged()
    # By hand, the teardown leaves the message to the Host.
    message = realm.rows(second, "SELECT * FROM pkg_leave_out")
    realm.call(second, "teardown_package", "leave")
    assert len(message) == 1 and realm.rows(second, "SELECT * FROM pkg_leave_out") == message


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("cli", "core", "host", "scratch"):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    # Only the tables count here, so build the rules fast.
    os.environ.update(CARGO_PROFILE_RELEASE_OPT_LEVEL="0", CARGO_PROFILE_RELEASE_LTO="off",
                      CARGO_PROFILE_RELEASE_CODEGEN_UNITS="256", CARGO_PROFILE_DEV_DEBUG="0")
    with tempfile.TemporaryDirectory(dir=args.scratch.resolve()) as directory:
        root = Path(directory)
        project(args.core, args.host, root)
        # The Preflight builds the whole workspace.
        shutil.copyfile(args.core / ".wire-harness-rev", root / ".wire-harness-rev")
        package = root / "packages/leave/src"
        package.mkdir(parents=True)
        (package / "mod.rs").write_text(PACKAGE)
        cli = args.cli.resolve()
        try:
            check(Realm(cli, root))
        except BaseException:
            for log in sorted((root / ".lyracore").rglob("*.log")):
                print(f"--- {log.name}", *log.read_text(errors="replace").splitlines()[-60:], sep="\n", flush=True)
            raise
        finally:
            subprocess.run([cli, "dev", "down"], cwd=root, check=True)
