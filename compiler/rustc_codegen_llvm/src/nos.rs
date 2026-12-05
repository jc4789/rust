//! .NOS（Nocturne の docs/nos.md）の target の、コード生成の印：エクスポートとインポート（5.2、5.3）、呼び出しの形
//! （3.5）、前向きの CFI の識別子（docs/nocturne-native-abi.md の §0）。

use std::path::PathBuf;

use rustc_abi::CanonAbi;
use rustc_crate_store::LinkagePreference;
use rustc_hir::def_id::{CrateNum, DefId};
use rustc_middle::middle::codegen_fn_attrs::CodegenFnAttrs;
use rustc_middle::ty::{Instance, Ty};
use rustc_sanitizers::kcfi::typeid::nocturne as forward_cfi;
use rustc_span::Symbol;
use rustc_target::callconv::FnAbi;
use rustc_target::callconv::nocturne::{self as abi, ShapeValue};
use rustc_target::spec::BinaryFormat;

use crate::back::nos::image_name;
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

/// 名前 `def_id` の宣言を取り込むライブラリーのイメージの名前。この crate の中で定義する物と、静的に結ぶ物は `None`。
///
/// - `#[link]` の共有のライブラリー（`kind = "dylib"`）の外の項目：そのライブラリー。
/// - ほかの crate が持つ項目（`upstream` はコードを持つ crate：汎用の関数は実体を作った crate、外の項目は宣言した
///   crate）：その crate を持つ dylib（その crate 自身の dylib か、その crate を静的に含む dylib）。
pub(crate) fn import_library(
    cx: &CodegenCx<'_, '_>,
    def_id: DefId,
    upstream: Option<CrateNum>,
) -> Option<String> {
    if let Some(library) = cx.tcx.native_library(def_id) {
        return library.kind.is_dllimport().then(|| library.name.to_string());
    }
    let krate = upstream?;
    let mut libraries = cx.nos_libraries.borrow_mut();
    libraries.entry(krate).or_insert_with(|| provider(cx, krate)).clone()
}

/// crate `krate` を持つ dylib のイメージの名前。
fn provider(cx: &CodegenCx<'_, '_>, krate: CrateNum) -> Option<String> {
    let tcx = cx.tcx;
    let dylib = |krate: CrateNum| -> Option<PathBuf> {
        tcx.used_crate_source(krate).dylib.clone()
    };
    let path = dylib(krate).or_else(|| {
        tcx.crates(()).iter().find_map(|&container| {
            let path = dylib(container)?;
            tcx.dylib_dependency_formats(container)
                .iter()
                .any(|&(dep, linkage)| dep == krate && linkage == LinkagePreference::RequireStatic)
                .then_some(path)
        })
    })?;
    match image_name(&path) {
        Ok(name) => Some(name),
        Err(error) => tcx.dcx().fatal(error),
    }
}

/// 言語のランタイムの項（lang item `eh_language` の static）を、イメージの表 LANGUAGES の項にする（docs/nos.md の
/// 3.8）。どこからも指されないので、消えないように印を付ける。
pub(crate) fn set_language<'ll>(cx: &CodegenCx<'ll, '_>, global: &'ll Value) {
    set_table(global, "languages");
    cx.add_compiler_used_global(global);
}

/// 宣言 `value` を、ライブラリー `library` からのインポートにする。
pub(crate) fn set_import(value: &Value, library: &str) {
    unsafe { llvm::LLVMRustNOSSetImport(value, library.as_ptr().cast(), library.len()) };
}

/// 名前 `table` のイメージの表の塊にする（clang の [[nocturne::table]]）。
pub(crate) fn set_table(global: &Value, table: &str) {
    unsafe { llvm::LLVMRustNOSSetTable(global, table.as_ptr().cast(), table.len()) };
}

/// `name` が表の塊になれる表の名前か（docs/nos.md の 5.3）。
pub(crate) fn is_table(name: &str) -> bool {
    unsafe { llvm::LLVMRustNOSIsTable(name.as_ptr().cast(), name.len()) }
}
