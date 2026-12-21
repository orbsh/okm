//! Secondary indexes (access methods) and the [`Document`] payload contract.
//!
//! Index entry layout (ADR-0005/0006, ADR-0016): key
//! `[ns 2B][slot 2B][index fields BE][key prefix]`, value = the includes
//! segment (raw payload-field encodings, empty when no `includes`).
//!
//! - **Index fields** come from the document payload, encoded by name in the
//!   index's declared order — the sort key is payload data.
//! - **Key prefix** is the tail segment: the full primary-key encoding by
//!   default, or a declared declaration-order prefix of the key struct
//!   (`key(...)` clause). A truncated prefix makes the entry itself a list
//!   encoding: `fields(name) key(user_id)` over a `(user_id, timestamp)`
//!   table yields `[name][user_id]` — one prefix scan returns the user's
//!   whole list (friends, timeline) without going through the primary key.
//!   The tail is always decodable from the last bytes of the entry key.
//!
//! The primary table is slot 0x0000: `[ns 2B][0x0000][key]`, value = TLV
//! payload. Access methods live in their own counting family (`0x4nnn`, one
//! number per declaration in declaration order): the family number IS the
//! discriminator, so the counter never has to be read against a namespace
//! (ADR-0005, ADR-0030).

use crate::engine::storage::VirtualStorage;
use crate::model::key::{KeyEncode, PrefixKey};
use okm_value::Dict;

/// Slot type: either a **fixed face** (one byte, 0x00–0x1F — a family with a
/// single face and nothing to enumerate) or a **counting family** (two bytes:
/// the family number in the first byte's high nibble plus a 12-bit counter,
/// ADR-0030). Big-endian in the key, and the width follows from the value, so
/// a family-prefix scan is exact without consulting a table.
pub type Slot = u16;

/// Family numbers (the high nibble of a counting family's first byte): entry
/// kinds whose instances are enumerated. An enumeration, not a space
/// allocation.
///
/// The family space starts at `0x2`: `0x0` is the fixed band, and a family
/// `0x1` would encode as `0x10nn`–`0x1Fnn`, whose first byte is a FIXED FACE —
/// the two spaces would overlap on the delimiter byte itself.
///
/// The numbers below run in DECLARATION ORDER, upward from the bottom of the
/// family space: a family's number is its place in the layout, not a
/// compatibility artifact. A layout change is a per-table migration to a new
/// generation (ADR-0075), so a declaration's numbering is its own — there is no
/// older numbering within a generation to stay clear of.
pub mod segment {
    /// Declared vocabularies (ADR-0032), the label → id direction: the key is
    /// the label, the value the id. Counter = the vocabulary's own number
    /// (declaration order among the document's `Vocab<N>` fields) — ONE number
    /// per vocabulary, because the DIRECTION is the family.
    pub const VOCAB_LABEL: u16 = 0x2;
    /// Declared vocabularies, the id → label direction: same counter, other
    /// family. `vocab_faces(i)` pairs the two with the cursor below.
    pub const VOCAB_ID: u16 = 0x3;
    /// Declared indexes (declaration-order counter).
    pub const INDEX: u16 = 0x4;
    /// Declared reduces (independent declaration-order counter).
    pub const REDUCE: u16 = 0x5;
    /// Lead faces (ADR-0054): the entry's sort segment comes from the KEY's own encoding,
    /// so the face orders a collection by identity rather than by a payload copy of it.
    pub const LEAD: u16 = 0x6;
}

/// Lowest counting-family number. `0x0` is the fixed band and `0x1` would
/// collide with it on the delimiter byte, so the family space starts here.
pub const FAMILY_MIN: u16 = 0x2;

/// Assemble a counting family's slot from its family number and counter.
///
/// Both halves are CHECKED, because the slot's meaning is positional: the high
/// nibble is the family and the low 12 bits are the counter. Masking either
/// half would land the value on a legitimate-looking slot of ANOTHER kind —
/// `0x4FFF + 1 = 0x5001` is the reduce family — so an out-of-range number
/// silently becomes a different table's entry. Family `0x1` is refused for the
/// same reason: its first byte is `0x10`–`0x1F`, the fixed band's own numbers,
/// so the slot would decode as a face rather than as a member of a family.
/// A `const fn`, so a bad declaration-time constant fails at compile time and a
/// runtime caller gets the same refusal.
pub const fn slot(family: u16, counter: u16) -> Slot {
    assert!(
        family >= FAMILY_MIN && family <= crate::model::layout::SLOT_FAMILY_MAX,
        "slot family out of range: 0x2-0xF are the counting families — 0x0 is the fixed band and 0x1 would encode inside it",
    );
    assert!(
        counter <= crate::model::layout::SLOT_COUNTER_MAX,
        "slot counter out of range: the low 12 bits hold 0-4095, and a masked counter is another family member's slot",
    );
    (family << crate::model::layout::SLOT_COUNTER_BITS) | counter
}

/// Write a slot in its own width: one byte for a fixed face, two for a
/// counting family (ADR-0030). The panic arm is a layout error, not a
/// runtime risk: every slot comes from a constant or a declaration order.
pub fn write_slot(buf: &mut Vec<u8>, slot: Slot) {
    if slot <= FIXED_FACE_MAX {
        buf.push(slot as u8);
    } else {
        assert!(
            slot >= (FAMILY_MIN << crate::model::layout::SLOT_COUNTER_BITS),
            "slot 0x{slot:04X} is neither a fixed face (0x00-0x1F) nor a counting family (0x2000-0xFFFF): 0x0020-0x1FFF has no encoding"
        );
        buf.extend_from_slice(&slot.to_be_bytes());
    }
}

/// The byte width [`write_slot`] uses for this slot.
pub const fn slot_len(slot: Slot) -> usize {
    if slot <= FIXED_FACE_MAX { 1 } else { 2 }
}

