// Tests keep the vocabulary (a panicking test is a failing test with a stack
// trace); this file is its own crate, so `cfg(test)` does not reach it.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use okm_core::{DocumentEncode, KeyEncode, okm_value::Variant};
use okm_value::Dict;
use parquet_variant::VariantBuilder;

#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct UserKey {
    pub org_id: u32,
    pub user_id: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(UserKey)]
#[ok_ns(41)]
pub struct User {
    pub level: u32,
    pub name: String,
}

#[test]
fn variant_build_smoke() {
    // Build one Variant object from a Variant tree (the shape the
    // dynamic segment's frames decode to).
    let mut obj = Dict::new();
    obj.insert("score".into(), Variant::Uint(99));
    obj.insert(
        "tags".into(),
        Variant::Array(vec![Variant::Str("a".into()), Variant::Str("b".into())]),
    );
    obj.insert(
        "nested".into(),
        Variant::Map(Dict::from([
            ("x".into(), Variant::Int(-3)),
            ("flag".into(), Variant::Bool(true)),
        ])),
    );

    fn push<B: parquet_variant::VariantBuilderExt>(b: &mut B, v: &Variant) {
        use okm_core::acc::Value as AccValue;
        match v.as_acc() {
            AccValue::Null => b.append_null(),
            AccValue::Bool(x) => b.append_value(*x),
            AccValue::Uint(x) => b.append_value(*x as i64),
            AccValue::Int(x) => b.append_value(*x),
            AccValue::Float(x) => b.append_value(*x),
            AccValue::Str(sv) => b.append_value(sv.as_str()),
            AccValue::Bytes(bv) => b.append_value(bv.as_slice()),
            AccValue::List(items) => {
                // ListBuilder impls VariantBuilderExt — recurse directly.
                let mut lb = b.new_list();
                for it in items {
                    push(&mut lb, Variant::from_ref(it));
                }
                lb.finish();
            }
            AccValue::Map(_) => {
                // ObjectBuilder does NOT impl VariantBuilderExt — object
                // fields go through per-key sub-builders/field builders.
                let mut ob = b.new_object();
                if let Some(map) = v.as_map() {
                    push_obj(&mut ob, map);
                }
                ob.finish();
            }
        }
    }

    fn push_obj<S: parquet_variant::BuilderSpecificState>(
        ob: &mut parquet_variant::ObjectBuilder<'_, S>,
        map: &Dict,
    ) {
        use okm_core::acc::Value as AccValue;
        for (k, val) in map {
            match val.as_acc() {
                AccValue::Map(_) => {
                    let mut sub = ob.new_object(k);
                    if let Some(sub_map) = val.as_map() {
                        push_obj(&mut sub, sub_map);
                    }
                    sub.finish();
                }
                AccValue::List(items) => {
                    let mut sub = ob.new_list(k);
                    for it in items {
                        push(&mut sub, Variant::from_ref(it));
                    }
                    sub.finish();
                }
                _ => {
                    let mut fb = parquet_variant::ObjectFieldBuilder::new(k, ob);
                    push(&mut fb, val);
                }
            }
        }
    }
    let mut b = VariantBuilder::new();
    push(&mut b, &Variant::Map(obj));
    let (metadata, value) = b.finish();
    let variant = parquet_variant::Variant::try_new(&metadata, &value).unwrap();
    let o = variant.as_object().unwrap();
    assert_eq!(o.get("score"), Some(parquet_variant::Variant::Int64(99)));
    // Bind intermediates: as_object borrows the temporary Variant.
    let nested_v = o.get("nested").unwrap();
    let nested = nested_v.as_object().unwrap();
    assert_eq!(nested.get("x"), Some(parquet_variant::Variant::Int64(-3)));
    let tags_v = o.get("tags").unwrap();
    let tags = tags_v.as_list().unwrap();
    assert_eq!(tags.get(0), Some(parquet_variant::Variant::from("a")));
}
