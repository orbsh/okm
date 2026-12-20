//! The host-injected Collection face (ADR-0037 §1, Phase 4.16b) — the
//! steel mirror of okm-python's `Collection::with_store`. The entry
//! parsing and the engine face come from `okm-entry` (the single
//! source); this module adds only the steel-shaped shell:
//!
//! - A PER-VM registry (`StorageRegistry`), not the thread_local the
//!   codec handles use: a session's VM lives in the realm's Sessions
//!   map and the `unsafe impl Send` means it can run on a different
//!   worker thread than the one that built the bindings — thread_local
//!   would lose the collections across threads. Per-VM also matches
//!   the eviction lifecycle (drop the session, drop its collections —
//!   no process-wide id accretion).
//! - `register_storage_fns` for the script-side surface: a fixed set of global fns
//!   with fixed names, the collection addressed by a NAME STRING —
//!   `(collection-put! "Counters" pkey doc)`. Fixed names exist because
//!   steel resolves free identifiers at DEFINE-COMPILE time: the
//!   introspection throwaway engine must carry the same names (the ctx-
//!   stub precedent — a dotted per-collection shim like `Counters.put`
//!   could never be stubbed there, its names are script content, and
//!   the FreeIdentifier failure silently drops the schema). Scripts
//!   never see handles: the name is the declaration, the registry
//!   binds it at inject time.

use okm_core::storage::VirtualStorage;
use okm_value::Dict;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use steel::steel_vm::engine::Engine;
use steel::steel_vm::register_fn::RegisterFn;
use steel::SteelVal;

/// A registered binding: the shared table handle (the
/// `DynamicCollection` code path is the single executor; the Mutex is
/// the same shape okm-python's pyclass carries), the declared schema,
/// and the bound ns (the DSL rule: ns binds at construction and rides
/// beside the handle).
#[derive(Clone)]
struct Bound {
    table: Arc<Mutex<okm_core::model::dynamic_collection::DynamicCollection<okm_entry::EngineBox>>>,
    schema: Arc<okm_core::schema::CollectionSchema>,
    ns: u16,
    /// The table's ADDRESS (`[ns][slot]` faces live here): the plain ns with the
    /// declaration's generation bit (ADR-0075 §2).
    addr: [u8; 2],
    /// Whether the binding created the store (ADR-0088). Every entry in this
    /// registry comes from `inject` — the host owns the engine — so it is false
    /// here and the declaration verbs refuse; an owned constructor would set true.
    owned: bool,
}

/// The per-VM collection registry: the carrier builds ONE, injects the
/// declared collections into it, and registers the six script fns over
/// a clone. Drop the session, drop the registry.
#[derive(Clone, Default)]
pub struct StorageRegistry {
    inner: Arc<Mutex<HashMap<String, Bound>>>,
}

