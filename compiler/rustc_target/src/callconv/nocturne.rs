//! Nocturne の関数の呼び方（Nocturne の docs/nocturne-native-abi.md の §0「値の渡し方」）。`extern "C"` と
//! `extern "system"` はこれで呼ぶ。
//!
//! ここで決めるのは、一つの値を LLVM に渡す IR の型だけで、レジスターは数えない。どのレジスターに置くか、足りない時に
//! アドレスで渡すかは、LLVM の呼び方（`CC_X86_64_Nocturne`）が決める。レジスターを二つ以上要る値（構造体、128 bit の
//! 整数）は一つの IR の値として渡し、LLVM が全部をレジスターに置くか、呼ぶ側のコピーのアドレスで渡す。clang の
//! Nocturne の呼び方と同じ型を作るので、C と Rust の同じ宣言は同じに渡る。
//!
//! - 構造体の規則 1（整数もポインターも含まず 64 byte 以下）：一番幅の広い浮動小数を要素にしたベクター。16 byte を
//!   超える物はレジスターの幅（32 byte か 64 byte）まで要素を足す。要素が一つなら、その浮動小数。
//! - 規則 2（それ以外で 32 byte 以下）：8 byte ごとの整数（最後の部分は残りの大きさ）。
//! - 規則 3（それより大きい物）：呼ぶ側のコピーのアドレス（`byval` ではない）。結果では、置き場のアドレスを隠れた最初の
//!   引数で渡す。
//! - 可変の部分：構造体とベクターは 8 byte に揃えた値のコピー（`byval`）で、LLVM がスタックの欄に置く。ほかは値のまま。

use rustc_abi::{
    Align, BackendRepr, FieldsShape, Float, HasDataLayout, Integer, Primitive, Reg, RegKind, Size,
    TyAbiInterface, TyAndLayout, Variants,
};

use crate::callconv::{ArgAbi, FnAbi, PassMode, Uniform};
use crate::spec::{HasTargetSpec, RustcAbi};

/// 規則 1 と、レジスターで渡すベクターの型の上限：ベクターのレジスター（zmm）一つ。
const VECTOR_MAX: u64 = 64;
/// 規則 2 の上限：整数のレジスター 4 個。
const INTEGER_AGGREGATE_MAX: u64 = 32;
/// xmm 一つの大きさ。これを超える規則 1 の物は、レジスターの幅のベクターにする。
const XMM: u64 = 16;
/// ymm 一つの大きさ。これを超える規則 1 の物は、広い形のコードでは zmm 一つ、ほかのコードでは ymm 二つで渡る。
const YMM: u64 = 32;

/// 広い形のコード（§0：この機能を持つ CPU の道のコード）の機能の名前。
pub const WIDE_FORM_FEATURE: &str = "avx512f";
/// 整数のレジスターと、スタックの欄の大きさ。
const SLOT: u64 = 8;

pub(crate) fn compute_abi_info<'a, Ty, C>(cx: &C, fn_abi: &mut FnAbi<'a, Ty>)
where
    Ty: TyAbiInterface<'a, C> + Copy,
    C: HasDataLayout + HasTargetSpec,
{
    // ベクターのレジスターを使わないコード（カーネルとドライバー）では、浮動小数とベクターの値も整数の規則で渡す。
    let vectors = cx.target_spec().rustc_abi != Some(RustcAbi::Softfloat);

    if !fn_abi.ret.is_ignore() {
        classify(cx, &mut fn_abi.ret, vectors, true);
    }
    let fixed = fn_abi.fixed_count as usize;
    for (index, arg) in fn_abi.args.iter_mut().enumerate() {
        if arg.is_ignore() {
            continue;
        }
        if index < fixed {
            classify(cx, arg, vectors, false);
        } else {
            variadic(cx, arg, vectors);
        }
    }
}

