use crate::os::nocturne::io::{AsHandle, AsRawHandle};

/// 起動元が端末へつながると言った標準の流れか（`struct kabi_launch` の `terminal`、`n_terminal`）。
pub fn is_terminal(handle: &impl AsHandle) -> bool {
    unsafe { libc::n_terminal(handle.as_handle().as_raw_handle()) }
}
