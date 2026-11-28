//! システムの乱数（`n_random`）。

pub fn fill_bytes(mut bytes: &mut [u8]) {
    while !bytes.is_empty() {
        let n = unsafe { libc::n_random(bytes.as_mut_ptr(), bytes.len()) };
        assert!(n > 0, "n_random failed: {n}");
        bytes = &mut bytes[n as usize..];
    }
}
