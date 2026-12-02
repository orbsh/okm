//! Steel VM end-to-end: register the okm functions, run a scheme program
//! that parses the schema, encodes a payload, decodes it back, and checks
//! the values — mirroring the PyO3 verify.py round trip.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use okm_core::{schema::CollectionSchema, Document, DocumentEncode, KeyEncode};
use steel::steel_vm::engine::Engine;

#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct UserKey {
    pub org_id: u32,
    pub user_id: u64,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(UserKey)]
#[ok_ns(41)]
#[ok_layout(version = 3)]
pub struct UserV3 {
    pub level: u32,
    pub score: u16,
    pub name: String,
    #[ok_default(3)]
    pub tier: u8,
    #[ok_default("eu".to_string())]
    pub region: String,
}

/// The codec's schema handles live in the process, keyed by schema TEXT: the
/// same declaration parses to the same handle, so a script that re-evaluates
/// its declarations does not grow the map, and a VM built on one thread can use
/// a handle another thread created.
#[test]
fn the_same_schema_text_answers_the_same_handle() {
    let schema = CollectionSchema::of::<UserKey, UserV3>();
    let schema_json = serde_json::to_string(&schema).unwrap();
    let escaped = schema_json.replace('"', "\\\"");
    let program = format!(
        r#"
(define a (okm-schema-from-json! "{escaped}"))
(define b (okm-schema-from-json! "{escaped}"))
(list a b (= a b) (okm-schema-version! a))
"#
    );

    let mut vm = Engine::new();
    okm_steel::register(&mut vm);
    let out = vm.run(program).expect("the schema handles");
    let Some(steel::SteelVal::ListV(items)) = out.last() else {
        panic!("expected a list, got {:?}", out.last());
    };
    let items: Vec<steel::SteelVal> = items.iter().cloned().collect();
    assert_eq!(items[0], items[1], "one handle per schema text");
    assert!(
        matches!(items[2], steel::SteelVal::BoolV(true)),
        "`=` agrees: {items:?}"
    );

    // And a handle made on THIS thread answers on another: the registry is not
    // thread-local, which is the whole reason it moved out of `thread_local!`.
    let elsewhere = {
        let id = match items[0] {
            steel::SteelVal::IntV(id) => id,
            ref other => panic!("expected an integer handle, got {other:?}"),
        };
        std::thread::spawn(move || okm_steel::schema_version_of(id))
            .join()
            .expect("the worker thread")
    };
    assert_eq!(elsewhere, Some(3), "the declaration's layout version");
}

#[test]
fn steel_vm_roundtrip() {
    let schema = CollectionSchema::of::<UserKey, UserV3>();
    let schema_json = serde_json::to_string(&schema).unwrap();
    let row = UserV3 {
        level: 9,
        score: 500,
        name: "alice".into(),
        tier: 2,
        region: "us".into(),
    };
    let key = UserKey {
        org_id: 1,
        user_id: 2,
    };
    let payload_hex: String = row
        .encode_payload()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let key_hex: String = key.encode().iter().map(|b| format!("{b:02x}")).collect();

    let mut vm = Engine::new();
    okm_steel::register(&mut vm);

    let program = format!(
        r#"
(define (chunks n s) (if (<= (string-length s) n) (list s) (cons (substring s 0 n) (chunks n (substring s n (string-length s))))))
(define schema (okm-schema-from-json! "{schema_json}"))
(assert! (= (okm-schema-version! schema) 3))
;; Rust wrote; Steel reads.
(define payload (list->vector (map (lambda (h) (string->number h 16)) (chunks 2 "{payload_hex}"))))
(define key (list->vector (map (lambda (h) (string->number h 16)) (chunks 2 "{key_hex}"))))
(define vals (okm-decode-payload! schema payload))
(assert! (= (hash-ref vals "level") 9))
(assert! (= (hash-ref vals "score") 500))
(assert! (= (hash-ref vals "tier") 2))
(assert! (string=? (hash-ref vals "name") "alice"))
(assert! (string=? (hash-ref vals "region") "us"))
;; Steel writes; byte equality with the Rust derive.
(define enc (okm-encode-payload! schema (hash "level" 9 "score" 500 "name" "alice" "tier" 2 "region" "us")))
(assert! (equal? (vector->list enc) (vector->list payload)))
(define enc-key (okm-encode-key! schema (hash "org_id" 1 "user_id" 2)))
(assert! (equal? (vector->list enc-key) (vector->list key)))
'done
"#,
        schema_json = schema_json.replace('"', "\\\""),
        payload_hex = payload_hex,
        key_hex = key_hex,
    );

    let result = vm.run(program).expect("steel program failed");
    assert!(
        result
            .last()
            .map(|v| matches!(v, steel::SteelVal::SymbolV(s) if s.as_str() == "done"))
            .unwrap_or(false),
        "program did not complete: {result:?}"
    );
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(UserKey)]
#[ok_ns(42)]
pub struct WideRow {
    pub big: u64,
}

/// Steel's integers are `isize`, and a `u64` above that used to decode through
/// `as isize` — answering a NEGATIVE number under the field's name. The encode
/// side range-checks; the decode side now refuses, so the script gets an error
/// instead of a wrong value.
#[test]
fn a_u64_past_isize_is_refused_not_wrapped() {
    let schema = CollectionSchema::of::<UserKey, WideRow>();
    let schema_json = serde_json::to_string(&schema).unwrap();
    let row = WideRow { big: u64::MAX };
    let payload_hex: String = row
        .encode_payload()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    let mut vm = Engine::new();
    okm_steel::register(&mut vm);
    let program = format!(
        r#"
(define (chunks n s) (if (<= (string-length s) n) (list s) (cons (substring s 0 n) (chunks n (substring s n (string-length s))))))
(define schema (okm-schema-from-json! "{schema_json}"))
(define payload (list->vector (map (lambda (h) (string->number h 16)) (chunks 2 "{payload_hex}"))))
(okm-decode-payload! schema payload)
"#,
        schema_json = schema_json.replace('"', "\\\""),
        payload_hex = payload_hex,
    );
    let Err(err) = vm.run(program) else {
        panic!("a u64 past isize must not decode into steel");
    };
    assert!(
        format!("{err:?}").contains("isize"),
        "the error names the reason: {err:?}"
    );
}
