//! Nocturne の例外の捕捉。
//!
//! 例外を捕まえるフレームは、`catch_unwind` を呼び出した関数自身である。その関数のスコープのテーブルに、`run` の呼び出しの場所と、どの
//! 例外も捕まえる節を一つ置く。例外が来ると、アンワインドのコードはその場所の着地へ移り、着地の値の一つ目に例外のアドレスを渡す。

use rustc_codegen_ssa::mir::operand::OperandRef;
use rustc_codegen_ssa::traits::*;
use rustc_middle::ty::Ty;
use rustc_middle::ty::layout::FnAbiOf;
use rustc_target::callconv::FnAbi;

use crate::abi::FnAbiLlvmExt;
use crate::builder::{Builder, landing_pad_type};
use crate::llvm::Value;

/// `run(data)` を呼び出す。例外が出れば捕まえて `caught(data, 例外)` を呼び出し、真を返す。
pub(crate) fn catch_unwind<'ll, 'tcx>(
    bx: &mut Builder<'_, 'll, 'tcx>,
    run: &OperandRef<'tcx, &'ll Value>,
    data: &OperandRef<'tcx, &'ll Value>,
    caught: &OperandRef<'tcx, &'ll Value>,
) -> &'ll Value {
    let cx = bx.cx;
    let abi = |pointer: &OperandRef<'tcx, &'ll Value>| -> &FnAbi<'tcx, Ty<'tcx>> {
        cx.fn_abi_of_fn_ptr(pointer.layout.ty.fn_sig(cx.tcx), Default::default())
    };
    let (run_abi, run_type) = (abi(run), abi(run).llvm_type(cx));
    let data = data.immediate();
    if !cx.tcx.sess.panic_strategy().unwinds() {
        bx.call(run_type, None, Some(run_abi), run.immediate(), ReturnSlot::Direct, &[data], None, None);
        return bx.const_bool(false);
    }

    let site = bx.llbb();
    let place = bx.get_dbg_loc();
    let start = |bx: &mut Builder<'_, 'll, 'tcx>, block| {
        bx.switch_to_block(block);
        if let Some(place) = place {
            bx.set_dbg_loc(place);
        }
    };
    let landing = bx.append_sibling_block("caught");
    let done = bx.append_sibling_block("ran");
    bx.set_personality_fn(bx.eh_personality());
    bx.invoke(run_type, None, Some(run_abi), run.immediate(), ReturnSlot::Direct, &[data], done, landing, None, None);

    start(bx, landing);
    let landed = bx.landing_pad(landing_pad_type(cx), bx.eh_personality(), 1);
    bx.add_clause(landed, bx.const_null(bx.type_ptr()));
    let exception = bx.extract_value(landed, 0);
    let (caught_abi, caught_type) = (abi(caught), abi(caught).llvm_type(cx));
    let received = [data, exception];
    bx.call(caught_type, None, Some(caught_abi), caught.immediate(), ReturnSlot::Direct, &received, None, None);
    let landing_end = bx.llbb();
    bx.br(done);

    start(bx, done);
    bx.phi(bx.type_i1(), &[bx.const_bool(false), bx.const_bool(true)], &[site, landing_end])
}
