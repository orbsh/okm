# ADR-0037: the write verbs return `Result`

Status: Accepted (2026-10-24). Refines ADR-0035; the rule covers every write verb —
the map-facing half alone would leave the typed verbs panicking, and a verb that
cannot report a refused write has no error channel at all.

## Context

A map-facing write takes a caller-built map — an HTTP body, a decoded Parquet
row, a host-language dict — through the map arms of `Collection::put`. A name that
matched a declared field but carried the wrong `Variant` kind was silently replaced
by the field's declared default. ADR-0035 recorded that as a defect ("reject a value
whose kind mismatches the declaration here") and queued it as its own change; the
first fix made it a panic.

A panic is the wrong channel for this class, because the library has exactly two
failure kinds and they differ in WHO can act on them:

- **Caller data** — the map does not fit the declaration. That is normal input, a
  400 rather than a fault, and the caller is the only party that can fix it.
- **Engine** — the store refused the commit (a fenced writer, an I/O failure, a
  remote frame error). Nothing the caller did; the engine's own text is what
  matters.

Only the first kind is recoverable by design, and it exists exactly where caller
data enters: the map-facing arms.

## Decision

1. **`okm_core::Error`** (`thiserror`, `#[non_exhaustive]`) is the crate's error
   type, in `okm-core/src/error.rs`, with `pub type Result<T> =
   std::result::Result<T, Error>`:
   - `KindMismatch { field, want, got }` — a present name, wrong kind.
   - `NotADocument { got }` — a whole-document write handed a scalar or an array.
   - `ValueOutOfRange { field, want, got }` — right kind, unrepresentable value.
   - `VocabularyRequired { name }` — a nested object reached an encoder that owns
     no vocabulary.
   - `VocabularyExhausted { width, next }` — a field's id width is full.
   - The graph's own refusals: `EdgeNotFound { src_ns, predicate, dst_ns }` (an
     edge has no number — the identity is its endpoints and predicate, ADR-0067),
     `ForeignEndpoint { side, ns, graph_ns }` (an endpoint outside the `#[ok_nodes]`
     member set), `BareNode { ns, key }`, `IncorporateWithDeletes { deletions }`,
     `RetractWithWrites { declarations }`, `ReplaceIncomplete { unaccounted }`,
     `ClusterNotFound { kind, id }`, `ReservedClusterId`.
   - `Engine(String)` — the engine's refusal, carrying its own text.
   The enum is one surface grown by sibling decisions, each additive: reads
   (`Corrupt`, `ScanThroughBatch`, ADR-0038), the storage trait (ADR-0039), attach
   and layout (`TableNameTaken`, `LayoutMismatch`, `LayoutUnstamped`,
   `SchemaMismatch`, ADR-0043/0074), the log and codec (`Changelog`, `Codec`), and
   the handover hook (`HandoverHook`, ADR-0056 §6).
2. **`Document::try_from_map -> Result<Self>`.** The rule is presence: an ABSENT
   name takes its declared default (the append-only evolution rule, same as the
   payload decoder), a PRESENT name must fit.
3. **Every write verb is fallible** — the collection's `put` (its typed, merge and
   replace payload arms alike), `purge`, `upsert_with`, `save_with_prev_into`,
   `purge_into`, `prune_deprecated_slots`, and the graph's `incorporate` /
   `retract` / `replace_into`. No write verb panics: the engine's refusal comes
   back as `Error::Engine`, a full vocabulary as `VocabularyExhausted`, a caller's
   map that does not fit the declaration as `KindMismatch` / `ValueOutOfRange`, an
   edge or fragment mistake as the graph's own variants. The intern hooks are
   fallible end to end (`Document::__okm_intern`, the vocabulary's `ensure` and the
   door's `allocate`), because interning is the one allocation a
   write performs and it can fail. The map is validated before any op enters the
   batch, so a refused map write writes nothing — dynamic half included.

## Alternatives rejected

- **Panic everywhere** (the previous state, and the first fix). The caller cannot
  handle a caller-data failure, so a bad request body becomes a dropped
  connection at best and a dead process at worst — and the type cannot tell "your
  data" apart from "the disk".
- **A `String` error**, the shape the dynamic side uses. Matchability is lost: a
  caller that wants to answer `400` naming the field would have to parse text.
  The dynamic side keeps its own `Result<_, String>`; the typed side gets a real
  enum.
- **Half-Result: a fallible map arm, panicking `try_from_map` underneath.** A verb
  that returns `Result` while its own constructor panics cannot be used safely —
  the failure escapes the type, which is the situation this ADR exists to end.
- **Only the map-facing arms.** The first draft drew the line at "the map is
  caller data"; the typed verbs were left panicking because their input is
  already a value. It reads well until the first engine refusal: a server that
  calls `put` with a typed row dies where the same store error through the map
  arm is a value. The failure was never about input — it was about **an error
  with no channel**, and the single-writer contract is a concurrency argument,
  not an error-handling one. One rule for every write is worth the migration
  (~87 call sites outside this repo, mechanical `?`).

## Consequences

- A refused map write leaves the store untouched and names the field, the
  declared kind, and the kind that arrived.
  `a_refused_merge_returns_the_error_and_writes_nothing` locks the "writes
  nothing" half.
- A refused write leaves the store untouched: validation and interning run before
  any op enters the batch, and `commit` is the last statement of each verb.
- No write verb panics. What still aborts is the codec's decode half on bytes
  this SDK did not write (ADR-0040 states the rule and the registry); the storage
  trait's own verbs answer `Result` too (ADR-0039).
- One write-path panic remains, and it is on the ENCODING surface rather than in
  a verb: `Document::encode_payload` does not intern — it takes a document and
  returns bytes — so a hand-built document whose `Vocab` was never interned dies
  in `Vocab::wire16` when something calls the encoder directly. No verb reaches
  it: `put`, `save_with_prev_into` and `purge_into` intern first, and the
  encoding-only batch verb that used to sit on this seam is gone (ADR-0031).
  Making the payload encoder fallible means changing `encode_payload`, a trait
  method every index entry, batch writer and export path calls — its own change.
- Downstream migration is mechanical: `?` where the caller already returns a
  result, `.unwrap()` in tests. Every write call site outside this repo (~87)
  needs it, which is why the change ships as one API break, not a long tail of
  half-converted verbs.