impl StorageRegistry {
    /// Build a table over the HOST engine from the RAW interface_schema
    /// storage entry (the `okm-entry` parsing — one source with
    /// okm-python) and register it under the collection name. The
    /// carrier's load step calls this per declared entry (never the
    /// script — the isolation stance: construction power lives
    /// host-side).
    pub fn inject(
        &self,
        engine: Arc<dyn okm_entry::Engine>,
        name: &str,
        entry: &serde_json::Value,
        ns: u16,
    ) -> Result<(), String> {
        let (schema, table) =
            okm_entry::collection_from_entry(okm_entry::EngineBox::Injected(engine), entry, ns)?;
        let addr = okm_core::model::document::ns_address(ns, schema.layout_version.into())?;
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                name.to_string(),
                Bound {
                    table: Arc::new(Mutex::new(table)),
                    schema: Arc::new(schema),
                    ns,
                    addr,
                    owned: false,
                },
            );
        Ok(())
    }

    /// An injected collection's declared schema as JSON (the carrier's
    /// introspection checks read the storage half back).
    pub fn schema_json(&self, name: &str) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .and_then(|b| serde_json::to_value(b.schema.as_ref()).ok())
            .map(|v| v.to_string())
    }

    /// The table a registered collection's name names — what `key-fetch!`
    /// resolves a SITE NAME to when the site is this collection, so a fetch
    /// reads the ROW the collection would read: `DynamicCollection::fetch`
    /// knows the primary row and the dynamic segment are one document, which a
    /// raw `get(pkey)` does not.
    ///
    /// A handle, not a borrow: the `Arc` outlives the registry lock, so a fetch
    /// loop pays one lock for the whole set instead of one per key.
    pub fn table_of(
        &self,
        name: &str,
    ) -> Option<
        Arc<Mutex<okm_core::model::dynamic_collection::DynamicCollection<okm_entry::EngineBox>>>,
    > {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .map(|b| b.table.clone())
    }

    /// The declaration gate (ADR-0088): a declaration belongs to the writer that
    /// owns the store. Every collection this registry holds is host-injected, so
    /// the script side owns none — the declaration verbs refuse and name the owner.
    fn guard_owned(b: &Bound, verb: &str) -> Result<(), String> {
        if b.owned {
            Ok(())
        } else {
            Err(format!(
                "{verb}: the table's declaration belongs to the host that owns the store; \
                 a script reads and writes rows through this handle"
            ))
        }
    }

    fn with_bound<T>(
        &self,
        name: &str,
        f: impl FnOnce(&Bound) -> Result<T, String>,
    ) -> Result<T, String> {
        let bound = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .cloned()
            .ok_or_else(|| format!("okm: no collection `{name}` injected for this session"))?;
        f(&bound)
    }

    /// Install the eleven script-facing functions over THIS registry into
    /// a VM. All address the collection by its declared name:
    /// - `(collection-put! name pkey doc)` → void (declared names rewrite
    ///   that field of the row, other names ride the dynamic segment; the one
    ///   write verb, the payload picks the path — ADR-0035 as amended)
    /// - `(collection-fetch! name pkey)` → hash? or void (the whole document)
    /// - `(collection-purge! name pkey)` → void (both slots)
    /// - `(collection-scan! name slot prefix)` → vector of hashes
    /// - `(collection-keys name)` → vector of pkey byte vectors, one per
    ///   document in the whole store (no decoded document, no slot, no prefix;
    ///   the producer a key set is built from),
    /// - `(collection-index-keys name slot prefix)` → vector of ENTRY-key byte
    ///   vectors for one declared face (`[ns][slot][field values][pkey]`, no
    ///   field or document decode) — the same range `collection-scan!` reads,
    ///   answered as keys, so a key set can be built from an index,
    /// - `(collection-reduce-get! name group-hash)` → acc bytes or void
    /// - `(collection-scan-reduces! name slot)` → vector of `[group acc]`
    /// - `(collection-ensure-layout! name)` — REFUSED (ADR-0088): the collection
    ///   is host-injected, so the declaration record belongs to the host; the
    ///   host stamps at attach through its own handle
    /// - `(collection-meta! name)` → hash of the record, or void when the store
    ///   was never stamped (a read — allowed on the borrowed handle)
    /// - `(collection-set-meta! name meta-name bytes)` — REFUSED (ADR-0088):
    ///   writing a name beside the stamp is the same declaration authority as
    ///   stamping it
    pub fn register_into(&self, vm: &mut Engine) {
        let reg = self.clone();
        vm.register_fn("collection-put!", {
            let reg = reg.clone();
            move |name: String, pkey: SteelVal, doc: SteelVal| -> Result<SteelVal, String> {
                let pkey = steel_bytes_to_vec(&pkey)?;
                reg.with_bound(&name, |b| {
                    let map = hash_to_map(&b.schema, &doc)?;
                    b.table
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .put(&pkey, &map)?;
                    Ok(SteelVal::Void)
                })
            }
        });
        vm.register_fn("collection-fetch!", {
            let reg = reg.clone();
            move |name: String, pkey: SteelVal| -> Result<SteelVal, String> {
                let pkey = steel_bytes_to_vec(&pkey)?;
                reg.with_bound(&name, |b| {
                    Ok(
                        match b
                            .table
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .fetch(&pkey)?
                        {
                            Some(m) => crate::value_map_to_steel(&m)?,
                            None => SteelVal::Void,
                        },
                    )
                })
            }
        });
        vm.register_fn("collection-purge!", {
            let reg = reg.clone();
            move |name: String, pkey: SteelVal| -> Result<SteelVal, String> {
                let pkey = steel_bytes_to_vec(&pkey)?;
                reg.with_bound(&name, |b| {
                    b.table
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .purge(&pkey)?;
                    Ok(SteelVal::Void)
                })
            }
        });
        vm.register_fn("collection-scan!", {
            let reg = reg.clone();
            move |name: String, slot: i64, prefix: SteelVal| -> Result<SteelVal, String> {
                let prefix = steel_bytes_to_vec(&prefix)?;
                reg.with_bound(&name, |b| {
                    let rows = b
                        .table
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .scan(slot as u16, &prefix)?;
                    Ok(vector_of(
                        rows.iter()
                            .map(crate::value_map_to_steel)
                            .collect::<Result<Vec<_>, _>>()?,
                    ))
                })
            }
        });
        // The KEY LIST — the one collection answer that is keys and nothing
        // else. `collection-scan!` decodes documents (a hash carries no key, so
        // a scan result cannot be drained into a set), and a slot/prefix scan
        // only names a face; this is the whole table's document inventory, both
        // slots merged, straight from `scan_document_keys`: two key-only prefix
        // scans and no document decode. (A host `Engine` answers a scan as KEYS,
        // so the adapter behind it reads each entry's value back and drops it —
        // that cost belongs to the boundary, not to this verb; no payload is
        // ever decoded.)
        //
        // It is the intended SOURCE for the key-set verbs — `(key-set-of
        // (collection-keys "Counters"))` builds a set over every document,
        // `key-set-and!` / `key-set-or!` / `key-set-minus!` narrow it against
        // another, and `key-fetch!` materializes the survivors — so a script
        // never has to write pkey bytes itself. The keys are pkeys, exactly what
        // `key-fetch!` reads at a collection site, and what `okm-encode-key!`
        // answers.
        vm.register_fn("collection-keys", {
            let reg = reg.clone();
            move |name: String| -> Result<SteelVal, String> {
                reg.with_bound(&name, |b| {
                    let keys = b
                        .table
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .scan_document_keys()?;
                    Ok(vector_of(
                        keys.into_iter().map(vec_to_steel).collect::<Vec<_>>(),
                    ))
                })
            }
        });
        // The INDEX-SIDE key producer: one declared face's raw ENTRY KEYS inside
        // a prefix, straight from `scan_access_method_keys` — the range
        // `collection-scan!` reads documents from, answered as keys with no
        // field and no document decode.
        //
        // An entry key is the face prefix (`[ns][slot]`), then the declared
        // indexed fields' encodings, then the document's pkey tail. Those bytes
        // are NOT `collection-keys`' bytes and not even the whole of a pkey:
        // the same document appears under every face it was indexed on, at a
        // different key per face. So this is the producer for "which documents
        // does this face say", and the identity it names is the key's TAIL —
        // the last `key_len` bytes, which is what `key-fetch!` reads at a
        // collection site. Narrow in the key space, then take the tail — that
        // is the two-step flow, and it decodes nothing to get here.
        vm.register_fn("collection-index-keys", {
            let reg = reg.clone();
            move |name: String, slot: i64, prefix: SteelVal| -> Result<SteelVal, String> {
                let prefix = steel_bytes_to_vec(&prefix)?;
                reg.with_bound(&name, |b| {
                    let keys = b
                        .table
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .scan_access_method_keys(slot as u16, &prefix)?;
                    Ok(vector_of(
                        keys.into_iter().map(vec_to_steel).collect::<Vec<_>>(),
                    ))
                })
            }
        });
        vm.register_fn("collection-reduce-get!", {
            let reg = reg.clone();
            move |name: String, group: SteelVal| -> Result<SteelVal, String> {
                reg.with_bound(&name, |b| {
                    let map = hash_to_map(&b.schema, &group)?;
                    let guard = b
                        .table
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let ek = guard.reduce_entry_key(b.ns, &map)?;
                    Ok(match guard.store().get(&ek).map_err(|e| e.to_string())? {
                        Some(bytes) => vec_to_steel(bytes),
                        None => SteelVal::Void,
                    })
                })
            }
        });
        vm.register_fn("collection-scan-reduces!", {
            let reg = reg.clone();
            move |name: String, slot: i64| -> Result<SteelVal, String> {
                reg.with_bound(&name, |b| {
                    let pairs = {
                        let guard = b
                            .table
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        okm_core::model::byte_reduce::scan_reduces(
                            guard.store(),
                            &b.addr,
                            slot as u16,
                        )
                        .map_err(|e| e.to_string())?
                    };
                    Ok(vector_of(
                        pairs
                            .into_iter()
                            .map(|(group, acc)| {
                                vector_of(vec![vec_to_steel(group), vec_to_steel(acc)])
                            })
                            .collect::<Vec<_>>(),
                    ))
                })
            }
        });
        vm.register_fn("collection-ensure-layout!", {
            let reg = reg.clone();
            move |name: String| -> Result<SteelVal, String> {
                reg.with_bound(&name, |b| {
                    Self::guard_owned(b, "collection-ensure-layout!")?;
                    let meta = b
                        .table
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .ensure_layout()?;
                    crate::meta_to_steel(&meta)
                })
            }
        });
        vm.register_fn("collection-meta!", {
            let reg = reg.clone();
            move |name: String| -> Result<SteelVal, String> {
                reg.with_bound(&name, |b| {
                    let meta = b
                        .table
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .meta()?;
                    Ok(match meta {
                        Some(meta) => crate::meta_to_steel(&meta)?,
                        None => SteelVal::Void,
                    })
                })
            }
        });
        vm.register_fn("collection-set-meta!", {
            let reg = reg.clone();
            move |name: String, meta_name: String, value: SteelVal| -> Result<SteelVal, String> {
                let bytes = steel_bytes_to_vec(&value)?;
                reg.with_bound(&name, |b| {
                    Self::guard_owned(b, "collection-set-meta!")?;
                    let meta = b
                        .table
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .set_meta(&meta_name, bytes)?;
                    crate::meta_to_steel(&meta)
                })
            }
        });
    }

    /// Stub arms for the introspection throwaway engine ONLY (never the
    /// resident session — there the real registry fns must win, the
    /// same-shadowing rule as the ctx stubs). Scripts reference these
    /// six names at define-compile time; introspection never calls a
    /// handler, and if it ever does, the error names the shape.
    pub fn register_stubs(vm: &mut Engine) {
        // Exact arities (steel checks call arity against the builtin —
        // a 2/3-arg call site would ArityMismatch even in a stub).
        // register_fn wants 'static closures, so each arm inlines its
        // own message (the shared `stub` helper would be a borrow).
        vm.register_fn(
            "collection-put!",
            |_: String, _: SteelVal, _: SteelVal| -> Result<SteelVal, String> {
                Err(
                    "okm: collection-put! called outside a session — introspection only"
                        .to_string(),
                )
            },
        );
        vm.register_fn(
            "collection-fetch!",
            |_: String, _: SteelVal| -> Result<SteelVal, String> {
                Err(
                    "okm: collection-fetch! called outside a session — introspection only"
                        .to_string(),
                )
            },
        );
        vm.register_fn(
            "collection-purge!",
            |_: String, _: SteelVal| -> Result<SteelVal, String> {
                Err(
                    "okm: collection-purge! called outside a session — introspection only"
                        .to_string(),
                )
            },
        );
        vm.register_fn(
            "collection-scan!",
            |_: String, _: i64, _: SteelVal| -> Result<SteelVal, String> {
                Err(
                    "okm: collection-scan! called outside a session — introspection only"
                        .to_string(),
                )
            },
        );
        vm.register_fn("collection-keys", |_: String| -> Result<SteelVal, String> {
            Err("okm: collection-keys called outside a session — introspection only".to_string())
        });
        vm.register_fn(
            "collection-index-keys",
            |_: String, _: i64, _: SteelVal| -> Result<SteelVal, String> {
                Err(
                    "okm: collection-index-keys called outside a session — introspection only"
                        .to_string(),
                )
            },
        );
        vm.register_fn(
            "collection-reduce-get!",
            |_: String, _: SteelVal| -> Result<SteelVal, String> {
                Err(
                    "okm: collection-reduce-get! called outside a session — introspection only"
                        .to_string(),
                )
            },
        );
        vm.register_fn(
            "collection-scan-reduces!",
            |_: String, _: i64| -> Result<SteelVal, String> {
                Err(
                    "okm: collection-scan-reduces! called outside a session — introspection only"
                        .to_string(),
                )
            },
        );
        vm.register_fn(
            "collection-ensure-layout!",
            |_: String| -> Result<SteelVal, String> {
                Err(
                    "okm: collection-ensure-layout! called outside a session — introspection only"
                        .to_string(),
                )
            },
        );
        vm.register_fn(
            "collection-meta!",
            |_: String| -> Result<SteelVal, String> {
                Err(
                    "okm: collection-meta! called outside a session — introspection only"
                        .to_string(),
                )
            },
        );
        vm.register_fn(
            "collection-set-meta!",
            |_: String, _: String, _: SteelVal| -> Result<SteelVal, String> {
                Err(
                    "okm: collection-set-meta! called outside a session — introspection only"
                        .to_string(),
                )
            },
        );
    }
}

