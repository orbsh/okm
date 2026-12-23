//! Steel binding for OKM's dynamic codec (PLAN Phase 5 — "Python first,
//! then Steel"). Mirrors the PyO3 surface: a VM receives the schema once
//! (`schema-from-json!`), then encodes/decodes key/payload bytes through
//! the same dynamic codec. Values map to native steel types —
//! bytes are bytevectors, and integers cross as steel's `isize`: a `u64` or
//! `i64` outside that range is REFUSED at decode (steel has no wider integer,
//! and `as isize` would answer a different number), matching the range check
//! the encode side applies; strings are strings; the schema kind drives
//! coercion at encode time, same as the PyO3 binding.
//!
//! ADR-0022 scope applies identically: encode/decode, the collection face,
//! the meta verbs and the graph hop cursor. Subscribe stays excluded, and so
//! do the CALLABLE surfaces (func/partial indexes, callable reduce) — not by
//! choice: steel-core 0.7 hands a native fn only its declared arguments and
//! gives it no way to apply a `SteelVal::Closure` or reach the VM, so those
//! stay Python-only (ADR-0022's consequences record the wall).
use okm_core::decode::decode_key;
use okm_core::model::encode::encode_key;
use okm_core::schema::CollectionSchema;
use okm_value::{Dict, Variant as Value};
use std::sync::Arc;
use steel::rvals::SteelHashMap;
use steel::steel_vm::engine::Engine;
use steel::steel_vm::register_fn::RegisterFn;
use steel::{
    SteelVal,
    SteelVal::{BoolV, IntV, NumV, StringV},
};

pub mod collection;
pub mod hop;
pub mod keyset;

/// The shared injection machinery (engine face + entry parsing) rides
/// through here so carriers need one dependency (okm-steel), not two —
/// the same posture okm-py exposes `pyo3_impl::Engine`.
pub use okm_entry;

/// SteelVal → Value, with schema-kind coercion for integers (steel has one
/// integer type; OKM fields are width-strict).
fn steel_to_value(name: &str, kind: okm_core::FieldType, v: &SteelVal) -> Result<Value, String> {
    use okm_core::FieldType;
    let bad = |expected: &str| format!("field `{name}`: expected {expected}, got {v:?}");
    Ok(match kind {
        FieldType::Str => match v {
            StringV(s) => Value::Str(s.to_string()),
            _ => return Err(bad("string")),
        },
        FieldType::Bytes | FieldType::FixedBytes | FieldType::Uuid4 | FieldType::Uuid7 => {
            // Bytes cross as a scheme vector of integers (0-255) — steel's
            // ByteVector field is private to the crate, a vector is the
            // natural lossless literal.
            let SteelVal::VectorV(vec) = v else {
                return Err(bad("vector of integers 0-255"));
            };
            let mut out = Vec::with_capacity(vec.len());
            for item in vec.iter() {
                let SteelVal::IntV(i) = item else {
                    return Err(bad("vector of integers 0-255"));
                };
                let b = u8::try_from(*i).map_err(|_| bad("vector of integers 0-255"))?;
                out.push(b);
            }
            Value::Bytes(out)
        }
        _ => match v {
            // bool before int: steel BoolV is distinct, no subtype trap.
            BoolV(b) if kind == FieldType::U8 => Value::Uint(u64::from(*b)),
            IntV(i) => {
                let i = *i;
                match kind {
                    FieldType::U8 => Value::Uint(u64::from(u8::try_from(i).map_err(|_| bad("u8"))?)),
                    FieldType::U16 => Value::Uint(u64::from(u16::try_from(i).map_err(|_| bad("u16"))?)),
                    FieldType::U32 => Value::Uint(u64::from(u32::try_from(i).map_err(|_| bad("u32"))?)),
                    FieldType::U64 | FieldType::VarInt => {
                        Value::Uint(u64::try_from(i).map_err(|_| bad("u64"))?)
                    }
                    // A wrapper carries its arithmetic in the schema, so the
                    // value here is LOGICAL: an f64 for `Quant<P>` (the codec
                    // quantises), an i64 for `Offset<B>` (the codec biases).
                    FieldType::Quant(_) => Value::F64(i as f64),
                    FieldType::Offset(_) => Value::Int(i as i64),
                    _ => return Err(bad("numeric kind")),
                }
            }
            NumV(f)
                if matches!(
                    kind,
                    FieldType::U64 | FieldType::VarInt | FieldType::Quant(_) | FieldType::Offset(_)
                ) =>
            {
                match kind {
                    FieldType::Quant(_) => Value::F64(*f),
                    FieldType::Offset(_) => {
                        if !f.is_finite()
                            || f.fract() != 0.0
                            || *f < i64::MIN as f64
                            || *f > i64::MAX as f64
                        {
                            return Err(bad("integer-valued f64"));
                        }
                        Value::Int(*f as i64)
                    }
                    _ => {
                        // A fractional or negative value would truncate silently.
                        if !f.is_finite() || f.fract() != 0.0 || *f < 0.0 || *f > u64::MAX as f64 {
                            return Err(bad("non-negative integer-valued f64"));
                        }
                        Value::Uint(*f as u64)
                    }
                }
            }
            BoolV(b) => Value::Bool(*b),
            _ => return Err(bad("numeric")),
        },
    })
}

