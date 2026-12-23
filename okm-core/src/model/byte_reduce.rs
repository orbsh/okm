//! The byte accumulator's reduce (ADR-0022, ADR-0076 §3): the same mutable-reduce entry as
//! `model::reduce`, driven by host-language callables — the acc layout is the host's, so the
//! fold is a callable over bytes instead of a typed marker.
//!
//! Entry key: `[ns 2B][slot u16 BE][group segment]` — no key-prefix tail,
//! the group identity IS the entry. The accumulator travels as bytes
//! (byte-transparent form, the `Vec<u8>` escape hatch of
//! `ReduceCodec`): the host language owns the acc layout — the dynamic form
//! only runs get → callable → put inside the calling discipline.
//!
//! Calling discipline (the correctness surface — ADR-0008's exactly-once
//! invariant re-derived as a deployment-shape contract, embedded mode:
//! single writer by construction):
//! - put (no old document): seed acc from empty, fold the new
//!   document;
//! - overwrite: unfold the stored document, then fold the new one;
//! - delete: unfold the stored document.
//!
//! Document write and acc update share the same engine instance —
//! atomicity holds within one engine, same boundary as index entries.
//!
//! The accumulator has an independent lifetime: a deleted last document
//! leaves an empty group, not a deleted entry. No zero-garbage-collect —
//! a zero-detection policy is the caller's (same as the Rust side).

use crate::storage::VirtualStorage;
use acc::Value as AccValue;
use okm_value::{Dict, Variant as Value};

/// A fold over bytes — one object, the mirror of [`crate::model::reduce::ReduceLogic`] +
/// `ReduceCodec: Default` on the typed side (ADR-0022).
/// The acc is byte-transparent (`Vec<u8>`): the layout is the host's
/// contract, declared and seeded by the same object.
pub trait ByteReduce: Send + Sync {
    /// Seed accumulator: the `Default::default()` of the acc layout, as the HOST declares it.
    ///
    /// Fallible because the seed is host code, not a constant: a Python `seed()` that raises,
    /// or returns something that is not bytes, is a caller error that has to surface. Answering
    /// it with empty bytes instead folds the group onto an accumulator the host never chose —
    /// for a low-water reduce that is a permanently zero group, and nothing reports it.
    fn seed(&self) -> Result<Vec<u8>, String>;
    /// Add one document into the group's accumulator. The key arrives
    /// DECODED (schema-driven key-field map, ADR-0024) — host callables
    /// see one object model, never bytes.
    fn fold(&self, acc: &mut Vec<u8>, key: &Dict, document: &Dict) -> Result<(), String>;
    /// Remove one document from the group's accumulator. Reversibility
    /// `unfold(fold(a, x)) = a` is the implementor's obligation.
    fn unfold(&self, acc: &mut Vec<u8>, key: &Dict, document: &Dict) -> Result<(), String>;
}

/// Object-safe alias the collection holds (host languages bridge their
/// class instances into this).
pub type ByteReduceObj = Box<dyn ByteReduce>;

/// One declared dynamic reduce: slot + group fields + the host logic.
pub struct ReduceSpec {
    /// Item-local slot in the reduce segment (the derive allocates the
    /// Rust side in declaration order; the caller mirrors that rule).
    pub slot: u16,
    /// Group-by fields, named document fields in declaration order —
    /// key OR payload (ADR-0024 two-source rule) — their encodings form
    /// the entry's group segment.
    pub group_fields: Vec<String>,
    /// The fold/unfold/seed logic (one host object).
    pub logic: ByteReduceObj,
}

impl std::fmt::Debug for ReduceSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReduceSpec")
            .field("slot", &self.slot)
            .field("group_fields", &self.group_fields)
            .finish()
    }
}

/// A reduce bound to one collection (holds the group segment layout).
pub struct BoundReduce {
    pub spec: ReduceSpec,
}

impl BoundReduce {
    pub fn new(spec: ReduceSpec) -> Self {
        Self { spec }
    }

    /// The group segment: named fields' encodings in declaration order —
    /// key fields from the DECODED key map, payload fields from the
    /// document map (two-source rule, ADR-0024; byte parity with the
    /// Rust-side `group_bytes` holds). `key` must be the decoded key of
    /// the row being folded (the embedded path's `&Key` twin).
    pub fn group_bytes(
        &self,
        schema: &crate::schema::CollectionSchema,
        key: &Dict,
        document: &Dict,
    ) -> Result<Vec<u8>, String> {
        let mut buf = Vec::new();
        for name in &self.spec.group_fields {
            // Two-source resolution, KEY WINS (ADR-0024): a name present
            // in both key and payload schemas encodes from the key.
            let from_key = schema.key_fields.iter().any(|f| &f.name == name);
            let f = if from_key {
                schema
                    .key_fields
                    .iter()
                    .find(|f| &f.name == name)
                    .ok_or_else(|| format!("group field `{name}` not in schema"))?
            } else {
                schema
                    .hot_fields
                    .iter()
                    .chain(schema.cold_fields.iter())
                    .find(|f| &f.name == name)
                    .ok_or_else(|| format!("group field `{name}` not in schema"))?
            };
            let source: &Dict = if from_key { key } else { document };
            let v = source.get(name).ok_or_else(|| {
                format!(
                    "group field `{name}` missing from {} map",
                    if from_key { "key" } else { "document" }
                )
            })?;
            // Fixed-width BE storage form (the same rule as index
            // segments: group segments take fixed-width kinds, matching
            // the Rust-side walk).
            let bytes = match (f.ty, v.as_acc()) {
                (crate::field::FieldType::U8, AccValue::Uint(n)) => {
                    u8::try_from(*n).map_err(|_| format!("group field `{name}`: {n} overflows U8"))?.to_be_bytes().to_vec()
                }
                (crate::field::FieldType::U16, AccValue::Uint(n)) => {
                    u16::try_from(*n).map_err(|_| format!("group field `{name}`: {n} overflows U16"))?.to_be_bytes().to_vec()
                }
                (crate::field::FieldType::U32, AccValue::Uint(n)) => {
                    u32::try_from(*n).map_err(|_| format!("group field `{name}`: {n} overflows U32"))?.to_be_bytes().to_vec()
                }
                (crate::field::FieldType::U64, AccValue::Uint(n)) => n.to_be_bytes().to_vec(),
                (crate::field::FieldType::FixedBytes, AccValue::Bytes(b)) => b.clone(),
                _ => {
                    return Err(format!(
                        "group field `{name}`: fixed-width numeric/bytes kind required"
                    ));
                }
            };
            buf.extend_from_slice(&bytes);
        }
        Ok(buf)
    }