/// Codec-fn stubs for the introspection throwaway engine ONLY (the
/// same define-compile trap the collection fns carry: a handler that
/// encodes a pkey references `okm-encode-key!` etc. at load time, the
/// throwaway engine registers neither the real codec NOR these — the
/// FreeIdentifier failure drops the declaration silently). Scripts
/// declaring storage need the codec names to LOAD even when
/// introspection never calls them.
pub fn register_codec_stubs(vm: &mut Engine) {
    vm.register_fn(
        "okm-schema-from-json!",
        |_: String| -> Result<steel::SteelVal, String> {
            Err("okm: schema functions called outside a session — introspection only".to_string())
        },
    );
    vm.register_fn(
        "okm-schema-version!",
        |_: i64| -> Result<steel::SteelVal, String> {
            Err("okm: schema functions called outside a session — introspection only".to_string())
        },
    );
    vm.register_fn(
        "okm-encode-key!",
        |_: i64, _: SteelVal| -> Result<SteelVal, String> {
            Err("okm: codec called outside a session — introspection only".to_string())
        },
    );
    vm.register_fn(
        "okm-encode-payload!",
        |_: i64, _: SteelVal| -> Result<SteelVal, String> {
            Err("okm: codec called outside a session — introspection only".to_string())
        },
    );
    vm.register_fn(
        "okm-decode-key!",
        |_: i64, _: SteelVal| -> Result<SteelVal, String> {
            Err("okm: codec called outside a session — introspection only".to_string())
        },
    );
    vm.register_fn(
        "okm-decode-payload!",
        |_: i64, _: SteelVal| -> Result<SteelVal, String> {
            Err("okm: codec called outside a session — introspection only".to_string())
        },
    );
}