fn classify<'a, Ty, C>(cx: &C, arg: &mut ArgAbi<'a, Ty>, vectors: bool, is_result: bool)
where
    Ty: TyAbiInterface<'a, C> + Copy,
    C: HasDataLayout,
{
    if !arg.layout.is_sized() {
        // 大きさの決まらない値への参照（ポインターとメタデータ）は、Rust の形のまま。
        return;
    }
    if !is_result && arg.layout.pass_indirectly_in_non_rustic_abis(cx) {
        arg.make_indirect();
        return;
    }
    let size = arg.layout.size;
    if is_aggregate(cx, arg.layout) {
        if vectors && size.bytes() <= VECTOR_MAX && !has_integer(cx, arg.layout) {
            if let Some(reg) = float_vector(cx, arg.layout) {
                arg.cast_to(reg);
                return;
            }
        }
        if size.bytes() <= INTEGER_AGGREGATE_MAX {
            arg.cast_to(integer_registers(size));
        } else {
            arg.make_indirect();
        }
        return;
    }
    match arg.layout.backend_repr {
        BackendRepr::Scalar(scalar) => match scalar.primitive() {
            Primitive::Float(_) if vectors => {}
            Primitive::Float(_) => arg.cast_to(integer_registers(size)),
            // §0 の `int` は 64 bit で、それより狭い整数（`bool` を含む）は、渡す側が型の符号に従って 64 bit に拡張する
            // （clang の同じ宣言と同じ）。128 bit の整数は一つの値で、LLVM がレジスター 2 個に置く。
            Primitive::Int(..) | Primitive::Pointer(_) => arg.extend_integer_width_to(64),
        },
        BackendRepr::SimdVector { count, .. } => {
            if !vectors {
                if size.bytes() <= INTEGER_AGGREGATE_MAX {
                    arg.cast_to(integer_registers(size));
                } else {
                    arg.make_indirect();
                }
            } else if size.bytes() > VECTOR_MAX {
                arg.make_indirect();
            } else if count.as_u64() == 1 {
                // 要素が一つのベクターは、LLVM が要素の型にするので、同じ大きさの byte のベクターにしてベクターの
                // レジスターに置く。
                arg.cast_to(Reg {
                    kind: RegKind::Vector { hint_vector_elem: Primitive::Int(Integer::I8, false) },
                    size,
                });
            }
        }
        BackendRepr::SimdScalableVector { .. } => panic!("scalable vectors are unsupported"),
        BackendRepr::ScalarPair { .. } | BackendRepr::Memory { .. } => {}
    }
}

/// 可変の部分：全部をスタックに、値のまま 8 byte に切り上げた欄に置く。構造体とベクターは 8 byte に揃えた値の
/// コピーで渡し、LLVM がコピーを欄に置く。
fn variadic<'a, Ty, C>(cx: &C, arg: &mut ArgAbi<'a, Ty>, vectors: bool)
where
    Ty: TyAbiInterface<'a, C> + Copy,
    C: HasDataLayout,
{
    if !arg.layout.is_sized() {
        return;
    }
    if is_aggregate(cx, arg.layout)
        || matches!(arg.layout.backend_repr, BackendRepr::SimdVector { .. })
    {
        arg.pass_by_stack_offset(Some(Align::EIGHT));
        return;
    }
    classify(cx, arg, vectors, false);
}

/// 構造体と共用体として渡す物か（規則 1〜3）。Rust の形が `ScalarPair` か `Memory` の物と、Rust の形は一つの
/// スカラーでも C の構造体か共用体である物（`#[repr(C)] struct H { handle: i64 }`）。C の構造体は、32 bit より狭くても
/// 拡張せず記憶の中の並びのまま渡す。`#[repr(transparent)]` の包みは中身と同じに渡し、`#[repr(C)]` でない構造体
/// （`Box<T>` など）は、Rust の形のスカラーとして渡す。
fn is_aggregate<'a, Ty, C>(cx: &C, layout: TyAndLayout<'a, Ty>) -> bool
where
    Ty: TyAbiInterface<'a, C> + Copy,
    C: HasDataLayout,
{
    match layout.backend_repr {
        BackendRepr::ScalarPair { .. } | BackendRepr::Memory { sized: true } => true,
        BackendRepr::Scalar(_) => {
            let inner = layout.peel_transparent_wrappers_from_non_1zst(cx);
            inner.is_adt() && !inner.is_enum() && inner.is_repr_c()
        }
        _ => false,
    }
}

