//! The frozen whole build owns the values and code a patch can name. Each patch
//! replaces every body changed since that build, including changes from earlier saves.
mod delta;
mod mini;
mod public;
mod redirect;
mod tree;

use super::*;
use std::collections::HashSet;
use tree::{Decl, Summary, Tree};

pub(super) enum Edit {
    Whole(String),
    Clear,
    Replace(PathBuf),
}

/// The number of a function is a constant in its code. A file gets its numbers in blocks, and the
/// table of the crate has room, so a new function changes the code of its own file only.
const FILE_SLOTS: u32 = 64;
const CRATE_SLOTS: u32 = 1 << 16;

struct Source {
    text: String,
    summary: Summary,
    slots: HashMap<usize, u32>,
    opened: Option<Opened>,
}

/// The development copy of one file, with what else than its own text decides it.
struct Opened {
    text: String,
    first: u32,
    gated: bool,
    functions: usize,
}

pub(super) struct Base {
    snapshot: Snapshot,
    /// None until the build is staged.
    pub(super) rules: Option<super::link::Rules>,
    tree: Tree,
    crates: Vec<String>,
    sources: HashMap<PathBuf, Source>,
}

impl Base {
    /// A file that did not change since the `last` build keeps its development copy.
    pub(super) fn prepare(
        project: &ProjectLayout,
        snapshot: &Snapshot,
        crates: &[String],
        last: Option<Self>,
    ) -> Result<Self> {
        let root = source::root(project);
        let copy = |path: &Path| root.join(path.strip_prefix(&project.root).unwrap());
        let mut sources = HashMap::new();
        let (mut known, known_macros, known_crates) = last.map_or_else(Default::default, |last| {
            (last.sources, last.tree.macros, last.crates)
        });
        let packages = package_roots(project, snapshot);
        for path in snapshot.keys().filter(|path| {
            (path.starts_with(project.module_sources())
                || packages
                    .iter()
                    .any(|(_, root)| path.starts_with(root.parent().unwrap())))
                && path.extension().is_some_and(|s| s == "rs")
                && path.is_file()
        }) {
            let text = fs::read_to_string(copy(path))?;
            let source = known.remove(path).filter(|source| source.text == text);
            let source = source.unwrap_or_else(|| Source {
                summary: Summary::of(&text),
                text,
                slots: HashMap::new(),
                opened: None,
            });
            sources.insert(path.clone(), source);
        }
        let features = enabled(
            &fs::read_to_string(copy(&project.module_manifest()))?,
            ProjectLayout::DEPLOY_FEATURES.trim_start_matches("--features="),
        );
        let lib = project.module_sources().join("lib.rs");
        let mut top = sources.get(&lib).map(|source| Summary::of(&source.text));
        // The build script writes these declarations, so they are in no source file.
        if let Some(top) = &mut top {
            top.mods.extend(
                packages
                    .iter()
                    .map(|(name, root)| Decl::at(name.clone(), root)),
            );
        }
        let tree = Tree::read(&lib, &features, &mut |path| {
            if path == lib {
                return top.as_ref();
            }
            sources.get(path).map(|source| &source.summary)
        });
        let same = known_macros == tree.macros && known_crates == crates;
        let mut next = 0u32;
        let mut count = 0;
        let mut total = 0;
        for path in snapshot.keys() {
            let Some(unit) = tree.files.get(path) else {
                continue;
            };
            if unit.test_only {
                continue;
            }
            let source = sources.get_mut(path).unwrap();
            let first = next;
            let opened = match source.opened.take() {
                Some(known) if same && known.first == first && known.gated == unit.gated => known,
                _ => {
                    let Ok(file) = syn::parse_file(&source.text) else {
                        continue;
                    };
                    let (mut edits, mut end, mut functions) = (Vec::new(), first, 0);
                    source.slots = if unit.gated {
                        HashMap::new()
                    } else {
                        delta::instrument(&file, &mut edits, &mut end, &mut functions)
                    };
                    Opened {
                        text: public::public(&source.text, &tree.macros, crates, &file, edits),
                        first,
                        gated: unit.gated,
                        functions,
                    }
                }
            };
            fs::write(copy(path), &opened.text)?;
            count += source.slots.len();
            total += opened.functions;
            next = (first + source.slots.len() as u32).next_multiple_of(FILE_SLOTS);
            source.opened = Some(opened);
        }
        let lib = root.join("module/src/lib.rs");
        let mut text = fs::read_to_string(&lib)?;
        text.push('\n');
        text.push_str(
            &include_str!("dispatch.rs.in")
                .replace("__SLOTS__", &next.next_multiple_of(CRATE_SLOTS).to_string())
                .replace("__CALLS__", &redirect::calls()),
        );
        fs::write(lib, text)?;
        println!("Prepared {count} of {total} function bodies for development reload.");
        Ok(Self {
            snapshot: snapshot.clone(),
            rules: None,
            crates: crates.to_vec(),
            sources,
            tree,
        })
    }

