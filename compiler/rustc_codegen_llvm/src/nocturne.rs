//! Nocturne のネイティブ ABI の例外の、コード生成。

use rustc_codegen_ssa::common::ReturnSlot;
use rustc_codegen_ssa::traits::*;
use rustc_hir as hir;
use rustc_middle::ty::layout::FnAbiOf;
use rustc_middle::ty::{self, Ty};

use crate::builder::{Builder, landing_pad_type};
use crate::intrinsic::gen_fn;
use crate::llvm::Value;

/// `run(data)` を呼ぶ。例外が出れば捕まえて `caught(data, 例外)` を呼び、真を返す。`run_ty` と `caught_ty` は、二つの関数の
/// ポインターの型。
///
/// 捕まえるフレームは、`data` の型ごとの小さな関数である。その関数の呼び出しの場所には、どの例外も捕まえる節が一つある。着地の時の
/// 例外の番地は、着地の値の一つ目にある。
pub(crate) fn catch_unwind<'ll, 'tcx>(
    bx: &mut Builder<'_, 'll, 'tcx>,
    [run, data, caught]: [&'ll Value; 3],
    [run_ty, data_ty, caught_ty]: [Ty<'tcx>; 3],
) -> &'ll Value {
    let cx = bx.cx;
    let tcx = cx.tcx;
    let run_abi = cx.fn_abi_of_fn_ptr(run_ty.fn_sig(tcx), ty::List::empty());
    if !tcx.sess.panic_strategy().unwinds() {
        bx.call(run_abi.llvm_type(cx), None, Some(run_abi), run, ReturnSlot::Direct, &[data], None, None);
        return bx.const_bool(false);
    }

    let sig = ty::Binder::dummy(tcx.mk_fn_sig_rust_abi(
        [run_ty, data_ty, caught_ty],
        tcx.types.bool,
        hir::Safety::Unsafe,
    ));
    let name = format!("nocturne_catch.{:x}", tcx.type_id_hash(data_ty));
    let frame = cx.get_defined_value(&name).unwrap_or_else(|| {
        let (_, frame) = gen_fn(cx, &name, sig, &mut |mut bx| {
            let [run, data, caught] = [0, 1, 2].map(|index| bx.get_param(index));
            let done = bx.append_sibling_block("done");
            let landing = bx.append_sibling_block("landing");
            bx.invoke(
                run_abi.llvm_type(cx),
                None,
                Some(run_abi),
                run,
                ReturnSlot::Direct,
                &[data],
                done,
                landing,
                None,
                None,
            );

            bx.switch_to_block(done);
            bx.ret(bx.const_bool(false));

            bx.switch_to_block(landing);
            let landed = bx.landing_pad(landing_pad_type(cx), bx.eh_personality(), 1);
            bx.add_clause(landed, bx.const_null(bx.type_ptr()));
            let exception = bx.extract_value(landed, 0);
            let caught_abi = cx.fn_abi_of_fn_ptr(caught_ty.fn_sig(tcx), ty::List::empty());
            bx.call(
                caught_abi.llvm_type(cx),
                None,
                Some(caught_abi),
                caught,
                ReturnSlot::Direct,
                &[data, exception],
                None,
                None,
            );
            bx.ret(bx.const_bool(true));
        });
        frame
    });
    let abi = cx.fn_abi_of_fn_ptr(sig, ty::List::empty());
    bx.call(abi.llvm_type(cx), None, None, frame, ReturnSlot::Direct, &[run, data, caught], None, None)
}
