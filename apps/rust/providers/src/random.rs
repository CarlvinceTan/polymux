//! Random bytes for names that only have to avoid colliding: a connection ID and
//! a credential generation.

use std::io::Read;

/// Fills `bytes` from the system source, as Go's `crypto/rand.Read` does. False
/// means no bytes, which is what Go leaves behind when it fails.
pub fn fill(bytes: &mut [u8]) -> bool {
    let Ok(mut random) = std::fs::File::open("/dev/urandom") else {
        return false;
    };
    random.read_exact(bytes).is_ok()
}
