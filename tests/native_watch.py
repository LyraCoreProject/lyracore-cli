"""Run dev watch against a copy of Core and a prebuilt Native Host, on loopback only."""
import argparse
from contextlib import contextmanager
import http.client
import json
import os
from pathlib import Path
import shutil
import secrets
import signal
import socket
import threading
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace

PROBE = """
use crate::{chat, gameobject};
#[spacetimedb::table(accessor = watch_probe, public)]
pub struct WatchProbe {
    #[primary_key]
    pub id: u32,
    pub value: u64,
    pub text: String,
}

#[spacetimedb::table(accessor = watch_live, name = "volatile_watch_live", public)]
pub struct LiveProbe {
    #[primary_key]
    pub id: u32,
}

thread_local!(static WATCHES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) });

fn build() -> u32 {
    1
}

fn watch(ctx: &spacetimedb::ReducerContext) {
    use spacetimedb::{Table, native};
    if WATCHES.replace(native::watchers()) != native::watchers() {
        ctx.db.watch_live().on_write(|_, row| {
            if let Some(row) = row {
                eprintln!("watcher heard {} in build {}", row.id, build());
            }
        });
    }
}

#[spacetimedb::reducer]
pub fn debug_watch_probe(ctx: &spacetimedb::ReducerContext, id: u32) -> Result<(), String> {
    use spacetimedb::Table;
    watch(ctx);
    ctx.db.watch_live().insert(LiveProbe { id });
    ctx.db.watch_probe().insert(WatchProbe { id, value: 0, text: String::new() });
    ctx.db.watch_probe().id().update(WatchProbe {
        id, value: gameobject::respawn_window_micros(1),
        text: crate::pkg_watch_test::shown(chat::normalized_message(" test ").unwrap()),
    });
    Ok(())
}
"""

PACKAGE = """
pub fn shown(text: String) -> String {
    text
}
"""

REFUSAL = """
fn check_written(ctx: &spacetimedb::ReducerContext, id: u32) -> Result<(), String> {
    let saved = ctx.db.watch_probe().id().find(id).ok_or("missing saved row")?;
    ctx.db.watch_live().id().find(id).ok_or("missing live row")?;
    Err(format!("refusing {}", saved.text))
}
"""


def add_probe(root):
    with (root / "module/src/lib.rs").open("a") as file:
        file.write("\nmod watch_fixture;\n")
    (root / "module/src/watch_fixture.rs").write_text(PROBE)
    # The start of a Shard refuses a Volatile Table that the rules do not list.
    tables = root / "module/src/restart_tables.rs"
    text = tables.read_text()
    head = "pub const VOLATILE: &[Group] = &["
    assert text.count(head) == 1
    tables.write_text(text.replace(head, head + '("The probe of this test.", &["watch_live"]),'))


def project(core, host, root):
    for name in (".cargo", "Cargo.toml", "Cargo.lock", "rust-toolchain.toml",
                 "module", "crates", "native-host/src", "build_support", "conformance", "migrator",
                 "datascripts/runtime-scripts", "importer"):
        source = core / name
        if source.is_dir():
            shutil.copytree(source, root / name, ignore=shutil.ignore_patterns("target", ".git"))
        elif source.exists():
            shutil.copyfile(source, root / name)
    # Isolate the test from the developer's Packages, data and Host build.
    package = root / "packages/watch-test/src"
    package.mkdir(parents=True)
    (package / "mod.rs").write_text(PACKAGE)
    add_probe(root)
    (root / "native-host").mkdir(exist_ok=True)
    shutil.copyfile(core / "native-host/rust-toolchain.toml", root / "native-host/rust-toolchain.toml")
    # The caller supplied this test's prebuilt Host.
    (root / "native-host/prepare-host.py").write_text(f"print({str(host.resolve())!r})\n")


