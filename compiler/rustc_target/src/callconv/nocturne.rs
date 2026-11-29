//! Nocturne の関数の呼び方（Nocturne の docs/nocturne-native-abi.md の §0「関数の呼び方」）。ほかの系の ABI を
//! 受け継がない Nocturne の定義で、`extern "C"` と `extern "system"` はこれで呼ぶ。
//!
//! レジスターの割り当て（整数の引数は rax、rdx、rdi、rsi、r8、r9、ベクターの引数は zmm0〜zmm15、結果は rax、rdx、
//! rdi、rsi と zmm0、可変の部分はスタック）は、triple の OS が nocturne の時に LLVM が行う。ここで決めるのは、LLVM に
//! 渡す引数の形である：構造体の渡し方（規則 1〜3）、32 bit より狭い整数の拡張、レジスターが足りない時にアドレスで
//! 渡す物。LLVM に渡す形は次のとおり。
//!
//! - 規則 1（整数もポインターも含まず 64 byte 以下）：`<4 x float>`・`<8 x float>`・`<16 x float>`（xmm・ymm・zmm）。
//! - 規則 2（それ以外で 32 byte 以下）：8 byte 以下は大きさの整数（`i8`〜`i64`）、それより大きければ `[N x i64]`。
//! - 規則 3 と、スタックに置く 8 byte より大きい物：呼ぶ側のコピーのアドレス（`ptr`、`byval` ではない）。結果では
//!   `sret` の隠れた最初の引数。
//! - 可変の部分：8 byte 以下の値はそのまま（構造体は大きさの整数）、それより大きい物は 8 byte に揃えた `byval`。

use rustc_abi::{
    Align, BackendRepr, FieldsShape, Float, HasDataLayout, Primitive, Reg, RegKind, Size, TyAbiInterface,
    TyAndLayout, Variants,
};

use crate::callconv::{ArgAbi, FnAbi, Uniform};
use crate::spec::{HasTargetSpec, RustcAbi};

/// 整数とポインターの引数のレジスター：rax、rdx、rdi、rsi、r8、r9。
const INTEGER_ARGUMENTS: usize = 6;
/// 浮動小数とベクターの引数のレジスター：zmm0〜zmm15（VEX の符号化で指せる 16 個）。
const VECTOR_ARGUMENTS: usize = 16;
/// 規則 2 の上限：整数のレジスター 4 個。結果のレジスター（rax、rdx、rdi、rsi）も 4 個。
const INTEGER_AGGREGATE_MAX: u64 = 32;
/// 規則 1 と、レジスターで渡すベクターの型の上限：zmm 一つ。
const VECTOR_REGISTER_MAX: u64 = 64;
/// スタックの欄の大きさ。これより大きい物は、名前のある引数ではアドレスで渡す。
const SLOT: u64 = 8;

/// まだ空いている引数のレジスターの数。
struct Free {
    integer: usize,
    vector: usize,
}

impl Free {
    /// 整数のレジスターを `n` 個使う。足りなければ使わず、値はスタックに置かれる。
    fn take_integer(&mut self, n: usize) -> bool {
        if self.integer >= n {
            self.integer -= n;
            true
        } else {
            false
        }
    }

    fn take_vector(&mut self) -> bool {
        if self.vector > 0 {
            self.vector -= 1;
            true
        } else {
            false
        }
    }
}

