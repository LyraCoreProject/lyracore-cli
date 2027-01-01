# LyraCore development CLI

This is the command reference for `lyracore`. It moved here from the LyraCore repository's
`docs/development-cli.md`. "This checkout" means the LyraCore checkout the CLI runs in.

> Looking for the walkthrough rather than the contract? **[`docs/quickstart.md`](https://github.com/LyraCoreProject/LyraCore/blob/main/docs/quickstart.md)**
> is the clone → running realm → connected client path, with prerequisites and troubleshooting.
> This page is the CLI's command and safety contract.

`lyracore` runs a local developer realm, imports content, manages Packages and inspects an
explicit production topology. It does not install Rust or SpacetimeDB or manage backups.
Host service administration lives in the separate [`lyracore-ops` tool](operations.md).

## Running it

From the repository root:

```bash
./lyracore doctor      # are the prerequisites present?
./lyracore dev up      # start (or reuse) the local stack
```

If you installed with [`install.sh`](https://github.com/LyraCoreProject/LyraCore/blob/main/install.sh), the same commands are `lyracore doctor` /
`lyracore dev up` from anywhere inside the checkout: `$HOME/.local/bin/lyracore` resolves the
checkout you are standing in and runs *its* pinned CLI. `./lyracore` is the form used throughout this
document; the two are the same program.

`./lyracore` installs the exact CLI commit pinned in **`.lyracore-cli-rev`** into the git-ignored
`.lyracore/cli/<rev>/`, then runs it. The first run for a new revision builds it; later runs exec
the cached binary. So the CLI version is a property of the checkout, not of whatever is on your
PATH.

The install fetches the CLI over anonymous **HTTPS** — no SSH key, no credential helper, nothing to
configure. (It used an `ssh://` remote with `CARGO_NET_GIT_FETCH_WITH_CLI=true` while that repository
was private, which meant a fresh clone's very first command failed for anyone but a maintainer.)

`lyracore version` and `lyracore --version` print one line without contacting the network.
A Release reports `version` and `core_commit` from `release.json`. A Source Checkout reports
the CLI version and its pinned commit when available.

**To bump the CLI:** put the new commit SHA in `.lyracore-cli-rev` and commit it.

## Releases

A **Release** is a prebuilt LyraCore for one platform. An **Official Release** is the one Core CI
builds on a tag; a **Custom Release** is the same thing made by `lyracore build` from a Source
Checkout, with that checkout's enabled Packages' Rust compiled into the Module. An Official Release
includes the prebuilt World Editor. A Custom Release can include it with `build --editor`.
A Release user installs no Rust and no SpacetimeDB CLI.

### `build`

`lyracore build [--version VERSION] [--out DIR] [--editor DIR]` runs in a Source Checkout and builds for the
machine it runs on: Linux builds Linux, macOS builds macOS, and the architecture follows the host.
It writes `DIR/lyracore-VERSION-OS-ARCH/`, the same folder as a `.tar.gz`, and the archive's
SHA-256 beside it. `DIR` defaults to `target/lyracore-release/`; `VERSION` defaults to
`custom-<first 8 characters of the Core commit>`.

It builds the Module with `debug_reducers` and no other feature, the importer, the Package checker,
the Native Host and the SpacetimeDB CLI from the patched checkout `dev up` uses, then downloads the
Bun that `datascripts/package.json` pins and checks it against `datascripts/bun-downloads.json`.
Downloads are cached under `.lyracore/downloads/`.

`--editor DIR` stages a prebuilt Meld binary for the Release's platform. Supply `Meld`,
`LICENSE` (Meld's `LICENSE-MIT` and `LICENSE-APACHE` combined), and `THIRD_PARTY_NOTICES.md`.
Relative paths are resolved from the Source Checkout root. A missing file fails the build.
A Custom Release build can omit the flag and needs no Go toolchain.

| Path | Contents |
| --- | --- |
| `release.json` | The manifest below |
| `bin/lyracore` | A shell launcher that refuses a machine the Release was not built for, then runs `libexec/lyracore` |
| `libexec/lyracore` | This CLI |
| `libexec/spacetimedb-standalone` | The Native Host |
| `libexec/spacetime` | The SpacetimeDB CLI, private to the Release |
| `libexec/lyracore-importer`, `libexec/lyracore-delta-check` | Core's importer and Package checker |
| `libexec/bun` | Bun |
| `libexec/meld` | The World Editor when supplied with `--editor` |
| `share/module.wasm` | The Module |
| `share/importer/` | `pull-vmangos.py`, its `vmangos.lock`, the import floors, `import-class-spells.sh` and `vmangos-source.sh` |
| `share/datascripts/` | The Datascript toolchain with its dependencies and Module typings |
| `licenses/` | LyraCore, SpacetimeDB (Business Source License 1.1), Bun and, when included, Meld |

`release.json` records `version`, `core_commit`, `os`, `arch`, `glibc` (the build machine's, which
is the oldest the Release runs on; `null` on macOS), `module_features` and `packages`, the Packages
whose Rust the Module carries. Official Releases also record `official_packages_commit`, the
collection revision checked against that Release. `bin/lyracore` compares `os`, `arch` and `glibc` with the machine and
prints a sentence instead of a loader error when they do not match. It does not check `libstdc++`,
which the Native Host also links; every glibc distribution from the same era ships one.

### Project folders

`lyracore init FOLDER [--http-port PORT]` makes a project folder: `packages/` and `.lyracore/`, plus `.import/` once
`import` runs. That is exactly what a Source Checkout git-ignores, so a project folder can later be
copied into a checkout. Keys, the publisher identity and the Realm's data live in `.lyracore/`;
`.lyracore/project.json` names the Release that runs the folder.

`lyracore` is a link to the Release that you installed last. In a folder that names another Release, it
looks for that Release beside itself, in `releases/`, and runs its `bin/lyracore` with the same
arguments. So a new Release changes nothing for a folder until [`lyracore
update`](#update-a-project-folder) runs there, and `lyracore --version` in a folder says which Release
runs it. `init` and `help` always run in the Release that the link names, and `update` starts there. If the folder's
Release is not installed, only `update`, `stop`, `status` and `logs` run there, and every other command
says what to do. An earlier Release refuses the commands and options that came after it.

#### Update a project folder

`lyracore update` moves a Realm to a later release of its line, such as from 0.1.0 to 0.1.1. Accounts,
Characters, the imported world, Packages and World Editor edits stay. `lyracore update --check` prints
the steps and the free disk that they need, and changes nothing. It fails if the disk has less.

##### Get the newer Release

The update first selects a Release:

- An installed one, if it is a later release of the folder's line. The newest one wins. This needs no
  network.
- Otherwise the newest full release of the line on GitHub.
- `--version VERSION` selects a Release. `--prerelease` also considers prereleases.

0.2 is not out yet. When it is, `lyracore update` offers it to a 0.1 Realm that is up to date. The Realm
keeps its database when it moves to 0.2. Read the release notes of 0.2 and the update guide, whose
address the command prints, before you answer. Type `yes` to download 0.2, or pass `--yes` in a script.
If you already downloaded 0.2, `lyracore update` asks before opening it again. `--version 0.2.0` follows
the same steps and still updates 0.1 first. `--check` names 0.2 when it is available and changes nothing.
Without a terminal, `lyracore update` only names 0.2 and succeeds, so a script that keeps your Realm up
to date goes on working.

If the last update of the folder did not finish, the update goes on with the Release that began it,
and downloads it if it is not installed. `--version` can name a later one of the same line, such as
one that repairs what stopped the update.

A Release that is not installed is downloaded to `releases/.download/`, beside the installed ones. The
update compares its SHA-256 with the published one, unpacks it, runs its `bin/lyracore --help`, which
refuses an unsuitable machine, and syncs it to the disk. Only then does it move to
`releases/lyracore-VERSION-OS-ARCH/`. If a step fails, the update deletes the download, and the Realm goes
on running. If the update dies, the next download deletes what is left. As in the installer,
`LYRACORE_DOWNLOAD_URL` replaces the folder on GitHub that holds the archive and its `.sha256`.

For an update within the line, the link `~/.local/bin/lyracore` moves to the selected Release if it
leads to an earlier or deleted Release in the same `releases/` directory. With `--check`, the update
names the Release and checks free disk for the copy and the start. The download needs space too.
When 0.1 opens 0.2, `lyracore start` still uses 0.1 until 0.2 moves the Realm.

##### Move the Realm

1. It checks that the Realm can be moved: that you own the project folder, the release line, the free
   disk, that the data holds no link and is on the disk of the project folder, that this
   machine still has the address of a Realm that runs, and that no systemd service runs the Realm. If a
   service does, it prints the three commands to use instead.
2. It stops the Realm, which saves every Character.
3. It copies `native-data`, `native-jwt`, `native-owner-token` and `project.json` from `.lyracore/` to
   `.lyracore/backups/update/`, and syncs the copy to the disk. No Host can start meanwhile. On Btrfs and
   XFS the copy shares its blocks with the original and takes almost no space. Elsewhere the check in
   step 1 asks for the size of the data plus 2 GiB.
4. It starts the Realm with the new Release. That publishes the Module and then calls
   `debug_repair_after_publish`, as every `start` does. If the repair fails, the update fails. The Host
   gets the environment of the update, not of your service. If you set variables for the Host, such as
   `LYRACORE_MODULE_LOG_DAYS`, set them for the update too.
5. If a world is imported, it applies the enabled Packages and runs `import check`.
6. It writes the new Release to `project.json`. From here on, the folder belongs to the new Release.
7. It keeps the copy as `.lyracore/backups/previous/`, which replaces the one from the update before, and
   leaves the Realm running or stopped as it was.

If step 4, 5 or 6 fails, the update stops the Host, puts the copy back and starts the old Release if the
Realm ran before. The data that the update left goes to `.lyracore/backups/failed/`, or to `failed-2/` and
so on if such a folder exists. No update deletes it, because players can have been in it. The next update
and `--check` name these folders. Delete them yourself. A restore only renames folders, so it also works
on a full disk.

An update can also die, for example in a power failure. `.lyracore/update.json` exists from the end of
step 3 to the end of step 7, and other commands refuse to run while it does. From the end of step 3 to
step 6, `project.json` names no Release, so the CLI of 0.1.0, which does not know `update.json`, refuses
the folder too.

| The update died | What is on the disk | What `lyracore update` does then |
| --- | --- | --- |
| Before or in step 2 | The data is untouched | It begins again. `lyracore start` with the old Release works too |
| In step 3 | The data is untouched, with a copy | The same. It deletes that copy and makes a new one |
| In step 4 or 5, or before step 6 is complete | Data that the new Release and players can have changed, and the complete copy | It goes on from step 4. If a step fails, the data stays as it is |
| In step 7 | The updated Realm, with the copy under one of its two names | It finishes the step |
| While it put the copy back | Each part is in `.lyracore/` or still in the copy | It puts the rest back |

The Host outlives an update that dies, and it takes players in from the moment that it starts. They can go
on in the new Release for hours. A later run therefore never puts the copy back by itself, unless the
update had already begun to do so. If Packages or `import check` fail in that run, the folder moves to the
new Release, and the update names the commands to repeat. If the start fails, the folder stays between the
Releases until `lyracore update` succeeds. The Release that began the update can finish it, or a later one
of its line. An earlier one changes nothing.

While another command uses the folder, such as `import`, `packages apply` or `editor`, the update refuses
to begin. Those commands refuse to run during an update. The CLI of 0.1.0 has no such lock, so let its
commands end before the first update.

##### Return to the copy

If the new Release cannot start and no later one repairs that, return to the copy yourself. This gives
up everything that players did since the update began. Run these commands in the project folder, as the
user who owns it. If a service runs the Realm, stop the service first.

1. Stop the Realm. The command can report that the Host did not confirm its last save. Go on if
   `lyracore status` does not show a Host that runs.

   ```bash
   lyracore stop
   lyracore status
   ```

   If something killed the update while it started the Host, `lyracore status` does not know that Host.
   `cat .lyracore/native-data/spacetime.pid` prints the PID of the last Host. If `ps -p PID -o args=`
   shows `spacetimedb-standalone` for that PID, run `kill PID` and wait until `ps` shows nothing.

2. Paste all of this into `bash` or `zsh`. It moves the data that the new Release changed to a new folder
   `.lyracore/backups/given-up-…`, moves the copy back and deletes the record of the update. It skips a
   part that the Realm never had.

   ```bash
   (
     set -e
     cd .lyracore/backups/update
     away=$(mktemp -d ../given-up-XXXXXX)
     for part in native-data native-jwt native-owner-token; do
       if [ -e "$part" ]; then
         if [ -e "../../$part" ]; then mv "../../$part" "$away/"; fi
         mv "$part" ../../
       fi
     done
     if [ -e project.json ]; then mv project.json ../../; fi
     rm -f ../../update.json
     echo "The data from before the update is back."
   )
   ```

3. Go on only if the last line says that the data is back. If not, the commands stopped at the first error.
   Solve that, then paste them again. They go on where they stopped.

4. Start the Realm with the old Release, which must be installed. Give the same options as before the
   update, such as `--lan IP` or `--vpn IP`, or start the service. You can delete the `given-up-…` folders
   later.

<!-- return-to-the-copy:end -->

To return to the data from before a successful update, do the same steps, with `backups/previous` in place
of `backups/update`. This loses everything that happened since the update.

The project file also stores the HTTP port. It defaults to 3000. Use
`lyracore init my-realm --http-port 13001` to choose another port. HTTP always listens on loopback.
`start`, `stop` and `status` need working `ps` and `kill` commands. Install `procps` on Debian or
Ubuntu, or `procps-ng` on Fedora.

On startup, the CLI allows up to five minutes for HTTP before publish and another five minutes
for the world authentication challenge after publish.

The CLI finds a project folder by walking up from the current directory, as it finds a checkout.
A checkout's own CLI refuses a project folder, and a Release's CLI refuses a checkout.

| In a project folder | In a Source Checkout |
| --- | --- |
| `start [--lan IP \| --vpn IP] [--foreground]` | `dev up [--lan IP \| --vpn IP]` |
| `stop [--forget]` | `dev down [--forget]` |
| `status` | `dev status` |
| `logs [--all]` | `dev logs` |

`start --foreground` is for a service manager. It starts the Realm in the same way, then stays until
the Native Host ends. It returns 0 if the Host saved every Character, for example after
`lyracore stop`, and 1 after a crash or a failed start. Stop a service with its service manager. A
`lyracore stop` in the first moments of a start can end the Host before it can confirm the stop, and
the service manager then starts the Realm again. In a systemd service of `Type=notify`, it
reports that the service is ready when the Realm is ready. It refuses a Realm that already runs.
Ctrl+C ends only this command and leaves the Host running; use `stop`.

`start` runs the Release's Native Host and publishes `share/module.wasm` with the Release's
`spacetime`; it builds and preflights nothing. Then it claims the operator, runs
`debug_repair_after_publish`, sets the Realm address and checks that the world listener answers
with an authentication challenge, as `dev up` does. It uses the Operator's token that the Host
writes at its first start, and never your own `spacetime login`. It prints one line saying the
Module runs with `debug_reducers`. Like `dev up`, it needs `openssl` to make the Native Host's signing keys.

`account create`, `account password`, `character gm`, `sql`, `config` and the `import` and `packages` commands work in a
project folder too. Every other command needs a Source Checkout, and `dev …` names its
project-folder equivalent.

`import` in a project folder runs the Release's importer and `share/importer/` scripts and writes
the World Source to `.import/vmangos`. It needs `python3` to fetch that source and says so before
it fetches anything.

Script and data Packages work in a project folder. Their Datascripts are copied to
`.lyracore/datascript-stage/` next to a link to the Release's `share/datascripts`, so the same
relative imports resolve as in a checkout, and the Release's Bun runs them. A Package with Rust
(`src/mod.rs`) is refused unless the Release's manifest lists it in `packages`; to change Rust,
work in a Source Checkout and `lyracore build` a Custom Release. `packages update` and
`packages enable` refuse such a Package before they change anything. A Release does not install a
Package's client content: `client sync` needs a Source Checkout.

## Commands

<!-- command-reference:start -->
```text
lyracore help [--all | COMMAND ...]
lyracore version
lyracore triage
lyracore doctor
lyracore build [--version VERSION] [--out DIR] [--editor DIR]
lyracore init FOLDER [--http-port PORT]
lyracore start [--lan IP | --vpn IP] [--foreground]
lyracore stop [--forget]
lyracore status
lyracore logs [--all]
lyracore bindings [--check]
lyracore preflight
lyracore publish [DATABASE ...] [--skip-preflight] [--server URL]
lyracore dev up [--single] [--lan IP | --vpn IP]
lyracore dev watch [--whole]
lyracore dev status
lyracore dev logs [spacetime|gateway] [--all]
lyracore dev check
lyracore dev smoke ACCOUNT CHARACTER [--password-stdin]
lyracore dev down [--forget]
lyracore account create USER [--password-stdin]
lyracore account password USER [--password-stdin]
lyracore character gm NAME true|false
lyracore sql QUERY
lyracore editor
lyracore import [--accept] [--client-data PATH] [--world-profile NAME] [--latest] [--no-vmap-approval] [--profile-shard PROFILE=SHARD ...]
lyracore import world [--accept] [--client-data PATH] [--world-profile NAME] [--latest] [--no-vmap-approval] [--profile-shard PROFILE=SHARD ...]
lyracore import check [--profile-shard PROFILE=SHARD ...]
lyracore import vmaps [--client-data PATH] [--profile-shard PROFILE=SHARD ...]
lyracore config
lyracore config set client-data PATH
lyracore client sync
lyracore client pack --out DIR [--zip]
lyracore packages add FOLDER|GIT-URL|NAME [--yes]
lyracore packages update [NAME] [--yes]
lyracore packages enable NAME
lyracore packages disable NAME [--yes]
lyracore packages remove NAME [--yes]
lyracore packages apply [DATABASE ...] [--check] [--yes] [--force-all] [--client-data PATH]
lyracore packages config NAME [KEY [VALUE]] [--new] [--database NAME ...]
lyracore packages build
lyracore packages check
lyracore packages list
lyracore packages new NAME [--from RUNG]
lyracore production status --server URI --gateway-log PATH --realm-core DB DATABASE ...
lyracore update [--check] [--version VERSION] [--prerelease] [--yes] [--reset-mirror]
```
<!-- command-reference:end -->

Use `lyracore help --all` for the complete descriptions, `lyracore packages --help` for a
command family, or `lyracore help packages apply` for one operation. Full and focused help
come from the same catalogue; tests keep the command list above in sync with it.

**The CLI shells out to nothing in `scripts/`.** It drives this checkout through its *files* —
`Cargo.toml`, `rust-toolchain.toml`, `module/`, `scripts/*.sh` (read, not run), `.wire-harness-rev`.
The shell scripts remain the authority for CI and for anyone driving the repo directly; the CLI's
job is to be usable in a checkout that has neither `scripts/` nor `adapters/`.

`import` is the one deliberate exception, and it is a different thing: `importer/scripts/` is not
private repo plumbing but **shipped tooling**, part of the importer the same way `module/src` is
part of the module. Those scripts carry post-ETL assertions tuned against real dumps over months;
`import` is a façade that adds ordering, a consent gate and per-stage diagnosis on top of them, on
the same path `publish` took before it was absorbed into Rust. A checkout without
`importer/scripts/` gets a named prerequisite error, not a silent no-op.

## `triage` — the facts for an agent or a bug report

```bash
lyracore triage
```

Prints the version, the kind of install, the system and its memory, the project folder's Release or the
checkout's commit, the Packages, the imported maps and the World Source commit. Then it adds the output of
`status` and `logs`, or of `doctor`, `dev status` and `dev logs spacetime` in a Source Checkout. It ends with
the sentence that gives a coding agent the
[triage playbook](https://github.com/LyraCoreProject/LyraCore/blob/main/docs/triage.md).

It only reads, sends nothing, and works outside a project folder and when the Realm does not start. A fact
that it cannot get becomes the error text in its place. When `start` or `import` fails, the error names this
command.

It replaces home folders with `~` or `<user>`, addresses other than loopback with `<address>`, and tokens in
the logs with `<token>`. It says whether a client folder is set, and not which. It cannot recognize the names
of Accounts and Characters in the logs, so read the text before you post it.

## `import` — the real world, on your machine

```bash
./lyracore import                                        # prompts for consent and for the client path
./lyracore import --client-data /games/WoW-1.12.1/Data   # prompts for consent only
./lyracore import --accept --client-data /games/…/Data   # scripted: consent answered in advance
```

**The consent notice is printed in full before any network access, client archive read, or database
write.** The CLI may first check that a supplied path and its required filenames exist; it does not
open those archives. The notice names GPL-2.0 migrations from `vmangos/core` applied over base data from
`brotalnia/database`, which has no license file. It states that the content describes Blizzard's
copyrighted game world and that LyraCore never distributes it or databases built from it. The
Operator supplies their own 1.12.1 client and is responsible for rights to those files. Only a typed `yes` or `--accept` proceeds; anything else exits 2 having run nothing.
There is no terminal-less default: `import` with no TTY and no `--accept` refuses.

A new import removes World Editor edits to spawns, patrols, gameobjects and
imported creatures, items and spells. Items, creatures and spells created
in the editor stay.

The CLI verifies the snapshot, finds the client’s `Data/` directory and prepares the importer.
A Release uses its prebuilt importer. A Source Checkout builds it with Cargo. For each
destination, the CLI runs the importer modes, re-arms runtime schedules and checks the content.
This gives six stages for a single Shard and twelve for the sharded fixture.

The importer arms gather pools in batches during world content loading. The full world also
loads the curated class trainer offerings after talents. Long modes and Verification print
their name and elapsed time every 30 seconds.

The fetch runs `python3 importer/scripts/pull-vmangos.py --locked`. It takes the snapshot in
`vmangos.lock`, which this version was tested with, and verifies its SHA-256 digests. The CLI prints
the commit and keeps the SQLite path and commit from that fetch for every stage and Shard.
A concurrent fetch cannot change this selection. If new values fall outside the Source Profile, the
importer skips affected content. Read the `World Source findings` summary at the end for
counts and affected tables. Missing tables or columns and incompatible types stop the import.

GitHub deletes the artifact 90 days after vmangos built it. The verified copy in `.import/vmangos/`
stays. To use that copy in another project folder, set `LYRACORE_VMANGOS_SQLITE` to its path and run
`import` there. The copy must match the locked SHA-256 digest.

`--latest` takes the SQLite archive of the current vmangos `db_latest` release and verifies it against
GitHub's SHA-256 digest. That snapshot is not tested with this version. `--pinned` selected the locked
snapshot in 0.1.0. It is still accepted and changes nothing. The two options together are refused.

Package spell reimports and the Datascript Base Snapshot read the last successful fetch
from `.import/vmangos/current.json`. Run `import` before those commands if no
fetch report exists. No source SQL is executed.

Server-issued Operator credentials reach importer subprocesses through a temporary SpacetimeDB
CLI config with owner-only permissions. The CLI removes that config when the import ends. The
global SpacetimeDB login stays intact.

The sharded destination plan is fixed:

| Destination | Profile | Spatial result |
| --- | --- | --- |
| `lyracore` | `alliance-eastern` | Human corridor, Dun Morogh and Loch Modan on map 0, plus Deeprun Tram map 369 |
| `lyracore-kalimdor` | `alliance-kalimdor` | Teldrassil and Darkshore on map 1 |
| `lyracore-instances` | `instances` | whole map 36 with required WMO geometry, no open-world terrain or navigation pass |

A single Shard uses `full-world` by default. The importer reads the map list from the snapshot.
`--world-profile alliance-single` selects the Alliance early game and maps 36 and 369.
`import check` and `import vmaps` reuse the recorded selection.
Every importer child names its destination and loopback SpacetimeDB endpoint. The world-content
mode loads the vmangos spell catalogue before the world AI, because the Module refuses EventAI
relay definitions that name a missing spell. That catalogue already supplies caster spells, so
Verification derives every referenced caster spell from `game_creature_spell_list_slot`,
`game_creature_cast` and `game_creature_spell` instead of maintaining an independent allowlist.

If a mode fails, later modes and later destinations do not start. The error names the destination,
profile and mode. Fix the cause and rerun the full command. Import families use clear-and-reload, so
the rerun repairs a partial family; the complete multi-destination operation is not atomic.

`lyracore import` enables collision after the first verified world import on a fresh Release
Realm. Use `--no-vmap-approval` to leave it off, or run the printed `set_vmap_enabled false`
command to turn it off later. Existing Characters, previous geometry imports and
`import vmaps` refreshes require Operator review. Keep collision off during import, then
use `approve_initial_vmap_import` with the reviewed active generation IDs for first approval
or `set_vmap_enabled true` to restore it. A refresh skips the Instance Pool.

The importer also has one Instance Vmap Slice named `deadmines-entry-exit`. A direct
`lyracore-importer --vmap <client Data/ dir> --world-profile instances` dry run resolves Map 36
through `Map.dbc` and reads only the two ADT tiles crossed by the entry, exit radius, and one-cell
collar. It reports the Map.dbc, WDT, ADT, WMO root, and WMO group identities, placement calibration,
supported floor samples, per-sample height changes, headroom, short collision probes, and the direct
collision ray. Applying this slice is refused unless the entry and every sample needed to reach the
exit trigger sphere are supported, the entry and supported endpoint match their authored route
heights, each height change is walkable, and those static probes are clear. Samples continue to the
trigger center for diagnostics; the center need not have a floor when the supported route has already
entered the trigger volume.
This establishes static geometry suitability, not actual Character movement. The private fixture
must exercise the ordinary Core route before the attended client check. Selected WMO groups that
reference active doodads are also refused until their nested transforms are supported. `import world` applies this slice to the Instance Pool; the separate `import vmaps` refresh
command still visits World Shards only. Map 36 terrain and Navigation
Coverage remain unavailable until archive-derived evidence supports a representation that preserves
its floors.

The automated repository checks cover destination plans, profile fences, canned SQL failures, and
synthetic importer rows. They do not read a real pinned dump or client archives. A lawful real-data
profile dry run, terrain and navigation extraction, vmap generation, and stock 1.12.1 client
playthrough remain Operator Verification; a successful plan or unit test is not evidence that those
checks passed.

One Verification runs from `cargo test` when you point it at your own client: with
`LYRACORE_CLIENT_DATA=<client Data/ dir>`,
`cargo test -p lyracore-importer alliance_eastern_terrain -- --ignored` runs the `alliance-eastern`
terrain dry run and asserts every Bounded Map Slice self-check is within tolerance, Loch Modan
included. Run it before an `--apply` after changing a profile anchor. It is an ignored test, so a
plain `cargo test` does not run it.

A `--client-data` path and its required filenames are checked **before** the consent notice is
answered, so a typo costs nothing; archive reads still start only after consent. The flagless run is
prompted for at stage 2, in order. Every stage runs from the checkout
root regardless of the directory you invoked `lyracore` from. Every stage's target database is
passed explicitly, never left to a script's default — that default is `lyracore`, and a silent one
is how a shard once had its spells written to a different database entirely.

## `config` — remembering your client-data path

```bash
./lyracore config                          # show what's remembered (or "(unset)")
./lyracore config set client-data PATH     # remember one
```

Stored in the git-ignored `.lyracore/config.json`, repo-local to this checkout — it is not your
`spacetime` login, and it is not shared across clones. `config set client-data` runs the same
validation `import` does (the install-root-vs-`Data/` check, the TBC-or-later rejection) before
writing anything, so a bad path is refused with the same diagnosis either command would give you.

Imports use `--client-data` first, then a valid path from `config.json`, then an
interactive prompt. A validated flag saves the canonical path when client data is
unset. If a different path is already configured, the flag applies to this run and
the CLI reports which path stays configured for commands such as `client sync`.
Use `lyracore config set client-data PATH` to change it. A validated prompt answer
is saved and can replace a stale path.

## `packages` — install, scaffold, and see what is installed

```bash
./lyracore packages add ~/src/my-package       # asks before it copies anything
./lyracore packages add ~/src/my-package --yes # answer the confirmation in advance
./lyracore packages add https://host/greeter.git   # clone a repository whose root is one Package
./lyracore packages add greeter                # bare name: resolve from the Official Package Collection
./lyracore packages list
./lyracore packages new my-package             # start from example-script
./lyracore packages new my-package --from example-rust
```

A Package is a drop-in folder under `packages/<name>/`. `module/build.rs` discovers it and compiles
its `src/` into the module wasm; `--pack-client` picks up its `client/` half. Installing one adds
code that runs inside the module with full access to every table in the database, so `add` is built
around saying so.

**Everything that can refuse the install happens before anything is copied.** The name must be one
the build accepts (`[a-zA-Z][a-zA-Z0-9_-]*` — the build maps `my-package` onto the module
`pkg_my_package` and panics on anything else). A Package must carry `src/`, `client/`, `data/`,
`scripts/` or `datascripts/`. When `src/` exists, `src/mod.rs` is required. The name must
collide with neither the enabled nor the disabled inventory, compared on the Rust identifier rather
than the folder name — `my-package` and `my_package` fold onto the same module.

Then it prints a **Trust Review** and asks. The review is a deterministic, read-only scan of the
candidate folder using a port of the build's own marker scan, so a commented-out or quoted marker
registers nothing here either. It reports tables, reducers, hooks, tick passes, character-owned
sweeps, addons, client overrides and Runtime Script sources. Runtime Scripts are named because they
run on the Realm once the Package is built. It also names Package-local Datascripts, which
`packages build` runs as trusted code on the author's machine. The review states plainly that
everything else in the Package's Rust is trusted code and that it is an inventory, not a security
guarantee.

On confirmation the folder is **copied, never symlinked**: a linked Package would compile from a
folder outside the checkout, so `preflight`, `publish` and `client sync` would each read whatever
that folder said at the time. A symlink anywhere inside the candidate is refused for the same
reason. A `.git` directory is skipped.

The install then writes a **Provenance Stamp** — `packages/<name>/.lyracore-package.toml`, holding
the Package Source, the Content Identity of what was copied, and the install time.
Server content runs `preflight`; a client-only Package skips the module build and is validated
when `client sync` or `client pack` packs its content. A Git Package Source records one key more: the exact commit that was installed.

**An argument that looks like a URL is a Git Package Source.** `https://`, `http://`, `ssh://`,
`git://` and the scp-style `git@host:path` are cloned. Everything else is a path on this machine, as
it always was, other than a bare word that resolves as neither (see below). The repository's root is
the Package, so the Package takes the repository's name without the `.git` suffix, and a repository
whose name the build would refuse is refused here. The clone lands in scratch space under
`.lyracore/`, and what gets installed is a copy of its tree without the `.git`. An installed Package
is a fixed tree, never a working copy. The clone needs credentials or it fails; it never sits
waiting on a hidden prompt.

**A bare word that is not a path on this machine is an Official Package Source.** `packages add
greeter` resolves `greeter` against the one Official Package Collection this CLI knows,
`LyraCoreProject/packages`, which holds several first-party Packages side by side, one top-level
directory each. An Official Release fetches the verified commit in its manifest. A Source
Checkout fetches the tag selected by its Package API version, such as `api-v1`. Releases with
no commit in the manifest use the tag for their Package API version. The CLI sends the named
directory through the same Trust Review and consent question as any other install, then discards
the clone. A missing commit or tag refuses the install before it changes the Package folder.
An unknown name is refused before anything is copied; a name that only differs
from one already in the collection by hyphen/underscore folding is named in the refusal instead of
installed in its place. The Provenance Stamp records the collection's URL and the exact commit the
directory was resolved at. `packages update` can advance the installed Package to the commit
selected by the current Release or Source Checkout, after the normal Trust Review and confirmation.

The command prints the next steps for the content it installed:

```bash
./lyracore packages apply # prepare and activate installed Packages
./lyracore client sync    # if the Package ships client content
```

A failed `preflight` leaves the copy in place, says the module on the node is unchanged, and names
the exact `rm -rf` that undoes the install — so you can fix the Package where it sits and re-run
`preflight` instead of starting over.

`packages list` reports, per Package: enabled or disabled, its Package Source, its recorded Content
Identity, whether the tree on disk still matches it (`clean` or `LOCALLY DRIFTED`), and what it
registers. A Package with no stamp — dropped into `packages/` by hand, or installed before this
command existed — renders as unrecorded rather than failing the listing.

`packages new NAME [--from RUNG]` fetches a Reference Package from the Official Package Collection.
The checkout's Package API version selects its tag, as with `packages add`. The default is
`example-script`, which needs no Rust. Other rungs are `example-client`, `example-data`,
`example-rust` and `example-all`. A missing tag or rung leaves the Package Inventory unchanged.

The command copies the source into `packages/NAME/`, renames Package names, Rust identifiers and
client filenames and prints its Trust Review. Server-content scaffolds run `preflight`;
client-only scaffolds are validated when packed. The Provenance Stamp keeps the
`scaffold` kind and records the chosen rung and exact collection revision. `packages update`
does not replace scaffolded code.

Rungs with Runtime Scripts or Datascripts need a lowercase Package name of at most 64 characters.
Each `<name>.<script file stem>` must also fit the 64-character Runtime Script name limit.

Generated artifacts and `script-ids.json` are omitted. The Runtime Script Toolchain assigns IDs
for the new Package when it builds the renamed sources. Before using a Datascript copy beside
another, choose distinct Package Spell IDs. Run `packages apply` to build and activate the copy.
A Datascript needs your own client data. Use `client sync` for client content. Scaffolding requires
network access to the collection.

## `packages enable`, `disable`, `remove` — taking a Package out of the build

```bash
./lyracore packages disable my-package        # tear down, then out of the build, still on disk
./lyracore packages disable my-package --yes  # answer the teardown question in advance
./lyracore packages enable my-package         # back into the build
./lyracore packages remove my-package         # delete a disabled Package, asks first
./lyracore packages remove my-package --yes   # answer the deletion question in advance
```

**Enabled is a location, not a recorded flag.** `packages/` is what the build discovers.
`.lyracore/packages-disabled/` is git-ignored local state the build cannot see. `enable` and
`disable` rename one folder between the two. Nothing can disagree with the filesystem about which
Packages the next build compiles.

Both directories are on the same filesystem, so the rename is atomic and each verb undoes the other's
move. The Provenance Stamp lives inside the folder, so it travels with the move and is never
rewritten: a re-enabled Package still reports its Package Source and still reads as `clean` rather
than drifted. `enable` never asks. `disable` asks before it runs Package Teardown, because teardown
deletes the Package's rows.

Name collisions fail before anything moves, on the Rust identifier rather than the folder name. A
disabled `foo_bar` cannot be enabled next to an enabled `foo-bar`, because both fold onto
`pkg_foo_bar`.

**`disable` runs Package Teardown for compiled Packages before it moves them.** Disabling takes the Package's tables
out of the schema, so the next publish removes them. SpacetimeDB refuses to remove a table that
still holds rows, and `lyracore publish` never passes the destructive wipe flag, so that publish
stops. Teardown prevents this. When the recorded dev stack is up, `disable` calls
`teardown_package` on every Shard of the recorded topology, then once more on each Shard. On each
Shard, teardown does these steps:

- It empties the Package's tables and deletes its Package Config.
- It stops the Package's hooks and tick passes until a build without the Package runs.
- It makes the Package's Characters Dormant Characters. They go offline and lose their live
  entities, and their Accounts and Characters stay.

`disable` asks before the teardown, and `--yes` answers in advance. If a Shard refuses, nothing
moves. The usual Refusal is a Package Character that is crossing
between Shards. Re-run `disable` when the crossing settles. When the stack is down, `disable` moves
the folder without a teardown and reports the Package's tables. The next publish then stops if
those tables hold rows; enable the Package, start the stack, and disable it again.

For a Package without compiled Rust, `disable` moves the folder without calling Package
Teardown. Data, Package Config, and Runtime Scripts already applied to the Realm remain in place.

The off path for a Package on a running Realm:

```bash
./lyracore packages disable playerbots   # asks, tears down every Shard, then moves the folder
./lyracore packages apply                # publish without its Rust and remove its artifacts
./lyracore client sync                   # only when the Package ships client content
```

`packages enable` followed by `packages apply` brings the Package back fresh: empty tables and default
Package Config. Its Dormant Characters stay as they are, and the Package creates new ones.

**`packages remove NAME` deletes, so it has gates.** It requires the Package to be disabled already,
and points at `packages disable` when it is not: the build has to stop compiling a Package before
the folder goes. It refuses a folder whose Content Identity no longer matches its Provenance Stamp,
and a folder with no readable stamp at all. Both are the same rule. This command may only delete
content that is recorded somewhere else, and local edits to an installed copy are recorded nowhere.
Save them outside the checkout first, or delete the folder by hand.

**None of the three publishes or synchronizes a client.** Each prints the steps it did not run.

## `packages update`

```bash
./lyracore packages update my-package        # advance one Package, asks first
./lyracore packages update                   # advance every Git or Official Package Source
./lyracore packages update --yes             # answer the questions in advance
```

Git Package Sources and Official Package Sources can be updated. With a name, other source kinds
are refused: a local folder has no remote revision to fetch, a scaffold contains code the author
owns, and an unknown source kind is not cloned. With no name, `update` selects both supported
source kinds from the enabled and disabled inventories.

A Git Package Source uses the recorded repository's current commit. An Official Package Source
uses the Release's verified commit or the applicable Package API tag and resolves the same Package
name there. A missing ref or Package refuses the update before changing the installed copy.

If the resolved commit matches the Provenance Stamp, there is nothing to do. A different commit
gets the same Trust Review and confirmation as an install, with both commits named.

**A folder that has drifted from its Provenance Stamp is refused, and nothing is discarded.** An
update replaces the whole folder, so it may only run when every byte in that folder is recorded
somewhere else. That is `packages remove`'s rule, for the same reason: local edits to an installed
copy are recorded nowhere, and neither command can get them back.

**The previous revision is kept until the new one is proven.** The old folder moves out of the
inventory and the new revision installs in its place. Enabled server-content changes run
`preflight`, including changes that remove server content. Disabled Packages remain disabled and
skip module validation, as do client-only changes. All candidates still undergo shape, source-drift
and Trust Review checks. The old folder is deleted only after the applicable checks pass. If anything fails, the previous revision goes back byte for byte,
the candidate is discarded, and the error names both commits. `update` publishes nothing and
synchronizes no client; it prints the steps it did not run.

Apply Package Deltas with `packages apply`, below.

## `packages config` — a Package's key-values, on every Shard

```bash
./lyracore packages config greeter                       # every key and its value
./lyracore packages config greeter greeting              # one value
./lyracore packages config greeter greeting "Hi there"   # write it to every Shard
./lyracore packages config greeter volume 3 --new        # create a key the Package never seeded
```

A Package Config row is one durable value a Package reads and the Operator edits. A Package seeds
its own defaults when it initialises, so the list shows real keys with live values.

**The rows are per-Shard state.** Every database of the fixture topology holds its own copy, and the
Module coordinates none of them. A write therefore goes to every Shard of the recorded topology, the
same set `packages apply` uses when no database is named. A read visits every Shard too: when they
do not agree on a key, the command names each Shard's answer instead of printing one of them. A
Shard with no row for the key reads as `(unset)`, which is the same kind of disagreement.

**The Module owns which keys exist.** Writing a key the Package never seeded needs `--new`, which is
the `allow_new` argument of `set_package_config`. Without it the Module refuses the write and names
the keys the Package does have; the command prints that refusal back unchanged. A Package name that
is not installed is refused before any Shard is read, with the installed list.

Reads go through `spacetime sql`, because `game_package_config` is a public table. The write calls
the Operator-gated `set_package_config` reducer over the same bearer-token path `dev up` uses to
claim the Operator, so the local realm has to be up and claimed.

**A failed write is not rolled back.** The command stops at the Shard that refused and names what
was written, what stopped it, and what was never touched. Re-running the same command after the
cause is fixed rewrites the Shards that already took the value, which changes nothing on them.

## `packages build` — Datascript typings, the typecheck gate, and artifact emission

```bash
./lyracore packages build
```

A **Datascript** is author-time TypeScript that describes game data. It is written against the
Module's own schema, so the names and types in it cannot drift from the Module. `packages build`
enforces that and, once a Package has a Datascript, turns it into a validated Package Delta. The
same command compiles a Package's **Runtime Scripts** into its Script Artifact.
The enabled source inventory determines the work: no sources means no Bun or schema generation;
existing artifacts are still validated and artifacts whose last Runtime Script source was removed
are retired. Runtime-script-only builds need Bun and the locked dependencies, but no schema
typings or Datascript typecheck. With Datascripts, the steps are:

0. `bun --version` must match the exact `engines.bun` pin in `datascripts/package.json`.
   A mismatch is a hard failure: the next steps run `bun install` and the locked `tsc`
   against the Bun on `PATH`.
1. `spacetime generate --lang typescript` extracts the schema **through the module wasm** and writes
   it to `datascripts/generated/`. Offline: it builds the module and reads it, and touches no
   database.
2. `bun install --frozen-lockfile` installs exactly what `datascripts/bun.lock` records. Frozen, so
   a build never silently resolves a newer dependency than the next author will get.
3. `tsc --noEmit` typechecks Core's Datascript project and each enabled Package's local Datascripts.
   The CLI extends Core's compiler configuration in a temporary file. No JavaScript is emitted.

Steps 1 and 3 are Datascript-only. Step 7 also validates source-free artifacts without a Bun
installation. Artifact production and identity recording continue as follows:

4. The Base Snapshot must already exist at `datascripts/generated/base-snapshot.json`, or the build
   fails fast with the exact `lyracore-importer --spell-snapshot` command to build one, once, rather
   than letting every Datascript fail with the same "cannot read" error in turn. Skipped when no
   Package has a Datascript: a Runtime Script reads no base data.
5. Each enabled Package runs `datascripts/src/<name>/*.ts`, then
   `packages/<name>/datascripts/*.ts`. Each directory runs in file-name order, with one `bun run`
   subprocess per file. The first failure stops the build.
6. Every enabled Package with an immediate `.ts` or `.lua` file in `scripts/` compiles its Runtime
   Scripts into one Script Artifact, one `bun run` subprocess per Package, in folder-name order.
   The builder is handed the
   Module's Event Binding catalogue, read from `lyracore-delta-check --print-events`, so a mistyped
   Event Binding fails with the file that holds it. Fail-fast, the same way step 5 is.
7. `lyracore-delta-check` traces every enabled Package's generated artifacts together, in one
   invocation, Package Deltas and Script Artifacts alike. This is the same authoritative Rust-side
   check `packages apply` runs before it writes to a Shard, so a Claim Conflict or a Runtime Script
   collision between two Packages is caught by the one implementation that also decides whether it
   may apply, not by a second, looser one.
8. A **Build Identity** sidecar is written next to each source-built artifact that just validated:
   the hashes `packages check` and preflight later recompute to tell whether it is still current.
   A source-free prebuilt Script Artifact has no local author inputs or sidecar; the authoritative
   checker still parses and traces it. Each kind records its own inputs — a Script Artifact's are
   its `scripts/` sources, optional Package-root `script-ids.json`, Runtime Script Toolchain and
   Bun pin.

A Package Delta this command emits is never committed: it is regenerated author-side on every
build and installed from source, the same way `datascripts/generated/` itself is git-ignored. A
Script Artifact is the one exception, since it is package-authored Lua with no client-derived
data, so a Package may commit it under `data/.generated/` to ship its Runtime Scripts. Commit
`script-ids.json` with the sources and Script Artifact so later builds keep the same IDs.

Generating **first** is what gives the gate teeth. Rename a column in the Module, run
`packages build`, and a Datascript still using the old name fails with the file and line to fix —
at author time, rather than at apply time.

Typechecking **before emission** carries the same reasoning one step further: a Datascript that
fails to typecheck should not run at all, so step 3 gates step 5 the way step 1 gates step 3.

The typings cover **core and installed Package tables alike**, and by construction rather than by a
second mechanism: `module/build.rs` compiles every enabled Package into the same module wasm, so a
table a Package registers is in the schema `spacetime generate` reads. Install a Package that
declares a table, re-run `packages build`, and its row type is in `datascripts/generated/types.ts`.

### The Datascript project

```text
datascripts/
  package.json     the checkout’s Bun, SpacetimeDB, and TypeScript pins
  bun.lock         committed — a fresh checkout resolves exactly these dependencies
  tsconfig.json    strict, noEmit
  src/             the Datascripts. `src/reference.ts` is the maintained reference Datascript
  generated/       written by step 1. NOT committed
  runtime-scripts/ the Runtime Script Toolchain — a Bun workspace, so one `bun install` covers both
```

`generated/` is git-ignored on purpose. It is a ~400-file, 2 MB projection of the module wasm that
`packages build` reproduces on every run. Committing it would put a large mechanical diff in every
schema change and create a second source of truth that can disagree with the Module. The Module is
the schema's authority.

`src/reference.ts` is the standing schema check. It names real columns, so it is the file that fails
when the schema moves under it. Keep it referencing real columns.

A Package can ship `packages/<name>/datascripts/welcome.ts`. It imports the authoring library as
`../../../datascripts/lib/index.ts`. The older `datascripts/src/<name>/` location still works.
The Build Identity covers both source directories, so editing either requires a rebuild.

### Bun is author-side only

`packages build` needs Bun only when enabled Package sources need compilation. `packages apply` runs that build when installed sources need new
artifacts. **An Operator applying a prebuilt Package needs no Bun and no Node.** Nothing in
`dev up`, `preflight`, `publish` or `client sync` invokes a JavaScript toolchain. That is why
`doctor` reports a missing or different Bun version as a warning and never as a launch blocker.

The exact version comes from `engines.bun` in the checkout's `datascripts/package.json`.
`doctor` and `packages build` print an install command for that version. Build Identities record
the same pin, so changing it makes existing source-built artifacts stale until rebuilt.
`packages check` reads the pin from disk and does not need Bun installed.

Datascripts are **trusted author-time code**, run from this checkout by the person who wrote them.
They are not sandboxed and are not described as sandboxed. `packages build` above is what turns one
into a Package Delta; `packages apply`, below, is what applies it to a Shard.

### Runtime Scripts — `packages/<name>/scripts/`

A **Runtime Script** is the opposite kind of code: Lua the Module runs *on the realm*, inside the
Runtime Script Host, with a Fuel Budget and no access to anything the Host did not hand it. Write
it in TypeScript, and the toolchain compiles it to Lua:

```text
packages/fire_nova/
  script-ids.json          stable IDs assigned by the Runtime Script Toolchain
  scripts/
    ember_echo.ts    compiled by the Runtime Script Toolchain
  data/.generated/
    fire_nova.script.json   the Script Artifact. Committed in the Official Package Collection
```

Runtime Script sources live in the Package's `scripts/` directory. Author-time Datascripts may
live beside them in `datascripts/`.

Each source declares an ordinary named function and registers it for one typed Event Binding:

```ts
function welcome(event: PlayerLoginEvent): void {
  send_chat(event.player, "Welcome to the realm.");
}

events.player.onLogin(welcome);
```

In 0.1, `scripts/*.lua` files with the same registration still build. LyraCore 0.3 removes them, so
write new scripts in TypeScript.

Each file has one Event Binding. Registration selects the function the Invocation calls with its
typed event. The toolchain captures registration in a local wrapper. It does not add Event Bindings
at runtime. The generated Lua returns the function's Script Answer.

The Runtime Script Toolchain assigns stable numeric IDs in the Package Script Range, 100,000 to
999,999. It writes them to the Package-root `script-ids.json`. Keep that file and commit it with
sources and the Script Artifact. Removed entries stay in the ledger so a later source does not
reuse their IDs. The Runtime Script name is `<package>.<file stem>`, so renaming the handler keeps
its name and ID.

The builder still accepts legacy `@event` and `@id` Script Directives for migration, until 0.3. It
preserves IDs from those directives or an existing Script Artifact with the same Runtime Script name. New
sources use typed registration and let the toolchain manage IDs. Optional `@priority` and
`@enabled` directives default to 0 and true. Use `//` comments in TypeScript and `--` in Lua.

`datascripts/runtime-scripts/runtime-script.d.ts` declares the typed events, Entity Handles and
Host Operations. `runtime-script.lua` provides Lua editor declarations from the same catalogue.
The Module owns the event catalogue, and the build reads it from
`lyracore-delta-check --print-events`.

The emitter rewrites one call shape. piccolo 0.3.3 passes an inline table constructor's element
count as an extra argument when the constructor is the last argument of a call, so `f({7, 8, 9})`
arrives as `f(table, 3)`. Transpiler output meets that shape constantly. Every emitted file
therefore opens with `local function ____tbl(t) return t end` and a trailing constructor is passed
through it. `module/src/runtime_script.rs` pins both the fault and the fix. A hand-written `.lua`
script must avoid that call shape.

Syntax errors and failures raised through `error`, `assert`, or a Host Operation name a line of the
**generated** Lua, the bytes the Shard holds, never a line of the TypeScript. There is no source
map, and a number pointing into a file no Shard holds would be worse than no number. Piccolo 0.3.3
does not expose a frame after a native VM fault unwinds or when the Host stops an unfinished fuel
step. Those diagnostics name the Runtime Script, Event Binding, failure kind, and interpreter
message, but no line. Adding generated-code instrumentation would change emitted Lua and Fuel
Budget accounting, so this Host does not guess.

Build one Package's scripts by hand the way `packages build` does:

```bash
bun run datascripts/runtime-scripts/build-scripts.ts fire_nova
```

The Official Package Collection commits sources, `script-ids.json` and Script Artifacts together.
An Operator can install prebuilt Lua without Bun. In a Core checkout, Script Artifacts are
git-ignored output and Build Identities detect changes to their author inputs. Keep
`script-ids.json` with the Package sources.

## `packages apply`

Native checkouts default to the single `lyracore` Shard. Package reads, Module publication,
schedule repair and artifact application use `.lyracore/native-cli.toml`. The local Native Host
must be recorded and running before the command starts. This command targets the local node on
port 3000; it does not inherit `publish --server` from another invocation.

Prepare and activate the installed Packages on a running Realm:

```bash
lyracore packages apply [DATABASE ...] [--check] [--yes] [--force-all] [--client-data PATH]
```

With no Shard names, native checkouts use `lyracore`; legacy checkouts use the recorded development
topology. Named Shards are used exactly as given. It never infers a production Shard list. Run it
from the checkout whose Module and Packages you intend to deploy, with an Operator identity on
each target.

The command checks Build Identities and builds missing or stale artifacts from installed sources.
A Datascript needs the pinned Bun version and your own client data. If its Base Snapshot is missing,
`apply` extracts one locally. Use `--client-data PATH` or `lyracore config set client-data PATH` to
select the client's Data directory. A current Script Artifact needs neither Bun nor client data.
Source-free Package Deltas must already have a current Build Identity; install updated source or
artifacts if they are stale. Generated Package Deltas remain local.

Before writing, the command validates artifacts, checks conflicts, reads every target's provenance,
and asks once for the planned Realm changes. `--yes` answers that confirmation in advance.
`--check` prepares local artifacts and validates the plan without publishing or calling a reducer.
Local generated files can change during a check.

If the Package Inventory contains Rust, or a target records pending Package Teardown, `apply`
publishes this checkout's Module. It runs preflight and repairs schedules on each published Shard
before continuing. Legacy checkouts also run the Loot Roll upgrade check. Rust Packages cause a
publish on every run, including disabled Packages whose code may still be deployed after an offline disable;
artifact provenance does not track compiled Rust. Disable a Rust Package through
`packages disable` before removing it so its tables and Characters receive Package Teardown.

Each Shard completes its publish and schedule repair, when needed, before applying artifacts.
Only then does the command continue to the next Shard:

- The spell Import Family reimports vmangos `spell_template`, then applies the enabled Package Deltas.
  Apply and `--check` require each stamped world Import Family to have the selected snapshot's
  `game_import_meta.source_sha`. On a classic-db Realm, complete `lyracore import` first, then
  rebuild Spatial Claims against the new Import Revision before applying Packages.
- The script Import Family reconciles `game_script` to the enabled Script Artifacts in one
  transaction. A script-only run needs no base import or Module publish.

A family whose Package Import records already match the enabled artifacts is skipped. For spells,
the records must also match the Shard's current base import. `--force-all` applies both families even
when they match. An empty enabled set removes previously applied Package spells and Runtime Scripts;
the confirmation names these removals.

A failure stops the run and reports completed and remaining work. Retry the printed command after
fixing the cause. Completed artifact families are skipped. A Module publish can disconnect clients;
a failed schedule repair names the published Shard and the repair command.

Other claim families use the importer's world-dump modes. This command owns spell and script
artifacts only. Client content is installed separately with `lyracore client sync`.

The old name, `packages replay`, is refused with a migration hint. It is not an alias because
`apply` can build sources and publish Rust Packages.

## `packages check` — is every generated artifact still current?

```bash
./lyracore packages check
```

`packages build` writes a Build Identity next to each source-built artifact. `packages check`
recomputes every recorded input from the checkout on disk right now and refuses, naming the
specific input, the moment one no longer matches. `preflight` folds the same report into its own
gate on `publish`'s behalf, so a stale artifact never reaches a Shard.

A Package Delta always has a sidecar. A source-built Script Artifact has one for its `scripts/`
sources, optional Package-root `script-ids.json`, Runtime Script Toolchain, and Bun pin.
A source-free prebuilt Script Artifact has no local author inputs or sidecar. `packages check`
still sends every Script Artifact through the
authoritative parser and tracer, so a malformed or conflicting prebuilt artifact never passes.

`datascripts/generated/` is regenerated fresh, every run, with the same `spacetime generate`
invocation `packages build`'s typegen step uses, so a Module schema change makes a committed
artifact stale even on a clean checkout that never ran `packages build` itself. The typings are an
input of a Package Delta alone, so a checkout shipping only Runtime Scripts skips that step and
builds no module wasm. Nothing else is regenerated: this command never runs Bun and never re-emits
anything, so it needs neither Bun nor a Base Snapshot to do its job.

A missing Base Snapshot is reported and does not fail the check: the snapshot is the Operator's own
client-derived data, and a CI machine holding none cannot regenerate one to compare against. A Base
Snapshot that is present and no longer matches its recorded hash is a real mismatch and fails like
any other input. A missing sidecar is stale for a Package Delta or a Script Artifact with sources.
For a source-free Script Artifact it is the prebuilt contract, not a skipped parser check.

A checkout with no Packages at all, or none carrying a generated artifact, is a clean no-op.

`packages check` runs against a Package Delta sitting uncommitted in your own checkout: only a
Script Artifact is ever committed, so that is where the drift responsibility lives too — an
author regenerates and re-checks locally, and the Official Package Collection's CI refuses a
Package Delta it finds committed rather than checking it.

## UI Transforms — a Package's edit inside a stock UI file

A Package's `client/mpq/` tree replaces a stock file whole. When two Packages need the same file,
that does not work: one of them has to own it. A UI Transform is the other way in. It is an
anchored edit, declared in `packages/<name>/client/ui-transforms.json`, and several Packages may
edit one file as long as their anchors do not overlap. `client-patch/ui-transforms.json` works the
same way for a checkout-wide edit.

```json
[
  { "path": "Interface/FrameXML/LootFrame.lua",
    "after": "function LootFrame_OnLoad()",
    "insert": "\tPkgLoot_OnLoad();\n" },
  { "path": "Interface/FrameXML/FrameXML.toc",
    "before": "LootFrame.xml",
    "insert": "PkgLoot.lua\nPkgLoot.xml\n" },
  { "path": "Interface/GlueXML/GlueXML.toc",
    "replace": "AccountLogin.xml",
    "insert": "AccountLogin.xml\nPkgGlue.lua\n" }
]
```

Each entry names one `path`, one anchor, and the `insert` text. `path` accepts either slash
direction, must sit under `Interface/FrameXML/` or `Interface/GlueXML/`, and must end in `.lua`,
`.xml` or `.toc`. The anchor is exactly one of `before`, `after` or `replace`. Its text must occur
exactly once in the Baseline: zero occurrences refuses as "anchor not found", several as an
ambiguous anchor, and both name the Package, the file and the anchor text.

`client sync` resolves every anchor against the untouched Baseline before it applies anything, then
applies the edits in the order their anchors appear in the file. The composed result therefore does
not depend on which Package the walk reached first. Two edits whose anchor ranges intersect have no
correct merge and refuse, naming both Packages. A path one Package overrides whole from its `mpq/`
tree while another edits it by transform refuses the same way: a file is replaced or patched, never
both.

The Baseline comes out of your own client's UI archives, read in load order: `interface.MPQ`,
`<locale>/locale-<locale>.MPQ`, `patch.MPQ`, `patch-2.MPQ`, `<locale>/patch-<locale>.MPQ`,
`<locale>/patch-2-<locale>.MPQ`. Archives your client does not have are skipped, and the not-found
message lists every one searched. `patch-3.MPQ` is never read: it is the packer's own previous
output, so composing against it would apply each edit again on every run. The composed file carries
a header comment naming the Baseline hash and the transform hash, so the same client and the same
declarations rebuild byte-identical output.

That output is your client's own bytes with the edits in them, which makes it baseline-derived. It
reaches your client through `client sync` alone. `client pack` refuses a checkout that declares any
UI Transform at all, and names the Package and the file it declared.

## `client sync` — push client content to your own client

```bash
./lyracore config set client-data /games/WoW-1.12.1/Data   # once, if `import` hasn't already
./lyracore client sync
```

A thin wrapper around `lyracore-importer --pack-client <client Data/ dir> --apply` (core repo,
`importer/src/pack_client.rs`): it builds `patch-3.MPQ` from `client-patch/` plus every enabled
Package's `client/` directory, installs the addons into `Interface/AddOns/`, and clears the `WDB/`
cache — so a change to a Package's client-side UI reaches your own client in one command. Refuses
before touching anything if `config set client-data` was never run, naming that command as the fix.

Collision and licensing-firewall failures — two Packages shipping the same archive path or the same
addon name, or a raw `.dbc`/`.MPQ` committed where only our own assets belong — are caught before
any file is written to your client, and name both sources.

There is no managed-content ledger and nothing here deletes an addon. When a Package that used to
ship an addon is disabled or removed, `client sync` warns (best-effort) that the addon it installed
earlier is still sitting in your `Interface/AddOns/` and names the Package — removing it is your
call, by hand. An addon `client sync` never installed (yours, or a third party's) is never flagged.

This is also where a declared UI Transform is composed and packed, against the Baseline in your own
UI archives.

Packaging any of this for someone other than the Operator running the command is `client pack`'s
job, below. It packs strictly less, because a baseline-derived file never leaves this machine.

## `client pack` — build the artifact a player installs

```bash
./lyracore client pack --out ./client-pack
./lyracore client pack --out ./client-pack --zip
```

`client sync` fills your own client. `client pack` builds the Client Artifact instead: a directory
tree a player copies over a stock 1.12.1 install.

```text
<DIR>/
  lyracore-client-pack.json     the manifest, written last
  Data/patch-3.MPQ              only when a source ships at least one mpq/ file
  Interface/AddOns/<Name>/
```

Under it sits `lyracore-importer --pack-out <DIR>` (core repo, `importer/src/pack_client.rs`),
which collects the same sources `client sync` collects and opens no client at all.

The licensing firewall holds by provenance. Only package-authored bytes, the ones an author
committed under `client-patch/` or `packages/<name>/client/`, may enter the artifact. A DBC overlay
and a UI Transform output are both computed from the Operator's own client, so `--pack-out` refuses
each by name and writes nothing. That is why an artifact's `Data/patch-3.MPQ` carries no DBC while
the one `client sync` installs does.

`--out` resolves against the checkout root when it is relative. It is refused inside the configured
client-data path and inside `packages/`. A directory that already holds files and no
`lyracore-client-pack.json` is refused as well, because this command did not create it. A directory
that does hold that manifest is a prior artifact, and it is cleared before the repack.

The manifest is written last, so its presence means the artifact is complete. It records `format`
(`1`), `packed_at` (UTC, RFC 3339), `core_revision` (`git rev-parse HEAD`, or `unknown` when that
fails), one `packages` entry per enabled Package (`name`, `source_kind`, `source`, `revision` from
its Provenance Stamp, and a `content_identity` computed fresh at pack time), and `contents`, every
packed file's relative path, sorted.

`--zip` also writes `<DIR>.zip`, by running the system `zip` binary with `<DIR>` as its working
directory. Neither repo carries a zip library, so a machine without the binary gets that named as
the reason, and keeps the directory that was already built. A `<DIR>.zip` this command did not
write is refused rather than overwritten.

## `bindings`

Run `./lyracore bindings` before a Gateway Cargo build or editor check on a fresh Core checkout.
It generates private Rust bindings from the local Module with `debug_reducers`, using the pinned
Rust and SpacetimeDB tools. Schema generation and CLI publishing take Rust flags from the
checkout's Cargo configuration and ignore ambient Rust-flag overrides. It does not contact a Realm. `dev up` prepares them before its Gateway
build, and the publish upgrade check reads the prepared schema.

Files live under `.lyracore/generated/gateway/`, outside the source tree. Repeated preparation
reuses output while source and generated-file hashes match. Module and workspace sources, installed
Package sources, the Runtime Script event catalogue, Cargo configuration and lockfile, and tool
pins determine freshness. A failed generation leaves the previous complete output in place.

`./lyracore bindings --check` checks existing output without running Cargo or SpacetimeDB and
prints JSON with `directory` and `watches`. Core's Gateway build script uses that contract through
the installed pinned CLI. Missing or stale bindings stop the build with preparation instructions.
Deleting `.lyracore/generated/gateway/` clears the generated cache, including old directories kept
for compilers that were already running.

## `preflight` — the offline deploy gate

```bash
./lyracore preflight
```

The same five checks the maintainers' internal preflight script runs, in the same order, with the
same fail-every-check-then-report behaviour, and it touches **no node** — no publish, no call, no
sql, so it is safe against a live stack:

0. `rustc` and the `spacetime` CLI **exactly** match the versions this checkout pins
   (`rust-toolchain.toml`, `module/Cargo.toml`). Exact, not a floor — `doctor` asks for a minimum,
   a deploy gate cannot, because a CLI *ahead* of the pin publishes a schema this repo never tested
   against. A missing or drifted CLI is a hard failure but does **not** skip checks 2–3.
1. the module builds with `--features=debug_reducers` — the feature a publish bakes in and the
   default test config never compiles.
2. real offline wasm schema extraction (`spacetime generate` into a scratch directory that deletes
   itself). `PREFLIGHT_SKIP_SCHEMA=1` still skips it where `spacetimedb-standalone` is unavailable.
3. every `#[client_visibility_filter]` names real tables and columns. Ported to Rust from an
   internal Python script, so **`python3` is no longer a prerequisite**; the port was verified
   differentially against the Python over the real module (same verdict and same message on every
   mutation tried).
4. a script with a configurable `DB` target threads it into every tool it drives.

## `publish` — the one correct deploy

```bash
./lyracore publish                                    # every database of the active fixture topology
./lyracore publish lyracore lyracore-world-1 realm-core   # several shards, in order
```

In legacy checkouts, omitting names publishes every database in the recorded fixture topology.
An active single fixture has one database. An active sharded fixture uses all of its databases.
Without a recorded fixture, the command uses the default sharded topology. Explicit names select
exactly those databases, in the order given.

Legacy checkouts render `spacetime publish -s local -p <checkout>/module
--build-options=--features=debug_reducers --yes <DATABASE>`. The command runs `preflight` first,
then publishes databases in order and stops at the first failure.

Database names cannot start with a flag. The CLI refuses destructive wipe flags and unknown
options before starting a process. `--skip-preflight` skips offline checks. Legacy checkouts still
prepare bindings and check Loot Roll upgrade readiness.

Native checkouts publish one Shard named `lyracore` by default, using
`.lyracore/native-cli.toml` for the publisher identity. They do not run the legacy multi-Shard
upgrade checks. To target a separate native node on the same machine, use:

```bash
./lyracore publish --server http://127.0.0.1:13000
```

`--server` requires a native checkout and its private publisher configuration. The URL must use
HTTP, a numeric loopback address and a nonzero port. It cannot include credentials or a path.
Without this option, native publishing targets `http://127.0.0.1:3000`. All native publishes
require the private publisher configuration before any command runs. Publishing to port 3000
requires a recorded Native Host with a matching live process identity that holds the port.
A stale `native_runtime` flag is insufficient. Stop recorded legacy processes with `dev down`,
then use `dev up` to create the native Realm. An explicit target on another port can use an isolated
native node while the legacy runtime remains recorded.

`account`, `character`, `sql`, `import`, `dev check`, `dev smoke`, `packages config` and `packages
disable` of a compiled Package need the recorded Native Host too, because they send it the Operator's
token. The CLI checks again before each request and each tool that gets the token. `publish --server`
to another port is the exception: the CLI sends the token to the node that you name.

A Host that runs as a service of its own has no record here. On Linux these commands use it if it runs
as the same user as the CLI and no Host is recorded. `publish` to port 3000, `packages apply`, `dev
watch` and `editor` still need the recorded Host.

[`docs/danger-zones.md`](https://github.com/LyraCoreProject/LyraCore/blob/main/docs/danger-zones.md)
remains authoritative for deployment and data migrations.

## `production status` — read-only evidence for a named topology

```bash
./lyracore production status \
  --server local \
  --gateway-log /tmp/gw.log \
  --realm-core lyracore-realm \
  lyracore lyracore-world-1 lyracore-instances lyracore-realm
```

This command does not infer production from the contributor fixture. The server, log path,
realm-core, and complete database set are required. The server value is forwarded unchanged to
SpacetimeDB inventory and schema probes. The command checks that every named database is reachable,
isolates the latest gateway-start segment, compares configured and expected topology, requires a
distinct coordinator connection per database, and verifies realm-core plus logon/world listener markers.
Address and missing-occupancy signals are warnings; unreachable databases, missing connections,
startup errors, or missing listeners fail the command. It performs no publish, reducer call, SQL
write, or service action. It is the canonical log parser for the production runbook; verify the
operating system's actual sockets separately.

Runtime files live in the git-ignored `.lyracore/` — `state.json` for the processes the CLI started,
`logs/{spacetime,gateway}.log`, and `coordinator-token` (mode `0600`) if this host had no
`spacetime login` and the CLI minted a local identity for it.

## Native Host startup

A Core checkout with `native-host/prepare-host.py` selects the native runtime. `dev up` builds
that pinned host, starts its HTTP endpoint on `127.0.0.1:3000`, and opens the logon and world
listeners on ports 3724 and 8085. `--lan` and `--vpn` change only the two game listener
addresses. The host owns all three listeners. No Gateway process starts.

Startup runs preflight, publishes one Shard named `lyracore`, claims the Operator, installs its
GUID range and sets the Realm address. It checks for an actual WoW world authentication
challenge before reporting success. A restart keeps the Realm's name, type and time zone.

The Host answers HTTP a while before the Realm is up. The Module first puts back every Creature of
an imported world, which takes the Host up to a minute on a cold disk. `start` and `dev up` wait for
that, say every ten seconds how long it has taken, and give up after 300 seconds without stopping
the Host. If the Host process exits, they fail at once and show the end of its log.

`stop` and `dev down` succeed only if the Host confirmed that it saved every Character. The Host has
10 seconds for that. If it did not, the command fails and says so: at the next start a Character can
be back at its last save. They also fail if the Host still runs after 15 seconds.

Publishing and Operator calls use the same retained identity. The CLI names
`.lyracore/native-owner-token` to the Host in `LYRACORE_NATIVE_OPERATOR_TOKEN`. The Host writes a
token to that file at its first start, and lets only the owner of that token create a database. The
CLI copies the token to its publisher configuration, `.lyracore/native-cli.toml`. Both files have
mode `0600`. If a Realm has a database and its token file is gone, `start`, `dev up` and `update` refuse,
because the Host would make a new token, and that one does not own the Realm. If `native-cli.toml` or a copy
in `.lyracore/backups` still has the token, the message has the command that brings the file back. If those
copies hold different tokens, the message names them all and recommends none. Native publishes target the
explicit loopback URI.

Native startup requires OpenSSL 3 or newer on PATH. Before starting the Host, the CLI creates a
persistent P-256 JWT key pair in `.lyracore/native-jwt`. The directory has mode `0700`, and both
key files have mode `0600`. Restarts reuse the private key and compare its derived public key to
the retained one. A missing public key is derived from the private key. A public key without its
private key, corrupt key material or a mismatched pair stops startup without replacing existing
keys. The Host receives this directory through `--jwt-key-dir`; a certificate authority already
set in `native-data/config.toml` retains precedence.

`doctor` checks the same OpenSSL requirement for native checkouts. A missing command, LibreSSL,
or an unsupported version is a blocking failure with a link to the installation instructions.
The check reads the version only; it does not create or change signing keys.

Native state lives in `.lyracore/native-data`; startup creates a new local Realm there. It does
not merge data from the old Shards. Stop a recorded legacy runtime with `dev down` first. An
unrelated process on any required port causes startup to stop before publishing. The CLI records
the Native Host before publishing, so `dev down` can still stop it after a later step fails.

`publish` without names, content imports and Character operations select the single Shard for
native checkouts. `account create` computes the SRP salt and verifier locally and calls the Module
over authenticated loopback HTTP. It does not build or invoke a Gateway binary. The password stays
out of process arguments and HTTP requests.

`dev status` reports the host and its listeners. `dev logs` shows the host log, and `dev down`
stops the recorded host. Repeating `dev up` reuses a healthy native runtime. Changing its listener
addresses requires `dev down` first. `--single` remains accepted and has no effect on native startup.
The Native Host runs in a separate process group. Ctrl+C during startup leaves it running; use
`dev down` to stop it.

## Development reload

```bash
./lyracore dev watch
```

`dev watch` starts or reuses a loopback Native Host with `LYRACORE_NATIVE_DEV=1`. It requires
`native-host/dev-reload.patch` in Core and the checkout's pinned `spacetime` CLI. An existing normal
Host causes a refusal with `dev down` advice. Watch never restarts that Host. Normal `dev up`
keeps its existing startup path and preserves Development reload when it reuses a running Host.
`.lyracore/state.json` records this mode as `native_hot_reload`; older state defaults to false.

The first watch build uses the development artifact, including on a fresh local Realm. It does
not run the release preflight or build the Host for each edit. With `--whole` it runs this build
from the Core root with `CARGO_TARGET_DIR=.lyracore/dev-reload-target`:

```text
cargo rustc --locked --lib --crate-type=cdylib -p lyracore-module --target wasm32-unknown-unknown --profile dev-reload --features=debug_reducers
```

Without `--whole` it runs the same profile and features from `.lyracore/dev-reload-source/`, for a
small crate that links the base and the patch crate. See [Patched functions](#patched-functions).

Core owns the incremental `dev-reload` profile. Build scripts and procedural macros use
optimization level 3. The watcher emits only the WASM library; Rust tests retain the normal
library build through their own commands. Watch publishes the resulting
`wasm32-unknown-unknown/dev-reload/lyracore_module.wasm` from that target directory using the
retained native publisher identity. Its token must match the private `native-cli.toml` written
at startup. It sends one authenticated request with the WASM bytes:

```text
PUT http://127.0.0.1:3000/v1/database/lyracore?host_type=Wasm&clear=false&policy=Compatible
```

This skips the CLI's separate pre-publish request. The Host checks the definition while applying
the update. Inside the transaction it checks that the installed program hash has not changed.
It never clears existing state. The HTTP
client accepts literal loopback addresses only, disables proxies and redirects, and gives publish
up to 180 seconds. A compatibility or authorization refusal reports the Host's reason. A 5xx,
lost response or invalid confirmation reports an unknown outcome. Watch does not retry that
request automatically.

### Patched functions

rustc repeats most of its work for the whole Module crate on every build, however small the edit.
So watch builds the Module once as a library, the base, and builds an edit that changes only
function bodies as a patch:

1. It writes the changed functions to a second crate that depends on the base, each on the line
   it has in your file, and compiles that crate alone.
2. It lays the compiled functions out as a patch: a small WASM that imports the memory, the
   function table and the stack pointer of the installed Module. Where each function and static
   of the base is comes from the symbol table of the last whole build, so the linker does not
   run.
3. It sends the patch to the publish address. The Native Host loads it into every instance of
   the installed Module, which stays installed: nothing is published, and no table is touched.

For this the whole build is changed after it links. Every function of the Module crate that an
edit can replace starts by reading its redirect word, and calls the function in that table slot
when the word is set. A patch sets the words of the functions it replaces. Every function is in
the function table, so a patch can call any of them.

Watch prints `Building N changed function(s)...` for such a build, and `Module updated with N
function(s) patched`. Each patch is built against the last whole build and replaces the one
before it: N counts every function that differs from that build.

A patch also holds a new free function, when the changed functions of the same file are the only
ones that call it. The new function replaces none, so N does not count it. It can be generic. A
call from another file builds whole: the base that file is compiled against has no such function.
Watch does not see a file that imports the edited one with `*` and already used the name of the
new function for something else. That file keeps its meaning until the next whole build.

Step 2 falls back to the linker when a changed function needs something the base does not
hold, for example a function of a dependency that nothing called before. That link takes about
a second longer. When the Native Host refuses a patch, watch publishes the whole Module with the
same functions replaced.

A patch runs no `__update__` and no `debug_repair_after_publish`, since the Module's tables
are the ones installed. The Host holds a patch in memory. A whole publish ends it, and watch
publishes a whole build when it starts. A Host that restarts under a running watch runs the last
whole build until the next save.

Any other edit builds the whole Module again and names the reason, for example
`Building development Module (module/src/chat.rs: the signature of addon_payload changed)...`.
These build whole:

- a new item other than a free function, a removed or renamed item, and a change to a signature,
  type, constant, static, macro or attribute;
- a new function that is a reducer or `extern`, has an attribute other than `inline` and the ones
  below, or declares a `static` in its body;
- a new function with a name the file used before: the functions that used the name would keep
  what they called;
- a new method;
- a change inside a generic function, a function that returns `impl Trait`, a `const`, `async` or
  `extern` function, or a function with an attribute other than `doc`, `cfg`, `reducer`,
  `must_use`, `cold` and the lint attributes;
- a change inside a generic or `unsafe` impl, a `Drop` impl, a body that declares a `static`, or
  a method body that contains an `impl` or names an associated type as `Self::Name`;
- a change in a file behind a `cfg` that watch cannot decide, such as a target, and any change
  outside `module/src`. Watch decides `test` and the Module's features: a file under
  `#[cfg(feature = "debug_reducers")]`, such as `module/src/debug/`, patches like any other;
- more than 256 changed functions;
- a patch the compiler refuses for a name it cannot find. Watch says so and builds whole.

A whole build takes a few seconds longer than it did before patches, because the base is linked
as a library first.

The patch crate must name the base's private items. Watch therefore builds from a copy of the
Module source, in `.lyracore/dev-reload-source/`, in which items, fields and inherent methods are
public. The files you edit are never changed, and compiler messages and panics name them. Two
things follow:

- The development build does not report a use of a private item from outside its module. Normal
  builds, tests and CI still do.
- A call can resolve differently. Where a type has a private inherent method or field, and code
  in another module calls a trait method or a `Deref` target's field of the same name on it, the
  development build calls the inherent one. The Module has no such case today.
- A patched function logs under the target `lyracore_hot::…`, because `module_path!()` names the
  patch crate. File and line are the ones in your source.
- If the copy fails to compile where your source would not, run `lyracore dev watch --whole`.
  It builds the Module as one crate from your own files on every edit.

A mistake inside a changed body, such as a type error, is reported from the patch crate in about a
second. A file that does not parse is reported before any build. Neither starts a whole build, so
the edit that mends it is a patch again.

Watch requires `opt-level = 0` for `lyracore-module` in Core's `dev-reload` profile to patch: an
optimised base copies a function into its callers. Without it, or without `rust-lld` in the
toolchain, watch says why and builds whole on every edit.

The Native Host decides what a reload can change, so the answer depends on the Core checkout. A
current Core accepts a change SpacetimeDB can migrate without disconnecting its clients, such as
a new table or reducer, and refuses a change to a reducer the Host calls or a table it reads. An older Core refuses every
change to the Module definition. The first publish checks any Module already present in
`native-data`. Watch forwards no extra publish flags and never selects a remote target or deletes
content.

Watch polls Rust source and Cargo manifests in the Module and its resolved local dependencies.
It also watches enabled Package Rust source, `build_support` inputs, the Runtime Script
`events.json`, Cargo configuration and Rust toolchain files. It ignores build output, hidden
inventories and dependency caches. Package symlinks work; canonical paths prevent directory cycles
and aliases into build output from entering the watched inputs. Watch reads the dependency list
again when a watched manifest or Cargo configuration file changes. Restart it after a change to
Cargo configuration outside the watched directories.

Watch polls every 50 ms, debounces edits for 100 ms and runs one build and publish at a time. A source change observed
during compilation discards that candidate and builds the latest source after it settles. A change
during publish schedules another build. Every successful build publishes its artifact. The Host
handles identical WASM as a no-op, so a manual publish cannot make watch skip a later build's artifact.
Build, publish and total elapsed times appear for each attempt.

A compile failure sends no publish and leaves the current Module running. Watch waits for another
edit and tries again. A failed publish also leaves watch running. The command's output gives the
actual reason, including definite compatibility refusals. If the HTTP connection is lost, the
outcome can be unknown; inspect `dev logs` before assuming which Module is active. The Host's
compatibility check and transaction checks remain authoritative.

Watch reads the Module's column list before and after each publish. When it differs, watch calls
`debug_repair_after_publish`, as `dev up` does, so a new table is seeded and its schedule armed.
If that call fails, the next reload makes it again. A reload that changes no table calls no repair
or provisioning reducer, so an edit to seed data or to a schedule's interval takes effect at the
next `dev up`.

The development WASM is linked without function names, which halves what the Host reads and
stores on each reload. A WASM backtrace then shows function indices. Panic messages keep their
file and line.

When the Host refuses a change, stop watch with Ctrl+C, then run:

```bash
./lyracore dev down
./lyracore dev up
./lyracore dev down
./lyracore dev watch
```

Normal `dev up` attempts the standard SpacetimeDB migration without Development reload. If that
publish is refused too, perform the required manual migration before returning to watch.

One watcher can hold `.lyracore/dev-watch.lock` per checkout. Ctrl+C stops the watcher and its
foreground build or publish. The Native Host runs in a separate process group and stays running.
Use `dev down` to stop it.

## Startup for older Core checkouts

1. Starts SpacetimeDB on `127.0.0.1:3000`, **or reuses one already listening there.** A node the CLI
   did not start is never recorded and never stopped by `dev down`.
2. Builds the gateway.
3. Runs `preflight`, then publishes **every database in the recorded topology** — all four of the
   default sharded fixture, or just `lyracore` under `--single` — through the same internal command
   `lyracore publish` uses — which is what guarantees `--features=debug_reducers`, `--yes`,
   `-s local`, and the unreachability of a `-c` wipe. No path here renders a `spacetime publish` any
   other way, clears a database, or re-selects the SpacetimeDB server. A checkout the gate rejects
   is not published and no gateway is started against it.
4. Resolves the **coordinator credential** (below), minting one from the local node if this host has
   no SpacetimeDB login.
5. Calls `claim_operator` as that identity (idempotent for the same identity, so repeating `dev up`
   is not an error).
6. Starts the gateway, with the same credential, bound to loopback.

Re-running `dev up` on a healthy stack does nothing. On a partially-up stack it starts only the
missing part.

### The coordinator credential — no spacetimedb.com account required

The gateway's coordinator connection reads the **private** `game_account`/`game_session` tables and
calls the operator-gated `provision_account`, so it must authenticate as the identity that claimed
the operator. Without that it starts, warns, and dies ~15s later on `coordinator subscriptions not
applied within 15s`, which reads like a node fault rather than a credential one.

`dev up` takes the first credential that exists (#297):

1. **`.lyracore/coordinator-token`** — one this CLI minted for this checkout earlier. It wins,
   because it is the identity that already claimed the operator; `claim_operator` is TOFU and
   refuses a different one, so preferring anything else here would lock the checkout out of its own
   database.
2. **`spacetime login show --token`** — an existing SpacetimeDB login is reused, and nothing is
   minted or copied into the checkout.
3. **`POST /v1/identity` on the local node** — a *server-issued* identity, persisted at mode `0600`
   for rung 1.

Rung 3 is what keeps `git clone && ./lyracore dev up` anonymous: `spacetime login` offers only the
spacetimedb.com browser flow, and this fixture never needs it. The claim then follows the
credential — a login token *is* the `spacetime` CLI's identity, so that path still shells out to
`spacetime call`; a server-issued one is sent to the node's HTTP API with a bearer header, because
shelling out would claim the operator for the CLI's identity while the gateway ran as the minted
one.

`account create` walks the same ladder **without** rung 3: a freshly minted identity has claimed
nothing, so provisioning would be refused *after* the password had been read. It refuses first and
names `dev up`.

The credential reaches a child as an environment variable, never argv, and the node as an
`Authorization` header, never a URL — so it is absent from rendered commands, logs, errors and
`state.json`. Its only on-disk copy is the `0600` file above.

A fresh Module creates configuration and runtime schedules. `dev up` claims the Operator on
each Shard, repairs schedules, sets the Realm address on the default World Shard,
and starts the Gateway. It creates no Accounts, Characters, or playable content.

Provision your Account, import your world, and check content before play:

```bash
./lyracore account create ALICE
./lyracore import
./lyracore dev check
```

`dev check` asks each World Shard and Instance Pool to check its completed import and actual
content dependencies. It reports missing content with the Module's diagnostic. Realm-core
needs no spatial content. The command changes no content and is separate from offline
`preflight` and the process status in `dev status`.

Use `./lyracore import check --profile-shard PROFILE=SHARD ...` to check the same explicit
assignments you supplied to `import world`. The import clears prior completion before each
destination's first mode. It completes that destination only after all modes, schedule repair,
profile floors, and dependency checks pass. A failed import stays unavailable for play.

### `--lan <IP>` — let another machine on your network in

```bash
./lyracore dev up --lan 192.168.1.50     # one of YOUR machine's private addresses
```

In an Official Release, use `lyracore start --lan 192.168.1.50`. Both commands bind the logon
(3724) and world (8085) listeners to the chosen address. The CLI sets that address in
`game_realm`. Older Gateways read it from `LYRACORE_REALM_ADDRESS` in `gateway/src/config.rs`.
Other devices on this network can reach the Realm. Keep LyraCore 0.1 off the internet.

**SpacetimeDB stays on loopback.** Its default address is `127.0.0.1:3000`. The LAN address must be
private (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`); a public address or `0.0.0.0` is a usage
error, not a wildcard bind. An address that this machine does not have is refused before anything
starts. A running gateway cannot be rebound — switching modes is refused, with
the `dev down` to run first, rather than reported as "already up".

LAN mode supports local development. It uses the Accounts and passwords you provision.

### `--vpn <IP>` — let the machines in your VPN in

Tailscale and some other VPNs give each machine an address in `100.64.0.0/10`. `--vpn` accepts only that
range and otherwise works as `--lan` does. `--lan` refuses the range, because some internet providers use
it between the router and the internet. For a VPN with addresses in the three private ranges, use `--lan`.
One start takes one of the two options.

Everybody in the VPN can reach the Realm. Connect the VPN before you start the Realm.

### `dev smoke`

```bash
./lyracore dev check
./lyracore dev smoke ALICE Ginger
```

Smoke checks the local World's content before it builds or runs the pinned Headless Client.
It reads the Account password from a hidden terminal prompt. Use `--password-stdin` to supply
one line through stdin. The password stays out of command arguments, logs and runtime state.

The CLI clones the release tag from `.wire-harness-rev` into `.lyracore/wire-harness/<sha>/`
and verifies its commit. It builds `vanilla-wire` from that checkout, then runs login,
Character enumeration and world entry with your chosen Account and Character. If the named
Character is missing, the client creates a Human Warrior using imported starting content.
It performs no fixture restoration or automatic Account provisioning.

`LYRACORE_WIRE_HARNESS_DIR=/path/to/wire-harness` selects a local checkout. The CLI reports the
override each time. Smoke requires running local processes and uses the recorded client
address, including a `--lan` or `--vpn` address.

### Sharded out of the box, on purpose

**This reverses a documented decision** (#327). This section used to read "One database, on purpose",
and the fixture used to *unset* the topology variables so a contributor could not end up with a
gateway pointed at databases the CLI never published. That was the right call for "get a client
connected" and the wrong call for "show what this project is": a visitor who followed the quickstart
never met the sharded topology at all, and sharding is the thing that makes LyraCore different.

> **The fixture shrank on 2026-08-08 (#471):** the region tier — and with it the `lyracore-elwynn`
> region shard and the Northshire Valley | rest-of-Elwynn seam the quickstart used to walk — was
> removed from the codebase. The fixture keeps the broad splits: the continental shard map and
> realm-core.

> **The instance pool joined on 2026-08-11 (#108):** for the reason the region shard left. It is a
> production tier a fresh clone could not exercise at all, so instance routing was the one split
> nobody developed against.

`dev up` brings up a **four-database** fixture, one per production tier in
[`architecture.md`](https://github.com/LyraCoreProject/LyraCore/blob/main/docs/architecture.md) §3.1, all of it published and health-checked by the CLI
itself:

| Database | Role |
| --- | --- |
| `lyracore` | default World Shard for imported Eastern Kingdoms maps and the Realm advertisement |
| `lyracore-kalimdor` | world shard for map 1, reached via a `LYRACORE_SHARD_MAP` rule |
| `lyracore-instances` | the instance pool — every dungeon run (map 36, the Deadmines), reached by a second rule of the same shape |
| `lyracore-realm` | realm-core — accounts and sessions, the character→shard index, load samples |

So a fresh clone has two live splits: the **Eastern Kingdoms | Kalimdor** continental divide,
crossed by the escrowed cross-database transfer rather than by walking, and the **open world |
instance** one, crossed at a dungeon portal.

Both shard-map rules are the same shape (`<map>:*=<db>`), because an instance map routes exactly
like a continent one. The bucket half of a rule exists to spread ONE map's instances over a pool of
several databases; a one-database pool does not need it, and map 0 is named by neither rule —
Eastern Kingdoms stays whole on the default database.

Three of those four names are production's own, and deliberately: what keeps a fixture off a
production node is the node it is published to (`-s local`, loopback:3000), never the name.

All World Shards and the Instance Pool require `./lyracore import` with public world data and
your own client MPQs before play. The import assigns `alliance-eastern` to `lyracore`, `alliance-kalimdor` to
`lyracore-kalimdor`, and the instance-only `instances` profile to `lyracore-instances`. The single
topology receives their union in `lyracore`. Each destination is verified independently after its
clear-and-reload stages, so rerun the command after fixing a failure.

⚠ **Dungeon populations still spawn on the world shard until you say otherwise.** Routing map 36 off
`lyracore` does not move the spawning with it: `game_config.hosts_instances` is a per-database flag
that defaults to on everywhere, so the gateway logs one WARNING per start saying every entry spawns
~207 creatures on the world writer and evicts them again after the transfer. The run works. To model
the production split, turn the flag off on the world shard once — it survives a republish:

```bash
spacetime sql -s local lyracore "UPDATE game_config SET hosts_instances = false WHERE id = 0"
```

Leave it alone under `dev up --single`, where the one database has to host its own dungeons.

The CLI still *owns* the topology rather than inheriting it: the variables above are set to the
fixture's own values for the child gateway, so a contributor with the production recipe exported in
their shell gets the fixture, not a four-database gateway pointed at production database names. And
`dev status` / `doctor` report **every** fixture database, not just the default — a partial publish
presents as an unrelated mid-session hang (`docs/danger-zones.md` §3), which is a brutal first
experience to debug.

> ⚠ **A schema change now means republishing every fixture database, not one.** `./lyracore publish`
> covers the set; the same rule the production realm has always had (`docs/danger-zones.md` §1.2)
> now applies locally, because the local realm is now genuinely sharded. Republishing only
> `lyracore` after a migration leaves the other three on the old schema.

**`dev up --single` is the escape hatch.** It publishes and runs `lyracore` alone, with
`LYRACORE_SHARD_MAP`, `LYRACORE_SHARD_MAP_FILE` and `LYRACORE_REALM_CORE`
unset — per `gateway/src/config.rs`, an unconfigured shard map collapses every lookup to
`LYRACORE_DATABASE`, so the result is byte-identical to a single-database build. Reach for it when
you are debugging something that is not about sharding, when RAM is tight (four databases cost more
than one), or to establish whether a bug is a sharding bug at all.

## `character gm` — grant or revoke GM commands

```bash
./lyracore character gm NAME true    # level 3 — unlocks the .commands dot-command kit
./lyracore character gm NAME false   # level 0 — revokes it
```

Calls the operator-gated `set_gm_level` reducer, authenticated with the same coordinator credential
`dev up` resolved (§"The coordinator credential" above) — never `spacetime call`, because that
shells out as the `spacetime` CLI's own identity, which is not necessarily the one that claimed the
operator. If the checkout has no coordinator credential yet, it refuses and names `dev up`, the same
remedy `account create` gives for the same problem.

Characters live on **world shards**, never realm-core, so it walks the shards in topology order
(just `lyracore` under `--single`) and calls each in turn, stopping at the first one that has a
player by that name. A miss on every shard is reported once, aggregated, rather than once per shard.

## `sql` — read and edit the local Realm's database

```bash
./lyracore sql "SELECT * FROM game_creature_template WHERE entry = 6"
```

Runs one SQL statement on the local Realm's database (`lyracore`) and prints SpacetimeDB's output.
It runs as the publisher identity that `dev up` keeps in `.lyracore/native-cli.toml`. SpacetimeDB
lets only that identity read private tables or run `INSERT`, `UPDATE` and `DELETE`, so a plain
`spacetime sql` call is refused for those.

Changes go straight to the live local database. Nothing asks for confirmation and nothing undoes a
change. Take a copy of the data first if you may want it back.

If the checkout has no publisher configuration, the command refuses and names `dev up`. If
SpacetimeDB does not answer, the error points at `dev status`. The exit code is `1` when
SpacetimeDB reports a failure, for example a malformed query.

## `editor`

```bash
./lyracore editor
```

Starts [Meld](https://github.com/LyraCoreProject/Meld), a 1.12 world editor, connected to the local Native
Host. Spawn edits go live through the Module's operator reducers. The command runs Meld in the
foreground; close the window or press Ctrl+C to stop it.

In an Official Release Project Folder, use `lyracore start` to start the Realm and
`lyracore editor` to run the bundled binary on that folder's HTTP port. A Custom Release
includes the World Editor when supplied with `lyracore build --editor DIR`.

**Linux runtime packages.** If the CLI reports missing WebKitGTK libraries, install
`libwebkit2gtk-4.1-0` on Debian or Ubuntu, `webkit2gtk-4.1` on Arch, or
`webkit2gtk4.1` on Fedora.

In a Source Checkout, start the Realm with `lyracore dev up`.
`.lyracore-editor-rev` holds the Meld commit to run, one 40-character lowercase hex
SHA. The first run for a commit fetches it over anonymous HTTPS and builds it with Meld's Makefile
(`make build`, or `make build-darwin` on macOS) into `.lyracore/editor/<rev>/`. That build takes a
few minutes and needs `git`, `make`, `go` and `bun`. On Linux, the first build also
checks for these dependencies before downloading Meld:

| Dependency | Debian/Ubuntu | Fedora | Arch |
|---|---|---|---|
| C compiler | `build-essential` | `gcc` | `gcc` |
| pkg-config | `pkg-config` | `pkgconf-pkg-config` | `pkgconf` |
| GTK 3 | `libgtk-3-dev` | `gtk3-devel` | `gtk3` |
| WebKitGTK 4.1 | `libwebkit2gtk-4.1-dev` | `webkit2gtk4.1-devel` | `webkit2gtk-4.1` |

Later runs reuse the installed build. If the build fails after checkout, a retry reuses
the pinned checkout.

The CLI sets these variables for Meld.

| Variable | Value |
|---|---|
| `MELD_LYRACORE_URL` | The Realm's loopback HTTP address, using its configured port |
| `MELD_LYRACORE_DATABASE` | `lyracore` |
| `MELD_LYRACORE_TOKEN_FILE` | the absolute path of `.lyracore/native-owner-token`, the retained Owner Token |
| `MELD_LYRACORE_PROJECT` | Absolute path to `editor/` in a Release Project Folder or `.lyracore/editor-project/` in a Source Checkout |
| `MELD_WOW_PATH` | the client folder holding the configured client-data `Data/` folder |

Maps you save go in this Realm's editor project folder. Meld reopens the same folder the next
time you start the editor.

The token stays in its file. The CLI passes the file's path, never the token itself.
The CLI sets `MELD_WOW_PATH` when client data is configured. Otherwise, Meld uses the
client folder it remembers. Run `lyracore config set client-data PATH` to set the
client for this Realm.

For a Release, the Spell Editor defaults to the bundled importer
(`MELD_LYRACORE_SPELL_COMPILER`) and the absolute SQLite path from the latest fetch
report at `.import/vmangos/current.json` (`MELD_LYRACORE_WORLD_SOURCE`), when the report
exists. Either variable can be overridden in the environment. With no World Source,
the editor still opens and tells you to run `lyracore import` before editing spells.

## What `dev status` verifies

Three things that fail independently:

- **process identity** — the recorded PID is still the process this CLI started (its start
  time too, not just "a PID exists");
- **the endpoint** — the recorded process holds the port where it was bound, which with `--lan` or `--vpn` is that address, not
  loopback;
- **the databases** — **every** fixture database is actually published on the node
  (`spacetime describe`: schema only, no rows, no writes) — all four in the default topology, just
  `lyracore` under `--single`. A stack whose PIDs and ports are both perfect is still broken if
  nothing was ever published to the node it is pointed at, and that is the one state the other two
  checks cannot see. Checking only the default would miss the *partial* publish, which is worse:
  it presents as an unrelated mid-session hang rather than a loud failure
  (`docs/danger-zones.md` §3). A Native Host answers only its Operator, so there the check uses
  `.lyracore/native-cli.toml` and not your own `spacetime login`.

`doctor` checks a Source Checkout. An Official Release needs no build tools.
In a checkout, `doctor` checks the project layout, `rustc` and SpacetimeDB against the checkout's
versions, Cargo, the WASM target, the three ports, and OpenSSL 3 or newer for a native checkout.
`doctor` checks **minimum** versions. `preflight` requires an **exact** match against the pins.

`doctor` also reports the **client data** path from `config.json` (§"`config`" above): unset, or set
to something that no longer validates, is a `⚠` naming the problem and the `config set client-data`
fix — never a failure, because a client is only needed for `lyracore import`, not for `dev up`, and
`doctor` gates the latter.

## Release Host logs

`lyracore logs` shows the current console log and the newest Host tracing log. Use
`lyracore logs --all` to print the complete current console log and all retained tracing logs.
Tracing rolls daily (UTC) in `.lyracore/logs/realm/host.YYYY-MM-DD.log` and keeps up to seven
files. That is a file-count limit. The current day's file has no byte limit.
Starting a new Host moves the previous console log to `.lyracore/logs/spacetime.log.1` and opens a
fresh `spacetime.log`. The five previous logs stay, and `.5` is the oldest. Console output can still
grow during a run. Older duplicate files under `.lyracore/native-data/logs/` can still be present.
Startup replaces `.lyracore/logs/publish.log` when it publishes again.

The Host logs at INFO by default. To collect more detail, stop the Realm, set
`level = "debug"` in the `[logs]` section of `.lyracore/native-data/config.toml`, and start it
again. Restore `level = "info"` for normal operation. Existing custom log directives continue to
apply. Source Checkouts keep their existing logging settings.

## Disk space

The Native Host logs a warning each hour while its disk is low on space. `status` then shows a
warning too, with the space that is free now. It disappears when enough space is free again. Host 0.1.0
does not log this warning, so `status` cannot show it.

The Host keeps the Module's logs for 14 days. To keep them for another number of days, set
`LYRACORE_MODULE_LOG_DAYS` when you start the Realm. `start` and `dev up` pass their environment to
the Host:

```bash
LYRACORE_MODULE_LOG_DAYS=30 lyracore start
```

In a systemd service, add `Environment=LYRACORE_MODULE_LOG_DAYS=30` to `[Service]`.

## Stopping things safely

A bare PID is not an identity — PIDs get reused, and signalling a recycled one kills a stranger's
process. On Linux, each recorded PID is stored with the boot ID and the start time of the process in
clock ticks. Elsewhere it is stored with the start time in UTC and the command name, read via `ps`.
Neither depends on the time zone or language of the terminal.

`stop` and `dev down` compare that identity before signalling anything, and never signal another
process. On Linux, a mismatch proves that the recorded process ended, for example in a reboot. The
commands then treat it as gone, and `start` clears the record. Elsewhere, and for a record that CLI
0.1.0 made, a mismatch is a **refusal**. The same process can show another start time in another time
zone or language, or after a clock correction. The message shows both texts. If it is still the Host,
stop it with `kill PID`, wait until it ends, and run `stop` again. The Host saves on that signal. If it
is another program, `--forget` drops the record without signalling.

When the Native Host is already gone, `stop` and native `dev down` report that the Realm
already stopped cleanly and return 0 if the latest run logged a planned stop and the Host
removed `.lyracore/native-data/unsaved`. If that file exists or the clean stop cannot be
confirmed, the command returns 1 and tells you to read `.lyracore/logs/spacetime.log`. A Host
started by a CLI that did not record where its log begins can have an unconfirmed stop.

## Passwords

`account create` makes a new Account and refuses a name that exists. `account password` sets a new
password and refuses a name that does not exist. The client uppercases names, so `alice` and `ALICE`
are the same Account. The Module checks the name and writes the row in one transaction, so of two
`account create` commands at once, only one can succeed. Both commands need a running Realm whose
Module has them. After an update of a Source Checkout, restart the Realm first.

Both read the password from a hidden terminal prompt, or from one bounded stdin line with
`--password-stdin`. The password never becomes a command-line argument, so `ps` shows only the
username. It is held in a zeroized buffer, and is absent from rendered commands, logs, error
messages, and `state.json`. Only the SRP salt and verifier go to the Realm.

```bash
printf 'hunter2' | ./lyracore account create ALICE --password-stdin
```

## Host administration

`lyracore service reconcile` has moved to `lyracore-ops service reconcile`.
See [Host operations](operations.md) for installation and the reconciliation contract.
It does not fetch or reset the Core checkout.

## `update` — update Core and print restart instructions

This section is about a Source Checkout. In a project folder, `update` [moves the
Realm](#update-a-project-folder) to the newest release of its line.

```bash
./lyracore update
./lyracore update --reset-mirror  # only when replacing rewritten mirror history
```

An ordinary update selects the latest full Release from GitHub without a token. If there is no
full Release, it selects the newest published prerelease. Use `--prerelease` to include prereleases
when a full Release exists. If there is no published Release, the command stops.

The command refuses tracked edits, local commits absent from the target, and branches you made.
An old installer checkout on `main` tracking `origin/main` can also update. It fetches the tag from
`origin`, switches to the tagged commit in detached HEAD, and prints both versions and commits.
Unrelated untracked files are preserved. Incoming paths that overlap untracked or ignored files
stop the update.

For rewritten mirror history, `--reset-mirror` permits replacing a verified origin tag or the
tracked `origin/main` commit. It first saves the previous revision on a
`lyracore-backup/<full-commit-sha>` branch. It refuses to overwrite an existing recovery branch.

A detached checkout already at the target reports that it is current. When the CLI pin changes, the
new revision installs on the next `lyracore` invocation.

Nothing restarts automatically. To rebuild and republish after an update, run:

```bash
./lyracore dev down && ./lyracore dev up
```

## `dev logs` — bounded output

`lyracore dev logs [spacetime|gateway]` shows the last 100 lines of each selected log,
capped at 64 KiB per file. `--all` streams the complete files without loading them into memory.
Neither form follows future output.

## Exit codes

| Code | Meaning |
| ---: | --- |
| `0` | Success — including "already up", "already down", and a `doctor` with only warnings |
| `1` | Operational failure: missing prerequisite, failed subprocess, or a refused foreign PID |
| `2` | Invalid invocation, or not inside a checkout |

In a Source Checkout, `doctor` exits nonzero only for launch-blocking failures. A busy port
usually belongs to your own running stack and triggers a warning.

A separate `import vmaps` clears content readiness on each changed Shard. Complete a full world import with the same profile assignments, then run `import check` before playing.