/// Value → SteelVal.
///
/// Steel's integers ARE `isize`, so a `u64` or `i64` outside that range has no
/// representation here — and `as isize` would answer a WRONG number (a large
/// u64 comes back negative). The encode side is range-checked, so the decode
/// side refuses too.
fn value_to_steel(v: &Value) -> Result<SteelVal, String> {
    use okm_core::acc::Value as AccValue;
    Ok(match v.as_acc() {
        AccValue::Uint(x) => {
            IntV(isize::try_from(*x).map_err(|_| format!("u64 {x} does not fit steel's isize"))?)
        }
        AccValue::Int(x) => {
            IntV(isize::try_from(*x).map_err(|_| format!("i64 {x} does not fit steel's isize"))?)
        }
        AccValue::Float(x) => NumV(*x),
        AccValue::Bool(x) => BoolV(*x),
        AccValue::Null => SteelVal::Void,
        AccValue::Str(s) => SteelVal::StringV(s.as_str().into()),
        AccValue::Bytes(b) => SteelVal::VectorV(steel::rvals::SteelVector::from(steel::gc::Gc::new(
            b.iter()
                .map(|x| IntV(*x as isize))
                .collect::<im_rc::Vector<SteelVal>>(),
        ))),
        // Nested composites (okm 0c2a354, same mapping as okm-py's
        // map_to_dict): Map → hash?, Array → vector, recursing.
        AccValue::Map(_) => value_map_to_steel(
            v.as_map().ok_or_else(|| "a map value has no map view".to_string())?,
        )?,
        AccValue::List(items) => {
            let inner = items
                .iter()
                .map(|item| value_to_steel(Value::from_ref(item)))
                .collect::<Result<im_rc::Vector<SteelVal>, String>>()?;
            SteelVal::VectorV(steel::rvals::SteelVector::from(steel::gc::Gc::new(inner)))
        }
    })
}

fn find_field<'a>(
    schema: &'a CollectionSchema,
    name: &str,
) -> Result<&'a okm_core::schema::FieldSchema, String> {
    schema
        .key_fields
        .iter()
        .chain(schema.hot_fields.iter())
        .chain(schema.cold_fields.iter())
        .find(|f| f.name == name)
        .ok_or_else(|| format!("field `{name}`: not declared in the schema"))
}

/// Hash-map (steel `hash?`) → Dict with kind coercion.
pub(crate) fn steel_hash_to_map(schema: &CollectionSchema, v: &SteelVal) -> Result<Dict, String> {
    let SteelVal::HashMapV(map) = v else {
        return Err(format!("values must be a hash (define/hash), got {v:?}"));
    };
    let mut out = Dict::new();
    for (k, val) in map.iter() {
        let name = k
            .as_string()
            .ok_or_else(|| format!("hash keys must be strings, got {k:?}"))?
            .to_string();
        let f = find_field(schema, &name)?;
        out.insert(name.clone(), steel_to_value(&name, f.ty, val)?);
    }
    Ok(out)
}

pub(crate) fn value_map_to_steel(m: &Dict) -> Result<SteelVal, String> {
    let mut inner = im_rc::HashMap::new();
    for (k, v) in m {
        inner.insert(StringV(k.as_str().to_owned().into()), value_to_steel(v)?);
    }
    Ok(SteelVal::HashMapV(SteelHashMap::from(steel::gc::Gc::new(
        inner,
    ))))
}

/// A table's meta record (ADR-0043) → `hash?` of name → byte vector, the
/// same shape a `bytes` payload field decodes to. Goes through
/// `value_map_to_steel` so meta bytes and payload bytes are one convention at
/// the script face, not two.
pub(crate) fn meta_to_steel(meta: &okm_core::TableMeta) -> Result<SteelVal, String> {
    let mut m = Dict::new();
    for (name, value) in meta.iter() {
        m.insert(name.to_string(), Value::Bytes(value.to_vec()));
    }
    value_map_to_steel(&m)
}

// Install the okm codec functions into a VM:
// - `(okm-schema-from-json! "<json>")` → an opaque schema handle
// - `(okm-schema-version! schema)` → layout version
// - `(okm-encode-key! schema hash)` → bytevector
// - `(okm-encode-payload! schema hash)` → bytevector
// - `(okm-decode-key! schema bytes)` → hash
// - `(okm-decode-payload! schema bytes)` → hash
/// The schemas the `okm-*-!` codec functions hold, keyed by handle.
///
/// PROCESS-WIDE, not a `thread_local`: these functions can run on a thread other
/// than the one that built the VM — the same reason the collection and graph
/// registries are shared — and a thread-local copy would answer "unknown schema
/// handle" there. The handle is stable per schema TEXT, so a script that
/// re-evaluates its declarations reuses one entry instead of growing the map.
type Schemas = std::collections::HashMap<u64, Arc<CollectionSchema>>;

