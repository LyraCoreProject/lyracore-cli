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

#[spacetimedb::reducer]
pub fn debug_watch_probe(ctx: &spacetimedb::ReducerContext, id: u32) {
    use spacetimedb::Table;
    ctx.db.watch_probe().insert(WatchProbe { id, value: 0, text: String::new() });
    ctx.db.watch_probe().id().update(WatchProbe {
        id, value: gameobject::respawn_window_micros(1),
        text: chat::normalized_message(" test ").unwrap(),
    });
}
"""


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
    (root / "packages").mkdir()
    with (root / "module/src/lib.rs").open("a") as file:
        file.write("\nmod watch_fixture;\n")
    (root / "module/src/watch_fixture.rs").write_text(PROBE)
    (root / "native-host").mkdir(exist_ok=True)
    shutil.copyfile(core / "native-host/rust-toolchain.toml", root / "native-host/rust-toolchain.toml")
    (root / "native-host/prepare-host.py").write_text("# The caller supplied this test's prebuilt Host.\n")
    target = root / ".lyracore/native-host/SpacetimeDB/target/release"
    target.mkdir(parents=True)
    shutil.copy2(host, target / "spacetimedb-standalone")


@contextmanager
def watcher(cli, root, whole):
    command = [cli, "dev", "watch"] + (["--whole"] if whole else [])
    process = subprocess.Popen(command, cwd=root, start_new_session=True)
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
        return result["session"], result["generation"], result["patch_revision"]

    def wait(check, timeout, interval=0.02):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            assert process.poll() is None, "dev watch exited"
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

    def probe(stream, number, value, message):
        request(host, "call/debug_watch_probe", json.dumps([number]))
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

                chat.write_text(original.replace(line, 'panic!("watch fault")'))
                wait(lambda: status() != state, 600)
                try:
                    request(host, "call/debug_watch_probe", json.dumps([count + 4]))
                except AssertionError as error:
                    assert "development patch panicked" in str(error), error
                else:
                    raise AssertionError("panicking call committed")
                state = (state[0], state[1], state[2] + 2)
                assert status() == state, (status(), state)
                probe(stream, count + 4, 1000000, "test")
                chat.write_text(original)
                wait(lambda: status() != state, 600)
                state = (state[0], state[1], state[2] + 1)
                assert status() == state
                print("stale revision refused and panic cleared", flush=True)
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
