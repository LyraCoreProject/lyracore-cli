//! The compiler builds independent function bodies behind a small C interface.
//! A body that needs other Module code goes through the normal whole build.
use super::*;
use quote::ToTokens;
use sha2::{Digest, Sha256};
use std::ops::Range;
use syn::{FnArg, Item, ItemFn, Pat, ReturnType};

const DISPATCH: &str = include_str!("dispatch.rs.in");

pub(super) enum Edit {
    Whole,
    Clear,
    Replace(PathBuf),
}

pub(super) struct Base {
    snapshot: Snapshot,
    sources: BTreeMap<PathBuf, (u32, String)>,
}

struct Rule {
    slot: u32,
    body: Range<usize>,
    hook: String,
    adapter: String,
}

fn integer(ty: &str) -> bool {
    matches!(
        ty,
        "u8" | "u16" | "u32" | "u64" | "usize" | "i8" | "i16" | "i32" | "i64" | "isize"
    )
}

fn rule(item: &ItemFn, slot: u32) -> Option<Rule> {
    let sig = &item.sig;
    if sig.asyncness.is_some()
        || sig.abi.is_some()
        || sig.constness.is_some()
        || sig.unsafety.is_some()
        || sig.variadic.is_some()
        || !sig.generics.params.is_empty()
        || sig.generics.where_clause.is_some()
        || item.attrs.iter().any(|a| !a.path().is_ident("doc"))
    {
        return None;
    }
    let mut words = Vec::new();
    let mut arguments = Vec::new();
    for input in &sig.inputs {
        let FnArg::Typed(input) = input else {
            return None;
        };
        let Pat::Ident(pattern) = &*input.pat else {
            return None;
        };
        if pattern.by_ref.is_some() || pattern.subpat.is_some() || !input.attrs.is_empty() {
            return None;
        }
        let name = &pattern.ident;
        let index = words.len();
        let ty = input.ty.to_token_stream().to_string();
        let arg = match ty.as_str() {
            "& str" => {
                words.push(format!("{name}.as_ptr() as u64"));
                words.push(format!("{name}.len() as u64"));
                format!("unsafe {{ std::str::from_utf8_unchecked(std::slice::from_raw_parts(*args.add({index}) as *const u8, *args.add({}) as usize)) }}",index+1)
            }
            "bool" => {
                words.push(format!("{name} as u64"));
                format!("unsafe {{ *args.add({index}) != 0 }}")
            }
            _ if integer(&ty) => {
                words.push(format!("{name} as u64"));
                format!("unsafe {{ *args.add({index}) as {ty} }}")
            }
            _ => return None,
        };
        arguments.push(arg);
    }
    let ReturnType::Type(_, ty) = &sig.output else {
        return None;
    };
    let ty = ty.to_token_stream().to_string();
    let (convert, output) = match ty.as_str() {
        "String" => (
            "__text.unwrap()".into(),
            "emit(context, value.as_ptr(), value.len());",
        ),
        "Option < String >" => (
            "__text".into(),
            "if let Some(s) = value { emit(context, s.as_ptr(), s.len()); }",
        ),
        "bool" => ("__number != 0".into(), "unsafe { *out = value as u64; }"),
        _ if integer(&ty) => (
            format!("__number as {ty}"),
            "unsafe { *out = value as u64; }",
        ),
        _ => return None,
    };
    let hook = format!(
        "if let Some(__rule) = crate::__lyra_live::lookup({slot}) {{
        let (__number,__text) = crate::__lyra_live::call(__rule,&[{}]); return {convert}; }}",
        words.join(",")
    );
    let adapter = format!(
        r#"
        pub unsafe extern "C" fn run(args:*const u64,out:*mut u64,context:*mut (),emit:extern "C" fn(*mut (),*const u8,usize))->bool {{
            std::panic::catch_unwind(|| {{
                let value = {}({});
                {output}
            }}).is_ok()
        }}"#,
        sig.ident,
        arguments.join(",")
    );
    let body = item.block.brace_token.span.join().byte_range();
    Some(Rule {
        slot,
        body,
        hook,
        adapter,
    })
}

