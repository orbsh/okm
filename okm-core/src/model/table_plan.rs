//! What a declaration compiles to on the write path (ADR-0074 §3).
//!
//! Attach answers three questions once — what a key of this table starts with, which slots the
//! log carries, and what the declaration numbered them — and hands the answer to the log as a
//! value. The log then indexes a table instead of re-deriving the answer from bytes, which is
//! what keeps the cost of a commit independent of how many tables a store holds.
//!
//! It is a VALUE, not a cache: everything a plan holds is known once the declaration is — the
//! header is the ns with the layout generation's bit, the slot numbers are the declaration's,
//! and the capture rule is arithmetic over them. So there is no build step of its own and no
//! second copy to drift out of step. The typed path reaches the value through the `static` the
//! derive emits per ns (`__OKM_NS_{ns}_ENTRY: OnceLock<TablePlan>`, ADR-0079 §2), filled once
//! from the declaration; [`TablePlan::compile`] is the same value for a declaration that
//! arrived as bytes — the dynamic path, a reader with no type to ask.

use crate::model::index::Slot;
use crate::model::schema::{CollectionSchema, SlotMap};

/// Slots `0x0000..=0x00FF` fit the bitmap — every fixed face, and every standard family.
const BITMAP_SLOTS: usize = 256;

#[derive(Clone, Copy, Debug)]
pub struct TablePlan {
    /// The key prefix every write of this table shares (the ns, two bytes).
    header: &'static [u8],
    /// One bit per slot, low slot in the low bit: set = the log carries that slot.
    sides: [u64; BITMAP_SLOTS / 64],
    /// The declaration's slot numbers, for what the bitmap cannot hold (extended faces).
    slots: SlotMap,
}

/// The address for a handle that is being DECLARED: the schema's own ns when it names one,
/// otherwise the caller's bytes, and in both cases the generation bit when there is a
/// generation to place (ADR-0075 §2).
///
/// The fallback exists because not every dynamic schema comes from a declaration: a caller
/// assembling one inline names its ns as an argument, and a schema with no ns has no
/// generation to be the current one.
pub fn address_for(schema: &CollectionSchema, ns: u16) -> Vec<u8> {
    if schema.ns_prefix.len() == 2 {
        address_of(schema)
    } else {
        ns.to_be_bytes().to_vec()
    }
}

/// Where a schema's table lives: its ns bytes with the layout generation's bit (ADR-0075 §2).
///
/// One function, because three places ask — the plan, a dynamic constructor, and a dynamic
/// reader — and every one of them has to answer the same bytes or they address different tables.
pub fn address_of(schema: &CollectionSchema) -> Vec<u8> {
    let mut ns = schema.ns_prefix.clone();
    if let Some(first) = ns.first_mut() {
        *first = (*first & 0x7F) | ((schema.layout_version & 1) << 7);
    }
    ns
}