/// The fixed faces and the widths they compose from live in ONE place:
/// [`crate::model::layout`] — review that file, not this one, for a number.
///
/// They are re-exported here because `Slot`, `write_slot` and the family bases
/// are this module's, and because every existing path
/// (`index::PRIMARY_SLOT`, `layout::CLUSTER_SLOT`, `layout::HANDLE_NODE_SLOT`)
/// should keep resolving to the same constant rather than to a copy.
pub use crate::model::layout::{
    CLUSTER_KIND_ID_SLOT, CLUSTER_KIND_NAME_SLOT, FIELD_VOCAB_ID_SLOT,
    FIELD_VOCAB_NAME_SLOT, FIXED_FACE_MAX, META_SLOT, NS_WIDTH, PREDICATE_VOCAB_ID_SLOT,
    PREDICATE_VOCAB_NAME_SLOT, PRIMARY_SLOT, U64_WIDTH,
};
/// Slot base available to `#[ok_index]` declaration-order allocation —
/// counters start at 1 (0 reserved), so 4095 declared indexes per collection.
pub const DECLARED_SLOT_BASE: Slot = slot(segment::INDEX, 1);
/// Slot base for `#[ok_reduce]` declarations — its own counter, 4095 per
/// collection.
pub const REDUCE_SLOT_BASE: Slot = slot(segment::REDUCE, 1);

/// First slot of the lead-face family (ADR-0054): declaration order, append-only.
pub const LEAD_SLOT_BASE: Slot = slot(segment::LEAD, 1);
/// Encoded form of a function-index result (ADR-0005, function-index
/// regime): what the declared function returns must land in the index
/// entry's computed-field segment in a well-defined sort order.
///
/// - `String` → raw UTF-8 bytes: sort order IS byte-wise lexicographic
///   (the text-first regime). No length prefix — a length prefix would
///   sort by length before bytes and destroy vocabulary order; exact
///   matching is resolved by the primary-key tail + fetch-back.
/// - Unsigned integers → big-endian bytes: sort order IS numeric order.
///
/// A function returning anything else fails to compile at the generated
/// `KvIndex` impl (the trait bound names this trait explicitly), and so does a
/// function that returns a single value rather than something iterable of it
/// (ADR-0055: `String` → `[String; 1]`, declared by the same contract that
/// carries a token stream).
pub trait IndexFuncResult {
    /// Append the index-segment encoding of this value.
    fn encode_index(&self, buf: &mut Vec<u8>);

    /// Byte width of that encoding, when this type can state it exactly.
    ///
    /// The multi-entry fan-out builds one segment buffer per produced value, so
    /// a stated width is the difference between one allocation and a growth
    /// ladder. `0` means "not stated" — the buffer simply grows, which is the
    /// right answer for a hand impl that would have to encode to find out.
    fn index_encoded_width(&self) -> usize {
        0
    }
}

impl IndexFuncResult for String {
    fn encode_index(&self, buf: &mut Vec<u8>) {
        buf.extend_from_slice(self.as_bytes());
    }

    fn index_encoded_width(&self) -> usize {
        self.len()
    }
}

macro_rules! index_func_uint {
    ($($t:ty),*) => {$(
        impl IndexFuncResult for $t {
            fn encode_index(&self, buf: &mut Vec<u8>) {
                buf.extend_from_slice(&self.to_be_bytes());
            }

            fn index_encoded_width(&self) -> usize {
                std::mem::size_of::<$t>()
            }
        }
    )*};
}

index_func_uint!(u8, u16, u32, u64);

/// A reference encodes exactly as the value does, so a function index can
/// iterate borrowed results — `row.tags.iter()` over a `Vec<String>` field —
/// instead of cloning into a temporary collection for the writer to walk.
impl<T: IndexFuncResult + ?Sized> IndexFuncResult for &T {
    fn encode_index(&self, buf: &mut Vec<u8>) {
        (**self).encode_index(buf);
    }

    fn index_encoded_width(&self) -> usize {
        (**self).index_encoded_width()
    }
}

/// The index segments one function-index invocation produces (ADR-0055).
///
/// The contract is `IntoIterator`, and it is the only contract: a single value
/// is declared as a one-element array (`[v]`), a multi-value result as a
/// `Vec`, a slice or any iterator of them — one form for the whole mechanism.
/// There is no adapter trait between the two shapes, so there is no second
/// impl arm to keep coherent with the first, and a caller-side result type
/// only has to iterate.
///
/// One buffer per produced value, sized from
/// [`index_encoded_width`](IndexFuncResult::index_encoded_width) when the value
/// type states it: a stated width is the difference between one allocation and
/// a growth ladder, once per entry. The iterator is consumed by the writer as
/// it goes, so a lazy source costs nothing beyond the entries it yields.
pub fn result_segments<V, I>(values: I) -> impl Iterator<Item = Vec<u8>>
where
    V: IndexFuncResult,
    I: IntoIterator<Item = V>,
{
    values.into_iter().map(|value| {
        let mut buf = Vec::with_capacity(value.index_encoded_width());
        value.encode_index(&mut buf);
        buf
    })
}

