//! Compares a source file with the copy the base was built from. When only function bodies
//! differ, writes those functions as a module for the patch crate.
use super::public::{apply, Edit, Offsets};
use super::redirect;
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::ToTokens;

pub enum Outcome {
    Unchanged,
    Patch { text: String, functions: usize },
    Rebuild(String),
    Broken(String),
}

const BASE: &str = "::lyracore_module";

/// The current source of a module, by its path.
pub type Lookup<'a> = &'a dyn Fn(&[String]) -> Option<String>;

struct Scope<'a> {
    offsets: &'a Offsets,
    /// The module the source belongs to.
    module: &'a [String],
    /// How many helper modules deep the rewritten text sits below the patch module.
    depth: usize,
    this: bool,
    own: Option<&'a str>,
}

impl Scope<'_> {
    /// The path, from the rewritten text, to what the ancestor `levels` up sees of itself.
    fn up(&self, levels: usize) -> String {
        match (levels, self.depth) {
            (0, _) => "self".into(),
            (levels, 0) => format!("self::__up{levels}"),
            (levels, depth) => format!("super::__up{}", depth + levels),
        }
    }
}

fn absolute(module: &[String]) -> String {
    module
        .iter()
        .fold(BASE.to_owned(), |path, part| path + "::" + part)
}

fn punct(token: Option<&TokenTree>, wanted: char) -> bool {
    matches!(token, Some(TokenTree::Punct(found)) if found.as_char() == wanted)
}

fn colons(tokens: &[TokenTree], at: usize) -> bool {
    punct(tokens.get(at), ':') && punct(tokens.get(at + 1), ':')
}

fn after_colons(tokens: &[TokenTree], at: usize) -> bool {
    at >= 2 && colons(tokens, at - 2)
}

/// `use a::b::{self, c}` binds the name `b`, which the helper module in its place does not have.
fn named_self(
    tokens: &[TokenTree],
    path_end: usize,
    name: &str,
    scope: &Scope,
    edits: &mut Vec<Edit>,
) {
    let Some(TokenTree::Group(group)) = tokens.get(path_end + 3) else {
        return;
    };
    let inner: Vec<TokenTree> = group.stream().into_iter().collect();
    for (at, token) in inner.iter().enumerate() {
        let alone = (at == 0 || punct(inner.get(at - 1), ','))
            && (at + 1 == inner.len() || punct(inner.get(at + 1), ','));
        if alone && matches!(token, TokenTree::Ident(ident) if ident == "self") {
            let end = scope.offsets.range(token.span()).1;
            edits.push(Edit {
                start: end,
                end,
                text: format!(" as {name}"),
            });
        }
    }
}

/// Collects the edits that make paths and `self` mean the same thing outside their crate and impl.
fn rewrite(stream: TokenStream, scope: &Scope, edits: &mut Vec<Edit>) -> Result<(), String> {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut at = 0;
    while at < tokens.len() {
        match &tokens[at] {
            TokenTree::Group(group) => rewrite(group.stream(), scope, edits)?,
            TokenTree::Ident(ident) => {
                let (start, end) = scope.offsets.range(ident.span());
                if ident == "crate" && !after_colons(&tokens, at) {
                    // `$crate` names the base too once its macro is copied out of it.
                    let dollar = at > 0 && punct(tokens.get(at - 1), '$');
                    let start = if dollar {
                        scope.offsets.range(tokens[at - 1].span()).0
                    } else {
                        start
                    };
                    // A path into an ancestor may name what that ancestor imports privately.
                    let mut matched = 0;
                    let mut last = at;
                    while !dollar
                        && matched < scope.module.len()
                        && colons(&tokens, last + 1)
                        && matches!(tokens.get(last + 3), Some(TokenTree::Ident(next)) if *next == scope.module[matched])
                        && colons(&tokens, last + 4)
                    {
                        matched += 1;
                        last += 3;
                    }
                    if matched == 0 {
                        edits.push(Edit {
                            start,
                            end,
                            text: BASE.to_owned(),
                        });
                    } else {
                        let end = scope.offsets.range(tokens[last].span()).1;
                        edits.push(Edit {
                            start,
                            end,
                            text: scope.up(scope.module.len() - matched),
                        });
                        let name = &scope.module[matched - 1];
                        named_self(&tokens, last, name, scope, edits);
                        at = last;
                    }
                } else if ident == "super" && !after_colons(&tokens, at) {
                    let mut levels = 1;
                    let mut last = at;
                    while colons(&tokens, last + 1)
                        && matches!(tokens.get(last + 3), Some(TokenTree::Ident(next)) if next == "super")
                    {
                        levels += 1;
                        last += 3;
                    }
                    if levels > scope.module.len() {
                        return Err("a path leaves the crate root".into());
                    }
                    let end = scope.offsets.range(tokens[last].span()).1;
                    edits.push(Edit {
                        start,
                        end,
                        text: scope.up(levels),
                    });
                    if let Some(at) = (scope.module.len() - levels).checked_sub(1) {
                        named_self(&tokens, last, &scope.module[at], scope, edits);
                    }
                    at = last;
                } else if ident == "self" && !after_colons(&tokens, at) {
                    if colons(&tokens, at + 1) {
                    } else if scope.this {
                        edits.push(Edit {
                            start,
                            end,
                            text: "__self".into(),
                        });
                    }
                } else if ident == "Self" {
                    if let Some(own) = scope.own {
                        edits.push(Edit {
                            start,
                            end,
                            text: own.to_owned(),
                        });
                    }
                }
            }
            _ => {}
        }
        at += 1;
    }
    Ok(())
}

fn span_of(offsets: &Offsets, tokens: &TokenStream) -> Option<(usize, usize)> {
    let mut tokens = tokens.clone().into_iter();
    let first = tokens.next()?;
    let last = tokens.last().unwrap_or_else(|| first.clone());
    Some((offsets.range(first.span()).0, offsets.range(last.span()).1))
}

