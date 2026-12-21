//! Runtime-typed access methods for dynamic tables (schema-declared
//! secondary indexes, mirroring `#[ok_index]`).
//!
//! A declared access method has a slot (1-based, matching the static
//! allocation rule: declaration order), indexed payload/key fields, and an
//! optional includes list. Entries share the byte layout of the derive:
//! `[ns 2B][slot][index fields][key prefix]` → value = includes segment.
//!
//! Capability scope (ADR-0022): subscribe stays excluded; function/partial
//! indexes are binding-implementable — the callable (predicate or derive
//! function) runs in the host language at registration time and returns
//! ENCODED bytes; this module only manages the entry lifecycle.

use crate::model::path::Path;
use crate::schema::CollectionSchema;
use crate::storage::VirtualStorage;
use okm_value::{Dict, Variant as Value};

/// Host-language callables for the semantic access methods (ADR-0022).
/// Every callable receives the decoded document and returns encoded bytes
/// or an error — the dynamic layer never inspects semantics, it only
/// manages entries. Errors are ordinary input (dynamic-side discipline).
pub type CallableResult<T> = Result<T, String>;

/// Partial-index predicate: `false` = this document contributes NO
/// entries. Must be pure (same purity contract as the Rust-side
/// `admits`): an impure predicate makes delete compute a different
/// entry set than put and leaves dangling entries.
pub type Admits = Box<dyn Fn(&Dict) -> CallableResult<bool> + Send + Sync>;

/// Function-index derive: one encoded value per entry (plain func index),
/// or several (multi-entry fan-out, the inverted-index regime). Sort
/// order = the result encodings' order, same as the derive.
pub type FuncDerive = Box<dyn Fn(&Dict) -> CallableResult<Vec<Vec<u8>>> + Send + Sync>;

/// Which entries an access method produces.
pub enum AccessMethodKind {
    /// Plain field index (the shipped shape): `fields` + `includes`.
    Plain,
    /// Partial index: the plain layout, gated by a host predicate.
    Partial(Admits),
    /// Function index: the caller supplies the derive callable; `fields`
    /// is EMPTY (the derive result IS the indexed segment) and `includes`
    /// carries payload as usual.
    Func(FuncDerive),
    /// Path index (ADR-0029): the indexed segment is resolved by walking
    /// `path` over a document, one entry per resolved value (fan-out over
    /// arrays), encoded per the declared `value_ty`.
    ///
    /// Maintained by the DYNAMIC-SEGMENT write path
    /// ([`path_index_entries`]) — the primary document holds
    /// schema-declared fields only, where a path of depth 1 is exactly
    /// what `Plain` already indexes. `fields` stays empty (the path is
    /// the source); the entry key does NOT carry the path — the slot is
    /// the path's identity.
    Path {
        path: Path,
        value_ty: crate::field::FieldType,
    },
}

/// One declared access method over a dynamic table.
pub struct AccessMethod {
    /// Entry header slot (index segment, u16: 0x4001, 0x4002, …; the
    /// primary is 0x0000 — ADR-0016).
    pub slot: u16,
    /// Indexed fields by schema name, in sort order. Fields may live in
    /// the key segment or the hot payload segment (both are fixed-width,
    /// static-placement — everything an entry needs). Empty for `Func`
    /// (the callable's encoded result IS the indexed segment).
    pub fields: Vec<String>,
    /// Payload fields carried in the entry value (raw encodings,
    /// concatenated — the derive's `includes`).
    pub includes: Vec<String>,
    /// Entry production rule (plain / partial / func, ADR-0022).
    pub kind: AccessMethodKind,
    /// The declaration's own version — bump it when what this face produces changes
    /// in a way the structure cannot show.
    ///
    /// The fingerprint covers slot, fields, includes, kind and (for a path) the
    /// components and value type. It CANNOT cover a `Func` / `Partial` callable: a
    /// boxed closure has no hashable identity, so swapping the derive at an
    /// unchanged slot is invisible and the store keeps answering `Match` while its
    /// entries are the old function's. This number is how the caller says "I
    /// changed it": it rides the fingerprint, so a bump turns the table `Stale` and
    /// the rebuild re-derives every entry.
    ///
    /// `0` means "no version claim" and is what every constructor starts at — the
    /// field is opt-in because the alternative is a lock nobody remembers to turn.
    pub version: u32,
}

