"""Patches the creature round under `dev watch` and checks what the round holds between its firings.

Core must be a branch whose debug build audits: each firing then compares everything held with the rows
and fails if one differs. The steps below wait, read the log and print one row of a table each."""
import argparse
from collections import Counter
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
import urllib.request

from native_watch import project, request, watcher

FIXTURE = """
//! 40 creatures wander around a Character that keeps their cells awake, and 4 guards look at them.
//! A trap lies 12 yards from the Character.
use crate::creatures::tick::game_creature_spline;
use crate::creatures::{cycle, herd};
use crate::gameobject::environment;
use crate::gameobject::{
    game_gameobject, game_gameobject_query, GameObjectQuery, GameObjectTemplate,
};
use crate::operator_content::{CreatureSpawnCreate, CreatureSpawnPlacement, SpawnEdit};
use crate::pass::bearers;
use crate::{
    game_aura, game_character, game_creature_template, game_world_entity, Aura, CreatureTemplate,
};
use spacetimedb::{reducer, table, ReducerContext, ScheduleAt, Table};

const WANDERER: u32 = 51_900;
const GUARD: u32 = 51_901;
const TRAP: u32 = 51_902;
const AT: f32 = 3000.;

fn spawn(entry: u32, x: f32, y: f32) -> SpawnEdit {
    SpawnEdit::CreateCreature(CreatureSpawnCreate {
        entry,
        placement: CreatureSpawnPlacement {
            map_id: 0,
            x,
            y,
            z: 0.,
            orientation: 0.,
            movement_type: u8::from(entry == WANDERER),
            respawn_secs: 300,
            rest: None,
        },
    })
}

fn staged(ctx: &ReducerContext) -> Vec<u64> {
    let units = ctx.db.game_world_entity();
    let staged = units.iter().filter(|unit| (WANDERER..=GUARD).contains(&unit.entry));
    let mut guids: Vec<u64> = staged.map(|unit| unit.guid).collect();
    guids.sort_unstable();
    guids
}

fn bear(ctx: &ReducerContext, target_guid: u64) {
    Aura {
        id: 0,
        target_guid,
        caster_guid: target_guid,
        spell_id: 1,
        slot: 0,
        level: 1,
        flags: 0,
        applied_at: ctx.timestamp,
        expires_at: ctx.timestamp + std::time::Duration::from_secs(86_400),
        effect_id: 0,
        eff_kind: 0,
        amount: 0,
        eff_p0: 0,
        eff_p0_kind: 0,
        eff_p1: 0,
        period_ms: 0,
        amount_remaining: 0,
        stacks: 1,
        next_tick_micros: 0,
        channel_target: 0,
        enters_combat: false,
        proc_flags: 0,
        proc_chance: 0,
        proc_ppm: 0.,
        proc_ex: 0,
        proc_school_mask: 0,
        proc_family_name: 0,
        proc_family_flags: 0,
        proc_charges: 0,
        proc_icd_ms: 0,
        proc_ready_micros: 0,
        modifier_mask_high: 0,
    }
    .insert(ctx);
}

#[reducer]
pub fn debug_round_stage(ctx: &ReducerContext) -> Result<(), String> {
    use lyracore_shared::constants::creature_traits::GUARD_AI;
    crate::helpers::require_operator(ctx)?;
    let templates = ctx.db.game_creature_template();
    for (entry, name, traits) in [(WANDERER, "Wanderer", 0), (GUARD, "Guard", GUARD_AI)] {
        templates.insert(CreatureTemplate {
            level: 5,
            health: 100,
            faction_template: 35,
            creature_type: 1,
            scale: 1.,
            base_attack_time_ms: 2000,
            traits,
            ..CreatureTemplate::blank(entry, name)
        });
    }
    let name = "Watcher";
    let player = crate::package_account::create_package_character(ctx, "watch-test", name, 1, 1)?;
    crate::debug::debug_spawn_player_entity(ctx, player)?;
    crate::debug::debug_register_aoi_viewer(ctx, player)?;
    crate::debug::debug_teleport(ctx, player, 0, AT, AT, 0., 0.)?;
    // A map without a spawn takes no edits.
    crate::debug::debug_spawn_at_feet(ctx, player, GUARD, 5.)?;
    let wanderers = (0..40).map(|n| {
        let (column, row) = ((n % 8) as f32, (n / 8) as f32);
        spawn(WANDERER, AT - 28. + 8. * column, AT - 16. + 8. * row)
    });
    let guards = (0..4).map(|n| spawn(GUARD, AT + 10. * n as f32, AT + 30.));
    crate::operator_content::operator_apply_spawn_edits(ctx, wanderers.chain(guards).collect())?;
    staged(ctx).into_iter().take(5).for_each(|guid| bear(ctx, guid));
    // Its radius is 2 yards and its spell is 0.
    ctx.db.game_gameobject_query().insert(GameObjectQuery {
        entry: TRAP,
        icon: String::new(),
        data: vec![0, 0, 2, 0, 0, 0],
        faction: 0,
    });
    let template = GameObjectTemplate {
        entry: TRAP,
        type_id: lyracore_shared::constants::go_type::TRAP,
        display_id: 0,
        name: "Trap".into(),
        data0: 0,
        data1: 0,
        gather_skill_line: 0,
        respawn_secs: 0,
        gather_gray: 0,
        lock_id: 0,
        size: 0.,
        money_min: 0,
        money_max: 0,
        flags: 0,
        bound_min_x: 0.,
        bound_min_y: 0.,
        bound_min_z: 0.,
        bound_max_x: 0.,
        bound_max_y: 0.,
        bound_max_z: 0.,
    };
    crate::gameobject::spawn_standalone(ctx, template, 0, [AT + 12., AT, 0.]);
    Ok(())
}

/// Asks for the traps around the Character, as each of its moves does.
#[reducer]
pub fn debug_round_step(ctx: &ReducerContext) -> Result<(), String> {
    let player = ctx.db.game_world_entity().iter().find(|unit| unit.is_player());
    let near = environment::approach(ctx, &player.ok_or("no Character")?);
    if near { Err("the trap is near".into()) } else { Ok(()) }
}

#[table(accessor = debug_round_timer, scheduled(debug_round_change))]
pub struct RoundTimer {
    #[primary_key]
    #[auto_inc]
    scheduled_id: u64,
    scheduled_at: ScheduleAt,
    n: u32,
    fails: bool,
}

/// The Host writes for each call by HTTP, and then the rules forget all. So the change comes later.
#[reducer]
pub fn debug_round_plan(ctx: &ReducerContext, n: u32) {
    for (after_ms, fails) in [(1000, false), (2000, true)] {
        let at = ctx.timestamp + std::time::Duration::from_millis(after_ms);
        ctx.db.debug_round_timer().insert(RoundTimer {
            scheduled_id: 0,
            scheduled_at: ScheduleAt::Time(at),
            n,
            fails,
        });
    }
}

/// A creature more, which only a watcher tells the round of. Or it changes rows of saved and of live
/// tables, and fails.
#[reducer]
pub fn debug_round_change(ctx: &ReducerContext, timer: RoundTimer) -> Result<(), String> {
    if !timer.fails {
        let at = AT - 40. + timer.n as f32;
        eprintln!("round change: a creature");
        return crate::operator_content::apply_for_round(ctx, spawn(WANDERER, at, AT - 25.));
    }
    eprintln!("round change: a failure");
    let staged = staged(ctx);
    let auras = ctx.db.game_aura();
    let borne = auras.iter().find(|aura| staged.contains(&aura.target_guid));
    Aura::delete(ctx, borne.ok_or("no Aura")?.id);
    bear(ctx, staged[20]);
    ctx.db.game_world_entity().guid().delete(staged[10]);
    let objects = ctx.db.game_gameobject();
    let trap = objects.iter().find(|object| object.template_entry == TRAP);
    objects.guid().delete(trap.ok_or("no trap")?.guid);
    Err("failed as asked".into())
}

/// Prints what is held.
#[reducer]
pub fn debug_round_state(ctx: &ReducerContext, id: u32) {
    let guids = staged(ctx);
    let bears = |guid: &u64| {
        let auras = ctx.db.game_aura();
        let rows = auras.iter().filter(|aura| aura.target_guid == *guid).count();
        rows != crate::spell::auras_on(ctx, *guid).count()
    };
    let wrong_auras = guids.iter().filter(|guid| bears(guid)).count();
    let (herd, awake, notes) = herd::held(&guids);
    let (bearers, units) = bearers::held();
    let (preys, cells, with_prey) = cycle::preys_held();
    let (traps, trap_cells, with_trap) = environment::held();
    let legs = ctx.db.game_creature_spline();
    let last = legs.iter().filter(|leg| guids.contains(&leg.guid)).map(|leg| leg.start_micros);
    let now = ctx.timestamp.to_micros_since_unix_epoch() as u64;
    let last_leg_ms = now.saturating_sub(last.max().unwrap_or(0)) / 1000;
    let players = ctx.db.game_world_entity().iter().filter(|unit| unit.is_player()).count();
    eprintln!(
        "round state {id} {{\\"creatures\\": {}, \\"players\\": {players}, \\"last_leg_ms\\": {last_leg_ms}, \\
         \\"herd\\": {herd}, \\"awake\\": {awake}, \\"notes\\": {notes}, \\
         \\"bearers\\": {bearers}, \\"units_with_auras\\": {units}, \\"wrong_auras\\": {wrong_auras}, \\
         \\"preys\\": {preys}, \\"prey_cells\\": {cells}, \\"cells_with_prey\\": {with_prey}, \\
         \\"traps\\": {traps}, \\"trap_cells\\": {trap_cells}, \\"cells_with_trap\\": {with_trap}}}",
        guids.len(),
    );
}
"""

