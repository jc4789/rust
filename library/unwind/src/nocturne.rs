//! Nocturne の巻き戻し（Nocturne の docs/nocturne-native-abi.md の §0「巻き戻しの表と例外」「例外の受け渡し」）。
//!
//! 巻き戻しのコードは中核のライブラリー `core.NLIB` の中にあり、どの言語のランタイムにも属さない。C++ と Rust の
//! フレームが混ざったスタックを一つのコードが戻す。ここは、その見出し `nocturne/core/unwind.h` の宣言である。

#![allow(non_camel_case_types)]

use core::ffi::c_void;

/// 例外の頭。投げるランタイムが作り、自分の例外の先頭に置く。関数ポインターを持たない：捨てる関数は、印で、読み込んだ
/// イメージの表 LANGUAGES（Nocturne の docs/nos.md の 3.8）から引く。
#[repr(C)]
pub struct n_unwind_exception {
    /// 投げたランタイムの印（ASCII の 8 byte、残りは 0）。
    pub language: u64,
    /// 巻き戻しのコードが書く：捕まえるフレームの上端。
    pub target: u64,
}

/// 型を照らす関数。捕まえるなら 0 でない値、自分のランタイムの例外でなければ 0。
pub type n_unwind_matcher =
    unsafe extern "C" fn(exception: *mut n_unwind_exception, r#type: *const c_void) -> u64;
/// 自分の例外を捨てる関数（表 LANGUAGES の項が指す）。
pub type n_unwind_discarder = unsafe extern "C" fn(exception: *mut n_unwind_exception);

/// 表 LANGUAGES の項（Nocturne の common/nos.h の `struct nos_language`）。
#[repr(C)]
pub struct nos_language {
    /// 投げたランタイムの印（`n_unwind_exception::language`）。
    pub mark: u64,
    /// ほかのランタイムが捕まえた例外を捨てる関数。
    pub discard: n_unwind_discarder,
}

/// Rust のランタイムの印 `"Rust"`。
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

#[link(name = "core")]
unsafe extern "C" {
    /// ほかのランタイムが投げて、呼んだランタイムが捕まえた例外を、使い終わった時に捨てる。
    pub fn n_unwind_discard(exception: *mut n_unwind_exception);
}
