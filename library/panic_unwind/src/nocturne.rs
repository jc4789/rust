//! Nocturne のパニック：中核のライブラリーの巻き戻し（Nocturne の docs/nocturne-native-abi.md の §0「例外の受け渡し」）。
//!
//! パニックは、頭に `n_unwind_exception` を置いた例外を `n_unwind_raise` で投げる。巻き戻しのコードは、記録だけを
//! 読んで捕まえるフレームを探す。Rust の関数の捕捉（`catch_unwind` の着地）はどの型も捕まえる項で、片付けも型を
//! 持たないので、型を照らす関数は使われない。捕まえた時、着地の `rax` が例外のアドレスで、それが `cleanup` に届く。

use alloc::boxed::Box;
use alloc::panicking::PanicPayload;
use core::any::Any;
use core::ptr;

use unwind as uw;

// std は、使うイメージごとにその中へ入るので、一つのプロセスに幾つもありうる。この変数の番地で、この写しが投げた例外を、
// ほかの写しが投げた例外から見分ける。
static CANARY: u8 = 0;

// ほかの写し（別の版のコンパイラーが組んだ物もある）が読むので、頭の二つの欄 `header` と `canary` の並びは変えない。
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
        header: uw::n_unwind_exception { language: uw::N_UNWIND_LANGUAGE_RUST, target: 0 },
        canary: &CANARY,
        cause: data.take_box(),
    });
    let exception = Box::into_raw(exception) as *mut uw::n_unwind_exception;
    // SAFETY: 例外は頭の欄が埋まった、生きている箱。捕まえる側が `cleanup` で持ち主になる。
    unsafe { uw::n_unwind_raise(exception) };
    NO_CATCHER
}

pub(crate) unsafe fn cleanup(ptr: *mut u8) -> Box<dyn Any + Send> {
    let exception = ptr as *mut Exception;
    // ほかの言語の例外と、ほかの写しの Rust の例外は、`cause` の形を知らないので捕まえられない。`canary` を読むのは、
    // Rust の例外と分かった後だけ。
    // SAFETY: 例外は、どのランタイムの物も頭に `n_unwind_exception` を持ち、Rust の物は次に `canary` を持つ。
    let ours = unsafe {
        (&raw const (*exception).header.language).read() == uw::N_UNWIND_LANGUAGE_RUST
            && ptr::eq((&raw const (*exception).canary).read(), &CANARY)
    };
    if !ours {
        super::__rust_foreign_exception();
    }
    // SAFETY: この写しの `panic` が作った箱。
    unsafe { Box::from_raw(exception) }.cause
}
