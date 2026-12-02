//! `DocumentEncode` — value/payload encoding + index declarations.
//!
//! One macro, three concerns (ADR-0006):
//!
//! 1. `#[ok_ref(KeyType)]` — the identity struct this document hangs off.
//! 2. Payload fields — encoded as TLV: `[tag u8][len u32 BE][value BE]`
//!    per field, `tag` = field declaration index (unique within the document,
//!    decoupled from field names). `len` is a redundant check for
//!    fixed-width fields today but keeps the same frame for the
//!    variable-length regime later.
//! 3. `#[ok_index(idx_name { fields(a, b), includes(c) })]` — one access
//!    method per declaration, slots start at DECLARED_SLOT_BASE (0x4001) in declaration order
//!    (`0` is reserved for the primary table, ADR-0005). Generates a
//!    marker struct per index plus `Document::index_entries`, so `put`/
//!    `delete` cover every declared access method with no runtime
//!    registry — the declaration *is* the registry.
//!
//! Additionally, both the key struct and the document struct expose a
//! `FieldDesc` table (name / byte width / primitive kind, declaration
//! order) — the single field list feeding every downstream consumer that
//! needs to lay out or interpret fields without a derive on their side
//! (snapshot columns, Arrow schema, column builders; ADR-0007). The kind
//! enum lives in `okm` core as `okm_core::FieldType` — dependency-free, so the
//! derive stays pure.
//!
//! Structure: parse once into the schema IR (`schema.rs`, which also owns
//! all validation), then one emit function per generated artifact. Adding
//! a generated artifact = adding an `emit_*(&DocumentSchema)` function; the
//! emit functions share no temporary state.

use proc_macro2::TokenStream as TS2;

/// Declared-slot segment bases (ADR-0016): slot = 4-bit segment + 12-bit
/// counter; indexes allocate from the 0x4 family, reduces from the 0x5 family
/// (independent counters), lead faces from the 0x6 family. Literals, not
/// runtime constants — a proc-macro crate cannot name okm_core at its own
/// compile time. Keep in sync with `okm_core::model::index::DECLARED_SLOT_BASE`
/// / `REDUCE_SLOT_BASE` / `LEAD_SLOT_BASE`.
const DECLARED_SLOT_BASE: u16 = 0x4001;
const REDUCE_SLOT_BASE: u16 = 0x5001;
/// Lead-face family base (ADR-0054): its own counter and its own segment.
/// Keep in sync with `okm_core::index::LEAD_SLOT_BASE`.
const LEAD_SLOT_BASE: u16 = 0x6001;

/// Declaration-order slot from a family base, CHECKED at expansion time.
///
/// The counter is the low 12 bits, so a 0-based declaration position `n` sits at
/// counter `n + 1` (both bases start at counter 1) and the last legal `n` is
/// `0x0FFE`: declaration 4096 would carry counter 0x1000 and land on the NEXT
/// family's first slot (index `0x4FFF + 1 = 0x5001` is the reduce family). A
/// declaration-count mistake is a source-level mistake — refuse it here instead
/// of masking the counter and writing entries another table reads back.
fn declared_slot(base: u16, n: usize, what: &str, span: proc_macro2::Span) -> syn::Result<u16> {
    if n >= 0x0FFF {
        return Err(syn::Error::new(
            span,
            format!(
                "ok_{what}: at most 4095 declarations per collection — the slot counter is 12 bits, \n         and declaration #{} would land on the next family's first slot",
                n + 1
            ),
        ));
    }
    Ok(base + n as u16)
}
use quote::{format_ident, quote, quote_spanned};
use syn::DeriveInput;

use crate::schema::{parse_schema, value_encoder, DocumentSchema, IdxDecl};

