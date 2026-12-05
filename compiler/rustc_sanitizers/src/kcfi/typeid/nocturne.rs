//! 前向きの CFI の関数の型の文字列（Nocturne の docs/nocturne-native-abi.md の §0「前向きの CFI」）。識別子（文字列の
//! BLAKE3）は LLVM が作る。
//!
//! C の呼び方の関数は、同じ呼び方で呼ぶ C の宣言に直してから、`N!` の型の符号（docs/nocturne-cxx-abi.md の 5.2、5.3）で
//! 書く。C と C++ の同じ宣言と同じ文字列になるので、C の関数へのポインターで Rust の関数を呼べ、その逆もできる。Rust の
//! 呼び方の関数は Rust の中だけで呼ばれるので、Rust の型の符号（`itanium_cxx_abi`）を使う。

use rustc_abi::{BackendRepr, CanonAbi, X86Call};
use rustc_data_structures::fx::FxHashMap;
use rustc_middle::ty::print::with_no_trimmed_paths;
use rustc_middle::ty::{self, FloatTy, Instance, IntTy, Ty, TyCtxt, TypingEnv, UintTy};
use rustc_span::sym;
use rustc_target::callconv::{ArgAbi, FnAbi};

use crate::cfi::typeid::{TypeIdOptions, itanium_cxx_abi};

/// 関数の型の文字列。識別子を持たない関数（UEFI のファームウェアの呼び方）は `None`。`wide` は、関数の型の後ろに印 `w`
/// を付けるか（広い形のコードの、広い形で渡る値を持つ関数）。
pub fn function_type<'tcx>(
    tcx: TyCtxt<'tcx>,
    fn_abi: &FnAbi<'tcx, Ty<'tcx>>,
    instance: Option<Instance<'tcx>>,
    wide: bool,
) -> Option<String> {
    match fn_abi.conv {
        CanonAbi::X86(X86Call::Win64) => None,
        CanonAbi::C => Some(Encoder::new(tcx).function(fn_abi, wide)),
        _ => Some(match instance {
            Some(instance) => itanium_cxx_abi::typeid_for_instance(
                tcx,
                instance,
                super::instance_options(instance, TypeIdOptions::empty()),
            ),
            None => itanium_cxx_abi::typeid_for_fnabi(tcx, fn_abi, TypeIdOptions::empty()),
        }),
    }
}

/// Rust の型を直した C の型。
#[derive(Clone, PartialEq, Eq, Hash)]
enum CType {
    /// 基本の型。後ろの参照の表に入らない。
    Basic(&'static str),
    /// 名前の付いた構造体、共用体、列挙（`t(` 長さ `:` 名前 `)`）。C に同じ型の無い Rust の型は、Rust の型の名前を
    /// 名前にする。
    Named(String),
    Const(Box<CType>),
    Pointer(Box<CType>),
    Array(u64, Box<CType>),
    Vector(u64, Box<CType>),
    Function { params: Vec<CType>, variadic: bool, result: Box<CType> },
}

struct Encoder<'tcx> {
    tcx: TyCtxt<'tcx>,
    out: String,
    /// 後ろの参照の表（5.3）：書いた型の番号。
    seen: FxHashMap<CType, usize>,
    /// 表の次の番号（型にならない項も番号を使う）。
    next: usize,
}

impl<'tcx> Encoder<'tcx> {
    fn new(tcx: TyCtxt<'tcx>) -> Self {
        Encoder { tcx, out: String::new(), seen: FxHashMap::default(), next: 0 }
    }