impl std::fmt::Debug for AccessMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match &self.kind {
            AccessMethodKind::Plain => "plain".to_string(),
            AccessMethodKind::Partial(_) => "partial".to_string(),
            AccessMethodKind::Func(_) => "func".to_string(),
            AccessMethodKind::Path { path, value_ty } => {
                format!("path({:?} -> {value_ty:?})", path.components())
            }
        };
        f.debug_struct("AccessMethod")
            .field("slot", &self.slot)
            .field("fields", &self.fields)
            .field("includes", &self.includes)
            .field("kind", &kind)
            .finish()
    }
}

/// The payload-only rule, one sentence for all four call sites that ask it: the key IS the
/// lookup target, so neither an index segment nor an includes segment may name a key field —
/// and a key/payload name collision never silently resolves to the key side.
fn payload_only(
    schema: &CollectionSchema,
    names: &[String],
    label: &str,
    plural: &str,
) -> Result<(), String> {
    for name in names {
        if schema.key_fields.iter().any(|f| &f.name == name) {
            return Err(format!(
                "{label} field `{name}` is a key field; {plural} take payload fields only"
            ));
        }
    }
    Ok(())
}

impl AccessMethod {
    /// The face's canonical TEXT, for the runtime fingerprint (ADR-0048): a
    /// dynamic declaration has no `#[ok_index(name)]`, so the name is the kind
    /// and the path/func text is what makes two declarations of one slot
    /// distinguishable.
    ///
    /// What it can and cannot see: slot, fields, includes, kind, and — for a path
    /// index — the components and the declared value type. A `Func` / `Partial`
    /// CALLABLE is opaque (a boxed closure), so two different derives at the same
    /// slot produce the same number; declaring one is a compile-time-free act here,
    /// and no fingerprint can hash a function body.
    pub fn face_spec(&self) -> (&'static str, String) {
        let (name, mut text) = self.face_spec_kind();
        if self.version != 0 {
            text.push_str(&format!(" |v{}", self.version));
        }
        (name, text)
    }

    /// The kind half of [`AccessMethod::face_spec`] — the version is appended by the
    /// caller so every kind reports it the same way.
    fn face_spec_kind(&self) -> (&'static str, String) {
        match &self.kind {
            AccessMethodKind::Plain => ("plain", String::new()),
            AccessMethodKind::Partial(_) => ("partial", String::new()),
            AccessMethodKind::Func(_) => ("func", String::new()),
            AccessMethodKind::Path { path, value_ty } => {
                let mut text = String::new();
                for c in path.components() {
                    text.push('/');
                    match c {
                        crate::model::path::Component::Field(n) => {
                            text.push_str("f:");
                            text.push_str(n);
                        }
                        crate::model::path::Component::Index(i) => {
                            text.push_str("i:");
                            text.push_str(&i.to_string());
                        }
                        crate::model::path::Component::Key(b) => {
                            text.push_str("k:");
                            for byte in b {
                                text.push_str(&format!("{byte:02x}"));
                            }
                        }
                    }
                }
                text.push_str(" -> ");
                text.push_str(&format!("{value_ty:?}"));
                ("path", text)
            }
        }
    }

    /// A plain field index.
    pub fn plain(slot: u16, fields: Vec<String>, includes: Vec<String>) -> Self {
        Self {
            slot,
            fields,
            includes,
            kind: AccessMethodKind::Plain,
            version: 0,
        }
    }

    /// A path index over the schema-free zone (ADR-0029): `path` resolves
    /// in the dynamic segment, one entry per resolved value.
    ///
    /// The value type is DECLARED, never inferred: the entry segment is
    /// byte-ordered, so the encoding needs a type at declaration time
    /// (the primary document gets it from `FieldSchema`; a path has no
    /// schema field to consult). Only types the fixed-width/variable-
    /// width encoders cover are accepted — a wrapper-like type
    /// (`VarInt`/`Quant`/`Offset`/`Enum`/`Vector`) is rejected here
    /// rather than failing at every write.
    pub fn path(slot: u16, path: Path, value_ty: crate::field::FieldType) -> Result<Self, String> {
        use crate::field::FieldType as FT;
        if path.is_empty() {
            return Err("path index requires a non-empty path".to_string());
        }
        match value_ty {
            FT::U8 | FT::U16 | FT::U32 | FT::U64 | FT::FixedBytes | FT::Str => {}
            other => {
                return Err(format!(
                    "path index value type {other:?} has no declared encoding; \
                     declare the storage-form type (U8/U16/U32/U64/FixedBytes/Str)"
                ));
            }
        }
        Ok(Self {
            slot,
            fields: Vec::new(),
            includes: Vec::new(),
            kind: AccessMethodKind::Path { path, value_ty },
            version: 0,
        })
    }

