use crate::os::nocturne::io::AsHandle;

/// Nocturne はテレタイプ端末を持たない。
pub fn is_terminal(_handle: &impl AsHandle) -> bool {
    false
}