/// Value-side payload contract (ADR-0004/0006): a document = identity (its key)
/// plus payload fields, laid out as two segments back to back —
/// `[hot segment][cold segment]:
///
/// - **Hot segment**: fixed-width fields in declaration order, contiguous —
///   O(1) per-field offsets, no frame headers.
/// - **Cold segment**: variable-width fields (`String`, `VarInt`) as TLV —
///   one `[tag u8][len varint][value]` frame per field, `tag` = the
///   field's declaration index over ALL payload fields.
///
/// The payload carries no header: the boundary is the declaration's `HOT_WIDTH`, a
/// compile-time fact. The generation a value belongs to is the SEGMENT header's
/// statement (ADR-0042 as amended) — a log of another number is refused where it is
/// opened, never decoded as best it can. What a decoder still absorbs is absence in
/// the COLD half only: an absent cold frame takes its declared default
/// (`#[ok_default(expr)]`, else `Default::default()`), while an append to the hot
/// half moves the boundary and is a generation break.
///
/// Generated by `#[derive(DocumentEncode)]`; the declaration is the single
/// source for value encoding, index slots, and snapshot columns.
pub trait Document: Sized + Clone {
    /// Embedded (Ref/Refs) field dereference (ADR-0012 embedded milestone): after the
    /// parent payload decodes, fetch each `Unit` field's child document
    /// by its stored key and backfill `value`. Default no-op (no embedded
    /// fields). Derive-generated; failures leave `value: None`.
    fn __okm_embed_deref(&mut self, _store: &dyn VirtualStorage) -> crate::error::Result<()> {
        ::core::result::Result::Ok(())
    }
    /// Embedded-field (Ref/Refs) write entries: `(child pkey, child payload)` pairs
    /// for fields carrying `value: Some(_)`. Default empty.
    fn __okm_embed_entries(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        Vec::new()
    }
    /// Embedded-field (Ref/Refs) keys previously pointed at (from a decoded OLD
    /// document) — put's overwrite pass releases stale references.
    fn __okm_embed_keys(&self) -> Vec<Vec<u8>> {
        Vec::new()
    }
    /// Whether this table enters the changelog (`#[ok_uncaptured]` turns it off).
    ///
    /// Capture is whole-store by default, and it has to be: a restore missing one table is a
    /// service that will not start. The opt-out is therefore a declaration on the
    /// type — an audit trail, an activity log, a cache, something outside the state a
    /// restore needs — not an assembly-time list that can drift away from the tables
    /// it describes (ADR-0056 §2).
    const CAPTURED: bool = true;
    /// The table's NAME (`#[ok_name("...")]`), beside the ns it belongs to.
    /// The ns is the store's address; the name is the identity a table carries
    /// OUT of it — the export's catalog column and the import-side lookup.
    /// Empty = unnamed: an export refuses it rather than spelling the struct.
    const TABLE_NAME: &'static str = "";
    /// Field names whose export column is NULL (`#[ok_redact]`, ADR-0069 §4).
    ///
    /// A `Secret` field is NOT here by default: its stored bytes are the
    /// ciphertext, and exporting it is the useful default — the reader on the
    /// other side owns the key. Redaction is for a value that must not leave the
    /// store in any form, and it is declared per field rather than inferred,
    /// because a column that quietly disappears is harder to notice than a null.
    const REDACTED: &'static [&'static str] = &[];
    /// Whether this document declares any `Vocab<N>` field (ADR-0032). `put`
    /// reads it to choose between encoding the caller's document directly and
    /// taking a mutable copy for the intern step — tables without categorical
    /// values pay only the constant.
    const HAS_VOCAB: bool = false;
    /// Resolve every `Vocab<N>` field's label to its id in that FIELD's data
    /// vocabulary (ADR-0032), writing the vocabulary entries through `store`.
    /// Called by `put` before encoding — and by `save_with_prev_into` through
    /// `BatchStore`, so vocabulary growth, the row and its faces land in one
    /// batch. Default no-op (no categorical fields). Interning past 255 distinct
    /// labels in one field is a loud error, never a wrap.
    fn __okm_intern(
        &mut self,
        _vocabs: &mut Self::Vocabs,
        _store: &mut dyn VirtualStorage,
        _header: &[u8],
    ) -> crate::error::Result<()> {
        ::core::result::Result::Ok(())
    }
    /// Resolve every `Vocab<N>` field's decoded id back into its label
    /// (ADR-0032), so the document API and `to_map` see names. Called by the
    /// read path after `__okm_embed_deref`; default no-op (no categorical
    /// fields). A missing vocabulary entry leaves the value unresolved rather
    /// than inventing a name.
    fn __okm_deref_vocab(
        &mut self,
        _vocabs: &mut Self::Vocabs,
        _store: &dyn VirtualStorage,
    ) -> crate::error::Result<()> {
        ::core::result::Result::Ok(())
    }

    /// The caches this declaration's `Vocab<N>` fields are resolved through, one
    /// per field, owned by the collection's handle (ADR-0032): a label→id probe is
    /// paid once per handle, not once per document. The type is generated by the
    /// derive; a table with no categorical field uses `()` and carries no state.
    /// `pub` only because a public trait cannot name a private associated type.
    type Vocabs: crate::model::obj_vocab::VocabSet + ::core::default::Default;
    /// document -> map: every declared field lifted into a run-time
    /// Variant (ADR-0012 document-map bridge; derive-generated).
    fn to_map(&self) -> Dict;
    /// The row as one open value: [`to_map`](Self::to_map) wrapped in
    /// [`Variant::Map`](okm_value::Variant::Map).
    ///
    /// It is the row's own conversion, nothing more — a document assembled from
    /// both slots is a composition of two values
    /// ([`Variant::merged`](okm_value::Variant)), not a collection
    /// door. Defaulted rather than derive-generated, because a row IS a name
    /// map once it leaves its struct.
    fn to_value(&self) -> okm_value::Variant {
        okm_value::Variant::Map(self.to_map())
    }
    /// map -> document, fallibly: matched fields assigned from `Variant`.
    ///
    /// Two rules, and the difference is PRESENCE. An absent name takes its
    /// declared default (`#[ok_default]` / `Default`) — the append-only
    /// evolution rule, the same thing the payload decoder does with a field an
    /// older layout lacks. A name the map CARRIES with another kind, or a value
    /// that cannot be represented in the declared field, comes back as
    /// [`Error::KindMismatch`](crate::error::Error::KindMismatch) /
    /// [`Error::ValueOutOfRange`](crate::error::Error::ValueOutOfRange): the
    /// caller spelled a value, so defaulting or truncating it would write
    /// something they never asked for.
    fn try_from_map(map: &Dict) -> crate::error::Result<Self>
    where
        Self: Sized;
    /// Identity type this document hangs off (from `#[ok_ref(...)]`).
    type Key: KeyEncode;
    /// Layout identity of this declaration (`#[ok_layout(version)]`) — the number a
    /// SEGMENT header carries, not one a payload carries,
    /// default 1). Decode accepts `<= LAYOUT_VERSION`, rejects newer.
    const LAYOUT_VERSION: u8 = 1;
    /// Payload field name → width table, declaration order (snapshot columns).
    const PAYLOAD_FIELDS: &'static [(&'static str, usize)];
    /// Payload field descriptors, declaration order — single source shared
    /// with PAYLOAD_FIELDS plus the primitive kind (Arrow schema, column
    /// builders, snapshot tooling; ADR-0007).
    const FIELDS: &'static [crate::model::field::FieldDesc] = &[];
    /// Const-constructible field defaults, name-keyed (literal
    /// `#[ok_default]` only). Consumed by `CollectionSchema::of` to fill
    /// `FieldSchema::default` — the dynamic reader's version-migration
    /// data. Empty when no field declares a literal default.
    const DEFAULTS: &'static [(&'static str, crate::model::field::DefaultValueConst)] = &[];
    /// Per-field application contracts (`#[ok_len(N)]` on `Vector<T>`
    /// fields): `(field name, expected element count)`. Exported into
    /// `FieldSchema::expect_len` so the dynamic reader enforces the same
    /// check the Rust decoder generates. Default empty.
    const FIELD_CONTRACTS: &'static [(&'static str, usize)] = &[];
    /// Byte width of the hot segment at THIS schema version: the fixed-
    /// width fields in declaration order, concatenated. The decode-side
    /// split point of the two segments (hot walk ends, cold TLV walk
    /// begins). Empty hot segment = 0.
    const HOT_WIDTH: usize = 0;
    /// Merged v2 payload encoding: one acc document from the field map.
    fn encode_payload(&self) -> Vec<u8> {
        let schema = crate::schema::CollectionSchema::of::<Self::Key, Self>();
        let acc_schema = crate::v2::schema_for(&schema).expect("okm v2: schema projection");
        let mut vocab = acc::Vocab::from_names(
            acc::VocabId(crate::v2::ACC_SCHEMA_SCOPE + 1),
            Vec::<&'static str>::new(),
        )
        .expect("okm v2: empty vocabulary");
        crate::v2::encode_document(&schema, &acc_schema, &self.__okm_payload_map(), &mut vocab)
            .expect("okm v2: document encode")
    }
    /// Decode merged v2 payload.
    fn decode_payload(b: &[u8]) -> Self {
        let schema = crate::schema::CollectionSchema::of::<Self::Key, Self>();
        let acc_schema = crate::v2::schema_for(&schema).expect("okm v2: schema projection");
        let vocab = acc::Vocab::from_names(
            acc::VocabId(crate::v2::ACC_SCHEMA_SCOPE + 1),
            Vec::<&'static str>::new(),
        )
        .expect("okm v2: empty vocabulary");
        let mut map = crate::v2::decode_document(&schema, &acc_schema, b, &vocab)
            .expect("okm v2: document decode");
        for f in schema.hot_fields.iter().chain(schema.cold_fields.iter()) {
            let Some(value) = map.get_mut(&f.name) else { continue };
            match f.ty {
                crate::field::FieldType::Vocab(_) => {
                    if let okm_value::Variant::Bytes(raw) = value {
                        let id = raw.iter().fold(0u64, |acc, b| (acc << 8) | *b as u64);
                        *value = okm_value::Variant::U64(id);
                    }
                }
                crate::field::FieldType::U8
                | crate::field::FieldType::U16
                | crate::field::FieldType::U32
                | crate::field::FieldType::U64 => {
                    let as_u64 = match value {
                        okm_value::Variant::U8(x) => Some(*x as u64),
                        okm_value::Variant::U16(x) => Some(*x as u64),
                        okm_value::Variant::U32(x) => Some(*x as u64),
                        okm_value::Variant::U64(x) => Some(*x),
                        _ => None,
                    };
                    if let Some(x) = as_u64 {
                        *value = okm_value::Variant::U64(x);
                    }
                }
                _ => {}
            }
        }
        Self::try_from_map(&map).expect("okm v2: document from map")
    }
    /// Payload map: semantic map by default; declarations override categorical
    /// fields with their interned id so the wire encoder can see the id.
    fn __okm_payload_map(&self) -> Dict {
        self.to_map()
    }
    /// `(entry key, entry value)` pairs for the faces whose data comes from the
    /// KEY alone — lead faces (ADR-0054) — in slot order.
    ///
    /// Split out from [`Self::index_entries`] because it is the only way to
    /// rebuild those faces without a payload: a lead segment is already in the
    /// key, so a collection that declares no payload-derived face never has to
    /// decode a row to repair its faces. Empty for a document with no lead
    /// declaration (the default).
    fn key_entries(_key: &Self::Key, _ns: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
        Vec::new()
    }

    /// All declared access methods' `(entry key, entry value)` pairs for
    /// `key` + `document`, in slot order. Index entries depend on the payload
    /// (indexed and includes fields live there), so the document is required —
    /// put and delete are both document-shaped. Generated; lets Collection cover
    /// every declared index without a runtime registry (the declaration IS
    /// the registry).
    ///
    /// An implementation that also has lead faces starts from
    /// [`Self::key_entries`], so the payload-free half is written once.
    fn index_entries(key: &Self::Key, document: &Self, ns: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut out = crate::model::entries::Entries::new();
        Self::index_entries_into(key, document, ns, &mut out);
        out.collect()
    }

    /// The same entries, appended into the write's buffer: the form the write path calls.
    ///
    /// Generated, because only the declaration knows which faces exist. The default answers
    /// the payload-free half — a declaration with no `#[ok_index]` still has its lead faces.
    fn index_entries_into(
        key: &Self::Key,
        _document: &Self,
        ns: &[u8],
        out: &mut crate::model::entries::Entries,
    ) {
        for (k, v) in Self::key_entries(key, ns) {
            out.extend_pair(&k, &v);
        }
    }

    /// Cross-document reduce hook (see [`crate::model::reduce`]): apply this
    /// document to every declared `#[ok_reduce]` group. Default no-op —
    /// only documents with reduce declarations override it.
    fn __okm_apply_reduces<S: VirtualStorage>(
        _store: &mut S,
        _key: &Self::Key,
        _row: &Self,
        _ns: &[u8],
        _add: bool,
    ) -> crate::error::Result<()> {
        ::core::result::Result::Ok(())
    }

    /// Subscribe emit hook (see [`crate::subscribe`]): send this document's
    /// write-path event into its declared channel. Default no-op — only
    /// documents carrying `#[ok_subscribe]` override it. Best-effort by
    /// contract (try_send); never blocks or fails the write. `_epoch` is
    /// the emitting collection's monotonic write-batch counter.
    fn __okm_emit_event(_op: crate::subscribe::Op, _epoch: u64, _key: &Self::Key, _row: &Self) {}

    /// Assembly-point constructor: builds the document's `Collection` and ATTACHES it
    /// (ADR-0074 §1) — the store's meta row is written or checked before the caller sees a
    /// collection, so there is no assembled-but-unattached state to write through, and a
    /// refusal is an `Err` rather than a later surprise. The key type never appears at the
    /// call site — it is already pinned by `Self::Key`.
    fn open<S: VirtualStorage>(
        store: S,
    ) -> crate::error::Result<crate::model::document::Collection<S, Self::Key, Self>> {
        crate::model::document::Collection::open(store)
    }

    /// The structural faces this declaration owns (ADR-0048): every declared
    /// index with its slot, indexed fields, covered fields, function and
    /// `deprecated` state, in declaration order. Emitted by the derive from the
    /// same list that allocates the slots, so it cannot drift from them.
    ///
    /// Feeds [`Self::FACES`] and the schema export; a store whose faces were
    /// built for another declaration is told apart by that fingerprint, which is
    /// what `Collection::faces_status` answers.
    const INDEX_DECLS: &'static [crate::model::faces::IndexDecl] = &[];

    /// Fingerprint of [`Self::INDEX_DECLS`], computed at compile time.
    /// A hand-kept number would be a silent-error machine; this one moves
    /// whenever the declaration does.
    const FACES: [u8; crate::model::faces::FINGERPRINT_LEN] =
        crate::model::faces::fingerprint(Self::INDEX_DECLS);

    /// Slots reserved by `deprecated` index declarations (ADR-0005):
    /// entries under `[ns][slot]` for these slots are stale leftovers
    /// from before the declaration was deprecated — never written by the
    /// current code, cleared by `Collection::prune_deprecated_slots`. Default
    /// empty (no deprecated declarations).
    const DEPRECATED_SLOTS: &'static [Slot] = &[];

    /// The namespace prefix this document's collection lives under, encoded and
    /// ready to prepend (`[ns 2B]` big-endian). Declared via `#[ok_ns(N)]`
    /// on the document struct — the document is the collection's declaration point (its
    /// `#[ok_ref]` pins the key type, so `Collection<S, K, R>` is fully
    /// determined by the document), never hand-filled at the assembly site
    /// (ADR-0002: the ns vocabulary is code). A key type carries no ns of
    /// its own: the same key shape may legitimately serve several documents /
    /// tables, each with its own declared ns.
    ///
    /// There is no default and no "no ns" state: the derive refuses a document
    /// without `#[ok_ns]`, so every table has a place of its own in the key
    /// space, and the two constants below are always the ns of a real table.
    const NS_PREFIX: &'static [u8];

    /// The plan this declaration compiles to (ADR-0074 §3), in the table's own static:
    /// one `OnceLock` per declared table, filled the first time the table is opened and read
    /// by every store and every collection that shares the type afterwards.
    ///
    /// A `static`, not a cache keyed by type: Rust compiles a `static` in a generic scope
    /// ONCE, so the storage has to live where the declaration lives — the derive emits it
    /// beside the type, and this const is the pointer to it. That keeps the lookup at a
    /// constant address instead of a map probe, and it keeps the plan's lifetime the
    /// process's, which is exactly how long the declaration is true.
    const PLAN: &'static ::std::sync::OnceLock<crate::model::table_plan::TablePlan>;

    /// The same ns as a NUMBER: `NS_PREFIX` decoded. A reader that reasons
    /// about collections rather than keys uses this one — a graph's
    /// `#[ok_nodes]` lists document types and takes their ns from here, so a
    /// membership set can never disagree with the table's own `#[ok_ns]`. Both
    /// constants come from that one declaration.
    const NS: u16;

    /// The collection's partition id (ADR-0014 §5): `Some(N)` prepends a
    /// 2-byte escape segment `[0xFF][N]` before the ns header — physical
    /// partition routing (Fjall) and workload isolation in the key space.
    /// The 0xFF first byte is a reserved escape: legal ns headers
    /// (big-endian u16 constrained by the ns vocabulary) never start with
    /// it, so partitioned and unpartitioned keys are structurally disjoint
    /// — no numbering discipline needed. `None` (default) = no segment at
    /// all: zero key-encoding cost for tables without partition needs.
    /// The id is a compile-time constant on the type — decoding always
    /// knows the layout. Engines without partition semantics ignore the
    /// physical split; the key encoding is identical everywhere.
    /// Declared via `#[ok_partition(N)]`; bare `#[ok_partition]` /
    /// `#[ok_partition(0)]` are rejected by the derive.
    const PARTITION_ID: Option<u8> = None;
    /// Encoded partition segment, ready to prepend (`[0xFF][part 1B]`).
    /// Empty when `PARTITION_ID` is `None`. Consumed by
    /// `Collection::primary_key` / index entry assembly before the ns header.
    const PARTITION_PREFIX: &'static [u8] = &[];
}