fn parse(text: &str, start: u32) -> Option<(syn::File, Vec<Rule>)> {
    let file = syn::parse_file(text).ok()?;
    let mut rules = Vec::new();
    for item in &file.items {
        if let Item::Fn(function) = item {
            if let Some(rule) = rule(function, start + rules.len() as u32) {
                if !text.get(rule.body.clone())?.starts_with('{') {
                    return None;
                }
                rules.push(rule);
            }
        }
    }
    Some((file, rules))
}

impl Base {
    pub(super) fn prepare(project: &ProjectLayout, snapshot: &Snapshot) -> Result<Self> {
        let root = source::root(project);
        let mut sources = BTreeMap::new();
        let mut slot = 0;
        for path in snapshot.keys().filter(|path| {
            path.starts_with(project.module_sources())
                && path.extension().is_some_and(|s| s == "rs")
                && path.is_file()
        }) {
            let copy = root.join(path.strip_prefix(&project.root).unwrap());
            let text = fs::read_to_string(&copy)?;
            let Some((_, rules)) = parse(&text, slot) else {
                continue;
            };
            if rules.is_empty() {
                continue;
            }
            let mut instrumented = text.clone();
            for rule in rules.iter().rev() {
                instrumented.insert_str(rule.body.start + 1, &rule.hook);
            }
            fs::write(copy, instrumented)?;
            sources.insert(path.clone(), (slot, text));
            slot += rules.len() as u32;
        }
        let lib = root.join("module/src/lib.rs");
        let mut text = fs::read_to_string(&lib)?;
        text.push('\n');
        text.push_str(DISPATCH);
        fs::write(lib, text)?;
        println!("Prepared {slot} function bodies for development reload.");
        Ok(Self {
            snapshot: snapshot.clone(),
            sources,
        })
    }

    fn changed(&self, snapshot: &Snapshot) -> Option<Vec<(u32, String)>> {
        if self.snapshot.keys().ne(snapshot.keys()) {
            return None;
        }
        let mut edits = Vec::new();
        for (path, hash) in snapshot {
            if self.snapshot.get(path) == Some(hash) {
                continue;
            }
            let (start, original) = self.sources.get(path)?;
            let current = fs::read_to_string(path).ok()?;
            if blake3::hash(current.as_bytes()) != *hash {
                return None;
            }
            edits.extend(changes(original, &current, *start)?);
            if edits.len() > 256 {
                return None;
            }
        }
        Some(edits)
    }

    pub(super) fn build(
        &self,
        project: &ProjectLayout,
        snapshot: &Snapshot,
        program: &str,
        runner: &dyn ProcessRunner,
    ) -> Result<Edit> {
        let Some(changes) = self.changed(snapshot) else {
            return Ok(Edit::Whole);
        };
        if changes.is_empty() {
            println!("Restoring the last whole build.");
            return Ok(Edit::Clear);
        }
        println!("Building {} changed function(s)...", changes.len());
        let dir = project.state_dir.join("dev-native-patch");
        crate::project::create_private_dir(&dir)?;
        let input = dir.join("lib.rs");
        let output = dir
            .join("patch")
            .with_extension(std::env::consts::DLL_EXTENSION);
        fs::write(&input, library(program, &changes))?;
        let command = preflight::module_command(project, "rustc")
            .arg("--edition=2021")
            .arg("--crate-type=cdylib")
            .arg("-Cstrip=symbols")
            .arg("-Cpanic=unwind")
            .arg(input.to_string_lossy())
            .arg("-o")
            .arg(output.to_string_lossy());
        if runner.run_and_wait(&command).is_err() {
            println!("The edited body needs the Module. Checking the whole build.");
            return Ok(Edit::Whole);
        }
        Ok(Edit::Replace(output))
    }
}

