//! The schema-free value vocabulary (`Variant`, `Dict`) shared by the document
//! surface and the graph/cluster open maps.
//!
//! The tree IS acc's tree (`acc::Value`), wrapped in a local newtype so this
//! crate owns the serde/display/binding impls (ADR-0011: one value model on the
//! wire and in the store). A wrapped value converts to and from `acc::Value` by
//! move — the storage codec hands it to acc without rebuilding a tree.
//!
//! Field ids remain okm's field-name vocabulary ids, mapped to acc's boundary
//! map-key scope at encode/decode time.

use acc::Value as AccValue;
use indexmap::IndexMap;

/// The value a document holds: one tree for both halves of the crate (ADR-0056 §8),
/// literally acc's schema-free value (`Null`/`Bool`/`Int`/`Uint`/`Float`/`Str`/`Bytes`/
/// `List`/`Map`) behind a local newtype.
///
/// The wrapper exists because the serde and binding impls belong to this crate
/// (orphan rules keep them off `acc::Value` directly), not because the representation
/// differs: `#[repr(transparent)]` means `&Variant` and `&acc::Value` are the same bits.
#[repr(transparent)]
#[derive(Clone, Debug)]
pub struct Variant(AccValue);

impl Variant {
    /// Signed integer.
    #[allow(non_snake_case)]
    pub fn Int(v: i64) -> Self {
        Self(AccValue::Int(v))
    }

    /// Unsigned integer.
    #[allow(non_snake_case)]
    pub fn Uint(v: u64) -> Self {
        Self(AccValue::Uint(v))
    }

    /// IEEE 754 float.
    #[allow(non_snake_case)]
    pub fn F64(v: f64) -> Self {
        Self(AccValue::Float(v))
    }

    /// UTF-8 text.
    #[allow(non_snake_case)]
    pub fn Str(v: String) -> Self {
        Self(AccValue::Str(v))
    }

    /// Raw bytes.
    #[allow(non_snake_case)]
    pub fn Bytes(v: Vec<u8>) -> Self {
        Self(AccValue::Bytes(v))
    }

    /// Boolean.
    #[allow(non_snake_case)]
    pub fn Bool(v: bool) -> Self {
        Self(AccValue::Bool(v))
    }

    /// Nothing stored; presence itself is the information.
    #[allow(non_upper_case_globals)]
    pub const Null: Variant = Variant(AccValue::Null);

    /// Ordered list.
    #[allow(non_snake_case)]
    pub fn Array(items: Vec<Variant>) -> Self {
        Self(AccValue::List(items.into_iter().map(|v| v.0).collect()))
    }

    /// Nested object.
    #[allow(non_snake_case)]
    pub fn Map(map: Dict) -> Self {
        Self(map.into_acc())
    }

    /// The acc value this wrapper holds, borrowed.
    pub fn as_acc(&self) -> &AccValue {
        &self.0
    }

    /// The acc value this wrapper holds, by move.
    pub fn into_acc(self) -> AccValue {
        self.0
    }

    /// Wrap an acc value without copying it.
    pub fn from_acc(value: AccValue) -> Self {
        Self(value)
    }

    /// A reference to an acc value as a wrapper reference (`#[repr(transparent)]`).
    pub fn from_ref(value: &AccValue) -> &Variant {
        // SAFETY: `Variant` is `#[repr(transparent)]` over `AccValue`.
        unsafe { &*(value as *const AccValue as *const Variant) }
    }

    /// A mutable reference to an acc value as a wrapper reference.
    pub(crate) fn from_mut_ref(value: &mut AccValue) -> &mut Variant {
        // SAFETY: `Variant` is `#[repr(transparent)]` over `AccValue`.
        unsafe { &mut *(value as *mut AccValue as *mut Variant) }
    }

    /// The nested map when this value is one.
    pub fn as_map(&self) -> Option<&Dict> {
        match &self.0 {
            AccValue::Map(_) => Some(Dict::from_ref_acc(&self.0)),
            _ => None,
        }
    }