/// The source of `tokens`, rewritten for the patch crate.
fn rewritten(
    source: &str,
    tokens: &impl ToTokens,
    scope: &Scope,
    mut edits: Vec<Edit>,
) -> Result<String, String> {
    let tokens = tokens.to_token_stream();
    let (start, end) = span_of(scope.offsets, &tokens).ok_or("an empty item")?;
    rewrite(tokens, scope, &mut edits)?;
    edits.retain(|edit| edit.start >= start && edit.end <= end);
    for edit in &mut edits {
        edit.start -= start;
        edit.end -= start;
    }
    Ok(apply(&source[start..end], edits))
}

/// One line without comments, so a snippet can share the patch module's first line.
fn flat(snippet: &str) -> Result<String, String> {
    snippet
        .parse::<TokenStream>()
        .map(|tokens| tokens.to_string() + " ")
        .map_err(|error| error.to_string())
}

fn is(attr: &syn::Attribute, name: &str) -> bool {
    attr.path()
        .segments
        .last()
        .is_some_and(|segment| segment.ident == name)
}

fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        is(attr, "test")
            || (is(attr, "cfg") && attr.meta.to_token_stream().to_string() == "cfg (test)")
    })
}

fn undocumented(attrs: &[syn::Attribute]) -> Vec<syn::Attribute> {
    attrs
        .iter()
        .filter(|attr| !is(attr, "doc"))
        .cloned()
        .collect()
}

fn text(tokens: &impl ToTokens) -> String {
    tokens.to_token_stream().to_string()
}

fn cfgs(attrs: &[syn::Attribute]) -> String {
    attrs
        .iter()
        .filter(|attr| is(attr, "cfg"))
        .map(|attr| text(attr) + " ")
        .collect()
}

fn word(stream: TokenStream, words: &[&str]) -> bool {
    // `'static` is a lifetime, not the keyword.
    let mut lifetime = false;
    stream.into_iter().any(|token| {
        let named = std::mem::take(&mut lifetime);
        match token {
            TokenTree::Ident(ident) => !named && words.iter().any(|word| ident == word),
            TokenTree::Group(group) => word(group.stream(), words),
            TokenTree::Punct(punct) => {
                lifetime = punct.as_char() == '\'';
                false
            }
            TokenTree::Literal(_) => false,
        }
    })
}

/// Whether `stream` names one of `names` as `Self::Name`.
fn through_self(stream: TokenStream, names: &[&syn::Ident]) -> bool {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    tokens.iter().enumerate().any(|(at, token)| match token {
        TokenTree::Group(group) => through_self(group.stream(), names),
        TokenTree::Ident(ident) => {
            ident == "Self"
                && colons(&tokens, at + 1)
                && matches!(tokens.get(at + 3), Some(TokenTree::Ident(next)) if names.contains(&next))
        }
        _ => false,
    })
}

fn typed(generics: &syn::Generics) -> bool {
    generics.type_params().next().is_some()
        || generics.const_params().next().is_some()
        || generics.where_clause.is_some()
}

/// Why a function cannot be patched, when it cannot.
fn refusal(attrs: &[syn::Attribute], sig: &syn::Signature, block: &syn::Block) -> Option<String> {
    const KEPT: [&str; 9] = [
        "doc", "allow", "expect", "warn", "deny", "must_use", "cold", "cfg", "reducer",
    ];
    if let Some(attr) = attrs
        .iter()
        .find(|attr| !KEPT.iter().any(|name| is(attr, name)))
    {
        return Some(format!("the attribute {}", text(attr)));
    }
    if sig.constness.is_some()
        || sig.asyncness.is_some()
        || sig.abi.is_some()
        || sig.variadic.is_some()
    {
        return Some("a const, async or extern function".into());
    }
    if typed(&sig.generics) {
        return Some("a generic function".into());
    }
    if word(sig.to_token_stream(), &["impl"]) {
        return Some("an impl Trait in the signature".into());
    }
    if sig.inputs.len() > redirect::ARGUMENTS {
        return Some(format!("more than {} arguments", redirect::ARGUMENTS));
    }
    // A static in the patch would be a second copy of the one the base still uses.
    if word(
        block.to_token_stream(),
        &["static", "thread_local", "lazy_static"],
    ) {
        return Some("a static inside the body".into());
    }
    None
}

/// Why a function the base does not have cannot be compiled into the patch, when it cannot.
/// Nothing of the base calls it, so it may be generic or inlined.
fn added_refusal(function: &syn::ItemFn) -> Option<String> {
    // A reducer is part of what the Module declares, which a patch cannot change.
    const KEPT: [&str; 9] = [
        "doc", "allow", "expect", "warn", "deny", "must_use", "cold", "cfg", "inline",
    ];
    if let Some(attr) = function
        .attrs
        .iter()
        .find(|attr| !KEPT.iter().any(|name| is(attr, name)))
    {
        return Some(format!("the attribute {}", text(attr)));
    }
    if function.sig.abi.is_some() || function.sig.variadic.is_some() {
        return Some("an extern function".into());
    }
    // Each instance of the Module loads the patch anew, so the static would not last.
    if word(
        function.block.to_token_stream(),
        &["static", "thread_local", "lazy_static"],
    ) {
        return Some("a static inside the body".into());
    }
    None
}

