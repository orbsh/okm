//! v2 value encoding experiment (branch `v2` only).
//!
//! One document is one acc value: declared fields are transparent fixed/variable byte cells
//! (`Spec::Bytes`), the dynamic half is an acc `Dynamic` cell whose names use the okm field-name
//! vocabulary as the acc map-key scope. The acc schema lives in the untouched meta face 0x1F as
//! a separate entry (`acc_schema`), serialized as `SchemaVocab` entries; the existing `schema`
//! entry stays the source for `CollectionSchema` and PLAN generation. Rows carry no schema bytes;
//! keys and slot/face layout are unchanged. The two document APIs are merged into one flat `Dict`.
//!
//! Module split: `types` is the okm-owned type extension (okm `FieldType`/`Variant` ↔ acc
//! `Spec::Bytes` cells and the acc schema projection); `codec` is the generic acc value/document
//! codec over okm's field-name vocabulary; `store` is the primary-entry storage wiring.
//! acc knows only its generic schema/value vocabulary, so acc and okm evolve independently.

pub mod access;
pub mod codec;
pub mod store;
pub mod types;

/// The meta-face entry holding the acc schema vocabulary (the meta face itself is unchanged).
pub const ACC_SCHEMA_META: &str = "acc_schema";
/// The schema-vocabulary scope and root id used by the row codec.
pub const ACC_SCHEMA_SCOPE: u64 = 1;
/// The reserved struct field that carries the dynamic half. A declared field with this name is
/// refused rather than silently colliding.
pub const DYNAMIC_FIELD: &str = "__okm_dynamic__";

pub use access::{read_declared_field, write_declared_field, write_declared_field_in_place};
pub use codec::{
    decode_document, decode_typed_payload, encode_document, encode_typed_payload,
};
pub use store::{
    V2Collection, get_document, get_store, init_store, primary_key, put_document, put_store,
};
pub use types::{AccSchema, install_schema, load_schema, schema_for};