/// The ns a BOUNDARY is given is a table's IDENTITY; the reference it must build is the
/// ADDRESS (ADR-0075 §2).
///
/// A boundary that holds declarations — a script's binding — can answer instead of guessing:
/// one claim means that schema's address, two claims mean two live generations and no way to
/// tell which one the caller meant, and no claim means nothing registered can say where the
/// rows are, so the ns is left alone. An ns that already carries the generation bit is an
/// address and is never touched; that is what lets a caller that knows the address be exact.
///
/// The claims are `(declaration name, address)` pairs, name only for the refusal's message.
pub fn resolve_identity(ns: u16, claims: &[(String, u16)]) -> Result<u16, String> {
    use crate::model::document::IDENTITY_MASK;
    if ns & !IDENTITY_MASK != 0 {
        return Ok(ns);
    }
    let mut found: Vec<&(String, u16)> = claims
        .iter()
        .filter(|(_, address)| address & IDENTITY_MASK == ns)
        .collect();
    found.dedup_by_key(|(_, address)| *address);
    match found.as_slice() {
        [] => Ok(ns),
        [only] => Ok(only.1),
        many => Err(format!(
            "ns {ns} is claimed by {} declarations ({}); two generations are live, so the caller \
             cannot say which one it means — name the address itself",
            many.len(),
            many.iter()
                .map(|(name, address)| format!("`{name}` at 0x{address:04X}"))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

impl TablePlan {
    /// Compile a declaration at compile time — the constructor `Document::PLAN` uses.
    ///
    /// No sweep over 0..=255 is needed, because within that range the rule's answer is a
    /// NAMED slot every time: the two truth families (`slot >> 12`) live at 4096 and up, and
    /// [`Self::carries`] asks the rule above the bitmap. The two answers therefore agree by
    /// construction rather than by discipline.
    pub const fn of(header: &'static [u8], slots: SlotMap) -> Self {
        let mut sides = [0u64; BITMAP_SLOTS / 64];
        let named: [Slot; 14] = [
            slots.primary,
            slots.dynamic,
            slots.field_vocab_id,
            slots.field_vocab_name,
            slots.predicate_vocab_id,
            slots.predicate_vocab_name,
            crate::model::index::CLUSTER_KIND_ID_SLOT,
            crate::model::index::CLUSTER_KIND_NAME_SLOT,
            crate::model::layout::CLUSTER_SLOT,
            crate::model::layout::EDGE_MEMBER_SLOT,
            crate::model::layout::EDGE_OUT_SLOT,
            crate::model::layout::HANDLE_NODE_SLOT,
            crate::model::layout::NODE_MEMBER_SLOT,
            // The per-kind cluster-id high water: Truth, because a deleted
            // cluster's id must never be reissued and no row states it after the
            // delete (ADR-0066 §4).
            crate::model::layout::CLUSTER_CURSOR_SLOT,
        ];
        let mut i = 0;
        while i < named.len() {
            let slot = named[i] as usize;
            if slot < BITMAP_SLOTS {
                sides[slot / 64] |= 1 << (slot % 64);
            }
            i += 1;
        }
        Self {
            header,
            sides,
            slots,
        }
    }

    /// The same value for a declaration that arrived as bytes — the dynamic path, where there
    /// is no type to ask and no const to point at.
    ///
    /// The header is the ns (two bytes) and it is leaked: a plan is `'static` by construction,
    /// and a schema read back from a store is declared once and used for the life of the
    /// process. Two bytes per distinct declaration is the whole price of keeping the static
    /// form's shape instead of a lifetime parameter on every table.
    pub fn compile(schema: &CollectionSchema) -> Self {
        let header: &'static [u8] = Box::leak(address_of(schema).into_boxed_slice());
        Self::of(header, schema.slots)
    }

    /// The key prefix a write of this table carries.
    pub fn header(&self) -> &'static [u8] {
        self.header
    }

    /// Does the log carry this slot? One test and one shift for a fixed face; the rule again
    /// only for the extended faces the bitmap has no room for.
    pub fn carries(&self, slot: Slot) -> bool {
        let index = slot as usize;
        if index < BITMAP_SLOTS {
            return self.sides[index / 64] & (1 << (index % 64)) != 0;
        }
        crate::changelog::side_of(&self.slots, slot) == crate::changelog::Side::Truth
    }

    /// Does this log carry this key? The slot is read out of the bytes — the one field the key
    /// carries positionally — and the answer comes from the compiled table.
    pub fn carries_key(&self, key: &[u8]) -> bool {
        let Some(rest) = key.strip_prefix(self.header) else {
            // Another table's key in a cross-collection batch: not ours to write.
            return false;
        };
        let Some(&first) = rest.first() else {
            return false;
        };
        let (slot, width) = if first <= crate::model::layout::FIXED_FACE_MAX as u8 {
            (Slot::from(first), 1usize)
        } else {
            let Some(&second) = rest.get(1) else {
                return false;
            };
            (u16::from_be_bytes([first, second]), 2usize)
        };
        if rest.len() == width {
            // A face's bare prefix is a singleton (a vocabulary's allocation cursor, the
            // table's meta row): no row has that shape.
            return false;
        }
        self.carries(slot)
    }
}
