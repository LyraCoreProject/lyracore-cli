//! Builds the development Module as a fixed base and a small crate of patched functions.
//!
//! rustc repeats work for the whole Module crate on every build, however small the edit. So the
//! watcher compiles the Module once as a library, the base. When an edit changes only function
//! bodies, it writes those functions to a second crate that depends on the base, compiles that
//! crate alone, and links both. In the linked WASM it replaces the body of each old function with
//! a call to the new one. Any other edit rebuilds the base.
//!
//! The patch crate must name the base's private items, so the base is built from a copy of the
//! Module source in which they are public (`public.rs`). `docs/commands.md` lists what this
//! changes and what falls back to a whole build.

mod delta;
pub mod link;
mod mini;
mod public;
mod tree;
mod wasm;

use super::watch::{target_dir, wasm_path};
use super::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use tree::{Summary, Tree};

type Snapshot = BTreeMap<PathBuf, blake3::Hash>;

const HOT_DIR: &str = "__hot";
const TOP_DIR: &str = "__top";
const PREFIX: &str = "__lyra_hot_";
/// The crate whose functions a patch replaces.
const OWNER: &str = "lyracore_module";
/// The environment variable that tells this binary it runs as rustc's linker, and where the
/// toolchain's linker is.
pub const LINKER: &str = "LYRACORE_LINK_LLD";
/// More patched functions than this and compiling them again on each edit costs more than a
/// rebuild of the base saves.
const LIMIT: usize = 256;
/// The data of the base ends at an address that is a multiple of this. The patch crate's data
/// fills the gap before it, so no address the base uses moves.
const EDGE: u32 = 65536;
/// The least gap a new base leaves for the patch crate's data.
const SLACK: u32 = 16384;

const TOP: &str = "extern crate lyracore_hot;
extern crate lyracore_module;

// Each static below starts on a wide boundary, and so does the data section it is in. The patch
// crate's data comes before that boundary.
#[repr(align(65536))]
pub struct Edge(pub u8);
#[unsafe(no_mangle)]
pub static mut __lyra_data_edge: Edge = Edge(1);
#[unsafe(no_mangle)]
pub static mut __lyra_bss_edge: Edge = Edge(0);
";

const PAD: &str = "
// The base left too little room before the boundary; this moves its data past the next one.
#[unsafe(no_mangle)]
pub static __lyra_pad: [u8; 32768] = [1; 32768];
";

// A constant the patch crate cannot name turns a `match` arm into a binding that matches
// anything. Such a binding breaks one of these lints, and the patch then fails to compile.
const HOT: &str = "#![deny(non_snake_case, unreachable_patterns, bindings_with_variant_name)]
#![allow(unused_imports, dead_code, non_upper_case_globals, non_camel_case_types)]
#[macro_use]
extern crate lyracore_module;
#[repr(transparent)]
pub struct P(pub *const ());
unsafe impl Sync for P {}
";

pub(super) enum Plan {
    /// Why the base must be rebuilt.
    Whole(String),
    /// A changed file is not Rust: what to tell the developer. Nothing is built.
    Broken(String),
    /// A patch module for each changed file, by its path under the Module's `src`.
    Patch {
        files: Vec<(PathBuf, String)>,
        functions: usize,
    },
}

pub(super) enum Built {
    Whole,
    Patched(usize),
    /// The edit changed no code the Module runs.
    Same,
}

struct Base {
    snapshot: Snapshot,
    tree: Tree,
    /// Where the data sections after the first start.
    layout: Vec<u32>,
    /// What a patch may rely on in the linked WASM.
    wasm: wasm::Base,
}

/// Why the changed functions were not built as a patch.
enum Refused {
    /// The compiler's account of a mistake in the edit itself.
    Mistake(String),
    /// The patch crate cannot hold this edit; the whole Module may still build.
    Patch(String),
}

/// Errors that say the edited code is wrong wherever it is compiled: types, borrows, arguments,
/// fields and patterns.
const MISTAKES: &[&str] = &[
    "E0004", "E0005", "E0023", "E0026", "E0027", "E0029", "E0040", "E0054", "E0057", "E0060",
    "E0061", "E0062", "E0063", "E0069", "E0070", "E0071", "E0107", "E0277", "E0282", "E0283",
    "E0308", "E0369", "E0373", "E0381", "E0382", "E0384", "E0499", "E0502", "E0503", "E0505",
    "E0506", "E0507", "E0515", "E0559", "E0560", "E0596", "E0597", "E0599", "E0600", "E0604",
    "E0605", "E0606", "E0607", "E0608", "E0609", "E0610", "E0614", "E0615", "E0618", "E0620",
    "E0716",
];

