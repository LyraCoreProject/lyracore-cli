//! The ONE adapter holding the server project's internal package, database, script, and bind names.
//!
//! Everything the public `lyracore` command contract touches routes through the constants below, so
//! renaming the server's internals is a single-file edit here and no command surface moves with it.
//!
//! That is not theoretical: LyraCore#241 renamed the database (`spacetime-core` → `lyracore`), the
//! gateway package and binary, and every `GW_*` environment variable to `LYRACORE_*`. Absorbing it
//! meant editing these constants and the environment names in `cmd/dev.rs` — no command, flag, exit
//! code, or output format changed.

use crate::proc::CommandSpec;
use crate::release::Release;
use crate::{Error, Result};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

/// Where the CLIENT-FACING listeners (logon + world) bind.
///
/// SpacetimeDB is deliberately absent from this choice: it is loopback in *every* mode. The
/// database speaks an unauthenticated-by-default admin protocol on :3000, and `--lan` exists so a
/// second machine can run a 1.12.1 client — not so it can publish modules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientBind {
    /// The default: only this machine can reach the realm.
    Loopback,
    /// A private-LAN IPv4 address of this machine, from `dev up --lan <IP>`.
    Lan(Ipv4Addr),
    /// An address of this machine in `100.64.0.0/10`, from `--vpn <IP>`.
    Vpn(Ipv4Addr),
}

/// `100.64.0.0/10` (RFC 6598). Tailscale uses it, and so do some internet providers.
fn is_shared(ip: Ipv4Addr) -> bool {
    let [first, second, ..] = ip.octets();
    first == 100 && (64..128).contains(&second)
}

impl ClientBind {
    /// The host the logon/world listeners bind to, and the host a client must connect to.
    pub fn host(&self) -> String {
        match self {
            ClientBind::Loopback => Ipv4Addr::LOCALHOST.to_string(),
            ClientBind::Lan(ip) | ClientBind::Vpn(ip) => ip.to_string(),
        }
    }

    /// The option and address that select this bind, or `None` for the default.
    pub fn option(&self) -> Option<(&'static str, Ipv4Addr)> {
        match self {
            ClientBind::Loopback => None,
            ClientBind::Lan(ip) => Some(("--lan", *ip)),
            ClientBind::Vpn(ip) => Some(("--vpn", *ip)),
        }
    }

    /// Parse `--lan <IP>`.
    ///
    /// Only RFC1918 addresses are accepted. A public address would put a game server with
    /// no rate limiting and a 2004 password hash on the internet from a `dev` command; `0.0.0.0`
    /// would do the same by accident, on every interface at once. Neither is a private LAN, and
    /// neither is something this fixture should be able to do by typo.
    pub fn parse_lan(raw: &str) -> Result<Self> {
        let ip: Ipv4Addr = raw.trim().parse().map_err(|_| {
            Error::Usage(format!(
                "--lan needs a private IPv4 address of this machine, got '{raw}'"
            ))
        })?;
        if is_shared(ip) {
            return Err(Error::Usage(format!(
                "--lan refuses {ip}: some VPNs use this range, but some internet providers do too. \
                 If it is this machine's address in a private VPN such as Tailscale, use `--vpn {ip}`."
            )));
        }
        if !ip.is_private() {
            return Err(Error::Usage(format!(
                "--lan refuses {ip}: it is not a private-LAN address. Use one of this machine's \
                 own addresses in 10.0.0.0/8, 172.16.0.0/12, or 192.168.0.0/16 (`ip addr` / \
                 `ifconfig`). Loopback is already the default, and this fixture must never be \
                 published to a public address."
            )));
        }
        Ok(ClientBind::Lan(ip))
    }

    /// Parse `--vpn <IP>`. Only `100.64.0.0/10` is accepted.
    pub fn parse_vpn(raw: &str) -> Result<Self> {
        match raw.trim().parse() {
            Ok(ip) if is_shared(ip) => Ok(ClientBind::Vpn(ip)),
            Ok(ip) if ip.is_private() => Err(Error::Usage(format!(
                "--vpn accepts only addresses in 100.64.0.0/10. For {ip}, use `--lan {ip}`, also in a VPN."
            ))),
            _ => Err(Error::Usage(format!(
                "--vpn needs this machine's VPN address in 100.64.0.0/10, got '{raw}'. LyraCore must \
                 never be published to a public address."
            ))),
        }
    }

