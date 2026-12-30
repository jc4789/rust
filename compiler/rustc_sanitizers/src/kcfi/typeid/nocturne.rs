//! フォワード CFI の関数の型の文字列。識別子（文字列の BLAKE3）は LLVM が作る。
//!
//! C の呼び出し規約の関数は、同じ呼び出し規約の C の宣言に直してから、`N!` の型の符号で書く。C と C++ の同じ宣言と同じ文字列に
//! なるので、C の関数ポインターで Rust の関数を呼び出せ、その逆もできる。
//!
//! Rust の呼び出し規約の関数は Rust からだけ呼び出される。その型は、値の渡し方だけで書く（`RustFunction`）。呼び出す側は、関数ポインター
//! でも `dyn` の値でも、同じ渡し方で引数を置くので、どちらから呼び出しても同じ文字列になる。

use rustc_abi::{BackendRepr, CanonAbi, Primitive, X86Call};
use rustc_data_structures::fx::FxHashMap;
use rustc_middle::ty::print::with_no_trimmed_paths;
use rustc_middle::ty::{self, FloatTy, Ty, TyCtxt, TypeFoldable, TypeFolder, TypingEnv};
use rustc_span::sym;
use rustc_target::callconv::{ArgAbi, FnAbi};

/// 関数の型の文字列。識別子を持たない関数（UEFI のファームウェアの呼び出し規約）は `None`。`wide` は、C の関数の型の後ろに `w` を
/// 付けるか（ベクターを広い形で渡すコード）。
pub fn function_type<'tcx>(
    tcx: TyCtxt<'tcx>,
    fn_abi: &FnAbi<'tcx, Ty<'tcx>>,
    wide: bool,
) -> Option<String> {
    match fn_abi.conv {
        CanonAbi::X86(X86Call::Win64) => None,
        CanonAbi::C => Some(Encoder::new(tcx).function(fn_abi, wide)),
        _ => Some(RustFunction { tcx }.write(fn_abi)),
    }
}

/// Rust の呼び出し規約の関数の型：`rust(` 引数 `)->` 結果。
///
/// - レジスターの値一つか二つで渡る値は、その値の種類で書く。整数は幅と符号、浮動小数は幅、ポインターは `*void`。ポインターの先の
///   型は、呼び出す側が知らないことがある（`dyn` の値）ので書かない。
/// - ほかの値は、型の識別（`type_id_hash`。どの crate から見ても同じ値）で書く。`repr(transparent)` の型は中の値の型にする。
///   ライフタイムだけが違う型の関数は、互いのポインターで呼び出せるので、ライフタイムは全部消す（`WithoutLifetimes`）。
/// - 大きさの無い値は渡らないので書かない。
struct RustFunction<'tcx> {
    tcx: TyCtxt<'tcx>,
}

impl<'tcx> RustFunction<'tcx> {
    fn write(&self, fn_abi: &FnAbi<'tcx, Ty<'tcx>>) -> String {
        let passed = fn_abi.args.iter().filter(|arg| !arg.is_ignore());
        let arguments: Vec<String> = passed.map(|arg| self.value(arg)).collect();
        let result = if fn_abi.ret.is_ignore() { "void".to_string() } else { self.value(&fn_abi.ret) };
        format!("rust({})->{result}", arguments.join(","))
    }

    fn value(&self, value: &ArgAbi<'tcx, Ty<'tcx>>) -> String {
        match value.layout.backend_repr {
            BackendRepr::Scalar(one) => register_value(one.primitive()),
            BackendRepr::ScalarPair { a, b, .. } => {
                format!("{}+{}", register_value(a.primitive()), register_value(b.primitive()))
            }
            _ => {
                let ty = without_wrappers(self.tcx, value.layout.ty).fold_with(&mut WithoutLifetimes { tcx: self.tcx });
                format!("t({:032x})", self.tcx.type_id_hash(ty))
            }
        }
    }
}

/// 型の中のライフタイムを、`for<'a>` が束縛する物も含めて全部消す。
struct WithoutLifetimes<'tcx> {
    tcx: TyCtxt<'tcx>,
}

