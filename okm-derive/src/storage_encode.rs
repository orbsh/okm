//! `NestStorage` — the receiver derive (ADR-0010 §4): reads the same
//! `#[ok_ns(N)]` attribute every other derive uses.
//!
//! An empty struct annotated with `#[derive(NestStorage)]` +
//! `#[ok_ns(N)]` becomes a receiver host: the derive generates **no data
//! methods** (there is no document type to encode) and exactly one execution
//! surface (`serve`) — take frames, prepend the declared prefix, replay
//! on a plain byte-level engine. The host knows only its prefix; storing
//! garbage is indistinguishable from storing data.
//!
//! Same annotation discipline as `#[ok_subscribe]`: the annotation
//! declares a fact (which prefix this host serves); the macro emits the
//! implementation. The generated host wraps `okm_core::NestStorage`
//! internally — the reference implementation this derive targets.

use proc_macro2::TokenStream as TS2;
use quote::quote;
use syn::{Data, DeriveInput};

/// Parse + validate the declaration, then expand it. A malformed declaration
/// comes back as a span-carrying `syn::Error` — the caller turns it into
/// `compile_error!` on the offending token.
pub fn expand(input: DeriveInput) -> syn::Result<TS2> {
    let name = &input.ident;

    match &input.data {
        Data::Struct(s) if s.fields.is_empty() => {}
        _ => {
            return Err(syn::Error::new(
                name.span(),
                "NestStorage only supports unit/empty structs — the host carries no data",
            ))
        }
    }

    // `#[ok_ns(N)]` — the prefix this host serves. Required: a host with
    // no prefix would accept any sender's bytes into the root segment,
    // which is exactly the escape the declaration exists to make
    // inexpressible (ADR-0010 §4).
    let ns: u16 = match input.attrs.iter().find(|a| a.path().is_ident("ok_ns")) {
        Some(a) => a
            .parse_args::<syn::LitInt>()
            .map_err(|_| syn::Error::new_spanned(a, "#[ok_ns(N)] format"))?
            .base10_parse::<u16>()
            .map_err(|_| syn::Error::new_spanned(a, "ok_ns must be a u16 literal"))?,
        None => {
            return Err(syn::Error::new(
                name.span(),
                "missing #[ok_ns(N)] — the declared prefix IS the host's isolation boundary",
            ))
        }
    };
    let prefix_lit = {
        let hi = (ns >> 8) as u8;
        let lo = (ns & 0xff) as u8;
        quote! { &[#hi, #lo] }
    };

    Ok(quote! {
        impl #name {
            /// The declared namespace prefix this host serves (big-endian
            /// `[ns 2B]`, same encoding as `Document::NS_PREFIX`).
            pub const NS_PREFIX: &'static [u8] = #prefix_lit;

            /// Bind the host to a real engine and start serving: returns
            /// the sender endpoints (`VirtualHandle`). The engine is held
            /// behind the host's single-writer mutex; every key entering
            /// it is `[NS_PREFIX][sender bytes]` — the prefix escape is
            /// not expressible from the outside (ADR-0010 §4).
            pub fn serve<S: ::okm_core::SharedVirtualStorage + Send + Sync + 'static>(
                engine: S,
            ) -> ::okm_core::VirtualHandle {
                let (host, handle) = ::okm_core::NestStorage::new(engine, Self::NS_PREFIX);
                host.serve();
                handle
            }
        }
    })
}