# Reads what a file holds. The rules themselves have no such function.
HELD = {
    "operator_content.rs": """
pub(crate) fn apply_for_round(ctx: &ReducerContext, edit: SpawnEdit) -> Result<(), String> {
    apply(ctx, &mut SpawnIds::default(), edit).map(|_| ())
}
""",
    "creatures/herd.rs": """
pub(crate) fn held(guids: &[u64]) -> (bool, usize, usize) {
    HERD.with_borrow(|herd| {
        let awake = guids.iter().filter(|guid| herd.places.contains_key(guid)).count();
        let beasts = herd.slices.iter().flatten();
        let noted = beasts.filter(|beast| beast.quiet_ms.iter().any(|note| !note.is_empty()));
        (herd.watched.holds(), awake, noted.count())
    })
}
""",
    "creatures/cycle/ctx/sensing.rs": """
pub(crate) fn held() -> (bool, usize, usize) {
    PREYS.with_borrow(|preys| {
        let with_prey = preys.factions.values().filter(|factions| !factions.is_empty());
        (preys.watched.holds(), preys.factions.len(), with_prey.count())
    })
}
""",
    "creatures/cycle/mod.rs": "\npub(crate) use ctx::sensing::held as preys_held;\n",
    "pass/bearers.rs": """
pub(crate) fn held() -> (bool, usize) {
    BEARERS.with_borrow(|held| (held.watched.holds(), held.auras.as_ref().map_or(0, |auras| auras.len())))
}
""",
    "gameobject/environment.rs": """
pub(crate) fn held() -> (bool, usize, usize) {
    CELL_TRAPS.with_borrow_mut(|held| {
        let cells = held.cells.held();
        let with_trap = cells.values().filter(|traps| !traps.is_empty()).count();
        (held.watched.holds(), cells.len(), with_trap)
    })
}
""",
}

