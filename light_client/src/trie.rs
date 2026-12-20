//! The root hash of a Merkle Patricia trie (yellow paper, appendix D) and the RLP encoding
//! (appendix B) that the trie nodes use. This file only calculates a root from all the
//! entries. It does not keep the nodes between two calls.

use alloy::primitives::{B256, keccak256};

/// The root of a trie with no entries: `keccak256(rlp(""))`.
pub const EMPTY_ROOT: B256 = B256::new([
    0x56, 0xe8, 0x1f, 0x17, 0x1b, 0xcc, 0x55, 0xa6, 0xff, 0x83, 0x45, 0xe6, 0x92, 0xc0, 0xf8,
    0x6e, 0x5b, 0x48, 0xe0, 0x1b, 0x99, 0x6c, 0xad, 0xc0, 0x01, 0x62, 0x2f, 0xb5, 0xe3, 0x63,
    0xb4, 0x21,
]);

/// The RLP encoding of a byte string.
pub fn rlp_bytes(bytes: &[u8]) -> Vec<u8> {
    // One byte below 0x80 is its own encoding.
    if let [byte] = bytes
        && *byte < 0x80
    {
        return vec![*byte];
    }
    let mut out = rlp_length_prefix(0x80, bytes.len());
    out.extend_from_slice(bytes);
    out
}

/// The RLP encoding of a list. `payload` is the concatenated encodings of the items.
pub fn rlp_list(payload: &[u8]) -> Vec<u8> {
    let mut out = rlp_length_prefix(0xc0, payload.len());
    out.extend_from_slice(payload);
    out
}

/// The RLP encoding of an integer, from its big-endian bytes. The zero bytes at the start are
/// not part of the encoding, so 0 is the empty string.
pub fn rlp_uint(be_bytes: &[u8]) -> Vec<u8> {
    let start = be_bytes
        .iter()
        .position(|byte| *byte != 0)
        .unwrap_or(be_bytes.len());
    rlp_bytes(&be_bytes[start..])
}

/// The first bytes of a string (`offset` 0x80) or a list (`offset` 0xc0) of `len` bytes.
/// Up to 55 bytes, it is one byte. For more, it is one byte for the size of the length, then
/// the length in big-endian bytes.
fn rlp_length_prefix(offset: u8, len: usize) -> Vec<u8> {
    if len <= 55 {
        return vec![offset + len as u8];
    }
    let len_bytes = len.to_be_bytes();
    let start = len_bytes.iter().position(|byte| *byte != 0).unwrap_or(0);
    let mut out = vec![offset + 55 + (len_bytes.len() - start) as u8];
    out.extend_from_slice(&len_bytes[start..]);
    out
}

/// The root hash of the trie that holds `entries`. Each entry is a 32-byte key and the bytes
/// of its value. The order of `entries` is not important. The keys must be different.
pub fn trie_root(mut entries: Vec<(B256, Vec<u8>)>) -> B256 {
    if entries.is_empty() {
        return EMPTY_ROOT;
    }
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let entries: Vec<(Vec<u8>, Vec<u8>)> = entries
        .into_iter()
        .map(|(key, value)| (to_nibbles(key.as_slice()), value))
        .collect();
    // The root is always hashed, also when its encoding is shorter than 32 bytes.
    keccak256(encode_node(&entries, 0))
}

/// The key as nibbles (half bytes), high nibble first. The trie uses one nibble on each level.
fn to_nibbles(key: &[u8]) -> Vec<u8> {
    key.iter().flat_map(|byte| [byte >> 4, byte & 0x0f]).collect()
}

/// The RLP encoding of the node that holds `entries`, at `depth` nibbles from the root.
/// `entries` is sorted by key and is not empty. All the keys have the same first `depth`
/// nibbles, and they all have the same length, so no key ends inside the trie.
fn encode_node(entries: &[(Vec<u8>, Vec<u8>)], depth: usize) -> Vec<u8> {
    let (first_key, first_value) = &entries[0];

    // One entry: a leaf with the rest of the key.
    if entries.len() == 1 {
        let mut payload = rlp_bytes(&hex_prefix(&first_key[depth..], true));
        payload.extend(rlp_bytes(first_value));
        return rlp_list(&payload);
    }

    // The keys are sorted, so the nibbles that all the keys share are the nibbles that the
    // first key and the last key share. A shared part becomes an extension node.
    let last_key = &entries[entries.len() - 1].0;
    let shared = first_key[depth..]
        .iter()
        .zip(&last_key[depth..])
        .take_while(|(a, b)| a == b)
        .count();
    if shared > 0 {
        let mut payload = rlp_bytes(&hex_prefix(&first_key[depth..depth + shared], false));
        payload.extend(node_reference(encode_node(entries, depth + shared)));
        return rlp_list(&payload);
    }

    // No shared nibble: a branch node with one child for each value of the next nibble.
    // The keys are sorted, so the entries of one child are next to each other.
    let mut payload = Vec::new();
    let mut rest = entries;
    for nibble in 0..16u8 {
        let count = rest
            .iter()
            .take_while(|(key, _)| key[depth] == nibble)
            .count();
        if count == 0 {
            payload.extend(rlp_bytes(&[]));
        } else {
            payload.extend(node_reference(encode_node(&rest[..count], depth + 1)));
        }
        rest = &rest[count..];
    }
    // The 17th item is the value of a key that ends at this node. No key ends here.
    payload.extend(rlp_bytes(&[]));
    rlp_list(&payload)
}

/// How a parent node refers to a child node. A child encoding of less than 32 bytes is put
/// in the parent as it is. A longer one is replaced by its hash.
fn node_reference(encoded: Vec<u8>) -> Vec<u8> {
    if encoded.len() < 32 {
        encoded
    } else {
        rlp_bytes(keccak256(&encoded).as_slice())
    }
}

/// The hex-prefix encoding of a path of nibbles (yellow paper, appendix C). The first nibble
/// is a flag: +2 for a leaf, +1 if the path has an odd number of nibbles. An odd path puts its
/// first nibble next to the flag. An even path adds a 0 nibble after the flag.
fn hex_prefix(nibbles: &[u8], is_leaf: bool) -> Vec<u8> {
    let odd = nibbles.len() % 2 == 1;
    let flag = (u8::from(is_leaf) << 1) | u8::from(odd);
    let mut out = Vec::with_capacity(nibbles.len() / 2 + 1);
    let rest = if odd {
        out.push((flag << 4) | nibbles[0]);
        &nibbles[1..]
    } else {
        out.push(flag << 4);
        nibbles
    };
    out.extend(rest.chunks(2).map(|pair| (pair[0] << 4) | pair[1]));
    out
}
