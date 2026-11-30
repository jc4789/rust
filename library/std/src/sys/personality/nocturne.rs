//! Nocturne の型を照らす関数（Nocturne の docs/nocturne-native-abi.md の §0「例外の受け渡し」の `handler`）。
//!
//! 巻き戻しのコードは中核のライブラリーにあり、言語の表（`sites` と `action` の鎖）を自分で読む。言語のランタイムが
//! 答えるのは「この例外は、この型の捕捉に入るか」だけである。Rust の関数の捕捉は、`catch_unwind` の着地（どの型も
//! 捕まえる項。言語の表の `types` の欄が 0）と片付け（型を持たない）だけなので、巻き戻しのコードがこの関数を呼ぶ場所は
//! 無く、§0 は Rust の関数の `handler` を 0 でよいとする。それでも LLVM の IR は着地を持つ関数に personality の関数を
//! 求めるので、その関数としてこれを置く。戻り値は §0 のとおり `uint64_t`。

#![forbid(unsafe_op_in_unsafe_fn)]

use crate::ffi::c_void;

/// §0 の `handler`。Rust には型を照らす捕捉が無いので、どの例外とどの型の組にも「捕まえない」（0）を返す。§0 の
/// とおり、自分のランタイムの例外でない時も 0 である。
#[lang = "eh_personality"]
unsafe extern "C" fn rust_eh_personality(
    _exception: *mut unwind::n_unwind_exception,
    _type: *const c_void,
) -> u64 {
    0
}
