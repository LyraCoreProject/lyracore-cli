//! World-source fetch, consent, import modes and profile-specific content checks.

mod collision;

use crate::cmd::dev::call_as_operator;
use crate::http::HttpClient;
use crate::proc::{CommandSpec, ProcessRunner};
use crate::project::{ProjectLayout, Topology};
#[cfg(test)]
use crate::state::RuntimeState;
use crate::{Error, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// What `import world` was asked to do.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImportOptions {
    /// `--accept`: the consent above was given non-interactively.
    pub accept: bool,
    pub world_profile: Option<String>,
    /// `--latest`: take the newest vmangos snapshot instead of the one in `vmangos.lock`.
    pub latest: bool,
    pub no_vmap_approval: bool,
    /// `--client-data PATH`: where the 1.12.1 client's `Data/` directory is.
    pub client_data: Option<String>,
    /// Explicit World Import Profile destinations. Supplying one requires the full production
    /// plan, so fixture and production shard names cannot be mixed in one import.
    pub profile_shards: Vec<String>,
}

/// What `import vmaps` was asked to do.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VmapOptions {
    pub client_data: Option<String>,
    pub profile_shards: Vec<String>,
}

/// Asking the operator something on their terminal.
///
/// A trait for the same reason the process runner is one: consent that cannot be exercised in a
/// test is consent nobody can prove is enforced.
pub trait Prompt {
    /// Ask `question` and return the answer, trimmed. `Err` means there is no terminal to ask on.
    fn ask(&self, question: &str) -> Result<String>;

    /// Whether there is somebody to ask.
    fn can_ask(&self) -> bool {
        true
    }
}

/// The real prompt: reads the controlling terminal, not stdin, with a remedy tailored to the
/// command that requested the answer.
///
/// `/dev/tty` rather than stdin deliberately — `lyracore import < /dev/null` or a run inside a
/// pipeline must not be able to "answer" the consent question with an EOF that some readers
/// report as an empty line.
pub struct TtyPrompt {
    no_terminal_remedy: &'static str,
}

impl TtyPrompt {
    pub const fn import_world() -> Self {
        Self {
            no_terminal_remedy: "pass --accept (and --client-data PATH) to answer in advance",
        }
    }

    pub const fn import_vmaps() -> Self {
        Self {
            no_terminal_remedy: "pass --client-data PATH to provide the answer in advance",
        }
    }

    pub const fn packages_add() -> Self {
        Self {
            no_terminal_remedy: "pass --yes to confirm the Package install in advance",
        }
    }

    pub const fn packages_remove() -> Self {
        Self {
            no_terminal_remedy: "pass --yes to confirm the deletion in advance",
        }
    }

    pub const fn packages_disable() -> Self {
        Self {
            no_terminal_remedy: "pass --yes to confirm the Package Teardown in advance",
        }
    }

    pub const fn packages_apply() -> Self {
        Self {
            no_terminal_remedy:
                "pass --yes to confirm the application in advance, or --check to see \
                                 the plan without writing",
        }
    }

    pub const fn packages_update() -> Self {
        Self {
            no_terminal_remedy: "pass --yes to confirm the Package update in advance",
        }
    }

    pub const fn update_download() -> Self {
        Self {
            no_terminal_remedy: "pass --yes to confirm in advance",
        }
    }

    fn unavailable(&self) -> Error {
        Error::Usage(format!(
            "no terminal to ask on. Re-run attached to a terminal, or {}.",
            self.no_terminal_remedy
        ))
    }
}

impl Prompt for TtyPrompt {
    fn can_ask(&self) -> bool {
        std::fs::File::open("/dev/tty").is_ok()
    }

    fn ask(&self, question: &str) -> Result<String> {
        let tty = std::fs::File::open("/dev/tty").map_err(|_| self.unavailable())?;
        eprint!("{question}");
        std::io::stderr().flush()?;
        let mut answer = String::new();
        BufReader::new(tty).read_line(&mut answer)?;
        Ok(answer.trim().to_string())
    }
}

pub const CONSENT: &str = "\
 lyracore import — build world data on this machine

 This command obtains a verified SQLite snapshot from vmangos/core.
 Its GPL-2.0 migrations are applied on top of base data from
 brotalnia/database, which has no license file. The data describes Blizzard
 Entertainment's copyrighted game world. LyraCore does not host this data:
 we never distribute it or databases built from it.

 You must supply your own World of Warcraft 1.12.1 (build 5875) client.
 Its Data/ archives supply terrain, models and the client tables vmangos
 does not replace. LyraCore does not supply a client or rights to its files.

 The result is a local database. Publishing, hosting or redistributing it
 is your decision and responsibility.

 A new import removes World Editor edits to spawns, patrols, gameobjects and
 imported creatures, items and spells. Items, creatures and spells created
 in the editor stay.

 No source data has been fetched or read yet.
";

const CONSENT_QUESTION: &str = "Proceed? Type 'yes' to continue: ";

/// The client archives the ETL hard-requires, and what dies without each.
const REQUIRED_ARCHIVES: [(&str, &str); 2] = [
    (
        "dbc.MPQ",
        "spells, talents, areas, factions and character-creation tables",
    ),
    ("terrain.MPQ", "the ground-height map"),
];

/// Archives only the navigation/collision passes need. Missing means a thinner grid, not a failed
/// import.
const OPTIONAL_ARCHIVES: [&str; 2] = ["model.MPQ", "wmo.MPQ"];

/// Archives that exist ONLY in The Burning Crusade and later. Their presence means the path is a
/// client of the wrong expansion, which would otherwise surface as a DBC schema parse error deep
/// inside the first stage.
const POST_VANILLA_ARCHIVES: [&str; 2] = ["common.MPQ", "expansion.MPQ"];

pub(crate) const SOURCE_REPORT: &str = ".import/vmangos/current.json";

#[derive(serde::Deserialize)]
pub(crate) struct WorldSnapshot {
    pub(crate) sqlite_path: String,
    pub(crate) commit: String,
    warning: Option<String>,
}

pub(crate) fn world_snapshot(project: &ProjectLayout) -> Result<WorldSnapshot> {
    let path = project.root.join(SOURCE_REPORT);
    let bytes = std::fs::read(&path).map_err(|error| {
        Error::PrerequisiteMissing(format!(
            "cannot read {}: {error}. Run `lyracore import` to fetch the World Source.",
            path.display()
        ))
    })?;
    parse_snapshot(project, &bytes)
}

fn parse_snapshot(project: &ProjectLayout, report: &[u8]) -> Result<WorldSnapshot> {
    let snapshot: WorldSnapshot = serde_json::from_slice(report).map_err(|error| {
        Error::PrerequisiteMissing(format!("invalid vmangos fetch report: {error}"))
    })?;
    if snapshot.commit.len() != 40
        || !snapshot.commit.bytes().all(|b| b.is_ascii_hexdigit())
        || !project.root.join(&snapshot.sqlite_path).is_file()
    {
        return Err(Error::PrerequisiteMissing(format!(
            "invalid snapshot path {} or commit in the fetch report. Run `lyracore import` to fetch it again.",
            snapshot.sqlite_path
        )));
    }
    Ok(snapshot)
}

#[cfg(test)]
const DUMP_PATH: &str = ".import/vmangos/fixture.sqlite";
#[cfg(test)]
const SOURCE_COMMIT: &str = "0123456789012345678901234567890123456789";