    /// A restored `client_host` from `state.json`. Anything that neither `--lan` nor `--vpn`
    /// accepts reads back as loopback.
    pub fn from_recorded(host: &str) -> Self {
        match host.parse::<Ipv4Addr>() {
            Ok(ip) if ip.is_private() => ClientBind::Lan(ip),
            Ok(ip) if is_shared(ip) => ClientBind::Vpn(ip),
            _ => ClientBind::Loopback,
        }
    }
}

/// A component the CLI can own a process for. The string form is also the log file stem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Component {
    Spacetime,
    Gateway,
}

impl Component {
    pub const ALL: [Component; 2] = [Component::Spacetime, Component::Gateway];

    pub fn as_str(&self) -> &'static str {
        match self {
            Component::Spacetime => "spacetime",
            Component::Gateway => "gateway",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Component::ALL.into_iter().find(|c| c.as_str() == name)
    }

    /// The port whose answering means "this component is serving".
    pub fn health_port(&self, project: &ProjectLayout) -> u16 {
        match self {
            Component::Spacetime => project.http_port,
            Component::Gateway => ProjectLayout::WORLD_PORT,
        }
    }

    /// The host that port must be probed on. The database is loopback in every mode; the gateway
    /// is wherever `--lan` bound it — probing 127.0.0.1 for a LAN-bound gateway reports a healthy
    /// process as permanently "starting".
    pub fn health_host(&self, bind: &ClientBind) -> String {
        match self {
            Component::Spacetime => std::net::Ipv4Addr::LOCALHOST.to_string(),
            Component::Gateway => bind.host(),
        }
    }
}

/// Create Realm data directories with owner-only access from the first write.
pub(crate) fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    // Keep the platform defaults on systems without Unix modes.
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

#[cfg(unix)]
pub(crate) fn restrict_state_dir(path: &Path) -> std::io::Result<bool> {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Err(std::io::Error::other("expected a directory at .lyracore"));
    }
    if metadata.permissions().mode() & 0o077 == 0 {
        return Ok(false);
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    if fs::metadata(path)?.permissions().mode() & 0o077 != 0 {
        return Err(std::io::Error::other(
            "the filesystem still allows group or other access",
        ));
    }
    Ok(true)
}

#[derive(Debug)]
pub struct ProjectLayout {
    pub root: PathBuf,
    pub(crate) http_port: u16,
    pub state_dir: PathBuf,
    pub logs_dir: PathBuf,
    /// `Some` for a project folder, which runs this Release's prebuilt programs; `None` for a
    /// Source Checkout, which builds them.
    pub(crate) release: Option<Release>,
}

impl ProjectLayout {
    // ---- the #241 rename seam: internal names live here and nowhere else ----

    /// The one Shard of a local Realm.
    pub const DATABASE: &'static str = "lyracore";
    /// The SpacetimeDB server alias. `publish-module.sh` pins `-s local`; we never re-select it.
    pub const STDB_SERVER: &'static str = "local";

    /// The SpacetimeDB module: the directory `spacetime publish -p` is pointed at, and the Cargo
    /// package `preflight` builds under the deploy feature set.
    pub const MODULE_DIR: &'static str = "module";
    pub const MODULE_PACKAGE: &'static str = "lyracore-module";
    /// Writes the schema of the rules. Only a checkout with native rules has it.
    const SCHEMA_PROGRAM: &'static str = "module/examples/native_schema.rs";
    /// The Cargo feature `publish` bakes in. `module/src/debug.rs` is only ever compiled by a
    /// publish (or by `preflight`), and a plain build omits it — which makes `publish` report a
    /// FALSE "Removed table" breaking change and abort.
    pub const DEPLOY_FEATURES: &'static str = "--features=debug_reducers";

    /// The workspace manifest and the toolchain file `preflight` reads the pinned versions out of.
    pub const RUST_TOOLCHAIN: &'static str = "rust-toolchain.toml";
    pub const SCRIPTS_DIR: &'static str = "scripts";