/// One access method over a collection. Implemented by generated marker
/// structs (`#[derive(DocumentEncode)]` + `#[ok_index(...)]`); slots derive
/// from the collection's ns — indexes never take manual namespace IDs.
/// The decoded index-field segment of one entry — the sort segment, read back.
///
/// A `fields(...)` declaration gets a generated struct with one field per
/// declared name, typed exactly as in the row and decoded from the same raw
/// bytes the encoder wrote (fixed-width fields cut at their declared width, the
/// single variable-width field — always last — taking the remainder). A
/// `func(...)` declaration cannot describe its segment, because the segment is
/// the function's output and that type belongs to the function, so its decoded
/// form is [`RawFields`].
///
/// This exists because a scan hands back the primary key (the entry's tail), and
/// a caller joining on the column it scanned BY used to have to fetch the row or
/// declare `includes` just to read that column.
pub trait DecodeIndexFields: Sized {
    /// Decode one entry's field segment. The slice is exactly the segment: no
    /// header, no primary-key tail.
    fn decode_index_fields(segment: &[u8]) -> Self;
}

/// A segment its declaration does not describe (`func` index): the bytes as
/// written, for the caller to read as its own function's type.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct RawFields(pub Vec<u8>);

impl RawFields {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The segment as UTF-8, `None` when it is not (an integer function's
    /// big-endian bytes, for example).
    pub fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.0).ok()
    }
}