/// SteelVal bytes (vector of integers 0-255) → Vec<u8> — the existing
/// codec-surface byte convention (steel's ByteVector field is private).
pub(crate) fn steel_bytes_to_vec(v: &SteelVal) -> Result<Vec<u8>, String> {
    let SteelVal::VectorV(vec) = v else {
        return Err("bytes must be a vector of integers 0-255".to_string());
    };
    let mut out = Vec::with_capacity(vec.len());
    for item in vec.iter() {
        let SteelVal::IntV(i) = item else {
            return Err("bytes must be a vector of integers 0-255".to_string());
        };
        out.push(u8::try_from(*i).map_err(|_| "bytes must be 0-255".to_string())?);
    }
    Ok(out)
}

pub(crate) fn vec_to_steel(b: Vec<u8>) -> SteelVal {
    SteelVal::VectorV(steel::rvals::SteelVector::from(steel::gc::Gc::new(
        b.into_iter()
            .map(|x| SteelVal::IntV(x as isize))
            .collect::<im_rc::Vector<SteelVal>>(),
    )))
}

pub(crate) fn vector_of(items: Vec<SteelVal>) -> SteelVal {
    SteelVal::VectorV(steel::rvals::SteelVector::from(steel::gc::Gc::new(
        items.into_iter().collect::<im_rc::Vector<SteelVal>>(),
    )))
}

fn hash_to_map(schema: &okm_core::schema::CollectionSchema, v: &SteelVal) -> Result<Dict, String> {
    crate::steel_hash_to_map(schema, v)
}