    fn changes(&self, project: &ProjectLayout, snapshot: &Snapshot) -> Result<mini::Plan> {
        let lookup = |module: &[String]| {
            self.tree
                .modules
                .get(module)
                .and_then(|path| self.sources.get(path))
                .map(|source| source.text.clone())
        };
        let changed = snapshot
            .iter()
            .filter(|(path, hash)| self.snapshot.get(*path) != Some(*hash))
            .map(|(path, _)| path)
            .chain(
                self.snapshot
                    .keys()
                    .filter(|path| !snapshot.contains_key(*path)),
            );
        let mut patch = mini::Patch::default();
        for path in changed {
            let shown = path.strip_prefix(&project.root).unwrap_or(path).display();
            let Some(unit) = self.tree.files.get(path) else {
                return Ok(mini::Plan::Whole(format!(
                    "{shown} changed outside a known Module file"
                )));
            };
            if unit.test_only {
                continue;
            }
            if unit.gated {
                return Ok(mini::Plan::Whole(format!(
                    "{shown} is behind an unknown cfg"
                )));
            }
            if !snapshot.contains_key(path) {
                return Ok(mini::Plan::Whole(format!("{shown} was removed")));
            }
            let current = fs::read_to_string(path)?;
            if blake3::hash(current.as_bytes()) != snapshot[path] {
                return Err(Error::Process(format!(
                    "{shown} changed during the snapshot"
                )));
            }
            let base = &self.sources[path];
            match delta::delta(
                &base.text,
                &current,
                &unit.module,
                "__lyra_lookup",
                &lookup,
                &self.tree.macros,
                &|at| base.slots.get(&at).copied(),
            ) {
                delta::Outcome::Broken(error) => {
                    return Err(Error::Process(format!("{shown}:{error}")))
                }
                delta::Outcome::Rebuild(why) => {
                    return Ok(mini::Plan::Whole(format!("{shown}: {why}")))
                }
                delta::Outcome::Unchanged => {}
                delta::Outcome::Patch { text, functions } => {
                    let first = base
                        .slots
                        .values()
                        .copied()
                        .min()
                        .expect("a replacement has a slot");
                    patch.files.push(mini::Change {
                        path: path.strip_prefix(&project.root).unwrap().to_owned(),
                        text,
                        first,
                        last: first + base.slots.len() as u32 - 1,
                    });
                    patch.functions += functions;
                }
            }
        }
        if patch.functions > 256 {
            return Ok(mini::Plan::Whole(format!(
                "{} changed functions exceed the limit of 256",
                patch.functions
            )));
        }
        Ok(mini::Plan::Patch(patch))
    }

    pub(super) fn build(
        &self,
        project: &ProjectLayout,
        snapshot: &Snapshot,
        runner: &dyn ProcessRunner,
    ) -> Result<Edit> {
        match self.changes(project, snapshot)? {
            mini::Plan::Whole(why) => Ok(Edit::Whole(why)),
            mini::Plan::Patch(patch) if patch.functions == 0 => {
                println!("Restoring the last whole build.");
                Ok(Edit::Clear)
            }
            mini::Plan::Patch(patch) => {
                println!("Building {} changed function(s)...", patch.functions);
                let dir = project.state_dir.join("dev-native-patch");
                crate::project::create_private_dir(&dir)?;
                let input = patch.write(&dir)?;
                let output = dir
                    .join("patch")
                    .with_extension(std::env::consts::DLL_EXTENSION);
                let rules = self.rules.as_ref().expect("a staged build");
                match rules.patch(project, runner, &input, &output) {
                    Ok(()) => Ok(Edit::Replace(output)),
                    Err(Error::SubprocessFailed { message, .. }) if mistake(&message) => {
                        Err(Error::Process(messages(&message).to_owned()))
                    }
                    Err(error) => Ok(Edit::Whole(format!(
                        "the patch could not be built: {}",
                        cause(&error)
                    ))),
                }
            }
        }
    }
}

/// The module name and the root file of every enabled Package with Rust, as `module/build.rs` finds
/// them.
fn package_roots(project: &ProjectLayout, snapshot: &Snapshot) -> Vec<(String, PathBuf)> {
    snapshot
        .keys()
        .filter_map(|path| {
            let inside = path.strip_prefix(project.packages_dir()).ok()?;
            let name = inside.parent()?.parent()?.to_str()?;
            (inside == Path::new(name).join("src/mod.rs") && !name.contains('/'))
                .then(|| (format!("pkg_{}", name.replace('-', "_")), path.clone()))
        })
        .collect()
}

