//! 前向きの CFI の関数の型の文字列。識別子（文字列の BLAKE3）は LLVM が作る。
//!
//! C の呼び方の関数は、同じ呼び方で呼ぶ C の宣言に直してから、`N!` の型の符号で書く。C と C++ の同じ宣言と同じ文字列になるので、
//! C の関数へのポインターで Rust の関数を呼べ、その逆もできる。
//!
//! Rust の呼び方の関数は Rust の中だけで呼ばれるので、型は rustc が持つ識別（`type_id_hash`。どの crate から見ても同じ値）で書く。
//! 関数は、間接に呼ばれ方（`Role`）を一つだけ持つ。

use rustc_abi::{BackendRepr, CanonAbi, Primitive, X86Call};
use rustc_attr_ir::lang_items::LangItem;
use rustc_data_structures::fx::FxHashMap;
use rustc_hir as hir;
use rustc_middle::ty::print::with_no_trimmed_paths;
use rustc_middle::ty::{
    self, AssocContainer, FloatTy, GenericArgs, Instance, InstanceKind, ReifyReason, ShimKind, TraitRef, Ty,
    TyCtxt, TypingEnv,
};
use rustc_span::def_id::DefId;
use rustc_span::{DUMMY_SP, bug, sym};
use rustc_target::callconv::{ArgAbi, FnAbi};
use rustc_trait_selection::traits;

/// 関数の型の文字列。識別子を持たない関数（UEFI のファームウェアの呼び方）は `None`。`instance` は、呼ばれる関数か、表の項を通す
/// 呼び出し。関数ポインターを通す呼び出しでは `None`。`wide` は、関数の型の後ろに印 `w` を付けるか（広い形のコードの、広い形で渡る
/// 値を持つ関数）。
pub fn function_type<'tcx>(
    tcx: TyCtxt<'tcx>,
    fn_abi: &FnAbi<'tcx, Ty<'tcx>>,
    instance: Option<Instance<'tcx>>,
    wide: bool,
) -> Option<String> {
    match fn_abi.conv {
        CanonAbi::X86(X86Call::Win64) => None,
        CanonAbi::C => Some(Encoder::new(tcx).function(fn_abi, wide)),
        _ => Some(match instance.map_or(Role::Pointer, |instance| role(tcx, instance)) {
            Role::Pointer => pointer_type(tcx, fn_abi),
            Role::Method(method, of) => method_type(tcx, method, of),
            Role::Drop => String::from("rust drop"),
        }),
    }
}

/// Rust の呼び方の関数が、どこから間接に呼ばれるか。
enum Role<'tcx> {
    /// 関数ポインター。
    Pointer,
    /// `dyn` の表の、trait の関数の項。
    Method(DefId, TraitRef<'tcx>),
    /// `dyn` の表の、落とす処理の項。呼ぶ側は、落とす値の型を知らない。
    Drop,
}

fn role<'tcx>(tcx: TyCtxt<'tcx>, instance: Instance<'tcx>) -> Role<'tcx> {
    let method = match instance.def {
        InstanceKind::Virtual(def_id, _) if tcx.is_lang_item(def_id, LangItem::DropGlue) => return Role::Drop,
        InstanceKind::Shim(ShimKind::DropGlue(..)) => return Role::Drop,
        InstanceKind::Virtual(method, _) | InstanceKind::Shim(ShimKind::VTable(method)) => {
            Some((method, TraitRef::from_assoc(tcx, tcx.parent(method), instance.args)))
        }
        InstanceKind::Item(_)
        | InstanceKind::Shim(
            ShimKind::FnPtr(..)
            | ShimKind::Reify(_, Some(ReifyReason::Vtable))
            | ShimKind::ConstructCoroutineInClosure { .. }
            | ShimKind::FutureDropPoll(..)
            | ShimKind::AsyncDropGlue(..),
        ) => closure_method(tcx, instance).or_else(|| table_method(tcx, instance)),
        InstanceKind::Intrinsic(_)
        | InstanceKind::LlvmIntrinsic(_)
        | InstanceKind::Shim(
            ShimKind::Reify(..)
            | ShimKind::ClosureOnce { .. }
            | ShimKind::ThreadLocal(_)
            | ShimKind::Clone(..)
            | ShimKind::FnPtrAsPtr(..)
            | ShimKind::FnPtrFromPtr(..)
            | ShimKind::AsyncDropGlueCtor(..),
        ) => None,
    };
    method.map_or(Role::Pointer, |(method, of)| Role::Method(method, of))
}