    /// Object merge: the composition rule for a document assembled from two
    /// halves (a decoded row and a dynamic segment).
    ///
    /// - two `Map`s merge NAME BY NAME: a name both sides carry recurses, a
    ///   name only the right side carries is added, a name only the left side
    ///   carries keeps its value;
    /// - anything else REPLACES the left side outright. An `Array` is a VALUE,
    ///   not a list of names, so it is replaced rather than concatenated; a
    ///   scalar cannot carry names at all, so the right side wins.
    ///
    /// `merge` is left-biased in the absence of a name: the left side is the
    /// document, the right side is what is laid over it.
    pub fn merge(&mut self, other: Variant) {
        merge_acc(&mut self.0, other.0);
    }

    /// [`merge`](Self::merge), owning the receiver: `a.merged(b)` is `b` laid
    /// over `a`.
    pub fn merged(mut self, other: Variant) -> Variant {
        self.merge(other);
        self
    }
}

fn merge_acc(left: &mut AccValue, right: AccValue) {
    match (left, right) {
        (AccValue::Map(left), AccValue::Map(right)) => {
            for (name, value) in right {
                if let Some(pos) = left.iter().position(|(seen, _)| seen == &name) {
                    merge_acc(&mut left[pos].1, value);
                } else {
                    left.push((name, value));
                }
            }
        }
        (slot, other) => *slot = other,
    }
}

impl From<AccValue> for Variant {
    fn from(value: AccValue) -> Self {
        Self(value)
    }
}

impl From<Variant> for AccValue {
    fn from(value: Variant) -> Self {
        value.0
    }
}

/// Equality that ignores map order at every depth (the document model's rule:
/// insertion order is provenance, not identity).
fn acc_eq(left: &AccValue, right: &AccValue) -> bool {
    match (left, right) {
        (AccValue::Null, AccValue::Null) => true,
        (AccValue::Bool(a), AccValue::Bool(b)) => a == b,
        (AccValue::Int(a), AccValue::Int(b)) => a == b,
        (AccValue::Uint(a), AccValue::Uint(b)) => a == b,
        (AccValue::Float(a), AccValue::Float(b)) => a == b,
        (AccValue::Str(a), AccValue::Str(b)) => a == b,
        (AccValue::Bytes(a), AccValue::Bytes(b)) => a == b,
        (AccValue::List(a), AccValue::List(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| acc_eq(x, y))
        }
        (AccValue::Map(a), AccValue::Map(b)) => {
            a.len() == b.len()
                && a.iter().all(|(name, value)| {
                    b.iter()
                        .find(|(other, _)| other == name)
                        .is_some_and(|(_, other)| acc_eq(value, other))
                })
        }
        _ => false,
    }
}

impl PartialEq for Variant {
    fn eq(&self, other: &Self) -> bool {
        acc_eq(&self.0, &other.0)
    }
}

/// The object a document holds: an insertion-ordered name → value map.
///
/// It is the acc map (`Vec<(String, Value)>`) behind a wrapper, so wrapping or
/// unwrapping a `Variant::Map` is a move, never a tree rebuild. Its names iterate
/// in INSERTION order, equality ignores order, and it is deliberately NOT a
/// `Deref` (no backing container leaks into a caller's signature).
#[repr(transparent)]
#[derive(Clone, Debug)]
pub struct Dict(AccValue);

impl Dict {
    /// No names.
    pub fn new() -> Self {
        Self(AccValue::Map(Vec::new()))
    }

    /// No names, with room for `capacity` of them.
    pub fn with_capacity(capacity: usize) -> Self {
        Self(AccValue::Map(Vec::with_capacity(capacity)))
    }

    fn pairs(&self) -> &[(String, AccValue)] {
        match &self.0 {
            AccValue::Map(pairs) => pairs,
            _ => &[],
        }
    }

