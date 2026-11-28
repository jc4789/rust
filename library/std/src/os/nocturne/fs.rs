//! C: の項目の欄（`struct kabi_entry`）。

#![stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]

use crate::fs::Metadata;
use crate::sys::AsInner;

/// `Metadata` の Nocturne の欄。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
pub impl(self) trait MetadataExt {
    /// C: の上の項目そのものの番号。移しても変わらず、別の項目に使われない。リンクが無いので、綴りの
    /// 違う二つのパスが同じ項目かはこれで分かる。
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    fn id(&self) -> u64;

    /// 名前の持ち主の利用者の番号。
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    fn owner(&self) -> u32;
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl MetadataExt for Metadata {
    fn id(&self) -> u64 {
        self.as_inner().id()
    }

    fn owner(&self) -> u32 {
        self.as_inner().owner()
    }
}