    /// Width of the indexed-field segment's FIXED-WIDTH head (schema-
    /// derived). A variable-width field is allowed as the LAST field
    /// (the okm-derive rule, mirrored here): the primary key is cut from
    /// the entry's END (`key_len` fixed bytes), so a trailing variable-
    /// width segment still locates — raw UTF-8, no length prefix
    /// (text-first regime, `IndexFuncResult for String`). A variable-
    /// width field anywhere but last cannot be located (no static width),
    /// and a second one has nothing to cut against — both are declaration
    /// errors, same as the derive.
    pub fn fields_width(&self, schema: &CollectionSchema) -> Result<usize, String> {
        Self::check_field_order(schema, &self.fields)?;
        let mut w = 0;
        for name in &self.fields {
            let f = find_field(schema, name)
                .ok_or_else(|| format!("access method field `{name}` not in schema"))?;
            if f.width == 0 {
                break; // the trailing variable-width tail: raw bytes after this
            }
            w += f.width;
        }
        Ok(w)
    }

    /// The derive's index-segment order rule, shared by fields AND
    /// includes (the value segment cuts the same way): variable-width
    /// fields at most one, last position only.
    fn check_field_order(schema: &CollectionSchema, names: &[String]) -> Result<(), String> {
        let mut variable_positions = Vec::new();
        for (i, name) in names.iter().enumerate() {
            let f = find_field(schema, name)
                .ok_or_else(|| format!("access method field `{name}` not in schema"))?;
            if f.width == 0 {
                variable_positions.push(i);
            }
        }
        if let Some(pos) = variable_positions.first() {
            if *pos != names.len() - 1 {
                return Err(format!(
                    "access method field `{}` is variable-width; it must be the LAST field — fields after it cannot be located (no static width)",
                    names[*pos]
                ));
            }
            if variable_positions.len() > 1 {
                return Err(format!(
                    "at most one variable-width field allowed in an access method (found {})",
                    variable_positions.len()
                ));
            }
        }
        Ok(())
    }

    /// The declaration's own refusals, hoisted out of the per-write producer.
    ///
    /// Every rule here is a fact about the schema and the names the caller gave, not about a
    /// document: the order rule, and the payload-only rule for `fields` and `includes` alike.
    /// The write path re-runs them (it is the last gate before bytes land), but a declaration
    /// can be answered once, where it arrives — and a caller assembling a table by hand gets the
    /// same sentence there instead of on its first write.
    ///
    /// A `Path` face is exempt: its `fields` list is empty by contract and its segment resolves
    /// out of the dynamic segment at decode time (`path_index_entries` owns its own rules).
    pub(crate) fn validate(&self, schema: &CollectionSchema) -> Result<(), String> {
        if matches!(self.kind, AccessMethodKind::Path { .. }) {
            return Ok(());
        }
        // `Func` carries an empty `fields` list — the callable's result is the segment — so the
        // order check is a no-op there, and its includes are checked exactly as a plain face's.
        Self::check_field_order(schema, &self.fields)?;
        payload_only(schema, &self.fields, "access method", "indexes")?;
        Self::check_field_order(schema, &self.includes)?;
        payload_only(schema, &self.includes, "includes", "includes")?;
        Ok(())
    }

    /// The indexed-field segment bytes, in declaration (sort) order.
    /// Payload-only (hot fields): the key IS the lookup target — indexing
    /// a key field would mean "use part of the pkey to find the pkey",
    /// which is what plain key-prefix scanning is for. Key/payload name
    /// collisions never silently resolve to the key side. A trailing
    /// variable-width field encodes as raw bytes (no frame — the pkey
    /// tail cuts it off, text-first).
    fn fields_bytes(
        &self,
        schema: &CollectionSchema,
        document: &Dict,
        pkey: &[u8],
    ) -> Result<Vec<u8>, String> {
        let _ = pkey; // payload-only; the pkey tail is appended by the caller
        Self::check_field_order(schema, &self.fields)?;
        let mut buf = Vec::new();
        payload_only(schema, &self.fields, "access method", "indexes")?;
        for name in &self.fields {
            let v = document
                .get(name)
                .ok_or_else(|| format!("index field `{name}` missing from document"))?;
            let f = find_field(schema, name)
                .ok_or_else(|| format!("access method field `{name}` not in schema"))?;
            if f.width == 0 {
                // Trailing variable-width tail: raw encoding, no frame
                // (the pkey tail cuts it — the derive's String regime).
                encode_variable(f.ty, v, &mut buf)?;
            } else {
                encode_fixed(f.ty, v, &mut buf)?;
            }
        }
        Ok(buf)
    }
}