#[cfg(test)]
pub(crate) fn stage_test_snapshot(project: &ProjectLayout) {
    std::fs::create_dir_all(project.root.join(".import/vmangos")).unwrap();
    std::fs::write(project.root.join(DUMP_PATH), b"fixture").unwrap();
    std::fs::write(
        project.root.join(SOURCE_REPORT),
        serde_json::to_vec(&serde_json::json!({
            "sqlite_path": DUMP_PATH, "commit": SOURCE_COMMIT,
        }))
        .unwrap(),
    )
    .unwrap();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum WorldProfile {
    FullWorld,
    AllianceEastern,
    AllianceKalimdor,
    AllianceSingle,
    StartingEastern,
    StartingKalimdor,
    Instances,
}

impl WorldProfile {
    const SHARDED: [Self; 3] = [
        Self::AllianceEastern,
        Self::AllianceKalimdor,
        Self::Instances,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::AllianceEastern => "alliance-eastern",
            Self::AllianceKalimdor => "alliance-kalimdor",
            Self::AllianceSingle => "alliance-single",
            Self::FullWorld => "full-world",
            Self::StartingEastern => "starting-eastern",
            Self::StartingKalimdor => "starting-kalimdor",
            Self::Instances => "instances",
        }
    }

    fn parse_sharded(name: &str) -> Option<Self> {
        match name {
            "alliance-eastern" => Some(Self::AllianceEastern),
            "alliance-kalimdor" => Some(Self::AllianceKalimdor),
            "starting-eastern" => Some(Self::StartingEastern),
            "starting-kalimdor" => Some(Self::StartingKalimdor),
            "instances" => Some(Self::Instances),
            _ => None,
        }
    }

    fn topology_slot(self) -> Self {
        match self {
            Self::StartingEastern => Self::AllianceEastern,
            Self::StartingKalimdor => Self::AllianceKalimdor,
            profile => profile,
        }
    }

    fn has_bounded_slices(self) -> bool {
        !matches!(self, Self::Instances)
    }

    fn includes_eastern_corridors(self) -> bool {
        matches!(
            self,
            Self::AllianceEastern | Self::StartingEastern | Self::AllianceSingle | Self::FullWorld
        )
    }

    fn includes_kalimdor_corridors(self) -> bool {
        matches!(
            self,
            Self::AllianceKalimdor
                | Self::StartingKalimdor
                | Self::AllianceSingle
                | Self::FullWorld
        )
    }

    fn includes_instances(self) -> bool {
        matches!(
            self,
            Self::AllianceSingle | Self::FullWorld | Self::Instances
        )
    }

    fn fixed_maps(self) -> Result<Vec<u32>> {
        match self {
            Self::AllianceEastern | Self::StartingEastern => Ok(vec![0, 369]),
            Self::AllianceKalimdor | Self::StartingKalimdor => Ok(vec![1]),
            Self::AllianceSingle => Ok(vec![0, 1, 36, 369]),
            Self::Instances => Ok(vec![36]),
            Self::FullWorld => Err(Error::Process(
                "missing recorded full-world map list".into(),
            )),
        }
    }

    fn import_maps(
        self,
        project: &ProjectLayout,
        runner: &dyn ProcessRunner,
        snapshot: &WorldSnapshot,
    ) -> Result<Vec<u32>> {
        if self != Self::FullWorld {
            return self.fixed_maps();
        }
        let output = runner.run_and_wait(
            &importer_command(project, ProjectLayout::DATABASE)
                .arg("--dump")
                .arg(&snapshot.sqlite_path)
                .arg("--world-profile")
                .arg(self.name())
                .arg("--print-scope-maps"),
        )?;
        let maps = output
            .split_whitespace()
            .map(|id| {
                id.parse::<u32>()
                    .map_err(|_| Error::Process(format!("invalid map id from importer: {id}")))
            })
            .collect::<Result<Vec<_>>>()?;
        if ![0, 1, 36].iter().all(|id| maps.contains(id)) {
            return Err(Error::Process(
                "full-world scope is missing a continent or the Deadmines".into(),
            ));
        }
        Ok(maps)
    }

    fn spawn_floor_maps(self) -> &'static [i64] {
        match self {
            Self::AllianceEastern | Self::StartingEastern => &[0],
            Self::AllianceKalimdor | Self::StartingKalimdor => &[1],
            Self::AllianceSingle | Self::FullWorld => &[0, 1],
            Self::Instances => &[],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ImportDestination {
    shard: String,
    profile: WorldProfile,
}

// =============================================================================================
//  `import world`
// =============================================================================================

pub fn run_world(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    http: &dyn HttpClient,
    prompt: &dyn Prompt,
    options: &ImportOptions,
) -> Result<()> {
    // This checks filenames only; archive reads and the fetch require consent.
    if let Some(raw) = &options.client_data {
        validate_client_data(Path::new(raw))?;
    }
    let topology = project.local_topology()?;
    let mut destinations = import_destinations(topology, &options.profile_shards)?;
    if let Some(name) = options.world_profile.as_deref() {
        if topology != Topology::Single || !options.profile_shards.is_empty() {
            return Err(Error::Usage(
                "--world-profile requires a single Shard without --profile-shard".into(),
            ));
        }
        destinations[0].profile = single_profile(name)?;
    }

    // Check the selected profile's files before prompting. Running them requires consent.
    let dir = project.importer_scripts_dir();
    let mut required = vec![
        project.pull_vmangos_script(),
        dir.join(ProjectLayout::VMANGOS_LOCK_FILE),
        project.import_manifest_script(),
    ];
    if destinations
        .iter()
        .any(|d| d.profile == WorldProfile::FullWorld)
    {
        required.push(dir.join(ProjectLayout::CLASS_SPELLS_FILE));
        required.push(dir.join(ProjectLayout::VMANGOS_SOURCE_FILE));
    }
    if let Some(release) = project.release() {
        required.push(release.importer_bin());
        required.push(release.tools_dir().join("spacetime"));
    }
    for path in required {
        if !path.is_file() {
            return Err(Error::PrerequisiteMissing(format!(
                "missing import file {}. Restore the importer tools before running `lyracore import`.",
                path.display()
            )));
        }
    }

    consent(prompt, options.accept)?;
    let started = Instant::now();
    let mut floors = BTreeMap::new();
    for destination in &destinations {
        let profile = destination.profile.name();
        let selected = load_floors(project, runner, profile)?;
        selected.require(&CONSUMED_FLOORS)?;
        floors.insert(profile, selected);
    }

    let credential = crate::token::operator(project, runner)?;
    let owner_config = temporary_owner_config(&credential)?;

    let total = 3 + 3 * destinations.len() as u8;

    crate::cmd::doctor::require_python(runner, "`lyracore import` fetches the World Source")?;
    stage(
        1,
        total,
        if options.latest {
            "fetching the newest vmangos SQLite snapshot"
        } else {
            "verifying the tested vmangos SQLite snapshot"
        },
    );
    if options.latest {
        println!("   {UNTESTED_SNAPSHOT}");
    }
    // Another fetch can replace current.json, even before this process gets to read it.
    // Use this fetch's own report for all destinations and modes.
    let report = timed_stage("vmangos snapshot", || {
        runner.run_and_wait(&pull_command(project, options.latest))
    })
    .map_err(|e| {
        stage_failure(
            "fetching vmangos",
            "Check GitHub access and the fetch report. A digest mismatch refuses extraction; \
             do not bypass it. The importer checks the Source Profile before applying data.",
            e,
        )
    })?;
    let snapshot = parse_snapshot(project, report.as_bytes())?;
    println!("   vmangos/core commit {}", snapshot.commit);
    if let Some(warning) = &snapshot.warning {
        eprintln!("   {warning}");
    }

    // ---- stage 2: the client ------------------------------------------------------------------
    stage(2, total, "locating your 1.12.1 client data");
    let client_data = resolve_client_data(project, prompt, options.client_data.as_deref())?;
    println!("   client data: {}", client_data.display());

    // ---- stage 3: the importer binary ---------------------------------------------------------
    stage(
        3,
        total,
        match project.release() {
            Some(_) => "checking the Release's prebuilt importer",
            None => "building the importer (cargo build --bin lyracore-importer)",
        },
    );
    timed_stage("preparing the importer", || {
        prepare_importer(project, runner)
    })?;

    // ---- the modes, the re-arm and the floors, per destination, interleaved -------------------
    // Interleaved rather than all-modes-then-all-floors so a failure part way leaves one COMPLETE
    // database rather than two half ones — and because modes-then-floors is the order the bash
    // flow was run in, per database, against real dumps.
    let mut findings = BTreeSet::new();
    for (i, destination) in destinations.iter().enumerate() {
        let n = 4 + 3 * i as u8;
        let database = destination.shard.as_str();
        let profile = destination.profile.name();
        let maps = destination
            .profile
            .import_maps(project, runner, &snapshot)?;
        let contents = if destination.profile.has_bounded_slices() {
            "creatures, quests, loot, vendors, terrain, navigation, spells"
        } else {
            "instance creatures, loot, gameobjects, spells"
        };

        let mut rollout =
            collision::Rollout::prepare(project, database, http, &credential, options)?;
        call_as_operator(
            project,
            runner,
            http,
            &credential,
            database,
            "begin_world_import",
            &[],
        )
        .map_err(|error| content_failure(destination, error))?;

        // ---- the importer's modes, in the bash flow's order ----------------------------------
        stage(
            n,
            total,
            &format!("importing {profile} into {database} ({contents})"),
        );
        if destination.profile == WorldProfile::FullWorld {
            println!("   Allow 15 to 30 minutes for the full world on 8 to 12 cores, and longer on fewer.");
        } else if destination.profile == WorldProfile::Instances {
            println!("   instance-only profile: open-world terrain and navigation are skipped.");
        }
        for (what, advice, command) in
            world_etl_commands(project, &client_data, destination, &snapshot)
        {
            println!();
            println!("   -> {what}");
            let command = with_owner_config(command, owner_config.as_ref());
            timed_stage(what, || {
                run_import_stage(runner, &command, database, &mut findings)
            })
            .map_err(|e| stage_failure(&format!("{what} for {database} ({profile})"), advice, e))?;
            if let Some(rollout) = rollout
                .as_mut()
                .filter(|_| command.args().iter().any(|arg| arg == "--vmap"))
            {
                rollout.geometry_imported()?;
            }
        }

        // ---- re-arm this database --------------------------------------------------------------
        // World content already arms pools in batches. The one-shot reducer refuses
        // more than 250 roots, well below a full world's pool count.
        stage(
            n + 1,
            total,
            &format!("re-arming runtime schedules on {database}"),
        );
        call_as_operator(
            project,
            runner,
            http,
            &credential,
            database,
            "debug_repair_after_publish",
            &[],
        )
        .map_err(|e| {
            stage_failure(
                &format!("debug_repair_after_publish for {database} ({profile})"),
                &format!(
                    "Check the Realm with `{}` and use the Operator that started it.",
                    project.status_command()
                ),
                e,
            )
        })?;

        // ---- the FLOOR_* assertions ------------------------------------------------------------
        stage(
            n + 2,
            total,
            &format!("asserting the import floors on {database} (the FLOOR_* manifest)"),
        );
        timed_stage(&format!("verifying {database} ({profile})"), || {
            assert_floors(
                project,
                runner,
                database,
                destination.profile,
                &floors[profile],
                owner_config.as_ref().map(|file| file.path()),
            )
            .map_err(|error| {
                Error::Process(format!(
                    "asserting import floors for {database} ({profile}) failed: {error}"
                ))
            })?;
            if destination.profile == WorldProfile::FullWorld {
                verify_spatial_maps(
                    project,
                    runner,
                    database,
                    &maps,
                    owner_config.as_ref().map(|file| file.path()),
                )?;
            }
            Ok(())
        })?;
        if matches!(
            destination.profile,
            WorldProfile::FullWorld | WorldProfile::AllianceSingle
        ) {
            std::fs::create_dir_all(&project.state_dir)?;
            std::fs::write(
                project.state_dir.join(WORLD_RECORD),
                serde_json::to_vec(&(profile, &maps))?,
            )?;
        }
        let args = [serde_json::json!(maps)];
        call_as_operator(
            project,
            runner,
            http,
            &credential,
            database,
            "complete_world_import",
            &args,
        )
        .map_err(|error| content_failure(destination, error))?;
        call_as_operator(
            project,
            runner,
            http,
            &credential,
            database,
            "check_world_content",
            &args,
        )
        .map_err(|error| content_failure(destination, error))?;
        if let Some(rollout) = rollout {
            rollout.finish(runner)?;
        }
    }

    println!();
    // Geometry and verification can bury the importer's per-Shard summary in hours of output.
    for summary in findings {
        println!("{summary}");
    }
    println!("LyraCore does not distribute the imported data. See the consent notice for its source status.");
    println!("{}", completion_message(started.elapsed()));
    Ok(())
}

fn completion_message(duration: Duration) -> String {
    format!(
        "World import complete in {}. Every selected World Shard and Instance Pool passed the content checks. The World is ready to use.",
        elapsed(duration)
    )
}

fn run_import_stage(
    runner: &dyn ProcessRunner,
    command: &CommandSpec,
    database: &str,
    findings: &mut BTreeSet<String>,
) -> Result<()> {
    runner.run_streaming_observing_stderr(command, &mut |line| {
        if line.starts_with("World Source findings") {
            findings.insert(format!("{database}: {line}"));
        }
    })
}

pub(crate) const SPACETIME_CONFIG_VAR: &str = "LYRACORE_SPACETIME_CONFIG_PATH";

fn temporary_owner_config(
    credential: &crate::token::Credential,
) -> Result<Option<tempfile::NamedTempFile>> {
    if !credential.is_server_issued() {
        return Ok(None);
    }
    let mut file = tempfile::NamedTempFile::new()?;
    let token = serde_json::to_string(credential.token())
        .map_err(|error| Error::Process(error.to_string()))?;
    writeln!(file, "spacetimedb_token = {token}")?;
    file.flush()?;
    Ok(Some(file))
}

fn with_owner_config(
    command: CommandSpec,
    config: Option<&tempfile::NamedTempFile>,
) -> CommandSpec {
    match config {
        Some(file) => command.env(
            SPACETIME_CONFIG_VAR,
            file.path().to_string_lossy().to_string(),
        ),
        None => command.env_remove(SPACETIME_CONFIG_VAR),
    }
}

pub fn run_check(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    http: &dyn HttpClient,
    profile_shards: &[String],
) -> Result<()> {
    let destinations = import_destinations(project.local_topology()?, profile_shards)?;
    let credential = crate::token::operator(project, runner)?;
    let mut failures = Vec::new();
    for mut destination in destinations {
        let maps = if let Some(maps) = destination.recorded_maps(project)? {
            maps
        } else {
            destination.profile.fixed_maps()?
        };
        match call_as_operator(
            project,
            runner,
            http,
            &credential,
            &destination.shard,
            "check_world_content",
            &[serde_json::json!(maps)],
        ) {
            Ok(_) => println!(
                "  {} ({}) content ready",
                destination.shard,
                destination.profile.name()
            ),
            Err(error) => failures.push(content_failure(&destination, error).to_string()),
        }
    }
    if !failures.is_empty() {
        return Err(Error::Process(failures.join("\n")));
    }
    Ok(())
}

fn single_profile(name: &str) -> Result<WorldProfile> {
    match name {
        "full-world" => Ok(WorldProfile::FullWorld),
        "alliance-single" => Ok(WorldProfile::AllianceSingle),
        _ => Err(Error::Usage(
            "--world-profile needs full-world or alliance-single".into(),
        )),
    }
}

// A later check must use the maps we completed, even after the source cache changes.
const WORLD_RECORD: &str = "world-import.json";

/// Whether an import wrote a world into this project's Realm and its content passed the checks.
pub(crate) fn world_was_imported(project: &ProjectLayout) -> bool {
    project.state_dir.join(WORLD_RECORD).is_file()
}

impl ImportDestination {
    fn recorded_maps(&mut self, project: &ProjectLayout) -> Result<Option<Vec<u32>>> {
        if self.profile != WorldProfile::FullWorld {
            return Ok(None);
        }
        let record = project.state_dir.join(WORLD_RECORD);
        if !record.try_exists()? {
            // Single-Shard imports before the profile option always used alliance-single.
            self.profile = WorldProfile::AllianceSingle;
            return Ok(None);
        }
        let (name, maps): (String, Vec<u32>) = serde_json::from_slice(&std::fs::read(record)?)?;
        self.profile = single_profile(&name)?;
        Ok(Some(maps))
    }
}

fn content_failure(destination: &ImportDestination, error: Error) -> Error {
    Error::Process(format!(
        "{} ({}) content is not ready for play: {error}\n  \
         Run `lyracore import world` with the same World Import Profile assignments, \
         then `lyracore import check`.",
        destination.shard,
        destination.profile.name(),
    ))
}

/// Content destinations, in import order. The importer owns every profile's spatial facts; the CLI
/// owns only the Realm topology assignment.
fn import_destinations(
    topology: Topology,
    profile_shards: &[String],
) -> Result<Vec<ImportDestination>> {
    if profile_shards.is_empty() {
        return Ok(match topology {
            Topology::Single => vec![ImportDestination {
                shard: ProjectLayout::DATABASE.to_string(),
                profile: WorldProfile::FullWorld,
            }],
            Topology::Sharded => vec![
                ImportDestination {
                    shard: ProjectLayout::DATABASE.to_string(),
                    profile: WorldProfile::AllianceEastern,
                },
                ImportDestination {
                    shard: ProjectLayout::KALIMDOR_SHARD.to_string(),
                    profile: WorldProfile::AllianceKalimdor,
                },
                ImportDestination {
                    shard: ProjectLayout::INSTANCE_POOL.to_string(),
                    profile: WorldProfile::Instances,
                },
            ],
        });
    }

    let mut configured = BTreeMap::new();
    let mut shards = BTreeSet::new();
    for assignment in profile_shards {
        let (profile, shard) = assignment.split_once('=').ok_or_else(|| {
            Error::Usage(format!(
                "`--profile-shard` needs PROFILE=SHARD, got {assignment:?}"
            ))
        })?;
        let profile = WorldProfile::parse_sharded(profile).ok_or_else(|| {
            Error::Usage(format!(
                "`--profile-shard` accepts alliance-eastern, starting-eastern, alliance-kalimdor, starting-kalimdor, or instances; got {profile:?}"
            ))
        })?;
        if shard.is_empty()
            || !shard
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return Err(Error::Usage(format!(
                "`--profile-shard` has an invalid shard name {shard:?}; use letters, digits, `-`, or `_`"
            )));
        }
        if !shards.insert(shard) {
            return Err(Error::Usage(format!(
                "World Import Profile destinations must use distinct Shards; {shard:?} is repeated"
            )));
        }
        if configured
            .insert(
                profile.topology_slot(),
                ImportDestination {
                    shard: shard.to_string(),
                    profile,
                },
            )
            .is_some()
        {
            return Err(Error::Usage(format!(
                "`--profile-shard` assigns the {} destination more than once",
                profile.topology_slot().name()
            )));
        }
    }

    let missing: Vec<&str> = WorldProfile::SHARDED
        .iter()
        .filter(|profile| !configured.contains_key(profile))
        .map(|profile| profile.name())
        .collect();
    if !missing.is_empty() {
        return Err(Error::Usage(format!(
            "production profile destinations need one eastern profile, one Kalimdor profile, and instances; missing topology slots {}",
            missing.join(", ")
        )));
    }
    Ok(WorldProfile::SHARDED
        .iter()
        .map(|profile| {
            configured
                .remove(profile)
                .expect("every required profile was checked")
        })
        .collect())
}

/// Print the notice and require an affirmative answer. `--accept` answers it in advance; nothing
/// else does.
fn consent(prompt: &dyn Prompt, accept: bool) -> Result<()> {
    print!("{CONSENT}");
    let _ = std::io::stdout().flush();
    if accept {
        println!("Consent given on the command line (--accept).");
        return Ok(());
    }
    let answer = prompt.ask(CONSENT_QUESTION)?;
    if !answer.eq_ignore_ascii_case("yes") {
        return Err(Error::Usage(format!(
            "not proceeding: the answer was {answer:?}, and only 'yes' is consent. Nothing was \
             fetched, read or changed."
        )));
    }
    Ok(())
}

// =============================================================================================
//  `import vmaps`
// =============================================================================================

/// Drive the importer's `--vmap` mode — exact per-cell model/WMO collision triangles →
/// `game_vmap_chunk` — for each bounded World Shard profile in the running topology.
///
/// No consent gate, on purpose: unlike `import world` this fetches nothing from anyone — the only
/// input is the operator's own client archives, named by the same `--client-data`/config/prompt
/// chain, and the only output is the local database. The notice below still says so before
/// anything is read.
///
/// The canonical profile is shared with the dump, terrain and navigation modes, so collision
/// coverage follows the same bounded slices without this caller reproducing their coordinates.
pub fn run_vmaps(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    prompt: &dyn Prompt,
    options: &VmapOptions,
) -> Result<()> {
    // Same early check as `import world`: a typo in the flag is a usage mistake, refused first.
    if let Some(raw) = &options.client_data {
        validate_client_data(Path::new(raw))?;
    }

    println!("lyracore import vmaps — exact model/WMO collision, from YOUR client");
    println!(
        "Reads the model/WMO archives out of your own 1.12.1 client's Data/ directory and writes"
    );
    println!(
        "per-cell collision triangles into this checkout's local database(s). Nothing is fetched"
    );
    println!("from the network, and nothing read here leaves your machine.");
    println!("This partial import clears content readiness on each changed Shard.");
    println!("Run a full world import afterward to check dependencies and reopen world entry.");
    println!();

    let data = resolve_client_data(project, prompt, options.client_data.as_deref())?;
    println!("   client data: {}", data.display());

    prepare_importer(project, runner)?;

    let mut destinations = import_destinations(project.local_topology()?, &options.profile_shards)?;
    let owner_config = if project.token_file().is_file() {
        temporary_owner_config(&crate::token::resolve_existing(
            runner,
            &project.token_file(),
        )?)?
    } else {
        None
    };
    for destination in &mut destinations {
        destination.recorded_maps(project)?;
    }
    let world_shards: Vec<ImportDestination> = destinations
        .into_iter()
        .filter(|destination| destination.profile.has_bounded_slices())
        .collect();
    for destination in &world_shards {
        let shard = destination.shard.as_str();
        let profile = destination.profile.name();
        println!();
        println!("==> {shard}: vmap extract + import ({profile})");
        let command = with_owner_config(
            vmap_command(project, destination, &data),
            owner_config.as_ref(),
        );
        timed_stage(
            &format!("collision geometry on {shard} ({profile})"),
            || runner.run_streaming(&command),
        )
        .map_err(|e| {
            stage_failure(
                &format!("importing vmaps for {shard} ({profile})"),
                &format!(
                    "The extract reads model.MPQ/wmo.MPQ out of the client archives; \
                     `no MCNK cells intersected the profile` means its bounded slices matched no \
                     tiles. The --apply half needs the node up and the World Shard published \
                     (`{}`).",
                    project.start_command()
                ),
                e,
            )
        })?;
    }

    println!();
    println!("vmaps imported. After content verification and review, use approve_initial_vmap_import with the active generation IDs for first approval, or set_vmap_enabled true to restore collision.");
    println!("World entry remains closed until a full world import completes with the same profile assignments.");
    println!("Run `lyracore import world`, then `lyracore import check`.");
    Ok(())
}

// =============================================================================================
//  locating and validating the client data
// =============================================================================================

/// Use `--client-data` first, then the configured path if it still validates, then ask.
/// A validated flag initializes an unset client path. A different configured path stays in place
/// for later commands such as `client sync`. A validated prompt answer saves or repairs config.
pub(crate) fn resolve_client_data(
    project: &ProjectLayout,
    prompt: &dyn Prompt,
    flag: Option<&str>,
) -> Result<PathBuf> {
    let config_path = project.config_file();
    if let Some(raw) = flag {
        let path = Path::new(raw);
        validate_client_data(path)?;
        let canonical = std::fs::canonicalize(path)?;
        let mut config = crate::config::Config::load(&config_path)?;
        if let Some(configured) = &config.client_data {
            // Stored relative paths are relative to the project, even from a subdirectory.
            let configured_path = project.root.join(configured);
            let resolved = std::fs::canonicalize(&configured_path).unwrap_or(configured_path);
            if resolved != canonical {
                println!(
                    "   {configured} stays configured. To change it, run `lyracore config set client-data PATH`."
                );
            }
        } else {
            save_client_data(&mut config, &config_path, &canonical)?;
        }
        return Ok(canonical);
    }

    let mut config = crate::config::Config::load(&config_path)?;
    if let Some(raw) = config.client_data.clone() {
        let path = Path::new(&raw);
        match inspect_client_data(path) {
            Ok(notes) => {
                for note in notes {
                    println!("{note}");
                }
                println!("   client data (from {}): {}", config_path.display(), raw);
                return Ok(std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()));
            }
            Err(e) => println!(
                "   the configured client data ({raw}) is no longer valid: {e}\n   (re-set it \
                 with `lyracore config set client-data <path>`) — asking instead."
            ),
        }
    }

    println!("   Where is your 1.12.1 client's Data/ directory?");
    println!("   (the one containing dbc.MPQ and terrain.MPQ — e.g. /games/WoW-1.12.1/Data)");
    let answer = prompt.ask("   Path: ")?;
    if answer.is_empty() {
        return Err(Error::Usage(
            "no client data path given. LyraCore does not supply a client; point \
             --client-data at the Data/ directory of a 1.12.1 install you own."
                .to_string(),
        ));
    }
    let path = Path::new(&answer);
    validate_client_data(path)?;
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    save_client_data(&mut config, &config_path, &canonical)?;
    Ok(canonical)
}

fn save_client_data(
    config: &mut crate::config::Config,
    config_path: &Path,
    data: &Path,
) -> Result<()> {
    config.client_data = Some(data.to_string_lossy().to_string());
    config.save(config_path)?;
    println!("   saved to {} — won't ask again.", config_path.display());
    Ok(())
}

fn windows_path_hint(raw: &str) -> Option<String> {
    let (drive, rest) = raw.split_at_checked(2)?;
    let letter = drive.strip_suffix(':')?.chars().next()?;
    if !letter.is_ascii_alphabetic() {
        return None;
    }
    if !rest.starts_with(['\\', '/']) {
        return Some(format!(
            "This looks like a Windows path whose backslashes the shell removed. In WSL, convert \
             it inside single quotes: \"$(wslpath '{letter}:\\path\\to\\Data')\""
        ));
    }
    let translated = format!(
        "/mnt/{}{}",
        letter.to_ascii_lowercase(),
        rest.replace('\\', "/")
    );
    Some(format!(
        "This is a Windows path. In WSL, Windows drives are under /mnt; use \"{translated}\", \
         in quotes"
    ))
}

/// Does this look like the `Data/` directory of a 1.12.1 client? The printing wrapper around
/// [`inspect_client_data`] — same checks, same error strings, but the optional-archive notes go
/// straight to stdout instead of coming back as data.
fn validate_client_data(path: &Path) -> Result<()> {
    for note in inspect_client_data(path)? {
        println!("{note}");
    }
    Ok(())
}

/// The pure form of [`validate_client_data`]: does this look like the `Data/` directory of a
/// 1.12.1 client, and if so, what should the operator be told about it?
///
/// Cheap checks only, but the three that matter: it exists, it is the Data directory rather than
/// the install directory ABOVE it (by far the most common mistake), and it is vanilla rather than
/// a later expansion (whose merged archives would otherwise fail as an inscrutable DBC parse error
/// several minutes in). `Ok` carries the optional-archive notes rather than printing them, so
/// `lyracore doctor` can ask the same question without a `check_client_data` that talks to a
/// terminal.
pub fn inspect_client_data(path: &Path) -> Result<Vec<String>> {
    if !path.exists() {
        let raw = path.to_string_lossy();
        if let Some(hint) = windows_path_hint(&raw) {
            return Err(Error::Usage(format!("no such directory: {raw}. {hint}")));
        }
        return Err(Error::Usage(format!(
            "no such directory: {}. Set client-data to your 1.12.1 client's Data/ directory.",
            path.display()
        )));
    }
    if !path.is_dir() {
        return Err(Error::Usage(format!(
            "{} is not a directory. client-data must name the client's Data/ directory, not a \
             file inside it.",
            path.display()
        )));
    }

    let missing: Vec<&str> = REQUIRED_ARCHIVES
        .iter()
        .filter(|(name, _)| !path.join(name).exists())
        .map(|(name, _)| *name)
        .collect();

    if !missing.is_empty() {
        // The install directory, one level up from Data/, is the usual near-miss. Say so rather
        // than making the operator guess what "does not look like" means.
        let nested = path.join("Data");
        if REQUIRED_ARCHIVES
            .iter()
            .all(|(name, _)| nested.join(name).exists())
        {
            return Err(Error::Usage(format!(
                "{} looks like the client's INSTALL directory, not its Data/ directory. Use the \
                 Data/ directory itself:\n  {}",
                path.display(),
                nested.display()
            )));
        }
        let detail: Vec<String> = REQUIRED_ARCHIVES
            .iter()
            .filter(|(name, _)| missing.contains(name))
            .map(|(name, needed_for)| format!("{name} ({needed_for})"))
            .collect();
        return Err(Error::Usage(format!(
            "{} does not look like a 1.12.1 client Data/ directory — missing {}. A 1.12.1 (build \
             5875) install has dbc.MPQ, terrain.MPQ, model.MPQ and wmo.MPQ side by side in Data/.",
            path.display(),
            detail.join(", ")
        )));
    }

    if let Some(found) = POST_VANILLA_ARCHIVES
        .iter()
        .find(|name| path.join(name).exists())
    {
        return Err(Error::Usage(format!(
            "{} contains {found}, which only exists in The Burning Crusade and later. LyraCore \
             speaks the 1.12.1 (build 5875) protocol and reads 1.12.1 DBC schemas; a later \
             client's tables would fail to parse partway through the import.",
            path.display()
        )));
    }

    let mut notes = Vec::new();
    for name in OPTIONAL_ARCHIVES {
        if !path.join(name).exists() {
            notes.push(format!(
                "   NOTE: no {name} in {} — the navigation/line-of-sight grid will be built from \
                 whatever geometry is available, which may be less than the full world.",
                path.display()
            ));
        }
    }
    Ok(notes)
}

const UNTESTED_SNAPSHOT: &str =
    "This snapshot is not tested with this version of LyraCore. Parts of \
     the world can be broken. Run `lyracore import` without --latest for the tested one.";

fn pull_command(project: &ProjectLayout, latest: bool) -> CommandSpec {
    let command = CommandSpec::new("python3")
        .arg(project.pull_vmangos_script().display().to_string())
        .arg("--output")
        .arg(project.world_source_dir().display().to_string())
        .cwd(project.root.clone());
    if latest {
        command
    } else {
        command.arg("--locked")
    }
}

/// Builds the importer in a Source Checkout; a Release ships it built. Shared with
/// `cmd/client.rs`: `client sync` drives the same importer's `--pack-client` mode.
pub(crate) fn prepare_importer(project: &ProjectLayout, runner: &dyn ProcessRunner) -> Result<()> {
    let Some(build) = project.importer_build() else {
        return Ok(());
    };
    runner.run_and_wait(&build).map_err(|e| {
        stage_failure(
            "building the importer",
            "The importer builds with the checkout's own pinned toolchain — `lyracore doctor` \
             checks the prerequisites.",
            e,
        )
    })?;
    Ok(())
}

/// Name the destination Shard, local HTTP node and native publisher explicitly.
pub(crate) fn importer_command(project: &ProjectLayout, database: &str) -> CommandSpec {
    let command = CommandSpec::new(project.importer_bin().to_string_lossy().to_string());
    let command = if project.has_native_host() {
        command.env(
            SPACETIME_CONFIG_VAR,
            project.native_cli_config().to_string_lossy(),
        )
    } else {
        command
    };
    command
        .arg("--db")
        .arg(database)
        .arg("--server")
        .arg(project.stdb_uri())
        .env("LYRACORE_DEFER_CONTENT_READY", "1")
        .cwd(project.root.clone())
}

