//! VNC Authentication (RFC 6143 §7.2.2): DES-encrypt the server's 16-byte challenge with the
//! password (first 8 bytes, zero padded) as the key, each key byte bit-reversed.

use des::Des;
use des::cipher::{BlockCipherEncrypt, KeyInit};

pub(crate) fn response(password: &[u8], challenge: &[u8; 16]) -> [u8; 16] {
    let mut key = [0u8; 8];
    for (k, p) in key.iter_mut().zip(password) {
        *k = p.reverse_bits();
    }
    let cipher = Des::new_from_slice(&key).expect("DES key is 8 bytes");
    key.fill(0);
    let mut out = *challenge;
    for block in out.as_chunks_mut::<8>().0 {
        cipher.encrypt_block(block.into());
    }
    out
}