/// Whether the compiler's output for the patch crate shows a mistake in the edit itself.
///
/// The patch crate reaches the base's names through imports of its own, so an error about a name,
/// its visibility or a trait in scope may be the patch crate's fault. Only the whole build can say.
fn mistake(output: &str) -> bool {
    let mut coded = false;
    for line in output.lines() {
        let Some(rest) = line.strip_prefix("error") else {
            continue;
        };
        match rest.strip_prefix('[').and_then(|rest| rest.split_once(']')) {
            Some((code, _)) if MISTAKES.contains(&code) => coded = true,
            Some(_) => return false,
            None if rest.starts_with(": could not compile") || rest.starts_with(": aborting") => {}
            None => return false,
        }
    }
    coded && !output.contains("private") && !output.contains("in scope")
}

/// The compiler's messages in `output`, without Cargo's progress lines before them.
fn messages(output: &str) -> &str {
    let at = output
        .find("\nerror")
        .or_else(|| output.find("\nwarning"))
        .map_or(0, |at| at + 1);
    &output[at..]
}

pub(super) struct Patcher {
    source: PathBuf,
    lld: PathBuf,
    /// The crates the Module names without importing them.
    crates: Vec<String>,
    base: Option<Base>,
    /// Why the next build is a whole one, when there is no base.
    why: String,
    summaries: HashMap<PathBuf, (blake3::Hash, Summary)>,
    mirrored: HashMap<PathBuf, blake3::Hash>,
    macros: Option<blake3::Hash>,
    padded: bool,
    /// Counts whole builds: a patch means something only on the base it was built for.
    generation: u64,
    /// The base and patch crate of the artifact the last build left.
    candidate: Option<(u64, blake3::Hash)>,
    /// The base and patch crate of the Module the Native Host runs.
    installed: Option<(u64, blake3::Hash)>,
    /// The last build as a patch for the running Module, when it can be sent as one.
    live: Option<Vec<u8>>,
    /// Whether the last patch was built without the linker, so that no linked Module holds it.
    unlinked: bool,
}

fn write(path: &Path, content: &[u8]) -> std::io::Result<()> {
    // Cargo rebuilds a crate whose files have a new modification time.
    if fs::read(path).ok().as_deref() == Some(content) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content)
}

fn link(target: &Path, at: &Path) -> std::io::Result<()> {
    if fs::read_link(at).ok().as_deref() == Some(target) {
        return Ok(());
    }
    if fs::symlink_metadata(at).is_ok() {
        fs::remove_file(at)?;
    }
    std::os::unix::fs::symlink(target, at)
}

/// The lines of the sections of a manifest whose header `wanted` accepts.
fn sections(manifest: &str, wanted: impl Fn(&str) -> bool) -> String {
    let mut out = String::new();
    let mut inside = false;
    for line in manifest.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            inside = wanted(trimmed);
        }
        if inside {
            out += line;
            out.push('\n');
        }
    }
    out
}

/// The features of the Module that a build with `wanted` turns on. A name that may be one
/// counts as one: a file wrongly taken as built costs a whole build, and one wrongly taken as
/// left out would lose its edits.
fn enabled(manifest: &str, wanted: &str) -> HashSet<String> {
    // Each feature and the quoted names in its list, which can span lines.
    let mut implied: Vec<(String, Vec<String>)> = Vec::new();
    for line in sections(manifest, |header| header == "[features]").lines() {
        let line = line.split('#').next().unwrap_or_default();
        let quoted = |c| c == '"' || c == '\'';
        let list = match line.split_once('=') {
            Some((name, list)) => {
                implied.push((name.trim().trim_matches(quoted).to_owned(), Vec::new()));
                list
            }
            None => line,
        };
        if let Some((_, names)) = implied.last_mut() {
            names.extend(list.split(quoted).skip(1).step_by(2).map(str::to_owned));
        }
    }
    let mut on = HashSet::new();
    let mut next: Vec<String> = wanted.split(',').map(str::to_owned).collect();
    next.push("default".to_owned());
    while let Some(feature) = next.pop() {
        if !on.insert(feature.clone()) {
            continue;
        }
        let names = implied.iter().find(|(name, _)| *name == feature);
        for name in names.iter().flat_map(|(_, names)| names) {
            // `dependency/feature` turns on the feature an optional dependency is, and
            // `dep:dependency` does not.
            if !name.starts_with("dep:") {
                let name = name.split('/').next().unwrap_or_default();
                next.push(name.trim_end_matches('?').to_owned());
            }
        }
    }
    on
}

