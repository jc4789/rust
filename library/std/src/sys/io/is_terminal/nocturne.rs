use crate::os::nocturne::io::{AsHandle, AsRawHandle};

/// 起動元が端末へつながると言った標準の流れか（`struct n_launch` の `terminal`、`n_terminal`）。
pub fn is_terminal(handle: &impl AsHandle) -> bool {
    unsafe { libc::n_terminal(crate::sys::pal::handle(handle.as_handle().as_raw_handle())) != 0 }
}
