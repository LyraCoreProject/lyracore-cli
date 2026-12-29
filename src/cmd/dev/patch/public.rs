//! Rewrites a source file so the patch crate can name what the file defines: every item, field
//! and inherent method becomes `pub`. Each line stays on its line.
use proc_macro2::{LineColumn, Span};
use syn::{spanned::Spanned, Visibility};

pub struct Edit {
    pub start: usize,
    pub end: usize,
    pub text: String,
}

pub struct Offsets {
    lines: Vec<usize>,
    source: String,
}

impl Offsets {
    pub fn new(source: &str) -> Self {
        let mut lines = vec![0];
        lines.extend(source.match_indices('\n').map(|(at, _)| at + 1));
        Self {
            lines,
            source: source.to_owned(),
        }
    }

    pub fn at(&self, place: LineColumn) -> usize {
        let start = self.lines[place.line - 1];
        let line = &self.source[start..];
        start
            + line
                .char_indices()
                .nth(place.column)
                .map_or(line.len(), |(at, _)| at)
    }

    pub fn range(&self, span: Span) -> (usize, usize) {
        (self.at(span.start()), self.at(span.end()))
    }
}

pub fn apply(source: &str, mut edits: Vec<Edit>) -> String {
    edits.sort_by_key(|edit| (edit.start, edit.end));
    let mut out = String::with_capacity(source.len() + edits.len() * 4);
    let mut at = 0;
    for edit in edits {
        if edit.start < at {
            continue;
        }
        out.push_str(&source[at..edit.start]);
        out.push_str(&edit.text);
        at = edit.end;
    }
    out.push_str(&source[at..]);
    out
}

/// Names every module can use without importing them. A glob import outranks these, so an item
/// with one of these names stays closed: opened, it would change what the name means wherever
/// its module is glob-imported.
const AMBIENT: [&str; 68] = [
    "size_of",
    "size_of_val",
    "align_of",
    "align_of_val",
    "Option",
    "Some",
    "None",
    "Result",
    "Ok",
    "Err",
    "Vec",
    "String",
    "Box",
    "ToOwned",
    "ToString",
    "Clone",
    "Copy",
    "Send",
    "Sized",
    "Sync",
    "Unpin",
    "Drop",
    "Fn",
    "FnMut",
    "FnOnce",
    "drop",
    "AsRef",
    "AsMut",
    "Into",
    "From",
    "Default",
    "Iterator",
    "Extend",
    "IntoIterator",
    "DoubleEndedIterator",
    "ExactSizeIterator",
    "Eq",
    "PartialEq",
    "Ord",
    "PartialOrd",
    "Debug",
    "Hash",
    "TryFrom",
    "TryInto",
    "FromIterator",
    "bool",
    "char",
    "str",
    "u8",
    "u16",
    "u32",
    "u64",
    "u128",
    "usize",
    "i8",
    "i16",
    "i32",
    "i64",
    "i128",
    "isize",
    "f32",
    "f64",
    "std",
    "core",
    "alloc",
    "self",
    "super",
    "crate",
];

struct Public<'a> {
    offsets: &'a Offsets,
    macros: &'a std::collections::HashSet<String>,
    /// The crates the source can name without importing them.
    crates: &'a [String],
    edits: Vec<Edit>,
}

fn names(tree: &syn::UseTree, out: &mut Vec<String>) {
    match tree {
        syn::UseTree::Path(path) => names(&path.tree, out),
        syn::UseTree::Name(name) => out.push(name.ident.to_string()),
        syn::UseTree::Rename(rename) => out.push(rename.ident.to_string()),
        syn::UseTree::Group(group) => group.items.iter().for_each(|tree| names(tree, out)),
        syn::UseTree::Glob(_) => {}
    }
}