fn world_etl_commands(
    project: &ProjectLayout,
    client_data: &Path,
    destination: &ImportDestination,
    snapshot: &WorldSnapshot,
) -> Vec<(&'static str, &'static str, CommandSpec)> {
    let data = client_data.to_string_lossy().to_string();
    let database = destination.shard.as_str();
    let profile = destination.profile;
    let dump = importer_command(project, database)
        .arg("--dump")
        .arg(&snapshot.sqlite_path)
        .arg("--source-sha")
        .arg(&snapshot.commit)
        .arg("--dbc")
        .arg(&data)
        .arg("--world-profile")
        .arg(profile.name())
        .arg("--apply");

    let mut commands = vec![(
        "world content (spells, creatures, quests, loot, vendors, gameobjects)",
        "The dump families are clear+reload — a failed run leaves the target partially loaded; \
         re-run after fixing the cause. `no spawns matched the profile` means the canonical \
         profile does not fit the selected dump; verify its dump-derived scope in the importer.",
        dump,
    )];

    if profile.has_bounded_slices() {
        commands.extend([
            (
            "terrain heightmap (ground-z)",
            "Reads terrain.MPQ. A self-check failure is an axis/interpolation regression, not a \
             missing file — do not re-run past it.",
            importer_command(project, database)
                .arg("--terrain")
                .arg(&data)
                .arg("--world-profile")
                .arg(profile.name())
                .arg("--apply"),
            ),
            (
            "nav grid (walkability / line of sight)",
            "Reads model.MPQ/wmo.MPQ. A handful of M2 parse warnings is expected (decorative \
             props); a calibration failure means transform drift and must not be re-run past.",
            importer_command(project, database)
                .arg("--nav")
                .arg(&data)
                .arg("--world-profile")
                .arg(profile.name())
                .arg("--apply"),
            ),
        ]);
    }

    if profile.includes_eastern_corridors() || profile.includes_instances() {
        commands.push((
            "collision geometry for the selected maps",
            "Reads wmo.MPQ and model.MPQ. The profile must include collision geometry for every \
             WMO map; a failure leaves the destination unavailable for play.",
            vmap_command(project, destination, client_data),
        ));
    }

    commands.push((
        "door and button collision models",
        "Check the client geometry archives and imported GameObjects.",
        importer_command(project, database)
            .arg("--go-models")
            .arg(&data)
            .arg("--dump")
            .arg(&snapshot.sqlite_path)
            .arg("--apply"),
    ));
    if profile != WorldProfile::FullWorld {
        commands.push((
            "character-creation + faction DBC tables",
            "Reads dbc.MPQ. Missing starting outfits block Character creation.",
            importer_command(project, database)
                .arg("--dbc")
                .arg(&data)
                .arg("--taxi-mounts")
                .arg(&snapshot.sqlite_path)
                .arg("--source-sha")
                .arg(&snapshot.commit)
                .arg("--apply"),
        ));
    }
    commands.push((
        "real talent trees (TalentTab.dbc + Talent.dbc)",
        "Reads dbc.MPQ. Referenced talent spells must exist in the imported catalogue.",
        importer_command(project, database)
            .arg("--dbc")
            .arg(&data)
            .arg("--talents")
            .arg("--apply"),
    ));
    if profile == WorldProfile::FullWorld {
        commands.push((
            "class trainer offerings",
            "Check the snapshot and client spell data used by the world import.",
            CommandSpec::new("bash")
                .arg(
                    project
                        .importer_scripts_dir()
                        .join(ProjectLayout::CLASS_SPELLS_FILE)
                        .to_string_lossy(),
                )
                .arg(&data)
                .env(
                    "LYRACORE_IMPORTER",
                    project.importer_bin().to_string_lossy(),
                )
                .env("DB", database)
                .env("SPACETIME_SERVER", project.stdb_uri())
                .env("DUMP", &snapshot.sqlite_path)
                .env("SOURCE_SHA", &snapshot.commit)
                .env("LYRACORE_DEFER_CONTENT_READY", "1")
                .cwd(project.root.clone()),
        ));
    }
    commands
}

/// Native calls use the private publisher; every call names the local HTTP node.
pub(crate) fn call_command(project: &ProjectLayout, database: &str, reducer: &str) -> CommandSpec {
    call_command_to(project, &project.stdb_uri(), database, reducer)
}

/// [`call_command`] against an explicit node, for `publish --server`.
pub(crate) fn call_command_to(
    project: &ProjectLayout,
    server: &str,
    database: &str,
    reducer: &str,
) -> CommandSpec {
    let mut command = CommandSpec::new("spacetime");
    if project.has_native_host() {
        command = command
            .arg("--config-path")
            .arg(project.native_cli_config().to_string_lossy());
    }
    command
        .arg("call")
        .arg("--server")
        .arg(server)
        .arg(database)
        .arg(reducer)
        .cwd(project.root.clone())
}

/// Native SQL uses the same publisher and HTTP node as [`call_command`].
pub(crate) fn sql_command(project: &ProjectLayout, database: &str, query: &str) -> CommandSpec {
    let config = project
        .has_native_host()
        .then(|| project.native_cli_config());
    sql_command_with_config(project, database, query, config.as_deref())
}

fn sql_command_with_config(
    project: &ProjectLayout,
    database: &str,
    query: &str,
    config: Option<&Path>,
) -> CommandSpec {
    let mut command = CommandSpec::new("spacetime");
    if let Some(path) = config {
        command = command
            .arg("--config-path")
            .arg(path.to_string_lossy().to_string());
    }
    command
        .arg("sql")
        .arg("--server")
        .arg(project.stdb_uri())
        .arg(database)
        .arg(query)
        .cwd(project.root.clone())
}

fn vmap_command(
    project: &ProjectLayout,
    destination: &ImportDestination,
    client_data: &Path,
) -> CommandSpec {
    importer_command(project, &destination.shard)
        .arg("--vmap")
        .arg(client_data.to_string_lossy().to_string())
        .arg("--world-profile")
        .arg(destination.profile.name())
        .arg("--apply")
}

fn elapsed(duration: Duration) -> String {
    let seconds = duration.as_secs();
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

// Child processes and verification queries can be quiet for minutes. Dropping
// the sender wakes the reporter immediately, including on an early failure.
fn timed_stage<T>(name: &str, work: impl FnOnce() -> Result<T>) -> Result<T> {
    use std::sync::mpsc::{channel, RecvTimeoutError};
    let started = Instant::now();
    std::thread::scope(|scope| {
        let (done, receiver) = channel::<()>();
        scope.spawn(move || {
            while let Err(RecvTimeoutError::Timeout) =
                receiver.recv_timeout(Duration::from_secs(30))
            {
                println!(
                    "   {name} still running ({} elapsed)",
                    elapsed(started.elapsed())
                );
            }
        });
        let result = work();
        drop(done);
        result
    })
}

fn stage(number: u8, total: u8, what: &str) {
    println!();
    println!("==> [{number}/{total}] {what}");
}

/// Wrap a stage failure with what to do about it, keeping the child's own diagnosis.
fn stage_failure(what: &str, advice: &str, cause: Error) -> Error {
    Error::Process(format!("{what} failed.\n  {advice}\n  ({cause})"))
}

// =============================================================================================
//  the FLOOR_* manifest assertions — the port of import-world.sh's `chk` block
// =============================================================================================

/// Every FLOOR_* key the assertion pass below consumes — one per `chk`, in assertion order. Kept
/// in lockstep with `importer/scripts/import-manifest.sh` (the same contract the core repo's
/// import-manifest-smoke.sh pins for the bash consumer): `run_world` demands every one of these
/// from the sourced manifest BEFORE the first stage runs, so a floor that goes missing fails the
/// import up front instead of downgrading its check to a silent pass.
const CONSUMED_FLOORS: [&str; 71] = [
    "FLOOR_HUMAN_START_POSITIONS",
    "FLOOR_DWARF_START_POSITIONS",
    "FLOOR_GNOME_START_POSITIONS",
    "FLOOR_NIGHT_ELF_START_POSITIONS",
    "FLOOR_DWARF_START_ITEMS_CLASSES",
    "FLOOR_GNOME_START_ITEMS_CLASSES",
    "FLOOR_NIGHT_ELF_START_ITEMS_CLASSES",
    "FLOOR_CORRIDOR_QUEST_LEVEL_BAND",
    "FLOOR_GRAVEYARD_ZONE_RESOLVE",
    "FLOOR_DUN_MOROGH_START",
    "FLOOR_LOCH_MODAN_CONTENT",
    "FLOOR_CORRIDOR_GAMEOBJECTS",
    "FLOOR_TELDRASSIL_START",
    "FLOOR_DARKSHORE_CONTENT",
    "FLOOR_CLASS_TRAINERS",
    "FLOOR_TRAINER_OFFERINGS_CLASS",
    "FLOOR_TRAINER_OFFERINGS_PROFESSION",
    "FLOOR_GATHER_NODE_GO",
    "FLOOR_TERRAIN_CHUNKS",
    "FLOOR_NAV_CHUNKS",
    "FLOOR_INNKEEPER_FARLEY",
    "FLOOR_CONTINENT_SPAWNS",
    "FLOOR_QUEST_GIVER_RELATIONS",
    "FLOOR_QUESTS_L6_10",
    "FLOOR_QUESTS_L10_20",
    "FLOOR_QUESTS_CHAINED",
    "FLOOR_LIVE_CREATURES",
    "FLOOR_VENDORS",
    "FLOOR_TRAINER_COVERAGE",
    "FLOOR_VENDOR_COVERAGE",
    "FLOOR_QUESTGIVER_COVERAGE",
    "FLOOR_SENTINEL_HILL_VENDOR",
    "FLOOR_START_ITEMS_CLASSES",
    "FLOOR_SPELL_LIST_TEMPLATES",
    "FLOOR_SPELL_TOTAL",
    "FLOOR_SPELL_CHAIN",
    "FLOOR_SPELL_LEARN",
    "FLOOR_SPELL_PROC_EVENT",
    "FLOOR_CREATURE_CHARM_SPELLS",
    "FLOOR_ONKILL_REPUTATION",
    "FLOOR_REPUTATION_SPILLOVER",
    "FLOOR_PAGE_TEXTS",
    "FLOOR_ITEM_WRAPPERS",
    "FLOOR_PET_CREATE_SPELLS",
    "FLOOR_PET_LEVEL_STATS",
    "FLOOR_GEOMANCER_CAST_SPELL",
    "FLOOR_ROGUE_WIZARD_CAST_SPELL",
    "FLOOR_IMP_FIREBOLT_SLOT",
    "FLOOR_IMP_FIREBOLT_SPELL",
    "FLOOR_DEFIAS_FIREBALL_SLOT",
    "FLOOR_SPELL_LIST_SLOTS",
    "FLOOR_GEOMANCER_FIREBALL_SLOT",
    "FLOOR_KNUCKLEDUSTER_PUMMEL_SLOT",
    "FLOOR_AREAS",
    "FLOOR_AREA_TRIGGERS",
    "FLOOR_GRAVEYARDS",
    "FLOOR_TAXI_NODES",
    "FLOOR_TAXI_PATHS",
    "FLOOR_TAXI_PATH_NODES",
    "FLOOR_AREATRIGGER_TELEPORTS",
    "FLOOR_DEADMINES_PORTAL_ROUNDTRIP",
    "FLOOR_DEADMINES_CREATURE_SPAWNS",
    "FLOOR_DEADMINES_GAMEOBJECTS",
    "FLOOR_DEADMINES_BOSSES",
    "FLOOR_DEADMINES_NAMED_LOOT",
    "FLOOR_PICKPOCKET_LOOT",
    "FLOOR_SKINNING_LOOT",
    "FLOOR_GAMEOBJECT_CHEST_LOOT",
    "FLOOR_FISHING_LOOT",
    "FLOOR_CREATURES_WITH_PICKPOCKET",
    "FLOOR_CREATURES_WITH_SKIN",
];

const KNOWN_EMPTY: [u32; 4] = [2485, 4732, 2879, 15351];

/// The FLOOR_* minimums, as sourced from the manifest by [`load_floors`].
struct Floors(BTreeMap<String, i64>);

impl Floors {
    fn get(&self, key: &str) -> Result<i64> {
        self.0.get(key).copied().ok_or_else(|| {
            Error::Process(format!(
                "{} defines no {key} — every assertion in this flow must find its floor there. A \
                 floor that has gone missing would otherwise read as a check that silently \
                 stopped existing, which is the one failure mode this pipeline cannot afford.",
                ProjectLayout::IMPORT_MANIFEST_SCRIPT
            ))
        })
    }

    fn require(&self, keys: &[&str]) -> Result<()> {
        for key in keys {
            self.get(key)?;
        }
        Ok(())
    }
}

// Sourcing evaluates the profile overrides before returning FLOOR_* values.
const FLOOR_DUMP_SNIPPET: &str = r#"set -u; source "$1" >/dev/null || exit 1; for v in "${!FLOOR_@}"; do printf '%s=%s\n' "$v" "${!v}"; done"#;

fn floors_command(project: &ProjectLayout, profile: &str) -> CommandSpec {
    CommandSpec::new("bash")
        .arg("-c")
        .arg(FLOOR_DUMP_SNIPPET)
        .arg("bash")
        .arg(
            project
                .import_manifest_script()
                .to_string_lossy()
                .to_string(),
        )
        .env("MAP", "0")
        .env("SLICE", "1")
        .env("WORLD_PROFILE", profile)
        .cwd(project.root.clone())
}

fn load_floors(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    profile: &str,
) -> Result<Floors> {
    let output = runner
        .run_and_wait(&floors_command(project, profile))
        .map_err(|e| {
            stage_failure(
                "reading the import floors",
                "importer/scripts/import-manifest.sh is a KEY=value data file and must stay \
             `source`able — see its header.",
                e,
            )
        })?;
    let mut floors = BTreeMap::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (key, value) = line.split_once('=').ok_or_else(|| {
            Error::Process(format!(
                "unparseable line from {}: {line:?} — expected FLOOR_KEY=integer",
                ProjectLayout::IMPORT_MANIFEST_SCRIPT
            ))
        })?;
        let value: i64 = value.trim().parse().map_err(|_| {
            Error::Process(format!(
                "{}: {key} is not a number ({:?}) — the FLOOR_* section is KEY=value integers \
                 only, per its own header.",
                ProjectLayout::IMPORT_MANIFEST_SCRIPT,
                value.trim()
            ))
        })?;
        floors.insert(key.trim().to_string(), value);
    }
    Ok(Floors(floors))
}

/// Which output lines of a `spacetime sql` count as rows — the ports of the bash `n()` patterns.
#[derive(Clone, Copy)]
enum RowMatch {
    /// `^ *[0-9]` — any row whose first field is numeric (the default).
    Numeric,
    /// `[0-9]` — any line with a digit anywhere.
    AnyDigit,
    /// `[0-9]{6,}` — live-entity guids; a six-plus digit run, so template ids cannot count.
    Guid,
    /// `^ *N *$` — exactly this number on a row of its own (the graveyard resolve probe).
    Exactly(i64),
}

impl RowMatch {
    fn matches(self, line: &str) -> bool {
        match self {
            RowMatch::Numeric => line
                .trim_start()
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit()),
            RowMatch::AnyDigit => line.chars().any(|c| c.is_ascii_digit()),
            RowMatch::Guid => {
                let mut run = 0;
                for c in line.chars() {
                    if c.is_ascii_digit() {
                        run += 1;
                        if run >= 6 {
                            return true;
                        }
                    } else {
                        run = 0;
                    }
                }
                false
            }
            RowMatch::Exactly(n) => line.trim() == n.to_string(),
        }
    }
}

/// The lines of a `spacetime sql` answer that are a bare number — the port of the bash `q_list`,
/// backing the checks that filter or dedup raw values instead of counting rows.
fn numeric_values(output: &str) -> Vec<i64> {
    output
        .lines()
        .filter_map(|line| {
            let t = line.trim();
            if t.is_empty() || !t.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            t.parse().ok()
        })
        .collect()
}

/// A `spacetime sql` answer as rows of cells — data lines start with a space; cells split on `|`.
/// The port of the coverage audit's python `rows()` helper.
pub(crate) fn table_cells(output: &str) -> Vec<Vec<String>> {
    output
        .lines()
        .filter(|line| line.starts_with(' '))
        .map(|line| {
            line.trim()
                .trim_matches('|')
                .split('|')
                .map(|cell| cell.trim().to_string())
                .collect()
        })
        .collect()
}

/// The assertion pass's working state: every query goes through [`Assertions::sql`], every
/// comparison through [`Assertions::chk`], and failures are COLLECTED — the whole picture prints
/// before the run fails, exactly like the bash `fail=1` bookkeeping.
struct Assertions<'a> {
    project: &'a ProjectLayout,
    runner: &'a dyn ProcessRunner,
    database: &'a str,
    floors: &'a Floors,
    owner_config: Option<&'a Path>,
    failed: usize,
}

impl Assertions<'_> {
    /// One query, with the #440 discipline: a FAILED query is not the same as zero rows, and
    /// conflating them is how one dead connection turns into dozens of fake "table is empty"
    /// FAILs — so the first failure aborts the whole pass instead of reading as a count of 0.
    fn sql(&self, query: &str) -> Result<String> {
        self.runner
            .run_and_wait(&sql_command_with_config(
                self.project,
                self.database,
                query,
                self.owner_config,
            ))
            .map_err(|e| {
                Error::Process(format!(
                    "a verification query against '{db}' failed — a failed query is NOT zero \
                     rows, so no further assertion is reported. Check the node is up and '{db}' \
                     is published (`{}`), then re-run `lyracore import world`.\n  \
                     ({e})",
                    self.project.status_command(),
                    db = self.database
                ))
            })
    }

    fn count(&self, query: &str, rows: RowMatch) -> Result<i64> {
        Ok(self
            .sql(query)?
            .lines()
            .filter(|line| rows.matches(line))
            .count() as i64)
    }

    fn ids(&self, query: &str) -> Result<BTreeSet<u64>> {
        Ok(self
            .sql(query)?
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect())
    }

    fn active_cells(&self, kind: u8, table: &str) -> Result<i64> {
        let mut total = 0;
        for generation in self.ids(&format!(
            "SELECT id FROM game_geometry_generation WHERE kind = {kind} AND state = 1"
        ))? {
            total += self.count(
                &format!("SELECT key FROM {table} WHERE generation_id = {generation}"),
                RowMatch::Numeric,
            )?;
        }
        Ok(total)
    }

    fn gameobjects(&self, map: Option<u32>) -> Result<i64> {
        // Count each pool member once, independent of which members are currently live.
        let filter = map.map(|id| format!("map_id = {id}"));
        let static_rows = self.count(
            &format!(
                "SELECT guid FROM game_gameobject WHERE guid < 17370524500256358400{}",
                filter
                    .as_ref()
                    .map(|f| format!(" AND {f}"))
                    .unwrap_or_default()
            ),
            RowMatch::Numeric,
        )?;
        let members = self.count(
            &format!(
                "SELECT point_id FROM game_gameobject_pool_member{}",
                filter.map(|f| format!(" WHERE {f}")).unwrap_or_default()
            ),
            RowMatch::Numeric,
        )?;
        Ok(static_rows + members)
    }

    fn values(&self, query: &str) -> Result<Vec<i64>> {
        Ok(numeric_values(&self.sql(query)?))
    }

    fn chk(&mut self, key: &'static str, label: &str, actual: i64) -> Result<()> {
        let floor = self.floors.get(key)?;
        self.minimum(label, actual, floor);
        Ok(())
    }

    fn minimum(&mut self, label: &str, actual: i64, floor: i64) {
        if actual < floor {
            println!("  FAIL  {label}: got {actual}, want >= {floor}");
            self.failed += 1;
        } else {
            println!("  ok    {label}: {actual}");
        }
    }

    fn chk_count(
        &mut self,
        key: &'static str,
        label: &str,
        query: &str,
        rows: RowMatch,
    ) -> Result<()> {
        let actual = self.count(query, rows)?;
        self.chk(key, label, actual)
    }
}

