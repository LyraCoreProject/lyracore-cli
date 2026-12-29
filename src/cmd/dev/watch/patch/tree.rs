//! Finds the file and module path of every module in a crate, starting at its root file.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// One `mod` declaration.
pub struct Decl {
    name: String,
    path: Option<String>,
    /// The `cfg` attributes on the module.
    cfgs: Vec<Cfg>,
    /// The declarations inside the braces of an inline module.
    inline: Option<Vec<Decl>>,
}

/// What one source file says about the shape of its crate.
#[derive(Default)]
pub struct Summary {
    /// The `#![cfg]` attributes of the file.
    cfgs: Vec<Cfg>,
    pub mods: Vec<Decl>,
    macros: Vec<String>,
}

pub struct Unit {
    pub module: Vec<String>,
    /// Under a `cfg` that does not hold in a development build, such as `test`.
    pub test_only: bool,
    /// Under a `cfg` the watcher cannot decide, so only the compiler knows whether it is built.
    pub gated: bool,
}

/// A `cfg` predicate, as far as the watcher can decide one.
#[derive(Debug, PartialEq)]
enum Cfg {
    Test,
    Feature(String),
    All(Vec<Cfg>),
    Any(Vec<Cfg>),
    Not(Box<Cfg>),
    /// Anything else, such as a target or a `--cfg` of the build script.
    Other,
}

impl Cfg {
    fn of(meta: &syn::Meta) -> Self {
        let inner = |list: &syn::MetaList| {
            list.parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
            .map(|metas| metas.iter().map(Cfg::of).collect::<Vec<_>>())
        };
        match meta {
            syn::Meta::Path(path) if path.is_ident("test") => Cfg::Test,
            syn::Meta::NameValue(pair) if pair.path.is_ident("feature") => match &pair.value {
                syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(name),
                    ..
                }) => Cfg::Feature(name.value()),
                _ => Cfg::Other,
            },
            syn::Meta::List(list) => match (list.path.get_ident(), inner(list)) {
                (Some(name), Ok(inner)) if name == "all" => Cfg::All(inner),
                (Some(name), Ok(inner)) if name == "any" => Cfg::Any(inner),
                (Some(name), Ok(mut inner)) if name == "not" && inner.len() == 1 => {
                    Cfg::Not(Box::new(inner.remove(0)))
                }
                _ => Cfg::Other,
            },
            _ => Cfg::Other,
        }
    }

    /// Whether the predicate holds in a development build with `features`, when that is known.
    fn holds(&self, features: &HashSet<String>) -> Option<bool> {
        match self {
            Cfg::Test => Some(false),
            Cfg::Feature(name) => Some(features.contains(name)),
            Cfg::Not(inner) => inner.holds(features).map(|holds| !holds),
            // One false part decides `all`, and one true part `any`, whatever the others are.
            Cfg::All(parts) => {
                let parts: Vec<_> = parts.iter().map(|part| part.holds(features)).collect();
                if parts.contains(&Some(false)) {
                    Some(false)
                } else {
                    parts.iter().all(Option::is_some).then_some(true)
                }
            }
            Cfg::Any(parts) => {
                let parts: Vec<_> = parts.iter().map(|part| part.holds(features)).collect();
                if parts.contains(&Some(true)) {
                    Some(true)
                } else {
                    parts.iter().all(Option::is_some).then_some(false)
                }
            }
            Cfg::Other => None,
        }
    }
}

#[derive(Default)]
pub struct Tree {
    pub files: HashMap<PathBuf, Unit>,
    pub modules: HashMap<Vec<String>, PathBuf>,
    /// Names of the crate's `macro_rules!` macros, which cannot be re-exported from it.
    pub macros: HashSet<String>,
    features: HashSet<String>,
}

fn cfgs(attrs: &[syn::Attribute]) -> Vec<Cfg> {
    attrs
        .iter()
        .filter(|attr| attr.path().is_ident("cfg"))
        .map(|attr| {
            attr.parse_args::<syn::Meta>()
                .map_or(Cfg::Other, |meta| Cfg::of(&meta))
        })
        .collect()
}

fn path_of(attrs: &[syn::Attribute]) -> Option<String> {
    attrs
        .iter()
        .find(|attr| attr.path().is_ident("path"))
        .and_then(|attr| match &attr.meta {
            syn::Meta::NameValue(pair) => match &pair.value {
                syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(text),
                    ..
                }) => Some(text.value()),
                _ => None,
            },
            _ => None,
        })
}

