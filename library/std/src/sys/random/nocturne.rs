//! システムの乱数（`n_random`）。

pub fn fill_bytes(bytes: &mut [u8]) {
    if bytes.is_empty() {
        return;
    }
    let r = unsafe { libc::n_random(bytes.as_mut_ptr(), bytes.len() as u64) };
    assert!(r >= 0, "n_random failed: {r}");
}