impl Public<'_> {
    fn open(&mut self, vis: &Visibility, first: Span) {
        match vis {
            Visibility::Public(_) => {}
            Visibility::Restricted(restricted) => {
                let start = self.offsets.at(restricted.pub_token.span.start());
                let end = self.offsets.at(restricted.paren_token.span.close().end());
                self.edits.push(Edit {
                    start,
                    end,
                    text: "pub".into(),
                });
            }
            Visibility::Inherited => {
                let start = self.offsets.at(first.start());
                self.edits.push(Edit {
                    start,
                    end: start,
                    text: "pub ".into(),
                });
            }
        }
    }

    /// A macro's own `pub(crate)` items would otherwise stay closed to the patch crate.
    fn restricted(&mut self, stream: proc_macro2::TokenStream) {
        let tokens: Vec<proc_macro2::TokenTree> = stream.into_iter().collect();
        for (at, token) in tokens.iter().enumerate() {
            let proc_macro2::TokenTree::Group(group) = token else {
                continue;
            };
            let scoped = group.delimiter() == proc_macro2::Delimiter::Parenthesis
                && matches!(group.stream().into_iter().next(),
                    Some(proc_macro2::TokenTree::Ident(first)) if first == "crate" || first == "super" || first == "in");
            let after_pub = at > 0
                && matches!(&tokens[at - 1], proc_macro2::TokenTree::Ident(ident) if ident == "pub");
            if scoped && after_pub {
                let start = self.offsets.at(group.span_open().start());
                let end = self.offsets.at(group.span_close().end());
                self.edits.push(Edit {
                    start,
                    end,
                    text: String::new(),
                });
            } else {
                self.restricted(group.stream());
            }
        }
    }

    fn named(&mut self, ident: &syn::Ident, vis: &Visibility, first: Span) {
        if !AMBIENT.iter().any(|name| ident == name)
            && !self.crates.iter().any(|name| ident == name)
        {
            self.open(vis, first);
        }
    }

    /// The statics `thread_local!` declares, which a patched function must share with the base.
    fn locals(&mut self, stream: proc_macro2::TokenStream) {
        let tokens: Vec<proc_macro2::TokenTree> = stream.into_iter().collect();
        for (at, token) in tokens.iter().enumerate() {
            let proc_macro2::TokenTree::Ident(ident) = token else {
                continue;
            };
            let open = at > 0
                && matches!(&tokens[at - 1], proc_macro2::TokenTree::Ident(before) if before == "pub");
            let scoped = at > 0 && matches!(&tokens[at - 1], proc_macro2::TokenTree::Group(_));
            // The lifetime `'static` is a quote and then the same word.
            let lifetime = at > 0
                && matches!(&tokens[at - 1], proc_macro2::TokenTree::Punct(quote) if quote.as_char() == '\'');
            if ident == "static" && !open && !scoped && !lifetime {
                let start = self.offsets.at(ident.span().start());
                self.edits.push(Edit {
                    start,
                    end: start,
                    text: "pub ".into(),
                });
            }
        }
    }

    fn fields(&mut self, fields: &syn::Fields) {
        for field in fields {
            let first = field
                .ident
                .as_ref()
                .map_or_else(|| field.ty.span(), |ident| ident.span());
            self.open(&field.vis, first);
        }
    }
}

fn signature(sig: &syn::Signature) -> Span {
    if let Some(token) = &sig.constness {
        token.span
    } else if let Some(token) = &sig.asyncness {
        token.span
    } else if let Some(token) = &sig.unsafety {
        token.span
    } else if let Some(abi) = &sig.abi {
        abi.extern_token.span
    } else {
        sig.fn_token.span
    }
}