    fn pairs_mut(&mut self) -> &mut Vec<(String, AccValue)> {
        if !matches!(&self.0, AccValue::Map(_)) {
            self.0 = AccValue::Map(Vec::new());
        }
        match &mut self.0 {
            AccValue::Map(pairs) => pairs,
            _ => unreachable!("a Dict always holds a map"),
        }
    }

    /// Number of names.
    pub fn len(&self) -> usize {
        self.pairs().len()
    }

    /// No names at all.
    pub fn is_empty(&self) -> bool {
        self.pairs().is_empty()
    }

    /// Put `value` under `name`, answering the value it displaced.
    ///
    /// A new name lands LAST; an overwrite keeps the name's place.
    pub fn insert(&mut self, name: String, value: Variant) -> Option<Variant> {
        match self.pairs_mut().iter().position(|(seen, _)| seen == &name) {
            Some(pos) => {
                let old = std::mem::replace(&mut self.pairs_mut()[pos].1, value.into_acc());
                Some(Variant(old))
            }
            None => {
                self.pairs_mut().push((name, value.into_acc()));
                None
            }
        }
    }

    /// The value stored under `name`.
    pub fn get(&self, name: &str) -> Option<&Variant> {
        self.pairs()
            .iter()
            .find(|(seen, _)| seen == name)
            .map(|(_, value)| Variant::from_ref(value))
    }

    /// The value stored under `name`, for in-place edit.
    pub fn get_mut(&mut self, name: &str) -> Option<&mut Variant> {
        let pos = self.pairs().iter().position(|(seen, _)| seen == name)?;
        self.pairs_mut()
            .get_mut(pos)
            .map(|(_, value)| Variant::from_mut_ref(value))
    }

    /// Whether `name` is present.
    pub fn contains_key(&self, name: &str) -> bool {
        self.pairs().iter().any(|(seen, _)| seen == name)
    }

    /// Remove `name`, answering the value it carried; later names keep their order.
    pub fn remove(&mut self, name: &str) -> Option<Variant> {
        let pos = self.pairs().iter().position(|(seen, _)| seen == name)?;
        Some(Variant::from_acc(self.pairs_mut().remove(pos).1))
    }

    /// Names and values in INSERTION order.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &Variant)> {
        self.pairs()
            .iter()
            .map(|(name, value)| (name, Variant::from_ref(value)))
    }

    /// Names in INSERTION order.
    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.pairs().iter().map(|(name, _)| name)
    }

    /// The acc value this map is, borrowed (the storage codec hands this straight to acc).
    pub fn as_acc(&self) -> &AccValue {
        &self.0
    }

    /// The acc value this map is, by move.
    pub fn into_acc(self) -> AccValue {
        self.0
    }

    /// Take an acc value as a map; `None` when it is not one.
    pub fn from_acc(value: AccValue) -> Option<Self> {
        match value {
            AccValue::Map(_) => Some(Self(value)),
            _ => None,
        }
    }

    /// A reference to an acc map value as a `Dict` reference (`#[repr(transparent)]`).
    pub(crate) fn from_ref_acc(value: &AccValue) -> &Dict {
        // SAFETY: `Dict` is `#[repr(transparent)]` over `AccValue`.
        unsafe { &*(value as *const AccValue as *const Dict) }
    }
}

impl Default for Dict {
    fn default() -> Self {
        Self::new()
    }
}

impl PartialEq for Dict {
    fn eq(&self, other: &Self) -> bool {
        acc_eq(&self.0, &other.0)
    }
}

impl From<IndexMap<String, Variant>> for Dict {
    fn from(map: IndexMap<String, Variant>) -> Self {
        let mut dict = Self::with_capacity(map.len());
        for (name, value) in map {
            dict.insert(name, value);
        }
        dict
    }
}

