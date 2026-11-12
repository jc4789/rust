//! Nocturne OS：自前のネイティブ ABI を持つ OS。UNIX でも POSIX でもないので `families` は空。
//!
//! プログラムは一つの静的な像（Nocturne の `common/image_format.h`）。Nocturne の clang の driver が
//! 結合を持つ：`crt1.o`、C ライブラリー（`-lc`）、compiler-rt の builtins、`user.ld`、`--eh-frame-hdr`、
//! `--gc-sections`、そして lld の後に変換の道具 `image` で像を書く。だから rustc は C のプログラムと同じく
//! `clang` を結合の道具として起こし、driver の既定のライブラリーを残す。libunwind は crate unwind が結ぶ。
//!
//! `-shared` の結合は利用者の空間の像（N_IMAGE_LIBRARY）になる：走るプログラムが写し、入口を呼んで表を一つ
//! 受け取る（libc の `n_library_open`）。名で引く輸入も輸出も無いので、Rust の dylib（プログラムを結ぶ相手）は
//! 作れず、proc-macro（rustc が読む）と cdylib（像の表を自分で `__image_exports` に置く）だけがある。

use crate::spec::{Cc, LinkerFlavor, Lld, Os, PanicStrategy, RelocModel, TargetOptions, TlsModel};

pub(crate) fn opts() -> TargetOptions {
    // Windows の上の clang の既定の target は Nocturne ではない：いつも言う。
    let pre_link_args =
        TargetOptions::link_args(LinkerFlavor::Gnu(Cc::Yes, Lld::No), &["--target=x86_64-unknown-nocturne"]);
    TargetOptions {
        os: Os::Nocturne,
        linker: Some("clang".into()),
        linker_flavor: LinkerFlavor::Gnu(Cc::Yes, Lld::No),
        pre_link_args,
        no_default_libraries: false,
        executables: true,
        dynamic_linking: true,
        // 利用者の空間の像の名は頭に `lib` を付けず、拡張子 `.library`：proc-macro の crate `pm` は `pm.library`。
        // 静的な archive（`.a`）と rlib は組みの道具の形式で、像ではない。
        dll_prefix: "".into(),
        dll_suffix: ".library".into(),
        rust_dylibs: false,
        // 像は C ライブラリーの写しを自分で持つ。
        crt_static_allows_dylibs: true,
        has_thread_local: true,
        // 利用者の空間の像（N_IMAGE_LIBRARY）は位置に依らない。プログラムへの結合では lld が普通の形へ緩める。
        relocation_model: RelocModel::Pic,
        tls_model: TlsModel::GeneralDynamic,
        position_independent_executables: false,
        static_position_independent_executables: false,
        crt_static_default: true,
        crt_static_respected: false,
        // 巻き戻しは libunwind が user.ld の名づけた `.eh_frame_hdr` で表を探す。
        panic_strategy: PanicStrategy::Unwind,
        default_uwtable: true,
        eh_frame_header: true,
        ..Default::default()
    }
}