    /// Full entry key `[ns 2B][slot u16 BE][group segment]`.
    pub fn entry_key(
        &self,
        schema: &crate::schema::CollectionSchema,
        ns: &[u8],
        key: &Dict,
        document: &Dict,
    ) -> Result<Vec<u8>, String> {
        let g = self.group_bytes(schema, key, document)?;
        let mut buf = Vec::with_capacity(ns.len() + 2 + g.len());
        buf.extend_from_slice(ns);
        crate::write_slot(&mut buf, self.spec.slot);
        buf.extend_from_slice(&g);
        Ok(buf)
    }
}

/// Read one group's current accumulator (None = group not yet created).
pub fn reduce_get<S: VirtualStorage>(
    store: &S,
    entry_key: &[u8],
) -> Result<Option<Vec<u8>>, String> {
    // The byte accumulator is one `ReduceCodec` (ADR-0076 §2): the typed side decodes a u64
    // here, this side keeps the bytes, and the read itself is the same code.
    crate::model::reduce::ledger_get::<S, Vec<u8>>(store, entry_key).map_err(|e| e.to_string())
}

/// Scan every group of one reduce: group segment + acc bytes. Prefix
/// `[ns 2B][slot u16 BE]` — each suffix is the group segment.
pub fn scan_reduces<S: VirtualStorage>(
    store: &S,
    ns: &[u8],
    slot: u16,
) -> Result<GroupAccs, String> {
    crate::model::reduce::ledger_scan::<S, Vec<u8>>(store, ns, slot).map_err(|e| e.to_string())
}

/// One reduce's groups: `(group segment, accumulator bytes)` per group, in
/// key order — what `scan_reduces` hands the caller and the shape the plan's
/// overlay writes back.
pub type GroupAccs = Vec<(Vec<u8>, Vec<u8>)>;

/// The shipped presets as dynamic-side logic (the same u64 BE
/// accumulator okm-core's derive presets use): `count` folds +1 and
/// unfolds −1 (saturating); `high_water`/`low_water` take the field's
/// max/min and never fall back on unfold (the watermark rule). A
/// binding building reduces from a schema declaration uses this — one
/// implementation, every host (the okm-py injection face, the
/// aura executor's declared-reduce registry, and the derive all land
/// the same bytes).
#[derive(Clone, Debug, PartialEq)]
pub enum PresetKind {
    Count,
    HighWater(String),
    LowWater(String),
}

pub struct PresetLogic {
    pub kind: PresetKind,
}

impl PresetLogic {
    fn field_u64(doc: &Dict, field: &str) -> Result<u64, String> {
        match doc.get(field).map(|v| v.as_acc()) {
            Some(AccValue::Uint(v)) => Ok(*v),
            Some(other) => Err(format!("reduce field `{field}` is not U64: {other:?}")),
            None => Err(format!("reduce field `{field}` missing from document")),
        }
    }
}

impl ByteReduce for PresetLogic {
    fn seed(&self) -> Result<Vec<u8>, String> {
        Ok(match self.kind {
            PresetKind::Count | PresetKind::HighWater(_) => 0u64.to_be_bytes().to_vec(),
            PresetKind::LowWater(_) => u64::MAX.to_be_bytes().to_vec(),
        })
    }
    fn fold(&self, acc: &mut Vec<u8>, _key: &Dict, document: &Dict) -> Result<(), String> {
        let mut cur = u64::from_be_bytes(acc.as_slice().try_into().unwrap_or([0u8; 8]));
        match &self.kind {
            PresetKind::Count => cur += 1,
            PresetKind::HighWater(f) => cur = cur.max(Self::field_u64(document, f)?),
            PresetKind::LowWater(f) => cur = cur.min(Self::field_u64(document, f)?),
        }
        *acc = cur.to_be_bytes().to_vec();
        Ok(())
    }
    fn unfold(&self, acc: &mut Vec<u8>, _key: &Dict, _document: &Dict) -> Result<(), String> {
        match &self.kind {
            PresetKind::Count => {
                let mut cur = u64::from_be_bytes(acc.as_slice().try_into().unwrap_or([0u8; 8]));
                cur = cur.saturating_sub(1);
                *acc = cur.to_be_bytes().to_vec();
                Ok(())
            }
            // Watermark: never falls.
            PresetKind::HighWater(_) | PresetKind::LowWater(_) => Ok(()),
        }
    }
}