/// Locate a field (key, hot, or cold) by name. Cold fields (variable-
/// width: Str et al.) are indexable as the TRAILING segment field — the
/// value lives in the document map, the segment carries raw bytes.
fn find_field<'s>(
    schema: &'s CollectionSchema,
    name: &str,
) -> Option<&'s crate::schema::FieldSchema> {
    schema
        .key_fields
        .iter()
        .chain(schema.hot_fields.iter())
        .chain(schema.cold_fields.iter())
        .find(|f| f.name == name)
}

/// BE encoding for a fixed-width dynamic value (the derive's index
/// segment: plain big-endian bytes of the storage form).
fn encode_fixed(ty: crate::field::FieldType, v: &Value, buf: &mut Vec<u8>) -> Result<(), String> {
    use crate::field::FieldType as FT;
    let unexpected = |want: &str| format!("field type {want:?} does not take {v:?}");
    match (ty, v) {
        (FT::U8, Value::U8(n)) => buf.push(*n),
        (FT::U16, Value::U16(n)) => buf.extend_from_slice(&n.to_be_bytes()),
        (FT::U32, Value::U32(n)) => buf.extend_from_slice(&n.to_be_bytes()),
        (FT::U64, Value::U64(n)) => buf.extend_from_slice(&n.to_be_bytes()),
        (FT::FixedBytes, Value::Bytes(b)) => buf.extend_from_slice(b),
        (FT::Vocab(_), Value::Bytes(b)) => buf.extend_from_slice(b),
        (FT::Vocab(_), Value::U8(n)) => buf.push(*n),
        (FT::Vocab(_), Value::U16(n)) => buf.extend_from_slice(&n.to_be_bytes()),
        _ => return Err(unexpected("fixed-width")),
    }
    Ok(())
}

/// Encoding for a variable-width field in a trailing index-segment tail
/// (the derive's String regime): raw UTF-8, NO length prefix — sort order
/// is byte-wise lexicographic and the pkey tail cuts the segment. Only
/// the trailing position ever calls this (`check_field_order` enforces).
fn encode_variable(
    ty: crate::field::FieldType,
    v: &Value,
    buf: &mut Vec<u8>,
) -> Result<(), String> {
    use crate::field::FieldType as FT;
    let unexpected = |want: &str| format!("field type {want:?} does not take {v:?}");
    match (ty, v) {
        (FT::Str, Value::Str(s)) => buf.extend_from_slice(s.as_bytes()),
        _ => return Err(unexpected("variable-width (Str)")),
    }
    Ok(())
}

/// All index entries one document produces, mirroring
/// `KvIndex::entry_pairs` for the dynamic declarations:
/// key = `[ns][slot][index fields][pkey]`, value = includes segment.
/// Partial indexes consult their predicate first (`false` → no entries);
/// function indexes fan out one entry per derived value (inverted-index
/// regime, the Rust-side `entry_pairs` multi-value shape).
/// Entry list shape: the `(key, value)` pairs one write set lands —
/// primary rows and index entries alike (ADR-0016 layouts).
pub type IndexEntries = Vec<(Vec<u8>, Vec<u8>)>;

pub fn index_entries(
    schema: &CollectionSchema,
    ns: &[u8],
    indexes: &[AccessMethod],
    pkey: &[u8],
    document: &Dict,
) -> Result<IndexEntries, String> {
    collect(
        schema,
        ns,
        indexes,
        pkey,
        document,
        Emit {
            values: true,
            plain: true,
        },
    )
}

/// The keys a SWEEP removes — the same entries [`index_entries`] answers, without the values.
///
/// A delete plans the op list from the keys alone: it drops the includes segment on the floor.
/// Building it first is bytes nobody reads, and on a table with a covered face it is the bulk
/// of the work.
pub fn index_keys(
    schema: &CollectionSchema,
    ns: &[u8],
    indexes: &[AccessMethod],
    pkey: &[u8],
    document: &Dict,
) -> Result<Vec<Vec<u8>>, String> {
    let pairs = collect(
        schema,
        ns,
        indexes,
        pkey,
        document,
        Emit {
            values: false,
            plain: true,
        },
    )?;
    Ok(pairs.into_iter().map(|(key, _)| key).collect())
}

