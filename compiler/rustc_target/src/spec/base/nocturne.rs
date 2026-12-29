//! Nocturne：自前のネイティブ ABI（Nocturne の docs/nocturne-native-abi.md）を持つ OS。`families` は空。
//!
//! オブジェクトと実行ファイルとライブラリーは NOS の形式（Nocturne の docs/nos.md）。rustc は nos-link を直に起こす。rlib は crate の全部の
//! オブジェクトを部分リンクした一つの .NOBJ で、メタデータは添付の塊 `rustc` に入れる（5.5）。Rust の `std` と panic の
//! ランタイムは、ほかの crate と同じに、組むイメージの中に入る。イメージが OS から取り込むのは、C の水準の
//! ライブラリー（中核の `core.NLIB` など）だけである。

use crate::spec::{
    BinaryFormat, LinkerFlavor, MergeFunctions, Os, PanicStrategy, RelocModel, TargetOptions,
    TlsModel,
};

pub(crate) fn opts() -> TargetOptions {
    TargetOptions {
        os: Os::Nocturne,
        binary_format: BinaryFormat::Nos,
        linker: Some("nos-link".into()),
        linker_flavor: LinkerFlavor::Nos,
        executables: true,
        dynamic_linking: true,
        // ライブラリーは C の水準の名前をエクスポートする cdylib だけ。Rust の水準の名前と型の配置はコンパイラーごとに
        // 変わるので、それをエクスポートするライブラリー（dylib）は作らない。proc-macro は rustc が読み込むので作る。
        only_cdylib: true,
        // 拡張子は種類ごと（docs/nos.md の 2 章）：プログラムは .NOS、ライブラリーは .NLIB、オブジェクトを束ねた物は
        // 一つの .NOBJ（アーカイブの形式は無い：5.5）。
        exe_suffix: ".NOS".into(),
        dll_prefix: "".into(),
        dll_suffix: ".NLIB".into(),
        staticlib_prefix: "".into(),
        staticlib_suffix: ".NOBJ".into(),
        // C のライブラリーは共有の .NLIB だけで、静的に結ぶ形は無い。
        crt_static_default: false,
        crt_static_respected: false,
        // §0 の `int` は 64 bit（列挙の基の型も）。
        c_int_width: 64,
        // プログラムの入口は `int64_t n_process_entry(const struct n_startup_frame *)`（§5）。引数の文字列の並びは
        // 無く、起動の欄を start の関数へ渡す。中核のライブラリーは入口を照らす間接の呼び出しで呼ぶので、入口は C の宣言の CFI の識別子を持つ（§0
        // 「前向きの CFI」）。
        entry_name: "n_process_entry".into(),
        entry_cfi_encoding: Some("f(*c:t(15:n_startup_frame))->i64".into()),
        entry_frame: true,
        main_needs_argc_argv: false,
        // 全部の間接の呼び出しを、関数の型の識別子で照らす（§0「前向きの CFI」）。
        forward_cfi: true,
        // 識別子は関数に一つなので、中身が同じでも型の違う関数を一つにまとめない。
        merge_functions: MergeFunctions::Disabled,
        has_thread_local: true,
        // スレッドごとのデータはエクスポートにならない（docs/nos.md の 3.6）。
        dll_tls_export: false,
        // rlib と dylib はライブラリーにも結びうるので、スレッドごとのデータは、ファイルの番号の語 `thread_index` から
        // 引く形（3.6）。プログラム（実行ファイル）だけを出す組みは、区画の中の決まった位置で引く（rustc_codegen_llvm の
        // context.rs）。
        relocation_model: RelocModel::Pic,
        tls_model: TlsModel::GeneralDynamic,
        position_independent_executables: true,
        static_position_independent_executables: true,
        // 巻き戻しは中核のライブラリーが、イメージの巻き戻しの表を読んで行う（§0「巻き戻しの表と例外」）。
        panic_strategy: PanicStrategy::Unwind,
        // 巻き戻しの記録は、呼び出しを持つ関数ごとに要る（§0「記録を作る側の規則」）。
        default_uwtable: true,
        // red zone は無い（§0「スタックとフラグ」）。
        disable_redzone: true,
        ..Default::default()
    }
}
