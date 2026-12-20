//! The precompiled contracts of Frontier. They are at the addresses 0x1 to 0x4 and have no
//! code in the state. A frame that runs at one of these addresses runs native code.
//!
//! Each precompile has its own gas cost (Frontier). `words = ceil(input length / 32)`:
//! ECRECOVER 3000, SHA256 60 + 12 per word, RIPEMD160 600 + 120 per word, IDENTITY 15 + 3 per word.
//! When the frame cannot pay the cost, the frame fails (out of gas).

use alloy::primitives::{Address, B256, Bytes, keccak256};
use k256::ecdsa::{RecoveryId, Signature, VerifyingKey};
use ripemd::Ripemd160;
use sha2::{Digest, Sha256};

/// Runs the precompile at `address` with `input`. Gives `None` if `address` is not a
/// precompile. If not, it gives the output and the gas that the precompile used. The caller
/// must charge that gas. A precompile cannot fail in another way than out of gas.
pub fn run(address: Address, input: &[u8]) -> Option<(Bytes, u64)> {
    // A precompile address has 19 bytes of 0, then the number of the precompile.
    let (prefix, last) = address.0.split_at(19);
    if prefix.iter().any(|byte| *byte != 0) {
        return None;
    }
    // The number of 32-byte words in the input, rounded up.
    let words = input.len().div_ceil(32) as u64;
    match last[0] {
        0x01 => Some((ecrecover(input), 3000)),
        0x02 => Some((Bytes::copy_from_slice(&Sha256::digest(input)), 60 + 12 * words)),
        0x03 => {
            // The 20-byte hash is in the last 20 bytes of a 32-byte word.
            let mut word = [0u8; 32];
            word[12..].copy_from_slice(&Ripemd160::digest(input));
            Some((Bytes::copy_from_slice(&word), 600 + 120 * words))
        }
        0x04 => Some((Bytes::copy_from_slice(input), 15 + 3 * words)),
        _ => None,
    }
}

/// The input is `hash (32) | v (32) | r (32) | s (32)`. A shorter input is filled with 0 on
/// the right. The output is the address of the signer in the last 20 bytes of a 32-byte word.
/// If the signature is not valid, the output is empty (the frame does not fail).
pub fn ecrecover(input: &[u8]) -> Bytes {
    let mut data = [0u8; 128];
    let len = input.len().min(128);
    data[..len].copy_from_slice(&input[..len]);
    let (hash, v, rs) = (&data[0..32], &data[32..64], &data[64..128]);

    // `v` is a full word. It must be 27 or 28. All other bytes must be 0.
    if v[..31].iter().any(|byte| *byte != 0) || !matches!(v[31], 27 | 28) {
        return Bytes::new();
    }
    let mut recovery_id = v[31] - 27;

    // `from_slice` refuses r or s that is 0 or not less than the curve order.
    let Ok(mut signature) = Signature::from_slice(rs) else {
        return Bytes::new();
    };
    // Frontier accepts a high `s` here. k256 recovers only with a low `s`. Use `n - s` and
    // change the parity bit: this gives the same public key.
    if let Some(normalized) = signature.normalize_s() {
        signature = normalized;
        recovery_id ^= 1;
    }
    let Some(recovery_id) = RecoveryId::from_byte(recovery_id) else {
        return Bytes::new();
    };
    let Ok(key) = VerifyingKey::recover_from_prehash(hash, &signature, recovery_id) else {
        return Bytes::new();
    };

    // The address is the last 20 bytes of the keccak256 hash of the public key (64 bytes,
    // without the 0x04 prefix of the uncompressed form).
    let point = key.to_encoded_point(false);
    let key_hash: B256 = keccak256(&point.as_bytes()[1..]);
    let mut word = [0u8; 32];
    word[12..].copy_from_slice(&key_hash[12..]);
    Bytes::copy_from_slice(&word)
}