/// The faces a compiled walk cannot produce: `Func` (its segment IS the callable's result) and
/// `Partial` (its admission is a predicate over the document). `Plain` is left to the walk that
/// owns it — one producer per face, never two writing the same entry (ADR-0076 §1).
pub fn callable_entries(
    schema: &CollectionSchema,
    ns: &[u8],
    indexes: &[AccessMethod],
    pkey: &[u8],
    document: &Dict,
) -> Result<IndexEntries, String> {
    collect(
        schema,
        ns,
        indexes,
        pkey,
        document,
        Emit {
            values: true,
            plain: false,
        },
    )
}

/// What one pass emits: the values, and whether the `Plain` faces are its business.
#[derive(Clone, Copy)]
struct Emit {
    values: bool,
    plain: bool,
}

fn collect(
    schema: &CollectionSchema,
    ns: &[u8],
    indexes: &[AccessMethod],
    pkey: &[u8],
    document: &Dict,
    emit: Emit,
) -> Result<IndexEntries, String> {
    let mut out = Vec::new();
    for idx in indexes {
        if !emit.plain && matches!(&idx.kind, AccessMethodKind::Plain) {
            continue;
        }
        // Partial gate (purity contract documented on `Admits`): consulted
        // before any entry is built, the single entry-production site, so
        // the filter is complete by construction.
        if let AccessMethodKind::Partial(admits) = &idx.kind
            && !admits(document)?
        {
            continue;
        }
        // Path indexes are maintained by the DYNAMIC-SEGMENT write path
        // (`path_index_entries`): the primary document carries
        // schema-declared fields only, where a depth-1 path is what
        // `Plain` already covers. Skipping here keeps exactly ONE
        // maintainer per entry set — generating them on both paths would
        // leave entries the dynamic sweep cannot see.
        if matches!(idx.kind, AccessMethodKind::Path { .. }) {
            continue;
        }
        // The indexed-field segment: declared fields for Plain/Partial;
        // the callable's encoded results for Func (fan-out).
        let segments: Vec<Vec<u8>> = match &idx.kind {
            AccessMethodKind::Func(derive) => derive(document)?,
            _ => vec![idx.fields_bytes(schema, document, pkey)?],
        };
        // Includes segment: raw encodings of the named payload fields,
        // in declaration order. Key fields rejected — same discipline as
        // the index segment: includes carry payload, not key bytes. The
        // order rule is shared with the index segment (at most one
        // variable-width field, last only).
        //
        // A sweep (`emit.values == false`) builds none of it: it removes the
        // entries this face wrote, and the keys do not depend on what the
        // document carried in the covered segment.
        AccessMethod::check_field_order(schema, &idx.includes)?;
        let mut ev = Vec::new();
        if emit.values {
            payload_only(schema, &idx.includes, "includes", "includes")?;
            for inc in &idx.includes {
                let v = document
                    .get(inc)
                    .ok_or_else(|| format!("includes field `{inc}` missing from document"))?;
                let f = find_field(schema, inc)
                    .ok_or_else(|| format!("includes field `{inc}` not in schema"))?;
                if f.width == 0 {
                    encode_variable(f.ty, v, &mut ev)?;
                } else {
                    encode_fixed(f.ty, v, &mut ev)?;
                }
            }
        }
        for fb in &segments {
            let mut ek = Vec::with_capacity(ns.len() + 2 + fb.len() + pkey.len());
            ek.extend_from_slice(ns);
            crate::write_slot(&mut ek, idx.slot);
            ek.extend_from_slice(fb);
            ek.extend_from_slice(pkey);
            out.push((ek, ev.clone()));
        }
    }
    Ok(out)
}

