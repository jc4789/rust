//! Nocturne の巻き戻し（Nocturne の docs/nocturne-native-abi.md の §0「巻き戻しの表と例外」「例外の受け渡し」）。
//!
//! 巻き戻しのコードは中核のライブラリー `core.NLIB`（プロバイダー `nocturne.core` の分野 `unwind`）の中にあり、どの言語の
//! ランタイムにも属さない。C++ と Rust のフレームが混ざったスタックを一つのコードが戻す。ここは、その関数と構造体の
//! 宣言である。`core.NLIB` はどのイメージもリンクの入力にするので、`#[link]` は要らない。

#![allow(non_camel_case_types)]

/// 例外の頭。投げるランタイムが作り、自分の例外の先頭に置く（32 byte）。
#[repr(C)]
pub struct n_unwind_exception {
    /// 投げたランタイムの印（ASCII の 8 byte、残りは 0）。ランタイムは、自分の例外かどうかをこれで見分ける。
    pub language: u64,
    /// 例外を作ったランタイムでないコードが、捕まえた例外を捨てる時に呼ぶ。
    pub discard: unsafe extern "C" fn(exception: *mut n_unwind_exception),
    /// 巻き戻しのコードが書く：捕まえるフレームの F。
    pub target: u64,
    /// 0。
    pub reserved: u64,
}

/// 一つのフレームの、呼び出しの場所での状態。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct n_unwind_frame {
    /// その呼び出しの戻りのアドレス。
    pub rip: u64,
    pub rsp: u64,
    pub rbx: u64,
    pub rbp: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
}

/// Rust のランタイムの印 `"Rust"`。
pub const N_UNWIND_LANGUAGE_RUST: u64 = u64::from_le_bytes(*b"Rust\0\0\0\0");

// `n_unwind_raise` と `n_unwind_resume` は、捕まえるか片付けるフレームへ巻き戻しで移るので、呼び出しから例外が出る
// 関数として宣言する（`C-unwind`）。そうしないと、呼ぶ側の呼び出しの場所が言語の表の `sites` に入らず、そこへ届いた
// 巻き戻しはプロセスを終える。
unsafe extern "C-unwind" {
    /// 例外を投げる。捕まえるフレームが無ければ戻り、スタックは投げた時のままである。
    pub fn n_unwind_raise(exception: *mut n_unwind_exception);
    /// 片付けの着地のコードの終わりに呼び、呼んだ関数のフレームから片付ける段を続ける。
    pub fn n_unwind_resume(exception: *mut n_unwind_exception) -> !;
}

unsafe extern "C" {
    /// 呼んだ関数の、その呼び出しの直後の状態を書く。
    pub fn n_unwind_capture(frame: *mut n_unwind_frame);
    /// `frame` を一つ外のフレームの状態に書き換える。記録の無いアドレスでは `-N_ERR_NOT_FOUND` を返し、`frame` を
    /// 変えない。
    pub fn n_unwind_step(frame: *mut n_unwind_frame) -> i64;
}