fn service_coverage(
    label: &str,
    service: &str,
    bit: u32,
    spawned: &BTreeSet<u32>,
    templates: &BTreeMap<u32, (u32, String)>,
    providers: &BTreeSet<u32>,
) -> (i64, String) {
    let mut providing = 0;
    let mut known = 0;
    let mut missing = Vec::new();
    for entry in spawned {
        let Some((flags, name)) = templates.get(entry) else {
            continue;
        };
        if flags & bit == 0 {
            continue;
        }
        if providers.contains(entry) {
            providing += 1;
        } else if KNOWN_EMPTY.contains(entry) {
            known += 1;
        } else {
            missing.push((entry, name));
        }
    }
    let total = providing + known + missing.len();
    let mut line = format!(
        "   {label} ({total} marked) — {providing} with {service}, {} without {service}",
        missing.len()
    );
    if !missing.is_empty() {
        let names = missing
            .iter()
            .take(3)
            .map(|(entry, name)| format!("{name} #{entry}"))
            .collect::<Vec<_>>();
        line.push_str(&format!(" (including {})", names.join(", ")));
    }
    if known > 0 {
        line.push_str(&format!(", {known} expected to offer none"));
    }
    (providing as i64, line)
}

fn verify_alliance_creation_data(a: &mut Assertions<'_>) -> Result<()> {
    for (key, label, query) in [
        (
            "FLOOR_HUMAN_START_POSITIONS",
            "Human start positions (all 6 classes, map 0)",
            "SELECT race_class FROM game_start_position WHERE race=1 AND map_id=0",
        ),
        (
            "FLOOR_DWARF_START_POSITIONS",
            "Dwarf start positions (all 5 classes, map 0)",
            "SELECT race_class FROM game_start_position WHERE race=3 AND map_id=0",
        ),
        (
            "FLOOR_GNOME_START_POSITIONS",
            "Gnome start positions (all 4 classes, map 0)",
            "SELECT race_class FROM game_start_position WHERE race=7 AND map_id=0",
        ),
        (
            "FLOOR_NIGHT_ELF_START_POSITIONS",
            "Night Elf start positions (all 5 classes, map 1)",
            "SELECT race_class FROM game_start_position WHERE race=4 AND map_id=1",
        ),
    ] {
        a.chk_count(key, label, query, RowMatch::Numeric)?;
    }

    for (key, label, query) in [
        (
            "FLOOR_DWARF_START_ITEMS_CLASSES",
            "Dwarf start-item families (no Human fallback)",
            "SELECT race_class FROM game_start_item WHERE race_class=769 OR race_class=770 OR race_class=771 OR race_class=772 OR race_class=773",
        ),
        (
            "FLOOR_GNOME_START_ITEMS_CLASSES",
            "Gnome start-item families (no Human fallback)",
            "SELECT race_class FROM game_start_item WHERE race_class=1793 OR race_class=1796 OR race_class=1800 OR race_class=1801",
        ),
        (
            "FLOOR_NIGHT_ELF_START_ITEMS_CLASSES",
            "Night Elf start-item families (no Human fallback)",
            "SELECT race_class FROM game_start_item WHERE race_class=1025 OR race_class=1027 OR race_class=1028 OR race_class=1029 OR race_class=1035",
        ),
    ] {
        let families: BTreeSet<i64> = a.values(query)?.into_iter().collect();
        a.chk(key, label, families.len() as i64)?;
    }
    Ok(())
}

fn verify_named_corridor(
    a: &mut Assertions<'_>,
    label: &str,
    map: i64,
    giver: u32,
    floor: &'static str,
) -> Result<()> {
    a.chk_count(
        floor,
        &format!("{label} correct-map quest-giver spawn ({giver}, map {map})"),
        &format!("SELECT guid FROM game_creature_spawn WHERE entry={giver} AND map_id={map}"),
        RowMatch::AnyDigit,
    )?;
    a.chk_count(
        floor,
        &format!("{label} quest-giver relation ({giver})"),
        &format!("SELECT quest_entry FROM game_creature_quest WHERE creature_entry={giver}"),
        RowMatch::Numeric,
    )?;
    let mut levels_in_band = 0;
    for quest in a.values(&format!(
        "SELECT quest_entry FROM game_creature_quest WHERE creature_entry={giver}"
    ))? {
        levels_in_band += a
            .values(&format!(
                "SELECT quest_level FROM game_quest_template WHERE entry={quest}"
            ))?
            .into_iter()
            .filter(|level| (1..=20).contains(level))
            .count() as i64;
    }
    a.chk(
        "FLOOR_CORRIDOR_QUEST_LEVEL_BAND",
        &format!("{label} quest level band (1-20)"),
        levels_in_band,
    )
}

fn verify_graveyard_zone(a: &mut Assertions<'_>, label: &str, zone: i64) -> Result<()> {
    let mut resolved = 0;
    for id in a.values(&format!(
        "SELECT safe_loc_id FROM game_graveyard_zone WHERE zone_id = {zone}"
    ))? {
        if a.count(
            &format!("SELECT id FROM game_graveyard WHERE id = {id}"),
            RowMatch::Exactly(id),
        )? > 0
        {
            resolved += 1;
        }
    }
    a.chk(
        "FLOOR_GRAVEYARD_ZONE_RESOLVE",
        &format!("{label} graveyard-zone links resolve (zone {zone})"),
        resolved,
    )
}

fn verify_profile_corridors(a: &mut Assertions<'_>, profile: WorldProfile) -> Result<()> {
    if profile.includes_eastern_corridors() {
        verify_named_corridor(a, "Dun Morogh start", 0, 658, "FLOOR_DUN_MOROGH_START")?;
        a.chk_count(
            "FLOOR_DUN_MOROGH_START",
            "Dun Morogh Paladin trainer (Bromos Grummner 926)",
            "SELECT spell_id FROM game_trainer_spell WHERE trainer_entry=926",
            RowMatch::Numeric,
        )?;
        a.chk_count(
            "FLOOR_DUN_MOROGH_START",
            "Dun Morogh vendor (Durnan Furcutter 836)",
            "SELECT item_entry FROM game_npc_vendor WHERE creature_entry=836",
            RowMatch::Numeric,
        )?;
        verify_named_corridor(
            a,
            "Loch Modan follow-on",
            0,
            1340,
            "FLOOR_LOCH_MODAN_CONTENT",
        )?;
        a.chk_count(
            "FLOOR_LOCH_MODAN_CONTENT",
            "Loch Modan Mining trainer (Brock Stoneseeker 1681)",
            "SELECT spell_id FROM game_trainer_spell WHERE trainer_entry=1681",
            RowMatch::Numeric,
        )?;
        a.chk(
            "FLOOR_CORRIDOR_GAMEOBJECTS",
            "Eastern profile GameObjects (map 0)",
            a.gameobjects(Some(0))?,
        )?;
        verify_graveyard_zone(a, "Dun Morogh", 1)?;
        verify_graveyard_zone(a, "Loch Modan", 38)?;
    }
    if profile.includes_kalimdor_corridors() {
        verify_named_corridor(a, "Teldrassil start", 1, 2079, "FLOOR_TELDRASSIL_START")?;
        a.chk_count(
            "FLOOR_TELDRASSIL_START",
            "Teldrassil Warrior trainer (Alyissia 3593)",
            "SELECT spell_id FROM game_trainer_spell WHERE trainer_entry=3593",
            RowMatch::Numeric,
        )?;
        verify_named_corridor(
            a,
            "Darkshore follow-on",
            1,
            10219,
            "FLOOR_DARKSHORE_CONTENT",
        )?;
        a.chk_count(
            "FLOOR_DARKSHORE_CONTENT",
            "Darkshore vendor (Laird 4200)",
            "SELECT item_entry FROM game_npc_vendor WHERE creature_entry=4200",
            RowMatch::Numeric,
        )?;
        a.chk(
            "FLOOR_CORRIDOR_GAMEOBJECTS",
            "Kalimdor profile GameObjects (map 1)",
            a.gameobjects(Some(1))?,
        )?;
        verify_graveyard_zone(a, "Teldrassil", 141)?;
        verify_graveyard_zone(a, "Darkshore", 148)?;
    }
    Ok(())
}

fn verify_spatial_maps(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    database: &str,
    maps: &[u32],
    config: Option<&Path>,
) -> Result<()> {
    let mut seen = BTreeSet::new();
    for table in [
        "game_creature_spawn",
        "game_gameobject",
        "game_terrain_chunk",
        "game_geometry_generation WHERE state = 1",
        "game_nav_chunk",
    ] {
        let output = runner.run_and_wait(&sql_command_with_config(
            project,
            database,
            &format!("SELECT map_id FROM {table}"),
            config,
        ))?;
        seen.extend(
            output
                .lines()
                .filter_map(|line| line.trim().parse::<u32>().ok()),
        );
    }
    if !seen.contains(&0) || seen.iter().any(|id| !maps.contains(id)) {
        return Err(Error::Process(format!(
            "spatial maps {seen:?} do not match full-world scope {maps:?}"
        )));
    }
    Ok(())
}

fn verify_eventai(a: &mut Assertions<'_>) -> Result<()> {
    let mut subjects = BTreeSet::new();
    let output = a.sql(
        "SELECT id, creature_entry, creature_guid, definition_revision FROM game_creature_ai_definition",
    )?;
    for row in table_cells(&output) {
        let [id, entry, guid, _revision] = row.as_slice() else {
            continue;
        };
        if id == "id" {
            continue;
        }
        let (Ok(entry), Ok(guid)) = (entry.parse::<u32>(), guid.parse::<u64>()) else {
            return Err(Error::Process(format!(
                "invalid EventAI subject for definition {id}"
            )));
        };
        if (entry == 0) == (guid == 0) || !subjects.insert((entry, guid)) {
            return Err(Error::Process(format!(
                "malformed or duplicate EventAI subject for definition {id}"
            )));
        }
    }
    Ok(())
}

fn verify_caster_spell_catalogue(a: &mut Assertions<'_>) -> Result<()> {
    let mut missing = 0;
    let catalogue: BTreeSet<_> = a
        .values("SELECT spell_id FROM game_spell")?
        .into_iter()
        .collect();
    for (table, owner) in [
        ("game_creature_cast", "creature_entry"),
        ("game_creature_spell", "creature_entry"),
        ("game_creature_spell_list_slot", "list_id"),
    ] {
        let spells: BTreeSet<i64> = a
            .values(&format!("SELECT spell_id FROM {table}"))?
            .into_iter()
            .collect();
        for spell in spells.difference(&catalogue) {
            let entries: BTreeSet<i64> = a
                .values(&format!(
                    "SELECT {owner} FROM {table} WHERE spell_id = {spell}"
                ))?
                .into_iter()
                .collect();
            println!(
                "  FAIL  caster spell catalogue: {table} {owner} {entries:?} reference missing spell {spell}"
            );
            missing += 1;
        }
    }
    if missing == 0 {
        println!("  ok    caster spell catalogue: every imported caster spell resolves");
    } else {
        a.failed += missing;
    }
    Ok(())
}

fn verify_skinning_loot(a: &mut Assertions<'_>, profile: WorldProfile) -> Result<()> {
    if profile != WorldProfile::Instances {
        a.chk_count(
            "FLOOR_SKINNING_LOOT",
            "skinning loot rows (game_skinning_loot) [V]",
            "SELECT id FROM game_skinning_loot",
            RowMatch::Numeric,
        )?;
        return a.chk_count(
            "FLOOR_CREATURES_WITH_SKIN",
            "creatures with a skin table (creature_template.skin_loot_id>0) [V]",
            "SELECT entry FROM game_creature_template WHERE skin_loot_id > 0",
            RowMatch::Numeric,
        );
    }

    // Deadmines has no skinnable creatures. Any referenced skinning table must still have loot.
    let referenced: BTreeSet<i64> = a
        .values("SELECT skin_loot_id FROM game_creature_template")?
        .into_iter()
        .filter(|id| *id > 0)
        .collect();
    let imported: BTreeSet<i64> = a
        .values("SELECT skin_loot_id FROM game_skinning_loot")?
        .into_iter()
        .collect();
    let missing: Vec<i64> = referenced.difference(&imported).copied().collect();
    if missing.is_empty() {
        println!(
            "  ok    skinning loot: all {} referenced tables have loot",
            referenced.len()
        );
    } else {
        println!(
            "  FAIL  skinning loot: {} referenced tables have no loot, first IDs: {:?}",
            missing.len(),
            &missing[..missing.len().min(12)]
        );
        a.failed += 1;
    }
    Ok(())
}

