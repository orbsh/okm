//! The shared injection machinery for the host bindings (ADR-0037
//! 4.16b) — the half of `okm-python`'s host-injected Collection face
//! that is pure Rust and belongs in ONE source: the byte-level engine
//! face (`Engine`/`EngineBox`) and the raw-entry builders
//! (`schema_of_entry`, `plain_access_method`, `preset_reduce`).
//!
//! Layout single-source discipline: bindings must not re-implement the
//! entry semantics any more than the byte layout — the python and steel
//! bindings build the same `Collection` face over the same plan
//! executor, from the same parsing of the interface_schema storage
//! entry. The error TYPE stays per binding (PyErr vs steel `String`);
//! this crate's errors are plain strings the shells wrap.

use okm_core::model::access_method::{AccessMethod, AccessMethodKind};
use okm_core::schema::CollectionSchema;
use std::sync::Arc;

/// The injected engine face (ADR-0037 4.16a): a host (probe's carrier,
/// an embedded test harness) hands the collection a live engine behind
/// FOUR byte-level methods — the exact surface the plan paths consume
/// (get / scan / put / del). Bytes in, bytes out: the contract is
/// rev-independent (no okm types cross it), which is what lets the host
/// hold a different okm build than the binding. Semantics mirror
/// `VirtualStorage` (ordered keys, `None` end = unbounded, scan returns
/// FULL keys).
///
/// The four methods answer `Result<_, String>` for the same
/// rev-independence reason: since ADR-0038/0039 a storage failure is a
/// value the caller must hear about, and it must cross this seam as a
/// plain string rather than as `okm_core::Error` — the host may hold a
/// different okm build, and its error type is not ours to name. A binding
/// maps the string into whatever its own error type is.
pub trait Engine: Send + Sync {
    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> Result<(), String>;
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, String>;
    fn del(&self, key: &[u8]) -> Result<(), String>;
    fn scan_range(&self, begin: &[u8], end: Option<&[u8]>) -> Result<Vec<Vec<u8>>, String>;
}

/// The collection's engine: one of okm-core's own engines (owned by the
/// binding, ADR-0089) or an injected host engine. One executor behind both
/// faces (the 0037 §1 rule): same `DynamicCollection` code path, the enum only
/// dispatches bytes.
///
/// `Clone` because a handle is a KEYSPACE, not a connection: every engine arm
/// clones as a shared handle, and `Injected` is an `Arc` — so a second face
/// over the same engine (a graph beside a collection, a traversal cursor
/// owning the store it scans) sees the rows the first wrote. It does NOT
/// duplicate anything.
#[derive(Clone)]
pub enum EngineBox {
    /// okm-core's own non-persistent engine (ADR-0072): a supported engine,
    /// not a test double, and the owned default when no store is named.
    Ephemeral(okm_core::engine::ephemeral::EphemeralStore),
    /// okm-core's durable fjall engine (feature `fjall`).
    #[cfg(feature = "fjall")]
    Fjall(okm_core::engine::fjall_backend::FjallStore),
    /// okm-core's durable redb engine (feature `redb`).
    #[cfg(feature = "redb")]
    Redb(okm_core::engine::redb_backend::RedbStore),
    Injected(Arc<dyn Engine>),
}

impl okm_core::storage::VirtualStorage for EngineBox {
    fn note_table(&self, plan: &'static okm_core::model::table_plan::TablePlan) {
        match self {
            Self::Ephemeral(s) => s.note_table(plan),
            #[cfg(feature = "fjall")]
            Self::Fjall(s) => s.note_table(plan),
            #[cfg(feature = "redb")]
            Self::Redb(s) => s.note_table(plan),
            Self::Injected(_) => {}
        }
    }

    fn attached(&self, header: &[u8], decl: &'static str) -> bool {
        match self {
            Self::Ephemeral(s) => s.attached(header, decl),
            #[cfg(feature = "fjall")]
            Self::Fjall(s) => s.attached(header, decl),
            #[cfg(feature = "redb")]
            Self::Redb(s) => s.attached(header, decl),
            Self::Injected(_) => false,
        }
    }