    /// The world-import tooling, which lives with the importer it belongs to rather than in the
    /// server repo's private `scripts/`. Since #104 `lyracore import world` drives the importer
    /// BINARY's modes itself and shells to only two of the scripts (the dump pull and the curated
    /// class-spell overlay) plus the manifest of assertion floors. `import-world.sh` itself is no
    /// longer driven — it stays in the checkout as the by-hand advanced path (several shards, a
    /// non-default box, a second continent) until the Rust flow has proven parity on a fresh
    /// provision, and this CLI deliberately does not address it.
    pub const IMPORTER_SCRIPTS_DIR: &'static str = "importer/scripts";
    pub const PULL_VMANGOS_SCRIPT: &'static str = "importer/scripts/pull-vmangos.py";
    /// The FLOOR_* count minimums the post-import assertions compare against. A DATA file the
    /// core repo tunes per dump — the CLI sources it fresh on every run rather than baking the
    /// numbers in, so retuning a floor never needs a CLI release.
    pub const IMPORT_MANIFEST_SCRIPT: &'static str = "importer/scripts/import-manifest.sh";
    /// The importer binary `import world` / `import vmaps` build and drive — the machinery stays
    /// in the core repo; this CLI only orders its modes.
    pub const IMPORTER_BIN: &'static str = "target/debug/lyracore-importer";
    pub const PULL_VMANGOS_FILE: &'static str = "pull-vmangos.py";
    pub const VMANGOS_LOCK_FILE: &'static str = "vmangos.lock";
    pub const IMPORT_MANIFEST_FILE: &'static str = "import-manifest.sh";
    pub const CLASS_SPELLS_FILE: &'static str = "import-class-spells.sh";
    pub const VMANGOS_SOURCE_FILE: &'static str = "vmangos-source.sh";
    pub const WORLD_SOURCE_DIR: &'static str = ".import/vmangos";

    /// Marks a project folder: `lyracore init` writes it, naming the Release that made it.
    pub const PROJECT_FILE: &'static str = ".lyracore/project.json";

    /// The standalone supervisor artifact tracked in the checkout, installed by `service
    /// reconcile`. The service contract a host must end up with — descriptor limit, stderr
    /// destination, data directory, listen address — is read out of THIS file, so the CLI never
    /// carries a second copy of it that can drift.
    pub const STANDALONE_UNIT: &'static str = "deploy/systemd/spacetimedb-standalone.service";

    /// The ENABLED Package inventory: the drop-in folders `module/build.rs` discovers and compiles
    /// into the Module, and the `client/` halves `importer --pack-client` packs. A Package is
    /// enabled by being here and by nothing else — there is no manifest, so this directory listing
    /// IS the enabled set.
    pub const PACKAGES_DIR: &'static str = "packages";
    /// The DISABLED Package inventory, under the git-ignored state directory: a Package kept but
    /// held out of the build. Nothing reads it, which is the point — the build cannot see a
    /// directory it does not scan.
    pub const PACKAGES_DISABLED_DIR: &'static str = "packages-disabled";

    /// The Datascript toolchain's home: a committed Bun project holding the pinned `package.json`,
    /// `bun.lock` and `tsconfig.json`, plus the Datascripts written against the Module schema. It
    /// is AUTHOR-side only — nothing an Operator runs to apply a prebuilt Package touches it.
    pub const DATASCRIPTS_DIR: &'static str = "datascripts";
    /// Where `packages build` writes the TypeScript typings generated from the Module's schema.
    ///
    /// `spacetime generate` owns this directory and removes stale files carrying its generated
    /// header, so nothing hand-authored may live here. Datascripts import from it; they sit in
    /// `datascripts/src/`.
    pub const DATASCRIPT_TYPES_DIR: &'static str = "generated";
    /// Where a Datascript's Rust half sits, one folder per Package. `packages build` runs every
    /// `.ts` file directly under a Package's folder here as a subprocess.
    pub const DATASCRIPTS_SRC_DIR: &'static str = "src";
    /// The shared authoring library every Datascript imports (`lib/index.ts`): the Base Snapshot
    /// and Package-root readers, and the helpers a Datascript uses to build a Package Delta. A
    /// checkout of this library is one of the Build Identity's recorded inputs (LyraCore#316).
    pub const DATASCRIPTS_LIB_DIR: &'static str = "lib";
    /// The Base Snapshot `lyracore-importer --spell-snapshot` writes and every Datascript reads: the
    /// derived base `game_spell` / `game_spell_effect` rows, and the only base data a Datascript can
    /// see. It rides `generated/`'s own git-ignore rule for a second reason — it is the OPERATOR's
    /// own client-derived data, not something to commit.
    pub const BASE_SNAPSHOT_FILE: &'static str = "base-snapshot.json";
    /// The pinned Runtime Script toolchain: the `typescript-to-lua` config, the Host API typings,
    /// the emitter plugin and the builder `packages build` runs once per Package that ships
    /// scripts. It sits inside `datascripts/` as a Bun workspace, so one `bun install` covers both.
    pub const RUNTIME_SCRIPTS_DIR: &'static str = "runtime-scripts";
    /// The builder entry point inside [`Self::RUNTIME_SCRIPTS_DIR`].
    pub const SCRIPT_BUILDER_FILE: &'static str = "build-scripts.ts";
    /// Where a Package keeps its Runtime Script sources, relative to the Package folder. The
    /// sources are immediate regular `.ts` and `.lua` files. They are Package-authored, so unlike
    /// a Datascript they live inside the Package.
    pub const PACKAGE_SCRIPTS_DIR: &'static str = "scripts";