impl DecodeIndexFields for RawFields {
    fn decode_index_fields(segment: &[u8]) -> Self {
        RawFields(segment.to_vec())
    }
}

/// No field segment to speak of — the opt-out for a declaration that has
/// nothing to say about its segment.
impl DecodeIndexFields for () {
    fn decode_index_fields(_segment: &[u8]) -> Self {}
}

/// One index entry, read back without a fetch: the sort segment decoded
/// ([`KvIndex::Fields`]) and the key the entry's tail carries.
pub type IndexHit<I> = (<I as KvIndex>::Fields, PrefixKey<<I as KvIndex>::Key>);

/// The primary table as an access method: the one entry per row that every other
/// access method only points at (ADR-0083 §1).
///
/// A scan over an index answers a key and then reads the row back, and that
/// second read is what a 1 000-row page pays for: 2.07 ms on fjall and 1.39 ms
/// on redb, while the bare engines walk the same 1 000 entries WITH their values
/// in 448 and 183 µs. The primary's entries already hold the payload, so asking
/// for [`Row`](crate::model::parts::Row) through this type is a decode, not a
/// read.
///
/// Nothing is declared and nothing can be written through it: `encode_named`
/// ignores its arguments, `FIELDS` is empty, and `SLOT` is the primary's own
/// (0x0000) — a writer that reached this type would produce empty values, which
/// is why the write path never names it. It is a READ view of a layout that
/// already exists, so it costs no slot allocation and no schema entry.
///
/// ```ignore
/// t.scan::<Primary<Row>>(&[][..])
///     .parts::<(parts::Key, parts::Row)>()
/// ```
pub struct Primary<R>(std::marker::PhantomData<R>);

