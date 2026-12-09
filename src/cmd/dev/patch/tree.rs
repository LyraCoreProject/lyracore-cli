//! Finds the file and module path of every module in a crate, starting at its root file.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// One `mod` declaration.
pub struct Decl {
    name: String,
    path: Option<String>,
    test: bool,
    gated: bool,
    /// The declarations inside the braces of an inline module.
    inline: Option<Vec<Decl>>,
}

/// What one source file says about the shape of its crate.
#[derive(Default)]
pub struct Summary {
    mods: Vec<Decl>,
    macros: Vec<String>,
}

pub struct Unit {
    pub module: Vec<String>,
    pub test_only: bool,
    /// Under a `cfg` other than `test`, so only the compiler knows whether it is built.
    pub gated: bool,
}

#[derive(Default)]
pub struct Tree {
    pub files: HashMap<PathBuf, Unit>,
    pub modules: HashMap<Vec<String>, PathBuf>,
    /// Names of the crate's `macro_rules!` macros, which cannot be re-exported from it.
    pub macros: HashSet<String>,
}

fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .parse_args::<syn::Ident>()
                .is_ok_and(|ident| ident == "test")
    })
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
                test: test_only(&item.attrs),
                gated: !test_only(&item.attrs)
                    && item.attrs.iter().any(|attr| attr.path().is_ident("cfg")),
                inline: item.content.as_ref().map(|(_, items)| decls(items, macros)),
            }),
            _ => {}
        }
    }
    mods
}

impl Summary {
    /// A file that does not parse declares nothing here; the compiler reports it.
    pub fn of(text: &str) -> Self {
        let mut summary = Summary::default();
        if let Ok(file) = syn::parse_file(text) {
            summary.mods = decls(&file.items, &mut summary.macros);
        }
        summary
    }
}

impl Tree {
    /// `summary` gives the summary of a file, or `None` when the file cannot be read.
    pub fn read<'a>(root: &Path, summary: &mut dyn FnMut(&Path) -> Option<&'a Summary>) -> Self {
        let mut tree = Tree::default();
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
        // A file two modules name would have two module paths.
        let Some(found) = summary(file).filter(|_| !self.files.contains_key(file)) else {
            return;
        };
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
            let (test, gated) = (test || decl.test, gated || decl.gated);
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