impl FromIterator<(String, Variant)> for Dict {
    fn from_iter<I: IntoIterator<Item = (String, Variant)>>(iter: I) -> Self {
        let mut dict = Self::new();
        for (name, value) in iter {
            dict.insert(name, value);
        }
        dict
    }
}

impl Extend<(String, Variant)> for Dict {
    fn extend<I: IntoIterator<Item = (String, Variant)>>(&mut self, iter: I) {
        for (name, value) in iter {
            self.insert(name, value);
        }
    }
}

impl<const N: usize> From<[(String, Variant); N]> for Dict {
    fn from(pairs: [(String, Variant); N]) -> Self {
        let mut dict = Self::with_capacity(N);
        for (name, value) in pairs {
            dict.insert(name, value);
        }
        dict
    }
}

/// Owned iteration over a `Dict`'s names in insertion order.
pub struct DictIntoIter(std::vec::IntoIter<(String, AccValue)>);

impl Iterator for DictIntoIter {
    type Item = (String, Variant);

    fn next(&mut self) -> Option<Self::Item> {
        self.0
            .next()
            .map(|(name, value)| (name, Variant::from_acc(value)))
    }
}

impl DoubleEndedIterator for DictIntoIter {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.0
            .next_back()
            .map(|(name, value)| (name, Variant::from_acc(value)))
    }
}

impl IntoIterator for Dict {
    type Item = (String, Variant);
    type IntoIter = DictIntoIter;

    fn into_iter(self) -> Self::IntoIter {
        match self.0 {
            AccValue::Map(pairs) => DictIntoIter(pairs.into_iter()),
            _ => DictIntoIter(Vec::new().into_iter()),
        }
    }
}

/// Borrowed iteration over a `Dict`'s names in insertion order.
pub struct DictIter<'a>(std::slice::Iter<'a, (String, AccValue)>);

impl<'a> Iterator for DictIter<'a> {
    type Item = (&'a String, &'a Variant);

    fn next(&mut self) -> Option<Self::Item> {
        self.0
            .next()
            .map(|(name, value)| (name, Variant::from_ref(value)))
    }
}

impl<'a> IntoIterator for &'a Dict {
    type Item = (&'a String, &'a Variant);
    type IntoIter = DictIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        let pairs = match &self.0 {
            AccValue::Map(pairs) => pairs.as_slice(),
            _ => &[],
        };
        DictIter(pairs.iter())
    }
}

/// The empty document — a `Map` with no names, not `Null`.
///
/// It exists so a half that is ABSENT contributes nothing when a document is
/// composed (`row.map(to_value).unwrap_or_default().merged(segment
/// .unwrap_or_default())`): the identity of [`Variant::merge`] is "no
/// names", which is an empty object. `Null` would not do — it replaces the left
/// side, which is a documented value, not an absence marker.
impl Default for Variant {
    fn default() -> Self {
        Variant::Map(Dict::new())
    }
}

/// Codec errors: schema/value mismatches, out-of-range values, truncated bytes.
/// Codec mistakes are normal input — errors, never panics (ADR-0037).
///
/// It lives here, beside the value vocabulary, because every producer of it is a
/// walk over [`Variant`]: the decoder, the encoder, the payload planner and
/// the column builder.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CodecError {
    /// Field present in the value tree but absent from the schema.
    UnknownField(String),
    /// Schema field missing from the value tree.
    MissingField(String),
    /// Value variant does not match the field's declared kind.
    TypeMismatch {
        field: String,
        expected: &'static str,
    },
    /// Encoded bytes shorter than the schema requires.
    Truncated {
        field: String,
        needed: usize,
        got: usize,
    },
    /// Invalid UTF-8 in a Str field.
    InvalidUtf8(String),
    /// A cold payload field carries no TLV tag. The schema is caller-supplied
    /// (it round-trips through JSON), so this is input, not an invariant — and an
    /// untagged cold frame would encode to a payload the reader cannot walk back.
    ColdFieldWithoutTag(String),
    /// A column could not be built (the arrow-level assembly, not the codec):
    /// carries its own text because there is no single field to point at.
    Column { what: String },
}