impl<'tcx> TypeFolder<TyCtxt<'tcx>> for WithoutLifetimes<'tcx> {
    fn cx(&self) -> TyCtxt<'tcx> {
        self.tcx
    }

    fn fold_binder<T: TypeFoldable<TyCtxt<'tcx>>>(&mut self, value: ty::Binder<'tcx, T>) -> ty::Binder<'tcx, T> {
        ty::Binder::dummy(value.skip_binder().fold_with(self))
    }

    fn fold_region(&mut self, _: ty::Region<'tcx>) -> ty::Region<'tcx> {
        self.tcx.lifetimes.re_erased
    }
}

/// レジスター一つの値の種類。
fn register_value(primitive: Primitive) -> String {
    match primitive {
        Primitive::Int(integer, signed) => format!("{}{}", if signed { 'i' } else { 'u' }, integer.size().bits()),
        Primitive::Float(float) => format!("f{}", float.size().bits()),
        Primitive::Pointer(_) => "*void".to_string(),
    }
}

/// `repr(transparent)` の包みを全部外した型。
fn without_wrappers<'tcx>(tcx: TyCtxt<'tcx>, mut ty: Ty<'tcx>) -> Ty<'tcx> {
    while let ty::Adt(adt, args) = *ty.kind()
        && adt.repr().transparent()
        && let Some(value) = transparent_value(tcx, adt, args)
    {
        ty = value;
    }
    ty
}

/// `repr(transparent)` の型 `adt` の、大きさのある一つの値の型。全部の値に大きさが無ければ `None`。
fn transparent_value<'tcx>(tcx: TyCtxt<'tcx>, adt: ty::AdtDef<'tcx>, args: ty::GenericArgs<'tcx>) -> Option<Ty<'tcx>> {
    let env = TypingEnv::fully_monomorphized();
    let sized = |ty: &Ty<'tcx>| !tcx.layout_of(env.as_query_input(*ty)).is_ok_and(|layout| layout.is_zst());
    adt.all_fields().map(|field| tcx.normalize_erasing_regions(env, field.ty(tcx, args))).find(sized)
}

/// Rust の型を直した C の型。
#[derive(Clone, PartialEq, Eq, Hash)]
enum CType {
    /// 基本の型。後ろの参照の表に入らない。
    Basic(&'static str),
    /// 名前の付いた構造体と共用体（`t(` 長さ `:` 名前 `)`）。C に同じ型の無い Rust の型は、Rust の型の名前を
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

    /// Rust の型を、同じ値を同じに渡す C の型にする（整数は幅と符号：`integer`）。
    fn c_type(&self, ty: Ty<'tcx>) -> CType {
        match *ty.kind() {
            ty::Bool => CType::Basic("bool"),
            ty::Char => CType::Basic("u32"),
            ty::Int(_) | ty::Uint(_) => self.integer(ty),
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
            ty::Adt(adt, args) if adt.repr().transparent() => match transparent_value(self.tcx, adt, args) {
                Some(value) => self.c_type(value),
                None => CType::Basic("void"),
            },
            ty::Adt(..) if ty.is_simd() => {
                let (count, element) = ty.simd_size_and_type(self.tcx);
                CType::Vector(count, Box::new(self.c_type(element)))
            }
            // 値を持たない列挙は、C の列挙と同じく値の整数の型。
            ty::Adt(adt, _) if adt.is_enum() && adt.is_payloadfree() => self.integer(ty),
            ty::Adt(adt, _) if adt.repr().c() => CType::Named(self.tcx.item_name(adt.did()).to_string()),
            _ => self.rust_named(ty),
        }
    }

    /// 整数の値の型（整数と、値を持たない列挙）を、幅と符号で：`s8`、`u8`、`i16`…`i128`、`u16`…`u128`（C の側も同じ。
    /// `char` と `int` と `long` の区別、列挙の名前を持たない）。
    fn integer(&self, ty: Ty<'tcx>) -> CType {
        let Some(BackendRepr::Scalar(scalar)) = self.layout(ty).map(|layout| layout.backend_repr) else {
            return self.rust_named(ty);
        };
        let Primitive::Int(integer, signed) = scalar.primitive() else {
            return self.rust_named(ty);
        };
        CType::Basic(match (integer.size().bits(), signed) {
            (8, true) => "s8",
            (8, false) => "u8",
            (16, true) => "i16",
            (16, false) => "u16",
            (32, true) => "i32",
            (32, false) => "u32",
            (64, true) => "i64",
            (64, false) => "u64",
            (128, true) => "i128",
            (128, false) => "u128",
            _ => return self.rust_named(ty),
        })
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
