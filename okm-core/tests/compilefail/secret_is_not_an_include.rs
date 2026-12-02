use okm_core::{DocumentEncode, KeyEncode, Secret};

#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct K {
    pub id: u64,
}

// ADR-0069 §3, the other half: an included field is copied into the entry
// VALUE, and the entry is readable by anything that can scan the index — so an
// `includes` over a secret puts a second copy of the ciphertext where no export
// redaction can reach it. Refused at expansion like the key half.
#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(K)]
#[ok_ns(215)]
#[ok_index(by_owner { fields(owner), includes(token) })]
pub struct D {
    pub owner: u64,
    pub token: Secret,
}

fn main() {}