pub(crate) fn compute_abi_info<'a, Ty, C>(cx: &C, fn_abi: &mut FnAbi<'a, Ty>)
where
    Ty: TyAbiInterface<'a, C> + Copy,
    C: HasDataLayout + HasTargetSpec,
{
    // ベクターのレジスターを使わないコード（カーネルとドライバー）は、規則 1 に当たる物も規則 2 と 3 で渡す。
    let vectors = cx.target_spec().rustc_abi != Some(RustcAbi::Softfloat);
    let mut free =
        Free { integer: INTEGER_ARGUMENTS, vector: if vectors { VECTOR_ARGUMENTS } else { 0 } };

    if !fn_abi.ret.is_ignore() {
        result(cx, &mut fn_abi.ret, vectors);
        if fn_abi.ret.is_indirect() {
            // 置き場のアドレスは隠れた最初の引数（rax）。
            free.take_integer(1);
        }
    }

    let fixed = fn_abi.fixed_count as usize;
    for (index, arg) in fn_abi.args.iter_mut().enumerate() {
        if arg.is_ignore() {
            continue;
        }
        if index < fixed {
            named(cx, arg, &mut free, vectors);
        } else {
            variadic(cx, arg);
        }
    }
}

fn result<'a, Ty, C>(cx: &C, ret: &mut ArgAbi<'a, Ty>, vectors: bool)
where
    Ty: TyAbiInterface<'a, C> + Copy,
    C: HasDataLayout,
{
    let size = ret.layout.size;
    if is_aggregate(cx, ret.layout) {
        if vectors && size.bytes() <= VECTOR_REGISTER_MAX && !has_integer(cx, ret.layout) {
            ret.cast_to(vector_register(size));
        } else if size.bytes() <= INTEGER_AGGREGATE_MAX {
            ret.cast_to(integer_registers(size));
        } else {
            ret.make_indirect();
        }
        return;
    }
    match ret.layout.backend_repr {
        BackendRepr::Scalar(scalar) => {
            if !matches!(scalar.primitive(), Primitive::Float(_)) {
                ret.extend_integer_width_to(32);
            }
        }
        BackendRepr::SimdVector { .. } => {
            if !vectors || size.bytes() > VECTOR_REGISTER_MAX {
                ret.make_indirect();
            }
        }
        BackendRepr::SimdScalableVector { .. } => panic!("scalable vectors are unsupported"),
        BackendRepr::ScalarPair { .. } | BackendRepr::Memory { .. } => {}
    }
}

fn named<'a, Ty, C>(cx: &C, arg: &mut ArgAbi<'a, Ty>, free: &mut Free, vectors: bool)
where
    Ty: TyAbiInterface<'a, C> + Copy,
    C: HasDataLayout,
{
    if !arg.layout.is_sized() {
        // ポインターとメタデータ。
        free.take_integer(2);
        return;
    }
    if arg.layout.pass_indirectly_in_non_rustic_abis(cx) {
        arg.make_indirect();
        free.take_integer(1);
        return;
    }

    let size = arg.layout.size;
    if is_aggregate(cx, arg.layout) {
        if vectors && size.bytes() <= VECTOR_REGISTER_MAX && !has_integer(cx, arg.layout) {
            // 規則 1。ベクターのレジスターが残っていなければ規則 3。
            if free.take_vector() {
                arg.cast_to(vector_register(size));
            } else {
                by_address(arg, free);
            }
        } else if size.bytes() <= INTEGER_AGGREGATE_MAX
            && free.take_integer(size.bytes().div_ceil(SLOT) as usize)
        {
            // 規則 2。
            arg.cast_to(integer_registers(size));
        } else {
            // 規則 3：大きい物と、要る数の整数のレジスターが残っていない物。
            by_address(arg, free);
        }
        return;
    }
    match arg.layout.backend_repr {
        BackendRepr::Scalar(scalar) => {
            if vectors && matches!(scalar.primitive(), Primitive::Float(_)) {
                if !free.take_vector() && size.bytes() > SLOT {
                    by_address(arg, free);
                }
                return;
            }
            // 整数、ポインター、ベクターのレジスターを使わないコードの浮動小数。128 bit の値はレジスター 2 個。
            let registers = size.bytes().div_ceil(SLOT) as usize;
            if !free.take_integer(registers) && size.bytes() > SLOT {
                by_address(arg, free);
                return;
            }
            if !matches!(scalar.primitive(), Primitive::Float(_)) {
                arg.extend_integer_width_to(32);
            }
        }
        BackendRepr::SimdVector { .. } => {
            if !vectors || size.bytes() > VECTOR_REGISTER_MAX {
                by_address(arg, free);
            } else if !free.take_vector() && size.bytes() > SLOT {
                by_address(arg, free);
            }
        }
        BackendRepr::SimdScalableVector { .. } => panic!("scalable vectors are unsupported"),
        BackendRepr::ScalarPair { .. } | BackendRepr::Memory { .. } => {}
    }
}

