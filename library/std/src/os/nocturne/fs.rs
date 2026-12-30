//! ストアのノードとファイル：情報（`struct n_store_info`）と、ハンドル。

#![stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]

use crate::fs::Metadata;
use crate::io;
use crate::os::nocturne::io::OwnedHandle;
use crate::path::Path;
use crate::sys::{AsInner, complete_path, open_store};

/// `path` のノードかファイルを、このプロセスが持つハンドルの下から、権利 `access`（`N_STORE_ACCESS_*`）で開く。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
pub fn open_handle<P: AsRef<Path>>(path: P, access: u64) -> io::Result<OwnedHandle> {
    open_store(&complete_path(path.as_ref())?, access, 0, None)
}

/// `Metadata` の Nocturne の欄。
#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
pub impl(self) trait MetadataExt {
    /// ボリュームの上のノード番号（`node_id`）。移しても変わらず、別の物に使われない。
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    fn id(&self) -> u64;

    /// 属するボリュームの番号（`volume_id`）。
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    fn volume_id(&self) -> u64;

    /// ノードまたはファイルの型の名前（`"file"`, `"node_general"`, `"node_program"` など）。
    #[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
    fn node_type(&self) -> &str;
}

#[stable(feature = "nocturne_ext", since = "CURRENT_RUSTC_VERSION")]
impl MetadataExt for Metadata {
    fn id(&self) -> u64 {
        self.as_inner().id()
    }

    fn volume_id(&self) -> u64 {
        self.as_inner().volume_id()
    }

    fn node_type(&self) -> &str {
        self.as_inner().node_type()
    }
}