/// Path-index entries for one document (ADR-0029): the dynamic-segment
/// write path's entry production. Non-`Path` declarations are skipped,
/// so the caller passes its full declaration list unchanged.
///
/// Rules, every one inherited from a shipped shape:
///
/// - one entry per RESOLVED value — an array path fans out (the
///   multi-entry regime `Func` already runs);
/// - a resolved value whose variant does not match the DECLARED type
///   produces NO entry and no error (a heterogeneous array is normal
///   data; the "absent attribute values are empty results" rule);
/// - a missing path (absent name, out-of-range index, path ending at an
///   object) produces no entry;
/// - a `Str` value rides the trailing variable-width regime — raw
///   UTF-8, no length prefix, the pkey tail cutting the segment — the
///   same rule a `Plain` index's cold last field follows;
/// - the entry key does NOT carry the path: the slot is the path's
///   identity, so a declared path costs the same bytes as any index.
pub fn path_index_entries(
    _schema: &CollectionSchema,
    ns: &[u8],
    indexes: &[AccessMethod],
    pkey: &[u8],
    document: &Dict,
) -> Result<IndexEntries, String> {
    let mut out = Vec::new();
    for idx in indexes {
        let AccessMethodKind::Path { path, value_ty } = &idx.kind else {
            continue;
        };
        let mut segments: Vec<Vec<u8>> = Vec::new();
        for v in path.resolve(document) {
            let mut fb = Vec::new();
            if encode_index_value(*value_ty, v, &mut fb).is_ok() {
                segments.push(fb);
            }
        }
        for fb in segments {
            let mut ek = Vec::with_capacity(ns.len() + 2 + fb.len() + pkey.len());
            ek.extend_from_slice(ns);
            crate::write_slot(&mut ek, idx.slot);
            ek.extend_from_slice(&fb);
            ek.extend_from_slice(pkey);
            out.push((ek, Vec::new()));
        }
    }
    Ok(out)
}

/// Encode one resolved path value into the entry's indexed segment.
///
/// The unsigned kinds are coerced, not matched strictly: the dynamic READ
/// side collapses every unsigned kind to `U64` (`dyn_value_to_value`:
/// `Variant::U64` → `Value::U64`), so a value written as `U32(1)`
/// comes back as `U64(1)`. An entry's bytes must be a function of the
/// stored value alone — a strict variant match would make the written map
/// and the read-back map produce DIFFERENT entry keys, and the overwrite
/// sweep (which recomputes keys from the read-back map) would silently
/// leave the old entry behind. Out-of-range values produce no entry (the
/// same empty-result rule as a missing path).
fn encode_index_value(
    ty: crate::field::FieldType,
    v: &Value,
    buf: &mut Vec<u8>,
) -> Result<(), String> {
    use crate::field::FieldType as FT;
    match ty {
        FT::U8 | FT::U16 | FT::U32 | FT::U64 => {
            let n = match v {
                Value::U8(n) => *n as u64,
                Value::U16(n) => *n as u64,
                Value::U32(n) => *n as u64,
                Value::U64(n) => *n,
                other => return Err(format!("field type {ty:?} does not take {other:?}")),
            };
            let narrowed = match ty {
                FT::U8 => Value::U8(u8::try_from(n).map_err(|_| format!("{n} overflows U8"))?),
                FT::U16 => Value::U16(u16::try_from(n).map_err(|_| format!("{n} overflows U16"))?),
                FT::U32 => Value::U32(u32::try_from(n).map_err(|_| format!("{n} overflows U32"))?),
                _ => Value::U64(n),
            };
            encode_fixed(ty, &narrowed, buf)
        }
        FT::Str => encode_variable(ty, v, buf),
        FT::FixedBytes | FT::Vocab(_) => encode_fixed(ty, v, buf),
        other => Err(format!("path index value type {other:?} has no encoding")),
    }
}

/// Leftmost-prefix scan over one access method: returns the primary keys
/// of matching documents (dynamic counterpart of `crate::scan_index`).
/// The pkey is the tail of the entry key (`schema.key_len` bytes — a
/// dynamic index always indexes the FULL key; prefix keys are a
/// Rust-side refinement).
///
/// Prefix semantics: a stored value that EXTENDS the probe matches. A
/// probe whose bytes were satisfied by the key tail is dropped — the
/// stored value is SHORTER than the probe and cannot start with it.
pub fn scan_access_method<S: VirtualStorage>(
    store: &S,
    schema: &CollectionSchema,
    ns: &[u8],
    index: &AccessMethod,
    encoded_prefix: &[u8],
) -> Result<Vec<Dict>, String> {
    scan_access_method_filtered(store, schema, ns, index, encoded_prefix, false)
}

/// Equality scan over one access method: only documents whose field
/// segment is EXACTLY the probe (dynamic counterpart of
/// `crate::scan_index_exact`). A stored value longer than the probe
/// matches a prefix scan but not this one, and the tail-spill case is
/// excluded by the same length test — exact matching without reading the
/// document.
pub fn scan_access_method_exact<S: VirtualStorage>(
    store: &S,
    schema: &CollectionSchema,
    ns: &[u8],
    index: &AccessMethod,
    encoded_prefix: &[u8],
) -> Result<Vec<Dict>, String> {
    scan_access_method_filtered(store, schema, ns, index, encoded_prefix, true)
}

