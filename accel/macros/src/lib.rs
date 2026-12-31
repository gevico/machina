#![forbid(unsafe_code)]

use proc_macro::TokenStream;
use quote::quote;
use syn::{parse_macro_input, ItemFn, Result};

/// Annotate a function with the host JIT ABI.
///
/// Emits two copies of the function, selected by `cfg`:
/// `extern "sysv64"` on x86_64 and `extern "C"` elsewhere. All
/// other attributes, the visibility, unsafety, generics and the
/// body are preserved on both copies.
#[proc_macro_attribute]
pub fn jit_abi(_attr: TokenStream, item: TokenStream) -> TokenStream {
    let input = parse_macro_input!(item as ItemFn);
    expand_jit_abi(&input)
        .unwrap_or_else(|err| err.to_compile_error())
        .into()
}

fn expand_jit_abi(input: &ItemFn) -> Result<proc_macro2::TokenStream> {
    if input.sig.abi.is_some() {
        return Err(syn::Error::new(
            input.sig.fn_token.span,
            "#[jit_abi]: function already declares an explicit ABI",
        ));
    }

    let ItemFn {
        attrs,
        vis,
        sig,
        block,
    } = input;

    let sysv_sig = {
        let mut sig = sig.clone();
        sig.abi = Some(syn::parse_quote!(extern "sysv64"));
        sig
    };
    let c_sig = {
        let mut sig = sig.clone();
        sig.abi = Some(syn::parse_quote!(extern "C"));
        sig
    };

    Ok(quote! {
        #(#attrs)*
        #[cfg(target_arch = "x86_64")]
        #vis #sysv_sig #block

        #(#attrs)*
        #[cfg(not(target_arch = "x86_64"))]
        #vis #c_sig #block
    })
}