/// クロージャーとコルーチンの本体は、自分の種類の trait の関数として、表から呼ばれる。
fn closure_method<'tcx>(tcx: TyCtxt<'tcx>, instance: Instance<'tcx>) -> Option<(DefId, TraitRef<'tcx>)> {
    let def_id = instance.def_id();
    if !tcx.is_closure_like(def_id) {
        return None;
    }
    let body = instance.ty(tcx, TypingEnv::fully_monomorphized());
    let item = |item| tcx.require_lang_item(item, DUMMY_SP);
    let (of, method, input) = match body.kind() {
        ty::Closure(_, args) => {
            let closure = args.as_closure();
            let kind = tcx.fn_trait_kind_to_def_id(closure.kind()).unwrap();
            (kind, None, Some(tcx.instantiate_bound_regions_with_erased(closure.sig()).inputs()[0]))
        }
        ty::CoroutineClosure(_, args) => {
            let sig = tcx.instantiate_bound_regions_with_erased(args.as_coroutine_closure().coroutine_closure_sig());
            (item(LangItem::FnOnce), None, Some(sig.tupled_inputs_ty))
        }
        ty::Coroutine(_, args) => {
            use hir::CoroutineDesugaring::{Async, AsyncGen, Gen};
            let (of, method, input) = match tcx.coroutine_kind(def_id).unwrap() {
                hir::CoroutineKind::Coroutine(_) => {
                    (LangItem::Coroutine, LangItem::CoroutineResume, Some(args.as_coroutine().resume_ty()))
                }
                hir::CoroutineKind::Desugared(Async, _) => (LangItem::Future, LangItem::FuturePoll, None),
                hir::CoroutineKind::Desugared(Gen, _) => (LangItem::Iterator, LangItem::IteratorNext, None),
                hir::CoroutineKind::Desugared(AsyncGen, _) => {
                    (LangItem::AsyncIterator, LangItem::AsyncIteratorPollNext, None)
                }
            };
            (item(of), Some(item(method)), input)
        }
        _ => bug!("closure_method: unexpected type `{body:?}`"),
    };
    // Fn、FnMut、FnOnce の関数は、それぞれ一つだけ。
    let method = method.or_else(|| {
        tcx.associated_items(of).in_definition_order().find(|item| item.is_fn()).map(|item| item.def_id)
    });
    Some((method.unwrap(), TraitRef::new_from_args(tcx, of, tcx.mk_args_trait(body, input.map(Into::into)))))
}

/// impl の関数と、trait が既定の本体を持つ関数が、表の項になりうるなら、その trait の関数。
fn table_method<'tcx>(tcx: TyCtxt<'tcx>, instance: Instance<'tcx>) -> Option<(DefId, TraitRef<'tcx>)> {
    let item = tcx.opt_associated_item(instance.def_id())?;
    let holder = tcx.parent(item.def_id);
    let (method, of) = match item.container {
        AssocContainer::TraitImpl(Ok(method)) => {
            let of = tcx.impl_trait_ref(holder);
            let env = TypingEnv::fully_monomorphized();
            (method, tcx.instantiate_and_normalize_erasing_regions(instance.args, env, of))
        }
        AssocContainer::Trait => (item.def_id, TraitRef::from_assoc(tcx, holder, instance.args)),
        _ => return None,
    };
    let in_table = tcx.is_dyn_compatible(of.def_id)
        && traits::is_vtable_safe_method(tcx, of.def_id, tcx.associated_item(method));
    in_table.then_some((method, of))
}

/// 表の項の型：trait の関数と trait の型の引数、受け手を除いた引数と結果。受け手の型は、呼ぶ側では消えているので書かない。
fn method_type<'tcx>(tcx: TyCtxt<'tcx>, method: DefId, of: TraitRef<'tcx>) -> String {
    let with_self = |receiver: Ty<'tcx>| {
        GenericArgs::for_item(tcx, method, |param, _| match param.index as usize {
            0 => receiver.into(),
            index => of.args.get(index).copied().unwrap_or(tcx.lifetimes.re_erased.into()),
        })
    };
    let name = Ty::new_fn_def(tcx, method, with_self(tcx.types.unit));
    let sig = tcx.normalize_erasing_late_bound_regions(
        TypingEnv::fully_monomorphized(),
        tcx.fn_sig(method).instantiate(tcx, with_self(of.self_ty())).skip_norm_wip(),
    );
    let passed = signature(tcx, sig.inputs()[1..].iter().copied(), sig.output());
    format!("rust method {:x} {passed}", tcx.type_id_hash(name))
}

/// 関数ポインターから呼ばれる関数の型：引数と結果。大きさの無い値は渡らないので、書かない。
fn pointer_type<'tcx>(tcx: TyCtxt<'tcx>, fn_abi: &FnAbi<'tcx, Ty<'tcx>>) -> String {
    let inputs = fn_abi.args.iter().filter(|arg| !arg.is_ignore()).map(|arg| arg.layout.ty);
    let output = if fn_abi.ret.is_ignore() { tcx.types.unit } else { fn_abi.ret.layout.ty };
    format!("rust pointer {}", signature(tcx, inputs, output))
}

/// 引数と結果の型の並びの識別。`repr(transparent)` の型は、中の値と同じに渡るので、中の値の型にする。
fn signature<'tcx>(tcx: TyCtxt<'tcx>, inputs: impl Iterator<Item = Ty<'tcx>>, output: Ty<'tcx>) -> String {
    let passed = |mut ty: Ty<'tcx>| {
        while let ty::Adt(adt, args) = *ty.kind()
            && adt.repr().transparent()
        {
            ty = transparent_value(tcx, adt, args).unwrap_or(tcx.types.unit);
        }
        ty
    };
    let types = Ty::new_tup_from_iter(tcx, inputs.chain([output]).map(passed));
    format!("{:x}", tcx.type_id_hash(types))
}

/// `repr(transparent)` の型 `adt` の、大きさのある一つの値の型。全部の値に大きさが無ければ `None`。
fn transparent_value<'tcx>(tcx: TyCtxt<'tcx>, adt: ty::AdtDef<'tcx>, args: ty::GenericArgs<'tcx>) -> Option<Ty<'tcx>> {
    let env = TypingEnv::fully_monomorphized();
    adt.all_fields()
        .map(|field| tcx.normalize_erasing_regions(env, field.ty(tcx, args)))
        .find(|&ty| !tcx.layout_of(env.as_query_input(ty)).is_ok_and(|layout| layout.is_zst()))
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