    /// The pinned wire-harness release this checkout consumes (#246).
    pub const WIRE_HARNESS_PIN: &'static str = ".wire-harness-rev";
    /// Paths INSIDE a harness checkout. `dev smoke` drives the generic login smoke through the
    /// harness's own adapter seam; a release that also carries a suite entrypoint is preferred.
    pub const HARNESS_SMOKE_SEAM: &'static str = "adapters/lyracore/wire.sh";
    pub const HARNESS_CLIENT_BIN: &'static str = "vanilla-wire";

    /// The pinned Meld commit `lyracore editor` builds and runs.
    pub const EDITOR_PIN: &'static str = ".lyracore-editor-rev";

    // The database is loopback in every mode. Only the two client-facing ports follow the
    // `ClientBind` chosen by `dev up [--lan IP | --vpn IP]`.
    pub const STDB_PORT: u16 = 3000;
    pub const LOGON_PORT: u16 = 3724;
    pub const WORLD_PORT: u16 = 8085;

    pub fn stdb_listen(&self) -> String {
        format!("127.0.0.1:{}", self.http_port)
    }
    pub fn stdb_uri(&self) -> String {
        format!("http://127.0.0.1:{}", self.http_port)
    }
    pub fn logon_bind(bind: &ClientBind) -> String {
        format!("{}:{}", bind.host(), Self::LOGON_PORT)
    }
    pub fn world_bind(bind: &ClientBind) -> String {
        format!("{}:{}", bind.host(), Self::WORLD_PORT)
    }
    /// What the realm list must advertise, so a client that reached the logon tier over the LAN is
    /// sent to a world address it can also reach (the seeded `game_realm` row says loopback).
    pub fn realm_address(bind: &ClientBind) -> String {
        Self::world_bind(bind)
    }

    // ---- layout discovery ----

    /// Walk up from the current directory to the workspace root, so `lyracore` works from any
    /// subdirectory of a checkout.
    pub fn discover() -> Result<Self> {
        Self::discover_from(&std::env::current_dir()?, Release::current()?)
    }

    /// Walk up from `start` to a Source Checkout or a project folder. The checkout wins where a
    /// folder is both, which is the case once a project folder is copied into a checkout.
    pub fn discover_from(start: &Path, release: Option<Release>) -> Result<Self> {
        let mut dir = start;
        loop {
            if Self::is_workspace_root(dir) {
                if release.is_some() {
                    return Err(Error::ProjectLayout(format!(
                        "{} is a Source Checkout; run its own `./lyracore`, not a Release's",
                        dir.display()
                    )));
                }
                return Self::from_root(dir);
            }
            if dir.join(Self::PROJECT_FILE).is_file() {
                let release = release.ok_or_else(|| {
                    Error::ProjectLayout(format!(
                        "{} is a project folder; run it with the `lyracore` of a LyraCore Release",
                        dir.display()
                    ))
                })?;
                return Self::from_project_folder(dir, release);
            }
            match dir.parent() {
                Some(parent) => dir = parent,
                None => {
                    return Err(Error::ProjectLayout(match release {
                        Some(_) => format!(
                            "not inside a project folder (no {} above {}); make one with \
                             `lyracore init <folder>`",
                            Self::PROJECT_FILE,
                            start.display()
                        ),
                        None => format!(
                            "not inside a {} checkout (no workspace Cargo.toml above {})",
                            Self::DATABASE,
                            start.display()
                        ),
                    }))
                }
            }
        }
    }