/// 可変の部分：全部をスタックに置き、それぞれの値を、大きさを 8 byte に切り上げた欄に置く。
fn variadic<'a, Ty, C>(cx: &C, arg: &mut ArgAbi<'a, Ty>)
where
    Ty: TyAbiInterface<'a, C> + Copy,
    C: HasDataLayout,
{
    if !arg.layout.is_sized() {
        return;
    }
    let size = arg.layout.size;
    if size.bytes() > SLOT {
        arg.pass_by_stack_offset(Some(Align::EIGHT));
        return;
    }
    if is_aggregate(cx, arg.layout) {
        arg.cast_to(Reg { kind: RegKind::Integer, size });
        return;
    }
    match arg.layout.backend_repr {
        BackendRepr::Scalar(scalar) => {
            if !matches!(scalar.primitive(), Primitive::Float(_)) {
                arg.extend_integer_width_to(32);
            }
        }
        BackendRepr::ScalarPair { .. } | BackendRepr::Memory { .. } => {}
        BackendRepr::SimdVector { .. } => arg.pass_by_stack_offset(Some(Align::EIGHT)),
        BackendRepr::SimdScalableVector { .. } => panic!("scalable vectors are unsupported"),
    }
}

/// 呼ぶ側が自分のメモリにコピーを作り、そのアドレスを整数の引数として渡す（規則 3）。
fn by_address<'a, Ty>(arg: &mut ArgAbi<'a, Ty>, free: &mut Free) {
    arg.make_indirect();
    free.take_integer(1);
}

/// 構造体と共用体として渡す物か（規則 1〜3）。Rust の形が `ScalarPair` か `Memory` の物と、Rust の形は一つの
/// スカラーでも C の構造体か共用体である物（`#[repr(C)] struct H { handle: i32 }`）。C の構造体は、32 bit より狭くても
/// 拡張せずメモリの中の並びのまま渡し、レジスターが足りなければアドレスで渡す。`#[repr(transparent)]` の包みは中身と
/// 同じに渡し、`#[repr(C)]` でない構造体（`Box<T>` など）は、Rust の形のスカラーとして渡す。それ以外のスカラー（整数、
/// ポインター、浮動小数、enum）は、32 bit より狭い整数（`bool` を含む）を、渡す側が型の符号に従って 32 bit に
/// 拡張する。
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

/// 規則 1：ベクターのレジスター一つ。16 byte 以下は xmm、32 byte 以下は ymm、それより大きければ zmm。要素の型は
/// AVX-512F だけで zmm 一つに収まる `float` にする（`i8` の 64 個は AVX-512BW が無いと二つに分かれる）。
fn vector_register(size: Size) -> Reg {
    let bytes = match size.bytes() {
        0..=16 => 16,
        17..=32 => 32,
        _ => VECTOR_REGISTER_MAX,
    };
    Reg {
        kind: RegKind::Vector { hint_vector_elem: Primitive::Float(Float::F32) },
        size: Size::from_bytes(bytes),
    }
}

/// 規則 2：8 byte ごとに、整数のレジスター 1〜4 個（低いアドレスの 8 byte が先）。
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
                // 要素は全部同じ型なので、一つ目だけを見る。
                FieldsShape::Array { count, .. } => count > 0 && has_integer(cx, layout.field(cx, 0)),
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