/// The part of the compiler's output that starts with its first message.
fn messages(output: &str) -> &str {
    let first = |kind: &str| {
        let line = output.find(&format!("\n{kind}")).map(|at| at + 1);
        output.starts_with(kind).then_some(0).or(line)
    };
    &output[first("error").or_else(|| first("warning")).unwrap_or(0)..]
}

fn cause(error: &Error) -> String {
    let text = match error {
        Error::SubprocessFailed { message, .. } => messages(message).to_owned(),
        error => error.to_string(),
    };
    text.lines().next().unwrap_or_default().to_owned()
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

/// A missing import can be the fault of the generated crate. Check the whole build then.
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

/// A false negative would lose edits. Treat uncertain feature names as enabled.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, ProjectLayout) {
        let dir = tempfile::TempDir::new().unwrap();
        fs::write(dir.path().join("Cargo.toml"), "[workspace]").unwrap();
        let project = ProjectLayout::from_root(dir.path()).unwrap();
        project.ensure_dirs().unwrap();
        fs::create_dir_all(project.module_sources()).unwrap();
        fs::write(project.module_manifest(), "[features]\ndebug_reducers = []").unwrap();
        fs::write(
            project.module_sources().join("lib.rs"),
            "#[cfg(feature=\"debug_reducers\")] mod rules;",
        )
        .unwrap();
        (dir, project)
    }

    fn prepare(project: &ProjectLayout) -> Base {
        prepare_after(project, None)
    }

    fn prepare_after(project: &ProjectLayout, last: Option<Base>) -> Base {
        let before = snapshot(&project.root, &source_roots(project)).unwrap();
        source::freeze(project, &before, &[]).unwrap();
        Base::prepare(project, &before, &[], last).unwrap()
    }

    #[test]
    fn a_new_function_leaves_the_code_of_other_files_alone() {
        let (_dir, project) = fixture();
        let sources = project.module_sources();
        fs::write(sources.join("lib.rs"), "mod early;\nmod late;").unwrap();
        fs::write(sources.join("early.rs"), "fn a() {}").unwrap();
        fs::write(sources.join("late.rs"), "fn b() {}").unwrap();
        let frozen = |name| {
            prepare(&project);
            fs::read_to_string(source::root(&project).join("module/src").join(name)).unwrap()
        };
        let before = (frozen("lib.rs"), frozen("late.rs"));
        fs::write(sources.join("early.rs"), "fn a() {}\nfn new() {}").unwrap();
        assert!(frozen("early.rs").contains("lookup(1)"));
        assert_eq!((frozen("lib.rs"), frozen("late.rs")), before);
    }

    #[test]
    fn a_build_after_another_prepares_the_same_source_as_a_first_one() {
        let (_dir, project) = fixture();
        let sources = project.module_sources();
        fs::write(
            sources.join("late.rs"),
            "pub(crate) use own;\npub fn b() {}",
        )
        .unwrap();
        let mut last = None;
        let many = "fn a() {}\n".repeat(FILE_SLOTS as usize + 1);
        let with_macro = format!("macro_rules! own {{ () => {{}}; }}\n{many}");
        // Each step changes one thing that the copy of `late.rs` depends on, and never its text.
        for (cfg, early) in [
            ("", "fn a() {}"),
            ("", &*many),
            ("", &*with_macro),
            ("#[cfg(windows)]", &*with_macro),
        ] {
            fs::write(
                sources.join("lib.rs"),
                format!("mod early;\n{cfg}\nmod late;"),
            )
            .unwrap();
            fs::write(sources.join("early.rs"), early).unwrap();
            let seen = |last| {
                let base = prepare_after(&project, last);
                let copies = ["lib.rs", "early.rs", "late.rs"].map(|name| {
                    let copy = source::root(&project).join("module/src").join(name);
                    let slots = &base.sources[&sources.join(name)].slots;
                    (fs::read_to_string(copy).unwrap(), slots.clone())
                });
                (base, copies)
            };
            let (base, after_another) = seen(last.take());
            let (_, first) = seen(None);
            assert_eq!(after_another, first);
            last = Some(base);
        }
    }

    #[test]
    fn slots_follow_the_original_bodies_across_helpers_and_multibyte_edits() {
        let (_dir, project) = fixture();
        let rules = project.module_sources().join("rules.rs");
        let old = r#"// Ω
struct Unit { power:u32 }
impl Unit { fn hit(&mut self, (a,b):(u32,u32)) { self.power += a + b; } }
#[spacetimedb::reducer]
fn swing(ctx:&ReducerContext) { crate::fight(ctx, 2); }
fn free(_:u32) -> u32 { 3 }
"#;
        fs::write(&rules, old).unwrap();
        let base = prepare(&project);
        let opened =
            fs::read_to_string(source::root(&project).join("module/src/rules.rs")).unwrap();
        assert!(opened.contains("pub struct Unit { pub power:u32 }"));
        assert!(opened.contains("lookup(0)"));
        assert!(opened.contains("lookup(1)"));
        assert!(opened.contains("lookup(2)"));
        syn::parse_file(&opened).unwrap();
        assert_eq!(fs::read_to_string(&rules).unwrap(), old);
        let new = old
            .replace("a + b", "a * b + 9")
            .replace("ctx, 2", "ctx, twice(2)");
        fs::write(&rules, format!("fn twice(x:u32)->u32 {{ 2*x }}\n{new}")).unwrap();
        let after = snapshot(&project.root, &source_roots(&project)).unwrap();
        let mini::Plan::Patch(patch) = base.changes(&project, &after).unwrap() else {
            panic!("expected a patch")
        };
        assert_eq!(patch.functions, 2);
        let text = &patch.files[0].text;
        syn::parse_file(text).unwrap();
        assert!(text.contains("0 =>"));
        assert!(text.contains("1 =>"));
        assert!(!text.contains("2 =>"));
        assert!(text.contains("fn twice"));
        assert!(text.contains("::lyracore_module::fight"));
        let file = patch.write(&project.state_dir).unwrap();
        let entry = fs::read_to_string(file).unwrap();
        syn::parse_file(&entry).unwrap();
        assert!(entry.contains("0..=2 => changed_0::__lyra_lookup(slot)"));
    }

    #[test]
    fn a_body_in_a_package_is_a_patch() {
        let (_dir, project) = fixture();
        fs::write(project.module_sources().join("rules.rs"), "").unwrap();
        let package = project.packages_dir().join("two-words/src");
        fs::create_dir_all(&package).unwrap();
        fs::write(
            package.join("mod.rs"),
            "mod flee;\npub fn limit()->u32 { 15 }",
        )
        .unwrap();
        let flee = package.join("flee.rs");
        fs::write(
            &flee,
            "fn flees(health:u32)->bool { health < super::limit() }",
        )
        .unwrap();
        let base = prepare(&project);
        fs::write(
            &flee,
            "fn flees(health:u32)->bool { health < 2 * super::limit() }",
        )
        .unwrap();
        let after = snapshot(&project.root, &source_roots(&project)).unwrap();
        let mini::Plan::Patch(patch) = base.changes(&project, &after).unwrap() else {
            panic!("expected a patch")
        };
        assert_eq!(patch.functions, 1);
        let change = &patch.files[0];
        assert_eq!(change.path, Path::new("packages/two-words/src/flee.rs"));
        assert!(
            change
                .text
                .contains("::lyracore_module::pkg_two_words::flee::flees"),
            "{}",
            change.text
        );
    }

    #[test]
    fn a_type_error_is_the_answer_and_a_missing_name_builds_whole() {
        let output = |code: &str| {
            format!(
                "warning: unused\n --> a.rs\nerror[{code}]: no\n --> a.rs:5:1\n\nerror: aborting due to 1 previous error\n"
            )
        };
        assert!(mistake(&output("E0308")));
        assert!(messages(&output("E0308")).starts_with("error[E0308]: no\n --> a.rs"));
        assert!(!mistake(&output("E0425")));
        let failed = Error::SubprocessFailed {
            command: "rustc".into(),
            code: 1,
            message: output("E0425"),
        };
        assert_eq!(cause(&failed), "error[E0425]: no");
    }

    #[test]
    fn syntax_errors_keep_the_base_for_the_next_save() {
        let (_dir, project) = fixture();
        let file = project.module_sources().join("rules.rs");
        fs::write(&file, "fn hit()->u32 { 1 }").unwrap();
        let base = prepare(&project);
        let changes = || {
            base.changes(
                &project,
                &snapshot(&project.root, &source_roots(&project)).unwrap(),
            )
        };
        fs::write(&file, "fn hit()->u32 {").unwrap();
        assert!(changes().err().unwrap().to_string().contains("rules.rs:1:"));
        fs::write(&file, "fn hit()->u32 { 2 }").unwrap();
        assert!(matches!(changes(),Ok(mini::Plan::Patch(patch)) if patch.functions==1));
    }
}