impl std::fmt::Display for CodecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CodecError::UnknownField(n) => write!(f, "unknown field `{n}` (not in schema)"),
            CodecError::MissingField(n) => write!(f, "missing field `{n}`"),
            CodecError::TypeMismatch { field, expected } => {
                write!(f, "field `{field}`: expected {expected}")
            }
            CodecError::Truncated { field, needed, got } => {
                write!(
                    f,
                    "field `{field}` truncated: need {needed} bytes, got {got}"
                )
            }
            CodecError::InvalidUtf8(n) => write!(f, "field `{n}`: invalid UTF-8"),
            CodecError::ColdFieldWithoutTag(n) => write!(
                f,
                "cold field `{n}` carries no tag (the schema's cold fields are ordered TLV frames)"
            ),
            CodecError::Column { what } => write!(f, "column: {what}"),
        }
    }
}

impl std::error::Error for CodecError {}

/// The kind's NAME — the bridge's vocabulary for its own refusals
/// (`from_map` says what it got, not what it wanted).
pub fn dyn_kind(v: &Variant) -> &'static str {
    match v.as_acc() {
        AccValue::Int(_) => "Int",
        AccValue::Uint(_) => "Uint",
        AccValue::Float(_) => "F64",
        AccValue::Str(_) => "Str",
        AccValue::Bytes(_) => "Bytes",
        AccValue::Bool(_) => "Bool",
        AccValue::Null => "Null",
        AccValue::List(_) => "Array",
        AccValue::Map(_) => "Map",
    }
}

/// Narrow a `u64` id back into a vocabulary's declared width, `None` when it
/// does not fit. Used by `from_map` for the unresolved form `to_map` emits (an
/// id without its label): a silent truncation would point at another label's
/// id, which is the one thing an id must never do.
pub fn vocab_id_from_u64<N: crate::Id>(v: u64) -> Option<N> {
    let w = <N as crate::Id>::WIDTH;
    let mut img = [0u8; 16];
    img[16 - 8..].copy_from_slice(&v.to_be_bytes());
    // Everything left of the width must be zero, otherwise the value does not
    // fit — the same check a big-endian narrowing would do.
    if img[..16 - w].iter().any(|b| *b != 0) {
        return None;
    }
    <N as crate::Id>::from_be(&img[16 - w..])
}

#[cfg(feature = "serde")]
mod serde_impls {
    //! The value form's serde bridge (feature `schema-serde`), for consumers
    //! that cross a boundary in another representation — the packet a memory
    //! consumer renders for a model, an MQ payload, a binding's argument.
    //!
    //! This is `Serialize`/`Deserialize`, NOT `to_json`: the format is the
    //! caller's choice (JSON, CBOR, …), and the storage encoding is
    //! untouched — acc owns the storage bytes. The impl is the adapter at the
    //! edge, so a consumer stops hand-writing a `match` per direction.
    //!
    //! `Deserialize` uses `deserialize_any`, so it needs a SELF-DESCRIBING
    //! format (JSON, CBOR, MessagePack — not bincode). Two asymmetries no
    //! self-describing text format can avoid, and neither loses data the
    //! storage path keeps:
    //! - `UInt` and a non-negative `Int` are one number in JSON: a `UInt`
    //!   round-trips, a positive `Int` comes back as `UInt`.
    //! - `Bytes` has no JSON spelling: it serializes as an array of numbers
    //!   there (CBOR keeps a byte string), so it does not round-trip through
    //!   JSON as `Bytes`.
    //!
    //! Object keys must be strings on the way in: a `Map` is name-keyed.

    use super::{Dict, Variant};
    use acc::Value as AccValue;
    use serde::de::{MapAccess, SeqAccess, Visitor};
    use serde::ser::{SerializeMap, SerializeSeq};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::fmt;