fn schemas() -> &'static std::sync::Mutex<Schemas> {
    static SCHEMAS: std::sync::OnceLock<std::sync::Mutex<Schemas>> = std::sync::OnceLock::new();
    SCHEMAS.get_or_init(std::sync::Mutex::default)
}

fn schema_ids() -> &'static std::sync::Mutex<std::collections::HashMap<String, u64>> {
    static IDS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, u64>>> =
        std::sync::OnceLock::new();
    IDS.get_or_init(std::sync::Mutex::default)
}

/// The handle for a schema text, registering it the first time: both maps are
/// taken in the same order (ids, then schemas), so no caller can deadlock
/// against another.
fn schema_handle(json: &str) -> Result<isize, String> {
    let mut ids = schema_ids()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(id) = ids.get(json) {
        return Ok(*id as isize);
    }
    let schema: CollectionSchema =
        serde_json::from_str(json).map_err(|e| format!("bad schema json: {e}"))?;
    let id = next_schema_id();
    schemas()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(id, std::sync::Arc::new(schema));
    ids.insert(json.to_string(), id);
    Ok(id as isize)
}

fn next_schema_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    std::sync::atomic::AtomicU64::fetch_add(&NEXT, 1, std::sync::atomic::Ordering::Relaxed)
}
fn with_schema<T>(id: isize, f: impl FnOnce(&CollectionSchema) -> T) -> Result<T, String> {
    schemas()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&(id as u64))
        .map(|s| f(s))
        .ok_or_else(|| format!("okm: unknown schema handle {id}"))
}
fn get_schema(id: isize) -> Result<std::sync::Arc<CollectionSchema>, String> {
    schemas()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&(id as u64))
        .cloned()
        .ok_or_else(|| format!("okm: unknown schema handle {id}"))
}
/// The layout version behind a schema handle, or `None` when the handle names
/// nothing — how a caller OUTSIDE a VM (a carrier's check, a test) asks what a
/// script's handle means.
pub fn schema_version_of(id: isize) -> Option<u16> {
    with_schema(id, |s| u16::from(s.layout_version)).ok()
}

pub(crate) fn steel_hash_to_map_for(id: isize, vals: SteelVal) -> Result<Dict, String> {
    let s = get_schema(id)?;
    steel_hash_to_map(&s, &vals)
}

pub fn register(vm: &mut Engine) {
    vm.register_fn(
        "okm-schema-from-json!",
        |json: String| -> Result<SteelVal, String> { Ok(IntV(schema_handle(&json)?)) },
    );
    vm.register_fn(
        "okm-schema-version!",
        |id: isize| -> Result<isize, String> { with_schema(id, |s| s.layout_version as isize) },
    );
    vm.register_fn(
        "okm-encode-key!",
        |id: isize, vals: SteelVal| -> Result<SteelVal, String> {
            let vals = steel_hash_to_map_for(id, vals)?;
            let s = get_schema(id)?;
            encode_key(&s, &vals).map_err(|e| e.to_string()).map(|b| {
                SteelVal::VectorV(steel::rvals::SteelVector::from(steel::gc::Gc::new(
                    b.into_iter()
                        .map(|x| IntV(x as isize))
                        .collect::<im_rc::Vector<SteelVal>>(),
                )))
            })
        },
    );
    vm.register_fn(
        "okm-encode-payload!",
        |id: isize, vals: SteelVal| -> Result<SteelVal, String> {
            let vals = steel_hash_to_map_for(id, vals)?;
            let s = get_schema(id)?;
            okm_core::v2::encode_typed_payload(&s, &vals)
                .map(|b| {
                    SteelVal::VectorV(steel::rvals::SteelVector::from(steel::gc::Gc::new(
                        b.into_iter()
                            .map(|x| IntV(x as isize))
                            .collect::<im_rc::Vector<SteelVal>>(),
                    )))
                })
        },
    );
    fn steel_bytes_to_vec(v: &SteelVal) -> Result<Vec<u8>, String> {
        let SteelVal::VectorV(vec) = v else {
            return Err("bytes must be a vector of integers 0-255".to_string());
        };
        let mut out = Vec::with_capacity(vec.len());
        for item in vec.iter() {
            let SteelVal::IntV(i) = item else {
                return Err("bytes must be a vector of integers 0-255".to_string());
            };
            out.push(u8::try_from(*i).map_err(|_| "bytes must be 0-255".to_string())?);
        }
        Ok(out)
    }
    vm.register_fn(
        "okm-decode-key!",
        |id: isize, b: SteelVal| -> Result<SteelVal, String> {
            let s = get_schema(id)?;
            decode_key(&s, &steel_bytes_to_vec(&b)?)
                .map_err(|e| format!("{e}"))
                .and_then(|m| value_map_to_steel(&m))
        },
    );
    vm.register_fn(
        "okm-decode-payload!",
        |id: isize, b: SteelVal| -> Result<SteelVal, String> {
            let s = get_schema(id)?;
            okm_core::v2::decode_typed_payload(&s, &steel_bytes_to_vec(&b)?)
                .and_then(|m| value_map_to_steel(&m))
        },
    );
}