fn method_refusal(own: &syn::ItemImpl, method: &syn::ImplItemFn) -> Option<String> {
    if typed(&own.generics) || own.unsafety.is_some() || method.defaultness.is_some() {
        return Some("a generic or unsafe impl".into());
    }
    if !matches!(&*own.self_ty, syn::Type::Path(path) if path.qself.is_none()) {
        return Some("an impl on a type that is not a path".into());
    }
    // Nothing may name `Drop::drop`, so its old body cannot be found.
    if own.trait_.as_ref().is_some_and(|(_, path, _)| {
        path.segments
            .last()
            .is_some_and(|last| last.ident == "Drop")
    }) {
        return Some("a Drop impl".into());
    }
    if matches!(method.sig.inputs.first(), Some(syn::FnArg::Receiver(receiver)) if receiver.colon_token.is_some())
    {
        return Some("a typed self".into());
    }
    // The patch writes `self` and `Self` as the impl's own type, which is wrong inside an item
    // that has a `Self` of its own.
    if word(method.block.to_token_stream(), &["impl", "trait"]) {
        return Some("an impl or trait inside the body".into());
    }
    // The receiver's name in the patch.
    if word(method.block.to_token_stream(), &["__self"]) {
        return Some("the name __self inside the body".into());
    }
    // `Type::Item` does not say which trait's `Item`.
    let types: Vec<&syn::Ident> = own
        .items
        .iter()
        .filter_map(|item| match item {
            syn::ImplItem::Type(item) => Some(&item.ident),
            _ => None,
        })
        .collect();
    let written = [method.sig.to_token_stream(), method.block.to_token_stream()];
    if written
        .into_iter()
        .any(|stream| through_self(stream, &types))
    {
        return Some("an associated type named through Self".into());
    }
    refusal(&method.attrs, &method.sig, &method.block)
}

