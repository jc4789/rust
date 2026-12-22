//! Nocturne の巻き戻し（Nocturne の docs/nocturne-native-abi.md の §0「巻き戻しの表と例外」「例外の受け渡し」）。
//!
//! 巻き戻しのコードは中核のライブラリー `core.NLIB` の中にあり、どの言語のランタイムにも属さない。C++ と Rust の
//! フレームが混ざったスタックを一つのコードが戻す。ここは、その見出し `nocturne/core/unwind.h` の宣言である。

#![allow(non_camel_case_types)]

/// 例外の頭。投げるランタイムが作り、自分の例外の先頭に置く。
#[repr(C)]
pub struct n_unwind_exception {
    /// 投げたランタイムの言語の印（ASCII の 8 byte、残りは 0）。
    pub language: u64,
    /// 巻き戻しのコードが書く：捕まえるフレームの上端。
    pub target: u64,
}

/// Rust の印 `"Rust"`。
pub const N_UNWIND_LANGUAGE_RUST: u64 = u64::from_le_bytes(*b"Rust\0\0\0\0");

// `n_unwind_raise` と `n_unwind_resume` は、捕まえるか片付けるフレームへ巻き戻しで移るので、呼び出しから例外が出る
// 関数として宣言する（`C-unwind`）。
#[link(name = "core")]
unsafe extern "C-unwind" {
    /// 例外を投げる。捕まえるフレームが無ければ戻り、スタックは投げた時のままである。投げ直しは、同じ例外で
    /// もう一度呼ぶ。
    pub fn n_unwind_raise(exception: *mut n_unwind_exception);
    /// 片付けの着地のコードの終わりに呼び、呼んだ関数のフレームから片付ける段を続ける。
    pub fn n_unwind_resume(exception: *mut n_unwind_exception) -> !;
}
