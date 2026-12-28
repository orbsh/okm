//! v2 value encoding experiment (branch `v2` only).
//!
//! One document is one acc wire 11 struct value: declared fields use acc's native schema kinds and
//! the dynamic half is the struct's open root variant segment, whose names use the okm
//! field-name vocabulary as the acc map-key scope. The acc schema lives in the untouched meta face 0x1F as
//! a separate entry (`acc_schema`), serialized as `SchemaVocab` entries; the existing `schema`
//! entry stays the source for `CollectionSchema` and PLAN generation. Rows carry no schema bytes;
//! keys and slot/face layout are unchanged. The two document APIs are merged into one flat `Dict`.
//!
//! Module split: `types` maps okm `FieldType` to native acc `Spec` kinds and converts values;
//! `codec` drives acc's document codec over okm's field-name vocabulary; `store` is the
//! primary-entry storage wiring.
//! acc knows only its generic schema/value vocabulary, so acc and okm evolve independently.

pub mod access;
pub mod codec;
pub mod store;
pub mod types;

/// The meta-face entry holding the acc schema vocabulary (the meta face itself is unchanged).
pub const ACC_SCHEMA_META: &str = "acc_schema";
/// The schema-vocabulary scope and root id used by the row codec.
pub const ACC_SCHEMA_SCOPE: u64 = 1;

pub use access::{read_declared_field, write_declared_field, write_declared_field_in_place};
pub use codec::{
    decode_document, decode_open_map, decode_typed_payload, encode_document, encode_open_map,
    encode_typed_payload,
};
pub use store::{
    V2Collection, get_document, get_store, init_store, primary_key, put_document, put_store,
};
pub use types::{AccSchema, install_schema, load_schema, schema_for};