impl<R: Document> KvIndex for Primary<R> {
    type Key = R::Key;
    type Document = R;
    /// The primary entry has no field segment: the bytes between the slot and
    /// the key tail are nothing.
    type Fields = ();
    type Covered = ();
    const SLOT: Slot = PRIMARY_SLOT;
    const FIELDS: &'static [&'static str] = &[];
    const INCLUDES: &'static [&'static str] = &[];
    const KEY_PREFIX: &'static [&'static str] = &[];
    const CARRIES_ROW: bool = true;

    fn decode_covered(_b: &[u8]) {}

    fn encode_named(
        _key: &Self::Key,
        _document: &Self::Document,
        _names: &[&str],
        _buf: &mut Vec<u8>,
    ) {
    }
}

pub trait KvIndex {
    type Key: KeyEncode;
    /// The document type this access method reads its index fields from.
    type Document: Document<Key = Self::Key>;
    /// The field segment, decoded (see [`DecodeIndexFields`]). Every scan
    /// returns it beside the primary key: an entry is `[fields][key tail]`, and
    /// a caller that scanned by a column can read that column without a second
    /// read. A `func` index answers [`RawFields`].
    type Fields: DecodeIndexFields;
    /// Item-local slot, allocated by declaration order (index family,
    /// 0x4001, 0x4002, …; primary = 0x0000). 2 bytes in the entry header,
    /// big-endian (ADR-0016).
    const SLOT: Slot;
    /// Indexed payload fields, in sort order.
    const FIELDS: &'static [&'static str];
    /// Covering payload fields carried in the entry value (may be empty).
    /// `includes` makes the scan self-sufficient — a materialized view for
    /// high-fanout queries (ADR-0006), never a default optimization. They
    /// live in the value: they do not participate in the sort order.
    const INCLUDES: &'static [&'static str];
    /// Key fields forming the tail prefix — a declaration-order prefix of
    /// the key struct (empty = the full primary-key encoding).
    const KEY_PREFIX: &'static [&'static str];
    /// Function-index function path (ADR-0005, function-index regime);
    /// empty = plain field index. The generated impl calls this path with
    /// `&document` and encodes the result via `IndexFuncResult` (sort order =
    /// the result encoding's order). The query side calls the same path on
    /// its probe value — one declaration drives both encode and scan.
    const FUNC: &'static str = "";

    /// Whether an entry's VALUE is the row itself (ADR-0083 §1).
    ///
    /// False for every declared index: the value is the `includes` segment and
    /// the row sits behind a second read. True for exactly one access method per
    /// table — [`Primary`], whose entry is `[header][0x0000][key]` with the
    /// payload as its value. The `Row` part reads the flag and decodes what it
    /// already holds instead of fetching.
    const CARRIES_ROW: bool = false;

    /// Decode an entry's field segment into `Fields`. Spelled as a method on the
    /// access method so call sites read `I::decode_fields(..)`; the work is
    /// [`DecodeIndexFields`]'s.
    fn decode_fields(segment: &[u8]) -> Self::Fields {
        <Self::Fields as DecodeIndexFields>::decode_index_fields(segment)
    }

    /// Encode the named fields in `names` order. Generated impls source
    /// every name from the document payload; hand impls may read identity
    /// fields off `key` instead (the hook receives both).
    fn encode_named(key: &Self::Key, document: &Self::Document, names: &[&str], buf: &mut Vec<u8>);

    /// Encoded byte width of the named fields, without encoding them.
    ///
    /// The generated impls sum their fields' own width expressions, so the
    /// answer is EXACT, not a bound — but it is only reachable from inside the
    /// walk that owns the fields, which is why the trait takes a name list and
    /// not a document. `None` = this declaration cannot answer (a `func`
    /// index's segment is the function's output, and a hand impl says nothing),
    /// and the caller lets the buffer grow instead.
    fn encoded_width(
        _key: &Self::Key,
        _document: &Self::Document,
        _names: &[&str],
    ) -> Option<usize> {
        None
    }

    /// Encoded index-field segment (the sort key, after the header).
    fn fields_bytes(key: &Self::Key, document: &Self::Document) -> Vec<u8> {
        let mut buf = match Self::encoded_width(key, document, Self::FIELDS) {
            Some(w) => Vec::with_capacity(w),
            None => Vec::new(),
        };
        Self::encode_named(key, document, Self::FIELDS, &mut buf);
        buf
    }

    /// Byte width of the key-prefix tail segment.
    fn key_prefix_width() -> usize {
        if Self::KEY_PREFIX.is_empty() {
            Self::Key::KEY_LEN
        } else {
            Self::Key::prefix_width(Self::KEY_PREFIX)
        }
    }

    /// Encoded key-prefix tail segment (full key encoding when
    /// `KEY_PREFIX` is empty).
    fn key_prefix_bytes(key: &Self::Key) -> Vec<u8> {
        let mut buf = Vec::with_capacity(Self::key_prefix_width());
        Self::write_key_prefix(key, &mut buf);
        buf
    }

    /// Append the key-prefix tail segment to `buf`.
    ///
    /// The writing form is the primitive; [`key_prefix_bytes`] is the
    /// convenience over it. Every real caller already owns a buffer sized for
    /// this segment — an entry key is `[ns][slot][fields][key prefix]`, and the
    /// fan-out appends the same tail to one entry per produced value — so
    /// returning a Vec cost an allocation and a copy per entry for bytes that
    /// land in the next buffer verbatim.
    fn write_key_prefix(key: &Self::Key, buf: &mut Vec<u8>) {
        if Self::KEY_PREFIX.is_empty() {
            key.encode_into(buf);
        } else {
            key.encode_prefix_named(buf, Self::KEY_PREFIX);
        }
    }

    /// Full entry key: `[ns 2B][slot][index fields][key prefix]` — an access
    /// method's slot names a counting family, so it is two bytes here
    /// (ADR-0030); the collection's ns allocation is untouched by how many
    /// indexes exist (ADR-0005).
    ///
    /// Written straight into one buffer: the field segment and the key prefix
    /// are appended where they end up, so nothing is encoded into a temporary
    /// Vec and copied.
    fn entry_key(ns_prefix: &[u8], key: &Self::Key, document: &Self::Document) -> Vec<u8> {
        let width = Self::encoded_width(key, document, Self::FIELDS);
        Self::entry_key_with(ns_prefix, key, width, |buf| {
            Self::encode_named(key, document, Self::FIELDS, buf)
        })
    }

    /// [`Self::entry_key`], written into a buffer the caller owns — the entry-blob form. The
    /// bytes are identical; only where they live differs.
    fn entry_key_into(
        ns_prefix: &[u8],
        key: &Self::Key,
        document: &Self::Document,
        buf: &mut Vec<u8>,
    ) {
        if let Some(width) = Self::encoded_width(key, document, Self::FIELDS) {
            buf.reserve(width + ns_prefix.len() + slot_len(Self::SLOT) + Self::key_prefix_width());
        }
        buf.extend_from_slice(ns_prefix);
        write_slot(buf, Self::SLOT);
        Self::encode_named(key, document, Self::FIELDS, buf);
        Self::write_key_prefix(key, buf);
    }

    /// Entry-key ASSEMBLY: header, then a segment the caller writes, then the
    /// key-prefix tail. The one place the byte order lives — [`Self::entry_key`]
    /// and the document-free path both come through here, so a face cannot
    /// produce two different entry shapes depending on how it was built.
    ///
    /// `segment_width` is the caller's `encoded_width` when it has one (exact
    /// capacity, no regrowth); `write_segment` fills the segment. Splitting it
    /// this way keeps the payload path free of an intermediate buffer: the
    /// segment is encoded straight into the entry.
    fn entry_key_with(
        ns_prefix: &[u8],
        key: &Self::Key,
        segment_width: Option<usize>,
        write_segment: impl FnOnce(&mut Vec<u8>),
    ) -> Vec<u8> {
        let mut buf = Vec::with_capacity(
            ns_prefix.len()
                + slot_len(Self::SLOT)
                + segment_width.unwrap_or(0)
                + Self::key_prefix_width(),
        );
        buf.extend_from_slice(ns_prefix);
        write_slot(&mut buf, Self::SLOT);
        write_segment(&mut buf);
        Self::write_key_prefix(key, &mut buf);
        buf
    }

    /// Entry value: the includes segment (raw payload-field encodings,
    /// concatenation in `INCLUDES` order; empty when no includes).
    fn entry_value(key: &Self::Key, document: &Self::Document) -> Vec<u8> {
        let mut buf = match Self::encoded_width(key, document, Self::INCLUDES) {
            Some(w) if !Self::INCLUDES.is_empty() => Vec::with_capacity(w),
            _ => Vec::new(),
        };
        Self::entry_value_into(key, document, &mut buf);
        buf
    }

    /// [`Self::entry_value`], written into a buffer the caller owns.
    fn entry_value_into(key: &Self::Key, document: &Self::Document, buf: &mut Vec<u8>) {
        if Self::INCLUDES.is_empty() {
            return;
        }
        if let Some(width) = Self::encoded_width(key, document, Self::INCLUDES) {
            buf.reserve(width);
        }
        Self::encode_named(key, document, Self::INCLUDES, buf);
    }

    /// Decoded form of [`entry_value`](Self::entry_value): the covered
    /// payload fields, in `INCLUDES` order, as a generated struct
    /// (`__OkmCovered_{Row}_{index}`). `()` when the declaration covers
    /// nothing — an index without `includes` has an empty value segment, so
    /// there is nothing to decode and a scan over it is a key scan.
    type Covered;

    /// Decode one entry's includes segment (the entry VALUE) into
    /// [`Covered`](Self::Covered) — the read half of `includes`, and the only
    /// door that answers without the primary table.
    ///
    /// The segment is a bare concatenation of payload-field encodings: no
    /// tags, no length prefixes, located by width alone — fixed-width fields
    /// cut at their declared width, a trailing variable-width field takes the
    /// remainder (the same order rule `FIELDS` follows, enforced at
    /// declaration time). `b` must be exactly one entry value: a short head or
    /// leftover bytes is a layout error and panics (never caller input).
    fn decode_covered(b: &[u8]) -> Self::Covered;

    /// All entries this access method produces for one document: plain and
    /// single-value function indexes yield one `(key, value)` pair;
    /// multi-value function indexes yield one pair per produced value —
    /// the write side (`Collection::put` / `purge` via `index_entries`) just
    /// iterates. Each entry shares the same includes value.
    ///
    /// Partial indexes (`where(path)` declaration clause) short-circuit
    /// here: `admits` is consulted once per document, before any entry is
    /// built. Nothing else in the write path can create an entry, so the
    /// filter is complete by construction.
    fn entry_pairs(
        ns_prefix: &[u8],
        key: &Self::Key,
        document: &Self::Document,
    ) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut out = crate::model::entries::Entries::new();
        Self::entry_pairs_into(ns_prefix, key, document, &mut out);
        out.collect()
    }

    /// The same entries, appended into the write's buffer instead of returned as owned pairs
    /// (ADR-0074 §3): one allocation per WRITE, not two per entry.
    ///
    /// This is the form the write path uses; [`Self::entry_pairs`] is the wrapper for callers
    /// that want the pairs as values. A `func` index overrides this one, because only the
    /// declaration knows whether it fans out.
    fn entry_pairs_into(
        ns_prefix: &[u8],
        key: &Self::Key,
        document: &Self::Document,
        out: &mut crate::model::entries::Entries,
    ) {
        if !Self::admits(document) {
            return;
        }
        out.push(
            |buf| Self::entry_key_into(ns_prefix, key, document, buf),
            |buf| Self::entry_value_into(key, document, buf),
        );
    }

    /// `(entry key, entry value)` pairs for a face whose segment is a function
    /// of the KEY alone — a lead face (ADR-0054).
    ///
    /// Empty by default, and that is the honest answer: a payload index has no
    /// entry without its document, and its `admits` predicate may read the
    /// payload too. Overriding this is a claim that the face is derivable from
    /// identity, which is exactly what makes it rebuildable without a decode.
    fn entry_pairs_key_only(_ns_prefix: &[u8], _key: &Self::Key) -> Vec<(Vec<u8>, Vec<u8>)> {
        Vec::new()
    }

    /// Partial-index predicate — the `where(path)` clause of an
    /// `#[ok_index]` declaration. `false` = this document contributes NO
    /// entries to this access method (Postgres-style partial index).
    /// Default `true`: a full index.
    ///
    /// Evaluated once per document per generation pass, by `entry_pairs`
    /// — the single place entries are produced for put, delete AND
    /// save_into. Removal therefore regenerates exactly the write set as
    /// long as the predicate is pure: a predicate reading a clock or
    /// external state makes delete compute a different set and leaves
    /// dangling entries (same purity contract as a `func` path).
    ///
    /// Scans never consult it — a partial index is simply sparser. A scan
    /// over one is complete only for queries whose condition implies the
    /// predicate; nothing enforces that, the declaration states which rows
    /// are in the index and the caller owns the query.
    fn admits(_document: &Self::Document) -> bool {
        true
    }

    /// Scan prefix for a leftmost-prefix match over the index fields:
    /// header + the caller-side encoding of the leading index fields
    /// (e.g. `7u32.to_be_bytes()` for a u32 field; empty slice = whole
    /// index). Must not exceed the index-field segment width.
    fn entry_prefix(ns_prefix: &[u8], encoded: &[u8]) -> Vec<u8> {
        let mut buf = Vec::with_capacity(ns_prefix.len() + slot_len(Self::SLOT) + encoded.len());
        buf.extend_from_slice(ns_prefix);
        write_slot(&mut buf, Self::SLOT);
        buf.extend_from_slice(encoded);
        buf
    }
}