/// The ENTRY KEYS one access method answers within a prefix — the scan-and-
/// assemble half of [`scan_access_method`], stopping before `decode_key`.
///
/// One range, three readings: this door answers the keys themselves
/// (`[ns][slot][indexed field values][pkey]`), [`scan_access_method`] decodes
/// each key's identity tail into a document key, and
/// [`scan_access_method_covered`] additionally reads the entry value. The
/// point of answering the keys undecoded is the two-step query: build a key
/// set from one face, narrow it against another producer, and pay the decode
/// only for the survivors.
pub fn scan_access_method_keys<S: VirtualStorage>(
    store: &S,
    schema: &CollectionSchema,
    ns: &[u8],
    index: &AccessMethod,
    encoded_prefix: &[u8],
) -> Result<Vec<Vec<u8>>, String> {
    scan_access_method_entry_keys(store, schema, ns, index, encoded_prefix, false)
}

fn scan_access_method_filtered<S: VirtualStorage>(
    store: &S,
    schema: &CollectionSchema,
    ns: &[u8],
    index: &AccessMethod,
    encoded_prefix: &[u8],
    exact: bool,
) -> Result<Vec<Dict>, String> {
    let kl = schema.key_len;
    scan_access_method_entry_keys(store, schema, ns, index, encoded_prefix, exact)?
        .into_iter()
        .map(|ekey| {
            crate::decode::decode_key(schema, &ekey[ekey.len() - kl..])
                .map_err(|e: okm_value::CodecError| e.to_string())
        })
        .collect()
}

/// The stored entry keys `[ns][slot][indexed field values][pkey]` in key order,
/// one per matching entry and no field decoding — the probe, when there is one,
/// is a leftmost prefix of the field segment. Shared by all three readings so
/// the range, the prefix rule and the false-hit test exist once.
fn scan_access_method_entry_keys<S: VirtualStorage>(
    store: &S,
    schema: &CollectionSchema,
    ns: &[u8],
    index: &AccessMethod,
    encoded_prefix: &[u8],
    exact: bool,
) -> Result<Vec<Vec<u8>>, String> {
    let p = entry_scan_prefix(schema, ns, index, encoded_prefix)?;
    let kl = schema.key_len;
    let mut out = Vec::new();
    for suffix in store.scan_suffix(&p).map_err(|e| e.to_string())? {
        // The key tail's width is known, so the field segment's length is one
        // length compare away: below it the probe was satisfied by tail bytes
        // (the stored value is SHORTER than the probe — not a match, and such
        // data is legal: values mix letters and digits), while exact
        // additionally wants nothing left after the probe.
        let matched = if exact {
            suffix.len() == kl
        } else {
            suffix.len() >= kl
        };
        if !matched {
            continue;
        }
        // The scan answers the SUFFIX (the range prefix stripped by the
        // store), and an entry key is the range prefix put back in front of
        // it — the same bytes the store holds.
        let mut ekey = Vec::with_capacity(p.len() + suffix.len());
        ekey.extend_from_slice(&p);
        ekey.extend_from_slice(&suffix);
        out.push(ekey);
    }
    Ok(out)
}

/// The scan prefix `[ns][slot][probe]` for one access method, after checking
/// the probe against the index-field segment's width. Shared by every reading
/// of a face — one range, three projections of it.
///
/// `encoded_prefix` is the leftmost prefix of the indexed-field segment,
/// already encoded (empty slice = whole index). Func indexes have no
/// declared-field width — the segment is the callable's result encoding,
/// caller-owned; any prefix is legal. With a trailing VARIABLE-WIDTH field the
/// probe may be LONGER than the fixed-width head (the equality probe carries
/// the full string, the entry tail is raw UTF-8 — prefix comparison still
/// matches); a probe that exceeds the head is legal exactly when the
/// declaration's last field IS variable-width. A probe beyond the head on an
/// all-fixed-width declaration is a caller bug.
fn entry_scan_prefix(
    schema: &CollectionSchema,
    ns: &[u8],
    index: &AccessMethod,
    encoded_prefix: &[u8],
) -> Result<Vec<u8>, String> {
    if !matches!(
        index.kind,
        AccessMethodKind::Func(_) | AccessMethodKind::Path { .. }
    ) {
        let head = index.fields_width(schema)?;
        let trailing_variable = index
            .fields
            .last()
            .and_then(|n| find_field(schema, n))
            .map(|f| f.width == 0)
            .unwrap_or(false);
        if encoded_prefix.len() > head && !trailing_variable {
            return Err("scan prefix exceeds the index-field segment".into());
        }
    }
    let mut p = Vec::with_capacity(ns.len() + 2 + encoded_prefix.len());
    p.extend_from_slice(ns);
    crate::write_slot(&mut p, index.slot);
    p.extend_from_slice(encoded_prefix);
    Ok(p)
}