// State and location-sensitive macros belong to the original crate.
fn needs_crate(tokens: proc_macro2::TokenStream) -> bool {
    tokens.into_iter().any(|token| match token {
        proc_macro2::TokenTree::Group(group) => needs_crate(group.stream()),
        proc_macro2::TokenTree::Ident(name) => matches!(
            name.to_string().as_str(),
            "static"
                | "unsafe"
                | "thread_local"
                | "macro_rules"
                | "cfg"
                | "cfg_attr"
                | "env"
                | "option_env"
                | "include"
                | "include_str"
                | "include_bytes"
                | "module_path"
                | "line"
                | "file"
                | "column"
                | "super"
                | "crate"
        ),
        _ => false,
    })
}

fn changes(old: &str, new: &str, start: u32) -> Option<Vec<(u32, String)>> {
    let (_, before) = parse(old, start)?;
    let (file, after) = parse(new, start)?;
    if before.len() != after.len() {
        return None;
    }
    let (mut left, mut right) = (0, 0);
    let mut changed = Vec::new();
    for (a, b) in before.iter().zip(&after) {
        if old.get(left..a.body.start)? != new.get(right..b.body.start)? {
            return None;
        }
        left = a.body.end;
        right = b.body.end;
        let body = new.get(b.body.clone())?;
        if old.get(a.body.clone())? == body {
            continue;
        }
        let function = file.items.iter().find_map(|item| match item {
            Item::Fn(f) if f.block.brace_token.span.join().byte_range() == b.body => Some(f),
            _ => None,
        })?;
        if needs_crate(function.block.to_token_stream())
            || needs_crate(old.get(a.body.clone())?.parse().ok()?)
        {
            return None;
        }
        let mut code = String::new();
        for item in &file.items {
            if let Item::Const(c) = item {
                if c.attrs.is_empty()
                    && integer(&c.ty.to_token_stream().to_string())
                    && body.contains(&c.ident.to_string())
                {
                    code.push_str(&c.to_token_stream().to_string());
                }
            }
        }
        code.push_str(&function.to_token_stream().to_string());
        code.push_str(&b.adapter);
        changed.push((b.slot, code));
    }
    (old.get(left..)? == new.get(right..)?).then_some(changed)
}

fn library(program: &str, changes: &[(u32, String)]) -> String {
    let base: [u8; 32] = Sha256::digest(program.as_bytes()).into();
    let mut text = format!("#![allow(unused)]\n#[unsafe(no_mangle)] pub static lyracore_base_v1: [u8;32] = {base:?};\n");
    for (slot, body) in changes {
        text.push_str(&format!("mod slot{slot} {{ {body} }}\n"));
    }
    text.push_str("#[unsafe(no_mangle)] pub extern \"C\" fn lyracore_lookup_v1(slot:u32)->*const () { match slot {\n");
    for (slot, _) in changes {
        text.push_str(&format!("{slot}=>slot{slot}::run as *const (),\n"));
    }
    text.push_str("_=>std::ptr::null(), } }");
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_is_stable_across_unicode_and_an_edit_to_an_earlier_body() {
        let old =
            "// Ω\nfn a(i:u32)->u32 { i }\nfn b(msg:&str)->Option<String> { Some(msg.into()) }";
        let new = old
            .replace("{ i }", "{ i + 7 }")
            .replace("Some(msg.into())", "None");
        let edits = changes(old, &new, 2).unwrap();
        assert_eq!(
            edits.iter().map(|(slot, _)| *slot).collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert_eq!(changes(old, old, 2).unwrap().len(), 0);
        let patch = library("program", &edits);
        syn::parse_file(&patch).unwrap();
        assert!(patch.contains("from_utf8_unchecked"));
        assert!(patch.contains("catch_unwind"));
    }

    #[test]
    fn non_body_edits_and_unsupported_signatures_require_a_whole_build() {
        let base = "fn hit(x:u32)->u32 { x }";
        for changed in [
            base.replace("u32", "i32"),
            format!("{base}\nstruct Added;"),
            format!("#[inline]\n{base}"),
        ] {
            assert!(changes(base, &changed, 0).is_none());
        }
        for old in [
            "fn generic<T>(x:T)->T { x }",
            "fn f(x:&Player)->u32 { x.health }",
            "#[inline] fn i(x:u32)->u32 { x }",
        ] {
            assert!(changes(old, &old.replace("{ x", "{ 1 + x"), 0).is_none());
        }
    }
}