/// Profile-aware post-import Verification. Global catalogue checks run on every destination,
/// corridor checks follow the bounded slices, and instance checks run only where map 36 is owned.
fn assert_floors(
    project: &ProjectLayout,
    runner: &dyn ProcessRunner,
    database: &str,
    profile: WorldProfile,
    floors: &Floors,
    owner_config: Option<&Path>,
) -> Result<()> {
    let mut a = Assertions {
        project,
        runner,
        database,
        floors,
        owner_config,
        failed: 0,
    };
    println!("   assertions ({} → {database}):", profile.name());

    verify_alliance_creation_data(&mut a)?;
    verify_profile_corridors(&mut a, profile)?;

    if profile.includes_eastern_corridors() {
        a.chk_count(
            "FLOOR_CLASS_TRAINERS",
            "Goldshire anchor trainers spawned {328,377,906,913,917,927} (NOT total coverage; see the service-coverage audit below)",
            "SELECT guid FROM game_world_entity WHERE owner_guid=0 AND (entry=328 OR entry=377 OR entry=906 OR entry=913 OR entry=917 OR entry=927)",
            RowMatch::Guid,
        )?;
    }
    if profile.has_bounded_slices() {
        a.chk_count(
            "FLOOR_TRAINER_OFFERINGS_CLASS",
            "class trainer offerings (learn_skill_line=0)",
            "SELECT spell_id FROM game_trainer_spell WHERE learn_skill_line = 0",
            RowMatch::Numeric,
        )?;
        a.chk_count(
            "FLOOR_TRAINER_OFFERINGS_PROFESSION",
            "profession learn offerings (learn_skill_line>0)",
            "SELECT spell_id FROM game_trainer_spell WHERE learn_skill_line > 0",
            RowMatch::Numeric,
        )?;

        a.chk(
            "FLOOR_GATHER_NODE_GO",
            "static and pooled GameObjects",
            a.gameobjects(None)?,
        )?;
        a.chk(
            "FLOOR_TERRAIN_CHUNKS",
            "active terrain cells",
            a.active_cells(0, "game_terrain_cell")?,
        )?;
        a.chk(
            "FLOOR_NAV_CHUNKS",
            "active navigation cells",
            a.active_cells(1, "game_navigation_cell")?,
        )?;
        if profile.includes_eastern_corridors() {
            a.chk_count(
                "FLOOR_INNKEEPER_FARLEY",
                "innkeeper Farley(295) spawned",
                "SELECT guid FROM game_world_entity WHERE entry=295 AND owner_guid=0",
                RowMatch::Guid,
            )?;
        }
        for map in profile.spawn_floor_maps() {
            a.chk_count(
                "FLOOR_CONTINENT_SPAWNS",
                &format!("spawn rows on this profile's map ({map})"),
                &format!("SELECT guid FROM game_creature_spawn WHERE map_id = {map}"),
                RowMatch::AnyDigit,
            )?;
        }
        a.chk_count(
            "FLOOR_QUEST_GIVER_RELATIONS",
            "quest-giver relations",
            "SELECT quest_entry FROM game_creature_quest",
            RowMatch::Numeric,
        )?;

        // The quest-level bands filter raw values shell-side in the bash (a single-column inequality
        // filter in SQL is itself the can-return-0-rows-wrongly trap its comment cites) — same here.
        let quest_levels = a.values("SELECT quest_level FROM game_quest_template")?;
        let l6_10 = quest_levels
            .iter()
            .filter(|l| (6..=10).contains(*l))
            .count() as i64;
        a.chk(
            "FLOOR_QUESTS_L6_10",
            "L6-10 quests (quest_level band)",
            l6_10,
        )?;
        let l10_20 = quest_levels
            .iter()
            .filter(|l| (10..=20).contains(*l))
            .count() as i64;
        a.chk(
            "FLOOR_QUESTS_L10_20",
            "L10-20 quests (Westfall quest_level band)",
            l10_20,
        )?;
        let chained = a
            .values("SELECT next_quest_id FROM game_quest_template")?
            .iter()
            .filter(|v| **v > 0)
            .count() as i64;
        a.chk(
            "FLOOR_QUESTS_CHAINED",
            "chained quests (next_quest_id>0) [V]",
            chained,
        )?;
        // Timed quests are coverage-printed only, no floor — plausibly zero in this slice, per the
        // manifest's own note.
        let timed = a
            .values("SELECT limit_time FROM game_quest_template")?
            .iter()
            .filter(|v| **v > 0)
            .count();
        println!("  ..    timed quests (limit_time>0) [V]: {timed}");

        a.chk(
            "FLOOR_LIVE_CREATURES",
            "live creatures without Game Event links",
            a.ids("SELECT guid FROM game_world_entity WHERE entry>0 AND owner_guid=0")?
                .difference(&a.ids("SELECT spawn_guid FROM game_event_link")?)
                .count() as i64,
        )?;
        a.chk_count(
            "FLOOR_VENDORS",
            "vendors (npc_vendor)",
            "SELECT item_entry FROM game_npc_vendor",
            RowMatch::Numeric,
        )?;

        // A nonempty provider table can still miss every spawned trainer in a starting zone.
        println!("   NPC services by creature type. The checks below use the number that offer each service.");
        let mut templates: BTreeMap<u32, (u32, String)> = BTreeMap::new();
        for row in table_cells(&a.sql("SELECT entry, npc_flags, name FROM game_creature_template")?)
        {
            let (Some(entry), Some(flags)) = (
                row.first().and_then(|c| c.parse().ok()),
                row.get(1).and_then(|c| c.parse().ok()),
            ) else {
                continue;
            };
            let name = row
                .get(2)
                .map(|c| c.trim_matches('"').to_string())
                .unwrap_or_default();
            templates.insert(entry, (flags, name));
        }
        let entry_set = |a: &Assertions, query: &str| -> Result<BTreeSet<u32>> {
            Ok(table_cells(&a.sql(query)?)
                .iter()
                .filter_map(|row| row.first().and_then(|c| c.parse().ok()))
                .collect())
        };
        let spawned = entry_set(
            &a,
            "SELECT entry FROM game_world_entity WHERE owner_guid = 0",
        )?;
        let teach = entry_set(&a, "SELECT trainer_entry FROM game_trainer_spell")?;
        let sell = entry_set(&a, "SELECT creature_entry FROM game_npc_vendor")?;
        let give = entry_set(&a, "SELECT creature_entry FROM game_creature_quest")?;
        let coverage = |label: &str, service: &str, bit, providers: &BTreeSet<u32>| {
            let (count, line) =
                service_coverage(label, service, bit, &spawned, &templates, providers);
            println!("{line}");
            count
        };
        let trainers = coverage("Trainers", "spells", 0x10, &teach);
        let vendors = coverage("Vendors", "goods", 0x4, &sell);
        let questgivers = coverage("Quest givers", "quests", 0x2, &give);
        a.chk(
            "FLOOR_TRAINER_COVERAGE",
            "trainer coverage (spawned trainers that teach)",
            trainers,
        )?;
        a.chk(
            "FLOOR_VENDOR_COVERAGE",
            "vendor coverage (spawned vendors that sell)",
            vendors,
        )?;
        a.chk(
            "FLOOR_QUESTGIVER_COVERAGE",
            "questgiver coverage (spawned givers with quests)",
            questgivers,
        )?;

        if profile.includes_eastern_corridors() {
            a.chk_count(
                "FLOOR_SENTINEL_HILL_VENDOR",
                "Sentinel Hill vendor spawned (Quartermaster Lewis 491)",
                "SELECT guid FROM game_world_entity WHERE owner_guid=0 AND entry=491",
                RowMatch::Guid,
            )?;
        }
    }
    // All 6 Human classes have a creation loadout (race_class = (race<<8)|class). DISTINCT
    // present values — the WHERE caps it at 6, so distinct-count 6 means all six landed.
    let start_items: BTreeSet<i64> = a
        .values(
            "SELECT race_class FROM game_start_item WHERE race_class=257 OR race_class=258 OR race_class=260 OR race_class=261 OR race_class=264 OR race_class=265",
        )?
        .into_iter()
        .collect();
    a.chk(
        "FLOOR_START_ITEMS_CLASSES",
        "Human start-items (all 6 classes)",
        start_items.len() as i64,
    )?;
    a.chk_count(
        "FLOOR_SPELL_LIST_TEMPLATES",
        "creature templates with a spell list",
        "SELECT creature_entry FROM game_creature_spell_list",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_SPELL_TOTAL",
        "total game_spell rows (vmangos spell catalogue)",
        "SELECT spell_id FROM game_spell",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_SPELL_CHAIN",
        "spell chain rows (game_spell_chain) [V]",
        "SELECT spell_id FROM game_spell_chain",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_SPELL_LEARN",
        "spell auto-learn dependents (game_spell_learn) [V]",
        "SELECT id FROM game_spell_learn",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_SPELL_PROC_EVENT",
        "proc overlay rows (game_spell_proc_event) [V]",
        "SELECT spell_id FROM game_spell_proc_event",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_CREATURE_CHARM_SPELLS",
        "creature charm spells (game_creature_charm_spell) [V]",
        "SELECT id FROM game_creature_charm_spell",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_ONKILL_REPUTATION",
        "creatures with on-kill reputation [V]",
        "SELECT creature_entry FROM game_creature_onkill_reputation",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_REPUTATION_SPILLOVER",
        "reputation spillover templates [V]",
        "SELECT faction FROM game_reputation_spillover",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_PAGE_TEXTS",
        "page texts (game_page_text) [V]",
        "SELECT page_id FROM game_page_text",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_ITEM_WRAPPERS",
        "wrapping papers (game_item_wrapper) [V]",
        "SELECT entry FROM game_item_wrapper",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_PET_CREATE_SPELLS",
        "pet create spells (game_pet_create_spell) [V]",
        "SELECT creature_entry FROM game_pet_create_spell",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_PET_LEVEL_STATS",
        "pet level stats (game_pet_level_stats) [V]",
        "SELECT id FROM game_pet_level_stats",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_GEOMANCER_CAST_SPELL",
        "476 Geomancer cast spell present",
        "SELECT spell_id FROM game_spell WHERE spell_id=20793",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_ROGUE_WIZARD_CAST_SPELL",
        "474 Rogue Wizard cast spell present",
        "SELECT spell_id FROM game_spell WHERE spell_id=13322",
        RowMatch::Numeric,
    )?;
    if profile.includes_eastern_corridors() {
        a.chk_count(
            "FLOOR_IMP_FIREBOLT_SLOT",
            "416 Imp Firebolt list slot",
            "SELECT id FROM game_creature_spell_list_slot WHERE list_id=4160 AND spell_id=3110",
            RowMatch::Numeric,
        )?;
    }
    a.chk_count(
        "FLOOR_IMP_FIREBOLT_SPELL",
        "Imp Firebolt(3110) in game_spell",
        "SELECT spell_id FROM game_spell WHERE spell_id=3110",
        RowMatch::Numeric,
    )?;
    if profile.includes_eastern_corridors() {
        a.chk_count(
            "FLOOR_DEFIAS_FIREBALL_SLOT",
            "589 Defias Pillager Fireball list slot",
            "SELECT id FROM game_creature_spell_list_slot WHERE list_id=5890 AND spell_id=19816",
            RowMatch::Numeric,
        )?;
        a.chk_count(
            "FLOOR_SPELL_LIST_SLOTS",
            "spell list slots (game_creature_spell_list_slot)",
            "SELECT id FROM game_creature_spell_list_slot",
            RowMatch::Numeric,
        )?;
        a.chk_count(
            "FLOOR_GEOMANCER_FIREBALL_SLOT",
            "476 Geomancer Fireball list slot",
            "SELECT id FROM game_creature_spell_list_slot WHERE list_id=4760 AND spell_id=20793",
            RowMatch::Numeric,
        )?;
        a.chk_count(
            "FLOOR_KNUCKLEDUSTER_PUMMEL_SLOT",
            "449 Knuckleduster Pummel list slot",
            "SELECT id FROM game_creature_spell_list_slot WHERE list_id=4490 AND spell_id=12555",
            RowMatch::Numeric,
        )?;
    }
    verify_caster_spell_catalogue(&mut a)?;
    verify_eventai(&mut a)?;
    a.chk_count(
        "FLOOR_AREAS",
        "areas imported (game_area) [V]",
        "SELECT id FROM game_area",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_AREA_TRIGGERS",
        "area triggers imported (game_area_trigger) [V]",
        "SELECT id FROM game_area_trigger",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_GRAVEYARDS",
        "graveyards imported (game_graveyard) [V]",
        "SELECT id FROM game_graveyard",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_TAXI_NODES",
        "taxi nodes imported from vmangos",
        "SELECT id FROM game_taxi_node WHERE id < 5090000",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_TAXI_PATHS",
        "directed taxi paths imported from TaxiPath.dbc",
        "SELECT id FROM game_taxi_path WHERE id < 5090000",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_TAXI_PATH_NODES",
        "ordered taxi path points imported from TaxiPathNode.dbc",
        "SELECT id FROM game_taxi_path_node WHERE id < 5090000",
        RowMatch::Numeric,
    )?;

    a.chk_count(
        "FLOOR_AREATRIGGER_TELEPORTS",
        "areatrigger_teleport portals imported (game_areatrigger_teleport) [V]",
        "SELECT trigger_id FROM game_areatrigger_teleport",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_DEADMINES_PORTAL_ROUNDTRIP",
        "Deadmines portal round-trip: entrance(78)+exit(119) both present",
        "SELECT trigger_id FROM game_areatrigger_teleport WHERE trigger_id=78 OR trigger_id=119",
        RowMatch::Numeric,
    )?;
    if profile.includes_instances() {
        a.chk_count(
            "FLOOR_DEADMINES_CREATURE_SPAWNS",
            "Deadmines creature spawns (map 36) [V]",
            "SELECT guid FROM game_creature_spawn WHERE map_id = 36",
            RowMatch::AnyDigit,
        )?;
        a.chk(
            "FLOOR_DEADMINES_GAMEOBJECTS",
            "Deadmines gameobjects (doors/cannon/chests, map 36) [V]",
            a.gameobjects(Some(36))?,
        )?;
        let bosses: BTreeSet<i64> = a
            .values(
                "SELECT entry FROM game_creature_spawn WHERE map_id = 36 AND (entry=644 OR entry=643 OR entry=642 OR entry=1763 OR entry=646 OR entry=647 OR entry=639)",
            )?
            .into_iter()
            .collect();
        a.chk(
            "FLOOR_DEADMINES_BOSSES",
            "Deadmines bosses spawned (>=6 distinct placed entries) [V]",
            bosses.len() as i64,
        )?;
        let named_loot: BTreeSet<i64> = a
            .values(
                "SELECT item_entry FROM game_creature_loot WHERE item_entry=5191 OR item_entry=5196",
            )?
            .into_iter()
            .collect();
        a.chk(
            "FLOOR_DEADMINES_NAMED_LOOT",
            "Deadmines named drops (Cruel Barb ~5191 + Smite's Reaver ~5196) [V]",
            named_loot.len() as i64,
        )?;
    }
    a.chk_count(
        "FLOOR_PICKPOCKET_LOOT",
        "pickpocket loot rows (game_pickpocket_loot) [V]",
        "SELECT id FROM game_pickpocket_loot",
        RowMatch::Numeric,
    )?;
    verify_skinning_loot(&mut a, profile)?;
    a.chk_count(
        "FLOOR_GAMEOBJECT_CHEST_LOOT",
        "gameobject (chest) loot rows (game_gameobject_loot) [V]",
        "SELECT id FROM game_gameobject_loot",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_FISHING_LOOT",
        "fishing loot rows (game_fishing_loot) [V]",
        "SELECT id FROM game_fishing_loot",
        RowMatch::Numeric,
    )?;
    a.chk_count(
        "FLOOR_CREATURES_WITH_PICKPOCKET",
        "creatures with a pickpocket table (creature_template.pickpocket_loot_id>0) [V]",
        "SELECT entry FROM game_creature_template WHERE pickpocket_loot_id > 0",
        RowMatch::Numeric,
    )?;
    if a.failed > 0 {
        return Err(Error::Process(format!(
            "{} assertion(s) came in under their floor — see the FAIL lines above. A floor that \
             is wrong for YOUR dump is tuned in {}; a family that imported nothing is a real \
             regression and must not be tuned away.",
            a.failed,
            ProjectLayout::IMPORT_MANIFEST_SCRIPT
        )));
    }
    println!("   All required content checks passed for this profile.");
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::http::fake::FakeHttp;
    use crate::proc::fake::{Call, FakeStack};
    use std::cell::RefCell;
    use tempfile::TempDir;

    #[test]
    fn coverage_separates_missing_services_from_expected_exceptions() {
        let templates = BTreeMap::from([
            (1, (2, "Giver".into())),
            (2, (2, "Quiet".into())),
            (2879, (2, "Pet trainer".into())),
            (3, (4, "Vendor".into())),
        ]);
        let (count, line) = service_coverage(
            "Quest givers",
            "quests",
            2,
            &BTreeSet::from([1, 2, 3, 2879]),
            &templates,
            &BTreeSet::from([1]),
        );
        assert_eq!(count, 1);
        assert_eq!(line, "   Quest givers (3 marked) — 1 with quests, 1 without quests (including Quiet #2), 1 expected to offer none");
    }

    #[test]
    fn completion_confirms_both_the_import_and_the_content_checks() {
        let message = completion_message(Duration::from_secs(90));
        assert!(message.contains("import complete in 00:01:30"));
        assert!(message.contains("passed the content checks"));
        assert!(message.ends_with("The World is ready to use."));
    }

    #[test]
    fn source_findings_are_reported_per_shard_and_only_a_failed_stage_stops_the_import() {
        let runner = crate::proc::RealProcessRunner;
        let mut findings = BTreeSet::new();
        let command = CommandSpec::new("sh")
            .arg("-c")
            .arg("echo progress >&2; echo 'World Source findings: 3 in scripts' >&2");
        run_import_stage(&runner, &command, "world", &mut findings).unwrap();
        assert_eq!(
            findings,
            BTreeSet::from(["world: World Source findings: 3 in scripts".to_owned()])
        );
        let failed = CommandSpec::new("sh").arg("-c").arg("exit 7");
        let error = run_import_stage(&runner, &failed, "world", &mut findings).unwrap_err();
        assert!(matches!(error, Error::SubprocessFailed { code: 7, .. }));
    }

    /// A prompt with pre-recorded answers, which also records what it was asked.
    pub(crate) struct ScriptedPrompt {
        answers: RefCell<Vec<String>>,
        asked: RefCell<Vec<String>>,
    }

    impl ScriptedPrompt {
        pub(crate) fn new(answers: &[&str]) -> Self {
            Self {
                answers: RefCell::new(answers.iter().rev().map(|a| a.to_string()).collect()),
                asked: RefCell::new(Vec::new()),
            }
        }
        pub(crate) fn asked(&self) -> Vec<String> {
            self.asked.borrow().clone()
        }
    }

    impl Prompt for ScriptedPrompt {
        fn ask(&self, question: &str) -> Result<String> {
            self.asked.borrow_mut().push(question.to_string());
            // Trimmed, because the trait says answers are — a fake that skipped that would let
            // `consent` pass a test it fails against a real terminal's trailing newline.
            self.answers
                .borrow_mut()
                .pop()
                .map(|a| a.trim().to_string())
                .ok_or_else(|| Error::Usage("no terminal".to_string()))
        }
    }

    fn checkout(tmp: &TempDir) -> ProjectLayout {
        std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        let dir = tmp.path().join(ProjectLayout::IMPORTER_SCRIPTS_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            "pull-vmangos.py",
            "vmangos.lock",
            "import-manifest.sh",
            "import-class-spells.sh",
            "vmangos-source.sh",
        ] {
            std::fs::write(dir.join(name), "#!/usr/bin/env bash\n").unwrap();
        }
        let project = ProjectLayout::from_root(tmp.path()).unwrap();
        stage_test_snapshot(&project);
        project
    }

    /// A directory that passes for a 1.12.1 client's Data/.
    fn client_data(tmp: &TempDir) -> PathBuf {
        let data = tmp.path().join("wow/Data");
        std::fs::create_dir_all(&data).unwrap();
        for name in ["dbc.MPQ", "terrain.MPQ", "model.MPQ", "wmo.MPQ"] {
            std::fs::write(data.join(name), "").unwrap();
        }
        data
    }

    fn accepted(path: &Path) -> ImportOptions {
        ImportOptions {
            accept: true,
            world_profile: None,
            latest: false,
            no_vmap_approval: false,
            client_data: Some(path.to_string_lossy().to_string()),
            profile_shards: vec![],
        }
    }

    fn vmap_options(path: &Path) -> VmapOptions {
        VmapOptions {
            client_data: Some(path.to_string_lossy().to_string()),
            profile_shards: vec![],
        }
    }

    /// Every consumed floor at 1 — the manifest a healthy sourcing yields, in fake form.
    fn floors_of_one() -> String {
        CONSUMED_FLOORS
            .iter()
            .map(|key| format!("{key}=1"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// One `spacetime sql` answer that satisfies every floors-of-one assertion shape at once:
    /// counted rows, a 6-digit guid, values inside both quest-level bands, and one
    /// creature-template row whose npc_flags advertise all three audited services (0x10|0x4|0x2).
    const SQL_ROWS: &str = " 7 \n 12 \n 123456 \n 3 \n 7 | 22 | \"Bob\" \n";

    /// A machine on which the whole flow succeeds: the manifest sources, every query answers.
    fn healthy() -> FakeStack {
        FakeStack::new()
            .with_stdout(
                "pull-vmangos.py",
                &serde_json::json!({
                    "sqlite_path": DUMP_PATH, "commit": SOURCE_COMMIT,
                })
                .to_string(),
            )
            .with_stdout("import-manifest.sh", &floors_of_one())
            .with_stdout("spacetime sql", SQL_ROWS)
            .with_stdout("--print-scope-maps", "0\n1\n36\n249\n369\n")
            .with_stdout("SELECT map_id FROM", " 0 \n 1 \n 36 \n 249 \n")
            .with_stdout("SELECT spawn_guid FROM game_event_link", "")
    }

    fn rendered(stack: &FakeStack) -> Vec<String> {
        stack.rendered()
    }

    fn pos(calls: &[String], needle: &str) -> usize {
        calls
            .iter()
            .position(|c| c.contains(needle))
            .unwrap_or_else(|| panic!("{needle} was never run: {calls:?}"))
    }

    #[test]
    fn check_reads_world_shards_and_instance_pool_without_changing_content() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let stack = healthy();
        run_check(&project, &stack.runner(), &FakeHttp::new(), &[]).unwrap();
        let calls: Vec<String> = rendered(&stack)
            .into_iter()
            .filter(|command| command.contains("check_world_content"))
            .collect();
        let prefix = format!("spacetime call --server {}", project.stdb_uri());
        assert_eq!(
            calls,
            vec![
                format!("{prefix} lyracore check_world_content [0,369]"),
                format!("{prefix} lyracore-kalimdor check_world_content [1]"),
                format!("{prefix} lyracore-instances check_world_content [36]")
            ]
        );
        assert_eq!(stack.calls().len(), 4);
    }

    #[test]
    fn check_reports_every_missing_destination_with_module_diagnostics() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let stack = healthy().fail_on("check_world_content", "no completed world import for map");
        let error = run_check(&project, &stack.runner(), &FakeHttp::new(), &[])
            .unwrap_err()
            .to_string();
        for name in [
            "alliance-eastern",
            "alliance-kalimdor",
            "instances",
            "no completed world import",
            "lyracore import world",
        ] {
            assert!(error.contains(name), "{error}");
        }
        assert_eq!(
            rendered(&stack)
                .iter()
                .filter(|command| command.contains("check_world_content"))
                .count(),
            3
        );
    }

    #[test]
    fn legacy_single_check_includes_continents_and_instances() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        set_topology(&project, Topology::Single);
        let stack = healthy();
        run_check(&project, &stack.runner(), &FakeHttp::new(), &[]).unwrap();
        assert!(rendered(&stack)
            .iter()
            .any(|command| command.ends_with("check_world_content [0,1,36,369]")));
    }

    #[test]
    fn check_uses_persisted_operator_and_explicit_destinations() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        std::fs::create_dir_all(project.token_file().parent().unwrap()).unwrap();
        std::fs::write(project.token_file(), crate::proc::fake::FAKE_TOKEN).unwrap();
        let stack = healthy();
        let http = FakeHttp::new();
        run_check(
            &project,
            &stack.runner(),
            &http,
            &[
                "starting-eastern=custom-east".into(),
                "starting-kalimdor=custom-west".into(),
                "instances=custom-pool".into(),
            ],
        )
        .unwrap();
        assert!(stack.calls().is_empty());
        let requests = http.requests();
        assert_eq!(requests.len(), 3);
        for (request, shard, body) in [
            (requests[0].clone(), "custom-east", "[[0,369]]"),
            (requests[1].clone(), "custom-west", "[[1]]"),
            (requests[2].clone(), "custom-pool", "[[36]]"),
        ] {
            assert!(request.url.contains(shard));
            assert_eq!(request.body, body);
            assert_eq!(
                request.bearer.as_deref(),
                Some(crate::proc::fake::FAKE_TOKEN)
            );
        }
    }

    #[test]
    fn failed_import_never_completes_the_destination() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = healthy().fail_on("--talents --apply", "Talent catalogue parse failed");
        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap_err();
        let calls = rendered(&stack);
        assert!(calls
            .iter()
            .any(|command| command.contains("begin_world_import")));
        assert!(!calls
            .iter()
            .any(|command| command.contains("complete_world_import")));
    }

    #[test]
    fn import_completes_each_profile_only_after_its_checks() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = healthy();
        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap();
        let calls = rendered(&stack);
        for (shard, maps) in [
            ("lyracore", "[0,369]"),
            ("lyracore-kalimdor", "[1]"),
            ("lyracore-instances", "[36]"),
        ] {
            let begin = pos(&calls, &format!("{shard} begin_world_import"));
            let first = pos(&calls, &format!("--db {shard} --server"));
            let complete = pos(&calls, &format!("{shard} complete_world_import {maps}"));
            let check = pos(&calls, &format!("{shard} check_world_content {maps}"));
            assert!(begin < first && first < complete && complete < check);
            let last_query = calls
                .iter()
                .rposition(|command| command.contains(&format!("{shard} SELECT")))
                .unwrap();
            assert!(last_query < complete);
        }
        for call in stack.calls() {
            if let Call::Stream(command) = call {
                if command.render().contains("--db") {
                    assert_eq!(command.env_value("LYRACORE_DEFER_CONTENT_READY"), Some("1"));
                }
            }
        }
    }

    #[test]
    fn minted_operator_imports_use_a_private_temporary_cli_config() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        std::fs::create_dir_all(project.token_file().parent().unwrap()).unwrap();
        std::fs::write(project.token_file(), crate::proc::fake::FAKE_TOKEN).unwrap();
        let stack = healthy().with_stdout("sql --server", SQL_ROWS);
        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap();
        let mut paths = BTreeSet::new();
        for call in stack.calls() {
            let (Call::Stream(command) | Call::Wait(command)) = call else {
                continue;
            };
            assert!(!command.render().contains(crate::proc::fake::FAKE_TOKEN));
            if command.render().contains("--db") {
                paths.insert(
                    command
                        .env_value(SPACETIME_CONFIG_VAR)
                        .expect("importer needs the claimed identity")
                        .to_string(),
                );
            }
            if command.program() == "spacetime" {
                assert_eq!(command.args()[0], "--config-path");
                paths.insert(command.args()[1].clone());
            }
        }
        assert_eq!(paths.len(), 1);
        assert!(!Path::new(paths.iter().next().unwrap()).exists());
    }

    #[cfg(unix)]
    #[test]
    fn temporary_cli_config_contains_the_operator_token_and_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        std::fs::create_dir_all(project.token_file().parent().unwrap()).unwrap();
        std::fs::write(project.token_file(), crate::proc::fake::FAKE_TOKEN).unwrap();
        let credential =
            crate::token::resolve_existing(&healthy().runner(), &project.token_file()).unwrap();
        let config = temporary_owner_config(&credential).unwrap().unwrap();
        assert_eq!(
            std::fs::metadata(config.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::read_to_string(config.path()).unwrap(),
            format!(
                "spacetimedb_token = \"{}\"\n",
                crate::proc::fake::FAKE_TOKEN
            )
        );
    }

    // ---- consent ----

    #[test]
    fn tty_prompt_remedies_name_only_flags_the_calling_command_accepts() {
        let world = TtyPrompt::import_world().unavailable().to_string();
        assert!(world.contains("--accept"), "{world}");
        let vmaps = TtyPrompt::import_vmaps().unavailable().to_string();
        assert!(vmaps.contains("--client-data"), "{vmaps}");
        assert!(!vmaps.contains("--accept"), "{vmaps}");
        let packages = TtyPrompt::packages_add().unavailable().to_string();
        assert!(packages.contains("--yes"), "{packages}");
        assert!(!packages.contains("--accept"), "{packages}");
        assert!(!packages.contains("--client-data"), "{packages}");
    }

    #[test]
    fn without_yes_or_accept_nothing_runs() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);

        for answer in ["", "no", "n", "y", "sure", "YES please", "1"] {
            let stack = healthy();
            let prompt = ScriptedPrompt::new(&[answer]);
            let options = ImportOptions {
                accept: false,
                world_profile: None,
                latest: false,
                no_vmap_approval: false,
                client_data: Some(data.to_string_lossy().to_string()),
                profile_shards: vec![],
            };
            let error = run_world(
                &project,
                &stack.runner(),
                &FakeHttp::new(),
                &prompt,
                &options,
            )
            .unwrap_err();
            assert_eq!(error.exit_code(), crate::error::EXIT_USAGE, "{answer:?}");
            assert!(
                stack.calls().is_empty(),
                "answering {answer:?} ran something: {:?}",
                stack.calls()
            );
        }
    }

    #[test]
    fn a_typed_yes_is_consent_and_case_does_not_matter() {
        for answer in ["yes", "YES", "Yes", " yes "] {
            let tmp = TempDir::new().unwrap();
            let project = checkout(&tmp);
            let data = client_data(&tmp);
            let stack = healthy();
            let prompt = ScriptedPrompt::new(&[answer]);
            let options = ImportOptions {
                accept: false,
                world_profile: None,
                latest: false,
                no_vmap_approval: false,
                client_data: Some(data.to_string_lossy().to_string()),
                profile_shards: vec![],
            };
            run_world(
                &project,
                &stack.runner(),
                &FakeHttp::new(),
                &prompt,
                &options,
            )
            .unwrap();
            assert!(
                rendered(&stack).iter().any(|c| c.contains("--dump")),
                "{answer:?} should have run the ETL"
            );
        }
    }

    #[test]
    fn accept_answers_the_question_so_no_terminal_is_needed() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = healthy();
        // No answers at all: this prompt errors if it is asked anything.
        let prompt = ScriptedPrompt::new(&[]);

        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &prompt,
            &accepted(&data),
        )
        .unwrap();
        assert!(prompt.asked().is_empty(), "--accept must not prompt");
    }

    fn set_topology(project: &ProjectLayout, topology: Topology) {
        crate::state::RuntimeState {
            topology: topology.as_str().to_string(),
            ..Default::default()
        }
        .save(&project.state_file())
        .unwrap();
    }

    /// The destination/profile pair of every dump importer invocation, in order.
    fn dump_destinations(stack: &FakeStack) -> Vec<(String, String)> {
        stack
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::Stream(spec) | Call::Wait(spec) => {
                    let args = spec.args();
                    (args.iter().any(|a| a == "--dump") && args.iter().any(|a| a == "--dbc")).then(
                        || {
                            let profile = args
                                .windows(2)
                                .find(|pair| pair[0] == "--world-profile")
                                .map(|pair| pair[1].clone())
                                .expect("dump command has no profile");
                            (args[1].clone(), profile)
                        },
                    )
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn topology_assigns_each_content_destination_its_canonical_profile_once() {
        for (topology, want) in [
            (
                Topology::Single,
                vec![(ProjectLayout::DATABASE, "full-world")],
            ),
            (
                Topology::Sharded,
                vec![
                    (ProjectLayout::DATABASE, "alliance-eastern"),
                    (ProjectLayout::KALIMDOR_SHARD, "alliance-kalimdor"),
                    (ProjectLayout::INSTANCE_POOL, "instances"),
                ],
            ),
        ] {
            let want: Vec<(String, String)> = want
                .into_iter()
                .map(|(shard, profile)| (shard.to_string(), profile.to_string()))
                .collect();
            let tmp = TempDir::new().unwrap();
            let project = checkout(&tmp);
            let data = client_data(&tmp);
            set_topology(&project, topology);
            let stack = healthy();

            run_world(
                &project,
                &stack.runner(),
                &FakeHttp::new(),
                &ScriptedPrompt::new(&[]),
                &accepted(&data),
            )
            .unwrap();

            let world = dump_destinations(&stack);
            assert_eq!(world, want, "{topology:?}");
            assert!(rendered(&stack)
                .iter()
                .filter(|command| command.contains(" --dump "))
                .all(|command| !command.contains("--include-creatures")));
            assert_eq!(
                rendered(&stack)
                    .iter()
                    .any(|command| command.contains("import-class-spells.sh")),
                topology == Topology::Single
            );
        }
    }

    #[test]
    fn explicit_profile_shards_reach_every_world_import_destination() {
        let profiles = vec![
            "alliance-eastern=lyracore".to_string(),
            "alliance-kalimdor=lyracore-world-1".to_string(),
            "instances=lyracore-instances".to_string(),
        ];
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        set_topology(&project, Topology::Sharded);
        let stack = healthy();
        let options = ImportOptions {
            profile_shards: profiles,
            ..accepted(&data)
        };
        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &options,
        )
        .unwrap();
        let assigned: Vec<(String, String)> = dump_destinations(&stack);
        assert_eq!(
            assigned,
            vec![
                ("lyracore".to_string(), "alliance-eastern".to_string()),
                (
                    "lyracore-world-1".to_string(),
                    "alliance-kalimdor".to_string()
                ),
                ("lyracore-instances".to_string(), "instances".to_string()),
            ]
        );
    }

    #[test]
    fn partial_profile_shards_are_refused_before_the_import_starts() {
        let error = import_destinations(
            Topology::Sharded,
            &["alliance-kalimdor=lyracore-world-1".to_string()],
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("alliance-eastern"), "{error}");
        assert!(error.contains("instances"), "{error}");
    }

    #[test]
    fn starting_profiles_keep_the_complete_sharded_import_plan() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        set_topology(&project, Topology::Sharded);
        let stack = healthy();
        let options = ImportOptions {
            profile_shards: [
                "starting-eastern=lyracore",
                "starting-kalimdor=lyracore-world-1",
                "instances=lyracore-instances",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
            ..accepted(&data)
        };
        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &options,
        )
        .unwrap();
        assert_eq!(
            dump_destinations(&stack),
            vec![
                ("lyracore".to_string(), "starting-eastern".to_string()),
                (
                    "lyracore-world-1".to_string(),
                    "starting-kalimdor".to_string()
                ),
                ("lyracore-instances".to_string(), "instances".to_string()),
            ]
        );
    }

    #[test]
    fn alternate_profiles_cannot_assign_the_same_continent_twice() {
        let error = import_destinations(
            Topology::Sharded,
            &[
                "alliance-eastern=first".to_string(),
                "starting-eastern=second".to_string(),
                "starting-kalimdor=third".to_string(),
                "instances=fourth".to_string(),
            ],
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("more than once"), "{error}");
    }

    #[test]
    fn separate_import_profiles_cannot_overwrite_the_same_shard() {
        let error = import_destinations(
            Topology::Sharded,
            &[
                "starting-eastern=world".to_string(),
                "starting-kalimdor=world".to_string(),
                "instances=instances".to_string(),
            ],
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("distinct Shards"), "{error}");
    }

    #[test]
    fn sharded_verification_follows_each_destinations_profile() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        set_topology(&project, Topology::Sharded);
        let stack = healthy();

        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap();

        let calls = rendered(&stack);
        let eastern = ProjectLayout::DATABASE;
        let kalimdor = ProjectLayout::KALIMDOR_SHARD;
        let instances = ProjectLayout::INSTANCE_POOL;
        let queried = |database: &str, needle: &str| {
            calls.iter().any(|command| {
                command.starts_with("spacetime sql")
                    && command.contains(&format!(" {database} "))
                    && command.contains(needle)
            })
        };

        assert!(queried(eastern, "creature_entry=658"));
        assert!(!queried(eastern, "creature_entry=2079"));
        assert!(queried(kalimdor, "creature_entry=2079"));
        assert!(!queried(kalimdor, "entry=295"));
        assert!(queried(instances, "map_id = 36"));
        assert!(!queried(instances, "game_terrain_cell"));
        assert!(queried(eastern, "game_terrain_cell"));
        assert!(!queried(instances, "creature_entry=658"));
    }

    #[test]
    fn the_instance_pool_skips_open_world_geometry_but_keeps_global_modes() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let pool = world_etl_commands(
            &project,
            &data,
            &ImportDestination {
                shard: ProjectLayout::INSTANCE_POOL.to_string(),
                profile: WorldProfile::Instances,
            },
            &world_snapshot(&project).unwrap(),
        );
        let rendered: Vec<String> = pool
            .iter()
            .map(|(_, _, command)| command.render())
            .collect();
        assert!(rendered.iter().any(|command| {
            command.contains("--dump") && command.contains("--world-profile instances")
        }));
        assert!(!rendered.iter().any(|command| command.contains("--terrain")));
        assert!(!rendered.iter().any(|command| command.contains("--nav")));
        for mode in ["--vmap", "--talents"] {
            assert!(rendered.iter().any(|command| command.contains(mode)));
        }
        assert!(!rendered
            .iter()
            .any(|command| command.contains("import-class-spells.sh")));
    }

    #[test]
    fn required_wmo_geometry_runs_only_for_profiles_that_own_wmo_maps() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        for (profile, expected) in [
            (WorldProfile::AllianceEastern, true),
            (WorldProfile::StartingEastern, true),
            (WorldProfile::AllianceKalimdor, false),
            (WorldProfile::StartingKalimdor, false),
            (WorldProfile::AllianceSingle, true),
            (WorldProfile::Instances, true),
        ] {
            let commands = world_etl_commands(
                &project,
                &data,
                &ImportDestination {
                    shard: "world".into(),
                    profile,
                },
                &world_snapshot(&project).unwrap(),
            );
            assert_eq!(
                commands
                    .iter()
                    .any(|(_, _, command)| command.args().iter().any(|arg| arg == "--vmap")),
                expected,
                "{}",
                profile.name()
            );
        }
    }

    #[test]
    fn failed_required_wmo_geometry_leaves_content_unavailable() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = healthy().fail_on("--vmap", "missing Tram WMO");
        let error = run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("missing Tram WMO"), "{error}");
        let calls = rendered(&stack);
        assert!(calls
            .iter()
            .any(|command| command.contains("begin_world_import")));
        assert!(!calls
            .iter()
            .any(|command| command.contains("complete_world_import")));
    }

    #[test]
    fn source_commands_use_the_downloaded_commit_and_refuse_broken_metadata() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let destination = ImportDestination {
            shard: "world".into(),
            profile: WorldProfile::AllianceSingle,
        };
        let actual = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";
        std::fs::write(
            project.root.join(SOURCE_REPORT),
            serde_json::json!({
                "sqlite_path": DUMP_PATH, "commit": actual,
            })
            .to_string(),
        )
        .unwrap();
        let commands = world_etl_commands(
            &project,
            &data,
            &destination,
            &world_snapshot(&project).unwrap(),
        );
        let source_commands: Vec<_> = commands
            .iter()
            .filter(|(_, _, command)| {
                command
                    .args()
                    .iter()
                    .any(|arg| arg == "--source-sha" || arg == "--taxi-mounts")
            })
            .collect();
        assert_eq!(source_commands.len(), 2);
        for (_, _, command) in source_commands {
            assert!(command
                .args()
                .windows(2)
                .any(|pair| pair == ["--source-sha", actual]));
        }
        for report in [
            "{}",
            "invalid",
            "{\"sqlite_path\":\"missing\",\"commit\":\"short\"}",
        ] {
            std::fs::write(project.root.join(SOURCE_REPORT), report).unwrap();
            assert!(world_snapshot(&project).is_err());
        }
    }

    #[test]
    fn the_notice_names_the_source_its_licence_who_supplies_the_client_and_which_edits_stay() {
        for needle in [
            "vmangos/core",
            "brotalnia/database",
            "no license file",
            "GPL-2.0",
            "Blizzard",
            "copyrighted",
            "1.12.1",
            "never distribute",
            "spawns, patrols, gameobjects",
            "imported creatures, items and spells",
            "Items, creatures and spells created\n in the editor stay.",
        ] {
            assert!(CONSENT.contains(needle), "the notice must say {needle:?}");
        }
    }

    #[test]
    fn a_refusal_reports_that_nothing_happened() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = healthy();
        let prompt = ScriptedPrompt::new(&["no"]);
        let options = ImportOptions {
            accept: false,
            world_profile: None,
            latest: false,
            no_vmap_approval: false,
            client_data: Some(data.to_string_lossy().to_string()),
            profile_shards: vec![],
        };
        let error = run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &prompt,
            &options,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("Nothing was fetched"), "{error}");
    }

    #[test]
    fn a_missing_terminal_is_a_refusal_not_a_default_yes() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = healthy();
        let prompt = ScriptedPrompt::new(&[]); // asking errors, like a headless run
        let options = ImportOptions {
            accept: false,
            world_profile: None,
            latest: false,
            no_vmap_approval: false,
            client_data: Some(data.to_string_lossy().to_string()),
            profile_shards: vec![],
        };
        assert!(run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &prompt,
            &options
        )
        .is_err());
        assert!(stack.calls().is_empty());
    }

    // ---- stage order and argv shapes ----

    #[test]
    fn incomplete_full_world_scope_stops_before_changing_content() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        set_topology(&project, Topology::Single);
        let stack = healthy().with_stdout("--print-scope-maps", "0\n1\n");
        let err = run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&client_data(&tmp)),
        )
        .unwrap_err();
        assert!(err.to_string().contains("full-world scope"));
        assert!(!rendered(&stack)
            .iter()
            .any(|c| c.contains("begin_world_import")));
    }

    #[test]
    fn quick_import_keeps_the_alliance_scope_for_later_checks() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        set_topology(&project, Topology::Single);
        let stack = healthy();
        let mut options = accepted(&client_data(&tmp));
        options.world_profile = Some("alliance-single".into());
        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &options,
        )
        .unwrap();
        assert_eq!(
            dump_destinations(&stack),
            [("lyracore".into(), "alliance-single".into())]
        );
        assert!(rendered(&stack)
            .iter()
            .any(|c| c.contains("pull-vmangos.py") && c.ends_with(" --locked")));
        let checks = healthy();
        run_check(&project, &checks.runner(), &FakeHttp::new(), &[]).unwrap();
        assert!(rendered(&checks)
            .iter()
            .any(|c| c.ends_with("check_world_content [0,1,36,369]")));
    }

    #[test]
    fn only_latest_leaves_the_locked_snapshot() {
        for latest in [false, true] {
            let tmp = TempDir::new().unwrap();
            let project = checkout(&tmp);
            set_topology(&project, Topology::Single);
            let stack = healthy();
            let mut options = accepted(&client_data(&tmp));
            options.latest = latest;
            run_world(
                &project,
                &stack.runner(),
                &FakeHttp::new(),
                &ScriptedPrompt::new(&[]),
                &options,
            )
            .unwrap();
            let calls = rendered(&stack);
            let fetch = &calls[pos(&calls, "pull-vmangos.py")];
            assert_eq!(fetch.contains("--locked"), !latest, "{fetch}");
        }
    }

    #[test]
    fn the_importer_modes_run_in_the_bash_flows_order_with_its_exact_flags() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        // One destination, so the expected list below stays exact.
        set_topology(&project, Topology::Single);
        let stack = healthy();

        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap();

        let importer = project.importer_bin().to_string_lossy().to_string();
        let data = std::fs::canonicalize(&data).unwrap();
        let data = data.to_string_lossy();
        let db = ProjectLayout::DATABASE;
        let server = project.stdb_uri();
        let expected = vec![
            format!("{importer} --db {db} --server {server} --dump {DUMP_PATH} --world-profile full-world --print-scope-maps"),
            format!(
                "{importer} --db {db} --server {server} --dump {DUMP_PATH} --source-sha {SOURCE_COMMIT} --dbc {data} --world-profile full-world --apply"
            ),
            format!("{importer} --db {db} --server {server} --terrain {data} --world-profile full-world --apply"),
            format!("{importer} --db {db} --server {server} --nav {data} --world-profile full-world --apply"),
            format!("{importer} --db {db} --server {server} --vmap {data} --world-profile full-world --apply"),
            format!("{importer} --db {db} --server {server} --go-models {data} --dump {DUMP_PATH} --apply"),
            format!("{importer} --db {db} --server {server} --dbc {data} --talents --apply"),
        ];
        let got: Vec<String> = rendered(&stack)
            .into_iter()
            .filter(|c| c.starts_with(&importer))
            .collect();
        assert_eq!(got, expected);
        let checks = healthy();
        run_check(&project, &checks.runner(), &FakeHttp::new(), &[]).unwrap();
        assert!(rendered(&checks)
            .iter()
            .any(|c| c.ends_with("check_world_content [0,1,36,249,369]")));
    }

    fn project_folder(tmp: &TempDir) -> (ProjectLayout, crate::release::Release) {
        let release = crate::release::tests::release(
            &tmp.path().join("release"),
            &crate::release::tests::manifest(),
        );
        std::fs::write(release.importer_bin(), "").unwrap();
        std::fs::write(release.tools_dir().join("spacetime"), "").unwrap();
        std::fs::create_dir_all(release.importer_scripts_dir()).unwrap();
        for name in [
            "pull-vmangos.py",
            "vmangos.lock",
            "import-manifest.sh",
            "import-class-spells.sh",
            "vmangos-source.sh",
        ] {
            std::fs::write(release.importer_scripts_dir().join(name), "").unwrap();
        }
        let folder =
            crate::cmd::init::run_with_port(&tmp.path().join("realm"), Some(&release), 13001)
                .unwrap();
        let project = ProjectLayout::from_project_folder(&folder, release.clone()).unwrap();
        stage_test_snapshot(&project);
        std::fs::write(project.token_file(), "retained-operator-token").unwrap();
        (project, release)
    }

    fn sql_replies(rows: &[&str]) -> Vec<String> {
        rows.iter()
            .map(|rows| format!(r#"[{{"rows":{rows}}}]"#))
            .collect()
    }

    const PENDING: &str = "[[false,true]]";
    const NO_PLAYERS: &str = "[[0]]";
    const ACTIVE: &str = "[[47],[18446744073709551614],[23],[12]]";

    #[test]
    fn release_import_respects_opt_out_and_existing_realms() {
        for (opt_out, rows) in [
            (true, vec![PENDING, ACTIVE]),
            (false, vec!["[[false,false]]"]), // Approved and later disabled.
            (false, vec!["[]"]),              // No config row on a legacy Realm.
            (false, vec![PENDING, "[[23]]", ACTIVE]), // Previous import left off.
            (false, vec![PENDING, "[]", "[[1]]", ACTIVE]),
            (false, vec![PENDING, "[]", NO_PLAYERS, ACTIVE, "[[1]]"]),
        ] {
            let tmp = TempDir::new().unwrap();
            let (project, _) = project_folder(&tmp);
            let http = FakeHttp::answering("/sql", &sql_replies(&rows));
            let stack = healthy().with_stdout("sql --server", SQL_ROWS);
            let mut options = accepted(&client_data(&tmp));
            options.no_vmap_approval = opt_out;
            run_world(
                &project,
                &stack.runner(),
                &http,
                &ScriptedPrompt::new(&[]),
                &options,
            )
            .unwrap();
            assert!(rendered(&stack).iter().any(|c| c.contains("--vmap ")));
            let requests = http.requests();
            assert!(requests
                .iter()
                .any(|r| r.url.ends_with("/check_world_content")));
            assert!(!requests
                .iter()
                .any(|r| r.url.contains("/call/") && r.url.contains("vmap")));
        }
    }

    #[test]
    fn enabled_collision_stops_a_reimport_before_clearing_readiness() {
        let tmp = TempDir::new().unwrap();
        let (project, _) = project_folder(&tmp);
        let http = FakeHttp::answering("/sql", &sql_replies(&["[[true,false]]"]));
        let error = run_world(
            &project,
            &healthy().runner(),
            &http,
            &ScriptedPrompt::new(&[]),
            &accepted(&client_data(&tmp)),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("set_vmap_enabled false"), "{error}");
        assert!(error.contains("127.0.0.1:13001"));
        assert!(!http.requests().iter().any(|r| r.url.contains("/call/")));
    }

    #[test]
    fn collision_approval_requires_geometry_and_successful_verification() {
        for failure in ["--vmap", "check_world_content", "no active generations"] {
            let tmp = TempDir::new().unwrap();
            let (project, _) = project_folder(&tmp);
            let mut stack = healthy().with_stdout("sql --server", SQL_ROWS);
            if failure == "--vmap" {
                stack = stack.fail_on("--vmap", "bad geometry");
            }
            let active = if failure == "no active generations" {
                "[]"
            } else {
                ACTIVE
            };
            let http = FakeHttp::refusing(failure, "content check failed").answer(
                "/sql",
                &sql_replies(&[PENDING, "[]", NO_PLAYERS, active, NO_PLAYERS]),
            );
            run_world(
                &project,
                &stack.runner(),
                &http,
                &ScriptedPrompt::new(&[]),
                &accepted(&client_data(&tmp)),
            )
            .unwrap_err();
            assert!(!http
                .requests()
                .iter()
                .any(|r| r.url.ends_with("/approve_initial_vmap_import")));
        }
    }

    #[test]
    fn a_project_folder_imports_with_the_releases_prebuilt_tools() {
        let tmp = TempDir::new().unwrap();
        let (project, release) = project_folder(&tmp);
        let data = client_data(&tmp);
        // The retained token goes in through `--config-path`, ahead of `sql`.
        let stack = healthy().with_stdout("sql --server", SQL_ROWS);

        let http = FakeHttp::answering(
            "/sql",
            &sql_replies(&[PENDING, "[]", NO_PLAYERS, ACTIVE, NO_PLAYERS]),
        );
        run_world(
            &project,
            &stack.runner(),
            &http,
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap();

        let requests = http.requests();
        let approval = requests.last().unwrap();
        assert_eq!(
            approval.url,
            "http://127.0.0.1:13001/v1/database/lyracore/call/approve_initial_vmap_import"
        );
        assert_eq!(approval.bearer.as_deref(), Some("retained-operator-token"));
        assert_eq!(approval.body, "[[12,23,47,18446744073709551614]]");
        assert!(requests
            .iter()
            .any(|r| r.body == "SELECT id FROM game_vmap_generation WHERE state = 2"));
        let reducers: Vec<_> = requests
            .iter()
            .filter(|r| r.url.contains("/call/"))
            .collect();
        assert!(reducers[reducers.len() - 2]
            .url
            .ends_with("/check_world_content"));
        assert_eq!(
            reducers
                .iter()
                .filter(|r| r.url.ends_with("/approve_initial_vmap_import"))
                .count(),
            1
        );
        let calls = rendered(&stack);
        assert!(calls.contains(&format!(
            "python3 {} --output {} --locked",
            release
                .importer_scripts_dir()
                .join("pull-vmangos.py")
                .display(),
            project.root.join(".import/vmangos").display()
        )));
        assert!(
            calls.iter().all(|call| !call.starts_with("cargo")),
            "{calls:?}"
        );
        assert!(
            calls.iter().all(|call| !call.contains("login show")),
            "{calls:?}"
        );
        let importer = release.importer_bin().to_string_lossy().to_string();
        let trainer = stack
            .calls()
            .into_iter()
            .find_map(|call| match call {
                Call::Stream(spec) if spec.render().contains("import-class-spells.sh") => {
                    Some(spec)
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            Path::new(&trainer.args()[0]),
            release
                .importer_scripts_dir()
                .join("import-class-spells.sh")
        );
        assert_eq!(Path::new(&trainer.args()[1]), data);
        assert_eq!(
            trainer.env_value("LYRACORE_IMPORTER"),
            Some(importer.as_str())
        );
        assert_eq!(
            trainer.env_value("SPACETIME_SERVER"),
            Some("http://127.0.0.1:13001")
        );
        assert_eq!(trainer.env_value("DB"), Some("lyracore"));
        assert_eq!(trainer.env_value("DUMP"), Some(DUMP_PATH));
        assert_eq!(trainer.env_value("SOURCE_SHA"), Some(SOURCE_COMMIT));
        assert_eq!(trainer.env_value("LYRACORE_DEFER_CONTENT_READY"), Some("1"));
        assert!(trainer.env_value(SPACETIME_CONFIG_VAR).is_some());
        assert!(calls.iter().any(|call| call.starts_with(&format!(
            "{importer} --db lyracore --server http://127.0.0.1:13001"
        ))));
        assert!(calls.iter().any(|call| call.contains(
            &release
                .importer_scripts_dir()
                .join("import-manifest.sh")
                .to_string_lossy()
                .to_string()
        )));
    }

    #[test]
    fn an_import_without_python_says_so_before_fetching_anything() {
        let tmp = TempDir::new().unwrap();
        let (project, _) = project_folder(&tmp);
        let stack = healthy().fail_on("python3 --version", "not found");
        let error = run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&client_data(&tmp)),
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("fetches the World Source with python3"),
            "{message}"
        );
        assert!(rendered(&stack)
            .iter()
            .all(|call| !call.contains("pull-vmangos")));
    }

    #[test]
    fn stage_times_include_hours_minutes_and_seconds() {
        assert_eq!(elapsed(Duration::from_secs(3914)), "01:05:14");
    }

    #[test]
    fn the_flow_orders_floors_pull_build_etl_repair_assertions() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        set_topology(&project, Topology::Single);
        let data = client_data(&tmp);
        let stack = healthy();

        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap();

        let calls = rendered(&stack);
        let order = [
            "import-manifest.sh",
            "pull-vmangos.py",
            "cargo build",
            "--print-scope-maps",
            "--source-sha",
            "--terrain",
            "--nav",
            "--vmap",
            "--talents",
            "import-class-spells.sh",
            "debug_repair_after_publish",
            "spacetime sql",
        ];
        assert!(calls.iter().all(|call| !call.contains("arm_all_pools")));
        for pair in order.windows(2) {
            assert!(
                pos(&calls, pair[0]) < pos(&calls, pair[1]),
                "{} must run before {}: {calls:?}",
                pair[0],
                pair[1]
            );
        }
        // The long children stream; the bookkeeping ones are captured.
        for call in stack.calls() {
            match call {
                Call::Wait(spec) if spec.render() == "python3 --version" => {}
                Call::Stream(spec) | Call::Wait(spec) if !spec.render().contains("login show") => {
                    assert_eq!(
                        spec.cwd_value(),
                        Some(project.root.as_path()),
                        "{}",
                        spec.render()
                    );
                }
                Call::Wait(spec) if spec.render().contains("login show") => {}
                other => panic!("unexpected call kind: {other:?}"),
            }
        }
    }

    #[test]
    fn the_databases_import_one_at_a_time_each_completed_before_the_next() {
        // Per database and INTERLEAVED: modes, re-arm, floors — then the next database. Not
        // all-modes-then-all-floors: a failure part way must leave one COMPLETE database rather
        // than two half ones, the order the bash flow was run in per database.
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        set_topology(&project, Topology::Sharded);
        let stack = healthy();

        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap();

        let calls = rendered(&stack);
        // The default shard's floors assert BEFORE the instance pool's first mode runs. The
        // trailing space matters: "lyracore " must not match "lyracore-instances".
        let sql_prefix = format!(
            "spacetime sql --server {} {} ",
            project.stdb_uri(),
            ProjectLayout::DATABASE
        );
        let world_floors = calls
            .iter()
            .position(|c| c.starts_with(&sql_prefix))
            .expect("the default shard's floors never ran");
        let pool_first_mode = calls
            .iter()
            .position(|c| c.contains("--dump") && c.contains(ProjectLayout::INSTANCE_POOL))
            .expect("the instance pool's ETL never ran");
        assert!(world_floors < pool_first_mode, "{calls:?}");
    }

    #[test]
    fn import_world_never_runs_the_retired_bash_orchestrator() {
        // The headline of #104: the ORCHESTRATION is native now. import-world.sh stays in the
        // checkout as the by-hand advanced path, and this flow must not touch it.
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = healthy();

        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap();

        assert!(
            !rendered(&stack)
                .iter()
                .any(|c| c.contains("import-world.sh")),
            "{:?}",
            rendered(&stack)
        );
    }

    #[test]
    fn the_fetch_uses_python_and_the_manifest_is_sourced_per_profile() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = healthy();

        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap();

        let specs: Vec<CommandSpec> = stack
            .calls()
            .into_iter()
            .map(|c| match c {
                Call::Stream(spec) | Call::Wait(spec) => spec,
                other => panic!("unexpected call kind: {other:?}"),
            })
            .collect();
        let spec = specs
            .iter()
            .find(|s| s.render().contains("pull-vmangos.py"))
            .expect("pull-vmangos.py never ran");
        assert_eq!(spec.program(), "python3");
        assert!(
            spec.args()[0].ends_with(ProjectLayout::PULL_VMANGOS_SCRIPT),
            "{}",
            spec.render()
        );
        // The manifest is SOURCED (bash -c), never executed as a script of its own.
        let floors = specs
            .iter()
            .find(|s| s.render().contains("import-manifest.sh"))
            .expect("the floors were never read");
        assert_eq!(floors.program(), "bash");
        assert_eq!(floors.args()[0], "-c");
        assert_eq!(floors.env_value("MAP"), Some("0"));
        assert_eq!(floors.env_value("SLICE"), Some("1"));
        assert_eq!(floors.env_value("WORLD_PROFILE"), Some("alliance-eastern"));
        let profiles: Vec<_> = specs
            .iter()
            .filter(|s| s.render().contains("import-manifest.sh"))
            .map(|s| s.env_value("WORLD_PROFILE").unwrap())
            .collect();
        assert_eq!(
            profiles,
            ["alliance-eastern", "alliance-kalimdor", "instances"]
        );
    }

    #[test]
    fn the_client_path_and_the_database_reach_every_mode_that_needs_them() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        // One database: the per-call assertions below name the fixture database explicitly; the
        // per-database delivery is `a_sharded_fixture_imports_the_instance_pool_too...`'s job.
        set_topology(&project, Topology::Single);
        let stack = healthy();

        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap();

        let canonical = std::fs::canonicalize(&data).unwrap();
        let canonical = canonical.to_string_lossy().to_string();
        let importer = project.importer_bin().to_string_lossy().to_string();

        for call in stack.calls() {
            let (Call::Stream(spec) | Call::Wait(spec)) = call else {
                panic!("unexpected call kind")
            };
            let render = spec.render();
            // Every importer mode names the target database explicitly — an unset --db silently
            // writes to the importer's own default.
            if render.starts_with(&importer) {
                assert_eq!(&spec.args()[..2], &["--db", ProjectLayout::DATABASE]);
                assert!(
                    render.contains(&canonical) || render.contains("--print-scope-maps"),
                    "{render}"
                );
            }
            // Every spacetime query/call is pinned to the loopback node (#440) and the fixture
            // database.
            if render.starts_with("spacetime") && !render.contains("login show") {
                assert!(
                    render.contains(&format!("--server {}", project.stdb_uri())),
                    "{render}"
                );
                assert!(render.contains(ProjectLayout::DATABASE), "{render}");
            }
        }
    }

    #[test]
    fn every_destination_child_names_its_shard_and_loopback_endpoint() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        set_topology(&project, Topology::Sharded);
        let stack = healthy();

        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap();

        let importer = project.importer_bin().to_string_lossy().to_string();
        let server = project.stdb_uri();
        let shards = [
            ProjectLayout::DATABASE,
            ProjectLayout::KALIMDOR_SHARD,
            ProjectLayout::INSTANCE_POOL,
        ];
        for call in stack.calls() {
            let (Call::Stream(spec) | Call::Wait(spec)) = call else {
                panic!("unexpected call kind")
            };
            let render = spec.render();
            if render.starts_with(&importer) {
                assert!(shards.contains(&spec.args()[1].as_str()), "{render}");
                assert_eq!(&spec.args()[2..4], &["--server", server.as_str()]);
            }
            if render.starts_with("spacetime") && !render.contains("login show") {
                assert!(render.contains(&format!("--server {server}")), "{render}");
                assert!(
                    shards.contains(&spec.args().get(3).map(String::as_str).unwrap_or_default()),
                    "{render}"
                );
            }
        }
        let commands = rendered(&stack);
        for shard in shards {
            let reducer = "debug_repair_after_publish";
            assert_eq!(
                commands
                    .iter()
                    .filter(|command| {
                        command.as_str()
                            == format!("spacetime call --server {server} {shard} {reducer}")
                    })
                    .count(),
                1,
                "{reducer} must run once on {shard}"
            );
            let shard_imports: Vec<&String> = commands
                .iter()
                .filter(|command| {
                    command.starts_with(&importer)
                        && command.contains(&format!("--db {shard} --server"))
                })
                .collect();
            assert!(
                shard_imports
                    .iter()
                    .any(|command| command.contains("--talents")),
                "{shard}"
            );
            assert!(
                shard_imports
                    .iter()
                    .any(|command| command.contains("--dump") && command.contains("--dbc")),
                "{shard}"
            );
        }
    }

    #[test]
    fn the_pull_is_not_told_to_skip_its_own_checksum_verification() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = healthy();

        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap();

        let calls = rendered(&stack);
        assert!(
            !calls[pos(&calls, "pull-vmangos.py")].contains("--skip-verify"),
            "the fetch must verify the snapshot digest"
        );
    }

    #[test]
    fn a_pull_that_stages_no_dump_fails_before_the_etl_names_the_path() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        std::fs::remove_file(project.root.join(DUMP_PATH)).unwrap();
        let data = client_data(&tmp);
        let stack = healthy();

        let error = run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains(DUMP_PATH), "{error}");
        assert!(
            !rendered(&stack).iter().any(|c| c.contains("--dump")),
            "the ETL must not start without its staged input: {:?}",
            rendered(&stack)
        );
    }

    // ---- the client path ----

    #[test]
    fn an_import_keeps_its_fetch_report_across_the_client_prompt() {
        struct ConcurrentFetch<'a>(&'a ProjectLayout, PathBuf);
        impl Prompt for ConcurrentFetch<'_> {
            fn ask(&self, _: &str) -> Result<String> {
                stage_test_snapshot(self.0);
                Ok(self.1.to_string_lossy().into_owned())
            }
        }
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        set_topology(&project, Topology::Single);
        let fetched = ".import/vmangos/fetched.sqlite";
        let commit = "a".repeat(40);
        std::fs::write(project.root.join(fetched), b"fetched").unwrap();
        let stack = healthy().with_stdout(
            "pull-vmangos.py",
            &serde_json::json!({
                "sqlite_path": fetched, "commit": commit,
            })
            .to_string(),
        );
        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ConcurrentFetch(&project, client_data(&tmp)),
            &ImportOptions {
                accept: true,
                ..Default::default()
            },
        )
        .unwrap();
        let calls = rendered(&stack);
        for mode in ["--print-scope-maps", "--source-sha", "--go-models"] {
            assert!(calls[pos(&calls, mode)].contains(fetched), "{mode}");
        }
        assert!(calls[pos(&calls, "--source-sha")].contains(&commit));
    }

    #[test]
    fn full_world_requires_the_spawn_floor_on_each_continent() {
        for map in [0, 1] {
            let tmp = TempDir::new().unwrap();
            let project = checkout(&tmp);
            set_topology(&project, Topology::Single);
            let query = format!("SELECT guid FROM game_creature_spawn WHERE map_id = {map}");
            let stack = healthy().with_stdout(&query, "");
            let error = run_world(
                &project,
                &stack.runner(),
                &FakeHttp::new(),
                &ScriptedPrompt::new(&[]),
                &accepted(&client_data(&tmp)),
            )
            .unwrap_err();
            assert!(error.to_string().contains("under their floor"), "{error}");
            assert!(!rendered(&stack)
                .iter()
                .any(|call| call.contains("complete_world_import")));
        }
    }

    #[test]
    fn without_the_flag_the_path_is_asked_for_after_consent_and_after_the_pull() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = healthy();
        let prompt = ScriptedPrompt::new(&["yes", &data.to_string_lossy()]);

        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &prompt,
            &ImportOptions::default(),
        )
        .unwrap();

        let asked = prompt.asked();
        assert_eq!(asked.len(), 2, "{asked:?}");
        assert!(asked[0].contains("Proceed"), "{asked:?}");
        assert!(asked[1].contains("Path"), "{asked:?}");
    }

    #[test]
    fn a_bad_client_path_is_refused_before_the_licence_notice_is_even_answered() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let stack = healthy();
        let options = ImportOptions {
            accept: true,
            world_profile: None,
            latest: false,
            no_vmap_approval: false,
            client_data: Some(tmp.path().join("nope").to_string_lossy().to_string()),
            profile_shards: vec![],
        };
        let error = run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &options,
        )
        .unwrap_err();
        assert_eq!(error.exit_code(), crate::error::EXIT_USAGE);
        assert!(stack.calls().is_empty());
    }

    #[test]
    fn the_install_directory_one_level_up_is_named_as_the_fix() {
        let tmp = TempDir::new().unwrap();
        let data = client_data(&tmp);
        let install = data.parent().unwrap();

        let error = validate_client_data(install).unwrap_err().to_string();
        assert!(error.contains("INSTALL directory"), "{error}");
        assert!(
            error.contains(&data.to_string_lossy().to_string()),
            "{error}"
        );
    }

    #[test]
    fn a_directory_without_the_archives_says_which_ones_and_what_they_are_for() {
        let tmp = TempDir::new().unwrap();
        let empty = tmp.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let error = validate_client_data(&empty).unwrap_err().to_string();
        assert!(error.contains("dbc.MPQ"), "{error}");
        assert!(error.contains("terrain.MPQ"), "{error}");
        assert!(error.contains("5875"), "{error}");
    }

    #[test]
    fn a_later_expansions_client_is_rejected_by_name() {
        let tmp = TempDir::new().unwrap();
        let data = client_data(&tmp);
        std::fs::write(data.join("common.MPQ"), "").unwrap();
        let error = validate_client_data(&data).unwrap_err().to_string();
        assert!(error.contains("common.MPQ"), "{error}");
        assert!(error.contains("Burning Crusade"), "{error}");
    }

    #[test]
    fn a_file_is_not_a_data_directory() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("dbc.MPQ");
        std::fs::write(&file, "").unwrap();
        assert!(validate_client_data(&file).is_err());
    }

    #[test]
    fn missing_nav_archives_are_a_note_not_a_refusal() {
        let tmp = TempDir::new().unwrap();
        let data = tmp.path().join("Data");
        std::fs::create_dir_all(&data).unwrap();
        for name in ["dbc.MPQ", "terrain.MPQ"] {
            std::fs::write(data.join(name), "").unwrap();
        }
        validate_client_data(&data).unwrap();
    }

    #[test]
    fn an_empty_answer_to_the_path_prompt_is_a_usage_error_naming_the_flag() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let stack = healthy();
        let prompt = ScriptedPrompt::new(&["yes", ""]);
        let error = run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &prompt,
            &ImportOptions::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("--client-data"), "{error}");
    }

    // ---- the config fallback chain ----

    #[test]
    fn a_valid_client_data_flag_saves_the_canonical_path_when_unset() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let flagged = data.parent().unwrap().join("./Data");
        let stack = healthy();

        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&flagged),
        )
        .unwrap();

        let canonical = data.canonicalize().unwrap();
        let config = crate::config::Config::load(&project.config_file()).unwrap();
        assert_eq!(config.client_data.as_deref(), canonical.to_str());
    }

    #[test]
    fn a_client_data_flag_wins_over_a_configured_path_and_leaves_it_untouched() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let flagged = client_data(&tmp);
        let configured = tmp.path().join("configured-elsewhere");
        crate::config::Config {
            client_data: Some(configured.to_string_lossy().to_string()),
        }
        .save(&project.config_file())
        .unwrap();

        let stack = healthy();
        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&flagged),
        )
        .unwrap();

        let config = crate::config::Config::load(&project.config_file()).unwrap();
        assert_eq!(
            config.client_data.as_deref(),
            Some(configured.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn a_configured_path_is_used_without_prompting_when_no_flag_is_given() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        crate::config::Config {
            client_data: Some(data.to_string_lossy().to_string()),
        }
        .save(&project.config_file())
        .unwrap();

        let stack = healthy();
        let prompt = ScriptedPrompt::new(&["yes"]); // asking for a path would error: no 2nd answer
        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &prompt,
            &ImportOptions::default(),
        )
        .unwrap();

        assert_eq!(
            prompt.asked().len(),
            1,
            "a valid configured path must not be prompted for: {:?}",
            prompt.asked()
        );
    }

    #[test]
    fn a_prompted_path_is_persisted_so_the_next_run_does_not_ask() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = healthy();
        let prompt = ScriptedPrompt::new(&["yes", &data.to_string_lossy()]);

        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &prompt,
            &ImportOptions::default(),
        )
        .unwrap();

        let canonical = std::fs::canonicalize(&data).unwrap();
        let config = crate::config::Config::load(&project.config_file()).unwrap();
        assert_eq!(
            config.client_data.as_deref(),
            Some(canonical.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn an_invalid_configured_path_reports_why_and_falls_back_to_the_prompt() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        crate::config::Config {
            client_data: Some(tmp.path().join("nope").to_string_lossy().to_string()),
        }
        .save(&project.config_file())
        .unwrap();

        let stack = healthy();
        let prompt = ScriptedPrompt::new(&["yes", &data.to_string_lossy()]);
        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &prompt,
            &ImportOptions::default(),
        )
        .unwrap();

        assert_eq!(
            prompt.asked().len(),
            2,
            "an invalid configured path must still fall back to asking: {:?}",
            prompt.asked()
        );
        // ...and the good answer replaces the bad one, so the NEXT run does not hit this again.
        let canonical = std::fs::canonicalize(&data).unwrap();
        let config = crate::config::Config::load(&project.config_file()).unwrap();
        assert_eq!(
            config.client_data.as_deref(),
            Some(canonical.to_string_lossy().as_ref())
        );
    }

    // ---- failure surfacing ----

    #[test]
    fn each_modes_failure_names_the_mode_keeps_the_childs_words_and_stops_the_run() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);

        // (what fails, its own words, what the error must name, a mode that must never start)
        for (needle, child_says, names, never_started) in [
            (
                "pull-vmangos.py",
                "sha256 MISMATCH",
                "fetching vmangos",
                "--dump",
            ),
            ("--terrain", "self-check bail", "terrain", "--nav"),
            (
                "--talents --apply",
                "client talent parse failed",
                "real talent trees",
                "debug_repair_after_publish",
            ),
        ] {
            let stack = healthy().fail_on(needle, child_says);
            let error = run_world(
                &project,
                &stack.runner(),
                &FakeHttp::new(),
                &ScriptedPrompt::new(&[]),
                &accepted(&data),
            )
            .unwrap_err()
            .to_string();

            assert!(error.contains(names), "{error}");
            assert!(error.contains(child_says), "{error}");
            assert!(
                !rendered(&stack).iter().any(|c| c.contains(never_started)),
                "a failed mode must stop the run before {never_started}: {:?}",
                rendered(&stack)
            );
        }
    }

    #[test]
    fn a_destination_failure_names_its_profile_and_stops_before_later_destinations() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        set_topology(&project, Topology::Sharded);
        let stack = healthy().fail_on(
            "--world-profile alliance-kalimdor",
            "profile input did not match",
        );

        let error = run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains(ProjectLayout::KALIMDOR_SHARD), "{error}");
        assert!(error.contains("alliance-kalimdor"), "{error}");
        assert!(error.contains("world content"), "{error}");
        assert!(error.contains("profile input did not match"), "{error}");
        assert!(
            !rendered(&stack)
                .iter()
                .any(|command| command.contains(ProjectLayout::INSTANCE_POOL)),
            "later destinations must not start after a failure"
        );
    }

    #[test]
    fn a_failed_repair_call_is_loud_not_swallowed_like_the_bash() {
        // The bash flow piped both re-arm calls to /dev/null and ignored their exit status; an
        // unarmed creature tick then only surfaces in play. The port checks them on purpose.
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = healthy().fail_on("debug_repair_after_publish", "operator only");

        let error = run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("debug_repair_after_publish"), "{error}");
        assert!(error.contains("operator only"), "{error}");
    }

    #[test]
    fn a_checkout_without_the_import_tooling_says_so_before_consent_is_spent() {
        for missing in [
            "pull-vmangos.py",
            "vmangos.lock",
            "import-manifest.sh",
            "import-class-spells.sh",
            "vmangos-source.sh",
        ] {
            let tmp = TempDir::new().unwrap();
            let project = checkout(&tmp);
            set_topology(&project, Topology::Single);
            std::fs::remove_file(
                project
                    .root
                    .join(ProjectLayout::IMPORTER_SCRIPTS_DIR)
                    .join(missing),
            )
            .unwrap();
            assert_missing_before_consent(&project, missing);
        }
    }

    #[test]
    fn a_release_checks_its_prebuilt_tools_before_consent() {
        for missing in ["lyracore-importer", "spacetime"] {
            let tmp = TempDir::new().unwrap();
            let (project, release) = project_folder(&tmp);
            std::fs::remove_file(release.tools_dir().join(missing)).unwrap();
            assert_missing_before_consent(&project, missing);
        }
    }

    fn assert_missing_before_consent(project: &ProjectLayout, missing: &str) {
        let prompt = ScriptedPrompt::new(&[]);
        let stack = healthy();
        let error = run_world(
            project,
            &stack.runner(),
            &FakeHttp::new(),
            &prompt,
            &ImportOptions::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains(missing), "{error}");
        assert!(prompt.asked().is_empty());
        assert!(stack.calls().is_empty());
    }

    // ---- the floors ----

    #[test]
    fn instances_accept_no_skinning_loot_when_no_creatures_reference_it() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = healthy()
            .with_stdout("lyracore-instances SELECT id FROM game_skinning_loot", " id \n----\n")
            .with_stdout("lyracore-instances SELECT entry FROM game_creature_template WHERE skin_loot_id > 0", " entry \n-------\n")
            .with_stdout("lyracore-instances SELECT skin_loot_id FROM game_creature_template", " skin_loot_id \n--------------\n 0 \n 0 \n")
            .with_stdout("lyracore-instances SELECT skin_loot_id FROM game_skinning_loot", " skin_loot_id \n--------------\n");

        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap();
    }

    #[test]
    fn world_profiles_keep_both_skinning_floors() {
        for (topology, shard, profile) in [
            (Topology::Sharded, "lyracore", "alliance-eastern"),
            (Topology::Sharded, "lyracore-kalimdor", "alliance-kalimdor"),
            (Topology::Single, "lyracore", "full-world"),
        ] {
            for query in [
                "SELECT id FROM game_skinning_loot",
                "SELECT entry FROM game_creature_template WHERE skin_loot_id > 0",
            ] {
                let tmp = TempDir::new().unwrap();
                let project = checkout(&tmp);
                let data = client_data(&tmp);
                set_topology(&project, topology);
                let stack = healthy().with_stdout(&format!("{shard} {query}"), " id \n----\n");

                let error = run_world(
                    &project,
                    &stack.runner(),
                    &FakeHttp::new(),
                    &ScriptedPrompt::new(&[]),
                    &accepted(&data),
                )
                .unwrap_err()
                .to_string();
                assert!(error.contains(profile), "{error}");
                assert!(error.contains("1 assertion(s)"), "{error}");
            }
        }
    }

    #[test]
    fn instances_require_every_referenced_skinning_table() {
        for loot_rows in [
            " skin_loot_id \n--------------\n",
            " skin_loot_id \n--------------\n 700 \n",
        ] {
            let tmp = TempDir::new().unwrap();
            let project = checkout(&tmp);
            let data = client_data(&tmp);
            let stack = healthy()
                .with_stdout(
                    "lyracore-instances SELECT skin_loot_id FROM game_creature_template",
                    " skin_loot_id \n--------------\n 700 \n 701 \n",
                )
                .with_stdout(
                    "lyracore-instances SELECT skin_loot_id FROM game_skinning_loot",
                    loot_rows,
                );

            let error = run_world(
                &project,
                &stack.runner(),
                &FakeHttp::new(),
                &ScriptedPrompt::new(&[]),
                &accepted(&data),
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("instances"), "{error}");
            assert!(error.contains("1 assertion(s)"), "{error}");
        }
    }

    #[test]
    fn instances_accept_shared_skinning_tables_with_loot() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = healthy()
            .with_stdout(
                "lyracore-instances SELECT skin_loot_id FROM game_creature_template",
                " skin_loot_id \n--------------\n 0 \n 700 \n 700 \n 701 \n",
            )
            .with_stdout(
                "lyracore-instances SELECT skin_loot_id FROM game_skinning_loot",
                " skin_loot_id \n--------------\n 700 \n 701 \n 701 \n",
            );

        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap();
    }

    #[test]
    fn failed_instance_skinning_query_is_not_an_empty_profile() {
        for table in ["game_creature_template", "game_skinning_loot"] {
            let tmp = TempDir::new().unwrap();
            let project = checkout(&tmp);
            let data = client_data(&tmp);
            let stack = healthy().fail_on(
                &format!("lyracore-instances SELECT skin_loot_id FROM {table}"),
                "Unable to connect",
            );

            let error = run_world(
                &project,
                &stack.runner(),
                &FakeHttp::new(),
                &ScriptedPrompt::new(&[]),
                &accepted(&data),
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("NOT zero rows"), "{error}");
            assert!(error.contains("Unable to connect"), "{error}");
        }
    }

    #[test]
    fn a_manifest_missing_a_consumed_floor_fails_before_anything_expensive_runs() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let partial: String = floors_of_one()
            .lines()
            .filter(|l| !l.starts_with("FLOOR_NAV_CHUNKS"))
            .collect::<Vec<_>>()
            .join("\n");
        let stack = healthy().with_stdout("import-manifest.sh", &partial);

        let error = run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("FLOOR_NAV_CHUNKS"), "{error}");
        assert!(error.contains("import-manifest.sh"), "{error}");
        assert_eq!(stack.calls().len(), 1, "{:?}", rendered(&stack));
    }

    #[test]
    fn floors_under_their_minimums_fail_the_import_after_reporting_every_check() {
        // The silent-success failure mode: an ETL that wrote nothing while every stage exited 0.
        // Every count reads 0 here, so every floor of 1 must FAIL — loudly, and only after the
        // whole picture printed (the bash `fail=1` bookkeeping, not a first-FAIL abort).
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = healthy().with_stdout("spacetime sql", "");

        let error = run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap_err();
        assert_eq!(error.exit_code(), crate::error::EXIT_FAILURE);
        let error = error.to_string();
        assert!(error.contains("under their floor"), "{error}");
        // Every assertion ran — a first-FAIL abort would hide the real regression's shape.
        let queries = rendered(&stack)
            .iter()
            .filter(|c| c.starts_with("spacetime sql"))
            .count();
        assert!(queries > 40, "only {queries} queries ran");
    }

    #[test]
    fn a_failed_verification_query_aborts_rather_than_reading_as_zero_rows() {
        // The #440 discipline: one dead connection must not become dozens of fake "table is
        // empty" FAILs.
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = healthy().fail_on("spacetime sql", "Unable to connect");

        let error = run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("NOT zero rows"), "{error}");
        assert!(error.contains("Unable to connect"), "{error}");
        assert!(!error.contains("under their floor"), "{error}");
    }

    #[test]
    fn every_consumed_floor_is_asserted_on_a_healthy_run() {
        // The healthy fixture defines EXACTLY the consumed floors, so this run passing proves the
        // assertion pass consumes no key outside CONSUMED_FLOORS — the same "every consumed key
        // is defined" contract the core repo's import-manifest-smoke.sh pins for the bash.
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = healthy();
        run_world(
            &project,
            &stack.runner(),
            &FakeHttp::new(),
            &ScriptedPrompt::new(&[]),
            &accepted(&data),
        )
        .unwrap();
    }

    // ---- row matching, the n()/q_list ports ----

    #[test]
    fn row_patterns_match_like_the_bash_greps() {
        // `^ *[0-9]` — first field numeric.
        assert!(RowMatch::Numeric.matches(" 42 "));
        assert!(!RowMatch::Numeric.matches(" guid "));
        assert!(!RowMatch::Numeric.matches("------"));
        // `[0-9]{6,}` — a six-digit run somewhere; five is not enough, template ids must not count.
        assert!(RowMatch::Guid.matches(" 123456 "));
        assert!(!RowMatch::Guid.matches(" 12345 "));
        assert!(!RowMatch::Guid.matches(" 123a45 "));
        // `^ *N *$` — the whole row is that number.
        assert!(RowMatch::Exactly(7).matches("  7  "));
        assert!(!RowMatch::Exactly(7).matches(" 77 "));
        // q_list keeps only pure-numeric rows.
        assert_eq!(numeric_values(" 7 \n x \n 12 | 3 \n 9 "), vec![7, 9]);
    }

    // ---- `import vmaps` ----

    #[test]
    fn vmaps_drive_each_world_shards_matching_profile() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = FakeStack::new();

        run_vmaps(
            &project,
            &stack.runner(),
            &ScriptedPrompt::new(&[]),
            &vmap_options(&data),
        )
        .unwrap();

        let importer = project.importer_bin().to_string_lossy().to_string();
        let canonical = std::fs::canonicalize(&data).unwrap();
        let vmap_runs: Vec<String> = rendered(&stack)
            .into_iter()
            .filter(|c| c.contains("--vmap"))
            .collect();
        assert_eq!(
            vmap_runs,
            vec![
                format!(
                    "{importer} --db {} --server {} --vmap {} --world-profile alliance-eastern --apply",
                    ProjectLayout::DATABASE,
                    project.stdb_uri(),
                    canonical.to_string_lossy()
                ),
                format!(
                    "{importer} --db {} --server {} --vmap {} --world-profile alliance-kalimdor --apply",
                    ProjectLayout::KALIMDOR_SHARD,
                    project.stdb_uri(),
                    canonical.to_string_lossy()
                ),
            ]
        );
        // The importer is built first, and everything runs from the checkout root.
        let calls = rendered(&stack);
        assert!(pos(&calls, "cargo build") < pos(&calls, "--vmap"));
        for call in stack.calls() {
            let (Call::Stream(spec) | Call::Wait(spec)) = call else {
                panic!("unexpected call kind")
            };
            assert_eq!(spec.cwd_value(), Some(project.root.as_path()));
        }
    }

    #[test]
    fn vmaps_skip_the_instance_pool() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = FakeStack::new();

        run_vmaps(
            &project,
            &stack.runner(),
            &ScriptedPrompt::new(&[]),
            &vmap_options(&data),
        )
        .unwrap();

        assert!(
            !rendered(&stack)
                .iter()
                .filter(|command| command.contains("--vmap"))
                .any(|command| command.contains(ProjectLayout::INSTANCE_POOL)),
            "{:?}",
            rendered(&stack)
        );
    }

    #[test]
    fn vmaps_respects_a_recorded_single_topology() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        RuntimeState {
            topology: "single".to_string(),
            ..Default::default()
        }
        .save(&project.state_file())
        .unwrap();
        let stack = FakeStack::new();

        run_vmaps(
            &project,
            &stack.runner(),
            &ScriptedPrompt::new(&[]),
            &vmap_options(&data),
        )
        .unwrap();

        let vmap_runs = rendered(&stack)
            .iter()
            .filter(|c| c.contains("--vmap"))
            .count();
        assert_eq!(vmap_runs, 1);
    }

    #[test]
    fn vmaps_has_no_consent_gate_because_nothing_is_fetched() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = FakeStack::new();
        let prompt = ScriptedPrompt::new(&[]); // any question at all would error

        run_vmaps(&project, &stack.runner(), &prompt, &vmap_options(&data)).unwrap();
        assert!(prompt.asked().is_empty());
    }

    #[test]
    fn vmaps_shares_the_config_fallback_chain_with_world() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        crate::config::Config {
            client_data: Some(data.to_string_lossy().to_string()),
        }
        .save(&project.config_file())
        .unwrap();
        let stack = FakeStack::new();
        let prompt = ScriptedPrompt::new(&[]);

        run_vmaps(&project, &stack.runner(), &prompt, &VmapOptions::default()).unwrap();
        assert!(
            prompt.asked().is_empty(),
            "a configured path must not prompt"
        );
        assert!(rendered(&stack).iter().any(|c| c.contains("--vmap")));
    }

    #[test]
    fn vmaps_refuses_a_bad_client_path_before_running_anything() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let stack = FakeStack::new();

        let error = run_vmaps(
            &project,
            &stack.runner(),
            &ScriptedPrompt::new(&[]),
            &VmapOptions {
                client_data: Some(tmp.path().join("nope").to_string_lossy().to_string()),
                profile_shards: vec![],
            },
        )
        .unwrap_err();
        assert_eq!(error.exit_code(), crate::error::EXIT_USAGE);
        assert!(stack.calls().is_empty());
    }

    #[test]
    fn a_failed_vmap_run_keeps_the_childs_words_and_says_what_to_check() {
        let tmp = TempDir::new().unwrap();
        let project = checkout(&tmp);
        let data = client_data(&tmp);
        let stack = FakeStack::new().fail_on("--vmap", "no MCNK cells intersected the slice");

        let error = run_vmaps(
            &project,
            &stack.runner(),
            &ScriptedPrompt::new(&[]),
            &vmap_options(&data),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("no MCNK cells"), "{error}");
        assert!(error.contains("model.MPQ"), "{error}");
        assert!(error.contains(ProjectLayout::DATABASE), "{error}");
        assert!(error.contains("alliance-eastern"), "{error}");
    }
}