/// Only functions which the delta writer can replace get a slot. Its key is the byte
/// position in the frozen base, unchanged by extra helpers or edits earlier in the file.
pub(super) fn instrument(
    file: &syn::File,
    edits: &mut Vec<Edit>,
    count: &mut u32,
    total: &mut usize,
) -> std::collections::HashMap<usize, u32> {
    let mut slots = std::collections::HashMap::new();
    let mut add = |sig: &syn::Signature, block: &syn::Block, why: Option<String>| {
        *total += 1;
        if why.is_none() {
            slots.insert(sig.fn_token.span.byte_range().start, *count);
            redirect::insert(sig, block, *count, edits);
            *count += 1;
        }
    };
    for item in &file.items {
        match item {
            syn::Item::Fn(f) if !test_only(&f.attrs) => {
                add(&f.sig, &f.block, refusal(&f.attrs, &f.sig, &f.block));
            }
            syn::Item::Impl(owner) if !test_only(&owner.attrs) => {
                for item in &owner.items {
                    if let syn::ImplItem::Fn(method) = item {
                        if !test_only(&method.attrs) {
                            add(&method.sig, &method.block, method_refusal(owner, method));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    slots
}

struct Patched<'a> {
    attrs: &'a [syn::Attribute],
    vis: &'a syn::Visibility,
    sig: &'a syn::Signature,
    block: &'a syn::Block,
    own: Option<&'a syn::ItemImpl>,
    /// The base has no such function: the patch holds it under its own name, and it replaces
    /// nothing.
    base: Option<usize>,
}

struct Writer<'a> {
    macros: &'a std::collections::HashSet<String>,
    source: &'a str,
    offsets: Offsets,
    module: &'a [String],
    functions: Vec<Patched<'a>>,
    slot: &'a dyn Fn(usize) -> Option<u32>,
}

fn leaves(tree: &syn::UseTree, parent: Option<&syn::Ident>, out: &mut Vec<String>) {
    match tree {
        syn::UseTree::Path(path) => leaves(&path.tree, Some(&path.ident), out),
        syn::UseTree::Name(name) if name.ident == "self" => {
            out.extend(parent.map(ToString::to_string))
        }
        syn::UseTree::Name(name) => out.push(name.ident.to_string()),
        syn::UseTree::Rename(rename) => out.push(rename.rename.to_string()),
        syn::UseTree::Group(group) => group
            .items
            .iter()
            .for_each(|tree| leaves(tree, parent, out)),
        syn::UseTree::Glob(_) => {}
    }
}

/// A module's imports as they read from the patch crate, and the names they bind.
fn imports(
    file: &syn::File,
    source: &str,
    scope: &Scope,
    public: bool,
    macros: &std::collections::HashSet<String>,
) -> Result<(String, Vec<String>), String> {
    let mut out = String::new();
    let mut bound = Vec::new();
    for item in &file.items {
        let syn::Item::Use(item) = item else { continue };
        if test_only(&item.attrs) {
            continue;
        }
        let mut names = Vec::new();
        leaves(&item.tree, None, &mut names);
        // A `macro_rules!` macro cannot be re-exported, so a helper leaves it out.
        if public && names.iter().any(|name| macros.contains(name)) {
            continue;
        }
        bound.extend(names);
        let mut bare = item.clone();
        bare.attrs.clear();
        bare.vis = syn::Visibility::Inherited;
        let snippet = rewritten(source, &bare, scope, Vec::new())?;
        out += &cfgs(&item.attrs);
        if public {
            out += "pub ";
        }
        out += &flat(&snippet)?;
    }
    Ok((out, bound))
}

/// Each helper exposes the names a path through `super` would see in that ancestor.
fn helpers(
    module: &[String],
    lookup: Lookup,
    macros: &std::collections::HashSet<String>,
) -> Result<String, String> {
    let mut out = String::new();
    for levels in 1..=module.len() {
        let ancestor = &module[..module.len() - levels];
        let text = lookup(ancestor).ok_or("an ancestor module has no source")?;
        let parsed = syn::parse_file(&text).map_err(|error| error.to_string())?;
        let offsets = Offsets::new(&text);
        let scope = Scope {
            offsets: &offsets,
            module: ancestor,
            depth: levels,
            this: false,
            own: None,
        };
        let (inner, _) = imports(&parsed, &text, &scope, true, macros)?;
        out += &format!(
            "mod __up{levels} {{ pub use {}::*; {inner} }} ",
            absolute(ancestor)
        );
    }
    Ok(out)
}

/// Gives the result of a method the lifetime of `&self`, which elision no longer does once
/// `self` is an ordinary argument.
fn elided(stream: TokenStream, offsets: &Offsets, edits: &mut Vec<Edit>) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    for (at, token) in tokens.iter().enumerate() {
        match token {
            TokenTree::Punct(found)
                if found.as_char() == '&' && !punct(tokens.get(at + 1), '\'') =>
            {
                let end = offsets.range(found.span()).1;
                edits.push(Edit {
                    start: end,
                    end,
                    text: "'__s ".into(),
                });
            }
            TokenTree::Ident(ident)
                if ident == "_" && at > 0 && punct(tokens.get(at - 1), '\'') =>
            {
                let (start, end) = offsets.range(ident.span());
                edits.push(Edit {
                    start,
                    end,
                    text: "__s".into(),
                });
            }
            TokenTree::Group(group) => {
                let callable = at > 0
                    && matches!(&tokens[at - 1], TokenTree::Ident(ident)
                        if ident == "fn" || ident == "Fn" || ident == "FnMut" || ident == "FnOnce");
                if !callable && group.delimiter() != Delimiter::Brace {
                    elided(group.stream(), offsets, edits);
                }
            }
            _ => {}
        }
    }
}

impl<'a> Writer<'a> {
    fn items(&mut self, base: &'a [syn::Item], new: &'a [syn::Item]) -> Result<(), String> {
        let live = |items: &'a [syn::Item]| -> Vec<&'a syn::Item> {
            items
                .iter()
                .filter(|item| match item {
                    syn::Item::Mod(item) => !test_only(&item.attrs),
                    syn::Item::Fn(item) => !test_only(&item.attrs),
                    syn::Item::Impl(item) => !test_only(&item.attrs),
                    syn::Item::Use(item) => !test_only(&item.attrs),
                    _ => true,
                })
                .collect()
        };
        let (base, mut new) = (live(base), live(new));
        // Only callers in this file can name the new helper. Other files see the base.
        let known: Vec<&syn::Ident> = base
            .iter()
            .filter_map(|item| match item {
                syn::Item::Fn(function) => Some(&function.sig.ident),
                _ => None,
            })
            .collect();
        let mut refused = None;
        new.retain(|item| match item {
            syn::Item::Fn(function) if !known.contains(&&function.sig.ident) => {
                if let Some(why) = added_refusal(function) {
                    refused.get_or_insert(format!(
                        "the new function {} has {why}",
                        function.sig.ident
                    ));
                }
                self.functions.push(Patched {
                    attrs: &function.attrs,
                    vis: &function.vis,
                    sig: &function.sig,
                    block: &function.block,
                    own: None,
                    base: None,
                });
                false
            }
            _ => true,
        });
        if let Some(why) = refused {
            return Err(why);
        }
        if base.len() != new.len() {
            return Err("an item was added or removed".into());
        }
        for (base, new) in base.into_iter().zip(new) {
            match (base, new) {
                (syn::Item::Fn(base), syn::Item::Fn(new)) => {
                    let same = text(&base.sig) == text(&new.sig)
                        && text(&base.vis) == text(&new.vis)
                        && undocumented(&base.attrs) == undocumented(&new.attrs);
                    if !same {
                        return Err(format!("the signature of {} changed", new.sig.ident));
                    }
                    if text(&base.block) == text(&new.block) {
                        continue;
                    }
                    if let Some(why) = refusal(&new.attrs, &new.sig, &new.block) {
                        return Err(format!("{} has {why}", new.sig.ident));
                    }
                    self.functions.push(Patched {
                        attrs: &new.attrs,
                        vis: &new.vis,
                        sig: &new.sig,
                        block: &new.block,
                        own: None,
                        base: Some(base.sig.fn_token.span.byte_range().start),
                    });
                }
                (syn::Item::Impl(base), syn::Item::Impl(new)) => self.methods(base, new)?,
                (base, new) => {
                    if text(base) != text(new) {
                        return Err("an item other than a function body changed".into());
                    }
                }
            }
        }
        // Each function is written on the line it has in the file.
        self.functions
            .sort_by_key(|function| function.sig.fn_token.span.start().line);
        Ok(())
    }

    fn methods(&mut self, base: &'a syn::ItemImpl, new: &'a syn::ItemImpl) -> Result<(), String> {
        if text(base) == text(new) {
            return Ok(());
        }
        let header = |item: &syn::ItemImpl| {
            let mut item = item.clone();
            item.items.clear();
            text(&item)
        };
        if header(base) != header(new) || base.items.len() != new.items.len() {
            return Err("an impl changed outside a method body".into());
        }
        for (base, new_item) in base.items.iter().zip(&new.items) {
            match (base, new_item) {
                (syn::ImplItem::Fn(base), syn::ImplItem::Fn(method)) => {
                    let same = text(&base.sig) == text(&method.sig)
                        && text(&base.vis) == text(&method.vis)
                        && base.defaultness == method.defaultness
                        && undocumented(&base.attrs) == undocumented(&method.attrs);
                    if !same {
                        return Err(format!("the signature of {} changed", method.sig.ident));
                    }
                    if text(&base.block) == text(&method.block) {
                        continue;
                    }
                    if let Some(why) = method_refusal(new, method) {
                        return Err(format!("{} has {why}", method.sig.ident));
                    }
                    self.functions.push(Patched {
                        attrs: &method.attrs,
                        vis: &method.vis,
                        sig: &method.sig,
                        block: &method.block,
                        own: Some(new),
                        base: Some(base.sig.fn_token.span.byte_range().start),
                    });
                }
                (base, new) => {
                    if text(base) != text(new) {
                        return Err("an impl changed outside a method body".into());
                    }
                }
            }
        }
        Ok(())
    }

    /// The names a module defines, imported by name so they win over every glob import.
    fn own(&self, file: &syn::File, bound: &[String]) -> String {
        let home = absolute(self.module);
        let mut names: Vec<(String, Vec<String>)> = Vec::new();
        for item in &file.items {
            let (attrs, ident) = match item {
                syn::Item::Const(item) if item.ident != "_" => (&item.attrs, &item.ident),
                syn::Item::Enum(item) => (&item.attrs, &item.ident),
                syn::Item::Fn(item) => (&item.attrs, &item.sig.ident),
                syn::Item::Mod(item) => (&item.attrs, &item.ident),
                syn::Item::Static(item) => (&item.attrs, &item.ident),
                syn::Item::Struct(item) => (&item.attrs, &item.ident),
                syn::Item::Trait(item) => (&item.attrs, &item.ident),
                syn::Item::Type(item) => (&item.attrs, &item.ident),
                syn::Item::Union(item) => (&item.attrs, &item.ident),
                _ => continue,
            };
            if test_only(attrs) {
                continue;
            }
            // The patch defines a new function itself.
            if matches!(item, syn::Item::Fn(_))
                && self
                    .functions
                    .iter()
                    .any(|function| function.base.is_none() && function.sig.ident == *ident)
            {
                continue;
            }
            let (name, cfg) = (ident.to_string(), cfgs(attrs));
            // An import of the same name in another namespace would clash with this one.
            if bound.contains(&name) {
                continue;
            }
            match names.iter_mut().find(|(known, _)| *known == name) {
                Some((_, known)) if !known.contains(&cfg) => known.push(cfg),
                Some(_) => {}
                None => names.push((name, vec![cfg])),
            }
        }
        let mut out = String::new();
        for (name, cfgs) in names {
            if cfgs.iter().any(String::is_empty) {
                out += &format!("use {home}::{name}; ");
            } else {
                cfgs.iter()
                    .for_each(|cfg| out += &format!("{cfg}use {home}::{name}; "));
            }
        }
        out
    }

    fn function(
        &self,
        index: usize,
        function: &Patched,
        plain: &Scope,
    ) -> Result<(String, String), String> {
        let home = absolute(self.module);
        let ident = &function.sig.ident;
        let mut scope = Scope {
            offsets: &self.offsets,
            module: self.module,
            depth: 0,
            this: false,
            own: None,
        };
        let mut lifetimes: Vec<String> = Vec::new();
        let mut inside = String::new();
        let own_text;
        let old = match function.own {
            None => format!("{home}::{ident}"),
            Some(own) => {
                let syn::Type::Path(path) = &*own.self_ty else {
                    return Err("an impl on a type that is not a path".into());
                };
                // `Name::<..>` reads as a type, a constructor and a path alike.
                let turbofish = path
                    .path
                    .segments
                    .iter()
                    .filter_map(|segment| match &segment.arguments {
                        syn::PathArguments::AngleBracketed(list) if list.colon2_token.is_none() => {
                            let start = self.offsets.at(list.lt_token.span.start());
                            Some(Edit {
                                start,
                                end: start,
                                text: "::".into(),
                            })
                        }
                        _ => None,
                    })
                    .collect();
                // The list of patches is a static, where only an inferred lifetime can stand.
                let inferred = |text: String| -> Result<String, String> {
                    let tokens: TokenStream = text.parse().map_err(|_| "an unreadable type")?;
                    let mut out = Vec::new();
                    let mut tokens = tokens.into_iter().peekable();
                    while let Some(token) = tokens.next() {
                        let lifetime = punct(Some(&token), '\'')
                            && matches!(tokens.peek(), Some(TokenTree::Ident(_)));
                        out.push(token);
                        if lifetime {
                            tokens.next();
                            out.push(TokenTree::Ident(proc_macro2::Ident::new(
                                "_",
                                proc_macro2::Span::call_site(),
                            )));
                        }
                    }
                    Ok(out.into_iter().collect::<TokenStream>().to_string())
                };
                let ty = inferred(rewritten(self.source, &own.self_ty, plain, Vec::new())?)?;
                let old = match &own.trait_ {
                    None => format!("<{ty}>::{ident}"),
                    Some((_, path, _)) => {
                        let full = rewritten(self.source, path, plain, Vec::new())?;
                        let mut named: syn::Path =
                            syn::parse_str(&full).map_err(|_| "an unreadable trait path")?;
                        named
                            .segments
                            .iter_mut()
                            .for_each(|segment| segment.arguments = syn::PathArguments::None);
                        // Inside its impl a trait's methods resolve without an import.
                        inside = format!(" #[allow(unused_imports)] use {} as _;", text(&named));
                        format!("<{ty} as {}>::{ident}", inferred(full)?)
                    }
                };
                own_text = flat(&rewritten(self.source, &own.self_ty, plain, turbofish)?)?;
                scope.own = Some(own_text.trim());
                scope.this = matches!(function.sig.inputs.first(), Some(syn::FnArg::Receiver(_)));
                lifetimes.extend(own.generics.lifetimes().map(text));
                old
            }
        };
        let sig = span_of(&self.offsets, &function.sig.to_token_stream())
            .ok_or("an empty signature")?
            .0;
        let start = match function.vis {
            syn::Visibility::Inherited => sig,
            vis => {
                span_of(&self.offsets, &vis.to_token_stream())
                    .ok_or("an empty visibility")?
                    .0
            }
        };
        let mut edits = vec![Edit {
            start,
            end: sig,
            text: "pub ".into(),
        }];
        if let Some(syn::FnArg::Receiver(receiver)) = function.sig.inputs.first() {
            let own = scope.own.ok_or("a receiver outside an impl")?;
            let (from, to) =
                span_of(&self.offsets, &receiver.to_token_stream()).ok_or("an empty receiver")?;
            let text = match &receiver.reference {
                Some((_, lifetime)) => {
                    let mut output = Vec::new();
                    if lifetime.is_none() {
                        if let syn::ReturnType::Type(_, ty) = &function.sig.output {
                            elided(ty.to_token_stream(), &self.offsets, &mut output);
                        }
                    }
                    let lifetime = match lifetime {
                        Some(lifetime) => format!("{lifetime} "),
                        None if output.is_empty() => String::new(),
                        None => {
                            lifetimes.push("'__s".into());
                            "'__s ".into()
                        }
                    };
                    edits.extend(output);
                    let mutable = if receiver.mutability.is_some() {
                        "mut "
                    } else {
                        ""
                    };
                    format!("__self: &{lifetime}{mutable}{own}")
                }
                None if receiver.mutability.is_some() => format!("mut __self: {own}"),
                None => format!("__self: {own}"),
            };
            edits.push(Edit {
                start: from,
                end: to,
                text,
            });
        }
        let (name_start, name_end) = self.offsets.range(ident.span());
        let mut name = format!("__hot_{index}");
        if !lifetimes.is_empty() {
            let lifetimes = lifetimes.join(", ");
            match &function.sig.generics.lt_token {
                Some(open) => {
                    let end = self.offsets.at(open.span.end());
                    edits.push(Edit {
                        start: end,
                        end,
                        text: format!("{lifetimes}, "),
                    });
                }
                None => name += &format!("<{lifetimes}>"),
            }
        }
        if function.base.is_some() {
            edits.push(Edit {
                start: name_start,
                end: name_end,
                text: name,
            });
        }
        if !inside.is_empty() {
            let open = self
                .offsets
                .at(function.block.brace_token.span.open().end());
            edits.push(Edit {
                start: open,
                end: open,
                text: inside,
            });
        }
        let mut tokens = function.sig.to_token_stream();
        function.block.to_tokens(&mut tokens);
        let end = self
            .offsets
            .at(function.block.brace_token.span.close().end());
        rewrite(tokens, &scope, &mut edits)?;
        for edit in &mut edits {
            edit.start -= start;
            edit.end -= start;
        }
        let body = apply(&self.source[start..end], edits);
        // A method is compiled only when its impl is.
        let cfgs =
            function.own.map(|own| cfgs(&own.attrs)).unwrap_or_default() + &cfgs(function.attrs);
        let pair = if let Some(at) = function.base {
            let slot = (self.slot)(at).ok_or("the original body has no redirect")?;
            // The two arms must coerce to one Rust function pointer before erasing the type.
            format!(
                "{cfgs}{slot} => (if false {{ {old} }} else {{ __hot_{index} }}) as *const (), "
            )
        } else {
            String::new()
        };
        Ok((format!("{cfgs}#[allow(clippy::all)] {body}"), pair))
    }

    fn write(&self, file: &'a syn::File, name: &str, lookup: Lookup) -> Result<String, String> {
        let plain = Scope {
            offsets: &self.offsets,
            module: self.module,
            depth: 0,
            this: false,
            own: None,
        };
        // The first line holds everything that is not a function, so each function keeps its line.
        let mut out = String::new();
        for item in &file.items {
            let syn::Item::Macro(item) = item else {
                continue;
            };
            if item.ident.is_some() && !test_only(&item.attrs) {
                let mut bare = item.clone();
                bare.attrs.clear();
                out += &flat(&rewritten(self.source, &bare, &plain, Vec::new())?)?;
            }
        }
        out += &format!("use {}::*; ", absolute(self.module));
        out += &helpers(self.module, lookup, self.macros)?;
        let (uses, bound) = imports(file, self.source, &plain, false, self.macros)?;
        out += &uses;
        out += &self.own(file, &bound);
        let mut pairs = String::new();
        let mut line = 1;
        for (index, function) in self.functions.iter().enumerate() {
            let (body, pair) = self.function(index, function, &plain)?;
            let at = function.sig.fn_token.span.start().line.max(line + 1);
            out += &"\n".repeat(at - line);
            line = at + body.matches('\n').count();
            out += &body;
            pairs += &pair;
        }
        out += &format!("\npub fn {name}(id:u32) -> *const () {{ match id {{ {pairs}_ => ::std::ptr::null() }} }}\n");
        Ok(out)
    }
}

pub fn delta(
    base: &str,
    new: &str,
    module: &[String],
    name: &str,
    lookup: Lookup,
    macros: &std::collections::HashSet<String>,
    slot: &dyn Fn(usize) -> Option<u32>,
) -> Outcome {
    let (base, file) = match (syn::parse_file(base), syn::parse_file(new)) {
        (Ok(base), Ok(new)) => (base, new),
        (_, Err(error)) => {
            let at = error.span().start();
            return Outcome::Broken(format!("{}:{}: {error}", at.line, at.column + 1));
        }
        _ => return Outcome::Rebuild("the base did not parse".into()),
    };
    if base.attrs != file.attrs {
        return Outcome::Rebuild("a file attribute changed".into());
    }
    let mut writer = Writer {
        macros,
        source: new,
        offsets: Offsets::new(new),
        module,
        functions: Vec::new(),
        slot,
    };
    if let Err(why) = writer.items(&base.items, &file.items) {
        return Outcome::Rebuild(why);
    }
    // A new function takes its name from every import of the file. Functions of the base that
    // used the name keep what they called, so only a whole build is right.
    if let Some(taken) = writer.functions.iter().find(|function| {
        function.base.is_none() && word(base.to_token_stream(), &[&function.sig.ident.to_string()])
    }) {
        return Outcome::Rebuild(format!(
            "the new function {} has a name the file used before",
            taken.sig.ident
        ));
    }
    // A new function replaces none, and nothing calls it until a function of the base changes.
    let functions = writer
        .functions
        .iter()
        .filter(|function| function.base.is_some())
        .count();
    if functions == 0 {
        return Outcome::Unchanged;
    }
    match writer.write(&file, name, lookup) {
        Ok(text) => Outcome::Patch { text, functions },
        Err(why) => Outcome::Rebuild(why),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn run(base: &str, new: &str) -> Outcome {
        let module = ["combat".to_owned(), "swing".to_owned()];
        let lookup = |module: &[String]| match module.len() {
            1 => Some("use crate::spell::Cast;\nuse super::time;\n".to_owned()),
            _ => Some("use spacetimedb::Table;\n".to_owned()),
        };
        delta(
            base,
            new,
            &module,
            "__lyra_hot_0",
            &lookup,
            &HashSet::new(),
            &|at| Some(at as u32),
        )
    }

    fn patch(base: &str, new: &str) -> String {
        match run(base, new) {
            Outcome::Patch { text, .. } => text,
            Outcome::Rebuild(why) | Outcome::Broken(why) => panic!("{why}"),
            Outcome::Unchanged => panic!("unchanged"),
        }
    }

    /// Token spacing is the printer's business.
    fn has(text: &str, part: &str) -> bool {
        let dense = |text: &str| text.split_whitespace().collect::<String>();
        dense(text).contains(&dense(part))
    }

    fn why(base: &str, new: &str) -> String {
        match run(base, new) {
            Outcome::Rebuild(why) => why,
            _ => panic!("no rebuild"),
        }
    }

    #[test]
    fn a_changed_body_is_written_on_its_own_line_under_a_new_name() {
        let base = "use crate::unit::Unit;\n\npub fn swing(unit: &Unit) -> u32 {\n    unit.power\n}\n\npub fn idle() {}\n";
        let new = base.replace("unit.power", "unit.power * 2");
        let text = patch(base, &new);
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines[0].contains("use :: lyracore_module :: unit :: Unit ;"),
            "{}",
            lines[0]
        );
        assert!(
            lines[0].contains("use ::lyracore_module::combat::swing::idle;"),
            "{}",
            lines[0]
        );
        assert_eq!(
            lines[2],
            "#[allow(clippy::all)] pub fn __hot_0(unit: &Unit) -> u32 {"
        );
        assert_eq!(lines[3], "    unit.power * 2");
        assert!(has(
            &text,
            "if false { ::lyracore_module::combat::swing::swing } else { __hot_0 }"
        ));
    }

    #[test]
    fn a_path_into_an_ancestor_reads_what_the_ancestor_can_name() {
        let base = "pub fn swing() -> u32 {\n    super::Cast::cost() + crate::combat::time::now() + crate::spell::base()\n}\n";
        let new = base.replace("cost()", "cost() + 1");
        let text = patch(base, &new);
        assert!(has(&text, "self::__up1::Cast::cost() + 1 + self::__up1::time::now() + ::lyracore_module::spell::base()"), "{text}");
        let first = text.lines().next().unwrap();
        assert!(has(first, "mod __up1 { pub use ::lyracore_module::combat::*; pub use :: lyracore_module :: spell :: Cast ; pub use super::__up2 :: time ; }"), "{first}");
        assert!(
            has(
                first,
                "mod __up2 { pub use ::lyracore_module::*; pub use spacetimedb :: Table ; }"
            ),
            "{first}"
        );
    }

    #[test]
    fn an_ancestor_imported_with_self_keeps_its_name() {
        for path in ["crate::combat", "super"] {
            let base = format!("use {path}::{{self, time, reach::{{self, Reach}}}};\nfn swing() -> u32 {{\n    combat::cost()\n}}\n");
            let text = patch(&base, &base.replace("cost()", "cost() + 1"));
            let import = "use self::__up1::{self as combat, time, reach::{self, Reach}};";
            assert!(has(&text, import), "{text}");
        }
    }

    #[test]
    fn a_method_becomes_a_function_of_its_receiver() {
        let base = "pub struct Hit<'a> { of: &'a u32 }\nimpl<'a> Hit<'a> {\n    pub fn of(&self) -> &u32 {\n        Self::check(self.of)\n    }\n}\nimpl core::fmt::Display for Hit<'_> {\n    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {\n        self.of.fmt(f)\n    }\n}\n";
        let new = base
            .replace("Self::check(self.of)", "Self::check(self.of) ")
            .replace("Self::check(self.of) ", "Self::recheck(self.of)")
            .replace("self.of.fmt(f)", "self.of().fmt(f)");
        let text = patch(base, &new);
        assert!(
            has(
                &text,
                "pub fn __hot_0<'a, '__s>(__self: &'__s Hit :: < 'a >) -> &'__s u32 {"
            ),
            "{text}"
        );
        assert!(has(&text, "Hit :: < 'a >::recheck(__self.of)"), "{text}");
        assert!(
            has(
                &text,
                "{ #[allow(unused_imports)] use core :: fmt :: Display as _;"
            ),
            "{text}"
        );
        assert!(has(&text, "if false { < Hit < '_ > >::of }"), "{text}");
        assert!(
            has(
                &text,
                "if false { < Hit < '_ > as core :: fmt :: Display >::fmt }"
            ),
            "{text}"
        );
    }

    #[test]
    fn a_change_outside_a_function_body_rebuilds() {
        let base = "pub struct Unit { hp: u32 }\npub fn a(x: u32) -> u32 { x }\n";
        assert_eq!(
            why(base, &base.replace("hp: u32", "hp: u64")),
            "an item other than a function body changed"
        );
        assert_eq!(
            why(base, &base.replace("a(x: u32)", "a(x: u64)")),
            "the signature of a changed"
        );
        assert_eq!(
            why(base, &format!("{base}struct B;\n")),
            "an item was added or removed"
        );
        assert_eq!(
            why(base, &base.replace("fn a(", "fn b(")),
            "an item was added or removed"
        );
    }

    #[test]
    fn a_new_function_is_part_of_the_patch_under_its_own_name() {
        let base = "// Swings.\npub fn a(x: u32) -> u32 {\n    x\n}\n";
        let new = "// Swings.\npub fn a(x: u32) -> u32 {\n    twice::<u32>(x)\n}\n\n#[inline]\nfn twice<T: Copy + std::ops::Add<Output = T>>(x: T) -> T {\n    x + x\n}\n";
        let Outcome::Patch { text, functions } = run(base, new) else {
            panic!("no patch");
        };
        // The new function replaces none, so it has no pair.
        assert_eq!(functions, 1);
        assert_eq!(text.matches("if false {").count(), 1, "{text}");
        assert!(has(&text, "fn twice<T: Copy"), "{text}");
        assert!(
            has(&text, "use ::lyracore_module::combat::swing::a;"),
            "{text}"
        );
        assert!(!has(&text, "swing::twice"), "{text}");
        // Each function stays on the line it has in the file.
        let line = |part: &str| text.lines().position(|line| line.contains(part));
        assert_eq!(line("twice::<u32>(x)"), Some(2), "{text}");
        assert_eq!(line("x + x"), Some(7), "{text}");
    }

    #[test]
    fn a_new_function_nothing_calls_yet_is_no_change() {
        let base = "pub fn a(x: u32) -> u32 { x }\n";
        assert!(matches!(
            run(base, &format!("{base}fn b() {{}}\n")),
            Outcome::Unchanged
        ));
    }

    #[test]
    fn a_new_function_with_a_name_the_file_used_before_rebuilds() {
        // `c` calls the `clamp` of the import in the base, and the new one in a whole build.
        let base = "use crate::util::*;\npub fn a(x: u32) -> u32 { clamp(x) }\npub fn c(x: u32) -> u32 { clamp(x) }\n";
        let added = "fn clamp(x: u32) -> u32 { x + 1 }\n";
        let why_is = "the new function clamp has a name the file used before";
        assert_eq!(why(base, &format!("{base}{added}")), why_is);
        assert_eq!(
            why(
                base,
                &format!(
                    "{}{added}",
                    base.replace(
                        "a(x: u32) -> u32 { clamp(x) }",
                        "a(x: u32) -> u32 { clamp(x) + 1 }"
                    )
                )
            ),
            why_is
        );
    }

    #[test]
    fn a_new_function_the_patch_cannot_hold_rebuilds() {
        let base = "pub fn a(x: u32) -> u32 { x }\n";
        for (added, part) in [
            (
                "#[reducer]\npub fn b() {}\n",
                "the new function b has the attribute",
            ),
            (
                "fn b() -> u32 { static N: u32 = 1; N }\n",
                "a static inside the body",
            ),
            ("extern \"C\" fn b() {}\n", "an extern function"),
        ] {
            let new = format!("{}{added}", base.replace("{ x }", "{ x + 1 }"));
            assert!(why(base, &new).contains(part), "{added}");
        }
    }

    #[test]
    fn a_function_the_base_holds_copies_or_state_of_rebuilds() {
        let many = "_: u8, ".repeat(redirect::ARGUMENTS);
        let many = format!("pub fn a({many}x: u8) -> u8 {{ x }}\n");
        for (base, part) in [
            (&*many, "more than 24 arguments"),
            ("pub fn a<T: Copy>(x: T) -> T { x }\n", "a generic function"),
            ("#[inline]\npub fn a(x: u8) -> u8 { x }\n", "the attribute"),
            (
                "pub const fn a(x: u8) -> u8 { x }\n",
                "a const, async or extern function",
            ),
            (
                "pub fn a(x: u8) -> impl Copy { x }\n",
                "an impl Trait in the signature",
            ),
            (
                "pub fn a(x: u8) -> u8 { static SEEN: u8 = 0; x }\n",
                "a static inside the body",
            ),
            (
                "pub struct U;\nimpl Drop for U {\n    fn drop(&mut self) { let x = 0; }\n}\n",
                "a Drop impl",
            ),
        ] {
            let new = base
                .replace("{ x }", "{ x; x }")
                .replace("0; x }", "0; x; x }")
                .replace("let x = 0;", "let x = 1;");
            assert!(
                why(base, &new).contains(part),
                "{base}: {}",
                why(base, &new)
            );
        }
    }

    #[test]
    fn tests_and_comments_change_nothing() {
        let base =
            "pub fn a() -> u8 { 1 }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {}\n}\n";
        let new = "/// Says more.\npub fn a() -> u8 { 1 } // same\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { assert!(true); }\n    #[test]\n    fn u() {}\n}\n";
        assert!(matches!(run(base, new), Outcome::Unchanged));
    }

    #[test]
    fn a_name_the_body_binds_is_not_taken_for_the_receiver() {
        let base = "pub struct Unit { hp: u32 }\nimpl Unit {\n    pub fn total(&self, other: &Unit) -> u32 {\n        let this = other;\n        self.hp + this.hp\n    }\n}\n";
        let text = patch(
            base,
            &base.replace("self.hp + this.hp", "self.hp + this.hp + 1"),
        );
        assert!(
            has(&text, "let this = other; __self.hp + this.hp + 1"),
            "{text}"
        );
    }

    #[test]
    fn a_method_body_with_a_self_of_its_own_rebuilds() {
        let nested = "pub struct Foo;\npub struct Bar(u8);\nimpl Foo {\n    pub fn make(&self) -> u8 {\n        impl Bar { fn mk() -> Self { Bar(2) } }\n        Bar::mk().0\n    }\n}\n";
        assert!(
            why(nested, &nested.replace("Bar::mk().0", "Bar::mk().0 + 1"))
                .contains("an impl or trait inside the body")
        );
        let item = "pub struct Foo;\nimpl Iterator for Foo {\n    type Item = u8;\n    fn next(&mut self) -> Option<Self::Item> {\n        None\n    }\n}\n";
        assert!(why(item, &item.replace("None", "Some(1)"))
            .contains("an associated type named through Self"));
    }

    #[test]
    fn a_static_lifetime_is_not_a_static() {
        let base = "pub fn name(short: bool) -> &'static str {\n    let long: &'static str = \"long\";\n    if short { \"s\" } else { long }\n}\n";
        assert!(matches!(
            run(base, &base.replace("\"s\"", "\"short\"")),
            Outcome::Patch { .. }
        ));
    }
}
