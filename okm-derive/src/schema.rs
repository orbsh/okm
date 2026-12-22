//! Schema IR for `DocumentEncode` — parse once, emit many.
//!
//! `parse_schema` turns the derive input into a validated `DocumentSchema`
//! (attributes, payload field encoders, index declarations). All attribute
//! parsing and all compile-time validation happens here; the emit functions
//! in `document_encode.rs` consume the schema and only generate code.
//!
//! The IR holds pre-compiled `TokenStream` fragments (enc/dec/width): the
//! macro's discipline is mechanical expansion of declaration info, and the
//! per-kind encoding snippets ARE that expansion — re-deriving them as a
//! structured enum would only move `field_encoders`'s match without
//! changing its nature.

use proc_macro2::{Delimiter, TokenStream as TS2, TokenTree};
use quote::{quote, ToTokens};
use syn::{Data, DeriveInput, Fields};
/// One parsed `#[ok_index(...)]` declaration. The attribute body uses
/// struct-ish syntax that `syn::Meta` does not cover, so it is parsed at
/// the token-stream level: `Ident` + brace group, with `(fields|includes|
/// key)` paren groups inside, comma-separated across multiple indexes.
pub(crate) struct IdxDecl {
    pub ident: syn::Ident,
    pub fields: Vec<String>,
    pub includes: Vec<String>,
    pub key: Vec<String>,
    /// Function-index function path (empty = plain field index): the
    /// single token inside `func(...)` is spliced verbatim into the
    /// generated `KvIndex` impl, which calls it as `#path(&document)`.
    pub func: String,
    /// Partial-index predicate path (empty = full index): the token
    /// inside `where(...)`, called as `#path(&document)` from the
    /// generated `KvIndex::admits` override. `false` = the document
    /// contributes no entries to this index. Applies to plain AND
    /// function indexes.
    pub filter: String,
    /// `deprecated` flag on the declaration: the slot stays reserved
    /// (declaration order is a persistent contract — removing the entry
    /// would shift every later slot onto stale data), but no write path,
    /// scan surface, or marker struct is generated. Stale entries from
    /// before the deprecation are cleared by `Collection::prune_deprecated_slots`.
    pub deprecated: bool,
}

pub(crate) fn parse_index_attr(attr: &syn::Attribute) -> syn::Result<Vec<IdxDecl>> {
    let mut out = Vec::new();
    let ts: Vec<TokenTree> = attr.to_token_stream().into_iter().collect();
    // Shape: `#[ok_index(…)]` — take the top-level Bracket group, then the
    // inner Parenthesis group (the attribute arguments).
    let outer = ts
        .iter()
        .find_map(|t| match t {
            TokenTree::Group(g) if g.delimiter() == Delimiter::Bracket => Some(g.stream()),
            _ => None,
        })
        .ok_or_else(|| syn::Error::new_spanned(attr, "ok_index: missing attribute brackets"))?;
    let body = outer
        .into_iter()
        .find_map(|t| match t {
            TokenTree::Group(g) if g.delimiter() == Delimiter::Parenthesis => Some(g.stream()),
            _ => None,
        })
        .ok_or_else(|| syn::Error::new_spanned(attr, "ok_index: missing argument parentheses"))?;
    let ts: Vec<TokenTree> = body.into_iter().collect();

    let mut i = 0usize;
    while i < ts.len() {
        // Skip commas between index declarations.
        if matches!(&ts[i], TokenTree::Punct(p) if p.as_char() == ',') {
            i += 1;
            continue;
        }
        // Expect: index name (Ident).
        let ident = match &ts[i] {
            TokenTree::Ident(id) => id.clone(),
            t => {
                return Err(syn::Error::new_spanned(
                    t,
                    format!("ok_index: expected index name Ident, got {t}"),
                ))
            }
        };
        i += 1;
        // Optional `deprecated` marker BEFORE the brace group.
        let mut deprecated = matches!(&ts.get(i), Some(TokenTree::Ident(id)) if id == "deprecated");
        if deprecated {
            i += 1;
        }
        // Expect: { … } brace group.
        let body = match ts.get(i) {
            Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Brace => g.stream(),
            t => {
                return Err(syn::Error::new(
                    t.map_or_else(|| ident.span(), TokenTree::span),
                    format!("ok_index[{ident}]: expected {{ fields(…) }} block, got {t:?}"),
                ))
            }
        };
        i += 1;
        // Optional `deprecated` marker AFTER the brace group (trailing) —
        // skip the separating comma first.
        if matches!(&ts.get(i), Some(TokenTree::Punct(p)) if p.as_char() == ',') {
            i += 1;
        }
        if !deprecated && matches!(&ts.get(i), Some(TokenTree::Ident(id)) if id == "deprecated") {
            deprecated = true;
            i += 1;
        }

        // Inside: fields(a, b), includes(c) — Ident + paren group pairs,
        // comma-separated.
        let mut fields = Vec::new();
        let mut includes = Vec::new();
        let mut key = Vec::new();
        let mut func = String::new();
        let mut filter = String::new();
        let toks: Vec<TokenTree> = body.into_iter().collect();
        let mut j = 0usize;
        while j < toks.len() {
            let (kw, kw_tok) = match &toks[j] {
                TokenTree::Ident(id) => (id.to_string(), id.clone()),
                t => {
                    return Err(syn::Error::new_spanned(
                        t,
                        format!("ok_index[{ident}]: expected fields/includes/key, got {t}"),
                    ))
                }
            };
            let list: Vec<String> = match toks.get(j + 1) {
                Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis => {
                    let mut list = Vec::new();
                    for t in g.stream() {
                        match t {
                            TokenTree::Ident(id) => list.push(id.to_string()),
                            TokenTree::Punct(_) => {}
                            t => {
                                let msg = format!("ok_index[{ident}].{kw}: illegal token {t}");
                                return Err(syn::Error::new_spanned(&t, msg));
                            }
                        }
                    }
                    list
                }
                t => {
                    return Err(syn::Error::new(
                        t.map_or_else(|| ident.span(), TokenTree::span),
                        format!("ok_index[{ident}].{kw}: expected paren group, got {t:?}"),
                    ))
                }
            };
            match kw.as_str() {
                "fields" => fields = list,
                "includes" => includes = list,
                "key" => key = list,
                "func" => {
                    // func(path) — the function path spliced verbatim into
                    // the generated impl (called as `path(&document)`).
                    if list.len() != 1 {
                        return Err(syn::Error::new_spanned(
                            &kw_tok,
                            format!("ok_index[{ident}].func: expected exactly one function path"),
                        ));
                    }
                    func = list[0].clone();
                }
                "where" => {
                    // where(predicate) — partial-index predicate, called as
                    // `predicate(&document)` from the generated `admits`
                    // override. Legal on plain AND function indexes
                    // (row membership is orthogonal to the sort segment).
                    if list.len() != 1 {
                        return Err(syn::Error::new_spanned(
                            &kw_tok,
                            format!("ok_index[{ident}].where: expected exactly one predicate path"),
                        ));
                    }
                    filter = list[0].clone();
                }
                other => {
                    return Err(syn::Error::new_spanned(
                        &kw_tok,
                        format!(
                            "ok_index[{ident}]: unknown key {other} (supported: fields/includes/key/func/where)"
                        ),
                    ))
                }
            }
            j += 2;
            // Skip trailing comma.
            if matches!(toks.get(j), Some(TokenTree::Punct(p)) if p.as_char() == ',') {
                j += 1;
            }
        }
        // Function-index regime: the entry's sort segment is the function
        // result, not payload fields — fields/includes would have no place
        // in the wire. `fields` stays empty there, so the emptiness check
        // applies only to plain field indexes.
        if !func.is_empty() {
            if !fields.is_empty() || !includes.is_empty() {
                return Err(syn::Error::new(
                    ident.span(),
                    format!(
                        "ok_index[{ident}]: func(...) and fields/includes are exclusive — the function result IS the sort segment"
                    ),
                ));
            }
        } else if fields.is_empty() && !deprecated {
            return Err(syn::Error::new(
                ident.span(),
                format!("ok_index[{ident}]: fields must not be empty"),
            ));
        }
        // key(...) prefix validation happens at encode time (the generated
        // encode_prefix_named match panics on non-prefix names), same
        // discipline as the edge macro's ok_head.
        out.push(IdxDecl {
            ident,
            fields,
            includes,
            key,
            func,
            filter,
            deprecated,
        });
    }
    Ok(out)
}