/// The span of the array `key` is set to, from the key to the closing bracket.
fn array(manifest: &str, key: &str) -> Option<(usize, usize, usize)> {
    let mut at = 0;
    for line in manifest.split_inclusive('\n') {
        let rest = line.trim_start().strip_prefix(key).map(str::trim_start);
        if rest.is_some_and(|rest| rest.starts_with('=')) {
            let open = at + line.find('[')?;
            let close = open + manifest[open..].find(']')?;
            return Some((at, open, close));
        }
        at += line.len();
    }
    None
}

fn features(manifest: &str) -> Vec<String> {
    sections(manifest, |header| header == "[features]")
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(name, _)| name.trim().to_owned())
        .filter(|name| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        })
        .collect()
}

fn dependency(header: &str) -> bool {
    header == "[dependencies]"
        || header.starts_with("[dependencies.")
        || (header.starts_with("[target.") && header.contains(".dependencies"))
}

fn toml(text: &str) -> String {
    // A JSON string is a TOML basic string.
    serde_json::Value::String(text.to_owned()).to_string()
}

impl Patcher {
    /// `Err` says why this checkout cannot be patched; watch then builds the whole Module.
    pub(super) fn prepare(
        project: &ProjectLayout,
        runner: &dyn ProcessRunner,
    ) -> std::result::Result<Self, String> {
        let read = |path: PathBuf| {
            fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))
        };
        let workspace = read(project.root.join("Cargo.toml"))?;
        if !workspace.contains("[profile.dev-reload") || array(&workspace, "members").is_none() {
            return Err(
                "the workspace manifest has no member list or no dev-reload profile".into(),
            );
        }
        // An optimised base copies a function's body into its callers, which a patch cannot reach.
        let module = sections(&workspace, |header| {
            header == "[profile.dev-reload.package.lyracore-module]"
        });
        if !module
            .lines()
            .any(|line| line.split_whitespace().collect::<String>() == "opt-level=0")
        {
            return Err("the dev-reload profile does not build the Module at opt-level 0".into());
        }
        let manifest = read(project.module_manifest())?;
        if array(&manifest, "crate-type").is_none() {
            return Err("the Module manifest sets no crate-type".into());
        }
        let wanted = ProjectLayout::DEPLOY_FEATURES.trim_start_matches("--features=");
        if !wanted
            .split(',')
            .all(|feature| features(&manifest).iter().any(|known| known == feature))
        {
            return Err(format!("the Module has no feature {wanted}"));
        }
        let sysroot = runner
            .run_and_wait(
                &preflight::module_command(project, "rustc")
                    .arg("--print")
                    .arg("sysroot"),
            )
            .map_err(|error| error.to_string())?;
        let hosts = Path::new(sysroot.trim()).join("lib/rustlib");
        let lld = fs::read_dir(&hosts)
            .map_err(|error| format!("{}: {error}", hosts.display()))?
            .filter_map(|host| Some(host.ok()?.path().join("bin/rust-lld")))
            .find(|lld| lld.is_file())
            .ok_or("the Rust toolchain has no rust-lld")?;
        let mut crates: Vec<String> = sections(&manifest, dependency)
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(name, _)| name.trim().trim_end_matches(".workspace").replace('-', "_"))
            .collect();
        crates.push(ProjectLayout::MODULE_PACKAGE.replace('-', "_"));
        Ok(Self {
            source: project.state_dir.join("dev-reload-source"),
            lld,
            crates,
            base: None,
            why: "first build of this watch".into(),
            summaries: HashMap::new(),
            mirrored: HashMap::new(),
            macros: None,
            padded: false,
            generation: 0,
            candidate: None,
            installed: None,
            live: None,
            unlinked: false,
        })
    }

    fn module(&self) -> PathBuf {
        self.source.join(ProjectLayout::MODULE_DIR)
    }

    /// Writes the workspace the base and the patch crate are built in: the checkout's own, with
    /// the Module's source replaced by its public copy.
    fn generate(&self, project: &ProjectLayout, packages: &[PathBuf]) -> Result<()> {
        let shape = || Error::Process("the workspace changed shape; restart dev watch".into());
        fs::create_dir_all(&self.source)?;
        for entry in fs::read_dir(&project.root)? {
            let name = entry?.file_name();
            let text = name.to_string_lossy();
            let own = [
                "Cargo.toml",
                "Cargo.lock",
                ProjectLayout::MODULE_DIR,
                HOT_DIR,
                TOP_DIR,
            ];
            // Cargo and rustup find the checkout's dot files from inside it.
            if !text.starts_with('.')
                && !text.starts_with("target")
                && !own.contains(&text.as_ref())
            {
                link(&project.root.join(&name), &self.source.join(&name))?;
            }
        }
        let workspace = fs::read_to_string(project.root.join("Cargo.toml"))?;
        let mut members: Vec<String> = packages
            .iter()
            .filter_map(|package| package.strip_prefix(&project.root).ok())
            .filter(|package| !package.as_os_str().is_empty())
            .map(|package| toml(&package.to_string_lossy()))
            .collect();
        members.extend([toml(HOT_DIR), toml(TOP_DIR)]);
        let (_, open, close) = array(&workspace, "members").ok_or_else(shape)?;
        let mut workspace = format!(
            "{}[{}{}",
            &workspace[..open],
            members.join(", "),
            &workspace[close..]
        );
        if let Some((start, _, close)) = array(&workspace, "default-members") {
            workspace.replace_range(start..=close, "");
        }
        workspace += "\n[profile.dev-reload.package.lyracore-hot]\nopt-level = 0\n\n[profile.dev-reload.package.lyracore-top]\nopt-level = 0\n";
        write(&self.source.join("Cargo.toml"), workspace.as_bytes())?;
        // Cargo adds the two crates to this copy; the pinned versions stay.
        let lock = fs::read(project.root.join("Cargo.lock")).unwrap_or_default();
        let stamp = self.source.join("Cargo.lock.from");
        if fs::read(&stamp).ok().as_deref() != Some(blake3::hash(&lock).to_hex().as_bytes()) {
            fs::write(self.source.join("Cargo.lock"), &lock)?;
            fs::write(&stamp, blake3::hash(&lock).to_hex().as_bytes())?;
        }

        let real = project.module_dir();
        fs::create_dir_all(self.module())?;
        for entry in fs::read_dir(&real)? {
            let name = entry?.file_name();
            if name != "src" && name != "Cargo.toml" && name != "target" {
                link(&real.join(&name), &self.module().join(&name))?;
            }
        }
        let manifest = fs::read_to_string(project.module_manifest())?;
        let (start, _, close) = array(&manifest, "crate-type").ok_or_else(shape)?;
        let library = format!(
            "{}crate-type = [\"rlib\"{}",
            &manifest[..start],
            &manifest[close..]
        );
        write(&self.module().join("Cargo.toml"), library.as_bytes())?;

        let edition = manifest
            .lines()
            .find(|line| line.trim_start().starts_with("edition"))
            .unwrap_or_default();
        let package = |name: &str, kind: &str| {
            format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\n{edition}\npublish = false\n\n[lib]\ncrate-type = [\"{kind}\"]\n\n")
        };
        // A `cfg(feature)` in a patched function must read as it does in the Module.
        let mut own = sections(&manifest, |header| header == "[features]");
        for feature in features(&manifest) {
            let (_, open, _) = array(&own, &feature).ok_or_else(shape)?;
            own.insert_str(open + 1, &format!("\"lyracore-module/{feature}\", "));
        }
        let hot = format!(
            "{}{own}\n{}\n[dependencies.lyracore-module]\npath = \"../{}\"\n",
            package("lyracore-hot", "rlib"),
            sections(&manifest, dependency),
            ProjectLayout::MODULE_DIR
        );
        write(
            &self.source.join(HOT_DIR).join("Cargo.toml"),
            hot.as_bytes(),
        )?;
        let forward: String = features(&manifest)
            .iter()
            .map(|feature| format!("{feature} = [\"lyracore-hot/{feature}\"]\n"))
            .collect();
        let top = format!(
            "{}[features]\n{forward}\n[dependencies]\nlyracore-hot = {{ path = \"../{HOT_DIR}\" }}\nlyracore-module = {{ path = \"../{}\" }}\n",
            package("lyracore-top", "cdylib"),
            ProjectLayout::MODULE_DIR
        );
        write(
            &self.source.join(TOP_DIR).join("Cargo.toml"),
            top.as_bytes(),
        )?;
        let pad = if self.padded { PAD } else { "" };
        write(
            &self.source.join(TOP_DIR).join("src/lib.rs"),
            format!("{TOP}{pad}").as_bytes(),
        )?;
        Ok(())
    }

    /// Brings the public copy of the Module source up to date and reads the crate's shape. Also
    /// says whether a file was saved again after `snapshot` was taken.
    fn sync(&mut self, project: &ProjectLayout, snapshot: &Snapshot) -> Result<(Tree, bool)> {
        let mut torn = false;
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
            for entry in fs::read_dir(dir)? {
                let path = entry?.path();
                if path.is_dir() {
                    walk(&path, out)?;
                } else {
                    out.push(path);
                }
            }
            Ok(())
        }
        let real = project.module_dir().join("src");
        let copy = self.module().join("src");
        let mut files = Vec::new();
        walk(&real, &mut files)?;
        let mut current = HashMap::new();
        for file in &files {
            let hash = match snapshot.get(file) {
                Some(hash) => *hash,
                None => blake3::hash(&fs::read(file)?),
            };
            current.insert(file.clone(), hash);
            let rust = file.extension().is_some_and(|extension| extension == "rs");
            if rust
                && self
                    .summaries
                    .get(file)
                    .is_none_or(|(known, _)| *known != hash)
            {
                let summary = Summary::of(&String::from_utf8_lossy(&fs::read(file)?));
                self.summaries.insert(file.clone(), (hash, summary));
            }
        }
        let summaries = &self.summaries;
        let features = enabled(
            &fs::read_to_string(project.module_manifest())?,
            ProjectLayout::DEPLOY_FEATURES.trim_start_matches("--features="),
        );
        let tree = Tree::read(&real.join("lib.rs"), &features, &mut |file| {
            summaries.get(file).map(|(_, summary)| summary)
        });
        // Which imports open depends on the crate's macro names, so a new name redoes every file.
        let mut names: Vec<&String> = tree.macros.iter().collect();
        names.sort();
        let macros = blake3::hash(
            names
                .iter()
                .map(|name| format!("{name}\n"))
                .collect::<String>()
                .as_bytes(),
        );
        if self.macros != Some(macros) {
            self.mirrored.clear();
            self.macros = Some(macros);
        }
        for file in &files {
            let relative = file.strip_prefix(&real).unwrap_or(file);
            let target = copy.join(relative);
            if self.mirrored.get(file) == current.get(file) && target.is_file() {
                continue;
            }
            let bytes = fs::read(file)?;
            let read = blake3::hash(&bytes);
            // A save between the snapshot and this read: the copy would not be the source the
            // base is recorded as built from.
            torn |= read != current[file];
            let rust = file.extension().is_some_and(|extension| extension == "rs");
            let public = rust
                .then(|| String::from_utf8(bytes.clone()).ok())
                .flatten()
                .and_then(|text| public::public(&text, &tree.macros, &self.crates).ok());
            // The compiler reports a file that does not parse.
            write(
                &target,
                public.as_ref().map_or(&bytes, |text| text.as_bytes()),
            )?;
            self.mirrored.insert(file.clone(), read);
        }
        // The Module's build script reads every file under `src`.
        let mut copies = Vec::new();
        walk(&copy, &mut copies)?;
        for stale in copies {
            if !current.contains_key(&real.join(stale.strip_prefix(&copy).unwrap_or(&stale))) {
                fs::remove_file(stale)?;
            }
        }
        self.mirrored.retain(|file, _| current.contains_key(file));
        Ok((tree, torn))
    }

    /// Decides how the Module at `snapshot` is built.
    pub(super) fn plan(&self, project: &ProjectLayout, snapshot: &Snapshot) -> Plan {
        let Some(base) = &self.base else {
            return Plan::Whole(self.why.clone());
        };
        let real = project.module_dir().join("src");
        let shown = |path: &Path| {
            path.strip_prefix(&project.root)
                .unwrap_or(path)
                .display()
                .to_string()
        };
        let lookup = |module: &[String]| {
            base.tree
                .modules
                .get(module)
                .and_then(|file| fs::read_to_string(file).ok())
        };
        let mut files = Vec::new();
        let mut functions = 0;
        let changed = snapshot
            .iter()
            .filter(|(path, hash)| base.snapshot.get(*path) != Some(*hash))
            .map(|(path, _)| path)
            .chain(
                base.snapshot
                    .keys()
                    .filter(|path| !snapshot.contains_key(*path)),
            );
        for path in changed {
            let rust = path.extension().is_some_and(|extension| extension == "rs");
            let Some(relative) = path.strip_prefix(&real).ok().filter(|_| rust) else {
                return Plan::Whole(format!("{} changed", shown(path)));
            };
            // No `mod` the watcher followed names this file; something else may include it.
            let Some(unit) = base.tree.files.get(path) else {
                return Plan::Whole(format!("{} is in no module the watcher read", shown(path)));
            };
            if unit.test_only {
                continue;
            }
            if unit.gated {
                return Plan::Whole(format!(
                    "{} is behind a cfg the watcher cannot decide",
                    shown(path)
                ));
            }
            let texts = fs::read_to_string(self.module().join("src").join(relative))
                .ok()
                .zip(fs::read_to_string(path).ok());
            let Some((old, new)) = texts else {
                return Plan::Whole(format!("{} cannot be read", shown(path)));
            };
            let new = match public::public(&new, &base.tree.macros, &self.crates) {
                Ok(new) => new,
                // A whole build would say the same later, and leave no base for the edit that mends
                // the file.
                Err(error) => {
                    let at = error.span().start();
                    return Plan::Broken(format!(
                        "error: {error}\n  --> {}:{}:{}\nThis is checked before the build. `lyracore dev watch --whole` builds without the check.",
                        shown(path),
                        at.line,
                        at.column + 1
                    ));
                }
            };
            let name = format!("{PREFIX}{}", files.len());
            match delta::delta(&old, &new, &unit.module, &name, &lookup, &base.tree.macros) {
                delta::Outcome::Unchanged => {}
                delta::Outcome::Rebuild(why) => {
                    return Plan::Whole(format!("{}: {why}", shown(path)))
                }
                delta::Outcome::Patch {
                    text,
                    functions: patched,
                } => {
                    files.push((relative.to_owned(), text));
                    functions += patched;
                }
            }
        }
        if functions > LIMIT {
            return Plan::Whole(format!(
                "{functions} functions changed since the last whole build"
            ));
        }
        Plan::Patch { files, functions }
    }

    /// The build of the patch crate alone, or with `link` of the whole Module around it.
    fn cargo(&self, project: &ProjectLayout, link: bool) -> Result<CommandSpec> {
        let exe = std::env::current_exe()?;
        // Messages and panics then name the files the developer edits.
        let flag = toml(&format!(
            "--remap-path-prefix={HOT_DIR}/src/patch={}/src",
            ProjectLayout::MODULE_DIR
        ));
        let command = preflight::module_command(project, "cargo")
            .cwd(&self.source)
            .arg("rustc")
            .arg("--lib")
            .arg("-p")
            .arg(if link { "lyracore-top" } else { "lyracore-hot" })
            .arg("--target")
            .arg("wasm32-unknown-unknown")
            .arg("--profile")
            .arg("dev-reload")
            .arg(ProjectLayout::DEPLOY_FEATURES)
            .arg("--config")
            .arg(format!("target.wasm32-unknown-unknown.rustflags=[{flag}]"))
            .env("CARGO_TARGET_DIR", target_dir(project).to_string_lossy());
        if !link {
            return Ok(command);
        }
        Ok(command
            .arg("--")
            .arg("-Clink-arg=--strip-all")
            // The symbol table says where each function and static of the base is: which
            // functions are the Module's own, and what a patch built without the linker
            // refers to. `wasm.rs` drops it.
            .arg("-Clink-arg=--emit-relocs")
            // Each newly patched function adds entries to the function table. A table with no
            // maximum keeps its size out of the code that calls through it, so the Native Host
            // does not compile those callers again.
            .arg("-Clink-arg=--growable-table")
            .arg(format!("-Clinker={}", exe.display()))
            .arg("-Clinker-flavor=wasm-ld")
            .env(LINKER, self.lld.to_string_lossy()))
    }

    fn hot(&self, files: &[(PathBuf, String)]) -> Result<()> {
        let src = self.source.join(HOT_DIR).join("src");
        let _ = fs::remove_dir_all(src.join("patch"));
        let mut lib = HOT.to_owned();
        for (index, (relative, text)) in files.iter().enumerate() {
            write(&src.join("patch").join(relative), text.as_bytes())?;
            lib += &format!(
                "#[path = {}]\nmod hot_{index};\n",
                toml(&Path::new("patch").join(relative).to_string_lossy())
            );
        }
        write(&src.join("lib.rs"), lib.as_bytes())?;
        Ok(())
    }

    fn linked(&self, project: &ProjectLayout) -> Result<Vec<u8>> {
        Ok(fs::read(target_dir(project).join(
            "wasm32-unknown-unknown/dev-reload/lyracore_top.wasm",
        ))?)
    }

    /// Builds the patch crate alone. `Err` says why the whole Module must be built instead.
    fn patch(
        &mut self,
        project: &ProjectLayout,
        runner: &dyn ProcessRunner,
        files: &[(PathBuf, String)],
        functions: usize,
    ) -> std::result::Result<bool, Refused> {
        if self.base.is_none() {
            return Err(Refused::Patch("there is no base".into()));
        }
        let refused = |error: Error| match error {
            Error::SubprocessFailed { message, .. } if mistake(&message) => {
                Refused::Mistake(messages(&message).to_owned())
            }
            error => {
                let text = error.to_string();
                Refused::Patch(
                    text.lines()
                        .find(|line| line.starts_with("error"))
                        .unwrap_or("it does not compile")
                        .to_owned(),
                )
            }
        };
        let base = self.base.as_ref().expect("checked above");
        let compiled = || -> Result<Vec<u8>> {
            self.hot(files)?;
            runner.run_and_wait(&self.cargo(project, false)?)?;
            Ok(fs::read(target_dir(project).join(
                "wasm32-unknown-unknown/dev-reload/liblyracore_hot.rlib",
            ))?)
        };
        let library = compiled().map_err(refused)?;
        // The linker reads the whole base again, which takes longer than the compile did.
        if let Ok((live, count)) = mini::link(&library, &base.wasm, PREFIX) {
            if count == functions {
                self.live = Some(live);
                self.unlinked = true;
                return Ok(true);
            }
        }
        let linked = || -> Result<Vec<u8>> {
            runner.run_and_wait(&self.cargo(project, true)?)?;
            self.linked(project)
        };
        let bytes = linked().map_err(refused)?;
        let patched = || -> std::result::Result<(bool, Option<Vec<u8>>), String> {
            let module = wasm::Module::parse(&bytes)?;
            let pairs = module.pairs(PREFIX.as_bytes())?;
            if pairs.len() != functions {
                return Err(format!(
                    "{} of {functions} functions were compiled",
                    pairs.len()
                ));
            }
            let fits = module
                .layout()
                .iter()
                .skip(1)
                .map(|(start, _)| *start)
                .eq(base.layout.iter().copied());
            // What a patch cannot hold, the whole Module still can.
            let live = module.patch(&base.wasm, &pairs).ok();
            if live.is_none() {
                fs::write(wasm_path(project), module.whole(&base.wasm, &pairs)?)
                    .map_err(|error| error.to_string())?;
            }
            Ok((fits, live))
        };
        let (fits, live) = patched().map_err(Refused::Patch)?;
        self.live = live;
        self.unlinked = false;
        Ok(fits)
    }

    /// The last build as a patch for the Module the Native Host runs, when it was built as one.
    pub(super) fn live(&mut self) -> Option<Vec<u8>> {
        self.live.take()
    }

    /// Leaves the whole Module of the last build at the artifact path, after the Native Host
    /// refused it as a patch.
    pub(super) fn unpatched(
        &mut self,
        project: &ProjectLayout,
        runner: &dyn ProcessRunner,
    ) -> Result<()> {
        let whole = || -> std::result::Result<Vec<u8>, String> {
            if self.unlinked {
                self.cargo(project, true)
                    .and_then(|link| runner.run_and_wait(&link))
                    .map_err(|error| error.to_string())?;
            }
            let base = self.base.as_ref().ok_or("there is no base")?;
            let bytes = self.linked(project).map_err(|error| error.to_string())?;
            let module = wasm::Module::parse(&bytes)?;
            module.whole(&base.wasm, &module.pairs(PREFIX.as_bytes())?)
        };
        let whole = whole();
        self.unlinked = false;
        if whole.is_err() {
            // The next build is a whole one, which needs neither the patch nor this link.
            self.base = None;
            self.why = "the Native Host refused the last patch".into();
        }
        let whole = whole.map_err(|why| {
            Error::Process(format!("{why}\nThe next save builds the whole Module."))
        })?;
        Ok(fs::write(wasm_path(project), whole)?)
    }

    fn whole(
        &mut self,
        project: &ProjectLayout,
        runner: &dyn ProcessRunner,
        packages: &[PathBuf],
        snapshot: &Snapshot,
    ) -> Result<()> {
        self.base = None;
        self.candidate = None;
        self.live = None;
        self.unlinked = false;
        self.generation += 1;
        self.why = "the last whole build did not finish".into();
        self.generate(project, packages)?;
        let mut tries = 0;
        let tree = loop {
            let (tree, torn) = self.sync(project, snapshot)?;
            if !torn {
                break tree;
            }
            tries += 1;
            if tries == 3 {
                return Err(Error::Process(
                    "the Module source kept changing while it was copied".into(),
                ));
            }
        };
        self.hot(&[])?;
        // A WASM this cannot read is not a mistake in the Module.
        let unread = |why: String| {
            Error::Process(format!(
                "{why}. `lyracore dev watch --whole` builds without patches."
            ))
        };
        let (layout, wasm) = loop {
            runner.run_streaming(&self.cargo(project, true)?)?;
            let bytes = self.linked(project)?;
            let module = wasm::Module::parse(&bytes).map_err(unread)?;
            let layout = module.layout();
            let slack = match layout[..] {
                [(start, len), (next, _), ..] => next.saturating_sub(start + len),
                _ => EDGE,
            };
            if slack < SLACK && !self.padded {
                self.padded = true;
                self.generate(project, packages)?;
                continue;
            }
            let base = module.base(OWNER).map_err(unread)?;
            fs::write(
                wasm_path(project),
                module.whole(&base, &[]).map_err(unread)?,
            )?;
            break (
                layout.iter().skip(1).map(|(start, _)| *start).collect(),
                base,
            );
        };
        self.base = Some(Base {
            snapshot: snapshot.clone(),
            tree,
            layout,
            wasm,
        });
        self.candidate = Some((self.generation, digest(&[])));
        Ok(())
    }

    /// Leaves the Module for `snapshot` at the artifact path.
    pub(super) fn build(
        &mut self,
        project: &ProjectLayout,
        runner: &dyn ProcessRunner,
        packages: &[PathBuf],
        plan: Plan,
        snapshot: &Snapshot,
    ) -> Result<Built> {
        if let Plan::Broken(message) = plan {
            return Err(Error::Process(message));
        }
        if let Plan::Patch { files, functions } = plan {
            let digest = digest(&files);
            let wanted = (self.generation, digest);
            if self.installed == Some(wanted) {
                return Ok(Built::Same);
            }
            self.live = None;
            match self.patch(project, runner, &files, functions) {
                Ok(fits) => {
                    self.candidate = Some(wanted);
                    if !fits {
                        // Correct, but the Native Host compiles every function that reads moved data.
                        self.base = None;
                        self.why = "the patches outgrew the room the last whole build left".into();
                    }
                    return Ok(Built::Patched(functions));
                }
                // The base is as it was, so the edit that mends this is a patch too.
                Err(Refused::Mistake(messages)) => return Err(Error::Process(messages)),
                Err(Refused::Patch(why)) => {
                    println!("The changed functions do not build on their own ({why}). Building the whole Module...")
                }
            }
        }
        self.whole(project, runner, packages, snapshot)?;
        Ok(Built::Whole)
    }

    /// Records that the Native Host runs the artifact of the last build.
    pub(super) fn published(&mut self) {
        self.installed = self.candidate.take();
    }

    /// Forgets the base after a build that source edits overtook: its copy of the source may
    /// hold a file from the middle of those edits.
    pub(super) fn discard(&mut self, built: &Built) {
        if matches!(built, Built::Whole) {
            self.base = None;
            self.why = "the source changed during the last whole build".into();
        }
    }
}

