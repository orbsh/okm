# 087 — Every arrived frame is answered

**Status:** Accepted (2026-12-05) — implemented

## Context

The nest's intake has one execution surface: `ExecCore::apply(frame) -> Option<OpResponse>`. Its
contract, as the module states it, is that a well-formed frame answers exactly once — a read with its
value or absence, a write with the empty ack, either with a `fault` when the host could not serve it —
and that `None` is reserved for a frame that does not decode at all, because "garbage in, nothing
stored, and no id to key an answer to".

Two halves of that sentence do not survive contact with the transports it serves.

**The "no id" half describes a correlation model the mechanism does not use.** Answers are paired by
POSITION, not by identity: one frame in, one answer out, in order. A frame that does not decode still
arrived — the transport carried exactly one message — so it has a position, and therefore an answer
slot. Refusing to answer does not protect the alignment; it breaks it, and every later answer shifts by
one. That is the failure the comment warns about, caused by the rule the comment defends.

**The "garbage in" half turns a protocol violation into a hang.** The in-process sender's round trip is
`reply_tx`/`reply_rx` per request, then a blocking `recv()` with no timeout (`nest.rs:107-114`). When
`OpFrame::decode` rejects the bytes — an unknown tag, a length past the end, a version skew between two
deployments — the pump has nothing to send, the sender waits on a channel nobody will ever write, and
the calling thread stops for the life of the process. A dead executor is not this case: the channel
closes and `recv()` errors, which is already handled. Silence is.

## Decision

**One message in, one answer out — always.** `apply` answers every frame it is handed, including one
whose bytes do not decode and one whose op tag it does not know: the answer is a `fault` naming what
the receiver refused. `None` survives only for "there was no message", which the transports produce
only on a fragment, and which the pump treats as a transport fault rather than a protocol one.

The wire codec keeps rejecting what it cannot parse — the receiver's job is not to guess at bytes, only
to say that it did not read them. `fault` already rides the answer in every other refusal path; this
closes the one path that had no answer at all.

## Consequences

A version skew between sender and receiver becomes an error at the call site instead of a hung thread,
which is the difference between a deployment that fails loudly and one that needs a restart to notice.
A malformed frame on the positional stream now costs one answer instead of desynchronising the rest of
the stream.

No sender-side timeout is introduced by this decision. The two ways a wait can outlive its frame are an
undecodable frame (removed above) and a dead executor (the channel closes, `recv()` errors); a timeout
would be a third mechanism guarding cases the first two already cover.

## The rest of the audit

The mechanism's other properties were checked and are sound as they stand: the hosted prefix is
physical separation rather than a naming filter — an unbounded scan end is clamped to `prefix_end` of
the prefix, a bounded one is prefixed too, and answers are stripped back to sender-relative keys
(`nest.rs:522-539`); a write-only frame makes exactly one commit and `flush_pending` short-circuits on
an empty batch, so a run of gets is not charged a commit each; stream pages carry their cursor from the
sender, so the host holds no per-client state; the codec pre-allocates by `count.min(1024)` and
validates every length against the bytes that remain, so a hostile frame cannot ask for unbounded
memory; and a scan across pages is not a snapshot, which ADR-0021 states as the contract rather than
leaving it to be discovered.

Two findings are open, both in PLAN.md rather than here, because neither is a decision this ADR can
take alone:

**The bare form had no capability boundary, and now has one.** `NestStorage::new(engine, &[])` and
`bare()` hand over the whole keyspace for reading AND writing, with a doc paragraph as the only guard —
"an allocation duty, not a runtime check". That is right for a shard host whose peer is another OKM,
and wrong for the host that only feeds a panel, which is a shape that exists (mudra's `:9300`). The
axis is now a parameter: `Mode::{ReadWrite, ReadOnly}`, with `NestStorage::read_only(engine)` for the
bare read-only host and `with_mode` for the hosted one. A mutating op on a read-only host is a FAULT
that stops the frame, in the same shape as every other refusal — the receiver does not silently skip an
op it was asked to perform, because a skipped write that answers an ack is the lie this ADR is about.

**One mutex serialised reads behind writes — split, because it was measured first.** The total write
order is the mechanism's asset: it is why a bare shard needs no consensus, so writes still take the
mutex for the whole frame. Reads never needed that order. `ExecCore` now holds two handles to one
physical engine — `engine` under the mutex for frames that mutate, `reader` outside it for frames that
do not — and the choice is made once per frame from the ops it carries, before the lock is touched.

Measured on one host, before and after (100 000 rows; a 1 000-row `OP_PUT` frame = 1.17 ms; point reads
through `OP_GET`):

| | idle p50 | idle max | behind a committing writer p50 / p99 / **max** | reader vs writer progress |
|---|---|---|---|---|
| one mutex | 581 ns | 8.1 µs | 581 ns / 751 ns / **1.73 ms** | writer managed 14 frames while the reader did 2 000 reads: the reader's wall time went 1.2 ms → ~16 ms |
| split | 671 ns | 25 µs | 781 ns / 1.14 µs / **12 µs** | 20 000 reads completed alongside 10 commits — both sides at full speed |

The tail is the point: 1.73 ms → 12 µs, and a busy writer no longer costs readers an order of
magnitude of throughput. What was paid is visible in the p50 (671 → 781 ns, ~16%): a read now shares
the engine with a committing writer instead of waiting for a quiet turn.

**What the split costs semantically, stated plainly.** A read frame no longer queues behind a write
frame, so a read racing a commit answers from the commit *before* it. A batch commit is atomic, so no
half-committed state is ever observable — the change is freshness, not consistency. A sender that waits
for the ack still sees everything: the host sends the ack after the commit lands. A frame that mixes
writes and reads keeps the lock and keeps reading its own writes (`a_mixed_frame_reads_its_own_writes`
still pins that).

## Rejected

**Keep `None` and add a timeout on the sender.** Fixes the hang and leaves the receiver silent about a
protocol violation it detected; worse, the sender then cannot tell a slow host from a broken frame.

**Answer an empty success for an undecodable frame.** An ack means "the commit landed". There is no
commit, so that is a lie the sender would build on.

**Buffer the undecodable bytes and answer later.** The receiver has nothing to correlate them with
later, and a positional stream has no later.