fn decls(items: &[syn::Item], macros: &mut Vec<String>) -> Vec<Decl> {
    let mut mods = Vec::new();
    for item in items {
        match item {
            syn::Item::Macro(item) => macros.extend(item.ident.as_ref().map(ToString::to_string)),
            syn::Item::Mod(item) => mods.push(Decl {
                name: item.ident.to_string(),
                path: path_of(&item.attrs),
                cfgs: cfgs(&item.attrs),
                inline: item.content.as_ref().map(|(_, items)| decls(items, macros)),
            }),
            _ => {}
        }
    }
    mods
}

impl Decl {
    /// A module whose file is at `path`.
    pub fn at(name: String, path: &Path) -> Self {
        Decl {
            name,
            path: Some(path.to_string_lossy().into_owned()),
            cfgs: Vec::new(),
            inline: None,
        }
    }
}

impl Summary {
    /// A file that does not parse declares nothing here; the compiler reports it.
    pub fn of(text: &str) -> Self {
        let mut summary = Summary::default();
        if let Ok(file) = syn::parse_file(text) {
            summary.cfgs = cfgs(&file.attrs);
            summary.mods = decls(&file.items, &mut summary.macros);
        }
        summary
    }
}

impl Tree {
    /// `summary` gives the summary of a file, or `None` when the file cannot be read.
    /// `features` are the crate features the development build turns on.
    pub fn read<'a>(
        root: &Path,
        features: &HashSet<String>,
        summary: &mut dyn FnMut(&Path) -> Option<&'a Summary>,
    ) -> Self {
        let mut tree = Tree {
            features: features.clone(),
            ..Tree::default()
        };
        let dir = root.parent().unwrap_or(Path::new("")).to_owned();
        tree.file(root, &dir, Vec::new(), false, false, summary);
        tree
    }

    fn file<'a>(
        &mut self,
        file: &Path,
        children: &Path,
        module: Vec<String>,
        test: bool,
        gated: bool,
        summary: &mut dyn FnMut(&Path) -> Option<&'a Summary>,
    ) {
        let Some(found) = summary(file) else {
            return;
        };
        let (test, gated) = self.under(&found.cfgs, test, gated);
        match self.files.get_mut(file) {
            // Two declarations may share one file. Revisit its children only when the cfg changes.
            Some(known) => {
                let (test, gated) = (test && known.test_only, gated || known.gated);
                if (test, gated) == (known.test_only, known.gated) {
                    return;
                }
                (known.test_only, known.gated) = (test, gated);
                let module = known.module.clone();
                self.decls(&found.mods, file, children, &module, test, gated, summary);
            }
            None => {
                self.files.insert(
                    file.to_owned(),
                    Unit {
                        module: module.clone(),
                        test_only: test,
                        gated,
                    },
                );
                self.modules.insert(module.clone(), file.to_owned());
                self.macros.extend(found.macros.iter().cloned());
                self.decls(&found.mods, file, children, &module, test, gated, summary);
            }
        }
    }

    /// Whether what `cfgs` are on is left out of the build, or may be, given that for what is
    /// around it.
    fn under(&self, cfgs: &[Cfg], test: bool, gated: bool) -> (bool, bool) {
        let holds: Vec<_> = cfgs.iter().map(|cfg| cfg.holds(&self.features)).collect();
        (
            test || holds.contains(&Some(false)),
            gated || holds.contains(&None),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn decls<'a>(
        &mut self,
        mods: &[Decl],
        file: &Path,
        children: &Path,
        module: &[String],
        test: bool,
        gated: bool,
        summary: &mut dyn FnMut(&Path) -> Option<&'a Summary>,
    ) {
        for decl in mods {
            let (test, gated) = self.under(&decl.cfgs, test, gated);
            let mut path = module.to_vec();
            path.push(decl.name.clone());
            match (&decl.inline, &decl.path) {
                (Some(inner), _) => {
                    self.decls(
                        inner,
                        file,
                        &children.join(&decl.name),
                        &path,
                        test,
                        gated,
                        summary,
                    );
                }
                (None, Some(given)) => {
                    let found = file.parent().unwrap_or(Path::new("")).join(given);
                    let dir = found.parent().unwrap_or(Path::new("")).to_owned();
                    self.file(&found, &dir, path, test, gated, summary);
                }
                (None, None) => {
                    let flat = children.join(format!("{}.rs", decl.name));
                    let nested = children.join(&decl.name).join("mod.rs");
                    let found = if flat.exists() { flat } else { nested };
                    self.file(
                        &found,
                        &children.join(&decl.name),
                        path,
                        test,
                        gated,
                        summary,
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn features(names: &[&str]) -> HashSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn holds(cfg: &str, on: &[&str]) -> Option<bool> {
        Cfg::of(&syn::parse_str(cfg).unwrap()).holds(&features(on))
    }

    #[test]
    fn a_cfg_of_features_and_test_is_decided_and_any_other_is_not() {
        assert_eq!(holds("test", &[]), Some(false));
        assert_eq!(holds("feature = \"debug\"", &["debug"]), Some(true));
        assert_eq!(holds("feature = \"debug\"", &[]), Some(false));
        assert_eq!(holds("not(feature = \"debug\")", &["debug"]), Some(false));
        assert_eq!(holds("target_arch = \"wasm32\"", &[]), None);
        // A part that decides the whole does so next to one the watcher cannot decide.
        assert_eq!(
            holds("all(has_packages, feature = \"debug\")", &[]),
            Some(false)
        );
        assert_eq!(
            holds("all(has_packages, feature = \"debug\")", &["debug"]),
            None
        );
        assert_eq!(
            holds("any(has_packages, feature = \"debug\")", &["debug"]),
            Some(true)
        );
        assert_eq!(holds("any(test, feature = \"debug\")", &[]), Some(false));
    }

    /// The tree of `files`, each a path under the crate and its text, built with `on`.
    fn tree(files: &[(&str, &str)], on: &[&str]) -> (tempfile::TempDir, Tree) {
        let dir = tempfile::tempdir().unwrap();
        let mut summaries = HashMap::new();
        for (file, text) in files {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            summaries.insert(path, Summary::of(text));
        }
        let lib = dir.path().join("lib.rs");
        let tree = Tree::read(&lib, &features(on), &mut |file| summaries.get(file));
        (dir, tree)
    }

    /// Whether the file is left out of the build, and whether only the compiler knows.
    fn unit(dir: &tempfile::TempDir, tree: &Tree, file: &str) -> (bool, bool) {
        let unit = &tree.files[&dir.path().join(file)];
        (unit.test_only, unit.gated)
    }

    #[test]
    fn a_file_under_a_feature_the_build_turns_on_is_an_ordinary_file() {
        let lib = "#[cfg(feature = \"debug\")] mod debug;\n\
            #[cfg(feature = \"fixture\")] mod fixture;\n\
            #[cfg(test)] mod checks;\n\
            #[cfg(target_arch = \"wasm32\")] mod host;\n\
            mod plain;\n";
        let files = [
            ("lib.rs", lib),
            ("debug.rs", "mod inner;"),
            ("debug/inner.rs", ""),
            ("fixture.rs", "mod inner;"),
            ("fixture/inner.rs", ""),
            ("checks.rs", ""),
            ("host.rs", ""),
            ("plain.rs", ""),
        ];
        let (dir, tree) = tree(&files, &["debug"]);
        let unit = |file| unit(&dir, &tree, file);
        assert_eq!(unit("plain.rs"), (false, false));
        assert_eq!(unit("debug.rs"), (false, false));
        assert_eq!(unit("debug/inner.rs"), (false, false));
        // Not built: an edit there changes nothing the Module runs.
        assert_eq!(unit("fixture.rs"), (true, false));
        assert_eq!(unit("fixture/inner.rs"), (true, false));
        assert_eq!(unit("checks.rs"), (true, false));
        // Only the compiler knows.
        assert_eq!(unit("host.rs"), (false, true));
    }

    #[test]
    fn a_file_two_modules_name_is_built_when_either_is() {
        let lib = "#[cfg(not(feature = \"debug\"))] mod reducers;\n\
            #[cfg(feature = \"debug\")] pub mod reducers;\n";
        let files = [
            ("lib.rs", lib),
            ("reducers.rs", "mod inner;"),
            ("reducers/inner.rs", ""),
        ];
        let (dir, tree) = tree(&files, &["debug"]);
        assert_eq!(unit(&dir, &tree, "reducers.rs"), (false, false));
        assert_eq!(unit(&dir, &tree, "reducers/inner.rs"), (false, false));
    }

    #[test]
    fn a_cfg_at_the_top_of_a_file_gates_the_file() {
        let files = [
            ("lib.rs", "mod on;\nmod off;\nmod host;\n"),
            ("on.rs", "#![cfg(feature = \"debug\")]\n"),
            ("off.rs", "#![cfg(feature = \"fixture\")]\nmod inner;\n"),
            ("off/inner.rs", ""),
            ("host.rs", "#![cfg(target_arch = \"wasm32\")]\n"),
        ];
        let (dir, tree) = tree(&files, &["debug"]);
        let unit = |file| unit(&dir, &tree, file);
        assert_eq!(unit("on.rs"), (false, false));
        assert_eq!(unit("off.rs"), (true, false));
        assert_eq!(unit("off/inner.rs"), (true, false));
        assert_eq!(unit("host.rs"), (false, true));
    }
}