/// 規則 1 の値の型：一番幅の広い浮動小数を要素にし、記憶の中の並びのまま入れるベクター。8 byte より広い浮動小数を
/// 含む物は、同じ大きさの `f64` の並びにする。浮動小数を一つも含まない物は `None`。
fn float_vector<'a, Ty, C>(cx: &C, layout: TyAndLayout<'a, Ty>) -> Option<Reg>
where
    Ty: TyAbiInterface<'a, C> + Copy,
    C: HasDataLayout,
{
    let bytes = layout.size.bytes();
    let mut element = widest_float(cx, layout)?;
    if bytes > element.size().bytes() && element.size().bytes() > SLOT {
        element = Float::F64;
    }
    let element_bytes = element.size().bytes();
    let width = if bytes <= XMM { bytes } else { bytes.next_power_of_two() };
    let count = width.div_ceil(element_bytes);
    Some(if count == 1 {
        Reg { kind: RegKind::Float, size: element.size() }
    } else {
        Reg {
            kind: RegKind::Vector { hint_vector_elem: Primitive::Float(element) },
            size: Size::from_bytes(count * element_bytes),
        }
    })
}

/// 値の中の、一番大きい浮動小数の型（欄、配列の要素、ベクターの要素、enum の全部の variant）。
fn widest_float<'a, Ty, C>(cx: &C, layout: TyAndLayout<'a, Ty>) -> Option<Float>
where
    Ty: TyAbiInterface<'a, C> + Copy,
    C: HasDataLayout,
{
    let wider = |a: Option<Float>, b: Option<Float>| match (a, b) {
        (Some(x), Some(y)) => Some(if y.size() > x.size() { y } else { x }),
        (x, None) => x,
        (None, y) => y,
    };
    match layout.backend_repr {
        BackendRepr::Scalar(scalar) => match scalar.primitive() {
            Primitive::Float(float) => Some(float),
            _ => None,
        },
        BackendRepr::SimdVector { element, .. } => match element.primitive() {
            Primitive::Float(float) => Some(float),
            _ => None,
        },
        BackendRepr::SimdScalableVector { .. } => panic!("scalable vectors are unsupported"),
        BackendRepr::ScalarPair { .. } | BackendRepr::Memory { .. } => {
            let fields = match layout.fields {
                FieldsShape::Array { count, .. } if count > 0 => {
                    widest_float(cx, layout.field(cx, 0))
                }
                FieldsShape::Array { .. } => None,
                _ => (0..layout.fields.count())
                    .map(|i| layout.field(cx, i))
                    .filter(|field| !field.is_zst())
                    .fold(None, |widest, field| wider(widest, widest_float(cx, field))),
            };
            match &layout.variants {
                Variants::Single { .. } | Variants::Empty => fields,
                Variants::Multiple { variants, .. } => variants.indices().fold(fields, |widest, v| {
                    wider(widest, widest_float(cx, layout.for_variant(cx, v)))
                }),
            }
        }
    }
}

/// 規則 2：記憶の中の並びのまま、8 byte ごとの整数（低いアドレスの 8 byte が先、最後の部分は残りの大きさ）。
fn integer_registers(size: Size) -> Uniform {
    if size.bytes() <= SLOT {
        Uniform::from(Reg { kind: RegKind::Integer, size })
    } else {
        Uniform::new(Reg::i64(), size)
    }
}

/// 構造体か共用体が、整数かポインターを含むか。enum は、タグとどの variant の欄も見る（共用体の欄と同じ）。整数の
/// ベクターは整数を含む。
fn has_integer<'a, Ty, C>(cx: &C, layout: TyAndLayout<'a, Ty>) -> bool
where
    Ty: TyAbiInterface<'a, C> + Copy,
    C: HasDataLayout,
{
    match layout.backend_repr {
        BackendRepr::Scalar(scalar) => !matches!(scalar.primitive(), Primitive::Float(_)),
        BackendRepr::SimdVector { element, .. } => {
            !matches!(element.primitive(), Primitive::Float(_))
        }
        BackendRepr::SimdScalableVector { .. } => panic!("scalable vectors are unsupported"),
        BackendRepr::ScalarPair { .. } | BackendRepr::Memory { .. } => {
            let fields = match layout.fields {
                FieldsShape::Array { count, .. } => {
                    count > 0 && has_integer(cx, layout.field(cx, 0))
                }
                _ => (0..layout.fields.count()).any(|i| has_integer(cx, layout.field(cx, i))),
            };
            fields
                || match &layout.variants {
                    Variants::Single { .. } | Variants::Empty => false,
                    Variants::Multiple { variants, .. } => variants
                        .indices()
                        .any(|variant| has_integer(cx, layout.for_variant(cx, variant))),
                }
        }
    }
}

