//! NOS（Nocturne の docs/nos.md）の target の、コード生成の印：エクスポートとインポート（5.2、5.3）、呼び出しの形
//! （3.5）、前向きの CFI の識別子（docs/nocturne-native-abi.md の §0）。

use rustc_abi::CanonAbi;
use rustc_codegen_ssa::back::symbol_export::exported_from_nos_image;
use rustc_hir::def_id::DefId;
use rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrs;
use rustc_middle::ty::{Instance, Ty};
use rustc_sanitizers::kcfi::typeid::nocturne as forward_cfi;
use rustc_span::Symbol;
use rustc_target::callconv::FnAbi;
use rustc_target::callconv::nocturne::{self as abi, ShapeValue};
use rustc_target::spec::BinaryFormat;

use crate::context::CodegenCx;
use crate::llvm::{self, NOSShapeKind, NOSShapeValue, Value};

pub(crate) fn is_nos(cx: &CodegenCx<'_, '_>) -> bool {
    cx.tcx.sess.target.binary_format == BinaryFormat::Nos
}

/// 関数のコードが広い形のコード（§0）か：関数の `#[target_feature]` か、crate の全体の機能が広い形の機能を持つ。
pub(crate) fn wide_code(cx: &CodegenCx<'_, '_>, attrs: Option<&CodegenFnAttrs>) -> bool {
    let feature = Symbol::intern(abi::WIDE_FORM_FEATURE);
    cx.tcx.sess.internal_target_features.contains(&feature)
        || attrs.is_some_and(|attrs| attrs.target_features.iter().any(|f| f.name == feature))
}

/// 関数の型の前向きの CFI の識別子。識別子を持たない関数は `None`。
pub(crate) fn forward_cfi_id<'tcx>(
    cx: &CodegenCx<'_, 'tcx>,
    fn_abi: &FnAbi<'tcx, Ty<'tcx>>,
    instance: Option<Instance<'tcx>>,
    attrs: Option<&CodegenFnAttrs>,
) -> Option<u64> {
    let wide = wide_code(cx, attrs) && abi::form_dependent(fn_abi);
    forward_cfi::function_type(cx.tcx, fn_abi, instance, wide).map(|t| type_id(&t))
}

/// 関数の型の文字列 `function_type` の識別子。
pub(crate) fn type_id(function_type: &str) -> u64 {
    unsafe { llvm::LLVMRustNOSForwardCFITypeId(function_type.as_ptr().cast(), function_type.len()) }
}

/// 関数 `llfn` の呼び出しの形の印。C の呼び方の関数は値の形を書き、Rust の呼び方の関数は形の無い印にする（Rust の
/// 関数の名前は crate と型を含み、同じ名前の別の関数は無い）。
pub(crate) fn set_shape<'tcx>(
    cx: &CodegenCx<'_, 'tcx>,
    llfn: &Value,
    fn_abi: &FnAbi<'tcx, Ty<'tcx>>,
    attrs: Option<&CodegenFnAttrs>,
) {
    if fn_abi.conv != CanonAbi::C {
        set_no_shape(llfn);
        return;
    }
    let shape = abi::shape(cx, fn_abi, wide_code(cx, attrs));
    let result = shape_value(shape.result);
    let params: Vec<NOSShapeValue> = shape.params.into_iter().map(shape_value).collect();
    unsafe {
        llvm::LLVMRustNOSSetShape(
            llfn,
            shape.variadic,
            shape.wide,
            &result,
            params.as_ptr(),
            params.len(),
        )
    };
}

/// 形の無い印：コンパイラーの前の段が作った宣言で、中核のライブラリーからの libcall ではない。
pub(crate) fn set_no_shape(llfn: &Value) {
    unsafe { llvm::LLVMRustNOSSetShape(llfn, false, false, std::ptr::null(), std::ptr::null(), 0) };
}

fn shape_value(value: ShapeValue) -> NOSShapeValue {
    let kind = |kind| NOSShapeValue { kind, bytes: 0, align: 0 };
    match value {
        ShapeValue::Void => kind(NOSShapeKind::Void),
        ShapeValue::Bool => kind(NOSShapeKind::Bool),
        ShapeValue::Int { bytes, signed } => kind(match (bytes, signed) {
            (1, true) => NOSShapeKind::S8,
            (1, false) => NOSShapeKind::U8,
            (2, true) => NOSShapeKind::S16,
            (2, false) => NOSShapeKind::U16,
            (4, true) => NOSShapeKind::S32,
            (4, false) => NOSShapeKind::U32,
            (8, _) => NOSShapeKind::I64,
            (16, _) => NOSShapeKind::I128,
            _ => unreachable!("{bytes}-byte integer"),
        }),
        ShapeValue::Pointer => kind(NOSShapeKind::Ptr),
        ShapeValue::Float(float) => kind(match float {
            rustc_abi::Float::F16 => NOSShapeKind::F16,
            rustc_abi::Float::F16B => NOSShapeKind::BF16,
            rustc_abi::Float::F32 => NOSShapeKind::F32,
            rustc_abi::Float::F64 => NOSShapeKind::F64,
            rustc_abi::Float::F128 => NOSShapeKind::F128,
            rustc_abi::Float::PpcF128 => unreachable!("呼び出しの形の印に ppc_fp128 の値は無い"),
        }),
        ShapeValue::Vector { bytes } => NOSShapeValue { kind: NOSShapeKind::Vec, bytes, align: 0 },
        ShapeValue::Aggregate { float, bytes, align } => NOSShapeValue {
            kind: if float { NOSShapeKind::AggFloat } else { NOSShapeKind::AggData },
            bytes,
            align,
        },
    }
}

/// 宣言 `def_id` を取り込むライブラリーの名前：`#[link]` の共有のライブラリー（`kind = "dylib"`）の外の項目なら、その
/// ライブラリー。ほかの物は、このイメージの中にある。
pub(crate) fn import_library(cx: &CodegenCx<'_, '_>, def_id: DefId) -> Option<String> {
    let library = cx.tcx.native_library(def_id)?;
    library.kind.is_dllimport().then(|| library.name.to_string())
}

/// この crate の定義 `value` がイメージの外へ見せる物なら、エクスポートの印を付ける（docs/nos.md の 5.3）。スレッド
/// ごとのデータはエクスポートにならない（3.6）。
pub(crate) fn set_export(cx: &CodegenCx<'_, '_>, value: &Value, def_id: DefId) {
    if is_nos(cx)
        && !cx.tcx.is_thread_local_static(def_id)
        && exported_from_nos_image(cx.tcx, def_id)
    {
        llvm::set_dllexport_storage_class(value);
    }
}

/// 宣言 `value` を、ライブラリー `library` からのインポートにする。
pub(crate) fn set_import(value: &Value, library: &str) {
    unsafe { llvm::LLVMRustNOSSetImport(value, library.as_ptr().cast(), library.len()) };
}

/// 名前 `table` のイメージの表の塊にする（tsuki の [[nocturne::table]]）。
pub(crate) fn set_table(global: &Value, table: &str) {
    unsafe { llvm::LLVMRustNOSSetTable(global, table.as_ptr().cast(), table.len()) };
}

/// `name` が表の塊になれる表の名前か（docs/nos.md の 5.3）。
pub(crate) fn is_table(name: &str) -> bool {
    unsafe { llvm::LLVMRustNOSIsTable(name.as_ptr().cast(), name.len()) }
}