/// Leftmost-prefix scan over an index: returns each entry's decoded key
/// prefix. The key prefix is the tail segment of the entry key, so it is
/// recovered from the last `key_prefix_width()` bytes — full key when
/// `KEY_PREFIX` is empty, truncated identity otherwise (trailing fields
/// are zero-filled, use only the prefix fields).
///
/// Prefix semantics: the probe is a byte prefix, so a stored value that
/// EXTENDS it matches (`"alpha"` probes `"alpha"` and `"alphabet"`). One
/// family is not a match and is dropped: a probe that ran past the
/// entry's field segment and was satisfied by primary-key TAIL bytes
/// (stored `"ad"` + tail `0x31…` matching the probe `"ad1"` — values mix
/// letters and digits, so this data is legal). The field segment is
/// bounded by the tail's known width, so the test is one length compare:
/// a remainder shorter than the tail means the stored value is shorter
/// than the probe and cannot start with it.
pub fn scan_index<S: VirtualStorage, I: KvIndex>(
    store: &S,
    ns_prefix: &[u8],
    encoded: &[u8],
) -> crate::error::Result<Vec<IndexHit<I>>> {
    scan_index_filtered::<S, I>(store, ns_prefix, encoded, false)
}

/// Equality scan over an index: only entries whose field segment is
/// EXACTLY the probe — the probe consumes the whole segment, so nothing
/// of it is carried by the tail. This is exact matching without reading
/// the row: a stored value longer than the probe matches a prefix scan
/// but not this one, and the tail-spill case is excluded by the same
/// length test. The probe must name EVERY field of the index's data
/// segment (a partial probe describes a group — use [`scan_index`]).
pub fn scan_index_exact<S: VirtualStorage, I: KvIndex>(
    store: &S,
    ns_prefix: &[u8],
    encoded: &[u8],
) -> crate::error::Result<Vec<IndexHit<I>>> {
    scan_index_filtered::<S, I>(store, ns_prefix, encoded, true)
}