@contextmanager
def watcher(cli, root, whole):
    command = [cli, "dev", "watch"] + (["--whole"] if whole else [])
    process = subprocess.Popen(command, cwd=root, start_new_session=True, text=True,
                               stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    process.refused = False

    def relay():
        for line in process.stdout:
            print(line, end="", flush=True)
            process.refused |= line.startswith("Waiting for another source change")

    threading.Thread(target=relay, daemon=True).start()
    try:
        yield process
    finally:
        if process.poll() is None:
            os.killpg(process.pid, signal.SIGINT)
            process.wait(timeout=15)


def request(host, suffix, body=None):
    connection = http.client.HTTPConnection("127.0.0.1", host.http_port, timeout=30)
    try:
        connection.request("POST" if body else "GET", f"/v1/database/{host.database}/{suffix}",
                           body, {"Authorization": "Bearer " + host.token, "Content-Type": "application/json"})
        response = connection.getresponse()
        data = response.read()
        assert response.status == 200, (response.status, data)
        return data
    finally:
        connection.close()


@contextmanager
def keep_alive(stream):
    # The subscription reader handles only data frames. A warm build can outlast the idle timeout.
    with socket.fromfd(stream.fileno(), socket.AF_INET, socket.SOCK_STREAM) as connection:
        stop = threading.Event()

        def pings():
            while not stop.wait(3):
                connection.sendall(bytes([0x89, 0x80]) + secrets.token_bytes(4))

        thread = threading.Thread(target=pings)
        thread.start()
        try:
            yield
        finally:
            stop.set()
            thread.join()


def run(cli, root, whole, count):
    from volatile_tables import subscribe, read_text

    host = SimpleNamespace(http_port=3000, database="lyracore")
    owner = root / ".lyracore/native-owner-token"

    def status():
        result = json.loads(request(host, "native/reload"))
        if not whole:
            assert result["patch_abi"] == 2
        return result["session"], result["generation"], result["patch_revision"]

    def wait(check, timeout, interval=0.02):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            assert process.poll() is None, "dev watch exited"
            assert not process.refused, "dev watch refused an update"
            if check():
                return
            time.sleep(interval)
        raise TimeoutError("no reload")

    def ready():
        if not owner.exists():
            return False
        host.token = owner.read_text().strip()
        try:
            return bool(json.loads(request(host, "sql", "SELECT * FROM game_realm"))[0]["rows"])
        except (OSError, AssertionError):
            return False

    # The live table of the fixture has a watcher. Every row must be heard once, and by this build.
    log = root / ".lyracore/logs/spacetime.log"

    def heard(number, build, call):
        start = log.stat().st_size
        call()
        lines = [line for line in log.read_bytes()[start:].decode().splitlines() if "watcher heard" in line]
        assert lines == [f"watcher heard {number} in build {build}"], lines

    def probe(stream, number, value, message, build=1):
        heard(number, build, lambda: request(host, "call/debug_watch_probe", json.dumps([number])))
        update = json.loads(read_text(stream))["TransactionUpdateLight"]["update"]
        [table] = update["tables"]
        [row] = [json.loads(row) for change in table["updates"] for row in change["inserts"]]
        if isinstance(row, dict):
            row = list(row.values())
        assert row == [number, value, message], row

    with watcher(cli, root, whole) as process:
        wait(ready, 1800, 0.5)
        with subscribe(host, ["SELECT * FROM watch_probe"]) as stream, keep_alive(stream):
            assert "IdentityToken" in json.loads(read_text(stream))
            assert "InitialSubscription" in json.loads(read_text(stream))
            probe(stream, 0, 1000000, "test")
            path = root / "module/src/gameobject.rs"
            base = path.read_text()
            old = "respawn_secs as u64 * 1_000_000"
            assert base.count(old) == 1
            state = status()
            for number in range(1, count + 1):
                text = base.replace(old, f"respawn_secs as u64 * {1000000 + number}")
                start = time.monotonic()
                path.write_text(text)
                wait(lambda: status() != state, 600)
                current = status()
                assert current[0] == state[0]
                if whole:
                    assert current[1:] == (state[1] + 1, 0), current
                else:
                    assert current[1:] == (state[1], state[2] + 1), current
                state = current
                probe(stream, number, 1000000 + number, "test")
                print(f"save to verified change {time.monotonic() - start:.3f}s", flush=True)
            if not whole:
                chat = root / "module/src/chat.rs"
                original = chat.read_text()
                line = "Some(trimmed.chars().take(MAX_CHAT_LEN).collect())"
                assert original.count(line) == 1
                chat.write_text(original.replace(line, 'Some(format!("new {trimmed}"))'))
                wait(lambda: status() != state, 600)
                state = (state[0], state[1], state[2] + 1)
                assert status() == state, "both bodies must be on the same generation"
                probe(stream, count + 1, 1000000 + count, "new test")
                path.write_text(base)
                wait(lambda: status() != state, 600)
                state = (state[0], state[1], state[2] + 1)
                assert status() == state
                probe(stream, count + 2, 1000000, "new test")
                chat.write_text(original)
                wait(lambda: status() != state, 600)
                state = (state[0], state[1], state[2] + 1)
                assert status() == state
                probe(stream, count + 3, 1000000, "test")
                print("cumulative replace and clear passed", flush=True)
                package = root / "packages/watch-test/src/mod.rs"
                edited = PACKAGE.replace("    text\n", '    format!("package {text}")\n')
                for number, (text, shown) in enumerate([(edited, "package test"), (PACKAGE, "test")]):
                    package.write_text(text)
                    wait(lambda: status() != state, 600)
                    state = (state[0], state[1], state[2] + 1)
                    assert status() == state, "a body in a Package must patch"
                    probe(stream, count + 4 + number, 1000000, shown)
                info = json.loads(request(host, "native/reload"))
                stale = {key: info[key] for key in ("protocol", "session", "shard", "generation", "patch_revision")}
                stale.update(kind="clear", request_id="stale", source="0" * 64, artifact="")
                stale["patch_revision"] -= 1
                try:
                    request(host, "native/reload", json.dumps(stale))
                except AssertionError as error:
                    assert "stale generation" in str(error), error
                else:
                    raise AssertionError("stale patch revision accepted")
                assert status() == state

                fixture = root / "module/src/watch_fixture.rs"
                key = count + 6
                for edit, error_message in [
                    (PROBE.replace("Ok(())", "check_written(ctx, id)") + REFUSAL, "refusing test"),
                    (PROBE.replace("Ok(())", 'panic!("watch fault")'), "development patch panicked"),
                ]:
                    fixture.write_text(edit)
                    wait(lambda: status() != state, 600)
                    state = (state[0], state[1], state[2] + 1)
                    assert status() == state, "the reducer edit must patch"
                    for _ in range(2):
                        try:
                            request(host, "call/debug_watch_probe", json.dumps([key]))
                        except AssertionError as error:
                            assert error_message in str(error), error
                        else:
                            raise AssertionError("failed call committed")
                        assert status() == state, "a failed call must keep its patch"
                        for table in ("watch_probe", "watch_live"):
                            sql = f"SELECT id FROM {table} WHERE id = {key}"
                            assert not json.loads(request(host, "sql", sql))[0]["rows"]
                fixture.write_text(PROBE)
                wait(lambda: status() != state, 600)
                state = (state[0], state[1], state[2] + 1)
                assert status() == state
                # A different key first exposes any delta leaked by a rolled-back call.
                probe(stream, key + 1, 1000000, "test")
                probe(stream, key, 1000000, "test")
                print("stale revision refused, reducer refusal and panic rolled back", flush=True)

                # A patch of what the watcher calls, and of the watcher itself. Then the old code again.
                for edit, build in [
                    (PROBE.replace("    1\n}", "    2\n}"), 2),
                    (PROBE.replace("row.id, build()", "row.id, build() + 2"), 3),
                    (PROBE, 1),
                ]:
                    fixture.write_text(edit)
                    wait(lambda: status() != state, 600)
                    state = (state[0], state[1], state[2] + 1)
                    assert status() == state, "the edit of the watcher must patch"
                    for _ in range(2):
                        key += 1
                        probe(stream, key + 1, 1000000, "test", build)
                print("each write heard once, by the newest code", flush=True)

                # A new constant builds whole. The rows, the live rows and the connection stay.
                start = time.monotonic()
                whole_edit = PROBE.replace('" test "', "TEXT").replace("    1\n}", "    4\n}")
                fixture.write_text(whole_edit + '\nconst TEXT: &str = "whole";\n')
                wait(lambda: status() != state, 1800)
                print(f"save to whole reload {time.monotonic() - start:.3f}s", flush=True)
                state = (state[0], state[1] + 1, 0)
                assert status() == state, status()
                probe(stream, key + 2, 1000000, "whole", 4)
                for table in ("watch_probe", "watch_live"):
                    rows = json.loads(request(host, "sql", f"SELECT id FROM {table}"))[0]["rows"]
                    assert len(rows) == key + 3, (table, rows)
                start = time.monotonic()
                path.write_text(base.replace(old, "respawn_secs as u64 * 7"))
                wait(lambda: status() != state, 600)
                state = (state[0], state[1], 1)
                assert status() == state, status()
                probe(stream, key + 3, 7, "whole", 4)
                print(f"save to a patch on the new build {time.monotonic() - start:.3f}s", flush=True)
    assert status() == state, "Ctrl+C must leave the Shard running"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("cli", "core", "host", "scratch"):
        parser.add_argument(name, type=Path)
    parser.add_argument("--whole", action="store_true")
    parser.add_argument("--count", type=int, default=3)
    args = parser.parse_args()
    sys.path.insert(0, str(args.core.resolve() / "native-host"))
    with tempfile.TemporaryDirectory(dir=args.scratch.resolve()) as directory:
        root = Path(directory)
        cli = args.cli.resolve()
        project(args.core, args.host, root)
        try:
            run(cli, root, args.whole, args.count)
        finally:
            subprocess.run([cli, "dev", "down"], cwd=root, check=True)
