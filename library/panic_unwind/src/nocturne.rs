//! Nocturne のパニック：中核のライブラリーの巻き戻し（Nocturne の docs/nocturne-native-abi.md の §0「例外の受け渡し」）。
//!
//! パニックは、頭に `n_unwind_exception` を置いた例外を `n_unwind_raise` で投げる。巻き戻しのコードは、記録と言語の
//! 表だけを読んで捕まえるフレームを探す。Rust の関数の捕捉（`catch_unwind` の着地）はどの型も捕まえる項で、片付けも
//! 型を持たないので、型を照らす関数は使われない。捕まえた時、着地の `rax` が例外のアドレスで、それが `cleanup` に届く。
//! ほかのランタイムが Rust の例外を捕まえて捨てる時に呼ぶ関数は、イメージの表 LANGUAGES の項 `LANGUAGE` が持つ。

use alloc::boxed::Box;
use alloc::panicking::PanicPayload;
use core::any::Any;

use unwind as uw;

// Rust のランタイム（std と panic のランタイムを持つ rust.NLIB）は、一つの番地の空間に一つ（印 "Rust" の LANGUAGES の
// 項を持つイメージは一つ：docs/nos.md の 3.8）。印が "Rust" の例外は、どれもこのランタイムが作った物である。
#[repr(C)]
struct Exception {
    header: uw::n_unwind_exception,
    cause: Box<dyn Any + Send>,
}

/// `n_unwind_raise` が戻った（捕まえるフレームが無い）時の値。std はこれを受けてプロセスを終える。スタックは投げた時の
/// ままなので、落ちた時の記録には投げた所のスタックが残る。
const NO_CATCHER: u32 = 1;

pub(crate) fn panic(data: &mut dyn PanicPayload) -> u32 {
    let exception = Box::new(Exception {
        header: uw::n_unwind_exception { language: uw::N_UNWIND_LANGUAGE_RUST, target: 0 },
        cause: data.take_box(),
    });
    let exception = Box::into_raw(exception) as *mut uw::n_unwind_exception;
    // SAFETY: 例外は頭の欄が埋まった、生きている箱。捕まえる側が `cleanup` か `discard` で持ち主になる。
    unsafe { uw::n_unwind_raise(exception) };
    NO_CATCHER
}

/// Rust のランタイムの、表 LANGUAGES の項（コンパイラーが lang item `eh_language` を表の項にする）。
#[lang = "eh_language"]
static LANGUAGE: uw::nos_language = uw::nos_language { mark: uw::N_UNWIND_LANGUAGE_RUST, discard };

/// ほかのランタイムのコードが、捕まえた Rust の例外を捨てる時に、巻き戻しのコードが呼ぶ。Rust のパニックは投げ直されずに
/// 捨てられてはならないので、箱を壊してからプロセスを終える。
unsafe extern "C" fn discard(exception: *mut uw::n_unwind_exception) {
    // SAFETY: 印 "Rust" の例外は、どれもこの番地の空間の一つの Rust のランタイムの `panic` が作った箱（印を持つ
    // イメージは、一つの番地の空間に一つ）。
    let _: Box<Exception> = unsafe { Box::from_raw(exception as *mut Exception) };
    super::__rust_drop_panic();
}

pub(crate) unsafe fn cleanup(ptr: *mut u8) -> Box<dyn Any + Send> {
    unsafe {
        let exception = ptr as *mut uw::n_unwind_exception;
        if (*exception).language != uw::N_UNWIND_LANGUAGE_RUST {
            // ほかのランタイムの例外：使い終わったので、投げたランタイムの捨てる関数で捨ててから終える。
            uw::n_unwind_discard(exception);
            super::__rust_foreign_exception();
        }

        Box::from_raw(exception.cast::<Exception>()).cause
    }
}
