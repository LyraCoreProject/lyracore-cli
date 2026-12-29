//! Give the changed body the original arguments, before binding destructured patterns.
use super::public::Edit;
use quote::ToTokens;
use syn::{spanned::Spanned, FnArg, Pat, Signature};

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
    let types = vec!["_"; args.len()].join(",");
    let args = args.join(",");
    let start = block.brace_token.span.open().byte_range().end;
    // Rust infers both sides of the function pointer from this signature, including Self.
    let text = format!(
        "if let Some(__lyra_ptr) = crate::__lyra_live::lookup({slot}) {{\
            let __lyra_guard = crate::__lyra_live::Call;\
            let __lyra_fn = unsafe {{ ::std::mem::transmute::<_,unsafe fn({types})->_>(__lyra_ptr) }};\
            let __lyra_result = unsafe {{ __lyra_fn({args}) }};\
            ::std::mem::forget(__lyra_guard);\
            return __lyra_result;\
        }}{bind}"
    );
    edits.push(Edit {
        start,
        end: start,
        text,
    });
}