    fn mark_attached(&self, header: &[u8], decl: &'static str) {
        match self {
            Self::Ephemeral(s) => s.mark_attached(header, decl),
            #[cfg(feature = "fjall")]
            Self::Fjall(s) => s.mark_attached(header, decl),
            #[cfg(feature = "redb")]
            Self::Redb(s) => s.mark_attached(header, decl),
            Self::Injected(_) => {}
        }
    }

    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> okm_core::error::Result<()> {
        match self {
            Self::Ephemeral(s) => s.put(key, value),
            #[cfg(feature = "fjall")]
            Self::Fjall(s) => s.put(key, value),
            #[cfg(feature = "redb")]
            Self::Redb(s) => s.put(key, value),
            Self::Injected(e) => e.put(key, value).map_err(okm_core::error::Error::Engine),
        }
    }

    fn put_bytes(&self, key: &[u8], value: &[u8]) -> okm_core::error::Result<()> {
        match self {
            Self::Ephemeral(s) => s.put_bytes(key, value),
            #[cfg(feature = "fjall")]
            Self::Fjall(s) => s.put_bytes(key, value),
            #[cfg(feature = "redb")]
            Self::Redb(s) => s.put_bytes(key, value),
            // The injected face takes owned bytes (its contract is the four
            // byte-level methods); the default copies, so state it here.
            Self::Injected(e) => e
                .put(key.to_vec(), value.to_vec())
                .map_err(okm_core::error::Error::Engine),
        }
    }

    fn get(&self, key: &[u8]) -> okm_core::error::Result<Option<Vec<u8>>> {
        match self {
            Self::Ephemeral(s) => s.get(key),
            #[cfg(feature = "fjall")]
            Self::Fjall(s) => s.get(key),
            #[cfg(feature = "redb")]
            Self::Redb(s) => s.get(key),
            Self::Injected(e) => e.get(key).map_err(okm_core::error::Error::Engine),
        }
    }

    fn del(&self, key: &[u8]) -> okm_core::error::Result<()> {
        match self {
            Self::Ephemeral(s) => s.del(key),
            #[cfg(feature = "fjall")]
            Self::Fjall(s) => s.del(key),
            #[cfg(feature = "redb")]
            Self::Redb(s) => s.del(key),
            Self::Injected(e) => e.del(key).map_err(okm_core::error::Error::Engine),
        }
    }

    fn scan_range(&self, begin: &[u8], end: Option<&[u8]>) -> okm_core::engine::storage::ScanIter {
        match self {
            Self::Ephemeral(s) => s.scan_range(begin, end),
            #[cfg(feature = "fjall")]
            Self::Fjall(s) => s.scan_range(begin, end),
            #[cfg(feature = "redb")]
            Self::Redb(s) => s.scan_range(begin, end),
            Self::Injected(e) => {
                // The host's `Engine` face answers keys only (its scan answer
                // carries no values), so the pair iterator is built with one
                // point read per key — the same fetch-back the trait's old
                // default did, now stated at the one boundary that still has a
                // key-only source. Errors ride the items (ADR-0038).
                let mut pairs: ScanPairs = Vec::new();
                match e.scan_range(begin, end) {
                    Ok(keys) => {
                        for k in keys {
                            match e.get(&k) {
                                Ok(Some(v)) => pairs.push(Ok((k, v))),
                                // The key vanished between the scan and the
                                // read: a normal race, not a failure.
                                Ok(None) => {}
                                Err(err) => {
                                    pairs.push(Err(okm_core::error::Error::Engine(err)));
                                    break;
                                }
                            }
                        }
                    }
                    Err(err) => pairs.push(Err(okm_core::error::Error::Engine(err))),
                }
                okm_core::engine::storage::ScanIter::Buffered(pairs.into_iter())
            }
        }
    }

    fn scan_range_visit(
        &self,
        begin: &[u8],
        end: Option<&[u8]>,
        visit: okm_core::engine::storage::Visit<'_>,
    ) -> okm_core::error::Result<()> {
        match self {
            Self::Ephemeral(s) => s.scan_range_visit(begin, end, visit),
            #[cfg(feature = "fjall")]
            Self::Fjall(s) => s.scan_range_visit(begin, end, visit),
            #[cfg(feature = "redb")]
            Self::Redb(s) => s.scan_range_visit(begin, end, visit),
            Self::Injected(_) => {
                for item in self.scan_range(begin, end) {
                    let (key, value) = item?;
                    if visit(&key, &value)?.is_break() {
                        break;
                    }
                }
                Ok(())
            }
        }
    }