/// One entry as bytes, split at its own boundaries: the field segment the entry
/// is ordered by, the key tail it carries, and the value.
///
/// This is the undecoded form every scan verb reads through — which part of it a
/// caller wants (`Fields`, `Key`, `Row`, `Include`) is [`Parts`](crate::model::parts::Parts),
/// decided at the call site, not here.
pub struct RawHit {
    pub segment: Vec<u8>,
    pub tail: Vec<u8>,
    pub value: Vec<u8>,
}

/// The entries behind an index probe, undecoded and unfetched.
///
/// `exact` is the segment rule: a prefix probe matches a stored segment that
/// EXTENDS it, an exact probe wants the segment to be the probe and nothing more.
/// Both drop the tail-spill case the same way — an entry whose remaining bytes are
/// shorter than the tail width had its probe satisfied by primary-key bytes.
pub fn scan_raw<S: VirtualStorage + ?Sized, I: KvIndex>(
    store: &S,
    ns_prefix: &[u8],
    encoded: &[u8],
    exact: bool,
) -> crate::error::Result<Vec<RawHit>> {
    let prefix = I::entry_prefix(ns_prefix, encoded);
    // Where the field segment starts: after the ns header and the slot (the slot
    // is one byte for a fixed face and two for a counting family, so it is
    // measured, not assumed).
    let seg_start = prefix.len() - encoded.len();
    let taken = I::key_prefix_width();
    let end = crate::engine::storage::prefix_end(&prefix);
    let mut out = Vec::new();
    for item in store.scan_range(&prefix, end.as_deref()) {
        let (full, value) = item?;
        if full.len() < seg_start + taken {
            continue;
        }
        let segment_len = full.len() - seg_start - taken;
        let matched = if exact {
            segment_len == encoded.len()
        } else {
            segment_len >= encoded.len()
        };
        if !matched {
            continue;
        }
        out.push(RawHit {
            segment: full[seg_start..full.len() - taken].to_vec(),
            tail: full[full.len() - taken..].to_vec(),
            value,
        });
    }
    Ok(out)
}

fn scan_index_filtered<S: VirtualStorage, I: KvIndex>(
    store: &S,
    ns_prefix: &[u8],
    encoded: &[u8],
    exact: bool,
) -> crate::error::Result<Vec<IndexHit<I>>> {
    Ok(scan_raw::<S, I>(store, ns_prefix, encoded, exact)?
        .into_iter()
        .map(|raw| {
            let taken = raw.tail.len();
            let decoded = if taken == I::Key::KEY_LEN {
                I::Key::decode(&raw.tail)
            } else {
                let mut buf = vec![0u8; I::Key::KEY_LEN];
                buf[..taken].copy_from_slice(&raw.tail);
                I::Key::decode(&buf)
            };
            (I::decode_fields(&raw.segment), PrefixKey { decoded, taken })
        })
        .collect())
}