/// Covered scan over one access method: the same range and prefix semantics as
/// [`scan_access_method`], but it reads each entry's VALUE (the includes
/// segment) instead of only the key, and hands it back decoded. No document is
/// fetched — the dynamic counterpart of `KvIndex::decode_covered`, and the
/// read half of `includes`.
///
/// Returns `(key fields, covered fields)` per hit, both name-keyed. The two
/// maps stay separate because a key field name and a payload field name may
/// collide, and the key is the identity rather than payload data. An access
/// method declaring no `includes` covers nothing: the second map is empty, and
/// this door costs what `scan` costs plus the value read.
pub fn scan_access_method_covered<S: VirtualStorage>(
    store: &S,
    schema: &CollectionSchema,
    ns: &[u8],
    index: &AccessMethod,
    encoded_prefix: &[u8],
) -> Result<Vec<(Dict, Dict)>, String> {
    let p = entry_scan_prefix(schema, ns, index, encoded_prefix)?;
    let kl = schema.key_len;
    let mut out = Vec::new();
    for (suffix, value) in crate::scan_suffix_kv(store, &p).map_err(|e| e.to_string())? {
        // Same false-hit test as the key-only scan: below the tail width the
        // probe was satisfied by tail bytes, so the stored value is SHORTER
        // than the probe and cannot start with it.
        if suffix.len() < kl {
            continue;
        }
        let start = suffix.len() - kl;
        let key = crate::decode::decode_key(schema, &suffix[start..])
            .map_err(|e: okm_value::CodecError| e.to_string())?;
        out.push((key, decode_includes(schema, index, &value)?));
    }
    Ok(out)
}

/// Decode one entry's includes segment into a name-keyed map — the dynamic
/// counterpart of the typed side's generated `decode_covered`.
///
/// The segment is a bare concatenation of payload encodings (no frames, no
/// length prefixes), so it is located by width alone: fixed-width fields cut at
/// their declared width, a trailing variable-width field (at most one, last
/// only — the same order rule the indexed segment follows) takes the
/// remainder. Only `Str` has a variable-width encoding here, matching the
/// write side (`encode_variable`).
pub fn decode_includes(
    schema: &CollectionSchema,
    index: &AccessMethod,
    raw: &[u8],
) -> Result<Dict, String> {
    let mut out = Dict::new();
    let mut off = 0usize;
    for name in &index.includes {
        if schema.key_fields.iter().any(|f| &f.name == name) {
            return Err(format!(
                "includes field `{name}` is a key field; includes take payload fields only"
            ));
        }
        let f = find_field(schema, name)
            .ok_or_else(|| format!("includes field `{name}` not in schema"))?;
        let v = if f.width == 0 {
            let rest = raw.get(off..).ok_or_else(|| {
                format!("includes field `{name}`: segment is shorter than its head")
            })?;
            off = raw.len();
            match f.ty {
                crate::field::FieldType::Str => Value::Str(
                    String::from_utf8(rest.to_vec())
                        .map_err(|e| format!("includes field `{name}` is not valid UTF-8: {e}"))?,
                ),
                other => {
                    return Err(format!(
                        "includes field `{name}`: variable-width kind {other:?} has no includes encoding"
                    ));
                }
            }
        } else {
            let end = off + f.width;
            if end > raw.len() {
                return Err(format!(
                    "includes field `{name}`: segment is {} bytes, needs {end}",
                    raw.len()
                ));
            }
            let v = crate::decode::decode_fixed(name.clone(), f.ty, f.width, &raw[off..end])
                .map_err(|e| format!("includes field `{name}`: {e:?}"))?;
            off = end;
            v
        };
        out.insert(name.clone(), v);
    }
    if off != raw.len() {
        return Err(format!(
            "includes segment: {} bytes left over (declares {})",
            raw.len() - off,
            index.includes.len()
        ));
    }
    Ok(out)
}
