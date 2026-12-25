//! Random bytes for names that only have to avoid colliding: a connection ID and
//! a credential generation.

/// Fills `bytes` from the system source, as Go's `crypto/rand.Read` does. False
/// means no bytes, which is what Go leaves behind when it fails.
#[cfg(not(windows))]
pub fn fill(bytes: &mut [u8]) -> bool {
    use std::io::Read;
    let Ok(mut random) = std::fs::File::open("/dev/urandom") else {
        return false;
    };
    random.read_exact(bytes).is_ok()
}

/// Go's `crypto/rand` reads `ProcessPrng` on Windows.
#[cfg(windows)]
pub fn fill(bytes: &mut [u8]) -> bool {
    use windows_sys::Win32::Security::Cryptography::ProcessPrng;
    unsafe { ProcessPrng(bytes.as_mut_ptr(), bytes.len()) != 0 }
}
