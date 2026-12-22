//! `okm-value`: the schema-free value vocabulary and the name-id cache behind the
//! field vocabulary. Value bytes are acc v10 documents; this crate no longer owns
//! a value codec.

// Tests keep the vocabulary: a panicking test is a failing test with a stack
// trace. This line is per-crate because `[lints]` is per-package and covers every
// target, with no way to scope a lint to lib/bins — the manifest cannot express
// `cfg(test)`.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unwrap_in_result,
        clippy::panic_in_result_fn
    )
)]

pub mod time;
pub mod value;
pub mod varint;
pub mod vocab;


pub use time::{Micros, Millis, Nanos, Precision, Second, Times, Unit};
pub use value::{CodecError, Dict, ObjValueType, Variant, dyn_kind, vocab_id_from_u64};
pub use vocab::{Id, Names, Vocabulary};