/// Parse `#[ok_reduce(name { group(a, b) })]` — same Ident + brace
/// shape as one `ok_index` declaration, only the keyword set differs.
pub(crate) fn parse_reduce_attr(attr: &syn::Attribute) -> syn::Result<ReduceDecl> {
    let ts: Vec<TokenTree> = attr.to_token_stream().into_iter().collect();
    let outer = ts
        .iter()
        .find_map(|t| match t {
            TokenTree::Group(g) if g.delimiter() == Delimiter::Bracket => Some(g.stream()),
            _ => None,
        })
        .ok_or_else(|| syn::Error::new_spanned(attr, "ok_reduce: missing attribute brackets"))?;
    let body = outer
        .into_iter()
        .find_map(|t| match t {
            TokenTree::Group(g) if g.delimiter() == Delimiter::Parenthesis => Some(g.stream()),
            _ => None,
        })
        .ok_or_else(|| syn::Error::new_spanned(attr, "ok_reduce: missing argument parentheses"))?;
    let toks: Vec<TokenTree> = body.into_iter().collect();

    let ident = match toks.first() {
        Some(TokenTree::Ident(id)) => id.clone(),
        t => {
            return Err(syn::Error::new_spanned(
                attr,
                format!("ok_reduce: expected reduce name Ident, got {t:?}"),
            ))
        }
    };
    // Optional field argument for the preset combinators:
    // `Sum(title_len) { group(..) }` / `HighWater(id)`. `Count` takes none.
    let mut iter = toks.iter().skip(1).peekable();
    let field: Option<String> = match iter.peek() {
        Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis => {
            let ftoks: Vec<TokenTree> = g.stream().into_iter().collect();
            let f = match ftoks.as_slice() {
                [TokenTree::Ident(f)] => Some(f.to_string()),
                _ => {
                    return Err(syn::Error::new(
                        g.span(),
                        format!("ok_reduce[{ident}]: expected exactly one field name in (...)"),
                    ))
                }
            };
            iter.next(); // consume the field-argument group
            f
        }
        _ => None,
    };
    if field.is_some() && !matches!(ident.to_string().as_str(), "Sum" | "HighWater" | "LowWater") {
        return Err(syn::Error::new(
            ident.span(),
            format!(
                "ok_reduce[{ident}]: field argument only applies to the preset combinators Sum/HighWater/LowWater"
            ),
        ));
    }
    if field.is_none() && matches!(ident.to_string().as_str(), "Sum" | "HighWater" | "LowWater") {
        return Err(syn::Error::new(
            ident.span(),
            format!("ok_reduce[{ident}]: preset combinator requires a field argument, e.g. {ident}(field_name)"),
        ));
    }
    if field.is_some() && ident == "Count" {
        return Err(syn::Error::new(
            ident.span(),
            "ok_reduce[Count]: takes no field argument — it counts rows",
        ));
    }
    let group_body = match iter.next() {
        // `{ group(…) }` block; ABSENT for the no-group (whole-table,
        // single-group) declaration — `#[ok_reduce(Count)]` (ADR-0023).
        Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Brace => Some(g.stream()),
        Some(t) => {
            return Err(syn::Error::new_spanned(
                t,
                format!("ok_reduce[{ident}]: expected {{ group(…) }} block, got {t:?}"),
            ))
        }
        None => None,
    };
    let group = match group_body {
        None => Vec::new(),
        Some(group_body) => {
            let gtoks: Vec<TokenTree> = group_body.into_iter().collect();
            let (kw, kw_tok) = match gtoks.first() {
                Some(TokenTree::Ident(id)) => (id.to_string(), id.clone()),
                t => {
                    return Err(syn::Error::new(
                        t.map_or_else(|| ident.span(), TokenTree::span),
                        format!("ok_reduce[{ident}]: expected group(...), got {t:?}"),
                    ))
                }
            };
            if kw != "group" {
                return Err(syn::Error::new_spanned(
                    &kw_tok,
                    format!("ok_reduce[{ident}]: unknown key {kw} (supported: group)"),
                ));
            }
            let group: Vec<String> = match gtoks.get(1) {
                Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis => {
                    let mut group = Vec::new();
                    for t in g.stream() {
                        match t {
                            TokenTree::Ident(id) => group.push(id.to_string()),
                            TokenTree::Punct(_) => {}
                            t => {
                                let msg = format!("ok_reduce[{ident}].group: illegal token {t}");
                                return Err(syn::Error::new_spanned(&t, msg));
                            }
                        }
                    }
                    group
                }
                t => {
                    return Err(syn::Error::new(
                        t.map_or_else(|| ident.span(), TokenTree::span),
                        format!("ok_reduce[{ident}]: expected paren group, got {t:?}"),
                    ))
                }
            };
            group
        }
    };
    Ok(ReduceDecl {
        logic: ident.to_string(),
        ident,
        group,
        field,
    })
}

/// Is this payload field variable-width (no static width)? Width-0 kinds:
/// `String` (raw UTF-8 in the index segment) and `VarInt<T>` (LEB128). Both
/// are cold-segment TLV fields in the payload; in an index segment they are
/// naked bytes with no frame, hence the last-position rule.
fn variable_width(fs: &[FieldSchema], name_strs: &[String], n: &str) -> bool {
    fs.iter()
        .zip(name_strs)
        .find(|(_, s)| s.as_str() == n)
        .map(|(f, _)| f.width.to_string() == "0")
        .unwrap_or(false)
}

/// Payload-side field encoder record: u8/u16/u32/u64 BE and `[u8; N]`.
/// `String` is the variable-length kind (TLV `len` is the prefix);
/// `Reverse<T>` applies the descending-order bit-flip of `T`.
///
/// `dec_val` is a BLOCK EXPRESSION that reads the field's value from
/// `b[offset..]`, advances `offset` past it, and yields the value — the
/// uniform shape decode needs for the default-filling `if` branches.
pub(crate) struct FieldSchema {
    pub ident: syn::Ident,
    /// Rust type as written (normalized string), for the document-map bridge
    /// to emit exact casts (`Variant::Uint` -> `u32 as u32` etc.).
    pub ty_str: String,
    pub enc: TS2,
    pub dec: TS2,
    pub width: TS2,
    /// TLV frame `len` expression: the declared width for fixed-width kinds,
    /// the actual value byte length for variable-length kinds (`String`).
    pub len_expr: TS2,
    /// `okm_core::FieldType` variant path, for the FieldDesc table (None = unsupported).
    pub kind: Option<TS2>,
    /// Hot/cold split: `true` = fixed-width hot segment (contiguous region
    /// after the document header, O(1) offsets); `false` = variable-width cold
    /// segment (TLV frames, tag = declaration index). Width 0 == cold.
    pub hot: bool,
    /// Expression producing the field's default value — used when a
    /// payload written by an older layout version lacks this field
    /// (append-only evolution fills the tail with defaults). From
    /// `#[ok_default(expr)]`, else `<T as Default>::default()`.
    pub default_expr: TS2,
    /// Exportable const literal (Some only when #[ok_default] is a plain
    /// literal or `"x".to_string()`); feeds the Document::DEFAULTS const for
    /// the dynamic reader's version migration.
    pub default_lit: Option<TS2>,
    /// `#[ok_len(N)]` — expected element count of a `Vector<T>` field
    /// (embedding dims known to the app). A decode-time check, not a wire
    /// constraint: the frame carries its own count. None = unrestricted.
    pub ok_len: Option<usize>,
    /// `#[ok_redact]` — export this field's column as NULL (ADR-0069 §4). The
    /// default for a `Secret` field is the ciphertext it already holds; redaction
    /// is the opt-out for a value that must not leave the store at all.
    pub redact: bool,
}

/// Encoded width of a plain primitive type name (for `Reverse<T>` fields —
/// same width as the unwrapped encoding).
fn inner_w(ty: &str, span: &syn::Type) -> syn::Result<TS2> {
    match ty {
        "u8" | "i8" => Ok(quote! { 1 }),
        "u16" | "i16" => Ok(quote! { 2 }),
        "u32" | "i32" => Ok(quote! { 4 }),
        "u64" | "i64" => Ok(quote! { 8 }),
        other => Err(syn::Error::new_spanned(
            span,
            format!("Reverse<{other}>: inner type not on the Reversible whitelist"),
        )),
    }
}

/// FieldType of a plain primitive type name (Reverse keeps the inner kind —
/// the wire is still a fixed-width integer, just bit-flipped).
fn inner_kind(ty: &str, span: &syn::Type) -> syn::Result<TS2> {
    match ty {
        "u8" | "i8" => Ok(quote! { ::okm_core::FieldType::U8 }),
        "u16" | "i16" => Ok(quote! { ::okm_core::FieldType::U16 }),
        "u32" | "i32" => Ok(quote! { ::okm_core::FieldType::U32 }),
        "u64" | "i64" => Ok(quote! { ::okm_core::FieldType::U64 }),
        other => Err(syn::Error::new_spanned(
            span,
            format!("Reverse<{other}>: inner type not on the Reversible whitelist"),
        )),
    }
}

