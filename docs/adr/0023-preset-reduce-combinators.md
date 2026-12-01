# ADR-0023: Preset reduce combinators — `Count`, `Sum`, `HighWater`, `LowWater` as library declarations

> **Languages:** [English](0023-preset-reduce-combinators.md) (primary) · [中文](0023-preset-reduce-combinators.zh-CN.md)

**Status:** Accepted (2026-09-22); implemented — the set ships as `Count`, `Sum`, `HighWater`, `LowWater` in `okm-core/src/model/presets.rs`, resolved by the derive exactly like a user-written logic type.

## Context

Reduce is okm's cross-document precomputation surface (ADR-0008): a user-implemented `ReduceLogic` (Acc + fold/unfold) driven by a `#[ok_reduce(Logic { group(..) })]` declaration, the fold hook running inside the write path's engine-locked read-modify-write. The mechanism is deliberately declarative — semantics the user supplies, machinery the framework supplies — and the write-path cost is paid only by tables that declare a reduce.

The contract works, but every real usage starts the same way: the user hand-writes a `ReduceLogic` impl whose fold/unfold is one of a handful of standard shapes — count the rows, track a watermark, sum a field. Four observations from the first production consumer (aura's state table, whose id assignment rides a maximum-watermark reduce):

1. **The boilerplate dominates.** A `MaxInstanceId` needs: a unit struct, an `impl ReduceLogic` (Document/Acc/fold/unfold), a payload mirror field so the reduce hook can see the folded value, and the watermark read via `reduce_get`. The aggregation semantics are two characters (`max`); the ceremony is fifteen lines.
2. **The common shapes are already constrained.** Count, sum and watermark extremes over one field are exactly the aggregates the reduce contract's reversibility clause names as safe ("count, sum, min/max qualify; median/distinct do not"). There is no user freedom for the framework to preserve here — only repetition.
3. **The extreme has a subtlety worth encoding once.** `unfold` for a maximum must be a no-op when the folded quantity is an assigned identifier (ids never reused; the watermark must not fall), but a true un-max when it is a value that can shrink (a deleted row's maximum SHOULD leave). Both are correct; which one applies is a property of the FIELD's meaning, not something every user should have to reason out from the fold/unfold contract.
4. **Bindings will want them too.** ADR-0022 gives host-language callables the ability to implement `ReduceLogic`. A preset library gives bindings a byte-exact reference for the standard accumulators (`u64` BE and friends) — the dynamic side can declare `count()` without re-deriving the codec.

## Decision

**okm-core ships a preset combinator library next to `ReduceLogic`: standard accumulators as one-line declarations, zero boilerplate, same write-path mechanics.**

- **`Count`** — rows per group. Acc `u64`; fold +1; unfold −1. The one exactly reversible preset: the empty-group readback is a true zero.
- **`Sum<S>`** — total of one field per group; fold add, unfold subtract. **The accumulator type follows the FIELD**: unsigned payload fields accumulate as `u64`, signed payload fields (i8–i64) as `i64`, `Quant<f64, P>` in its exact fixed-point `i64` wire — never a bare float (order-independence). Signed and fixed-point sums are exact and reversible; the wire is the same fixed-width BE as the unsigned kind (two's complement IS the BE encoding — no new FieldType kinds).
- **`HighWater<S>`** — running maximum of one field per group; **unfold is a NO-OP** (the watermark contract: the folded quantity never falls — assigned ids, high-water marks). Acc `u64`.
- **`LowWater<S>`** — running minimum; the same no-op-unfold contract, mirrored. The accumulator is **`LowAcc`**, a newtype whose `Default` IS the identity `u64::MAX`: the typed read-modify-write seeds an acc with `Default::default()`, so the identity must live in the type, not a fold-time special case.
- Declaration rides the existing attribute: `#[ok_reduce(Count { group(user_id) })]`, `#[ok_reduce(Sum(views) { group(forum) })]`, `#[ok_reduce(HighWater(seq) { group(list) })]`. **An ABSENT group block** (`#[ok_reduce(Count)]`, `#[ok_reduce(HighWater(score))]`) declares a whole-table single group whose entry key is `[ns 2B][slot 2B]` with no group segment. The derive resolves the combinator to its Reduce impl exactly as it does a user-written logic type: a local zero-size forwarding marker whose `ReduceLogic` impl forwards to the core preset (a foreign generic type cannot receive a local trait impl — coherence), keeping the accumulator semantics in core: written, reviewed, tested once. No new attribute, no new wire format, no new slot rules (slots continue from the declaration-order counter, ADR-0016).
- **The field source is a generated marker.** Field-based presets get a zero-size marker type whose `ReduceFieldSource` impl resolves the declared field by the ADR-0024 two-source rule with **KEY WINS**: a name present in both the key and the payload encodes from the key. The watermark presets additionally require the value as `u64` (`reduce_field_u64`): the watermark contract lives in the unsigned domain — `KeyEncode`'s wire carries no sign, and the derive does not implement that method for signed or `Quant` fields, so `HighWater`/`LowWater` over such a field fails to compile.
- **Bare `Max<F>`/`Min<F>` (true un-extreme unfold) are deliberately NOT shipped**: in a `u64` accumulator a genuine un-max needs a second structure to restore the previous extreme — exactly the ceremony these presets exist to retire. The HighWater/LowWater names state the real semantics, and the unfold ambiguity is resolved by NAME at the declaration site, visible in the schema, not by a boolean buried in a type argument.
- Combinators live in `okm_core::model::presets` — library code with the same `VirtualStorage`-free, engine-agnostic discipline as `ReduceLogic` itself.

### What is NOT decided here

- **No built-in table statistics.** Row count, per-table max/min are NOT added to the engine: they would tax every table's write path for a capability most tables never read, and "which aggregate" is a user decision the framework has no business making. The line: mechanisms that are definitionally present (nothing today — even row count is a choice) stay out; user-selected semantics arrive by declaration.
- **`row_count()` convenience stays a reduce away.** A table that wants a row count declares `Count` in one line. If read frequency someday justifies zero-declaration counts, that is a separate ruling with its own write-path pricing — this ADR does not presuppose it.

## Honest semantic cost

- **`Sum` is integer-only by contract** (`u64`, `i64`, `Quant` fixed-point `i64`). A floating-point sum is not order-independent under overwrite; float sums remain user-written `ReduceLogic` (where the user can pick a compensation strategy), not silently lossy presets. `Quant` — not `f64` — is the decimal shape.
- **Watermark unfold is lossy by nature** (removing the current extreme cannot restore the previous one without a second structure). For values that can legitimately shrink, the stored maximum may sit ABOVE (the minimum BELOW) the true extreme of the remaining rows after a delete — the contract's lossy-extreme clause, visible in the NAME at the declaration site. Consumers needing exactness use a user-written logic with a companion `Count` to detect staleness. One accepted corner: a genuine `LowWater` minimum of `u64::MAX` is indistinguishable from an empty group on readback — an accepted corner, not a silent zero.
- **The mirror-field problem for keyed quantities is solved by ADR-0024** (reduce hooks receive the decoded key; GROUP may name key fields) — recorded there because it is a hook-contract change, not a combinator concern. `HighWater<F>` aggregates key fields by name and the mirror pattern is retired.

## Consequences

- Standard aggregations shrink to one declaration line; the fold/unfold ceremony disappears for the common shapes.
- The reversibility and overflow semantics of the standard shapes are encoded once, reviewed once, and tested once (okm-core's reduce test matrix and `okm-lake/tests/preset_reduce_test.rs` carry the preset cases) instead of re-derived per user.
- Bindings (ADR-0022) get a fixed, byte-documented accumulator set to expose declaratively.
- Implementation: the combinators are generic `ReduceLogic` impls + the derive accepting them by name; docs pass in INTEGRATION/MODELING. Nothing in the wire format, slot allocation, or engine contract changes.