    /// `f(` 引数 `)` [`w`] `->` 結果。外側の関数の型は表に入らない。
    fn function(mut self, fn_abi: &FnAbi<'tcx, Ty<'tcx>>, wide: bool) -> String {
        let value = |arg: &ArgAbi<'tcx, Ty<'tcx>>| self.c_type(arg.layout.ty);
        let params: Vec<CType> = fn_abi.args[..fn_abi.fixed_count as usize]
            .iter()
            .filter(|arg| !arg.is_ignore())
            .map(value)
            .collect();
        let result =
            if fn_abi.ret.is_ignore() { CType::Basic("void") } else { value(&fn_abi.ret) };
        self.out.push_str("f(");
        self.params(&params, fn_abi.c_variadic);
        self.out.push(')');
        if wide {
            self.out.push('w');
        }
        self.out.push_str("->");
        self.write(&result);
        self.out
    }

    fn params(&mut self, params: &[CType], variadic: bool) {
        for (index, param) in params.iter().enumerate() {
            if index > 0 {
                self.out.push(',');
            }
            self.write(param);
        }
        if variadic {
            self.out.push_str(if params.is_empty() { "..." } else { ",..." });
        }
    }

    /// 型を書く。合成の型は中身を書いた後に表に入り、二度目からは `#` 番号になる。名前の付いた型 `t(長さ:名前)` は、
    /// 道の接頭辞 `長さ:名前`（5.3 の 1）と `t(...)`（5.3 の 2）の 2 件を表に入れ、型としては後の番号で参照する。
    fn write(&mut self, t: &CType) {
        if let CType::Basic(name) = t {
            self.out.push_str(name);
            return;
        }
        if let Some(id) = self.seen.get(t) {
            self.out.push('#');
            self.out.push_str(&id.to_string());
            return;
        }
        match t {
            CType::Basic(_) => unreachable!(),
            CType::Named(name) => {
                self.out.push_str("t(");
                self.out.push_str(&name.len().to_string());
                self.out.push(':');
                self.out.push_str(name);
                self.out.push(')');
                self.next += 1;
            }
            CType::Const(inner) => {
                self.out.push_str("c:");
                self.write(inner);
            }
            CType::Pointer(inner) => {
                self.out.push('*');
                self.write(inner);
            }
            CType::Array(count, element) => {
                self.out.push('[');
                self.out.push_str(&count.to_string());
                self.out.push(']');
                self.write(element);
            }
            CType::Vector(count, element) => {
                self.out.push_str("@vec(");
                self.out.push_str(&count.to_string());
                self.out.push(',');
                self.write(element);
                self.out.push(')');
            }
            CType::Function { params, variadic, result } => {
                self.out.push_str("f(");
                self.params(params, *variadic);
                self.out.push_str(")->");
                self.write(result);
            }
        }
        self.seen.insert(t.clone(), self.next);
        self.next += 1;
    }