fn digest(files: &[(PathBuf, String)]) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    for (path, text) in files {
        hasher.update(path.as_os_str().as_encoded_bytes());
        hasher.update(&[0]);
        hasher.update(text.as_bytes());
        hasher.update(&[0]);
    }
    hasher.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_error_the_whole_build_would_repeat_is_reported_from_the_patch() {
        let typed = "   Compiling lyracore-hot v0.0.0\nerror[E0308]: mismatched types\n --> module/src/chat.rs:45:5\nerror: could not compile `lyracore-hot` (lib) due to 1 previous error";
        assert!(mistake(typed));
        assert!(messages(typed).starts_with("error[E0308]"));
        for other in [
            "error[E0425]: cannot find function `helper` in this scope",
            "error[E0308]: mismatched types\nerror[E0433]: failed to resolve",
            "error: unreachable pattern",
            "error[E0599]: no method named `get` found\n  = help: items from traits can only be used if the trait is in scope",
            "error[E0599]: no method named `get` found\nnote: the method is private",
            "error: linking with `lyracore` failed",
            "",
        ] {
            assert!(!mistake(other), "{other}");
        }
    }

    #[test]
    fn a_build_turns_on_the_features_it_names_and_those_they_list() {
        let manifest = "[features]\nbase = []\ndebug_reducers = []\nfixture = [\n  # the reducers = \"too\"\n  'debug_reducers',\n  \"dep:x\",\n  \"serde/derive\",\n]\nunused = []\n\n[dependencies]\nx = \"1\"\n";
        let on = |wanted| {
            let mut on: Vec<_> = enabled(manifest, wanted).into_iter().collect();
            on.sort();
            on
        };
        assert_eq!(on("debug_reducers"), ["debug_reducers", "default"]);
        // An optional dependency is a feature of its own name.
        assert_eq!(
            on("fixture"),
            ["debug_reducers", "default", "fixture", "serde"]
        );
        let defaults = "[features]\ndefault = [\"base\"]\nbase = []\n";
        assert!(enabled(defaults, "debug_reducers").contains("base"));
    }

    #[test]
    fn a_manifest_is_read_by_section_and_array() {
        let manifest = "[package]\nname = \"m\"\n\n[lib]\ncrate-type = [\"cdylib\",\n  \"rlib\"]\n\n[features]\ndefault = []\ndebug_reducers = [\"a\"]\n\n[dependencies]\nlog = \"0.4\"\nwow-srp.workspace = true\n\n[target.'cfg(unix)'.dependencies]\nlibc = \"1\"\n";
        assert_eq!(features(manifest), ["default", "debug_reducers"]);
        let (start, open, close) = array(manifest, "crate-type").unwrap();
        assert_eq!(&manifest[start..open], "crate-type = ");
        assert_eq!(&manifest[open..=close], "[\"cdylib\",\n  \"rlib\"]");
        assert_eq!(sections(manifest, dependency), "[dependencies]\nlog = \"0.4\"\nwow-srp.workspace = true\n\n[target.'cfg(unix)'.dependencies]\nlibc = \"1\"\n");
    }
}