    impl Serialize for Variant {
        fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            match self.as_acc() {
                AccValue::Uint(v) => s.serialize_u64(*v),
                AccValue::Int(v) => s.serialize_i64(*v),
                AccValue::Float(v) => s.serialize_f64(*v),
                AccValue::Str(v) => s.serialize_str(v),
                AccValue::Bytes(v) => s.serialize_bytes(v),
                AccValue::Bool(v) => s.serialize_bool(*v),
                AccValue::Null => s.serialize_unit(),
                AccValue::List(items) => {
                    let mut seq = s.serialize_seq(Some(items.len()))?;
                    for item in items {
                        seq.serialize_element(Variant::from_ref(item))?;
                    }
                    seq.end()
                }
                AccValue::Map(pairs) => {
                    let mut m = s.serialize_map(Some(pairs.len()))?;
                    for (name, value) in pairs {
                        m.serialize_entry(name, Variant::from_ref(value))?;
                    }
                    m.end()
                }
            }
        }
    }

    impl<'de> Deserialize<'de> for Variant {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct ValueVisitor;

            impl<'de> Visitor<'de> for ValueVisitor {
                type Value = Variant;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str(
                        "a dynamic value (null, bool, integer, float, string, bytes, array, or object)",
                    )
                }

                fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                    Ok(Variant::Bool(v))
                }

                fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                    Ok(Variant::Int(v))
                }

                fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                    Ok(Variant::Uint(v))
                }

                fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                    Ok(Variant::F64(v))
                }

                fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                    Ok(Variant::Str(v.to_owned()))
                }

                fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                    Ok(Variant::Str(v))
                }

                fn visit_bytes<E>(self, v: &[u8]) -> Result<Self::Value, E> {
                    Ok(Variant::Bytes(v.to_vec()))
                }

                fn visit_byte_buf<E>(self, v: Vec<u8>) -> Result<Self::Value, E> {
                    Ok(Variant::Bytes(v))
                }

                fn visit_unit<E>(self) -> Result<Self::Value, E> {
                    Ok(Variant::Null)
                }

                fn visit_none<E>(self) -> Result<Self::Value, E> {
                    Ok(Variant::Null)
                }

                fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
                    Variant::deserialize(d)
                }

                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    let mut items = Vec::new();
                    while let Some(item) = seq.next_element::<Variant>()? {
                        items.push(item);
                    }
                    Ok(Variant::Array(items))
                }

                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let mut out = Dict::new();
                    while let Some((name, value)) = map.next_entry::<String, Variant>()? {
                        out.insert(name, value);
                    }
                    Ok(Variant::Map(out))
                }
            }

            d.deserialize_any(ValueVisitor)
        }
    }
}

#[cfg(all(test, feature = "serde"))]
mod serde_tests {
    use super::{Dict, Variant};

    fn round_trip(value: &Variant) -> Variant {
        let text = serde_json::to_string(value).expect("serializes");
        serde_json::from_str(&text).expect("deserializes")
    }

    #[test]
    fn every_scalar_round_trips_through_json() {
        let cases = [
            Variant::Uint(0),
            Variant::Uint(u64::MAX),
            Variant::Int(-7),
            Variant::F64(3.25),
            Variant::Str("你好".into()),
            Variant::Bool(true),
            Variant::Null,
        ];
        for case in cases {
            assert_eq!(round_trip(&case), case, "case {case:?}");
        }
    }