/// Rewrite a `self.<field>` encoder into a value encoder over a binding named
/// `v`, by token substitution.
///
/// The index-prefix builder holds a VALUE, not a document, and every field kind
/// already has exactly one encoding definition (the payload's, reused by
/// `__okm_encode_named` for index segments). Duplicating that match per kind
/// would let the two drift, so the snippet is rewritten instead — groups are
/// rewritten recursively, since the arms wrap their bodies in blocks.
pub(crate) fn value_encoder(enc: &TS2, field: &syn::Ident) -> TS2 {
    let toks: Vec<TokenTree> = enc.clone().into_iter().collect();
    let mut out = TS2::new();
    let mut i = 0usize;
    while i < toks.len() {
        let hit = i + 2 < toks.len()
            && matches!(&toks[i], TokenTree::Ident(id) if id == "self")
            && matches!(&toks[i + 1], TokenTree::Punct(p) if p.as_char() == '.')
            && matches!(&toks[i + 2], TokenTree::Ident(id) if id == field);
        if hit {
            out.extend(std::iter::once(TokenTree::Ident(proc_macro2::Ident::new(
                "v",
                field.span(),
            ))));
            i += 3;
            continue;
        }
        match &toks[i] {
            TokenTree::Group(g) => {
                let mut ng =
                    proc_macro2::Group::new(g.delimiter(), value_encoder(&g.stream(), field));
                ng.set_span(g.span());
                out.extend(std::iter::once(TokenTree::Group(ng)));
            }
            other => out.extend(std::iter::once(other.clone())),
        }
        i += 1;
    }
    out
}