    fn commit_batch(&self, batch: &okm_core::Batch) -> okm_core::error::Result<()> {
        match self {
            Self::Ephemeral(s) => s.commit_batch(batch),
            #[cfg(feature = "fjall")]
            Self::Fjall(s) => s.commit_batch(batch),
            #[cfg(feature = "redb")]
            Self::Redb(s) => s.commit_batch(batch),
            // The injected face has no batch primitive; the trait default replays
            // the op list through the four byte-level methods.
            Self::Injected(_) => {
                for (k, v) in batch.iter() {
                    match v {
                        Some(v) => self.put_bytes(k, v)?,
                        None => self.del(k)?,
                    }
                }
                Ok(())
            }
        }
    }
}

/// The RAW interface_schema storage entry → the collection's parts:
/// `{ "schema": <CollectionSchema>, "indexes": [{name, slot, fields,
/// includes, kind}], "reduces": [{name, slot, group, kind}] }` (the
/// bare schema object is also accepted). Declared indexes must be plain
/// (host callables — func/partial — register through the embedded
/// add_* surface instead); reduce kinds take the dynamic form's preset
/// spellings ("count", {"high_water": f}, {"low_water": f}). ns is NOT
/// in the entry — the DSL's rule: it binds at construction, per
/// binding.
pub fn collection_from_entry(
    engine: EngineBox,
    entry: &serde_json::Value,
    ns: u16,
) -> Result<
    (
        CollectionSchema,
        okm_core::model::dynamic_collection::DynamicCollection<EngineBox>,
    ),
    String,
> {
    let raw = entry
        .get("schema")
        .cloned()
        .unwrap_or_else(|| entry.clone());
    let schema: CollectionSchema =
        serde_json::from_value(raw).map_err(|e| format!("bad collection schema: {e}"))?;
    let mut indexes: Vec<AccessMethod> = Vec::new();
    if let Some(list) = entry.get("indexes").and_then(|x| x.as_array()) {
        for e in list {
            indexes.push(plain_access_method(e)?);
        }
    }
    let mut reduces: Vec<okm_core::model::byte_reduce::ReduceSpec> = Vec::new();
    if let Some(list) = entry.get("reduces").and_then(|x| x.as_array()) {
        for e in list {
            reduces.push(preset_reduce(e)?);
        }
    }
    let table = okm_core::model::dynamic_collection::DynamicCollection::with_reduces(
        engine,
        ns,
        schema.clone(),
        indexes,
        reduces,
    );
    Ok((schema, table))
}

/// One scanned key with the value read back for it, or the engine's error:
/// the item shape the injected scan collects (errors ride the items, ADR-0038).
type ScanPairs = Vec<Result<(Vec<u8>, Vec<u8>), okm_core::error::Error>>;

/// A declared name list (`fields`, `includes`, `group`): an array of strings and
/// nothing else. A non-string entry is a REFUSAL, not something to skip — a
/// dropped name means the index or the group silently leaves out a field the
/// caller did name.
fn name_list(v: &serde_json::Value, what: &str) -> Result<Vec<String>, String> {
    let list = v
        .as_array()
        .ok_or_else(|| format!("{what} must be a list of names"))?;
    list.iter()
        .enumerate()
        .map(|(at, item)| {
            item.as_str()
                .map(String::from)
                .ok_or_else(|| format!("{what}[{at}] is not a name: a name list carries strings"))
        })
        .collect()
}

