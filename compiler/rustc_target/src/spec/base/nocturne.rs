//! Nocturne OS：自前のネイティブ ABI を持つ OS。UNIX でも POSIX でもないので `families` は空。
//!
//! オブジェクト、アーカイブ、イメージは .NOS（Nocturne の docs/nos.md）。rustc は C のプログラムと同じく clang の
//! Nocturne の driver を結合の道具として起こし、driver が SDK の crt1.o（プログラムだけ）、中核のライブラリー
//! `core.NLIB`、`libc.a`、compiler-rt の builtins を足して nos-link を呼ぶ。std は静的に結び、OS の機能は libc の結びの
//! 先、`core.NLIB` のエクスポートをインポートで呼ぶ。巻き戻しのコードも `core.NLIB` の中にあり（Nocturne の
//! docs/nocturne-native-abi.md の §0）、`unwind` の crate がその関数を宣言する。実行ファイルは program、cdylib と
//! proc-macro は library（`-shared`）で、エクスポートは rustc が書く nos-link の一覧（プロバイダーは crate の名）。Rust の ABI はコンパイラーの版の間で変わるので、
//! イメージをまたぐ結び付けは C の呼び出し規約の契約だけにし、Rust の dylib は作らない。

use crate::spec::{
    BinaryFormat, Cc, LinkerFlavor, Os, PanicStrategy, RelocModel, RelroLevel, TargetOptions,
    TlsModel,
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
        // C ライブラリーはいつも共有ライブラリー core.NLIB で、静的に結ぶ形は無い（crt-static は偽で、変えられない）。
        crt_static_default: false,
        crt_static_respected: false,
        // イメージの外にありうる関数の呼び出しはサンクを通さずスロットを呼ぶ（clang の -fno-plt と同じ）。行き先が
        // イメージの中なら、nos-link が直接の呼び出しに書き換える。RELOCATED のリージョンはリロケーションの後に
        // 読み取り専用でマップする（docs/nos.md の 5.2）。
        plt_by_default: false,
        relro_level: RelroLevel::Full,
        has_thread_local: true,
        // TLS のシンボルはエクスポートにならない（docs/nos.md の 5.5）。
        dll_tls_export: false,
        // 同じオブジェクトをプログラムにもライブラリーにも結ぶので位置に依らないコード：TLS は TLS の
        // ディスクリプターで参照し、プログラムに結ぶ時は nos-link が固定のオフセットに書き換える（docs/nos.md の 5.5）。
        relocation_model: RelocModel::Pic,
        tls_model: TlsModel::GeneralDynamic,
        position_independent_executables: true,
        static_position_independent_executables: true,
        // 巻き戻しは中核のライブラリーの巻き戻しのコードが、イメージの巻き戻しの表と言語の表を読んで行う（§0
        // 「巻き戻しの表と例外」）。panic はイメージをまたいで伝わるが、捕まえるのは投げた std だけである（ほかの std の
        // 例外は外の例外として扱う）。
        panic_strategy: PanicStrategy::Unwind,
        // 巻き戻しの記録は、呼び出しを持つ関数ごとに要る（§0「記録を作る側の規則」）。パニックは通らない関数
        // （`nounwind`）の中の呼び出しもバックトレースがたどるので、`uwtable` をいつも付けて、LLVM に記録を作らせる。
        default_uwtable: true,
        // red zone は無い（Nocturne の docs/nocturne-native-abi.md の §0「スタックとフラグ」）：プログラムのスレッドには
        // OS が例外を届けるので、カーネルと同じ決まりにする。
        disable_redzone: true,
        ..Default::default()
    }
}