    #[test]
    fn composites_round_trip_and_names_survive() {
        // The shape k10r hands to a model: a record with a nested object,
        // an array of mixed values, and duplicate-free names.
        let value = Variant::Map(Dict::from([
            ("name".to_string(), Variant::Str("alpha".into())),
            (
                "props".to_string(),
                Variant::Map(Dict::from([
                    ("vcs".to_string(), Variant::Str("gitea".into())),
                    ("stars".to_string(), Variant::Uint(7)),
                ])),
            ),
            (
                "mixed".to_string(),
                Variant::Array(vec![
                    Variant::Uint(1),
                    Variant::Str("x".into()),
                    Variant::Null,
                    Variant::Array(vec![Variant::Bool(false)]),
                ]),
            ),
        ]));
        assert_eq!(round_trip(&value), value);
        // The JSON text is the obvious one — a consumer can read it as is.
        assert_eq!(
            serde_json::to_string(&Variant::Map(Dict::from([("a".into(), Variant::Uint(1))])))
                .unwrap(),
            r#"{"a":1}"#
        );
    }

    /// The documented asymmetry: bytes have no JSON spelling, so they ride as
    /// a number array there and come back as an `Array` — the storage path
    /// (nTLV) is what keeps them `Bytes`.
    #[test]
    fn bytes_degrade_to_a_number_array_in_json_and_that_is_documented() {
        let bytes = Variant::Bytes(vec![0, 1, 255]);
        let text = serde_json::to_string(&bytes).unwrap();
        assert_eq!(text, "[0,1,255]");
        assert_eq!(
            serde_json::from_str::<Variant>(&text).unwrap(),
            Variant::Array(vec![Variant::Uint(0), Variant::Uint(1), Variant::Uint(255)])
        );
    }

    /// A non-negative `Int` comes back as `UInt` — the other documented
    /// collapse (JSON has one number type).
    #[test]
    fn a_non_negative_int_reads_back_as_uint() {
        let text = serde_json::to_string(&Variant::Int(5)).unwrap();
        assert_eq!(text, "5");
        assert_eq!(
            serde_json::from_str::<Variant>(&text).unwrap(),
            Variant::Uint(5)
        );
        // Negative stays `Int`.
        assert_eq!(round_trip(&Variant::Int(-5)), Variant::Int(-5));
    }