FAULTS = ("stale pass memo", "a creature with a note had", "panicked", "development patch", "already borrowed")
SETTLE_S = 4
LEG_S = 8


def run(cli, root):
    host = SimpleNamespace(http_port=3000, database="lyracore")
    owner = root / ".lyracore/native-owner-token"
    log = root / ".lyracore/logs/spacetime.log"
    module = root / "module/src"
    table = []

    def status():
        result = json.loads(request(host, "native/reload"))
        return result["session"], result["generation"], result["patch_revision"]

    def ready():
        if not owner.exists():
            return False
        host.token = owner.read_text().strip()
        try:
            return bool(json.loads(request(host, "sql", "SELECT * FROM game_realm"))[0]["rows"])
        except (OSError, AssertionError):
            return False

    def wait(check, timeout, interval=0.02):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            assert process.poll() is None, "dev watch exited"
            assert not process.refused, "dev watch refused an update"
            if check():
                return
            time.sleep(interval)
        raise TimeoutError("no reload")

    def call(reducer, *args):
        return request(host, f"call/{reducer}", json.dumps(args))

    def since(start):
        with log.open("rb") as file:
            file.seek(start)
            return file.read().decode(errors="replace").splitlines()

    def forgets():
        """How often the Host made the rules forget all, by cause."""
        url = f"http://127.0.0.1:{host.http_port}/v1/metrics"
        metrics = urllib.request.Request(url, headers={"Authorization": "Bearer " + host.token})
        with urllib.request.urlopen(metrics, timeout=30) as answer:
            lines = answer.read().decode().splitlines()
        counts = Counter()
        for line in lines:
            if line.startswith("spacetime_native_forgets_total{"):
                counts[re.search(r'cause="([^"]*)"', line)[1]] += int(float(line.rsplit(" ", 1)[1]))
        return counts

    def failures(start):
        """What the database logged since `start`: here an audit names what differs."""
        lines = request(host, "logs?num_lines=2000").decode(errors="replace").splitlines()
        records = [json.loads(line) for line in lines if line.startswith("{")]
        return [str(record.get("message")) for record in records if record.get("ts", 0) >= start * 1e6]

    number = 0

    def state():
        nonlocal number
        number += 1
        # The first call after a reset only registers the watchers of the trap cells.
        call("debug_round_step")
        call("debug_round_step")
        start = log.stat().st_size
        call("debug_round_state", number)
        head = f"round state {number} "
        lines = []
        wait(lambda: lines.extend(line for line in since(start) if head in line) or lines, 10)
        return json.loads(lines[0].split(head, 1)[1])

    def held_well(held):
        return (held["players"] >= 1 and held["wrong_auras"] == 0
                and held["herd"] and held["bearers"] and held["preys"]
                and held["traps"] and held["cells_with_trap"] == 1
                and held["awake"] == held["creatures"] and held["notes"] > 0)

    def in_use():
        """Waits until the round holds what it reads. Then only a watcher tells it of a change."""
        for _ in range(20):
            held = state()
            if held_well(held):
                return held
            time.sleep(0.3)
        raise AssertionError(f"not in use: {held}")

    def look(start, expect="", allow=()):
        """What the round holds agrees with the rows, and the audit found nothing. A fault that the edit
        plants must show."""
        began, told = time.time(), forgets()
        before = in_use()
        call("debug_round_plan", number)
        time.sleep(SETTLE_S)
        assert any("round change: a failure" in line for line in since(start)), "no failed call"
        # A round that a planted panic ended holds nothing until the next one.
        for _ in range(4):
            held = state()
            if held_well(held):
                break
            time.sleep(0.8)
        resets = forgets() - told
        print("resets of the rules:", dict(resets), flush=True)
        assert (resets["failed_call"] > 0) == ("stale" in expect), "a call of the rules failed"
        lines = since(start) + failures(began)
        found = [line for line in lines if any(fault in line for fault in FAULTS)]
        print(json.dumps(held), flush=True)
        for line in found[:4]:
            print("   log:", line[:240], flush=True)
        unexpected = [line for line in found if not any(fault in line for fault in allow)]
        assert not unexpected, unexpected[0][:600]
        assert any(expect in line for line in lines), f"no {expect!r} in the log"
        assert held["creatures"] == before["creatures"] + 1, (before, held)
        assert "stale" in expect or held_well(held), held
        return held

    def edit(name, file, change, check=lambda held, lines, edited: None, expect="", allow=(), settle=0.):
        nonlocal current
        path = module / file
        base = path.read_text()
        text = base
        for old, new in change:
            assert text.count(old) == 1, (name, text.count(old), old)
            text = text.replace(old, new)
        for step, source in (("edit", text), ("back", base)):
            edited = step == "edit"
            print(f"== {name}: {step}", flush=True)
            began = time.monotonic()
            path.write_text(source)
            wait(lambda: status() != current, 1800)
            seconds = time.monotonic() - began
            was, current = current, status()
            assert current[0] == was[0], "another session"
            start = log.stat().st_size
            time.sleep(settle)
            held = look(start, expect, allow) if edited else look(start)
            check(held, since(start), edited)
            kind = "whole rules" if current[1] != was[1] else "function"
            table.append((name, file, step, kind, f"{seconds:.2f}", held))

    with watcher(cli, root, False) as process:
        wait(ready, 1800, 0.5)
        for reducer, *args in (["claim_operator"], ["install_guid_range", 0], ["debug_seed_scenario_fixtures"]):
            try:
                call(reducer, *args)
            except AssertionError as error:
                print(reducer, str(error)[:200], flush=True)
        start = log.stat().st_size
        call("debug_round_stage")
        time.sleep(LEG_S)
        current = status()
        print("== before any edit", flush=True)
        held = look(start)
        assert held["cells_with_prey"] > 0 and held["last_leg_ms"] < LEG_S * 1000, held
        table.append(("before any edit", "", "", "", "", held))

        def new_watcher(held, lines, edited):
            heard = sum("round watcher new" in line for line in lines)
            print("the new watcher wrote", heard, "lines", flush=True)
            assert (heard > 0) == edited, heard

        edit("a watcher prints each write", "creatures/herd.rs", [(
            "        herd.standing.remove(&unit.guid);\n",
            '        eprintln!("round watcher new {}", unit.guid);\n        herd.standing.remove(&unit.guid);\n',
        )], new_watcher)

        def preys(held, lines, edited):
            assert (held["cells_with_prey"] == 0) == edited, held

        edit("guards look for no creature", "creatures/cycle/ctx/sensing.rs", [(
            "    !unit.is_player()\n        && unit.owner_guid == 0\n",
            "    !unit.is_player()\n        && unit.entry == 0\n        && unit.owner_guid == 0\n",
        )], preys)

        def legs(held, lines, edited):
            assert (held["last_leg_ms"] > (LEG_S - 1) * 1000) == edited, held

        edit("nobody wanders", "creatures/cycle/mod.rs", [(
            "    if !home.wanders || leg_in_flight(tick.now_ms, c.leg_ends_ms) {\n        return;\n",
            "    if home.wander_yd >= 0. || leg_in_flight(tick.now_ms, c.leg_ends_ms) {\n        return;\n",
        )], legs, settle=LEG_S)

        edit("the update of the herd panics in one second of four", "creatures/herd.rs", [(
            "    let units = ctx.db.game_world_entity();\n    let cells = merged(\n",
            "    if ctx.timestamp.to_micros_since_unix_epoch() / 1_000_000 % 4 == 0 {\n"
            '        panic!("round fault");\n    }\n'
            "    let units = ctx.db.game_world_entity();\n    let cells = merged(\n",
        )], expect="round fault", allow=("panicked", "development patch"), settle=LEG_S)

        edit("control: a watcher forgets who moved", "creatures/herd.rs", [(
            "            herd.moved.insert(unit.guid);\n", "",
        )], expect="stale pass memo for the awake creatures", allow=FAULTS)

        edit("a constant, which needs the whole rules", "creatures/cycle/mod.rs", [(
            "const FORMATION_RETRY_MS: u64 = 3_000;", "const FORMATION_RETRY_MS: u64 = 3_001;",
        )])

    print("\n| Edit | File | Step | Loaded as | Save to loaded, s | Creatures | Awake | With a note | Last leg, ms ago |")
    print("|---|---|---|---|---:|---:|---:|---:|---:|")
    for name, file, step, kind, seconds, held in table:
        print(f"| {name} | {file} | {step} | {kind} | {seconds} | {held['creatures']} | {held['awake']} "
              f"| {held['notes']} | {held['last_leg_ms']} |")


def add_fixture(root):
    module = root / "module/src"
    with (module / "lib.rs").open("a") as file:
        file.write("\nmod round_fixture;\n")
    (module / "round_fixture.rs").write_text(FIXTURE)
    for name, text in HELD.items():
        path = module / name
        source = path.read_text()
        # Before the unit tests, which must stay last.
        at = source.find("\n#[cfg(test)]\nmod tests {")
        at = len(source) if at < 0 else at
        path.write_text(source[:at] + text + source[at:])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("cli", "core", "host", "scratch"):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(dir=args.scratch.resolve()) as directory:
        root = Path(directory)
        cli = args.cli.resolve()
        project(args.core, args.host, root)
        add_fixture(root)
        try:
            run(cli, root)
        finally:
            log = root / ".lyracore/logs/spacetime.log"
            if sys.exc_info()[0] and log.exists():
                print("\n".join(log.read_text(errors="replace").splitlines()[-60:]))
            subprocess.run([cli, "dev", "down"], cwd=root, check=True)