/// 呼び出しの形の印の一つの値（Nocturne の docs/nos.md の 3.5）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShapeValue {
    Void,
    Bool,
    Int { bytes: u64, signed: bool },
    Pointer,
    Float(Float),
    Vector { bytes: u64 },
    Aggregate { float: bool, bytes: u64, align: u64 },
}

/// 関数の呼び出しの形の印：名前のある引数のうち、データを持つ物だけを数える（C と C++ の同じ宣言と同じ数え方）。
#[derive(Clone, Debug)]
pub struct Shape {
    pub variadic: bool,
    pub wide: bool,
    pub result: ShapeValue,
    pub params: Vec<ShapeValue>,
}

/// `fn_abi`（この呼び方で計算した物）の形の印。`wide_code` は、関数のコードが広い形のコードか。
pub fn shape<'a, Ty, C>(cx: &C, fn_abi: &FnAbi<'a, Ty>, wide_code: bool) -> Shape
where
    Ty: TyAbiInterface<'a, C> + Copy,
    C: HasDataLayout,
{
    let named = &fn_abi.args[..fn_abi.fixed_count as usize];
    Shape {
        variadic: fn_abi.c_variadic,
        wide: wide_code && form_dependent(fn_abi),
        result: if fn_abi.ret.is_ignore() {
            ShapeValue::Void
        } else {
            shape_value(cx, fn_abi.ret.layout)
        },
        params: named
            .iter()
            .filter(|arg| !arg.is_ignore())
            .map(|arg| shape_value(cx, arg.layout))
            .collect(),
    }
}

/// 広い形のコードとほかのコードで渡し方が違う値（ymm より大きい規則 1 の構造体）を、結果か名前のある引数に持つか。
pub fn form_dependent<'a, Ty>(fn_abi: &FnAbi<'a, Ty>) -> bool {
    let wide = |arg: &ArgAbi<'a, Ty>| {
        matches!(&arg.mode, PassMode::Cast { cast, .. }
            if matches!(cast.rest.unit.kind, RegKind::Vector { .. }) && cast.rest.total.bytes() > YMM)
    };
    wide(&fn_abi.ret) || fn_abi.args[..fn_abi.fixed_count as usize].iter().any(wide)
}

fn shape_value<'a, Ty, C>(cx: &C, layout: TyAndLayout<'a, Ty>) -> ShapeValue
where
    Ty: TyAbiInterface<'a, C> + Copy,
    C: HasDataLayout,
{
    let aggregate = || ShapeValue::Aggregate {
        float: !has_integer(cx, layout),
        bytes: layout.size.bytes(),
        align: layout.align.bytes(),
    };
    if is_aggregate(cx, layout) {
        return aggregate();
    }
    match layout.backend_repr {
        BackendRepr::Scalar(scalar) if scalar.is_bool() => ShapeValue::Bool,
        BackendRepr::Scalar(scalar) => match scalar.primitive() {
            Primitive::Int(integer, signed) => ShapeValue::Int { bytes: integer.size().bytes(), signed },
            Primitive::Float(float) => ShapeValue::Float(float),
            Primitive::Pointer(_) => ShapeValue::Pointer,
        },
        BackendRepr::SimdVector { .. } => ShapeValue::Vector { bytes: layout.size.bytes() },
        BackendRepr::SimdScalableVector { .. } => panic!("scalable vectors are unsupported"),
        BackendRepr::ScalarPair { .. } | BackendRepr::Memory { .. } => aggregate(),
    }
}