    /// A non-string key cannot become a `Map` name: the deserializer refuses
    /// rather than stringifying it.
    #[test]
    fn a_non_string_object_key_is_refused() {
        assert!(serde_json::from_str::<Variant>(r#"{1: "x"}"#).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn objects_merge_name_by_name_and_nested_objects_recurse() {
        let left = Variant::Map(Dict::from([
            ("a".to_string(), Variant::Uint(1)),
            (
                "inner".to_string(),
                Variant::Map(Dict::from([
                    ("x".to_string(), Variant::Str("kept".into())),
                    ("y".to_string(), Variant::Null),
                ])),
            ),
        ]));
        let right = Variant::Map(Dict::from([
            ("b".to_string(), Variant::Bool(true)),
            (
                "inner".to_string(),
                Variant::Map(Dict::from([("y".to_string(), Variant::Uint(9))])),
            ),
        ]));
        let got = left.merged(right);
        assert_eq!(
            got,
            Variant::Map(Dict::from([
                ("a".to_string(), Variant::Uint(1)),
                ("b".to_string(), Variant::Bool(true)),
                (
                    "inner".to_string(),
                    Variant::Map(Dict::from([
                        ("x".to_string(), Variant::Str("kept".into())),
                        ("y".to_string(), Variant::Uint(9)),
                    ]))
                ),
            ]))
        );
    }

    #[test]
    fn an_array_replaces_instead_of_appending() {
        let left = Variant::Map(Dict::from([(
            "tags".to_string(),
            Variant::Array(vec![Variant::Str("a".into())]),
        )]));
        let right = Variant::Map(Dict::from([(
            "tags".to_string(),
            Variant::Array(vec![Variant::Str("b".into())]),
        )]));
        assert_eq!(left.merged(right.clone()), right);
    }

    #[test]
    fn a_scalar_replaces_the_left_side() {
        // The right side is what the caller spelled; a scalar cannot carry
        // names, so there is nothing to merge into.
        assert_eq!(
            Variant::Uint(1).merged(Variant::Str("x".into())),
            Variant::Str("x".into())
        );
        assert_eq!(
            Variant::Map(Dict::new()).merged(Variant::Null),
            Variant::Null
        );
    }

    #[test]
    fn the_empty_object_is_the_merge_identity() {
        // An absent half contributes nothing: `unwrap_or_default()` on either
        // side of the composition leaves the other side untouched.
        let doc = Variant::Map(Dict::from([("a".to_string(), Variant::Uint(1))]));
        assert_eq!(doc.clone().merged(Variant::default()), doc);
        assert_eq!(
            Variant::default().merged(doc.clone()),
            doc,
            "an absent row contributes no names"
        );
    }
}

/// Value types of the dynamic segment. One byte per frame header.
///
/// Integers: signless framing — the caller's Rust type decides width;
/// the wire stores the value big-endian and the reader casts. `Array`
/// is a count-prefixed list of self-describing frames (each element
/// re-carries its type); nested objects use `Obj` with the same
/// reserved contract (added when nesting ships — the variant exists so
/// stored data can already carry the tag).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ObjValueType {
    /// Unsigned integer, big-endian, width implied by the frame length.
    UInt = 0,
    /// IEEE 754 f64, 8 bytes.
    F64 = 1,
    /// UTF-8 string, `len` bytes.
    Str = 2,
    /// Raw bytes, `len` bytes.
    Bytes = 3,
    /// One byte: 0 = false, non-zero = true.
    Bool = 4,
    /// Zero-length frame (len must be 0).
    Null = 5,
    /// Array: `len` counts the ELEMENT count prefix (u32 BE) plus the
    /// concatenated self-describing element frames.
    Array = 6,
    /// Nested object (reserved for the nesting milestone — frames carry
    /// the same shape as the top-level dynamic segment).
    Obj = 7,
    /// Signed integer, big-endian two's complement, width implied by the
    /// frame length (sign-extended on read).
    Int = 8,
}

impl ObjValueType {
    /// Wire byte → type. Unknown tags are normal input for a dynamic
    /// reader (a newer writer stored something it cannot see) — return
    /// `None`, never panic.
    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            0 => Some(Self::UInt),
            1 => Some(Self::F64),
            2 => Some(Self::Str),
            3 => Some(Self::Bytes),
            4 => Some(Self::Bool),
            5 => Some(Self::Null),
            6 => Some(Self::Array),
            7 => Some(Self::Obj),
            8 => Some(Self::Int),
            _ => None,
        }
    }

    pub fn to_byte(self) -> u8 {
        self as u8
    }
}

#[cfg(test)]
mod tag_tests {
    use super::*;

    #[test]
    fn tags_round_trip_and_unknown_is_none() {
        for b in 0u8..=8 {
            let t = ObjValueType::from_byte(b).expect("0-8 are defined");
            assert_eq!(t.to_byte(), b);
        }
        assert_eq!(ObjValueType::from_byte(9), None);
        assert_eq!(ObjValueType::from_byte(0xFF), None);
    }

    #[test]
    fn tags_are_stable_contract() {
        // Explicit byte values, hex-locked: stored frames reference these
        // forever (append-only, never renumber).
        assert_eq!(ObjValueType::UInt.to_byte(), 0);
        assert_eq!(ObjValueType::F64.to_byte(), 1);
        assert_eq!(ObjValueType::Str.to_byte(), 2);
        assert_eq!(ObjValueType::Bytes.to_byte(), 3);
        assert_eq!(ObjValueType::Bool.to_byte(), 4);
        assert_eq!(ObjValueType::Null.to_byte(), 5);
        assert_eq!(ObjValueType::Array.to_byte(), 6);
        assert_eq!(ObjValueType::Obj.to_byte(), 7);
        assert_eq!(ObjValueType::Int.to_byte(), 8);
    }
}
