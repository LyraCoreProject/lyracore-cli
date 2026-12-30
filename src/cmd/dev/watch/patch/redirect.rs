//! Give the changed body the original arguments, before binding destructured patterns.
use super::public::Edit;
use quote::ToTokens;
use syn::{spanned::Spanned, FnArg, Pat, Signature};

/// A function with more arguments than this has no redirect.
pub(super) const ARGUMENTS: usize = 24;

/// The lines for the macro in `dispatch.rs.in`, one for each number of arguments.
pub(super) fn calls() -> String {
    (0..=ARGUMENTS)
        .map(|count| {
            let args: Vec<_> = (0..count).map(|n| format!("a{n} A{n}")).collect();
            format!("        call{count}({});\n", args.join(", "))
        })
        .collect()
}

pub(super) fn insert(sig: &Signature, block: &syn::Block, slot: u32, edits: &mut Vec<Edit>) {
    let mut args = Vec::new();
    let mut bind = String::new();
    for (index, input) in sig.inputs.iter().enumerate() {
        match input {
            FnArg::Receiver(_) => args.push("self".into()),
            FnArg::Typed(input) => {
                if let Pat::Ident(name) = &*input.pat {
                    if name.by_ref.is_none() && name.subpat.is_none() {
                        args.push(name.ident.to_string());
                        continue;
                    }
                }
                let arg = format!("__lyra_arg_{index}");
                let pattern = input.pat.to_token_stream();
                bind += &format!("let {pattern} = {arg};");
                let start = input.pat.span().byte_range().start;
                let end = input.colon_token.span.byte_range().start;
                edits.push(Edit {
                    start,
                    end,
                    text: arg.clone(),
                });
                args.push(arg);
            }
        }
    }
    let start = block.brace_token.span.open().byte_range().end;
    // The compiler reads this text in every function on every whole build, so it is short. Rust
    // infers the types of the replacement from this signature, including Self.
    let text = format!(
        "if let Some(__lyra_rule) = crate::__lyra_live::lookup({slot}) {{\
            return __lyra_rule.call{}({});\
        }}{bind}",
        args.len(),
        args.join(",")
    );
    edits.push(Edit {
        start,
        end: start,
        text,
    });
}
