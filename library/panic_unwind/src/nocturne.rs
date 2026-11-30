//! Nocturne のパニック：中核のライブラリーの巻き戻し（Nocturne の docs/nocturne-native-abi.md の §0「例外の受け渡し」）。
//!
//! パニックは、頭に `n_unwind_exception` を置いた例外を `n_unwind_raise` で投げる。巻き戻しのコードは、記録と言語の
//! 表だけを読んで捕まえるフレームを探す。Rust の関数の捕捉（`catch_unwind` の着地）はどの型も捕まえる項で、片付けも
//! 型を持たないので、型を照らす関数は使われない。捕まえた時、着地の `rax` が例外のアドレスで、それが `cleanup` に届く。

use alloc::boxed::Box;
use alloc::panicking::PanicPayload;
use core::any::Any;
use core::ptr;

use unwind as uw;

// 一つのプロセスに std がいくつもある時（std を静的に結んだイメージが複数ある時。例外はイメージをまたいで伝わる）、
// この static のアドレスで、この std が投げた例外とほかの std が投げた例外を見分ける。
static CANARY: u8 = 0;

// 先頭の二つの欄（`n_unwind_exception` と `canary`）の並びは、ほかの版の std も読むので変えない。
#[repr(C)]
struct Exception {
    header: uw::n_unwind_exception,
    canary: *const u8,
    cause: Box<dyn Any + Send>,
}

/// `n_unwind_raise` が戻った（捕まえるフレームが無い）時の値。std はこれを受けてプロセスを終える。スタックは投げた時の
/// ままなので、落ちた時の記録には投げた所のスタックが残る。
const NO_CATCHER: u32 = 1;

pub(crate) fn panic(data: &mut dyn PanicPayload) -> u32 {
    let exception = Box::new(Exception {
        header: uw::n_unwind_exception {
            language: uw::N_UNWIND_LANGUAGE_RUST,
            discard,
            target: 0,
            reserved: 0,
        },
        canary: &CANARY,
        cause: data.take_box(),
    });
    let exception = Box::into_raw(exception) as *mut uw::n_unwind_exception;
    // SAFETY: 例外は頭の欄が埋まった、生きている箱。捕まえる側が `cleanup` か `discard` で持ち主になる。
    unsafe { uw::n_unwind_raise(exception) };
    NO_CATCHER
}

/// ほかのランタイムのコードが、捕まえた Rust の例外を捨てる時に呼ぶ。Rust のパニックは投げ直されずに捨てられては
/// ならないので、箱を壊してからプロセスを終える。
unsafe extern "C" fn discard(exception: *mut uw::n_unwind_exception) {
    // SAFETY: `discard` を持つ例外は、どれもこの std の `panic` が作った箱。
    let _: Box<Exception> = unsafe { Box::from_raw(exception as *mut Exception) };
    super::__rust_drop_panic();
}

pub(crate) unsafe fn cleanup(ptr: *mut u8) -> Box<dyn Any + Send> {
    unsafe {
        let exception = ptr as *mut uw::n_unwind_exception;
        if (*exception).language != uw::N_UNWIND_LANGUAGE_RUST {
            // ほかのランタイムの例外：捕まえた例外は捕まえたランタイムの物なので、`discard` で捨ててから終える。
            ((*exception).discard)(exception);
            super::__rust_foreign_exception();
        }

        let exception = exception.cast::<Exception>();
        // ほかの std の例外かもしれないので、`canary` の欄だけを読む。
        let canary = (&raw const (*exception).canary).read();
        if !ptr::eq(canary, &CANARY) {
            // ほかの std の例外。`discard` はその std の `__rust_drop_panic` を呼んで「投げ直すべき」という紛らわしい
            // 文を出すので、呼ばずに外の例外として終える。
            super::__rust_foreign_exception();
        }

        Box::from_raw(exception).cause
    }
}