    /// Rust の型を、同じ値を同じに渡す C の型にする（整数の幅の名前は Nocturne の C の型：`int64_t` は `long`、
    /// `size_t` は `unsigned long`）。
    fn c_type(&self, ty: Ty<'tcx>) -> CType {
        match *ty.kind() {
            ty::Bool => CType::Basic("bool"),
            ty::Char => CType::Basic("u32"),
            ty::Int(int) => CType::Basic(match int {
                IntTy::I8 => "s8",
                IntTy::I16 => "i16",
                IntTy::I32 => "i32",
                IntTy::I64 | IntTy::Isize => "long",
                IntTy::I128 => "i128",
            }),
            ty::Uint(uint) => CType::Basic(match uint {
                UintTy::U8 => "u8",
                UintTy::U16 => "u16",
                UintTy::U32 => "u32",
                UintTy::U64 | UintTy::Usize => "ulong",
                UintTy::U128 => "u128",
            }),
            ty::Float(FloatTy::F16) => CType::Basic("f16"),
            ty::Float(FloatTy::F32) => CType::Basic("f32"),
            ty::Float(FloatTy::F64) => CType::Basic("f64"),
            ty::Float(FloatTy::F128) => CType::Basic("f128"),
            ty::Tuple(fields) if fields.is_empty() => CType::Basic("void"),
            ty::Never => CType::Basic("void"),
            ty::RawPtr(pointee, mutability) | ty::Ref(_, pointee, mutability) if self.is_thin(ty) => {
                let pointee = self.c_type(pointee);
                CType::Pointer(Box::new(if mutability.is_mut() {
                    pointee
                } else {
                    CType::Const(Box::new(pointee))
                }))
            }
            ty::FnPtr(..) => {
                let sig = self.tcx.instantiate_bound_regions_with_erased(ty.fn_sig(self.tcx));
                let params = sig
                    .inputs()
                    .iter()
                    .filter(|&&input| !self.is_zst(input))
                    .map(|&input| self.c_type(input))
                    .collect();
                let output = sig.output();
                let result = if self.is_zst(output) {
                    CType::Basic("void")
                } else {
                    self.c_type(output)
                };
                CType::Pointer(Box::new(CType::Function {
                    params,
                    variadic: sig.c_variadic(),
                    result: Box::new(result),
                }))
            }
            ty::Array(element, count) => match count.try_to_target_usize(self.tcx) {
                Some(count) => CType::Array(count, Box::new(self.c_type(element))),
                None => self.rust_named(ty),
            },
            ty::Foreign(def_id) => CType::Named(self.tcx.item_name(def_id).to_string()),
            ty::Adt(..) if ty.is_c_void(self.tcx) => CType::Basic("void"),
            ty::Adt(adt, args) if self.tcx.is_diagnostic_item(sym::Option, adt.did()) => {
                // `Option` の中のポインターは、空を 0 で表す C のポインター。
                match self.c_type(args.type_at(0)) {
                    pointer @ CType::Pointer(_) => pointer,
                    _ => self.rust_named(ty),
                }
            }
            ty::Adt(adt, args) if adt.repr().transparent() => {
                let field = adt
                    .non_enum_variant()
                    .fields
                    .iter()
                    .map(|field| {
                        self.tcx.normalize_erasing_regions(
                            TypingEnv::fully_monomorphized(),
                            field.ty(self.tcx, args),
                        )
                    })
                    .find(|&field| !self.is_zst(field));
                match field {
                    // 整数一つを包む構造体は C の列挙の写し（scripts/rustbind.py の newtype）：C と同じく名前で
                    Some(field) if adt.is_struct() && matches!(field.kind(), ty::Int(_) | ty::Uint(_)) => {
                        CType::Named(self.tcx.item_name(adt.did()).to_string())
                    }
                    Some(field) => self.c_type(field),
                    None => CType::Basic("void"),
                }
            }
            ty::Adt(..) if ty.is_simd() => {
                let (count, element) = ty.simd_size_and_type(self.tcx);
                CType::Vector(count, Box::new(self.c_type(element)))
            }
            ty::Adt(adt, _) if adt.repr().c() || (adt.is_enum() && adt.is_payloadfree()) => {
                CType::Named(self.tcx.item_name(adt.did()).to_string())
            }
            _ => self.rust_named(ty),
        }
    }

    /// C に同じ型の無い Rust の型：Rust の型の名前を名前にした型。両方の側が Rust なので、同じ型は同じ名前になる。
    fn rust_named(&self, ty: Ty<'tcx>) -> CType {
        CType::Named(with_no_trimmed_paths!(ty.to_string()))
    }

    fn layout(&self, ty: Ty<'tcx>) -> Option<ty::layout::TyAndLayout<'tcx>> {
        self.tcx.layout_of(TypingEnv::fully_monomorphized().as_query_input(ty)).ok()
    }

    fn is_zst(&self, ty: Ty<'tcx>) -> bool {
        self.layout(ty).is_some_and(|layout| layout.is_zst())
    }

    /// ポインターの型 `pointer` が、C のポインターと同じ一語か（大きさの決まらない値へのポインターは二語）。
    fn is_thin(&self, pointer: Ty<'tcx>) -> bool {
        self.layout(pointer).is_some_and(|layout| matches!(layout.backend_repr, BackendRepr::Scalar(_)))
    }
}