    pub fn from_project_folder(root: &Path, release: Release) -> Result<Self> {
        if !root.join(Self::PROJECT_FILE).is_file() {
            return Err(Error::ProjectLayout(format!(
                "{} is not a project folder (no {})",
                root.display(),
                Self::PROJECT_FILE
            )));
        }
        let state_dir = root.join(".lyracore");
        Ok(Self {
            root: root.to_path_buf(),
            logs_dir: state_dir.join("logs"),
            state_dir,
            http_port: crate::cmd::init::validate_port(
                crate::cmd::init::ProjectRecord::read(root)?.http_port,
            )?,
            release: Some(release),
        })
    }

    pub fn release(&self) -> Option<&Release> {
        self.release.as_ref()
    }

    /// How to start this Realm, for messages.
    pub fn start_command(&self) -> &'static str {
        match self.release {
            Some(_) => "lyracore start",
            None => "lyracore dev up",
        }
    }

    /// How to stop this Realm, for messages.
    pub fn stop_command(&self) -> &'static str {
        match self.release {
            Some(_) => "lyracore stop",
            None => "lyracore dev down",
        }
    }

    pub fn status_command(&self) -> &'static str {
        match self.release {
            Some(_) => "lyracore status",
            None => "lyracore dev status",
        }
    }

    fn is_workspace_root(dir: &Path) -> bool {
        std::fs::read_to_string(dir.join("Cargo.toml"))
            .map(|manifest| manifest.contains("[workspace]"))
            .unwrap_or(false)
    }

    pub fn from_root(root: &Path) -> Result<Self> {
        if !Self::is_workspace_root(root) {
            return Err(Error::ProjectLayout(format!(
                "{} is not a workspace root (its Cargo.toml has no [workspace])",
                root.display()
            )));
        }
        let state_dir = root.join(".lyracore");
        Ok(Self {
            root: root.to_path_buf(),
            logs_dir: state_dir.join("logs"),
            state_dir,
            release: None,
            http_port: Self::STDB_PORT,
        })
    }

    pub fn state_file(&self) -> PathBuf {
        self.state_dir.join("state.json")
    }

    pub fn token_file(&self) -> PathBuf {
        self.state_dir.join("native-owner-token")
    }

    /// Persisted CLI config (`config.rs`) — currently just the 1.12.1 client's `Data/` directory,
    /// remembered so `lyracore import` and `lyracore doctor` stop asking for it every run.
    pub fn config_file(&self) -> PathBuf {
        self.state_dir.join("config.json")
    }

    pub fn log_file(&self, component: Component) -> PathBuf {
        self.logs_dir.join(format!("{}.log", component.as_str()))
    }

    pub fn native_cli_config(&self) -> PathBuf {
        self.state_dir.join("native-cli.toml")
    }

    /// The rules that the Host can load, each in a folder that its digest names. Start and publish
    /// need the digest that the database stores, so no command deletes them.
    pub fn rules_dir(&self) -> PathBuf {
        self.state_dir.join("rules")
    }

    /// The database of the Native Host.
    pub(crate) fn data_dir(&self) -> PathBuf {
        self.state_dir.join("native-data")
    }

    /// Whether a Native Host ever ran here.
    pub(crate) fn has_data(&self) -> bool {
        self.data_dir().exists()
    }

    /// Whether the Realm has a database. Only a publish makes one, and the Operator's token is always older.
    /// A first start that failed leaves `native-data` without one.
    pub(crate) fn has_database(&self) -> Result<bool> {
        match std::fs::read_dir(self.data_dir().join("replicas")) {
            Ok(mut databases) => Ok(databases.next().is_some()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// The patched SpacetimeDB checkout the Native Host builds from.
    pub fn host_checkout(&self) -> PathBuf {
        self.state_dir.join("native-host/SpacetimeDB")
    }

    /// Refuses a checkout of LyraCore 0.1. Its Host runs a WASM Module.
    pub fn require_native_rules(&self) -> Result<()> {
        if self.release.is_some() || self.root.join(Self::SCHEMA_PROGRAM).is_file() {
            return Ok(());
        }
        Err(Error::Usage(format!(
            "{} has no native rules, and this LyraCore CLI runs only a checkout that has them. Use \
             the CLI that the checkout pins in `.lyracore-cli-rev`, or take a newer checkout.",
            self.root.display()
        )))
    }

    #[cfg(test)]
    pub(crate) fn native_rules_for_test(root: &Path) {
        let program = root.join(Self::SCHEMA_PROGRAM);
        std::fs::create_dir_all(program.parent().unwrap()).unwrap();
        std::fs::write(program, "").unwrap();
    }

    pub fn module_dir(&self) -> PathBuf {
        self.root.join(Self::MODULE_DIR)
    }

    pub fn module_manifest(&self) -> PathBuf {
        self.module_dir().join("Cargo.toml")
    }

    pub fn module_sources(&self) -> PathBuf {
        self.module_dir().join("src")
    }

    pub fn packages_dir(&self) -> PathBuf {
        self.root.join(Self::PACKAGES_DIR)
    }

    pub fn packages_disabled_dir(&self) -> PathBuf {
        self.state_dir.join(Self::PACKAGES_DISABLED_DIR)
    }

    pub fn datascripts_dir(&self) -> PathBuf {
        match &self.release {
            Some(release) => release.datascripts_dir(),
            None => self.root.join(Self::DATASCRIPTS_DIR),
        }
    }

    pub fn datascript_types_dir(&self) -> PathBuf {
        self.datascripts_dir().join(Self::DATASCRIPT_TYPES_DIR)
    }

    /// One folder per Package that has a Datascript, e.g. `datascripts/src/fire_nova/`.
    pub fn datascripts_src_dir(&self) -> PathBuf {
        self.datascripts_dir().join(Self::DATASCRIPTS_SRC_DIR)
    }

    /// The shared authoring library, e.g. `datascripts/lib/index.ts`.
    pub fn datascripts_lib_dir(&self) -> PathBuf {
        self.datascripts_dir().join(Self::DATASCRIPTS_LIB_DIR)
    }

    /// The Base Snapshot a Datascript reads. Git-ignored, and not written by this CLI — an author
    /// builds it once with `lyracore-importer --spell-snapshot`.
    pub fn base_snapshot_file(&self) -> PathBuf {
        match self.release {
            Some(_) => self.state_dir.join(Self::BASE_SNAPSHOT_FILE),
            None => self.datascript_types_dir().join(Self::BASE_SNAPSHOT_FILE),
        }
    }

    /// The pinned Runtime Script toolchain, e.g. `datascripts/runtime-scripts/`.
    pub fn runtime_scripts_dir(&self) -> PathBuf {
        self.datascripts_dir().join(Self::RUNTIME_SCRIPTS_DIR)
    }

    /// The Runtime Script builder `packages build` runs, e.g.
    /// `datascripts/runtime-scripts/build-scripts.ts`.
    pub fn script_builder_file(&self) -> PathBuf {
        self.runtime_scripts_dir().join(Self::SCRIPT_BUILDER_FILE)
    }

    /// One Package's Runtime Script sources, e.g. `packages/fire_nova/scripts/`.
    pub fn package_scripts_dir(&self, package: &str) -> PathBuf {
        self.packages_dir()
            .join(package)
            .join(Self::PACKAGE_SCRIPTS_DIR)
    }

    pub fn standalone_unit(&self) -> PathBuf {
        self.root.join(Self::STANDALONE_UNIT)
    }

    pub fn rust_toolchain_file(&self) -> PathBuf {
        self.root.join(Self::RUST_TOOLCHAIN)
    }

    pub fn scripts_dir(&self) -> PathBuf {
        self.root.join(Self::SCRIPTS_DIR)
    }

    pub fn importer_scripts_dir(&self) -> PathBuf {
        match &self.release {
            Some(release) => release.importer_scripts_dir(),
            None => self.root.join(Self::IMPORTER_SCRIPTS_DIR),
        }
    }

    pub fn pull_vmangos_script(&self) -> PathBuf {
        self.importer_scripts_dir().join(Self::PULL_VMANGOS_FILE)
    }

    pub fn import_manifest_script(&self) -> PathBuf {
        self.importer_scripts_dir().join(Self::IMPORT_MANIFEST_FILE)
    }

    pub fn world_source_dir(&self) -> PathBuf {
        self.root.join(Self::WORLD_SOURCE_DIR)
    }

    pub fn importer_bin(&self) -> PathBuf {
        match &self.release {
            Some(release) => release.importer_bin(),
            None => self.root.join(Self::IMPORTER_BIN),
        }
    }

    /// The command that builds the importer, or `None` where a Release ships it prebuilt.
    pub fn importer_build(&self) -> Option<CommandSpec> {
        self.release.is_none().then(|| {
            CommandSpec::new("cargo")
                .arg("build")
                .arg("-q")
                .arg("--bin")
                .arg("lyracore-importer")
                .cwd(self.root.clone())
        })
    }

    /// The authoritative Package artifact checker, ready for its arguments.
    pub fn delta_check(&self) -> CommandSpec {
        match &self.release {
            Some(release) => CommandSpec::new(release.delta_check_bin().to_string_lossy()),
            None => CommandSpec::new("cargo")
                .arg("run")
                .arg("-p")
                .arg("lyracore-package-delta")
                .arg("--bin")
                .arg("lyracore-delta-check")
                .arg("--"),
        }
        .cwd(self.root.clone())
    }

    pub fn wire_harness_pin(&self) -> PathBuf {
        self.root.join(Self::WIRE_HARNESS_PIN)
    }

    /// Where pinned harness releases are cached — inside the git-ignored state directory, so a
    /// harness checkout can never appear in the server repo's `git status`.
    pub fn harness_cache(&self) -> PathBuf {
        self.state_dir.join("wire-harness")
    }

    pub fn editor_pin(&self) -> PathBuf {
        self.root.join(Self::EDITOR_PIN)
    }

    pub fn editor_install(&self, rev: &str) -> PathBuf {
        self.state_dir.join("editor").join(rev)
    }

    /// The per-Realm project Meld opens and creates on first use.
    pub fn editor_project(&self) -> Result<PathBuf> {
        let path = if self.release.is_some() {
            self.root.join("editor")
        } else {
            self.state_dir.join("editor-project")
        };
        Ok(std::path::absolute(path)?)
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        #[cfg(unix)]
        {
            create_private_dir(&self.state_dir)?;
            match restrict_state_dir(&self.state_dir) {
                Ok(true) => eprintln!("Set {} permissions to 0700.", self.state_dir.display()),
                Ok(false) => {}
                Err(error) => eprintln!(
                    "Could not make {} private ({error}).",
                    self.state_dir.display()
                ),
            }
        }
        create_private_dir(&self.logs_dir)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn a_directory_without_a_manifest_is_not_a_project() {
        let tmp = TempDir::new().unwrap();
        assert!(ProjectLayout::from_root(tmp.path()).is_err());
    }

    #[test]
    fn a_non_workspace_manifest_is_rejected() {
        // A bare `[package]` Cargo.toml is any old crate, not this checkout — the predecessor's
        // "does Cargo.toml exist" test accepted every Rust project on the machine.
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        assert!(ProjectLayout::from_root(tmp.path()).is_err());
    }

    #[test]
    fn state_and_logs_hang_off_a_single_ignored_directory() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
        let layout = ProjectLayout::from_root(tmp.path()).unwrap();
        assert_eq!(layout.state_file(), tmp.path().join(".lyracore/state.json"));
        // The one credential on disk lives in the same ignored directory (#297).
        assert_eq!(
            layout.token_file(),
            tmp.path().join(".lyracore/native-owner-token")
        );
        assert_eq!(
            layout.log_file(Component::Gateway),
            tmp.path().join(".lyracore/logs/gateway.log")
        );
        assert_eq!(
            layout.config_file(),
            tmp.path().join(".lyracore/config.json")
        );
    }

    #[test]
    fn the_editor_project_path_is_absolute_even_for_a_relative_checkout_root() {
        let root = PathBuf::from("relative-realm");
        let state_dir = root.join(".lyracore");
        let project = ProjectLayout {
            root,
            logs_dir: state_dir.join("logs"),
            state_dir,
            http_port: ProjectLayout::STDB_PORT,
            release: None,
        };

        assert_eq!(
            project.editor_project().unwrap(),
            std::env::current_dir()
                .unwrap()
                .join("relative-realm/.lyracore/editor-project")
        );
    }

    #[test]
    fn only_the_enabled_package_inventory_is_somewhere_the_build_can_see() {
        // `module/build.rs` scans `<root>/packages/`. A disabled Package must therefore live
        // somewhere it does NOT scan, and the git-ignored state directory is the one place in a
        // checkout that qualifies — a disabled Package that still showed up in `git status` would
        // be a local decision the repository carried.
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
        let layout = ProjectLayout::from_root(tmp.path()).unwrap();
        assert_eq!(layout.packages_dir(), tmp.path().join("packages"));
        assert_eq!(
            layout.packages_disabled_dir(),
            tmp.path().join(".lyracore/packages-disabled")
        );
        assert!(!layout
            .packages_disabled_dir()
            .starts_with(layout.packages_dir()));
    }

    // ---- the `--lan` bind contract ----

    #[test]
    fn lan_accepts_the_three_private_ranges_only() {
        for ok in ["192.168.1.50", "10.0.0.7", "172.16.4.4", "172.31.255.254"] {
            assert!(
                ClientBind::parse_lan(ok).is_ok(),
                "{ok} is a private address"
            );
        }
        // Non-private addresses, the wildcard, loopback, a link-local, a hostname and an IPv6 literal.
        // `--lan 0.0.0.0` in particular is the one-character typo that would expose the fixture on
        // every interface, so it must be a usage error rather than a "well, it binds".
        for refused in [
            "203.0.113.7",
            "0.0.0.0",
            "127.0.0.1",
            "169.254.1.1",
            "198.51.100.9",
            "desktop.example.com",
            "::1",
            "",
        ] {
            let error = ClientBind::parse_lan(refused).unwrap_err();
            assert_eq!(
                error.exit_code(),
                crate::error::EXIT_USAGE,
                "--lan {refused} must be a usage error"
            );
        }
    }

    #[test]
    fn vpn_accepts_the_shared_range_only() {
        for ok in ["100.64.0.0", "100.101.102.103", "100.127.255.255"] {
            let vpn = ClientBind::parse_vpn(ok).unwrap();
            assert_eq!(vpn.host(), ok);
            assert_eq!(ClientBind::from_recorded(ok), vpn);
            let refusal = ClientBind::parse_lan(ok).unwrap_err().to_string();
            assert!(refusal.contains(&format!("`--vpn {ok}`")), "{refusal}");
        }
        for refused in [
            "100.63.255.255",
            "100.128.0.0",
            "99.64.0.1",
            "101.64.0.1",
            "203.0.113.7",
            "0.0.0.0",
            "127.0.0.1",
            "fd7a:115c:a1e0::1",
            "",
        ] {
            let error = ClientBind::parse_vpn(refused).unwrap_err();
            assert_eq!(error.exit_code(), crate::error::EXIT_USAGE, "{refused}");
            assert!(ClientBind::parse_lan(refused).is_err(), "{refused}");
            assert_eq!(ClientBind::from_recorded(refused), ClientBind::Loopback);
        }
        let refusal = ClientBind::parse_vpn("10.8.0.2").unwrap_err().to_string();
        assert!(refusal.contains("`--lan 10.8.0.2`"), "{refusal}");
    }

    #[test]
    fn only_the_client_facing_ports_follow_the_lan_address() {
        let lan = ClientBind::parse_lan("192.168.1.50").unwrap();
        assert_eq!(ProjectLayout::logon_bind(&lan), "192.168.1.50:3724");
        assert_eq!(ProjectLayout::world_bind(&lan), "192.168.1.50:8085");
        assert_eq!(ProjectLayout::realm_address(&lan), "192.168.1.50:8085");
        // The database never leaves loopback, whatever `--lan` says.
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]").unwrap();
        let project = ProjectLayout::from_root(tmp.path()).unwrap();
        assert_eq!(project.stdb_listen(), "127.0.0.1:3000");
        assert_eq!(project.stdb_uri(), "http://127.0.0.1:3000");
        assert_eq!(
            Component::Spacetime.health_host(&lan),
            "127.0.0.1",
            "the database is probed on loopback in every mode"
        );
        assert_eq!(Component::Gateway.health_host(&lan), "192.168.1.50");
    }

    #[test]
    fn the_default_bind_is_loopback_everywhere() {
        let bind = ClientBind::Loopback;
        assert_eq!(ProjectLayout::logon_bind(&bind), "127.0.0.1:3724");
        assert_eq!(ProjectLayout::world_bind(&bind), "127.0.0.1:8085");
    }

    #[test]
    fn a_recorded_host_round_trips_and_junk_falls_back_to_loopback() {
        let lan = ClientBind::parse_lan("10.1.2.3").unwrap();
        assert_eq!(ClientBind::from_recorded(&lan.host()), lan);
        for junk in ["", "127.0.0.1", "203.0.113.7", "not-an-address"] {
            assert_eq!(ClientBind::from_recorded(junk), ClientBind::Loopback);
        }
    }

    #[test]
    fn components_round_trip_through_their_names() {
        for component in Component::ALL {
            assert_eq!(Component::parse(component.as_str()), Some(component));
        }
        assert_eq!(Component::parse("realm-core"), None);
    }
}