/// One declared plain index from the schema-data spelling (the entry
/// shape okm_schema.py assembles): routing is by slot; kind must be
/// plain — a host-callable index cannot be built from data (the
/// embedded add_* surface owns callables).
pub fn plain_access_method(v: &serde_json::Value) -> Result<AccessMethod, String> {
    let obj = v
        .as_object()
        .ok_or_else(|| "index entry must be an object".to_string())?;
    let slot = u16::try_from(
        obj.get("slot")
            .and_then(|x| x.as_u64())
            .ok_or_else(|| "index missing slot".to_string())?,
    )
    .map_err(|_| "index slot does not fit u16".to_string())?;
    let fields = obj
        .get("fields")
        .ok_or_else(|| "index missing fields".to_string())
        .and_then(|v| name_list(v, &format!("index slot {slot}.fields")))?;
    let includes = match obj.get("includes") {
        Some(v) => name_list(v, &format!("index slot {slot}.includes"))?,
        None => Vec::new(),
    };
    let kind = obj.get("kind").and_then(|x| x.as_str()).unwrap_or("plain");
    if kind != "plain" {
        return Err(format!(
            "index slot {slot}: kind `{kind}` needs a host callable — use the embedded add_* surface"
        ));
    }
    Ok(AccessMethod {
        slot,
        fields,
        includes,
        kind: AccessMethodKind::Plain,
        version: 0,
    })
}

/// One declared preset reduce from the schema-data spelling:
/// `{ "slot": N, "group": [fields], "kind": "count" |
/// {"high_water": f} | {"low_water": f} }` — the dynamic form's presets
/// (the u64 BE accumulator shared with the derive and the aura
/// executor: one implementation, every host).
pub fn preset_reduce(
    v: &serde_json::Value,
) -> Result<okm_core::model::byte_reduce::ReduceSpec, String> {
    let obj = v
        .as_object()
        .ok_or_else(|| "reduce entry must be an object".to_string())?;
    let slot = u16::try_from(
        obj.get("slot")
            .and_then(|x| x.as_u64())
            .ok_or_else(|| "reduce missing slot".to_string())?,
    )
    .map_err(|_| "reduce slot does not fit u16".to_string())?;
    let group_fields = match obj.get("group") {
        Some(v) => name_list(v, &format!("reduce slot {slot}.group"))?,
        None => Vec::new(),
    };
    let kind_v = obj
        .get("kind")
        .ok_or_else(|| "reduce missing kind".to_string())?;
    let kind = if let Some(s) = kind_v.as_str() {
        match s {
            "count" => okm_core::model::byte_reduce::PresetKind::Count,
            other => return Err(format!("unknown reduce kind `{other}`")),
        }
    } else if let Some((k, f)) = kind_v
        .as_object()
        .filter(|o| o.len() == 1)
        .and_then(|o| o.iter().next())
    {
        let field = f
            .as_str()
            .ok_or_else(|| "reduce kind field must be a string".to_string())?
            .to_string();
        match k.as_str() {
            "high_water" => okm_core::model::byte_reduce::PresetKind::HighWater(field),
            "low_water" => okm_core::model::byte_reduce::PresetKind::LowWater(field),
            other => return Err(format!("unknown reduce kind `{other}`")),
        }
    } else {
        return Err("reduce kind must be a string or {kind: field}".to_string());
    };
    Ok(okm_core::model::byte_reduce::ReduceSpec {
        slot,
        group_fields,
        logic: Box::new(okm_core::model::byte_reduce::PresetLogic { kind }),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::{name_list, plain_access_method, preset_reduce};

    #[test]
    fn a_name_list_refuses_what_is_not_a_name() {
        let list = serde_json::json!(["a", 3, "c"]);
        let err = name_list(&list, "index slot 1.fields").unwrap_err();
        assert!(
            err.contains("fields[1]") && err.contains("strings"),
            "the element is named: {err}"
        );
        let not_a_list = serde_json::json!("a");
        assert!(name_list(&not_a_list, "group").is_err());
    }

    #[test]
    fn a_declaration_with_a_non_string_name_is_refused() {
        let index = serde_json::json!({"slot": 1, "fields": ["ok", 2]});
        assert!(plain_access_method(&index)
            .unwrap_err()
            .contains("fields[1]"));
        let reduce = serde_json::json!({"slot": 2, "group": ["ok", null], "kind": "count"});
        assert!(preset_reduce(&reduce).unwrap_err().contains("group[1]"));
    }

    #[test]
    fn a_declaration_without_the_optional_list_still_builds() {
        let index = serde_json::json!({"slot": 1, "fields": ["name"]});
        let method = plain_access_method(&index).unwrap();
        assert!(method.includes.is_empty());
        let reduce = serde_json::json!({"slot": 2, "kind": "count"});
        assert!(preset_reduce(&reduce).unwrap().group_fields.is_empty());
    }
}