/// One match arm per payload field name — each arm appends that field's
/// raw encoding (no TLV frame; the index segment is a plain
/// concatenation, order = the requested name order). Shared by all
/// index declarations and the inherent `__okm_encode_named` walk.
fn emit_named_walk(schema: &DocumentSchema) -> TS2 {
    let mut enc_arms = quote! {};
    let mut width_arms = quote! {};
    let mut enc_names = Vec::new();
    for f in &schema.fields {
        let fname = f.ident.to_string();
        let enc = &f.enc;
        // `len_expr`, not `width`: the IR's `width` is the HOT-SEGMENT width
        // (0 means "cold, variable"), while `len_expr` is the field's encoded
        // byte length — the declared width for fixed kinds, the value's actual
        // length for variable ones. Summing `width` would make every cold
        // field contribute nothing.
        let len = &f.len_expr;
        enc_names.push(fname.clone());
        enc_arms.extend(quote! {
            #fname => { #enc }
        });
        width_arms.extend(quote! {
            #fname => { #len }
        });
    }
    quote! {
        /// Named-field walk over the payload encoders (each arm body
        /// reads `self.<field>`); the access methods call this with the
        /// requested name order. Used by index key/value encoding.
        #[allow(unused_variables, unused_mut, dead_code)]
        #[allow(clippy::ptr_arg)] // &mut Vec is the encoder-API shape; degenerate (no-field) expansions never use Vec-only methods
        pub fn __okm_encode_named(&self, names: &[&str], mut buf: &mut Vec<u8>) {
            for n in names {
                match *n {
                    #enc_arms
                    other => panic!("unknown field name: {other}"),
                }
            }
        }

        /// Named-field WIDTH walk — the same name list as
        /// [`__okm_encode_named`], answering each field's encoded byte width
        /// instead of writing it. This is what lets an access method size its
        /// segment buffer in one allocation: the width is exact (each field's
        /// own width expression, so a variable-width field reads its VALUE's
        /// length), it is just not knowable from outside this walk.
        #[allow(unused_variables, unused_mut, dead_code)]
        // The empty-row expansion is a match whose only arm diverges, so the
        // accumulation after it is unreachable — a shape artifact of generated
        // code, not a defect (no name reaches the panic: names come from the
        // declaration's own fields/includes lists).
        #[allow(unreachable_code)]
        pub fn __okm_encoded_width(&self, names: &[&str]) -> usize {
            let mut total = 0usize;
            for n in names {
                // Annotated, not inlined: a declaration with no payload fields
                // (the empty-struct row) expands to a match whose only arm
                // diverges, and `usize += !` does not type-check while
                // `let w: usize = !` does.
                let w: usize = match *n {
                    #width_arms
                    other => panic!("unknown field name: {other}"),
                };
                total += w;
            }
            total
        }

        /// Two-source named walk for reduce GROUP segments (ADR-0024):
        /// key names slice the key's full encoding by its FIELD_WIDTHS
        /// offsets (key fields are fixed-width — the slice IS the field
        /// encoding); payload names encode from `self`. A name in BOTH
        /// sources resolves to the KEY (key wins). A name unknown to
        /// both sources panics.
        #[allow(unused_variables, unused_mut, dead_code)]
        #[allow(clippy::ptr_arg)] // &mut Vec is the encoder-API shape
        pub fn __okm_encode_group_named(
            key: &<Self as ::okm_core::Document>::Key,
            document: &Self,
            names: &[&str],
            buf: &mut Vec<u8>,
        ) {
            // Key-side names, encoded once and sliced per name.
            let key_bytes = ::okm_core::KeyEncode::encode(key);
            let mut key_off = 0usize;
            let mut key_slices: std::collections::HashMap<&str, (usize, usize)> =
                std::collections::HashMap::new();
            for f in <<Self as ::okm_core::Document>::Key as ::okm_core::KeyEncode>::FIELDS {
                key_slices.insert(f.name, (key_off, key_off + f.width));
                key_off += f.width;
            }
            let payload_fields: &[&str] = &[#(#enc_names),*];
            for n in names {
                if key_slices.contains_key(n) {
                    // Ambiguous name (in key AND payload): key wins — the
                    // same shadowing rule as the dynamic side.
                    let (a, b) = key_slices[n];
                    buf.extend_from_slice(&key_bytes[a..b]);
                } else if payload_fields.contains(&n) {
                    document.__okm_encode_named(&[n], buf);
                } else {
                    panic!("unknown group field: {n}");
                }
            }
        }
    }
}

/// FieldDesc table entries: `(name, FieldType, width)`, declaration order.
// reason: every supported field kind carries a `kind` — an unsupported type
// already failed in `field_encoders`, so `kind` is Some here.
#[allow(clippy::expect_used)]
fn field_desc_entries(schema: &DocumentSchema) -> TS2 {
    let documents = schema.fields.iter().map(|f| {
        let name = f.ident.to_string();
        let kind = f.kind.as_ref().expect("field kind");
        let w = &f.width;
        quote! { (::okm_core::FieldDesc { name: #name, ty: #kind, width: #w }) }
    });
    quote! { &[ #(#documents),* ] }
}

/// Const DEFAULTS entries: literal `#[ok_default]` per field, name-keyed.
/// The `Str` case needs &'static str — emitted from the inner str literal
/// of `"x".to_string()` or a bare "x"; non-literal exprs are skipped
/// (dynamic reader falls back to zero).
fn defaults_entries(schema: &DocumentSchema) -> TS2 {
    let documents = schema.fields.iter().filter_map(|f| {
        let name = f.ident.to_string();
        let lit = f.default_lit.as_ref()?;
        Some(quote! { (#name, #lit) })
    });
    quote! { &[ #(#documents),* ] }
}

/// ---- encode: [hot segment][cold TLV] ----
// reason: the field comes out of `schema.fields`, so `position` is Some —
// the tag is its declaration index.
#[allow(clippy::unwrap_used)]
fn emit_payload_encode(schema: &DocumentSchema) -> TS2 {
    // Segment split. Hot = fixed-width fields (contiguous, O(1) offsets);
    // cold = variable-width fields (TLV frames, tag = declaration index
    // over ALL fields so tags stay stable across the hot/cold split).
    let hot_fields: Vec<_> = schema.fields.iter().filter(|f| f.hot).collect();
    let cold_fields: Vec<_> = schema.fields.iter().filter(|f| !f.hot).collect();

    let mut hot_enc = quote! {};
    for f in &hot_fields {
        let enc = &f.enc;
        hot_enc.extend(quote! { #enc });
    }
    let mut cold_enc = quote! {};
    for f in &cold_fields {
        let tag = proc_macro2::Literal::u8_unsuffixed(
            schema
                .fields
                .iter()
                .position(|x| std::ptr::eq(x, *f))
                .unwrap() as u8,
        );
        let len = &f.len_expr;
        let enc = &f.enc;
        cold_enc.extend(quote! {
            buf.push(#tag);
            ::okm_core::put_len(&mut buf, #len);
            #enc
        });
    }
    // No header at all: the hot segment's width is a compile-time fact of the
    // declaration (`HOT_WIDTH`), so the payload is the two segments back to back and
    // an empty document is zero bytes (ADR-0042 as amended).
    quote! {
        #hot_enc
        #cold_enc
    }
}

/// ---- decode: hot walk, cold TLV walk, defaults ----
/// A hot field becomes `let <name> = <dec_val>;` — fixed width, so it is always
/// present (ADR-0075 re-encodes rows before a new generation reads them). Cold
/// fields are matches on their TLV tag, defaulting when the tag is absent. A dec
/// block reads from b[offset..], advances offset, and yields the value.
// reason: same as `emit_payload_encode` — the tag is the field's position in
// `schema.fields`, which the iterator just yielded it from.
#[allow(clippy::unwrap_used)]
fn emit_payload_decode(schema: &DocumentSchema) -> TS2 {
    let hot_fields: Vec<_> = schema.fields.iter().filter(|f| f.hot).collect();
    let cold_fields: Vec<_> = schema.fields.iter().filter(|f| !f.hot).collect();

    let mut hot_dec = quote! {};
    for f in &hot_fields {
        let id = &f.ident;
        let dec = &f.dec;
        // Hygiene (ADR-0053): these arms live in the same scope as the
        // `let <field> = …` bindings, so the template's own names are
        // definition-site; `#id` is interpolated and keeps its call-site span.
        //
        // Every hot field is fixed-width, so `offset + w` never exceeds `hot_end`:
        // there is no defaulting arm, because a field cannot be missing from a hot
        // segment (ADR-0075 re-encodes rows before a new generation reads them). The
        // guard this replaced could never fire.
        hot_dec.extend(quote_spanned! { crate::hyg::mixed()=>
            let #id = #dec;
        });
    }
    let mut cold_dec = quote! {};
    for f in &cold_fields {
        let tag = proc_macro2::Literal::u8_unsuffixed(
            schema
                .fields
                .iter()
                .position(|x| std::ptr::eq(x, *f))
                .unwrap() as u8,
        );
        let id = &f.ident;
        let dec = &f.dec;
        let dflt = &f.default_expr;
        cold_dec.extend(quote_spanned! { crate::hyg::mixed()=>
            let #id = if cold_pos < cold_end && b[cold_pos] == #tag {
                cold_pos += 1;
                let (len, len_n) = ::okm_core::take_len(&b[cold_pos..])
                    .expect("cold frame: truncated length prefix");
                cold_pos += len_n;
                // dec blocks advance `offset`; alias it to the cold cursor
                // for the duration of the frame, then write the position
                // back (String/VarInt decs move it past the value).
                offset = cold_pos;
                let v = #dec;
                cold_pos = offset;
                v
            } else {
                #dflt
            };
        });
    }
    // The hot half's width, as an EXPRESSION over the same width tokens the field
    // encoders use. Parsing the tokens as an integer would silently read an embedded
    // field's width (a const expression such as `<K as KeyEncode>::KEY_LEN`) as 0 and
    // put the cold boundary in the wrong place.
    let hot_widths: Vec<_> = schema
        .fields
        .iter()
        .filter(|f| f.hot)
        .map(|f| &f.width)
        .collect();
    let hot_width_expr = quote! { 0usize #( + (#hot_widths))* };
    quote_spanned! { crate::hyg::mixed()=>
        let mut offset = 0usize;
        let hot_end = #hot_width_expr;
        #hot_dec
        offset = hot_end;
        let cold_end = b.len();
        let mut cold_pos = offset;
        #cold_dec
        let _ = cold_pos;
    }
}

/// The read half of `includes` (ADR-0006): one generated struct holding a
/// covering declaration's payload fields in `INCLUDES` order, typed exactly as
/// in the document, plus the body of `KvIndex::decode_covered`.
///
/// Returns `(struct declaration, Covered type, decode body)`. A declaration
/// with no `includes` covers nothing — the entry value is empty by
/// construction, so `Covered = ()` and the body decodes nothing.
///
/// The segment is located by width alone (the payload encoders write raw field
/// bytes, no frame header), so the decode walks the same order: fixed-width
/// fields cut at their declared width, the trailing variable-width field (at
/// most one, last only — a parse-time rule) takes the remainder, which is
/// exactly the length the payload decoder's `len` local expects.
fn emit_covered(schema: &DocumentSchema, idx: &IdxDecl) -> syn::Result<(TS2, TS2, TS2)> {
    let row_name = &schema.row_name;
    if idx.includes.is_empty() {
        return Ok((quote! {}, quote! { () }, quote! {}));
    }
    let iname = &idx.ident;
    let covered_ident = format_ident!("__OkmCovered_{}_{}", row_name, iname);
    let mut decls = Vec::new();
    let mut stmts = Vec::new();
    let mut names = Vec::new();
    for name in &idx.includes {
        let f = schema
            .fields
            .iter()
            .find(|f| f.ident == *name)
            .ok_or_else(|| {
                syn::Error::new(
                    iname.span(),
                    format!("ok_index[{iname}]: includes field `{name}` is not a payload field"),
                )
            })?;
        let id = &f.ident;
        if f.ty_str == "Secret" {
            // ADR-0069 §3, the same rule as the key half: an included field is
            // copied into the entry VALUE, and an entry value is readable by
            // anything that can scan the index — a copy of the ciphertext in a
            // second face, which no redaction at export can take back out.
            return Err(syn::Error::new(
                id.span(),
                format!(
                    "ok_index[{iname}]: includes `{name}` is a Secret — an include is a copy of the field kept in the index entry, and the entry is readable by anything that can scan it (ADR-0069)"
                ),
            ));
        }
        let dec = &f.dec;
        let ty: syn::Type = syn::parse_str(&f.ty_str).map_err(|e| {
            syn::Error::new(
                id.span(),
                format!(
                    "ok_index[{iname}]: covered field `{name}` type `{}`: {e}",
                    f.ty_str
                ),
            )
        })?;
        decls.push(quote! { pub #id: #ty });
        if f.hot {
            stmts.push(quote_spanned! { crate::hyg::mixed()=> let #id = { #dec }; });
        } else {
            stmts.push(quote_spanned! { crate::hyg::mixed()=>
                let len = b.len() - offset; let #id = { #dec };
            });
        }
        names.push(id.clone());
    }
    let includes_lit: Vec<&String> = idx.includes.iter().collect();
    let decl = quote! {
        #[doc = concat!("Covered fields of access method `", stringify!(#iname), "` over `", stringify!(#row_name), "` — the decoded `includes` segment (ADR-0006).")]
        #[allow(non_camel_case_types)] // generated identity (ADR-0027)
        #[derive(Clone, Debug, PartialEq)]
        pub struct #covered_ident {
            #(#decls),*
        }
    };
    let body = quote_spanned! { crate::hyg::mixed()=>
        let mut offset = 0usize;
        #(#stmts)*
        assert!(
            offset == b.len(),
            "covered segment of `{}`: {} bytes left over (INCLUDES {:?})",
            stringify!(#iname),
            b.len() - offset,
            &[#(#includes_lit),*]
        );
        #covered_ident { #(#names),* }
    };
    Ok((decl, quote! { #covered_ident }, body))
}

/// The read half of the sort segment: one generated struct holding a
/// declaration's index fields in `FIELDS` order, typed exactly as in the row,
/// plus the body of `DecodeIndexFields::decode_index_fields`.
///
/// Returns `(struct declaration, Fields type, decode body)`. The segment is the
/// same raw bytes the payload encoders write (no frame header), so the decode
/// walks the same order as the covered decoder: fixed-width fields cut at their
/// declared width, the single variable-width field — always last — taking the
/// remainder. That is why a scan can hand back the column it sorted by without a
/// second read.
///
/// Two declarations cannot describe their segment and answer `RawFields`: a
/// `func` index (the segment is the function's output, and its type belongs to
/// the function) and a lead face (the segment is key bytes, which the key type
/// already decodes).
fn emit_fields(schema: &DocumentSchema, idx: &IdxDecl) -> syn::Result<(TS2, TS2)> {
    let row_name = &schema.row_name;
    let iname = &idx.ident;
    let covered_b = crate::hyg::ident("b");
    if !idx.func.is_empty() || idx.fields.is_empty() {
        // Nothing in the declaration names the segment's type: hand back the
        // bytes (`RawFields` implements the trait already).
        return Ok((quote! {}, quote! { ::okm_core::RawFields }));
    }
    let fields_ident = format_ident!("__OkmFields_{}_{}", row_name, iname);
    let mut decls = Vec::new();
    let mut stmts = Vec::new();
    let mut names = Vec::new();
    for name in &idx.fields {
        let f = schema
            .fields
            .iter()
            .find(|f| f.ident == *name)
            .ok_or_else(|| {
                syn::Error::new(
                    iname.span(),
                    format!("ok_index[{iname}]: field `{name}` is not a payload field"),
                )
            })?;
        let id = &f.ident;
        if f.ty_str == "Secret" {
            // ADR-0069 §3: an index entry's KEY carries the field's encoded value,
            // so indexing a secret writes a sorted copy of it — the leak the
            // encryption exists to prevent. Refused at expansion, not at run time.
            return Err(syn::Error::new(
                id.span(),
                format!(
                    "ok_index[{iname}]: field `{name}` is a Secret — an index key is a sorted copy of the field, and a sorted copy of a secret is the secret (ADR-0069)"
                ),
            ));
        }
        let dec = &f.dec;
        let ty: syn::Type = syn::parse_str(&f.ty_str).map_err(|e| {
            syn::Error::new(
                id.span(),
                format!("ok_index[{iname}]: field `{name}` type `{}`: {e}", f.ty_str),
            )
        })?;
        decls.push(quote! { pub #id: #ty });
        if f.hot {
            stmts.push(quote_spanned! { crate::hyg::mixed()=> let #id = { #dec }; });
        } else {
            stmts.push(quote_spanned! { crate::hyg::mixed()=>
                let len = b.len() - offset; let #id = { #dec };
            });
        }
        names.push(id.clone());
    }
    let fields_lit: Vec<&String> = idx.fields.iter().collect();
    let decl = quote! {
        #[doc = concat!("Sort segment of access method `", stringify!(#iname), "` over `", stringify!(#row_name), "`, decoded — the fields a scan orders by and, with this, returns.")]
        #[allow(non_camel_case_types)] // generated identity (ADR-0027)
        #[derive(Clone, Debug, PartialEq)]
        pub struct #fields_ident {
            #(#decls),*
        }
    };
    let body = quote_spanned! { crate::hyg::mixed()=>
        let mut offset = 0usize;
        #(#stmts)*
        assert!(
            offset == b.len(),
            "field segment of `{}`: {} bytes left over (FIELDS {:?})",
            stringify!(#iname),
            b.len() - offset,
            &[#(#fields_lit),*]
        );
        #fields_ident { #(#names),* }
    };
    let impl_block = quote! {
        impl ::okm_core::DecodeIndexFields for #fields_ident {
            fn decode_index_fields(#covered_b: &[u8]) -> Self {
                #body
            }
        }
    };
    Ok((quote! { #decl #impl_block }, quote! { #fields_ident }))
}

/// One marker struct + `KvIndex` impl per declared `#[ok_index]` (slot
/// order). A `where(path)` clause contributes an `admits` override
/// (partial index); a `func(path)` clause contributes an `entry_pairs`
/// override (multi-entry fan-out) and the function-index `encode_named`
/// body. Both may coexist on one declaration.
fn emit_index_structs(schema: &DocumentSchema) -> syn::Result<TS2> {
    let row_name = &schema.row_name;
    let key_ty = &schema.key_ty;
    // Hygiene (ADR-0053): the covered decoder binds one local per `includes`
    // field, so its byte-slice parameter is a definition-site name too.
    let covered_b = crate::hyg::ident("b");

    let mut index_out = quote! {};
    for (n, idx) in schema.indexes.iter().enumerate() {
        // Deprecated declaration: slot stays reserved (declaration order
        // is a persistent contract), but nothing is generated — no marker
        // struct, no write path, no scan surface. Stale entries are
        // cleared by Collection::prune_deprecated_slots (ADR-0005).
        if idx.deprecated {
            continue;
        }
        let iname = &idx.ident;
        let slot_lit = proc_macro2::Literal::u16_unsuffixed(declared_slot(
            DECLARED_SLOT_BASE,
            n,
            "index",
            iname.span(),
        )?);
        let struct_ident = format_ident!("__OkmIndex_{}_{}", row_name, iname);
        let probe_emit = emit_index_prefix_probe(schema, idx, &struct_ident)?;
        let fields: Vec<&String> = idx.fields.iter().collect();
        let includes: Vec<&String> = idx.includes.iter().collect();
        let key_names: Vec<&String> = idx.key.iter().collect();
        let slot_doc = format!("{}", n + 1);
        // Function indexes may produce multiple values per document (multi-
        // entry regime): override entry_pairs to fan out. Plain field
        // indexes use the trait default (one pair).
        let pairs_impl = if idx.func.is_empty() {
            quote! {}
        } else {
            let fpath = syn::parse_str::<syn::Expr>(&idx.func).map_err(|e| {
                syn::Error::new_spanned(
                    iname,
                    format!("ok_index[{}]: bad func path `{}`: {e}", idx.ident, idx.func),
                )
            })?;
            quote! {
                fn entry_pairs_into(
                    ns_prefix: &[u8],
                    key: &Self::Key,
                    document: &Self::Document,
                    out: &mut ::okm_core::model::entries::Entries,
                ) {
                    // Partial index (where(path)): a rejected document
                    // contributes no entries at all. Checked once per
                    // document, before any fan-out.
                    if !Self::admits(document) {
                        return;
                    }
                    // One (key, value) pair per produced value, and the
                    // contract is `IntoIterator` (ADR-0055): a single value
                    // arrives as a one-element array, a multi-value result as
                    // a Vec/slice/iterator — the writer does not distinguish
                    // them. The value is computed once and cloned, but it is
                    // always empty: `func` and `includes` are mutually
                    // exclusive, so a function index has no covered segment
                    // (Covered = ()). Key = [ns 2B][slot][value][key prefix].
                    let __okm_vals = ::okm_core::result_segments(#fpath(document));
                    let mut __okm_value = Vec::new();
                    Self::entry_value_into(key, document, &mut __okm_value);
                    for __okm_seg in __okm_vals {
                        // Straight into the write's buffer: one value per
                        // produced segment, no Vec per entry (it would be an
                        // allocation serving a copy).
                        out.push(
                            |buf| {
                                buf.extend_from_slice(ns_prefix);
                                ::okm_core::write_slot(buf, Self::SLOT);
                                buf.extend_from_slice(&__okm_seg);
                                Self::write_key_prefix(key, buf);
                            },
                            |buf| buf.extend_from_slice(&__okm_value),
                        );
                    }
                }
            }
        };
        let func_str = idx.func.clone();
        // Partial index: `where(path)` on the declaration → generated
        // `admits` override delegating to the declared predicate. Absent =
        // the trait default (every document admitted). Legal on plain and
        // function indexes alike — the trait default `entry_pairs` (plain
        // path) consults `admits` too.
        let admits_impl = if idx.filter.is_empty() {
            quote! {}
        } else {
            let fpath = syn::parse_str::<syn::Expr>(&idx.filter).map_err(|e| {
                syn::Error::new_spanned(
                    iname,
                    format!(
                        "ok_index[{}]: bad where path `{}`: {e}",
                        idx.ident, idx.filter
                    ),
                )
            })?;
            quote! {
                fn admits(document: &Self::Document) -> bool {
                    #fpath(document)
                }
            }
        };
        // Function-index regime: the sort segment is `func(&document)`'s
        // result(s), each encoded via IndexFuncResult — a single value
        // yields one entry, an iterator yields one entry per element
        // (multi-entry regime: inverted index, multi-valued fields).
        // The generated encode_named ignores the requested names (the
        // function replaces them); scan_covered still works because the
        // value segment (includes) stays field encoded — with no
        // includes the value is empty.
        let encode_named_body = if idx.func.is_empty() {
            // The field encoders reference `self.#id` (shared with the
            // payload TLV loop), so the walk lives in an inherent method
            // with a real `self` receiver.
            quote! { <Self::Document>::__okm_encode_named(document, names, buf) }
        } else {
            let fpath = syn::parse_str::<syn::Expr>(&idx.func).map_err(|e| {
                syn::Error::new_spanned(
                    iname,
                    format!("ok_index[{}]: bad func path `{}`: {e}", idx.ident, idx.func),
                )
            })?;
            quote! {{
                // Function index: result(s) → index-segment encoding. One
                // segment is written here — the FIRST the function yields
                // (encode_named only feeds scan_covered's sort segment; the
                // per-value fan-out lives in entry_pairs, which writes every
                // value). The same path is what the query side calls on its
                // probe value.
                match ::okm_core::result_segments(#fpath(document)).next() {
                    Some(__okm_seg) => buf.extend_from_slice(&__okm_seg),
                    None => {}
                }
            }}
        };
        // For Reverse<T> payload fields the payload encoder reads
        // `self.field`; __okm_encode_named is an inherent method with a
        // real `self`, so the arm bodies work verbatim.
        let encoded_width_body = if idx.func.is_empty() {
            quote! { Some(<Self::Document>::__okm_encoded_width(document, names)) }
        } else {
            // A function index's segment is `func(&document)`'s encoding: the
            // named-field walk cannot see it, so the segment sizes itself.
            quote! { None }
        };
        let (covered_decl, covered_ty, covered_body) = emit_covered(schema, idx)?;
        let (fields_decl, fields_ty) = emit_fields(schema, idx)?;
        index_out.extend(quote! {
            #[doc = concat!("Access method `", stringify!(#iname), "` over `", stringify!(#row_name), "` (slot ", #slot_doc, ", ADR-0005/0006).")]
            #[allow(non_camel_case_types, non_snake_case)] // generated identities (ADR-0027)
            #[derive(Clone, Copy, Debug)]
            pub struct #struct_ident;

            #covered_decl
            #fields_decl

            impl ::okm_core::KvIndex for #struct_ident {
                type Key = #key_ty;
                type Document = #row_name;
                type Fields = #fields_ty;
                const SLOT: ::okm_core::index::Slot = #slot_lit;
                const FIELDS: &'static [&'static str] = &[#(#fields),*];
                const INCLUDES: &'static [&'static str] = &[#(#includes),*];
                const KEY_PREFIX: &'static [&'static str] = &[#(#key_names),*];
                const FUNC: &'static str = #func_str;

                type Covered = #covered_ty;

                #[allow(clippy::ptr_arg, unused_variables)] // &mut Vec is the encoder-API shape; `len` is unused by some cold decoders
                fn decode_covered(#covered_b: &[u8]) -> Self::Covered {
                    #covered_body
                }

                #[allow(clippy::ptr_arg)] // &mut Vec is the encoder-API shape
                fn encode_named(
                    _key: &Self::Key,
                    document: &Self::Document,
                    names: &[&str],
                    buf: &mut Vec<u8>,
                ) {
                    #encode_named_body
                }

                #[allow(unused_variables)] // `_key` stays unused for field indexes
                fn encoded_width(
                    _key: &Self::Key,
                    document: &Self::Document,
                    names: &[&str],
                ) -> Option<usize> {
                    #encoded_width_body
                }
                #pairs_impl
                #admits_impl
            }

            #probe_emit
        });
    }
    Ok(index_out)
}

/// One marker struct + `KvIndex` impl + typed probe builder per declared
/// `#[ok_lead]` (ADR-0054).
///
/// The impl is DELEGATION to the key's own encoding: the segment is a
/// permutation of identity fields, so `encode_named` forwards to
/// `KeyEncode::encode_field_named` and nothing in this impl reads the document.
/// That is also why a lead face can never be covering — `INCLUDES` is empty by
/// declaration, and the parser refuses the keyword.
///
/// The probe builder cannot take concrete parameter types (the key is another
/// item, invisible at expansion), so each step is generic over `KeyFieldValue`
/// and carries a const assertion against the key's own field table — the check
/// the compiler can still make, one clock later than `ok_index`'s.
fn emit_lead_structs(schema: &DocumentSchema) -> syn::Result<TS2> {
    let row_name = &schema.row_name;
    let key_ty = &schema.key_ty;
    // Hygiene (ADR-0053): the covered decoder binds no field locals, but its
    // byte-slice parameter is still a generated name.
    let lead_b = crate::hyg::ident("b");
    let mut out = quote! {};
    for (n, lead) in schema.leads.iter().enumerate() {
        // Deprecated: the slot stays reserved (declaration order is a
        // persistent contract), nothing is generated.
        if lead.deprecated {
            continue;
        }
        let slot_lit = proc_macro2::Literal::u16_unsuffixed(declared_slot(
            LEAD_SLOT_BASE,
            n,
            "lead",
            lead.ident.span(),
        )?);
        let iname = &lead.ident;
        let slot_doc = format!("{}", n + 1);
        let fields: Vec<&String> = lead.fields.iter().collect();
        let key_names: Vec<&String> = lead.key.iter().collect();
        let struct_ident = format_ident!("__OkmLead_{}_{}", row_name, iname);

        let suffix = format!("{}_{}", row_name, iname);
        let builder = format_ident!("__OkmLeadPrefixBuilder_{}", suffix);
        let state_ids: Vec<syn::Ident> = (0..=lead.fields.len())
            .map(|i| format_ident!("__OkmLeadPrefix_{}_{}", suffix, i))
            .collect();
        let state_defs = state_ids.iter().map(|st| {
            quote! {
                #[doc(hidden)]
                #[derive(Debug)]
                pub struct #st;
            }
        });
        let start = &state_ids[0];
        // Declaration-level check (ADR-0054): every declared name must BE a key
        // field. Without it a typo writes an empty segment — the entry still
        // exists (the tail distinguishes rows) but the face sorts by nothing,
        // and only a typed probe would ever complain.
        let mut name_checks = Vec::new();
        for name in &lead.fields {
            let lit = proc_macro2::Literal::string(name);
            name_checks.push(quote! {
                const _: () = assert!(
                    ::okm_core::key_field_exists(
                        <#key_ty as ::okm_core::KeyEncode>::FIELDS,
                        #lit,
                    ),
                    "ok_lead: a declared field is not a field of this key (ADR-0054)"
                );
            });
        }
        let mut steps = Vec::new();
        for (i, name) in lead.fields.iter().enumerate() {
            let fname = format_ident!("{}", name);
            let cur = &state_ids[i];
            let next = &state_ids[i + 1];
            let doc = format!(
                "Constrain `{name}` — declared lead field {} of the key.",
                i + 1
            );
            steps.push(quote! {
                impl #builder<#cur> {
                    #[doc = #doc]
                    pub fn #fname<T: ::okm_core::KeyFieldValue>(self, v: T) -> #builder<#next> {
                        // ADR-0054: the declaration is checked where both sides
                        // are visible — a const assertion against the key's own
                        // field table, not an expansion-time parse.
                        const {
                            assert!(
                                ::okm_core::key_field_matches(
                                    <#key_ty as ::okm_core::KeyEncode>::FIELDS,
                                    #name,
                                    <T as ::okm_core::KeyFieldValue>::KIND,
                                    <T as ::okm_core::KeyFieldValue>::WIDTH,
                                ),
                                "ok_lead: this name is not a key field of this key, or the value's kind/width does not match it (ADR-0054)"
                            )
                        };
                        let mut buf = self.bytes;
                        ::okm_core::KeyFieldValue::write_be(&v, &mut buf);
                        #builder {
                            bytes: buf,
                            _state: ::core::marker::PhantomData,
                        }
                    }
                }
            });
        }
        out.extend(quote! {
            #[doc = concat!("Lead face `", stringify!(#iname), "` over `", stringify!(#row_name), "` (slot ", #slot_doc, ", ADR-0054).")]
            #[allow(non_camel_case_types, non_snake_case)] // generated identities (ADR-0027)
            #[derive(Clone, Copy, Debug)]
            pub struct #struct_ident;

            #(#name_checks)*

            impl ::okm_core::KvIndex for #struct_ident {
                type Key = #key_ty;
                type Document = #row_name;
                /// A lead face's segment IS the key's own bytes: the key type
                /// already decodes them, so nothing is re-typed here.
                type Fields = ::okm_core::RawFields;
                const SLOT: ::okm_core::index::Slot = #slot_lit;
                const FIELDS: &'static [&'static str] = &[#(#fields),*];
                const INCLUDES: &'static [&'static str] = &[];
                const KEY_PREFIX: &'static [&'static str] = &[#(#key_names),*];
                const FUNC: &'static str = "";
                /// A lead face covers nothing: its entry IS identity.
                type Covered = ();

                fn decode_covered(#lead_b: &[u8]) -> Self::Covered {
                    let _ = #lead_b;
                }

                fn encode_named(
                    key: &Self::Key,
                    _document: &Self::Document,
                    names: &[&str],
                    buf: &mut Vec<u8>,
                ) {
                    // Same bytes the key already encodes, asked for in the
                    // declaration's order (a permutation of the declaration).
                    ::okm_core::KeyEncode::encode_field_named(key, buf, names);
                }

                fn encoded_width(
                    _key: &Self::Key,
                    _document: &Self::Document,
                    names: &[&str],
                ) -> Option<usize> {
                    Some(<Self::Key as ::okm_core::KeyEncode>::field_width_named(names))
                }

                /// The point of a lead face: no document is involved, so the
                /// entry follows from the key alone (ADR-0054) — which is what
                /// lets `rebuild_faces` repair it without decoding a row.
                fn entry_pairs_key_only(
                    ns_prefix: &[u8],
                    key: &Self::Key,
                ) -> Vec<(Vec<u8>, Vec<u8>)> {
                    let width = <Self::Key as ::okm_core::KeyEncode>::field_width_named(
                        <Self as ::okm_core::KvIndex>::FIELDS,
                    );
                    let entry = <Self as ::okm_core::KvIndex>::entry_key_with(
                        ns_prefix,
                        key,
                        Some(width),
                        |buf| {
                            ::okm_core::KeyEncode::encode_field_named(
                                key,
                                buf,
                                <Self as ::okm_core::KvIndex>::FIELDS,
                            );
                        },
                    );
                    // A lead face covers nothing: the value is empty by
                    // declaration, not by accident.
                    vec![(entry, Vec::new())]
                }
            }

            #(#state_defs)*
            /// Typed prefix probe for this lead face: `finish()` at any depth is
            /// a legal probe, and the empty one scans the whole face.
            #[doc(hidden)]
            pub struct #builder<S> {
                bytes: Vec<u8>,
                _state: ::core::marker::PhantomData<S>,
            }
            impl<S> #builder<S> {
                pub fn finish(self) -> ::okm_core::IndexProbe<#struct_ident> {
                    ::okm_core::IndexProbe::new(self.bytes)
                }
            }
            impl #struct_ident {
                pub fn prefix() -> #builder<#start> {
                    #builder {
                        bytes: Vec::new(),
                        _state: ::core::marker::PhantomData,
                    }
                }
            }
            #(#steps)*
        });
    }
    Ok(out)
}

/// Typed prefix-probe builder for one access method: the mirror of the key-side
/// builder (`K::prefix()`), over this index's declared `fields(..)` order.
///
/// Emitted only for plain field indexes: a `func(...)` index has no field
/// segment to name (its key bytes are the function's output), so a typed probe
/// there would have nothing to take values for.
fn emit_index_prefix_probe(
    schema: &DocumentSchema,
    idx: &IdxDecl,
    marker: &syn::Ident,
) -> syn::Result<TS2> {
    if idx.fields.is_empty() {
        return Ok(quote! {});
    }
    let suffix = format!("{}_{}", schema.row_name, idx.ident);
    let builder = format_ident!("__OkmIndexPrefixBuilder_{}", suffix);
    let state_ids: Vec<syn::Ident> = (0..=idx.fields.len())
        .map(|i| format_ident!("__OkmIndexPrefix_{}_{}", suffix, i))
        .collect();
    let state_defs = state_ids.iter().map(|s| {
        quote! {
            #[doc(hidden)]
            #[derive(Debug)]
            pub struct #s;
        }
    });
    let start = &state_ids[0];
    let mut steps = Vec::new();
    for (i, name) in idx.fields.iter().enumerate() {
        let field = schema
            .fields
            .iter()
            .find(|f| f.ident == name.as_str())
            .ok_or_else(|| {
                syn::Error::new(
                    idx.ident.span(),
                    format!(
                        "ok_index {}: `fields({name})` names a field the payload does not declare",
                        idx.ident
                    ),
                )
            })?;
        let fname = &field.ident;
        let ty: syn::Type = syn::parse_str(&field.ty_str).map_err(|_| {
            syn::Error::new(
                fname.span(),
                format!(
                    "ok_index prefix builder: cannot name type `{}`",
                    field.ty_str
                ),
            )
        })?;
        let enc_val = value_encoder(&field.enc, fname);
        let cur = &state_ids[i];
        let next = &state_ids[i + 1];
        let doc = format!("Constrain `{name}` — declared index field {}.", i + 1);
        steps.push(quote! {
            impl #builder<#cur> {
                #[doc = #doc]
                pub fn #fname(self, v: #ty) -> #builder<#next> {
                    let mut buf = self.bytes;
                    #enc_val
                    #builder {
                        bytes: buf,
                        _state: ::core::marker::PhantomData,
                    }
                }
            }
        });
    }
    Ok(quote! {
        #(#state_defs)*
        /// Typed prefix probe for this access method: `finish()` at any depth is
        /// a legal probe, and the empty one scans the whole index.
        #[doc(hidden)]
        pub struct #builder<S> {
            bytes: Vec<u8>,
            _state: ::core::marker::PhantomData<S>,
        }
        impl<S> #builder<S> {
            /// Close the probe at the current depth.
            pub fn finish(self) -> ::okm_core::IndexProbe<#marker> {
                ::okm_core::IndexProbe::new(self.bytes)
            }
        }
        impl #marker {
            /// Begin a typed prefix probe over this access method's declared
            /// `fields(..)`, in declaration order — the index-side mirror of
            /// `K::prefix()` (ADR-0049).
            pub fn prefix() -> #builder<#start> {
                #builder {
                    bytes: Vec::new(),
                    _state: ::core::marker::PhantomData,
                }
            }
        }
        #(#steps)*
    })
}

/// index_entries: statically expands every (entry_key, entry_value) pair
/// per declared #[ok_index] (slot order) — no runtime registry needed;
/// the declaration is the registry. Function indexes may fan out to
/// multiple pairs per document (multi-entry regime).
fn emit_index_entries(schema: &DocumentSchema) -> syn::Result<TS2> {
    let row_name = &schema.row_name;
    let entry_calls = schema
        .indexes
        .iter()
        .filter(|idx| !idx.deprecated)
        .map(|idx| {
            let struct_ident = format_ident!("__OkmIndex_{}_{}", row_name, idx.ident);
            quote! {
                <#struct_ident as ::okm_core::KvIndex>::entry_pairs_into(ns, key, document, out);
            }
        });
    // Lead faces derive from the KEY alone (ADR-0054): the payload-free path is
    // the face's own, not a signature-shaped call with an unused argument.
    let lead_entry_calls = schema
        .leads
        .iter()
        .filter(|lead| !lead.deprecated)
        .map(|lead| {
            let struct_ident = format_ident!("__OkmLead_{}_{}", row_name, lead.ident);
            quote! {
                out.extend(<#struct_ident as ::okm_core::KvIndex>::entry_pairs_key_only(ns, key));
            }
        });
    // Deprecated slots: declaration positions (1-based) whose entries are
    // stale after the declaration was marked `deprecated` — consumed by
    // `Collection::prune_deprecated_slots` (prefix-scan + delete).
    let mut dep_slots: Vec<TS2> = Vec::new();
    for (n, idx) in schema.indexes.iter().enumerate() {
        if !idx.deprecated {
            continue;
        }
        let lit = proc_macro2::Literal::u16_unsuffixed(declared_slot(
            DECLARED_SLOT_BASE,
            n,
            "index",
            idx.ident.span(),
        )?);
        dep_slots.push(quote! { #lit });
    }
    for (n, lead) in schema.leads.iter().enumerate() {
        if !lead.deprecated {
            continue;
        }
        let lit = proc_macro2::Literal::u16_unsuffixed(declared_slot(
            LEAD_SLOT_BASE,
            n,
            "lead",
            lead.ident.span(),
        )?);
        dep_slots.push(quote! { #lit });
    }
    let dep_const = quote! {
        /// Slots reserved by `deprecated` index or lead declarations —
        /// entries here are stale (written before the deprecation) and are
        /// cleared by `Collection::prune_deprecated_slots`.
        const DEPRECATED_SLOTS: &'static [::okm_core::index::Slot] = &[#(#dep_slots),*];
    };
    // The declaration table behind `FACES` (ADR-0048): the same list that
    // allocated the slots, carried as data so a store can be told apart from one
    // written under another declaration.
    let mut decl_items: Vec<TS2> = Vec::new();
    for (n, idx) in schema.indexes.iter().enumerate() {
        let slot = declared_slot(DECLARED_SLOT_BASE, n, "index", idx.ident.span())?;
        let slot_lit = proc_macro2::Literal::u16_unsuffixed(slot);
        let name = idx.ident.to_string();
        let fields = &idx.fields;
        let includes = &idx.includes;
        let func = &idx.func;
        let deprecated = idx.deprecated;
        let key_names = &idx.key;
        let filter = &idx.filter;
        decl_items.push(quote! {
            ::okm_core::model::faces::IndexDecl {
                name: #name,
                slot: #slot_lit,
                fields: &[#(#fields),*],
                includes: &[#(#includes),*],
                func: #func,
                deprecated: #deprecated,
                key_prefix: &[#(#key_names),*],
                filter: #filter,
            }
        });
    }
    for (n, lead) in schema.leads.iter().enumerate() {
        let slot = declared_slot(LEAD_SLOT_BASE, n, "lead", lead.ident.span())?;
        let slot_lit = proc_macro2::Literal::u16_unsuffixed(slot);
        let name = lead.ident.to_string();
        let fields = &lead.fields;
        let deprecated = lead.deprecated;
        let key_names = &lead.key;
        decl_items.push(quote! {
            ::okm_core::model::faces::IndexDecl {
                name: #name,
                slot: #slot_lit,
                fields: &[#(#fields),*],
                includes: &[],
                func: "",
                deprecated: #deprecated,
                key_prefix: &[#(#key_names),*],
                filter: "",
            }
        });
    }
    let decls_const = quote! {
        /// The structural faces this declaration owns (ADR-0048): every
        /// declared index, then every lead face (ADR-0054), in declaration
        /// order. `FACES` is its compile-time fingerprint; the store carries
        /// that number, so a face built under another declaration can be told
        /// apart from a current one. The slot family is the discriminator.
        const INDEX_DECLS: &'static [::okm_core::model::faces::IndexDecl] = &[#(#decl_items),*];
    };
    Ok(quote! {
        /// The payload-free half (ADR-0054): lead entries are a function of the
        /// key, so `rebuild_faces` can repair them without decoding a row.
        fn key_entries(key: &Self::Key, ns: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
            let mut out = Vec::new();
            #(#lead_entry_calls)*
            let _ = key;
            let _ = ns;
            out
        }

        fn index_entries_into(
            key: &Self::Key,
            document: &Self,
            ns: &[u8],
            out: &mut ::okm_core::model::entries::Entries,
        ) {
            // One source of truth for the key-only half: a lead face is written
            // here and there through the same call.
            for (k, v) in Self::key_entries(key, ns) {
                out.extend_pair(&k, &v);
            }
            #(#entry_calls)*
        }
        #dep_const
        #decls_const
    })
}

/// Reduces: `#[ok_reduce(MyLogic { group(a, b) })]` — the user
/// implements `okm_core::ReduceLogic` on `MyLogic` (Acc + fold/unfold);
/// the derive generates the `okm_core::Reduce` impl on the SAME type
/// (SLOT/GROUP come from the declaration) plus the Document hook override
/// running each reduce's read-modify-write. Returns
/// (trait impls, hook fn body to splice inside `impl Document`).
fn emit_reduces(schema: &DocumentSchema) -> syn::Result<(TS2, TS2)> {
    let row_name = &schema.row_name;
    let _n_idx = schema.indexes.len();

    let mut impls = quote! {};
    let mut calls = quote! {};
    for (n, red) in schema.reduces.iter().enumerate() {
        let slot_lit = proc_macro2::Literal::u16_unsuffixed(declared_slot(
            REDUCE_SLOT_BASE,
            n,
            "reduce",
            red.ident.span(),
        )?);
        let group: Vec<&String> = red.group.iter().collect();

        // Preset combinators (ADR-0023): `Count`/`Sum(f)`/`HighWater(f)`/
        // `LowWater(f)` expand to a LOCAL zero-size logic type whose
        // `ReduceLogic` impl forwards to the okm-core preset (a foreign
        // generic type cannot receive a local trait impl — coherence),
        // keeping the accumulator semantics in core: written, reviewed,
        // tested once. Field-based presets additionally get a marker
        // type whose generated `ReduceFieldSource` impl resolves the
        // declared field by the two-source rule (KEY WINS, ADR-0024).
        // User-written logic names pass through unchanged.
        const PRESETS: &[&str] = &["Count", "Sum", "HighWater", "LowWater"];
        let is_preset = PRESETS.contains(&red.logic.as_str());
        let red_doc = &red.logic;
        let marker = quote::format_ident!("__OkmReduce_{}_{}", row_name, n);
        let field_marker: Option<syn::Ident> = red
            .field
            .as_ref()
            .map(|f| quote::format_ident!("__OkmReduceSource_{}_{}_{}", row_name, n, f));
        let logic: TS2 = if is_preset {
            quote! { #marker }
        } else {
            let ty: syn::Type = syn::parse_str(&red.logic).map_err(|e| {
                syn::Error::new_spanned(
                    &red.ident,
                    format!(
                        "ok_reduce[{}]: bad logic type `{}`: {e}",
                        red.ident, red.logic
                    ),
                )
            })?;
            quote! { #ty }
        };

        if is_preset {
            let forward = match red.logic.as_str() {
                "Count" => quote! { ::okm_core::Count::<#row_name> },
                other => {
                    // Internal invariant: every non-Count preset is parsed with a
                    // required field argument, so its x_source marker exists.
                    #[allow(clippy::unwrap_used, clippy::unwrap_in_result)]
                    let fm = field_marker.as_ref().unwrap();
                    let preset = quote::format_ident!("{}", other);
                    quote! { ::okm_core::#preset::<#fm> }
                }
            };
            if let (Some(fm), Some(field)) = (&field_marker, &red.field) {
                // The ACC TYPE follows the FIELD (ADR-0023 amendment):
                // the declared payload field's type drives the readback
                // branch and the accumulator. Unsigned integers widen to
                // u64; signed integers accumulate as i64 (two's
                // complement BE wire); Quant<f64, P> accumulates in its
                // exact fixed-point i64 wire. A field unknown to this
                // document's payload resolves through the two-source walk
                // (a KEY field): the key encoding carries no sign
                // information, so it reads back unsigned by width —
                // signed key fields are outside the preset contract. A
                // non-integer field panics with its name at the first
                // fold (compile-time checking is impossible — the key
                // struct is a separate expansion).
                let field_ty = schema
                    .fields
                    .iter()
                    .find(|f| f.ident == **field)
                    .map(|f| f.ty_str.clone());
                let (acc_ty, readback, readback_u64) = match field_ty.as_deref() {
                    Some("u8") | Some("u16") | Some("u32") | Some("u64") | None => (
                        quote! { u64 },
                        quote! {
                            match buf.len() {
                                1 => buf[0] as u64,
                                2 => u16::from_be_bytes(buf.as_slice().try_into().unwrap()) as u64,
                                4 => u32::from_be_bytes(buf.as_slice().try_into().unwrap()) as u64,
                                8 => u64::from_be_bytes(buf.as_slice().try_into().unwrap()),
                                other => panic!(
                                    "ok_reduce preset: field `{}` must be an integer (1/2/4/8-byte) field, got {other} bytes",
                                    #field
                                ),
                            }
                        },
                        None,
                    ),
                    Some("i8") | Some("i16") | Some("i32") | Some("i64") => (
                        quote! { i64 },
                        quote! {
                            match buf.len() {
                                1 => buf[0] as i8 as i64,
                                2 => i16::from_be_bytes(buf.as_slice().try_into().unwrap()) as i64,
                                4 => i32::from_be_bytes(buf.as_slice().try_into().unwrap()) as i64,
                                8 => i64::from_be_bytes(buf.as_slice().try_into().unwrap()),
                                other => panic!(
                                    "ok_reduce preset: field `{}` must be an integer (1/2/4/8-byte) field, got {other} bytes",
                                    #field
                                ),
                            }
                        },
                        // Watermark presets (u64 comparison domain) reject a
                        // signed field at the first fold — the sign lives in
                        // the wire's top bit, an unsigned readback would lie.
                        Some(quote! {
                            panic!(
                                "ok_reduce preset: HighWater/LowWater require an unsigned field; `{}` is signed — watermarks are an unsigned-domain contract",
                                #field
                            )
                        }),
                    ),
                    Some(t) if t.starts_with("Quant<") => (
                        // Quant<f64, P>: the payload wire IS a fixed-point
                        // i64 — summing in the wire domain is exact and
                        // reversible; the reader interprets the acc with
                        // the same precision P.
                        quote! { i64 },
                        quote! {
                            if buf.len() == 8 {
                                i64::from_be_bytes(buf.as_slice().try_into().unwrap())
                            } else {
                                panic!(
                                    "ok_reduce preset: field `{}` must be an 8-byte Quant field, got {} bytes",
                                    #field,
                                    buf.len()
                                )
                            }
                        },
                        Some(quote! {
                            panic!(
                                "ok_reduce preset: HighWater/LowWater require an unsigned field; `{}` is Quant — watermarks are an unsigned-domain contract",
                                #field
                            )
                        }),
                    ),
                    Some(other) => {
                        return Err(syn::Error::new_spanned(
                            &red.ident,
                            format!(
                                "ok_reduce[{}]: field `{}` has type `{}` — Sum supports unsigned/signed integers and Quant; other shapes stay user-written ReduceLogic",
                                red.ident, field, other
                            ),
                        ))
                    }
                };
                let u64_method = match readback_u64 {
                    Some(panic_body) => quote! {
                        fn reduce_field_u64(
                            _key: &<#row_name as ::okm_core::Document>::Key,
                            _document: &#row_name,
                        ) -> u64 {
                            #panic_body
                        }
                    },
                    None => quote! {
                        fn reduce_field_u64(
                            key: &<#row_name as ::okm_core::Document>::Key,
                            document: &#row_name,
                        ) -> u64 {
                            Self::reduce_field_acc(key, document)
                        }
                    },
                };
                impls.extend(quote! {
                    #[doc = concat!("Marker for the `", #field, "` aggregate source (ADR-0023 preset).")]
                    #[allow(non_camel_case_types, non_snake_case)] // generated marker identity, not user API (ADR-0027)
                    pub struct #fm;
                    impl ::okm_core::ReduceFieldSource for #fm {
                        type Doc = #row_name;
                        type Acc = #acc_ty;
                        fn reduce_field_acc(
                            key: &<#row_name as ::okm_core::Document>::Key,
                            document: &#row_name,
                        ) -> Self::Acc {
                            let mut buf = Vec::new();
                            <#row_name>::__okm_encode_group_named(key, document, &[#field], &mut buf);
                            #readback
                        }
                        #u64_method
                    }
                });
            }
            // Local forwarding logic: semantics live in the core preset.
            impls.extend(quote! {
                #[doc = concat!("ADR-0023 preset `", #red_doc, "` (local forward marker).")]
                #[allow(non_camel_case_types, non_snake_case)] // generated marker identity, not user API (ADR-0027)
                pub struct #marker;
                impl ::okm_core::ReduceLogic for #marker {
                    type Document = #row_name;
                    type Acc = <#forward as ::okm_core::ReduceLogic>::Acc;
                    fn fold(acc: &mut Self::Acc, key: &<#row_name as ::okm_core::Document>::Key, item: &#row_name) {
                        <#forward as ::okm_core::ReduceLogic>::fold(acc, key, item);
                    }
                    fn unfold(acc: &mut Self::Acc, key: &<#row_name as ::okm_core::Document>::Key, item: &#row_name) {
                        <#forward as ::okm_core::ReduceLogic>::unfold(acc, key, item);
                    }
                }
            });
        }

        impls.extend(quote! {
            impl ::okm_core::Reduce for #logic {
                const SLOT: ::okm_core::index::Slot = #slot_lit;
                const GROUP: &'static [&'static str] = &[ #(#group),* ];
                fn group_bytes(
                    key: &<#row_name as ::okm_core::Document>::Key,
                    document: &#row_name,
                ) -> Vec<u8> {
                    // Two-source named walk (ADR-0024): a group name
                    // resolves to the KEY's encoding or the payload's —
                    // whichever struct declares it; a name in both is a
                    // compile error (schema validation below).
                    let mut buf = Vec::new();
                    <#row_name>::__okm_encode_group_named(key, document, Self::GROUP, &mut buf);
                    buf
                }
            }
        });
        calls.extend(quote! {{
            // One orchestration for both forms (ADR-0076 §2): the entry key and the fold
            // belong to the declaration, the read-modify-write does not.
            let __okm_ek = <#logic as ::okm_core::Reduce>::entry_key(_ns, _key, _row);
            let mut __okm_ledger = ::okm_core::model::reduce::StoreLedger { store: _store };
            ::okm_core::model::reduce::apply_group(
                &mut __okm_ledger,
                &__okm_ek,
                // The typed path's seed is a Rust default, which cannot fail; the host path's
                // can, and `apply_group` takes one shape for both.
                || ::core::result::Result::Ok(::core::default::Default::default()),
                true,
                |__okm_acc: &mut <#logic as ::okm_core::ReduceLogic>::Acc| {
                    if _add {
                        <#logic as ::okm_core::ReduceLogic>::fold(__okm_acc, _key, _row);
                    } else {
                        <#logic as ::okm_core::ReduceLogic>::unfold(__okm_acc, _key, _row);
                    }
                    ::core::result::Result::Ok(())
                },
            )?;
        }});
    }
    if schema.reduces.is_empty() {
        return Ok((quote! {}, quote! {}));
    }
    let hook = quote! {
        fn __okm_apply_reduces<S: ::okm_core::VirtualStorage>(
            _store: &mut S,
            _key: &Self::Key,
            _row: &Self,
            _ns: &[u8],
            _add: bool,
        ) -> ::okm_core::error::Result<()> {
            #calls
            ::core::result::Result::Ok(())
        }
    };
    Ok((impls, hook))
}

/// Subscribe: `#[ok_subscribe]` or `#[ok_subscribe(RowEvent::User)]` —
/// the write-path event send (ADR-0008). The annotation declares the
/// subscribe entry point; there is NO handler here. Returns (static items
/// to place beside the impl, hook fn body to splice inside `impl Document`).
///
/// One shape only: the send wraps the event in the generated enum's
/// variant (variant = document type name) and goes through that enum's global
/// sink cell (`::okm_subscribe::` module generated by the build
/// script). The per-document-type bare subscription is explicitly unsupported.
fn emit_subscribe(schema: &DocumentSchema) -> syn::Result<(TS2, TS2)> {
    let row_name = &schema.row_name;
    let Some(sub) = &schema.subscribe else {
        return Ok((quote! {}, quote! {}));
    };
    let en = syn::parse_str::<syn::Ident>(&sub.enum_name).map_err(|e| {
        syn::Error::new_spanned(
            row_name,
            format!("ok_subscribe: bad enum name `{}`: {e}", sub.enum_name),
        )
    })?;
    // The variant IS the document type name — derived by build.rs, so a send
    // site can never drift from the declaration (compile error on mismatch).
    let var = row_name;
    let cell = syn::parse_str::<syn::Ident>(&format!("SINK_{}", sub.enum_name.to_uppercase()))
        .map_err(|e| {
            syn::Error::new_spanned(
                row_name,
                format!("ok_subscribe: bad cell name from `{}`: {e}", sub.enum_name),
            )
        })?;
    let hook = quote! {
        fn __okm_emit_event(
            _op: ::okm_core::subscribe::Op,
            _epoch: u64,
            _key: &Self::Key,
            _row: &Self,
        ) {
            // Best-effort: no sink registered / sink rejected =
            // event dropped; the write path is never blocked
            // (ADR-0008). Clone only happens on subscribed documents.
            // Path contract: the consuming crate declares
            // `mod okm_subscribe` at ITS crate root and bridges
            // the build.rs-generated module there. The cell name
            // derives from the enum name (SINK_<ENUM>), matching
            // build.rs generation.
            crate::okm_subscribe::#cell.emit(
                crate::okm_subscribe::#en::#var(::okm_core::subscribe::Event::new(
                    _op, _epoch, _key.clone(), _row.clone(),
                )),
            );
        }
    };
    // The enum cell lives in ::okm_subscribe (build script) — no per-document
    // statics in the document's own module.
    Ok((quote! {}, hook))
}

/// The inherent named-field walk + the full `Document` trait impl, assembled
/// from the other emit functions' output.
// reason: two internal invariants — `field_desc_entries` needs `kind` (Some for
// every supported field kind) and the `Ref`/`Refs` arms need the key type that
// was parsed in the same iteration that pushed `embed_fields`.
#[allow(clippy::expect_used, clippy::unwrap_in_result)]
pub(crate) fn emit_row_impl(schema: &DocumentSchema) -> syn::Result<TS2> {
    let row_name = &schema.row_name;
    let key_ty = &schema.key_ty;
    // Hygiene (ADR-0053): the decoder's byte-slice parameter is a generated
    // local like every other name in that body, so a payload field called `b`
    // cannot shadow it.
    let decode_b = crate::hyg::ident("b");
    // #[ok_ns(N)] → the document's table ns prefix bytes (big-endian u16,
    // matching the raw `[ns 2B]` header). Absent = default empty.
    // #[ok_uncaptured] → the table never enters the changelog. Emitted as the negative of
    // the trait's default, so the constant is the primitive and the attribute is only its
    // spelling (a hand-written `Document` impl sets the constant directly).
    let captured_const = if schema.uncaptured {
        quote! { const CAPTURED: bool = false; }
    } else {
        quote! {}
    };
    // #[ok_name("...")] → the table's NAME: what a table is called outside the
    // store (export columns, the catalog, import). Absent = the trait's "" —
    // unnamed, and an export refuses it instead of spelling the struct name.
    let name_const = match &schema.name {
        Some(n) => {
            let lit = proc_macro2::Literal::string(n);
            quote! { const TABLE_NAME: &'static str = #lit; }
        }
        None => quote! {},
    };
    // #[ok_redact] on a field → the name joins the export's NULL list (ADR-0069
    // §4). Emitted only when non-empty, so a table without secrets carries no
    // constant at all and the trait's default (the empty slice) is the answer.
    let redacted_lits: Vec<proc_macro2::Literal> = schema
        .fields
        .iter()
        .filter(|f| f.redact)
        .map(|f| proc_macro2::Literal::string(&f.ident.to_string()))
        .collect();
    let redacted_const = if redacted_lits.is_empty() {
        quote! {}
    } else {
        quote! { const REDACTED: &'static [&'static str] = &[#(#redacted_lits),*]; }
    };
    let ns = schema.ns;
    // The generation is one bit of the address (ADR-0075 §2): the parity of LAYOUT_VERSION in
    // the high bit of the ns's first byte. `ns < 0x8000` is asserted where the declaration is
    // parsed, so the bit is free. Everything else — offsets, slot positions, key widths —
    // stays where it was, which is why it is a bit and not a byte.
    let parity = (schema.layout_version & 1) << 7;
    let (ns_hi, ns_lo) = (((ns >> 8) as u8) | parity, (ns & 0xff) as u8);
    // `#[ok_shared_ns_in_tests]` declares no marker (two test declarations may share the ns), so the static
    // has no module-level name to take — it gets one of its own inside the const, which is
    // still one per type and still not a generic scope.
    let plan_const = if schema.shared_ns_in_tests {
        quote! {
            const PLAN: &'static ::std::sync::OnceLock<::okm_core::model::table_plan::TablePlan> = {
                static PLAN: ::std::sync::OnceLock<::okm_core::model::table_plan::TablePlan> =
                    ::std::sync::OnceLock::new();
                &PLAN
            };
        }
    } else {
        let entry = quote::format_ident!("__OKM_NS_{}_ENTRY", ns);
        quote! {
            const PLAN: &'static ::std::sync::OnceLock<::okm_core::model::table_plan::TablePlan> =
                &#entry;
        }
    };
    let ns_const = quote! {
        const NS_PREFIX: &'static [u8] = &[#ns_hi, #ns_lo];
        const NS: u16 = #ns;
    };
    // The ns claim: an item whose NAME is the ns, emitted beside the declaration.
    // Two documents claiming one ns in one module define it twice, and a name
    // cannot be defined twice -- so an accidental reuse is a build error with the
    // ns in the message, not a silent second table in someone else's keyspace.
    // `#[ok_shared_ns_in_tests]` is the opt-out, and it is named for its only
    // audience: a test that needs two declarations at one ns (a twin to refuse, a
    // generation pair). Production code does not share a namespace.
    //
    // A `const` rather than a struct: the name is all that carries meaning, the
    // value namespace needs only the `dead_code` allow (ALL_CAPS is the natural
    // spelling there, so no `non_camel_case_types`), and a const cannot be
    // constructed or named by a caller looking for a type. The check is the
    // compiler's: duplicate names are an error in one module, whatever the
    // visibility, and visibility cannot widen it -- two modules never share a
    // name space.
    // The table's entry in its ns: one const per namespace, holding the compiled plan. Its
    // presence is the compile-time half of "one ns is one table" — a second declaration in
    // the same module reuses the name and the compiler refuses it. The name says what the
    // item is, not what breaks when it collides; the refusal is the compiler's to word.
    let ns_entry = if schema.shared_ns_in_tests {
        quote! {}
    } else {
        let entry = quote::format_ident!("__OKM_NS_{}_ENTRY", ns);
        quote! {
            #[allow(dead_code)]
            static #entry: ::std::sync::OnceLock<::okm_core::model::table_plan::TablePlan> =
                ::std::sync::OnceLock::new();
        }
    };
    // #[ok_partition(N)] → PARTITION_ID: Option<u8>. None = no partition
    // segment in the key (default). Some(N) prepends a 2-byte ESCAPE
    // segment `[0xFF][N]` before the ns header — 0xFF is a reserved escape
    // byte that legal ns headers (big-endian u16, first byte constrained
    // by the ns vocabulary to 0x00-0xFE) never start with, so partitioned
    // and unpartitioned keys are structurally disjoint with zero numbering
    // discipline. Bare `#[ok_partition]` (no argument) is rejected — an id
    // is required to avoid the "Some(0) = no segment" ambiguity.
    let part_const = match schema.partition {
        Some(id) => {
            // `Some(0)` was refused by `parse_schema_with_key`, so this is a
            // real partition id.
            let lit = proc_macro2::Literal::u8_unsuffixed(id);
            let id_lit = proc_macro2::Literal::u8_unsuffixed(id);
            quote! {
                const PARTITION_ID: Option<u8> = Some(#lit);
                const PARTITION_PREFIX: &'static [u8] = &[0xFFu8, #id_lit];
            }
        }
        None => quote! {
            const PARTITION_ID: Option<u8> = None;
            const PARTITION_PREFIX: &'static [u8] = &[];
        },
    };
    let ver_lit = proc_macro2::Literal::u8_unsuffixed(schema.layout_version);
    let row_desc = field_desc_entries(schema);
    let row_defaults = defaults_entries(schema);
    // FIELD_CONTRACTS: Vector fields with #[ok_len(N)] — the dynamic
    // reader enforces the same count check the Rust decoder inlines.
    let contracts: Vec<(String, proc_macro2::Literal)> = schema
        .fields
        .iter()
        .filter_map(|f| {
            f.ok_len.map(|n| {
                (
                    f.ident.to_string(),
                    proc_macro2::Literal::usize_unsuffixed(n),
                )
            })
        })
        .collect();
    let contracts_const = {
        let names = contracts.iter().map(|(n, _)| n);
        let lens = contracts.iter().map(|(_, l)| l);
        quote! {
            const FIELD_CONTRACTS: &'static [(&'static str, usize)] = &[ #((#names, #lens)),* ];
        }
    };
    let encode_body = emit_payload_encode(schema);
    let decode_body = emit_payload_decode(schema);
    // Hot width as a numeric literal — widths are fixed `quote!{ N }`
    // tokens, so parsing the token text is exact for every supported kind.
    let hot_widths: Vec<_> = schema
        .fields
        .iter()
        .filter(|f| f.hot)
        .map(|f| &f.width)
        .collect();
    let hot_width_lit = quote! { 0usize #( + (#hot_widths))* };
    let named_walk = emit_named_walk(schema);
    let index_structs = emit_index_structs(schema)?;
    let lead_structs = emit_lead_structs(schema)?;
    let index_entries = emit_index_entries(schema)?;
    let (agg_impls, agg_hook) = emit_reduces(schema)?;
    let (sub_statics, sub_hook) = emit_subscribe(schema)?;
    // ---- document <-> map bridge (ADR-0012): per-field lift into
    // Variant and back. The derive owns the concrete Rust types, so
    // each arm emits the exact cast. `from_map` has ONE defaulting rule and it
    // is about ABSENCE: a name the map does not carry takes `#[ok_default]` /
    // `Default` (the append-only evolution rule, same as the payload decoder).
    // A name the map DOES carry with the wrong kind — or a value that cannot be
    // represented in the declared field — is refused by name
    // (`okm_core::error::Error::kind_mismatch` / `bad_value`, returned from
    // `try_from_map`): defaulting or truncating it would write a value the
    // caller never asked for.
    // `String`/`Bytes` clone; fixed `[u8; N]` converts.
    let mut to_map_arms = quote! {};
    // ADR-0032: (field, id-width type) for every `Vocab<N>` field, in
    // declaration order. The index into this list IS that field's vocabulary
    // counter, and every generated arm below uses it the same way.
    let mut vocab_fields: Vec<(syn::Ident, syn::Type)> = Vec::new();
    let mut from_map_arms = quote! {};
    // Ref fields: (ident, D type tokens, K type tokens) — feeds the
    // deref/write/release hooks.
    let mut embed_fields: Vec<(syn::Ident, syn::Type, syn::Type, bool)> = Vec::new(); // (ident, D, K, is_list)
    for f in &schema.fields {
        let id = &f.ident;
        let name = id.to_string();
        let dflt = &f.default_expr;
        let ty_str = &f.ty_str;
        let t: syn::Type = syn::parse_str(ty_str).map_err(|e| {
            syn::Error::new_spanned(id, format!("bridge: bad type `{}`: {e}", ty_str))
        })?;
        // Signed integers lift as Int (two's complement preserved) so a signed field
        // round-trips through the map view; the typed path stays the exact one.
        let is_signed = ty_str.starts_with('i');
        let is_bool = ty_str == "bool";
        let is_string = ty_str.starts_with("String");
        let is_bytes = ty_str.starts_with("Bytes");
        // Secret (ADR-0069) travels as the same `Variant::Bytes` — the map bridge
        // is a dynamic view, and the dynamic layer has no secret kind (a dynamic
        // reader could not keep the guard rails anyway: it has no type).
        let is_secret = ty_str == "Secret";
        let is_fixedbytes = ty_str.starts_with("[u8;");
        let is_uuid = ty_str.starts_with("Uuid4") || ty_str.starts_with("Uuid7");
        let is_f64 = ty_str.starts_with("Quant<") || ty_str.starts_with("Quant <");
        let is_varint = ty_str.starts_with("VarInt<") || ty_str.starts_with("VarInt <");
        let is_offset = ty_str.starts_with("Offset");
        let is_embed = ty_str.starts_with("Ref<")
            || ty_str.starts_with("Ref <")
            || ty_str.starts_with("Refs<");
        // Ref<D, K>: extract the K type for key encode/decode.
        let embed_default = if ty_str.starts_with("Ref<") || ty_str.starts_with("Ref <") {
            let k_ty_str = ty_str
                .trim_start_matches("Ref <")
                .trim_start_matches("Ref<")
                .trim_end_matches('>')
                .rsplit_once(',')
                .map(|(_, k)| k.trim().to_string())
                .ok_or_else(|| syn::Error::new_spanned(id, "ref: <D, K>"))?;
            let k_ty: syn::Type = syn::parse_str(&k_ty_str).map_err(|e| {
                syn::Error::new_spanned(id, format!("bridge: bad Ref key type `{k_ty_str}`: {e}"))
            })?;
            quote! { ::okm_core::Ref { key: <#k_ty as ::core::default::Default>::default(), value: None } }
        } else if ty_str.starts_with("Refs<") {
            quote! { ::okm_core::Refs { keys: ::std::vec::Vec::new(), values: ::std::vec::Vec::new() } }
        } else {
            quote! {}
        };
        if is_embed {
            let d_k = ty_str
                .trim_start_matches("Ref <")
                .trim_start_matches("Ref<")
                .trim_start_matches("List <")
                .trim_start_matches("Refs<")
                .trim_end_matches('>')
                .to_string();
            let (d_str, k_str) = d_k
                .rsplit_once(',')
                .map(|(d, k)| (d.trim().to_string(), k.trim().to_string()))
                .ok_or_else(|| syn::Error::new_spanned(id, "ref: <D, K>"))?;
            let d_ty: syn::Type = syn::parse_str(&d_str).map_err(|e| {
                syn::Error::new_spanned(id, format!("bridge: bad Ref doc type `{d_str}`: {e}"))
            })?;
            let k_ty: syn::Type = syn::parse_str(&k_str).map_err(|e| {
                syn::Error::new_spanned(id, format!("bridge: bad Ref key type `{k_str}`: {e}"))
            })?;
            embed_fields.push((id.clone(), d_ty, k_ty, ty_str.starts_with("Refs")));
        }
        let embed_k: Option<syn::Type> = if is_embed {
            let generics = ty_str
                .trim_start_matches("Ref <")
                .trim_start_matches("Ref<")
                .trim_end_matches('>')
                .to_string();
            generics
                .rsplit_once(',')
                .map(|(_, k)| k.trim().to_string())
                .and_then(|k| syn::parse_str(&k).ok())
        } else {
            None
        };
        if is_signed {
            // Signed integers lift as Int (two's complement preserved).
            to_map_arms.extend(quote! {
                out.insert(#name.to_string(), ::okm_core::okm_value::Variant::I64(self.#id as i64));
            });
            from_map_arms.extend(quote! {
                #id: match map.get(#name) {
                    Some(::okm_core::okm_value::Variant::I64(v)) => {
                        <#t as ::core::convert::TryFrom<i64>>::try_from(*v).map_err(|_| {
                            ::okm_core::error::Error::bad_value(#name, stringify!(#t), *v)
                        })?
                    }
                    None => #dflt,
                    Some(__okm_got) => {
                        return ::core::result::Result::Err(::okm_core::error::Error::kind_mismatch(#name, "Int", __okm_got))
                    }
                },
            });
        } else if is_bool {
            to_map_arms.extend(quote! {
                out.insert(#name.to_string(), ::okm_core::okm_value::Variant::Bool(self.#id));
            });
            from_map_arms.extend(quote! {
                #id: match map.get(#name) {
                    Some(::okm_core::okm_value::Variant::Bool(v)) => *v,
                    None => #dflt,
                    Some(__okm_got) => {
                        return ::core::result::Result::Err(::okm_core::error::Error::kind_mismatch(#name, "Bool", __okm_got))
                    }
                },
            });
        } else if is_string {
            to_map_arms.extend(quote! {
                out.insert(#name.to_string(), ::okm_core::okm_value::Variant::Str(self.#id.clone()));
            });
            from_map_arms.extend(quote! {
                #id: match map.get(#name) {
                    Some(::okm_core::okm_value::Variant::Str(v)) => v.clone(),
                    None => #dflt,
                    Some(__okm_got) => {
                        return ::core::result::Result::Err(::okm_core::error::Error::kind_mismatch(#name, "Str", __okm_got))
                    }
                },
            });
        } else if is_bytes || is_secret {
            let built = if is_secret {
                quote! { ::okm_core::Secret(v.clone()) }
            } else {
                quote! { ::okm_core::Bytes(v.clone()) }
            };
            to_map_arms.extend(quote! {
                out.insert(#name.to_string(), ::okm_core::okm_value::Variant::Bytes(self.#id.0.clone()));
            });
            from_map_arms.extend(quote! {
                #id: match map.get(#name) {
                    Some(::okm_core::okm_value::Variant::Bytes(v)) => #built,
                    None => #dflt,
                    Some(__okm_got) => {
                        return ::core::result::Result::Err(::okm_core::error::Error::kind_mismatch(#name, "Bytes", __okm_got))
                    }
                },
            });
        } else if is_fixedbytes {
            to_map_arms.extend(quote! {
                out.insert(#name.to_string(), ::okm_core::okm_value::Variant::Bytes(self.#id.to_vec()));
            });
            from_map_arms.extend(quote! {
                #id: match map.get(#name) {
                    Some(::okm_core::okm_value::Variant::Bytes(v)) => {
                        let __okm_len = v.len();
                        match <#t as ::core::convert::TryFrom<::std::vec::Vec<u8>>>::try_from(v.clone()) {
                            Ok(__okm_bytes) => __okm_bytes,
                            Err(_) => {
                                return ::core::result::Result::Err(
                                    ::okm_core::error::Error::bad_value(
                                        #name,
                                        stringify!(#t),
                                        ::std::format_args!("{} bytes", __okm_len),
                                    ),
                                )
                            }
                        }
                    }
                    None => #dflt,
                    Some(__okm_got) => {
                        return ::core::result::Result::Err(::okm_core::error::Error::kind_mismatch(#name, "Bytes", __okm_got))
                    }
                },
            });
        } else if is_uuid {
            // The map view (and therefore an index over this field) sees the 16 raw bytes; the
            // text form belongs to the edge, not to the store.
            to_map_arms.extend(quote! {
                out.insert(#name.to_string(), ::okm_core::okm_value::Variant::Bytes(self.#id.as_bytes().to_vec()));
            });
            from_map_arms.extend(quote! {
                #id: match map.get(#name) {
                    Some(::okm_core::okm_value::Variant::Bytes(v)) => match <[u8; 16]>::try_from(v.as_slice()) {
                        Ok(__okm_raw) => <#t as ::core::convert::From<[u8; 16]>>::from(__okm_raw),
                        Err(_) => {
                            return ::core::result::Result::Err(::okm_core::error::Error::bad_value(
                                #name,
                                stringify!(#t),
                                ::std::format_args!("{} bytes, a uuid is 16", v.len()),
                            ))
                        }
                    },
                    None => #dflt,
                    Some(__okm_got) => {
                        return ::core::result::Result::Err(::okm_core::error::Error::kind_mismatch(#name, "Bytes", __okm_got))
                    }
                },
            });
        } else if is_varint {
            // VarInt<T>(pub T): lift the inner integer.
            to_map_arms.extend(quote! {
                out.insert(#name.to_string(), ::okm_core::okm_value::Variant::U64(self.#id.0 as u64));
            });
            from_map_arms.extend(quote! {
                #id: match map.get(#name) {
                    Some(::okm_core::okm_value::Variant::U64(v)) => {
                        ::okm_core::VarInt::from_dyn(*v)
                    }
                    None => #dflt,
                    Some(__okm_got) => {
                        return ::core::result::Result::Err(::okm_core::error::Error::kind_mismatch(#name, "UInt", __okm_got))
                    }
                },
            });
        } else if ty_str.starts_with("Vocab<") || ty_str == "Vocab" {
            // Vocab<N> (ADR-0032): the map carries the LABEL — the semantic
            // value. An unresolved value (decoded, not yet deref'd) carries its
            // id as a number: nothing is invented.
            let id_ty_str = if ty_str == "Vocab" {
                "u8".to_string()
            } else {
                ty_str
                    .trim_start_matches("Vocab<")
                    .trim_end_matches('>')
                    .to_string()
            };
            let id_ty: syn::Type = syn::parse_str(&id_ty_str).map_err(|e| {
                syn::Error::new_spanned(
                    id,
                    format!("bridge: bad Vocab id width `{id_ty_str}`: {e}"),
                )
            })?;
            vocab_fields.push((id.clone(), id_ty.clone()));
            to_map_arms.extend(quote! {
                out.insert(#name.to_string(), match self.#id.as_str() {
                    Some(s) => ::okm_core::okm_value::Variant::Str(s.to_string()),
                    None => ::okm_core::okm_value::Variant::U64(
                        self.#id.id()
                            .map(|i| u64::try_from(::okm_core::Id::as_u128(i)).unwrap_or(0))
                            .unwrap_or(0)
                    ),
                });
            });
            from_map_arms.extend(quote! {
                #id: match map.get(#name) {
                    Some(::okm_core::okm_value::Variant::Str(v)) => {
                        ::okm_core::Vocab::<#id_ty>::of(v.clone())
                    }
                    Some(::okm_core::okm_value::Variant::U64(v)) => {
                        // The unresolved form `to_map` emits (an id without its
                        // label): narrowing checks the width, because a wrapped
                        // id would name another label.
                        ::okm_core::Vocab::<#id_ty>::from_id(
                            ::okm_core::okm_value::vocab_id_from_u64::<#id_ty>(*v)
                                .ok_or_else(|| ::okm_core::error::Error::bad_value(
                                    #name,
                                    stringify!(#id_ty),
                                    *v,
                                ))?,
                        )
                    }
                    None => #dflt,
                    Some(__okm_got) => {
                        return ::core::result::Result::Err(::okm_core::error::Error::kind_mismatch(
                            #name,
                            "Str (a label) or UInt (an unresolved id)",
                            __okm_got,
                        ))
                    }
                },
            });
        } else if ty_str.starts_with("Vector<") || ty_str.starts_with("Vector <") {
            // Vector<T, N>: map view = the frame payload (Bytes). Fixed-width
            // elements ride the VectorElem codec; String elements have no
            // VectorElem impl (one codec per shape, the derive is the only
            // writer), so the bridge emits the same inline varint-LV codec
            // the payload path does — not a method that does not exist.
            let inner = ty_str
                .trim_start_matches("Vector<")
                .trim_start_matches("Vector <")
                .trim_end_matches('>');
            let elem = inner.split(',').next().unwrap_or("").trim();
            if elem == "String" {
                to_map_arms.extend(quote! {
                    out.insert(#name.to_string(), ::okm_core::okm_value::Variant::Bytes({
                        let mut buf = ::std::vec::Vec::new();
                        buf.extend_from_slice(&(self.#id.elems.len() as u32).to_be_bytes());
                        for e in &self.#id.elems {
                            let eb = e.as_bytes();
                            ::okm_core::put_len(&mut buf, eb.len());
                            buf.extend_from_slice(eb);
                        }
                        buf
                    }));
                });
                from_map_arms.extend(quote! {
                    #id: match map.get(#name) {
                        Some(::okm_core::okm_value::Variant::Bytes(b)) => {
                            if b.len() < 4 {
                                return ::core::result::Result::Err(::okm_core::error::Error::bad_value(
                                    #name, "Vector<String> frame (count prefix)", b.len(),
                                ));
                            }
                            let count = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize;
                            let mut elems = ::std::vec::Vec::with_capacity(count);
                            let mut p = 4usize;
                            for _ in 0..count {
                                let (l, ln) = ::okm_core::take_len(&b[p..]).ok_or_else(|| {
                                    ::okm_core::error::Error::bad_value(
                                        #name, "Vector<String> element length", p,
                                    )
                                })?;
                                p += ln;
                                let end = p + l;
                                if end > b.len() {
                                    return ::core::result::Result::Err(::okm_core::error::Error::bad_value(
                                        #name, "Vector<String> element body", end,
                                    ));
                                }
                                elems.push(::std::string::String::from_utf8(b[p..end].to_vec()).map_err(|_| {
                                    ::okm_core::error::Error::bad_value(#name, "Vector<String> UTF-8", p)
                                })?);
                                p = end;
                            }
                            ::okm_core::Vector { elems }
                        }
                        None => #dflt,
                        Some(__okm_got) => {
                            return ::core::result::Result::Err(::okm_core::error::Error::kind_mismatch(#name, "Bytes", __okm_got))
                        }
                    },
                });
            } else {
                to_map_arms.extend(quote! {
                    out.insert(#name.to_string(), ::okm_core::okm_value::Variant::Bytes(self.#id.encode_payload()));
                });
                from_map_arms.extend(quote! {
                    #id: match map.get(#name) {
                        Some(::okm_core::okm_value::Variant::Bytes(b)) => {
                            ::okm_core::Vector::decode_payload(b)
                        }
                        None => #dflt,
                        Some(__okm_got) => {
                            return ::core::result::Result::Err(::okm_core::error::Error::kind_mismatch(#name, "Bytes", __okm_got))
                        }
                    },
                });
            }
        } else if is_offset {
            // Offset(pub i64): the absolute value IS the semantics.
            to_map_arms.extend(quote! {
                out.insert(#name.to_string(), ::okm_core::okm_value::Variant::I64(self.#id.0));
            });
            from_map_arms.extend(quote! {
                #id: match map.get(#name) {
                    Some(::okm_core::okm_value::Variant::I64(v)) => #t(*v),
                    None => #dflt,
                    Some(__okm_got) => {
                        return ::core::result::Result::Err(::okm_core::error::Error::kind_mismatch(#name, "Int", __okm_got))
                    }
                },
            });
        } else if is_f64 || ty_str.starts_with("Quant <") {
            // Quant<f64, P> stores an i64 wire but the Rust field is f64.
            to_map_arms.extend(quote! {
                out.insert(#name.to_string(), ::okm_core::okm_value::Variant::F64(self.#id.0));
            });
            from_map_arms.extend(quote! {
                #id: match map.get(#name) {
                    Some(::okm_core::okm_value::Variant::F64(v)) => ::okm_core::Quant::from_dyn(*v),
                    None => #dflt,
                    Some(__okm_got) => {
                        return ::core::result::Result::Err(::okm_core::error::Error::kind_mismatch(#name, "F64", __okm_got))
                    }
                },
            });
        } else if ty_str.starts_with("Reverse<") || ty_str.starts_with("Reverse <") {
            // Reverse<T>(pub T): the WIRE flips bits so the bytes sort descending; the
            // document map carries the LOGICAL value, which is also what
            // `Reverse::from_dyn` and the dynamic codec read. Emitting the flipped form
            // here made the map disagree with both (and broke every signed inner, whose
            // wire transform is bias-then-flip, not a bare NOT).
            let inner = ty_str
                .trim_start_matches("Reverse <")
                .trim_start_matches("Reverse<")
                .trim_end_matches('>')
                .trim()
                .to_string();
            let inner_ty: syn::Type = syn::parse_str(&inner).map_err(|e| {
                syn::Error::new_spanned(
                    id,
                    format!("bridge: bad Reverse inner type `{inner}`: {e}"),
                )
            })?;
            let signed = inner.starts_with('i');
            if signed {
                to_map_arms.extend(quote! {
                    out.insert(#name.to_string(), ::okm_core::okm_value::Variant::I64(
                        self.#id.0 as i64
                    ));
                });
                from_map_arms.extend(quote! {
                    #id: match map.get(#name) {
                        Some(::okm_core::okm_value::Variant::I64(v)) => {
                            let logical = <#inner_ty as ::core::convert::TryFrom<i64>>::try_from(*v)
                                .map_err(|_| ::okm_core::error::Error::bad_value(
                                    #name,
                                    stringify!(#inner_ty),
                                    *v,
                                ))?;
                            ::okm_core::Reverse(logical)
                        }
                        None => #dflt,
                        Some(__okm_got) => {
                            return ::core::result::Result::Err(::okm_core::error::Error::kind_mismatch(#name, "Int", __okm_got))
                        }
                    },
                });
            } else {
                to_map_arms.extend(quote! {
                    out.insert(#name.to_string(), ::okm_core::okm_value::Variant::U64(
                        self.#id.0 as u64
                    ));
                });
                from_map_arms.extend(quote! {
                    #id: match map.get(#name) {
                        Some(::okm_core::okm_value::Variant::U64(v)) => {
                            let logical = <#inner_ty as ::core::convert::TryFrom<u64>>::try_from(*v)
                                .map_err(|_| ::okm_core::error::Error::bad_value(
                                    #name,
                                    stringify!(#inner_ty),
                                    *v,
                                ))?;
                            ::okm_core::Reverse(logical)
                        }
                        None => #dflt,
                        Some(__okm_got) => {
                            return ::core::result::Result::Err(::okm_core::error::Error::kind_mismatch(#name, "UInt", __okm_got))
                        }
                    },
                });
            }
        } else if is_embed && (ty_str.starts_with("Ref<") || ty_str.starts_with("Ref <")) {
            // Ref field: map view = the child key bytes (the wire
            // truth). The child VALUE is a document relation, not data in
            // this map — readers who want it call the child collection.
            let kt = embed_k.clone().expect("ref: key type");
            to_map_arms.extend(quote! {
                out.insert(#name.to_string(), ::okm_core::okm_value::Variant::Bytes(self.#id.key.encode()));
            });
            from_map_arms.extend(quote! {
                #id: match map.get(#name) {
                    Some(::okm_core::okm_value::Variant::Bytes(b)) => {
                        ::okm_core::Ref {
                            key: <#kt as ::okm_core::KeyEncode>::decode(b),
                            value: None,
                        }
                    }
                    None => {
                                #embed_default
                    }
                    Some(__okm_got) => {
                        return ::core::result::Result::Err(::okm_core::error::Error::kind_mismatch(
                            #name,
                            "Bytes (the child key encoding)",
                            __okm_got,
                        ))
                    }
                },
            });
        } else if is_embed {
            // Refs field: map view = Array of child key bytes.
            let kt = embed_k.clone().expect("list: key type");
            to_map_arms.extend(quote! {
                out.insert(#name.to_string(), ::okm_core::okm_value::Variant::Array(
                    self.#id.keys.iter().map(|k| ::okm_core::okm_value::Variant::Bytes(k.encode())).collect()
                ));
            });
            from_map_arms.extend(quote! {
                #id: match map.get(#name) {
                    Some(::okm_core::okm_value::Variant::Array(items)) => {
                        ::okm_core::Refs {
                            keys: {
                                let mut __okm_keys = ::std::vec::Vec::with_capacity(items.len());
                                for __okm_item in items.iter() {
                                    match __okm_item {
                                        ::okm_core::okm_value::Variant::Bytes(b) =>
                                            __okm_keys.push(
                                                <#kt as ::okm_core::KeyEncode>::decode(b)
                                            ),
                                        __okm_got => {
                                            return ::core::result::Result::Err(
                                                ::okm_core::error::Error::kind_mismatch(
                                                    #name,
                                                    "an Array of Bytes (child key encodings)",
                                                    __okm_got,
                                                ),
                                            )
                                        }
                                    }
                                }
                                __okm_keys
                            },
                            values: (0..items.len()).map(|_| ::core::option::Option::None).collect(),
                        }
                    }
                    None => #embed_default,
                    Some(__okm_got) => {
                        return ::core::result::Result::Err(::okm_core::error::Error::kind_mismatch(#name, "Array", __okm_got))
                    }
                },
            });
        } else {
            // Unsigned integers (u8/u16/u32/u64): the common hot path.
            to_map_arms.extend(quote! {
                out.insert(#name.to_string(), ::okm_core::okm_value::Variant::U64(self.#id as u64));
            });
            from_map_arms.extend(quote! {
                #id: match map.get(#name) {
                    Some(::okm_core::okm_value::Variant::U64(v)) => {
                        <#t as ::core::convert::TryFrom<u64>>::try_from(*v).map_err(|_| {
                            ::okm_core::error::Error::bad_value(#name, stringify!(#t), *v)
                        })?
                    }
                    None => #dflt,
                    Some(__okm_got) => {
                        return ::core::result::Result::Err(::okm_core::error::Error::kind_mismatch(#name, "UInt", __okm_got))
                    }
                },
            });
        }
    }

    let names: Vec<_> = schema.fields.iter().map(|f| &f.ident).collect();
    let name_strs: Vec<_> = schema.fields.iter().map(|f| f.ident.to_string()).collect();
    let widths: Vec<_> = schema.fields.iter().map(|f| &f.width).collect();

    // ---- ref hooks (no-ops when the document has no embedded fields) ----
    let embed_hooks = if embed_fields.is_empty() {
        quote! {}
    } else {
        // ---- deref arms (Ref: single; List: per key) ----
        let deref_arms = embed_fields.iter().map(|(fid, d_ty, _k_ty, is_list)| {
            if *is_list {
                quote! {
                    for i in 0..self.#fid.keys.len() {
                        if self.#fid.values.get(i).map_or(true, |v| v.is_none()) {
                            let mut pkey = <#d_ty as ::okm_core::Document>::NS_PREFIX.to_vec();
                            ::okm_core::write_slot(&mut pkey, ::okm_core::PRIMARY_SLOT);
                            pkey.extend_from_slice(&self.#fid.keys[i].encode());
                            if let Some(payload) = store.get(&pkey)? {
                                let mut child = <#d_ty as ::okm_core::Document>::decode_payload(&payload);
                                <#d_ty as ::okm_core::Document>::__okm_embed_deref(&mut child, store)?;
                                self.#fid.values[i] = Some(child);
                            }
                        }
                    }
                }
            } else {
                quote! {
                    if self.#fid.value.is_none() {
                        let mut pkey = <#d_ty as ::okm_core::Document>::NS_PREFIX.to_vec();
                        ::okm_core::write_slot(&mut pkey, ::okm_core::PRIMARY_SLOT);
                        pkey.extend_from_slice(&self.#fid.key.encode());
                        if let Some(payload) = store.get(&pkey)? {
                            let mut child = <#d_ty as ::okm_core::Document>::decode_payload(&payload);
                            <#d_ty as ::okm_core::Document>::__okm_embed_deref(&mut child, store)?;
                            self.#fid.value = Some(child);
                        }
                    }
                }
            }
        });
        // ---- entry arms (Ref: single child; List: per Some value) ----
        let entry_arms = embed_fields.iter().map(|(fid, d_ty, k_ty, is_list)| {
            if *is_list {
                quote! {
                    for (k, child) in self.#fid.keys.iter().zip(self.#fid.values.iter()) {
                        if let Some(child) = child {
                            let raw = k.encode();
                            let mut pkey = <#d_ty as ::okm_core::Document>::NS_PREFIX.to_vec();
                            ::okm_core::write_slot(&mut pkey, ::okm_core::PRIMARY_SLOT);
                            pkey.extend_from_slice(&raw);
                            entries.push((pkey, child.encode_payload()));
                            let child_key = <#k_ty as ::okm_core::KeyEncode>::decode(&raw);
                            for (ek, ev) in <#d_ty as ::okm_core::Document>::index_entries(&child_key, child, <#d_ty as ::okm_core::Document>::NS_PREFIX) {
                                entries.push((ek, ev));
                            }
                        }
                    }
                }
            } else {
                quote! {
                    if let Some(child) = &self.#fid.value {
                        let raw = self.#fid.key.encode();
                        let mut pkey = <#d_ty as ::okm_core::Document>::NS_PREFIX.to_vec();
                        ::okm_core::write_slot(&mut pkey, ::okm_core::PRIMARY_SLOT);
                        pkey.extend_from_slice(&raw);
                        entries.push((pkey, child.encode_payload()));
                        let child_key = <#k_ty as ::okm_core::KeyEncode>::decode(&raw);
                        for (ek, ev) in <#d_ty as ::okm_core::Document>::index_entries(&child_key, child, <#d_ty as ::okm_core::Document>::NS_PREFIX) {
                            entries.push((ek, ev));
                        }
                    }
                }
            }
        });
        // ---- key arms (for stale-release) ----
        let key_arms = embed_fields.iter().map(|(fid, d_ty, _k_ty, is_list)| {
            if *is_list {
                quote! {
                    for k in &self.#fid.keys {
                        let mut pkey = <#d_ty as ::okm_core::Document>::NS_PREFIX.to_vec();
                        ::okm_core::write_slot(&mut pkey, ::okm_core::PRIMARY_SLOT);
                        pkey.extend_from_slice(&k.encode());
                        keys.push(pkey);
                    }
                }
            } else {
                quote! {
                    {
                        let mut pkey = <#d_ty as ::okm_core::Document>::NS_PREFIX.to_vec();
                        ::okm_core::write_slot(&mut pkey, ::okm_core::PRIMARY_SLOT);
                        pkey.extend_from_slice(&self.#fid.key.encode());
                        keys.push(pkey);
                    }
                }
            }
        });
        quote! {
            fn __okm_embed_deref(
                &mut self,
                store: &dyn ::okm_core::VirtualStorage,
            ) -> ::okm_core::error::Result<()> {
                #(#deref_arms)*
                ::core::result::Result::Ok(())
            }
            fn __okm_embed_entries(&self) -> ::std::vec::Vec<(::std::vec::Vec<u8>, ::std::vec::Vec<u8>)> {
                let mut entries = ::std::vec::Vec::new();
                #(#entry_arms)*
                entries
            }
            fn __okm_embed_keys(&self) -> ::std::vec::Vec<::std::vec::Vec<u8>> {
                let mut keys = ::std::vec::Vec::new();
                #(#key_arms)*
                keys
            }
        }
    };

    // ---- Vocab hooks (ADR-0032): emitted only when a Vocab field exists ----
    // ---- the handle-side vocabulary set (ADR-0032) -------------------------
    // One `Vocabulary<N>` per declared `Vocab<N>` field, in declaration order,
    // grouped into a type the collection holds. `pub` because a public trait
    // cannot name a private associated type (E0446); `#[doc(hidden)]` because it
    // is not part of the surface a caller writes against — no verb hands it out.
    let vocabs_name = quote::format_ident!("__OkmVocabs_{}", schema.row_name);
    let vocabs_decl = if vocab_fields.is_empty() {
        quote! {}
    } else {
        let names: Vec<_> = vocab_fields.iter().map(|(fid, _)| fid).collect();
        let field_names = names.iter();
        let those = names.iter();
        let types = vocab_fields.iter().map(|(_, d)| {
            quote! { ::okm_core::obj_vocab::Vocabulary<#d> }
        });
        quote! {
            #[doc(hidden)]
            // The name is `__OkmVocabs_<Row>` on purpose (the `__Okm` prefix says
            // "generated, not yours"), so the lint that wants CamelCase is wrong here.
            #[allow(non_camel_case_types)]
            #[derive(::core::default::Default)]
            pub struct #vocabs_name {
                #(pub #field_names: #types,)*
            }
            impl ::okm_core::obj_vocab::VocabSet for #vocabs_name {
                fn landed_all(&mut self) {
                    #(self.#those.landed_all();)*
                }
            }
        }
    };
    let vocabs_assoc = if vocab_fields.is_empty() {
        quote! { type Vocabs = (); }
    } else {
        quote! { type Vocabs = #vocabs_name; }
    };

    let vocab_hooks = if vocab_fields.is_empty() {
        quote! {}
    } else {
        let intern_arms = vocab_fields.iter().enumerate().map(|(vi, (fid, d))| {
            let vi_lit = proc_macro2::Literal::u16_suffixed(vi as u16);
            quote! {
                if let Some(label) = self.#fid.as_str().map(|s| s.to_owned()) {
                    let mut door = ::okm_core::obj_vocab::Faces::<_, #d>::new(
                        &*store,
                        header,
                        ::okm_core::obj_vocab::data_vocab(#vi_lit),
                    );
                    // A full width (or a refused commit) comes back as an
                    // error, never a wrapped id. The cache is the handle's, so a
                    // label is probed once per collection rather than once per
                    // document.
                    self.#fid
                        .set_id(vocabs.#fid.ensure(&mut door, &label)?);
                }
            }
        });
        let deref_arms = vocab_fields.iter().enumerate().map(|(vi, (fid, d))| {
            let vi_lit = proc_macro2::Literal::u16_suffixed(vi as u16);
            quote! {
                if self.#fid.as_str().is_none() {
                    if let Some(id) = self.#fid.id() {
                        let mut door = ::okm_core::obj_vocab::Faces::<_, #d>::new(
                            store,
                            &header,
                            ::okm_core::obj_vocab::data_vocab(#vi_lit),
                        );
                        if let Some(name) = vocabs.#fid.name_of(&mut door, id)? {
                            self.#fid.set_name(name);
                        }
                    }
                }
            }
        });
        quote! {
            const HAS_VOCAB: bool = true;
            fn __okm_intern(
                &mut self,
                vocabs: &mut Self::Vocabs,
                store: &mut dyn ::okm_core::VirtualStorage,
                header: &[u8],
            ) -> ::okm_core::error::Result<()> {
                #(#intern_arms)*
                ::core::result::Result::Ok(())
            }
            fn __okm_deref_vocab(
                &mut self,
                vocabs: &mut Self::Vocabs,
                store: &dyn ::okm_core::VirtualStorage,
            ) -> ::okm_core::error::Result<()> {
                let mut header = <Self as ::okm_core::Document>::PARTITION_PREFIX.to_vec();
                header.extend_from_slice(<Self as ::okm_core::Document>::NS_PREFIX);
                #(#deref_arms)*
                ::core::result::Result::Ok(())
            }
        }
    };

    Ok(quote! {
        #ns_entry
        #vocabs_decl
        #index_structs
        #lead_structs
        #agg_impls
        #sub_statics
        impl #row_name {
            #named_walk
        }
        impl ::okm_core::Document for #row_name {
            #embed_hooks
            #vocab_hooks
            #vocabs_assoc
            type Key = #key_ty;
            #part_const
            #ns_const
            #plan_const
            #name_const
            #captured_const
            #redacted_const
            const LAYOUT_VERSION: u8 = #ver_lit;
            const PAYLOAD_FIELDS: &'static [(&'static str, usize)] = &[ #((#name_strs, #widths)),* ];
            const FIELDS: &'static [::okm_core::FieldDesc] = #row_desc;
            const DEFAULTS: &'static [(&'static str, ::okm_core::field::DefaultValueConst)] = #row_defaults;
            #contracts_const
            const HOT_WIDTH: usize = #hot_width_lit;
            fn encode_payload(&self) -> Vec<u8> {
                let mut buf = Vec::new();
                #encode_body
                buf
            }
            // Decode is allowed to abort (ADR-0040): a payload this SDK cannot
            // read was not written by this SDK, and a half-decoded document would
            // corrupt the derived state written back from it.
            #[allow(clippy::expect_used, clippy::unwrap_used)]
            fn decode_payload(#decode_b: &[u8]) -> Self {
                #decode_body
                Self { #(#names),* }
            }
            /// document -> map: every declared field lifted into Variant
            /// (ADR-0012 document-map bridge).
            fn to_map(&self) -> ::okm_core::okm_value::Dict {
                let mut out = ::okm_core::okm_value::Dict::new();
                #to_map_arms
                out
            }
            /// map -> document, fallibly: matched fields assigned from
            /// Variant. An ABSENT name takes `#[ok_default]`/Default (the
            /// same evolution rule as the payload decoder); a name that IS
            /// present with the wrong kind — or a value that cannot be
            /// represented — comes back as an `okm_core::Error`.
            fn try_from_map(map: &::okm_core::okm_value::Dict) -> ::okm_core::error::Result<Self> {
                ::core::result::Result::Ok(Self {
                    #from_map_arms
                })
            }
            #index_entries
            #agg_hook
            #sub_hook
        }
    })
}

/// Parse + validate the declaration, then expand it. A malformed declaration
/// comes back as a span-carrying `syn::Error` — the caller turns it into
/// `compile_error!` on the offending token.
pub fn expand(input: DeriveInput) -> syn::Result<TS2> {
    let schema = parse_schema(input)?;
    emit_row_impl(&schema)
}

#[cfg(test)]
// reason: test assertions unwrap the very values under test.
#[allow(clippy::unwrap_used)]
mod tests {
    use super::declared_slot;
    use proc_macro2::Span;

    #[test]
    fn declaration_slots_stay_inside_their_family() {
        // The last legal declaration: counter 0x0FFF is the family's top slot.
        assert_eq!(
            declared_slot(0x4001, 0x0FFE, "index", Span::call_site()).unwrap(),
            0x4FFF
        );
        assert_eq!(
            declared_slot(0x5001, 0x0FFE, "reduce", Span::call_site()).unwrap(),
            0x5FFF
        );
        assert_eq!(
            declared_slot(0x6001, 0x0FFE, "lead", Span::call_site()).unwrap(),
            0x6FFF
        );
    }

    #[test]
    fn one_past_the_last_declaration_is_refused() {
        // Declaration 4096 would carry counter 0x1000 — the NEXT family.
        let err = declared_slot(0x4001, 0x0FFF, "index", Span::call_site()).unwrap_err();
        assert!(
            err.to_string().contains("at most 4095 declarations"),
            "{err}"
        );
    }
}
