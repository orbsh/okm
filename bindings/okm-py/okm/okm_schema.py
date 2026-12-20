"""OKM python schema-declaration DSL: the python mirror of the Rust derive, as
metadata only (ADR-0091). Classes with type annotations name the fields; the
decorators stamp the declaration facts the class cannot carry (`@ok_ref`,
`@ok_ns`, `@ok_layout`, `@ok_index`). `assemble` collects those annotations into
plain data and calls the Rust assembler (`okm.assemble_entry` in the extension,
or a host-injected `_okm_assemble_entry` in an embedded host) — every layout
rule (hot/cold split, offsets, cold tags, the payload header, slot bases, index
slot order, variable-width placement, the faces fingerprint) lives in
`okm-entry::assemble_entry`, the single source shared with the Rust derive.

ns is NOT part of CollectionSchema: `@ok_ns(N)` records the ns prefix in the
assembled schema and beside it for standalone embedded use; omitting it is the
actor-side path — the host injects the registry-allocated ns.
"""
from __future__ import annotations

import json


# Wire-type placeholders for annotations (`org_id: u32`): python has no
# fixed-width int types, so bare strings can't be spelled bare — hosts
# inject this module, which binds these names in the script namespace.
# The assembler reads annotation type NAMES, so plain str objects suffice.
u8 = "u8"
u16 = "u16"
u32 = "u32"
u64 = "u64"
int8 = "int8"
int16 = "int16"
int32 = "int32"
int64 = "int64"
bytes = "bytes"


def _annotations(cls) -> list[tuple[str, str]]:
    """The class's own annotations as (name, type-name) pairs.

    Values may be strings (the module's wire-type placeholders) or type
    objects (`str`, `int`) — read the type name uniformly.
    """
    try:
        from typing import get_type_hints
        hints: dict = get_type_hints(cls)
    except Exception:
        hints: dict = dict(getattr(cls, "__annotations__", {}))
    out = []
    for name, value in hints.items():
        if isinstance(value, str):
            out.append((name, value))
        else:
            out.append((name, getattr(value, "__name__", str(value))))
    return out


def _native_assemble_entry(text: str) -> str:
    """Call the Rust assembler: a host-injected hook first (the embedded host
    execs this module into its operation namespace without the extension), then
    the okm extension module."""
    fn = globals().get("_okm_assemble_entry")
    if fn is None:
        native = None
        try:
            from . import okm as native  # type: ignore
        except Exception:
            try:
                import okm as native  # type: ignore
            except Exception:
                native = None
        fn = getattr(native, "assemble_entry", None)
    if fn is None:
        raise RuntimeError(
            "okm_schema needs the native assembler: okm-py's extension "
            "(`okm.assemble_entry`) or a host-injected `_okm_assemble_entry`"
        )
    return fn(text)


class _Decl:
    """Payload accumulator one decorator factory stamps onto the class."""

    def __init__(self, payload: dict):
        self.payload = payload


def _stamp(attr: str, payload: dict):
    """The decorator-factory body: capture the payload, return an identity
    decorator that appends it to the class's `_okm_<attr>` list."""

    def apply(cls):
        lst = getattr(cls, f"_okm_{attr}", None)
        if lst is None:
            lst = []
            setattr(cls, f"_okm_{attr}", lst)
        lst.append(payload)
        if attr == "ref":
            # Keep the key class itself for annotation readback.
            cls._okm_ref_class = payload[0]
        return cls

    return apply


def ok_ref(key_cls):
    """`@ok_ref(CounterKey)` — pin the key class (identity struct)."""
    return _stamp("ref", {0: key_cls})


def ok_ns(ns: int):
    """`@ok_ns(41)` — the collection's ns segment, for STANDALONE embedded
    use (the number must be given; there is no compile-time registry).
    Omitted on an aura actor: the host injects the registry-allocated ns
    into the plan."""

    def apply(cls):
        cls._okm_ns = ns
        return cls

    return apply


def ok_layout(version: int):
    """`@ok_layout(version=2)` — document header layout version."""

    def apply(cls):
        cls._okm_layout = version
        return cls

    return apply


def ok_index(*args, fields: tuple = (), includes: tuple = ()):
    """`@ok_index("by_org", fields=("org_id", "created_at"), includes=("bio_len",))`.

    The name may also ride the `name=` kwarg. Slots follow SOURCE
    declaration order (assigned at assembly, after the bottom-up
    application list is reversed).
    """
    name = args[0] if args else None
    if not isinstance(name, str):
        raise ValueError("ok_index: first argument must be the index name")
    return _stamp(
        "index",
        {
            "name": name,
            "fields": list(fields),
            "includes": list(includes),
            "kind": "plain",
        },
    )


def KeyEncode(cls):
    """`@KeyEncode` — mark the class as a key (identity) struct. The
    annotations are read by the document's assembler."""
    cls._okm_role = "key"
    return cls


def DocumentEncode(cls):
    """`@DocumentEncode` — mark the class as a document (collection
    declaration point)."""
    cls._okm_role = "document"
    return cls


def assemble(document_cls) -> dict:
    """Assemble one `@DocumentEncode` class → the collection entry:
    `{"schema": <CollectionSchema serde>, "ns"?: N, "indexes"?: [...]}`.

    Python only collects annotations and decorator stamps; `okm-entry`
    builds, validates and fingerprints the schema.
    """
    role = getattr(document_cls, "_okm_role", None)
    if role != "document":
        raise ValueError(f"{document_cls.__name__}: missing @DocumentEncode")
    refs = getattr(document_cls, "_okm_ref", None)
    if not refs:
        raise ValueError(
            f"{document_cls.__name__}: missing @ok_ref(KeyClass)"
        )
    key_cls = document_cls._okm_ref_class

    declaration: dict = {
        "key": [[name, ty] for name, ty in _annotations(key_cls)],
        "document": [[name, ty] for name, ty in _annotations(document_cls)],
    }
    layout = getattr(document_cls, "_okm_layout", None)
    if layout is not None:
        declaration["layout"] = layout
    ns = getattr(document_cls, "_okm_ns", None)
    if ns is not None:
        declaration["ns"] = ns
    # Python applies the decorator closest to the class first, so the stamp
    # list is the REVERSE of the source reading the Rust derive mirrors.
    index_decls = list(reversed(getattr(document_cls, "_okm_index", [])))
    if index_decls:
        declaration["indexes"] = [
            {
                "name": index["name"],
                "fields": list(index["fields"]),
                "includes": list(index["includes"]),
            }
            for index in index_decls
        ]
    return json.loads(_native_assemble_entry(json.dumps(declaration)))


def assemble_module(module_globals: dict) -> dict:
    """Assemble every `@DocumentEncode` class in a namespace → the
    interface_schema `storage` block:
    `{"collections": {name: <entry>, ...}}`.

    Empty (no declared classes) — the caller decides whether an empty
    block means anything (aura: an explicit-only storage declaration
    still counts; an empty one is omitted so it cannot shadow it).
    """
    collections = {}
    for name, member in module_globals.items():
        if name.startswith("_"):
            continue
        if getattr(member, "_okm_role", None) != "document":
            continue
        collections[name] = assemble(member)
    return {"collections": collections}
