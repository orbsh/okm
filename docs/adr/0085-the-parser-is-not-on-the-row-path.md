# ADR-0085: The parser is not on the row path

**Status**: Decided 2026-12-05, no code and no PLAN item — a record of how the SQLite comparison
(`docs/internals/benchmarks.md`) reads, written because the same argument kept being made in the
wrong direction. It changes no API; it constrains what the project may claim.

The argument that keeps coming back: redb and fjall carry no parser, no planner and no plan cache, so
against SQLite they should be faster. The measurement says the opposite on the row loop — 374 ns per
entry (fjall) and 178 (redb) against SQLite's 80 — and this record states why, so the claim is not
made again.

## Context

**What the comparison measured.**

| cost | axis | value |
|---|---|---|
| parse + plan + prepare, per statement | once per statement | 4.3 µs |
| the same, amortised over 500 rows | per row | 8.6 ns |
| the same, amortised over 1 000 rows | per row | 4.3 ns |
| a 500-row scan, statement reused vs prepared per call | per scan | 74.6 vs 73.8 µs |
| SQLite covering-index walk | per row | 80 ns |
| bare fjall walk | per row | 374 ns |
| bare redb walk | per row | 178 ns |
| SQLite point read, five columns assembled | per call | 1.95 µs |
| bare fjall point read | per call | 0.48 µs |
| bare redb lookup on an open handle | per call | 0.30 µs |

**The two axes.** A per-statement cost is amortised against rows; a per-row cost is not amortisable
at all. Every engine in the comparison wins on the per-call axis (no VDBE, no row assembly, no
statement to compile) and SQLite wins on the per-row axis. The parser lives entirely on the first
axis, so its absence cannot pay on the second.

**Why SQLite wins per row.** Not because it parsed something — because it knows the types. A record
is a serial-type header and varints inside one page cell; a cursor pins a page once and moves a
pointer; an integer column decodes in place with no allocation. An engine that only knows bytes hands
the caller key and value separately — fjall two refcounted `Slice`s per entry, redb two refcounted
guards per item — and the caller decodes. The record layout is the advantage, and the storage engine
boundary cannot inherit it.

**What the absence does buy.** The capability surface: no plan cache, no parameter sniffing, no
prepared-statement lifecycle, no connection pool, no cache layer to invalidate — the maintenance that
exists only because a query's shape is unknown until run time (ADR-0001's premise, README's argument).
That is a real saving and it is not measured in microseconds. The model layer pays more for one point
read (1.3 µs, `bare fjall 0.48 → okm 1.78`) than the amortised prepare costs at 500 rows per
statement (8.6 ns) — by two orders of magnitude.

## Decision

**State the two axes, and never claim one with evidence from the other.**

What OKM may claim: the removed layers (a SQL service, the cache in front of it, the plan cache and
statement lifecycle), compile-time query shapes, and the per-call axis where an in-process engine
beats a network round trip — the README's 0.5–2 ms figure is a *network* figure and is only evidence
against a SQL that is reached over a socket.

What it may not claim: a per-row advantage over an in-process SQL. On the row loop the measured order
is SQLite, then a copy-on-write B-tree, then an LSM, and no amount of parser removal changes it.

Consequently the plan's targets stay on the axes where the money is: ADR-0083 removes a second read
and a quadratic scan (per row, model layer) and takes the copies out of the walk; ADR-0084 removes
per-call ceremony in one adapter. The 4.7x row-loop floor against SQLite is out of scope by decision,
not by oversight — closing it needs in-page records or a different engine, which ADR-0080 already put
outside this project's ownership.

## Rejected

**"No parser, so a faster row loop."** Contradicted by the same run that priced the parser: the
engine with the parser is 2–4.7x faster per entry.

**Amortising the parser into the row count to make the claim true.** At one row per statement the
prepare is 4.3 µs per row and dominates; at 500 rows it is 8.6 ns and vanishes. Choosing the
denominator chooses the answer, so the denominator has to be the workload's, not the argument's.

**Treating the README's 0.5–2 ms as a measurement of SQLite.** It is a round trip plus parse plus
plan on a socket. Same-machine SQLite answers a point read in 1.95 µs, three orders of magnitude
below it.

## Consequences

Every document that compares OKM to SQL says which axis it is on, and the per-row numbers carry the
engine they came from. The comparison in `benchmarks.md` already reads that way; this record is the
rule behind it.

The pro-LSM argument survives in the place it is true: writes and the per-call axis. The record does
not weaken the case for an embedded engine — it stops that case from being argued with a number that
measures something else.