fn field_encoders(named: &syn::FieldsNamed, ctx: &str) -> syn::Result<Vec<FieldSchema>> {
    let mut fs: Vec<FieldSchema> = Vec::new();
    for f in named.named.iter() {
        // Internal invariant: `syn::FieldsNamed` holds only named fields, so
        // every field carries an ident.
        #[allow(clippy::unwrap_used, clippy::unwrap_in_result)]
        let id = f.ident.clone().unwrap();
        let ty = &f.ty;
        let ty_str = quote!(#ty).to_string().replace(' ', "");
        // #[ok_default(expr)] or #[ok_default = expr] — value used when an
        // older-layout payload lacks this field (append-only schema
        // evolution). Optional; fallback is `<T as Default>::default()`.
        // #[ok_redact] — a path-only marker: the field's export column is NULL.
        let redact = f.attrs.iter().any(|a| a.path().is_ident("ok_redact"));
        let ok_default: Option<TS2> = match f.attrs.iter().find(|a| a.path().is_ident("ok_default"))
        {
            Some(a) => {
                // `#[ok_default(expr)]` / `#[ok_default = expr]`: a positional expression;
                // `#[ok_default(expr = ...)]`: the named form. Try positional FIRST — a
                // nested-meta parse of a bare literal errors by design, so propagating it
                // before this fallback would reject the documented positional form.
                let positional = a.parse_args::<syn::Expr>().ok().map(|x| quote! { #x });
                let expr = match positional {
                    Some(x) => Some(x),
                    None => {
                        let mut e = None;
                        if a.meta.require_list().is_ok() {
                            a.parse_nested_meta(|meta| {
                                if meta.path.is_ident("expr") {
                                    e = Some(meta.value()?.parse::<syn::Expr>()?);
                                }
                                Ok(())
                            })
                            .map_err(|err| {
                                syn::Error::new_spanned(a, format!("ok_default: {err}"))
                            })?;
                        }
                        e.map(|x| quote! { #x })
                    }
                };
                Some(expr.ok_or_else(|| {
                    syn::Error::new_spanned(
                        a,
                        "ok_default: expected `#[ok_default(expr)]` or `#[ok_default = expr]`",
                    )
                })?)
            }
            None => None,
        };
        // #[ok_len(N)] — Vector element-count expectation (decode check).
        let _ok_len: Option<usize> = match f.attrs.iter().find(|a| a.path().is_ident("ok_len")) {
            Some(a) => Some(
                a.parse_args::<syn::LitInt>()
                    .map_err(|_| syn::Error::new_spanned(a, "ok_len: expected `#[ok_len(N)]`"))?
                    .base10_parse::<usize>()
                    .map_err(|_| syn::Error::new_spanned(a, "ok_len: N must be a usize literal"))?,
            ),
            None => None,
        };
        // Literal detection: `#[ok_default(3)]` etc. exports as data for
        // the dynamic reader; non-literal exprs stay Rust-only.
        let ok_default_lit: Option<TS2> = ok_default.as_ref().and_then(|e| {
            syn::parse2::<syn::Expr>(e.clone())
                .ok()
                .and_then(|x| match x {
                    syn::Expr::Lit(l) => match l.lit {
                        syn::Lit::Int(i) => Some(quote! { ::okm_core::field::DefaultValueConst::I64(#i) }),
                        syn::Lit::Float(fl) => {
                            Some(quote! { ::okm_core::field::DefaultValueConst::F64(#fl) })
                        }
                        syn::Lit::Bool(b) => {
                            Some(quote! { ::okm_core::field::DefaultValueConst::Bool(#b) })
                        }
                        syn::Lit::Str(st) => Some(quote! {
                            ::okm_core::field::DefaultValueConst::Str(#st)
                        }),
                        _ => None,
                    },
                    // `"eu".to_string()` on a str literal: the idiomatic
                    // String default — export the inner literal.
                    syn::Expr::MethodCall(mc)
                        if mc.method == "to_string"
                            && matches!(*mc.receiver, syn::Expr::Lit(ref l) if matches!(l.lit, syn::Lit::Str(_))) =>
                    {
                        match *mc.receiver {
                            syn::Expr::Lit(l) => match l.lit {
                                syn::Lit::Str(st) => Some(quote! {
                                    ::okm_core::field::DefaultValueConst::Str(#st)
                                }),
                                _ => None,
                            },
                            _ => None,
                        }
                    }
                    _ => None,
                })
        });
        // #[ok_offset(base = <i64 literal>)] — the Offset wrapper's static
        // base, required exactly when the type is Offset-shaped.
        let offset_base: Option<i64> = match f.attrs.iter().find(|a| a.path().is_ident("ok_offset"))
        {
            Some(a) => {
                let mut b = None;
                // Surface malformed inner syntax instead of reporting "missing base".
                if a.meta.require_list().is_ok() {
                    a.parse_nested_meta(|meta| {
                        if meta.path.is_ident("base") {
                            let v: syn::LitInt = meta.value()?.parse()?;
                            b = Some(v.base10_parse::<i64>().map_err(|_| {
                                syn::Error::new_spanned(
                                    &v,
                                    "ok_offset: base must be an i64 literal",
                                )
                            })?);
                        }
                        Ok(())
                    })
                    .map_err(|err| syn::Error::new_spanned(a, format!("ok_offset: {err}")))?;
                }
                Some(b.ok_or_else(|| {
                    syn::Error::new_spanned(a, "ok_offset: missing `base = <i64>`")
                })?)
            }
            None => None,
        };
        // #[ok_len(N)] — Vector element-count expectation (decode check).
        let ok_len: Option<usize> = match f.attrs.iter().find(|a| a.path().is_ident("ok_len")) {
            Some(a) => Some(
                a.parse_args::<syn::LitInt>()
                    .map_err(|_| syn::Error::new_spanned(a, "ok_len: expected `#[ok_len(N)]`"))?
                    .base10_parse::<usize>()
                    .map_err(|_| syn::Error::new_spanned(a, "ok_len: N must be a usize literal"))?,
            ),
            None => None,
        };
        let (enc, dec, width, len_expr, kind) = match ty_str.as_str() {
            "u64" => (
                quote! { buf.extend_from_slice(&self.#id.to_be_bytes()); },
                quote! {{ let v = u64::from_be_bytes(b[offset..offset+8].try_into().unwrap()); offset += 8; v }},
                quote! { 8 },
                quote! { 8 },
                Some(quote! { ::okm_core::FieldType::U64 }),
            ),
            // Signed integers: the wire is the same fixed-width BE bytes
            // as the unsigned kind (two's complement IS the BE encoding);
            // only the Rust-side decode type differs. The shared FieldType
            // kind keeps the wire layout honest — the sign lives in the
            // reader's interpretation, not in new wire kinds.
            "i64" => (
                quote! { buf.extend_from_slice(&self.#id.to_be_bytes()); },
                quote! {{ let v = i64::from_be_bytes(b[offset..offset+8].try_into().unwrap()); offset += 8; v }},
                quote! { 8 },
                quote! { 8 },
                Some(quote! { ::okm_core::FieldType::U64 }),
            ),
            "i32" => (
                quote! { buf.extend_from_slice(&self.#id.to_be_bytes()); },
                quote! {{ let v = i32::from_be_bytes(b[offset..offset+4].try_into().unwrap()); offset += 4; v }},
                quote! { 4 },
                quote! { 4 },
                Some(quote! { ::okm_core::FieldType::U32 }),
            ),
            "i16" => (
                quote! { buf.extend_from_slice(&self.#id.to_be_bytes()); },
                quote! {{ let v = i16::from_be_bytes(b[offset..offset+2].try_into().unwrap()); offset += 2; v }},
                quote! { 2 },
                quote! { 2 },
                Some(quote! { ::okm_core::FieldType::U16 }),
            ),
            "i8" => (
                quote! { buf.push(self.#id as u8); },
                quote! {{ let v = b[offset] as i8; offset += 1; v }},
                quote! { 1 },
                quote! { 1 },
                Some(quote! { ::okm_core::FieldType::U8 }),
            ),
            "u32" => (
                quote! { buf.extend_from_slice(&self.#id.to_be_bytes()); },
                quote! {{ let v = u32::from_be_bytes(b[offset..offset+4].try_into().unwrap()); offset += 4; v }},
                quote! { 4 },
                quote! { 4 },
                Some(quote! { ::okm_core::FieldType::U32 }),
            ),
            "u16" => (
                quote! { buf.extend_from_slice(&self.#id.to_be_bytes()); },
                quote! {{ let v = u16::from_be_bytes(b[offset..offset+2].try_into().unwrap()); offset += 2; v }},
                quote! { 2 },
                quote! { 2 },
                Some(quote! { ::okm_core::FieldType::U16 }),
            ),
            "u8" => (
                quote! { buf.push(self.#id); },
                quote! {{ let v = b[offset]; offset += 1; v }},
                quote! { 1 },
                quote! { 1 },
                Some(quote! { ::okm_core::FieldType::U8 }),
            ),
            _ if ty_str == "Uuid4" || ty_str == "Uuid7" => {
                // The derive already knows which one it is: emit the kind directly, because
                // `FIELDS` is a const array and a runtime `if` cannot live there.
                let kind_ty = if ty_str == "Uuid4" {
                    quote! { ::okm_core::FieldType::Uuid4 }
                } else {
                    quote! { ::okm_core::FieldType::Uuid7 }
                };
                (
                    // 16 raw bytes; the text form (hyphenated / base64) belongs to the edge.
                    quote! { buf.extend_from_slice(self.#id.as_bytes()); },
                    quote! {{
                        let mut v = [0u8; 16];
                        v.copy_from_slice(&b[offset..offset + 16]);
                        offset += 16;
                        <#ty as ::core::convert::From<[u8; 16]>>::from(v)
                    }},
                    quote! { 16 },
                    quote! { 16 },
                    Some(quote! { #kind_ty }),
                )
            }
            _ if ty_str.starts_with("[u8;") => {
                let n: usize = ty_str
                    .trim_start_matches("[u8;")
                    .trim_end_matches(']')
                    .parse()
                    .map_err(|_| {
                        syn::Error::new_spanned(ty, "[u8; N]: N must be an integer literal")
                    })?;
                let nlit = proc_macro2::Literal::usize_unsuffixed(n);
                (
                    quote! { buf.extend_from_slice(&self.#id); },
                    quote! {{
                        let mut v = [0u8; #nlit];
                        v.copy_from_slice(&b[offset..offset+#nlit]);
                        offset += #nlit;
                        v
                    }},
                    quote! { #nlit },
                    quote! { #nlit },
                    Some(quote! { ::okm_core::FieldType::FixedBytes }),
                )
            }
            _ if ty_str.starts_with("Reverse<") => {
                // Reverse<T> — bit-flipped descending-order encoding applied
                // at every destination of this field (payload value here,
                // key/index positions rejected in the key macro). Inner type
                // must be on the Reversible whitelist (compile-time check:
                // the generated code calls ::okm_core::Reversible::rev_encode).
                let inner = ty_str
                    .trim_start_matches("Reverse<")
                    .trim_end_matches('>')
                    .to_string();
                let inner_ty: syn::Type = syn::parse_str(&inner).map_err(|_| {
                    syn::Error::new_spanned(ty, format!("{ctx}: bad Reverse inner type {inner}"))
                })?;
                let w = inner_w(&inner, ty)?;
                let kind = inner_kind(&inner, ty)?;
                (
                    quote! { buf.extend_from_slice(&self.#id.encode()); },
                    quote! {{ let v = ::okm_core::Reverse(<#inner_ty as ::okm_core::Reversible>::rev_decode(&b[offset..offset+#w])); offset += #w; v }},
                    quote! { #w },
                    quote! { #w },
                    Some(kind),
                )
            }
            _ if ty_str.starts_with("VarInt<") => {
                // VarInt<T> — LEB128 variable-length unsigned integer.
                // Same regime as String: frame len is authoritative,
                // FieldDesc width is 0. T ∈ {u16, u32, u64} (u8 is already
                // minimal-width).
                let inner = ty_str
                    .trim_start_matches("VarInt<")
                    .trim_end_matches('>')
                    .to_string();
                if !matches!(inner.as_str(), "u16" | "u32" | "u64") {
                    return Err(syn::Error::new_spanned(
                        ty,
                        format!("{ctx}: VarInt<{inner}> unsupported (u16/u32/u64 only)"),
                    ));
                }
                let inner_ty: syn::Type = syn::parse_str(&inner).map_err(|_| {
                    syn::Error::new_spanned(ty, format!("{ctx}: bad VarInt inner type {inner}"))
                })?;
                (
                    quote! { buf.extend_from_slice(&self.#id.encode()); },
                    quote! {{
                        let (raw, n) = <#inner_ty as ::okm_core::VarIntEnc>::varint_decode(&b[offset..]);
                        offset += n;
                        ::okm_core::VarInt(raw)
                    }},
                    quote! { 0 },
                    // Variable-length frame: len = actual byte length.
                    quote! { self.#id.encode().len() },
                    Some(quote! { ::okm_core::FieldType::VarInt }),
                )
            }
            _ if ty_str.starts_with("Quant<") => {
                // Quant<f64, P> — fixed-point i64 wire (8 bytes, stable
                // width across P). Composes with Reverse for descending
                // float order.
                // Accepted spellings: Quant<P> (inner is always f64) and
                // the explicit Quant<f64, P>. The wire is i64 BE either way.
                let args = ty_str
                    .trim_start_matches("Quant<")
                    .trim_end_matches('>')
                    .to_string();
                let (inner, p_str) = match args.split_once(',') {
                    Some((i, p)) => (i.trim().to_string(), p.trim().to_string()),
                    None => ("f64".to_string(), args),
                };
                let p: u32 = p_str.parse().map_err(|_| {
                    syn::Error::new_spanned(
                        ty,
                        format!("{ctx}: Quant precision P must be an integer literal, got {p_str}"),
                    )
                })?;
                if inner != "f64" {
                    return Err(syn::Error::new_spanned(
                        ty,
                        format!("{ctx}: Quant<{inner}> unsupported (f64 only)"),
                    ));
                }
                let plit = proc_macro2::Literal::u32_unsuffixed(p);
                (
                    quote! { buf.extend_from_slice(&self.#id.encode()); },
                    quote! {{
                        let v = ::okm_core::Quant::<#p>::decode(&b[offset..offset+8]);
                        offset += 8;
                        v
                    }},
                    quote! { 8 },
                    quote! { 8 },
                    Some(quote! { ::okm_core::FieldType::Quant(#plit) }),
                )
            }
            _ if ty_str.starts_with("Vector<") || ty_str.starts_with("Vector <") => {
                // Vector<T> — typed homogeneous list (ADR-0015 §4): a
                // variable-length cold TLV frame, payload = [count u32 BE]
                // + count × element encoding. Element encoding by T:
                // fixed-width scalars are bare V (zero per-element
                // overhead); Str elements carry their own len (LV).
                // #[ok_len(N)] validates the count at decode (a check, not
                // a wire constraint — the frame carries its own count).
                let t_str = ty_str
                    .trim_start_matches("Vector <")
                    .trim_start_matches("Vector<")
                    .trim_end_matches('>')
                    .to_string();
                // The closed element vocabulary (a sidecar reader has no Rust
                // types to interpret an open string with, so `Elem` is an enum).
                let elem_kind = match t_str.as_str() {
                    "f32" => quote! { ::okm_core::field::Elem::F32 },
                    "u32" => quote! { ::okm_core::field::Elem::U32 },
                    "i32" => quote! { ::okm_core::field::Elem::I32 },
                    "u64" => quote! { ::okm_core::field::Elem::U64 },
                    "i64" => quote! { ::okm_core::field::Elem::I64 },
                    "String" => quote! { ::okm_core::field::Elem::Str },
                    other => {
                        return Err(syn::Error::new_spanned(
                            ty,
                            format!(
                                "{ctx}: unsupported Vector element type `{other}` (scalars: \
                                 f32/u32/i32/u64/i64; dynamic-width: String)"
                            ),
                        ));
                    }
                };
                let t_ty: syn::Type = syn::parse_str(&t_str).map_err(|e| {
                    syn::Error::new_spanned(
                        ty,
                        format!("{ctx}: bad Vector element type `{t_str}`: {e}"),
                    )
                })?;
                let (elem_enc, elem_dec, elem_fixed): (proc_macro2::TokenStream, proc_macro2::TokenStream, usize) = match t_str.as_str() {
                    "f32" | "u32" | "i32" => (
                        quote! {
                            // works for both an owned buf and a &mut alias:
                            // extend needs no re-borrow of `buf` itself
                            let mut tmp = Vec::with_capacity(4);
                            e.encode_le(&mut tmp);
                            buf.extend_from_slice(&tmp);
                        },
                        quote! {{
                            elems.push(<#t_ty as ::okm_core::VectorElem>::decode_le(&payload[p..p+4]));
                            p += 4;
                        }},
                        4usize,
                    ),
                    "u64" | "i64" => (
                        quote! {
                            let mut tmp = Vec::with_capacity(8);
                            e.encode_le(&mut tmp);
                            buf.extend_from_slice(&tmp);
                        },
                        quote! {{
                            elems.push(<#t_ty as ::okm_core::VectorElem>::decode_le(&payload[p..p+8]));
                            p += 8;
                        }},
                        8usize,
                    ),
                    "String" => (
                        quote! {{
                            let eb = e.as_bytes();
                            ::okm_core::put_len(&mut buf, eb.len());
                            buf.extend_from_slice(eb);
                        }},
                        quote! {{
                            let (l, ln) = ::okm_core::take_len(&payload[p..])
                                .expect("Vector<String> element: truncated length");
                            p += ln;
                            elems.push(String::from_utf8(payload[p..p+l].to_vec())
                                .expect("Vector<String> element is valid UTF-8"));
                            p += l;
                        }},
                        0usize,
                    ),
                    other => {
                        return Err(syn::Error::new_spanned(
                            ty,
                            format!("{ctx}: unsupported Vector element type `{other}` (scalars: f32/u32/i32/u64/i64; dynamic-width: String)"),
                        ))
                    }
                };
                // #[ok_len] is an ENCODE-time contract check (the write
                // boundary is where the application's dimension promise is
                // enforced). Decode never checks: bypassing the decoder is
                // the reader's own problem — raw frame bytes are as opaque
                // as an unrendered image. The contract still travels in
                // FieldSchema::expect_len for dynamic readers to enforce.
                let ok_len_check = match ok_len {
                    Some(n) => quote! {
                        if self.#id.elems.len() != #n {
                            panic!(concat!(
                                "Vector count mismatch (#[ok_len] contract): field `",
                                stringify!(#id), "`: expected ", #n, ", found {}"
                            ), self.#id.elems.len());
                        }
                    },
                    None => quote! {},
                };
                // len_expr: frame payload bytes = count prefix + elements
                let len_expr = if elem_fixed > 0 {
                    let fixed_lit = proc_macro2::Literal::usize_unsuffixed(elem_fixed);
                    // fully parenthesized: the cold-loop template casts
                    // `#len as u32`, and `as` binds tighter than `*`.
                    quote! { (4 + self.#id.elems.len() * (#fixed_lit)) }
                } else {
                    // String elements ride the shared varint LV prefix (`put_len`),
                    // not a 4-byte length: the frame's declared length sums the same
                    // widths the encoder writes, or decode slices past the body.
                    quote! { 4 + self.#id.elems.iter().map(|e| ::okm_core::width_of(e.len() as u64) + e.len()).sum::<usize>() }
                };
                (
                    // enc: contract check + count prefix + elements (cold
                    // TLV loop adds the frame header; this writes the payload)
                    quote! {{
                        #ok_len_check
                        buf.extend_from_slice(&(self.#id.elems.len() as u32).to_be_bytes());
                        for e in &self.#id.elems { #elem_enc }
                    }},
                    // dec: count, optional ok_len check, per-element decode
                    quote! {{
                        let mut count_bytes = [0u8; 4];
                        count_bytes.copy_from_slice(&b[offset..offset+4]);
                        let count = u32::from_be_bytes(count_bytes) as usize;
                        offset += 4;
                        let payload = &b[offset..offset + len - 4];
                        let mut elems = Vec::with_capacity(count.min(4096));
                        let mut p = 0usize;
                        for _ in 0..count { #elem_dec }
                        offset += len - 4;
                        ::okm_core::Vector { elems }
                    }},
                    // width 0 = cold (variable length)
                    quote! { 0 },
                    len_expr,
                    Some(quote! { ::okm_core::FieldType::Vector(#elem_kind) }),
                )
            }
            _ if ty_str.starts_with("Ref<") => {
                // Ref<D, K> — child-document by key reference. Wire =
                // K::encode() (fixed width, hot segment); the child payload
                // lives at its own key (written by Collection::put's embed
                // pass). The in-memory `value` never touches this wire.
                let generics = ty_str
                    .trim_start_matches("Ref<")
                    .trim_end_matches('>')
                    .to_string();
                // Split "D, K" on the top-level comma (D/K are type names;
                // nesting deeper generics inside Ref is not supported
                // — the child must be a plain document type).
                let (_d_ty, k_ty) = match generics.rsplit_once(',') {
                    Some((d, k)) => (d.trim().to_string(), k.trim().to_string()),
                    None => {
                        return Err(syn::Error::new_spanned(
                            ty,
                            format!("{ctx}: Ref requires <D, K> (field {id})"),
                        ))
                    }
                };
                let k_ty_parsed: syn::Type = syn::parse_str(&k_ty).map_err(|e| {
                    syn::Error::new_spanned(ty, format!("{ctx}: bad Ref key type `{k_ty}`: {e}"))
                })?;
                (
                    // enc: the child key bytes only
                    quote! { buf.extend_from_slice(&self.#id.key.encode()); },
                    // dec: key back; value starts None (deref fills it)
                    quote! {{
                        let key = <#k_ty_parsed as ::okm_core::KeyEncode>::decode(&b[offset..offset+<#k_ty_parsed as ::okm_core::KeyEncode>::KEY_LEN]);
                        offset += <#k_ty_parsed as ::okm_core::KeyEncode>::KEY_LEN;
                        ::okm_core::Ref { key, value: None }
                    }},
                    // width expr: static KEY_LEN
                    quote! { <#k_ty_parsed as ::okm_core::KeyEncode>::KEY_LEN },
                    quote! { <#k_ty_parsed as ::okm_core::KeyEncode>::KEY_LEN },
                    Some(quote! { ::okm_core::FieldType::FixedBytes }),
                )
            }
            _ if ty_str.starts_with("Refs<") => {
                // Refs<D, K> — many-form of Ref: wire = variable-length
                // cold frame [count u32 BE][K bytes × count]. Values never
                // touch this wire; Collection::put's embed pass writes
                // children, get's deref pass backfills them.
                let generics = ty_str
                    .trim_start_matches("Refs<")
                    .trim_end_matches('>')
                    .to_string();
                let (_d_ty, k_ty) = match generics.rsplit_once(',') {
                    Some((d, k)) => (d.trim().to_string(), k.trim().to_string()),
                    None => {
                        return Err(syn::Error::new_spanned(
                            ty,
                            format!("{ctx}: Refs requires <D, K> (field {id})"),
                        ))
                    }
                };
                let k_parsed: syn::Type = syn::parse_str(&k_ty).map_err(|e| {
                    syn::Error::new_spanned(ty, format!("{ctx}: bad Refs key type `{k_ty}`: {e}"))
                })?;
                (
                    // enc: [count u32 BE][key bytes × n] — child keys share
                    // one static KEY_LEN (the K type is fixed-width).
                    quote! {{
                        buf.extend_from_slice(&(self.#id.keys.len() as u32).to_be_bytes());
                        for k in &self.#id.keys {
                            buf.extend_from_slice(&k.encode());
                        }
                    }},
                    // dec: count, then keys; values all None (deref fills).
                    quote! {{
                        let n = u32::from_be_bytes(b[offset..offset+4].try_into().unwrap()) as usize;
                        offset += 4;
                        let kl = <#k_parsed as ::okm_core::KeyEncode>::KEY_LEN;
                        let mut keys = ::std::vec::Vec::with_capacity(n.min(4096));
                        for _ in 0..n {
                            keys.push(<#k_parsed as ::okm_core::KeyEncode>::decode(&b[offset..offset+kl]));
                            offset += kl;
                        }
                        ::okm_core::Refs {
                            keys,
                            values: (0..n).map(|_| ::core::option::Option::None).collect(),
                        }
                    }},
                    // width 0 = variable-length → cold TLV.
                    quote! { 0 },
                    // frame length expr: 4 + n * KEY_LEN
                    quote! { (4usize + self.#id.keys.len() * <#k_parsed as ::okm_core::KeyEncode>::KEY_LEN) },
                    Some(quote! { ::okm_core::FieldType::Bytes }),
                )
            }
            _ if ty_str.starts_with("Vocab<") || ty_str == "Vocab" => {
                // Vocab<N> (ADR-0032): the label in memory, an N-byte id on the
                // wire, interned in this FIELD's own data vocabulary. The schema
                // carries that field's id face so a dynamic reader resolves
                // labels without the declaration.
                let id_ty = if ty_str == "Vocab" {
                    "u8".to_string()
                } else {
                    ty_str
                        .trim_start_matches("Vocab<")
                        .trim_end_matches('>')
                        .to_string()
                };
                let width: u16 = match id_ty.as_str() {
                    "u8" => 1,
                    "u16" => 2,
                    "u32" => 4,
                    "u64" => 8,
                    "u128" => 16,
                    other => {
                        return Err(syn::Error::new_spanned(
                            ty,
                            format!("{ctx}: Vocab<{other}> — the id width must be u8, u16, u32, u64 or u128"),
                        ))
                    }
                };
                let id_ty: syn::Type = syn::parse_str(&id_ty).map_err(|_| {
                    syn::Error::new_spanned(ty, format!("{ctx}: bad Vocab id width type"))
                })?;
                let w_lit = proc_macro2::Literal::u16_unsuffixed(width);
                let off_lit = proc_macro2::Literal::u16_unsuffixed(16 - width);
                // Declaration-order index among the Vocab fields: `fs` holds
                // only the fields already pushed, so this IS the counter.
                let vi = fs.iter().filter(|f| f.ty_str.starts_with("Vocab")).count() as u16;
                let vi_lit = proc_macro2::Literal::u16_unsuffixed(vi);
                (
                    quote! {{
                        // The field encoder serves BOTH the payload builder
                        // (owned Vec) and the index builders (&mut Vec), so it
                        // pushes through a method that auto-derefs either way.
                        let img = self.#id.wire16();
                        buf.extend_from_slice(&img[#off_lit..]);
                    }},
                    quote! {{ let v = <::okm_core::Vocab<#id_ty>>::from_wire(&b[offset..offset+#w_lit]); offset += #w_lit; v }},
                    quote! { #w_lit },
                    quote! { #w_lit },
                    Some(quote! {
                        ::okm_core::FieldType::Vocab(::okm_core::obj_vocab::data_vocab(#vi_lit).id_slot)
                    }),
                )
            }
            _ if ty_str == "Offset" || offset_base.is_some() => {
                // Offset — #[ok_offset(base = N)] i64 fields stored as a u32
                // displacement from the static base. Base and shape must
                // agree: missing either half is a declaration error.
                let base = offset_base.ok_or_else(|| {
                    syn::Error::new_spanned(
                        ty,
                        format!("{ctx}: {id} is Offset but lacks #[ok_offset(base = <i64>)]"),
                    )
                })?;
                if ty_str != "Offset" {
                    return Err(syn::Error::new_spanned(
                        ty,
                        format!("{ctx}: {id} has #[ok_offset] but is not an Offset field"),
                    ));
                }
                let blit = proc_macro2::Literal::i64_unsuffixed(base);
                (
                    // Field value is the Offset newtype; the wire is the
                    // u32 displacement. .0 is the absolute i64 value.
                    quote! { buf.extend_from_slice(&::okm_core::offset_encode(self.#id.0, #blit)); },
                    quote! {{ let v = ::okm_core::Offset(::okm_core::offset_decode(&b[offset..offset+4], #blit)); offset += 4; v }},
                    quote! { 4 },
                    quote! { 4 },
                    Some(quote! { ::okm_core::FieldType::Offset(#blit) }),
                )
            }
            _ if ty_str.starts_with("String") => {
                // Variable-length regime: the TLV frame's `len u32` IS the
                // length prefix — no second prefix on the wire. The frame
                // header is emitted by the shared TLV loop, so here we only
                // write/read the raw UTF-8 bytes.
                (
                    quote! { buf.extend_from_slice(self.#id.as_bytes()); },
                    quote! {{
                        let v = String::from_utf8(b[offset..offset+len].to_vec())
                            .expect("TLV String field is valid UTF-8");
                        offset += len;
                        v
                    }},
                    // FieldDesc width is a static concept; the dynamic length
                    // lives in the frame. 0 marks variable length.
                    quote! { 0 },
                    // Variable-length frame: len = actual byte length.
                    quote! { self.#id.as_bytes().len() },
                    Some(quote! { ::okm_core::FieldType::Str }),
                )
            }
            _ if ty_str.starts_with("Vec < u8 >") || ty_str.starts_with("Vec<u8>") => {
                // Retired spelling: `Vec<u8>` carried BYTE-STRING semantics
                // under a LIST-shaped name. The declared field is now spelled
                // `Bytes` (okm_core::Bytes) — same wire, honest name.
                return Err(syn::Error::new_spanned(
                    ty,
                    format!("{ctx}: `Vec<u8>` is retired as a field spelling — use `Bytes` (okm_core::Bytes) for raw-byte fields (field {id})"),
                ));
            }
            _ if ty_str == "Secret" => {
                // Secret (ADR-0069): the SAME wire as Bytes — a variable-length
                // TLV frame carrying raw bytes — and no other difference at this
                // layer. The guard rails are the type's Debug, the derive's
                // refusal to index it, and the export policy; none of them
                // changes a byte on disk, so no layout generation moves.
                (
                    quote! { buf.extend_from_slice(&self.#id.0); },
                    quote! {{
                        let v = ::okm_core::Secret(b[offset..offset+len].to_vec());
                        offset += len;
                        v
                    }},
                    quote! { 0 },
                    quote! { self.#id.0.len() },
                    Some(quote! { ::okm_core::FieldType::Bytes }),
                )
            }
            _ if ty_str.starts_with("Bytes") || ty_str == "Bytes" => {
                // Bytes — same variable-length TLV frame as String, minus
                // the UTF-8 constraint: raw binary payloads (hashes,
                // ciphertext, serialized blobs).
                (
                    quote! { buf.extend_from_slice(&self.#id.0); },
                    quote! {{
                        let v = ::okm_core::Bytes(b[offset..offset+len].to_vec());
                        offset += len;
                        v
                    }},
                    quote! { 0 },
                    quote! { self.#id.0.len() },
                    Some(quote! { ::okm_core::FieldType::Bytes }),
                )
            }
            other => {
                return Err(syn::Error::new_spanned(
                    ty,
                    format!("{ctx}: unsupported type {other} (field {id})"),
                ))
            }
        };
        // Hygiene (ADR-0053): this block runs inside a decoder that binds one
        // local per declared field, so every name in it must be a
        // definition-site name — otherwise a payload field called `b` or
        // `offset` shadows the cursor it reads. One re-span here instead of
        // wrapping each declaration below in `quote_spanned!`.
        let dec = crate::hyg::mix(dec);
        fs.push(FieldSchema {
            ty_str: ty_str.clone(),
            ident: id,
            enc,
            dec,
            width: width.clone(),
            len_expr,
            kind,
            // Fixed width → hot segment; width 0 (Str/VarInt) → cold.
            hot: width.to_string() != "0",
            default_expr: if ty_str.starts_with("Ref<") || ty_str.starts_with("Ref <") {
                // No Default for Embedded (D is a document): the fallback is
                // a key-default reference — K must implement Default, which
                // every generated key type does.
                let k_ty_str = ty_str
                    .trim_start_matches("Ref <")
                    .trim_start_matches("Ref<")
                    .trim_end_matches('>')
                    .rsplit_once(',')
                    .map(|(_, k)| k.trim().to_string())
                    .ok_or_else(|| syn::Error::new_spanned(ty, "embedded: <D, K>"))?;
                let k_ty: syn::Type = syn::parse_str(&k_ty_str).map_err(|e| {
                    syn::Error::new_spanned(
                        ty,
                        format!("{ctx}: bad Ref key type `{k_ty_str}`: {e}"),
                    )
                })?;
                quote! { ::okm_core::Ref { key: <#k_ty as ::core::default::Default>::default(), value: None } }
            } else if ty_str.starts_with("Refs<") {
                quote! { ::okm_core::Refs { keys: ::std::vec::Vec::new(), values: ::std::vec::Vec::new() } }
            } else {
                ok_default
                    .unwrap_or_else(|| quote! { <#ty as ::core::default::Default>::default() })
            },
            default_lit: ok_default_lit,
            ok_len: if ty_str.starts_with("Vector<") || ty_str.starts_with("Vector <") { ok_len } else { None },
            redact,
        });
    }
    Ok(fs)
}

/// One `#[ok_reduce(name { group(a, b) })]` declaration. The fold /
/// unfold callbacks and the accumulator type come from a user-implemented
/// `Reduce` impl on a marker struct named `__OkmReduce_{document}_{name}`;
/// this IR only carries the declaration (slot allocation + group fields).
pub(crate) struct ReduceDecl {
    pub ident: syn::Ident,
    /// The user's `ReduceLogic` impl type (the attribute's name token),
    /// or a preset combinator name (ADR-0023: Count/Sum/HighWater/LowWater).
    pub logic: String,
    pub group: Vec<String>,
    /// The preset's aggregate field (`Sum(f)` / `HighWater(f)` / `LowWater(f)`);
    /// None for `Count` and user-written logic types.
    pub field: Option<String>,
}

/// One `#[ok_subscribe]` declaration: bare only. The event enum name comes
/// from `#[ok_event_enum(Alias)]` (default `RowEvent`); the variant IS the
/// document type name (build.rs derives it — no hand-written mapping, no
/// per-document-type fallback subscription; the bare-subscription degraded shape is
/// explicitly unsupported).
pub(crate) struct SubDecl {
    /// Generated event enum name for this document's events (`RowEvent` unless
    /// overridden by `#[ok_event_enum]`).
    pub enum_name: String,
}

/// Parse `#[ok_subscribe]` (bare). Any parenthesized argument is rejected:
/// the enum name lives in `#[ok_event_enum]`, not here.
pub(crate) fn parse_subscribe_attr(attr: &syn::Attribute) -> syn::Result<SubDecl> {
    if attr.parse_args::<syn::ExprPath>().is_ok() {
        return Err(syn::Error::new_spanned(
            attr,
            format!(
                "ok_subscribe: variant paths are not supported — declare `#[ok_subscribe]` \
             (bare); the event enum is `{}` and the variant is the document type name \
             (rename the enum with `#[ok_event_enum(...)]`)",
                DEFAULT_EVENT_ENUM
            ),
        ));
    }
    Ok(SubDecl {
        enum_name: DEFAULT_EVENT_ENUM.to_string(),
    })
}

pub(crate) const DEFAULT_EVENT_ENUM: &str = "RowEvent";

/// Optional `#[ok_event_enum(Alias)]`: renames the generated event enum
/// this document's events dispatch through. Only read on documents that also carry
/// `#[ok_subscribe]`.
pub(crate) fn parse_event_enum_attr(attr: &syn::Attribute) -> syn::Result<String> {
    let ts = match attr.parse_args::<syn::ExprPath>() {
        Ok(p) => p.to_token_stream().to_string().replace(' ', ""),
        Err(_) => {
            return Err(syn::Error::new_spanned(
                attr,
                "ok_event_enum: expected an enum name, e.g. `#[ok_event_enum(MyEvents)]`",
            ))
        }
    };
    if ts.split("::").count() != 1 {
        return Err(syn::Error::new_spanned(
            attr,
            format!("ok_event_enum: expected a bare enum name, got `{ts}`"),
        ));
    }
    Ok(ts)
}

/// Whole-macro IR: parse once, consumed by every emit function.
pub(crate) struct DocumentSchema {
    pub row_name: syn::Ident,
    pub key_ty: syn::Type,
    /// `#[ok_ns(N)]` — the document's table namespace. Required: a table with
    /// no ns has no place of its own in the key space, so the derive refuses the
    /// declaration rather than writing keys that land wherever the next segment
    /// puts them. It is written once here and read back as `Document::NS`.
    pub ns: u16,
    /// `#[ok_shared_ns_in_tests]` — TEST-ONLY: let a second document in this
    /// module declare the same ns. Suppresses the ns-claim type that makes a
    /// plain duplicate a build error. Production code gives every table its own
    /// ns — a layout change is a migration (ADR-0075), not a second declaration
    /// of the same address — so the only callers are tests exercising a refusal
    /// or a generation pair a real store would reach one side of.
    pub shared_ns_in_tests: bool,
    /// `#[ok_uncaptured]` — this table is never written to the changelog, even when
    /// capture is on. For tables outside the state a restore needs: an application's
    /// own audit trail, an activity log, a cache. Declared on the type rather than
    /// configured, so the exception sits next to the table it applies to and cannot
    /// drift away from it (ADR-0056 §2).
    pub uncaptured: bool,
    /// `#[ok_name("...")]` — the table's NAME. The namespace is the store's
    /// address; the name is the identity a table carries OUT of the store
    /// (export columns, the catalog row, the import-side name lookup). None
    /// = unnamed, and an export refuses it rather than spelling the struct.
    pub name: Option<String>,
    /// `#[ok_partition]` / `#[ok_partition(N)]` — the document's table
    /// partition id. None = no partition segment in the key (default;
    /// zero cost for tables without partition needs). Some(id) prepends
    /// a 1-byte segment `[part id]` before the ns header — physical
    /// partition routing (Fjall) and workload isolation in the key
    /// space; engines without partition semantics ignore the physical
    /// split but the key encoding (and thus byte layout) is identical
    /// everywhere. Declared on the document like ok_ns.
    pub partition: Option<u8>,
    pub layout_version: u8,
    /// Payload fields, declaration order. The TLV tag = vec index, so
    /// order is a wire contract here.
    pub fields: Vec<FieldSchema>,
    /// Index declarations, attribute order (slot = position + 1).
    pub indexes: Vec<IdxDecl>,
    /// Lead-face declarations, attribute order, own family and own counter
    /// (ADR-0054). Same declaration body as an index; the segment comes from
    /// the KEY's own encoding, so there is no payload half.
    pub leads: Vec<IdxDecl>,
    /// Reduce declarations, attribute order (slots continue after
    /// the last index — same append-only counter, never reused).
    pub reduces: Vec<ReduceDecl>,
    /// Subscribe declaration — at most one per document type.
    pub subscribe: Option<SubDecl>,
}

/// Parse + validate the derive input. Returns a fully validated schema —
/// the emit functions can then only fail on their own internal invariants.
pub(crate) fn parse_schema(input: DeriveInput) -> syn::Result<DocumentSchema> {
    // #[ok_ref(KeyType)] — the identity struct the document hangs off.
    let key_ty: syn::Type = match input.attrs.iter().find(|a| a.path().is_ident("ok_ref")) {
        Some(a) => a
            .parse_args::<syn::Type>()
            .map_err(|e| syn::Error::new_spanned(a, e))?,
        None => {
            return Err(syn::Error::new(
                input.ident.span(),
                "missing #[ok_ref(KeyType)]",
            ))
        }
    };
    parse_schema_with_key(input, key_ty)
}

/// Parse with a caller-supplied key type. The graph declaration's identity is
/// the mechanism's own `EdgeKey` (the bare `edge_id`) — it has no `#[ok_ref]`
/// to read, and no key struct of its own to declare.
pub(crate) fn parse_schema_with_key(
    input: DeriveInput,
    key_ty: syn::Type,
) -> syn::Result<DocumentSchema> {
    let row_name = input.ident.clone();

    // #[ok_ns(N)] — the table's namespace segment, declared on the document
    // (the document is the table's declaration point: #[ok_ref] pins the key
    // type, so the document determines Collection<S, K, R> entirely). REQUIRED:
    // without it the table has no address of its own and its keys land next to
    // whatever else was written there, silently, until two tables meet.
    let ns: u16 = match input.attrs.iter().find(|a| a.path().is_ident("ok_ns")) {
        Some(a) => a
            .parse_args::<syn::LitInt>()
            .map_err(|_| syn::Error::new_spanned(a, "ok_ns format: #[ok_ns(N)]"))?
            .base10_parse::<u16>()
            .map_err(|_| syn::Error::new_spanned(a, "ok_ns must be a u16 literal"))?,
        None => {
            return Err(syn::Error::new(
                input.ident.span(),
                "missing #[ok_ns(N)]: every table declares its namespace; \
                 a table with no ns has no place of its own in the key space",
            ))
        }
    };

    // The top bit of the ns's first byte is the LAYOUT GENERATION's (ADR-0075 §2): the
    // parity of `LAYOUT_VERSION` rides there, so one table's two generations are two
    // disjoint key ranges a store can hold at once. That leaves 32768 tables per store,
    // which is far past the point where an application should be split rather than
    // extended — and it is a build error here, not a surprise at the first key.
    if ns >= 0x8000 {
        return Err(syn::Error::new(
            input.ident.span(),
            format!(
                "#[ok_ns({ns})] is out of range: ns must be below 0x8000, because the high bit \
                 of the first byte carries the layout generation (ADR-0075)"
            ),
        ));
    }

    // #[ok_shared_ns_in_tests] — a path-only marker: this ns is deliberately declared by
    // more than one document (a generation pair, an old and a new declaration of
    // one table). Without it, the generated ns-claim type clashes with the other
    // declaration in the same module and the build fails.
    let shared_ns_in_tests = input
        .attrs
        .iter()
        .any(|a| a.path().is_ident("ok_shared_ns_in_tests"));

    // #[ok_uncaptured] — a path-only marker: the table stays out of the changelog.
    let uncaptured = input
        .attrs
        .iter()
        .any(|a| a.path().is_ident("ok_uncaptured"));

    // #[ok_name("...")] — the table's name, beside the ns it belongs to.
    let name: Option<String> = match input.attrs.iter().find(|a| a.path().is_ident("ok_name")) {
        Some(a) => Some(
            a.parse_args::<syn::LitStr>()
                .map_err(|_| {
                    syn::Error::new_spanned(a, "ok_name format: #[ok_name(\"table_name\")]")
                })?
                .value(),
        ),
        None => None,
    };

    // #[ok_partition] / #[ok_partition(N)] — the table's partition id.
    // None = no partition segment (default). Declared on the document.
    let partition_attr = input
        .attrs
        .iter()
        .find(|a| a.path().is_ident("ok_partition"))
        .map(|a| {
            let parsed = match a.meta.require_list() {
                Ok(_) => a
                    .parse_args::<syn::LitInt>()
                    .and_then(|l| l.base10_parse::<u8>()),
                // Bare `#[ok_partition]` reads as 0 and is refused below with the
                // explanation that form deserves, not a parse error.
                Err(_) => Ok(0),
            };
            (a, parsed)
        });
    // `None` attr vs bare `#[ok_partition]` distinction: bare form = Some(0)
    // is NOT wanted (partition 0 = no segment). So: attr present → Some(N)
    // (bare = Some(0) is disallowed to avoid ambiguity — refused here, on the
    // attribute token itself).
    if let Some((attr, parsed)) = &partition_attr {
        let id = match parsed {
            Ok(id) => *id,
            // A malformed literal surfaces as its own error, not as "partition 0".
            Err(e) => return Err(syn::Error::new_spanned(attr, format!("ok_partition: {e}"))),
        };
        if id == 0 {
            return Err(syn::Error::new_spanned(
                attr,
                "#[ok_partition(0)] is invalid: partition 0 means \"no partition segment\" — omit the attribute instead",
            ));
        }
    }
    let partition: Option<u8> = match partition_attr {
        Some((_, Ok(id))) => Some(id),
        _ => None,
    };

    let named = match &input.data {
        Data::Struct(s) => match &s.fields {
            Fields::Named(f) => f,
            _ => {
                return Err(syn::Error::new(
                    input.ident.span(),
                    "DocumentEncode only supports structs with named fields",
                ))
            }
        },
        _ => {
            return Err(syn::Error::new(
                input.ident.span(),
                "DocumentEncode only supports structs",
            ))
        }
    };
    let fs = field_encoders(named, "DocumentEncode")?;
    let name_strs: Vec<_> = fs.iter().map(|f| f.ident.to_string()).collect();

    // #[ok_layout(version = N)] — document header layout version. Absent = 1.
    // Bumping it is the signal that the hot/cold field set changed; decode
    // accepts payloads written by any *older* version (append-only rule:
    // new fields go to the tail of their segment, missing ones get their
    // declared default) and rejects anything newer.
    let layout_version: u8 = match input.attrs.iter().find(|a| a.path().is_ident("ok_layout")) {
        Some(a) => {
            let mut v = None;
            let _ = a.parse_nested_meta(|meta| {
                if meta.path.is_ident("version") {
                    let lit: syn::LitInt = meta.value()?.parse()?;
                    v = Some(lit.base10_parse::<u8>().map_err(|_| {
                        syn::Error::new_spanned(&lit, "ok_layout: version must be a u8 literal")
                    })?);
                }
                Ok(())
            });
            v.ok_or_else(|| {
                syn::Error::new_spanned(a, "ok_layout: expected `version = <u8 literal>`")
            })?
        }
        None => 1,
    };

    // #[ok_index(...)]: slots start at 1 (0 is the primary table) and
    // increment in attribute-declaration order.
    let mut idx_decls: Vec<IdxDecl> = Vec::new();
    for attr in input.attrs.iter().filter(|a| a.path().is_ident("ok_index")) {
        idx_decls.extend(parse_index_attr(attr)?);
    }

    // Validate that every index field/includes name refers to a real document
    // payload field (compile-time; the name list is right here).
    for idx in &idx_decls {
        for n in idx.fields.iter().chain(&idx.includes) {
            if !name_strs.contains(n) {
                return Err(syn::Error::new(
                    idx.ident.span(),
                    format!(
                        "ok_index[{}]: field `{n}` is not a document payload field",
                        idx.ident
                    ),
                ));
            }
        }
        // Variable-length payload fields (String, VarInt — width 0) have no
        // static width, so a field declared AFTER one cannot be located
        // within the index segment: the variable-length field may appear
        // at most once and must be the LAST field. Fields before it are
        // fixed-width and locate fine (text-first regime, ADR-0005: the
        // trailing primary key still cuts off cleanly from the tail).
        // The `includes` value segment has the same shape, same rule.
        for (list, kw) in [(&idx.fields, "fields"), (&idx.includes, "includes")] {
            let fslice: &[String] = list;
            if let Some((vi, _)) = fslice
                .iter()
                .enumerate()
                .find(|(_, n)| variable_width(&fs, &name_strs, n))
            {
                if vi != fslice.len() - 1 {
                    return Err(syn::Error::new(
                        idx.ident.span(),
                        format!(
                            "ok_index[{}]: variable-length field `{}` in {kw} must be the last field — fields after it cannot be located (no static width)",
                            idx.ident, list[vi]
                        ),
                    ));
                }
                if fslice[..vi]
                    .iter()
                    .any(|n| variable_width(&fs, &name_strs, n))
                {
                    return Err(syn::Error::new(
                        idx.ident.span(),
                        format!(
                            "ok_index[{}]: at most one variable-length field allowed in {kw}",
                            idx.ident
                        ),
                    ));
                }
            }
        }
    }

    // #[ok_lead(...)]: key-order faces (ADR-0054), own family (`0x6nnn`) and
    // own counter. The body is an index declaration's minus the payload half:
    // `fields` names KEY fields and the entry's segment is sliced out of the
    // key's own encoding, so nothing here covers, computes or predicates.
    let mut lead_decls: Vec<IdxDecl> = Vec::new();
    for attr in input.attrs.iter().filter(|a| a.path().is_ident("ok_lead")) {
        for d in parse_index_attr(attr)? {
            if !d.includes.is_empty() {
                return Err(syn::Error::new(
                    d.ident.span(),
                    format!(
                        "ok_lead[{}]: `includes` is a payload dimension — a lead face's entry IS the key's own bytes, there is nothing to cover",
                        d.ident
                    ),
                ));
            }
            if !d.func.is_empty() {
                return Err(syn::Error::new(
                    d.ident.span(),
                    format!(
                        "ok_lead[{}]: `func` is a payload dimension — a lead face orders by identity and computes nothing",
                        d.ident
                    ),
                ));
            }
            if !d.filter.is_empty() {
                return Err(syn::Error::new(
                    d.ident.span(),
                    format!(
                        "ok_lead[{}]: `where` is a payload dimension — a lead face is a function of the KEY, so a predicate would have no document to judge",
                        d.ident
                    ),
                ));
            }
            lead_decls.push(d);
        }
    }

    // #[ok_reduce(name { group(a, b) })]: slots CONTINUE the index
    // counter (append-only, never reused) — slot = last index slot + 1 + n.
    let mut agg_decls: Vec<ReduceDecl> = Vec::new();
    for attr in input
        .attrs
        .iter()
        .filter(|a| a.path().is_ident("ok_reduce"))
    {
        agg_decls.push(parse_reduce_attr(attr)?);
    }
    // Group-field validation note (ADR-0024): no payload-only check here —
    // key fields are invisible at this expansion point (separate derive), so
    // source resolution and unknown-name rejection live in the generated
    // two-source walk (key wins on ambiguity).

    // #[ok_subscribe] (bare) + optional #[ok_event_enum(Alias)] — at most
    // one subscribe per document type (two declarations = one subscription send per
    // write, ambiguous shape; reject rather than multiply sends).
    let mut sub_iter = input
        .attrs
        .iter()
        .filter(|a| a.path().is_ident("ok_subscribe"));
    let sub_attr = sub_iter.next();
    if let Some(dup) = sub_iter.next() {
        return Err(syn::Error::new_spanned(
            dup,
            "ok_subscribe: duplicate declaration — at most one per document type",
        ));
    }
    let sub_decl = match sub_attr {
        Some(a) => {
            let mut decl = parse_subscribe_attr(a)?;
            for attr in input
                .attrs
                .iter()
                .filter(|a| a.path().is_ident("ok_event_enum"))
            {
                decl.enum_name = parse_event_enum_attr(attr)?;
            }
            Some(decl)
        }
        None => None,
    };

    Ok(DocumentSchema {
        row_name,
        key_ty,
        shared_ns_in_tests,
        ns,
        uncaptured,
        name,
        partition,
        layout_version,
        fields: fs,
        indexes: idx_decls,
        leads: lead_decls,
        reduces: agg_decls,
        subscribe: sub_decl,
    })
}
