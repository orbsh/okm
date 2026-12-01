# ADR-0001: The namespace header is two fixed bytes — the direction-bit niche is superseded

Date: 2026-09-06
Chinese: [0001-direction-bit-niche.zh-CN.md](0001-direction-bit-niche.zh-CN.md)
Status: Superseded. The direction-bit niche died with the mechanisms that needed it: Junction is retired ([ADR-0051](0051-a-relation-table-is-a-collection.md)) and an edge has no identity of its own ([ADR-0067](0067-an-edge-has-no-identity-of-its-own.md)), so no direction bit rides in any header. The ns high bit is repurposed by [ADR-0075](0075-a-generation-change-is-a-migration.md) as the layout-generation parity bit (`ns < 0x8000`). This record's two rejections stand — a standalone direction byte, and bit-stream packing — as the reason the header stays a fixed-width, byte-aligned 2-byte tag.

## Context

The edge header sits at the very front of the key, so its encoding decides whether prefix scanning stays trivial. When forward and reverse entries of one relationship needed distinct prefixes, three candidate designs were evaluated:

1. **Standalone direction byte** — `[dir: 1B][ns: 2B][payload]`. Simple, but wastes a whole byte on a value that only needs one bit.
2. **Bit-stream packing** — ns and direction packed into a shared bit stream. Squeezes to minimal bits, but the 2-byte/3-byte boundary sharing between header and payload complicates prefix arithmetic and violates the fixed-width, byte-aligned foundation.
3. **Niche into the high bit of the ns u16** — header = `(ns << 1 | dir).to_be_bytes()`, 2 bytes total, FWD = 0, REV = 1.

## Analysis

- KV keys have **no alignment requirement**; key length is byte-level, but that is a language/hardware limit (`&[u8]`, memcmp operate on bytes), not a reason to add a third byte.
- Option 2 yields a 3-byte total with an A/B boundary sharing a byte — prefix scans then cannot treat the header as a fixed 2-byte tag.
- Rust has no `u15` type, so a niche in the high bit leaves the declared type `u16` while the identity range is 0–32767: the declaration is one bit wider than the identity capacity. That bit now has an owner — the layout-generation parity (ADR-0075) — and 32768 identities is far beyond any realistic table count.

## Decision

The header is the ns as two big-endian bytes, with the high bit owned by the layout generation:

```
header = [ns_hi | parity << 7][ns_lo]    // 2 bytes, BE (ADR-0075 §2)
identity range: ns < 0x8000 (0..=32767)  // IDENTITY_MASK = 0x7FFF
```

An identity never carries the generation; an address always does (ADR-0075 §2). Direction is not encoded in the header at all: an edge's forward and reverse directions are two faces of the edge row (`0x06` out, `0x07` in, ADR-0067), and a relation is an ordinary collection keyed by its endpoint pair with a declared reverse face (ADR-0051). The fixed-width, byte-aligned 2-byte header survives because the rejections of options 1 and 2 survive.
