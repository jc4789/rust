//! Nocturne OS：自前のネイティブ ABI を持つ OS。UNIX でも POSIX でもないので `families` は空。
//!
//! オブジェクト、アーカイブ、イメージは .NOS（Nocturne の docs/nos.md）。rustc は C のプログラムと同じく clang の
//! Nocturne の driver を結合の道具として起こし、driver が SDK の crt1.o、C ライブラリー（`-lc`）、compiler-rt の
//! builtins、libunwind を足して nos-link を呼ぶ。実行ファイルは program、cdylib と proc-macro は library
//! （`-shared`）で、library のエクスポートは rustc が書く nos-link の一覧（プロバイダーは crate の名）。nos-link は
//! プログラムの名前をプログラムの中だけで解決するので、Rust の dylib（プログラムが結ぶ相手）は作らない。

use crate::spec::{
    BinaryFormat, Cc, LinkerFlavor, Os, PanicStrategy, RelocModel, TargetOptions, TlsModel,
};

pub(crate) fn opts() -> TargetOptions {
    TargetOptions {
        os: Os::Nocturne,
        binary_format: BinaryFormat::Nos,
        archive_format: "nos".into(),
        linker: Some("clang".into()),
        linker_flavor: LinkerFlavor::Nos(Cc::Yes),
        no_default_libraries: false,
        executables: true,
        dynamic_linking: true,
        rust_dylibs: false,
        // イメージの拡張子は種類ごと：プログラムは <名>.NOS、ライブラリー（cdylib と proc-macro）は <名>.NLIB
        // （docs/nos.md の 10 章）。オブジェクト、アーカイブ、rlib は組みの道具の形式で、名は .o、.a、.rlib のまま。
        exe_suffix: ".NOS".into(),
        dll_prefix: "".into(),
        dll_suffix: ".NLIB".into(),
        // C ライブラリーはいつもイメージの中に結ぶ写し（SDK の libc.a）。
        crt_static_default: true,
        crt_static_respected: true,
        crt_static_allows_dylibs: true,
        has_thread_local: true,
        // TLS のシンボルはエクスポートにならない（docs/nos.md の 5.5）。
        dll_tls_export: false,
        // 同じオブジェクトをプログラムにもライブラリーにも結ぶので位置に依らないコード：TLS は TLS の
        // ディスクリプターで参照し、プログラムに結ぶ時は nos-link が固定のオフセットに書き換える（docs/nos.md の 5.5）。
        relocation_model: RelocModel::Pic,
        tls_model: TlsModel::GeneralDynamic,
        position_independent_executables: true,
        static_position_independent_executables: true,
        // 巻き戻しは libunwind が、イメージのアンワインドの索引（nos-link が FDE から作る）で表を引く。
        panic_strategy: PanicStrategy::Unwind,
        default_uwtable: true,
        ..Default::default()
    }
}