impl Public<'_> {
    fn visit_item(&mut self, item: &syn::Item) {
        match item {
            syn::Item::Const(item) if item.ident != "_" => {
                self.named(&item.ident, &item.vis, item.const_token.span)
            }
            syn::Item::Enum(item) => self.named(&item.ident, &item.vis, item.enum_token.span),
            syn::Item::Fn(item) => self.named(&item.sig.ident, &item.vis, signature(&item.sig)),
            syn::Item::Mod(item) => {
                self.named(
                    &item.ident,
                    &item.vis,
                    item.unsafety
                        .map_or(item.mod_token.span, |token| token.span),
                );
                if let Some((_, items)) = &item.content {
                    for item in items {
                        self.visit_item(item);
                    }
                }
            }
            syn::Item::Static(item) => self.named(&item.ident, &item.vis, item.static_token.span),
            syn::Item::Macro(item) => {
                self.restricted(item.mac.tokens.clone());
                if item.mac.path.is_ident("thread_local") {
                    self.locals(item.mac.tokens.clone());
                }
            }
            // Only `pub(crate)` imports open: the whole crate already sees those, so nothing in it changes.
            syn::Item::Use(item) if matches!(&item.vis, Visibility::Restricted(to) if to.path.is_ident("crate")) =>
            {
                let mut leaves = Vec::new();
                names(&item.tree, &mut leaves);
                if !leaves.iter().any(|leaf| self.macros.contains(leaf)) {
                    self.open(&item.vis, item.use_token.span);
                }
            }
            syn::Item::Struct(item) => {
                self.named(&item.ident, &item.vis, item.struct_token.span);
                self.fields(&item.fields);
            }
            syn::Item::Trait(item) => {
                let first = item
                    .unsafety
                    .map(|token| token.span)
                    .or(item.auto_token.map(|token| token.span))
                    .unwrap_or(item.trait_token.span);
                self.named(&item.ident, &item.vis, first);
            }
            syn::Item::Type(item) => self.named(&item.ident, &item.vis, item.type_token.span),
            syn::Item::Union(item) => {
                self.named(&item.ident, &item.vis, item.union_token.span);
                self.fields(&syn::Fields::Named(item.fields.clone()));
            }
            syn::Item::Impl(item) if item.trait_.is_none() => {
                for item in &item.items {
                    match item {
                        syn::ImplItem::Fn(item) => {
                            let first = item
                                .defaultness
                                .map_or(signature(&item.sig), |token| token.span);
                            self.open(&item.vis, first);
                        }
                        syn::ImplItem::Const(item) => {
                            let first = item
                                .defaultness
                                .map_or(item.const_token.span, |token| token.span);
                            self.open(&item.vis, first);
                        }
                        syn::ImplItem::Type(item) => {
                            let first = item
                                .defaultness
                                .map_or(item.type_token.span, |token| token.span);
                            self.open(&item.vis, first);
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
}

pub fn public(
    source: &str,
    macros: &std::collections::HashSet<String>,
    crates: &[String],
) -> Result<String, syn::Error> {
    let file = syn::parse_file(source)?;
    let offsets = Offsets::new(source);
    let mut public = Public {
        offsets: &offsets,
        macros,
        crates,
        edits: Vec::new(),
    };
    for item in &file.items {
        public.visit_item(item);
    }
    Ok(apply(source, public.edits))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn opened(source: &str) -> String {
        let macros = HashSet::from(["shared".to_owned()]);
        public(source, &macros, &["anyhow".to_owned()]).unwrap()
    }

    #[test]
    fn items_fields_and_inherent_methods_open_on_their_own_lines() {
        let source = "struct Unit {\n    hp: u32,\n    pub(crate) mana: u32,\n}\nimpl Unit {\n    fn heal(&mut self) {}\n}\nimpl Drop for Unit {\n    fn drop(&mut self) {}\n}\nenum Kind { A { x: u8 } }\npub(super) const fn two() -> u8 { 2 }\nmod inner {\n    fn deep() {}\n}\n";
        let expected = "pub struct Unit {\n    pub hp: u32,\n    pub mana: u32,\n}\nimpl Unit {\n    pub fn heal(&mut self) {}\n}\nimpl Drop for Unit {\n    fn drop(&mut self) {}\n}\npub enum Kind { A { x: u8 } }\npub const fn two() -> u8 { 2 }\npub mod inner {\n    pub fn deep() {}\n}\n";
        assert_eq!(opened(source), expected);
    }

    #[test]
    fn a_name_every_module_already_has_stays_closed() {
        let source = "type Result<T> = core::result::Result<T, ()>;\nfn anyhow() {}\nstruct Vec;\nfn plain() {}\n";
        let expected = "type Result<T> = core::result::Result<T, ()>;\nfn anyhow() {}\nstruct Vec;\npub fn plain() {}\n";
        assert_eq!(opened(source), expected);
    }

    #[test]
    fn only_crate_wide_imports_open_and_never_a_macro() {
        let source =
            "pub(crate) use a::B;\npub(super) use a::C;\nuse a::D;\npub(crate) use shared;\n";
        let expected = "pub use a::B;\npub(super) use a::C;\nuse a::D;\npub(crate) use shared;\n";
        assert_eq!(opened(source), expected);
    }

    #[test]
    fn items_a_macro_writes_open_where_the_macro_names_their_reach() {
        let source = "macro_rules! owned {\n    ($name:ident) => { pub(crate) fn $name() {} };\n}\nwrap! { pub(crate) use a::b; }\nthread_local! {\n    static SEEN: &'static str = \"\";\n    pub static OPEN: u8 = 0;\n}\n";
        let expected = "macro_rules! owned {\n    ($name:ident) => { pub fn $name() {} };\n}\nwrap! { pub use a::b; }\nthread_local! {\n    pub static SEEN: &'static str = \"\";\n    pub static OPEN: u8 = 0;\n}\n";
        assert_eq!(opened(source), expected);
    }
}
