// .NOS（Nocturne の docs/nos.md）の読み書きと、Nocturne の LLVM の IR の印。形式の定義と読み手は LLVM が取り込む
// Nocturne の common/nos.h・common/nos_read.h の一つだけで、ここはそれを rustc へつなぐ。

#include "LLVMWrapper.h"

#include "llvm-c/TargetMachine.h"

#include "llvm/ADT/StringExtras.h"
#include "llvm/ADT/StringSet.h"
#include "llvm/IR/Constants.h"
#include "llvm/IR/GlobalVariable.h"
#include "llvm/IR/LegacyPassManager.h"
#include "llvm/IR/Metadata.h"
#include "llvm/IR/Module.h"
#include "llvm/IR/NOSAttributes.h"
#include "llvm/MC/MCSectionNOS.h"
#include "llvm/Object/NOS.h"
#include "llvm/Support/Error.h"
#include "llvm/Target/TargetMachine.h"
#include "llvm/Transforms/Utils/KCFIHash.h"

using namespace llvm;
using llvm::object::NOSFile;

/// 添付の名前 Name の中身 Data だけを持つ .NOBJ（塊の種類 ATTACHED：docs/nos.md の 5.5）を Out に書く。塊は、
/// 区画の名前を持ち `!exclude` の付いた大域の変数から、LLVM の .NOS の出力が作る。
extern "C" bool LLVMRustNOSWriteAttachedObject(LLVMTargetMachineRef TMR,
                                               const char *Name,
                                               size_t NameLen,
                                               const char *Data,
                                               size_t DataLen,
                                               RustStringRef Out) {
  TargetMachine &TM = *reinterpret_cast<TargetMachine *>(TMR);
  LLVMContext Context;
  Module M("rustc.attached", Context);
  M.setTargetTriple(TM.getTargetTriple());
  M.setDataLayout(TM.createDataLayout());

  Constant *Init = ConstantDataArray::get(
      Context,
      ArrayRef(reinterpret_cast<const uint8_t *>(Data), DataLen));
  auto *Global = new GlobalVariable(M, Init->getType(), /*isConstant=*/true,
                                    GlobalValue::PrivateLinkage, Init,
                                    "rustc.attached");
  Global->setSection(StringRef(Name, NameLen));
  Global->setAlignment(Align(1));
  Global->setMetadata(LLVMContext::MD_exclude, MDNode::get(Context, {}));

  SmallVector<char, 0> Buffer;
  raw_svector_ostream Stream(Buffer);
  legacy::PassManager Passes;
  if (TM.addPassesToEmitFile(Passes, Stream, nullptr,
                             CodeGenFileType::ObjectFile)) {
    LLVMRustSetLastError("the target machine cannot write .NOBJ objects");
    return false;
  }
  Passes.run(M);
  RawRustStringOstream(Out) << StringRef(Buffer.data(), Buffer.size());
  return true;
}

enum class LLVMRustNOSLookup { Found, Missing, Invalid };

static bool readNOS(const char *Data, size_t Len, RustStringRef Error,
                    std::optional<NOSFile> &File) {
  Expected<NOSFile> Read =
      NOSFile::read(MemoryBufferRef(StringRef(Data, Len), ""));
  if (!Read) {
    RawRustStringOstream(Error) << toString(Read.takeError());
    return false;
  }
  File.emplace(std::move(*Read));
  return true;
}

/// 名前 Name の添付のデータの、ファイルの中の位置と大きさ。.NOBJ では ATTACHED の塊（同じ名前が二つ以上なら最初の
/// 物）、イメージでは表 ATTACHED の項（docs/nos.md の 3.9）。
extern "C" LLVMRustNOSLookup
LLVMRustNOSFindAttached(const char *Data, size_t Len, const char *Name,
                        size_t NameLen, size_t *Offset, size_t *Size,
                        RustStringRef Error) {
  std::optional<NOSFile> File;
  if (!readNOS(Data, Len, Error, File))
    return LLVMRustNOSLookup::Invalid;
  StringRef Want(Name, NameLen);
  if (File->isObject()) {
    for (const nos_chunk &Chunk : File->table<nos_chunk>(NOS_TABLE_CHUNKS)) {
      if (Chunk.kind != NOS_CHUNK_ATTACHED ||
          File->text(Chunk.name, Chunk.name_bytes) != Want)
        continue;
      *Offset = Chunk.data_offset;
      *Size = Chunk.bytes;
      return LLVMRustNOSLookup::Found;
    }
    return LLVMRustNOSLookup::Missing;
  }
  const nos_attached *Attached = nos_attached_find(
      &File->raw(), Want.bytes_begin(), Want.size());
  if (!Attached)
    return LLVMRustNOSLookup::Missing;
  *Offset = Attached->offset;
  *Size = Attached->bytes;
  return LLVMRustNOSLookup::Found;
}

/// イメージの頭の名前（ほかのイメージが、これをライブラリーの名前としてインポートする）。
extern "C" bool LLVMRustNOSImageName(const char *Data, size_t Len,
                                     RustStringRef Name, RustStringRef Error) {
  std::optional<NOSFile> File;
  if (!readNOS(Data, Len, Error, File))
    return false;
  if (!File->isImage()) {
    RawRustStringOstream(Error) << "not a .NOS image";
    return false;
  }
  RawRustStringOstream(Name) << File->name();
  return true;
}

/// 宣言 Value を、ライブラリー Library からのインポートにする。
extern "C" void LLVMRustNOSSetImport(LLVMValueRef Value, const char *Library,
                                     size_t LibraryLen) {
  nos::setAttribute(*cast<GlobalObject>(unwrap(Value)), nos::ImportAttr,
                    StringRef(Library, LibraryLen));
}

/// 定数 Global を、イメージの表 Table の項にする（docs/nos.md の 3.7）。
extern "C" void LLVMRustNOSSetTable(LLVMValueRef Global, const char *Table,
                                    size_t TableLen) {
  nos::setAttribute(*cast<GlobalObject>(unwrap(Global)), nos::TableAttr,
                    StringRef(Table, TableLen));
}

/// Name が表の塊になれる表の名前か（docs/nos.md の 5.3）。語彙は読み手（common/nos_read.h）の表の規則で、LLVM の .NOS の
/// 出力が表の塊を作る時と同じ NOS::chunkTable で引く。
extern "C" bool LLVMRustNOSIsTable(const char *Name, size_t NameLen) {
  return NOS::chunkTable(StringRef(Name, NameLen)) != 0;
}

/// コンパイラーが出す libcall と中核のライブラリーの関数を、中核のライブラリーからインポートする（Nocturne の
/// docs/nocturne-clang-cli.md の 2.2）。
extern "C" void LLVMRustNOSSetLibcallImports(LLVMModuleRef M, const char *Library, size_t LibraryLen) {
  Module &Mod = *unwrap(M);
  LLVMContext &Ctx = Mod.getContext();
  StringRef Lib(Library, LibraryLen);
  Mod.addModuleFlag(Module::Error, nos::LibcallImportsFlag,
                    MDString::get(Ctx, Lib));
  // core.NLIB が持つのは mem* と compiler-rt の組み込み関数（__*）だけで、
  // LLVM バックエンドが frem や数学 intrinsic から下げる ISO C の数学関数は c.NLIB にある。
  // Clang が <math.h> から残す nocturne-declared-imports と同じ仕組みで c へ振り分ける。
  if (Lib == "core") {
    static constexpr const char *CMathLibcalls[] = {
        "acos", "acosf", "acosl", "asin", "asinf", "asinl",
        "atan", "atanf", "atanl", "atan2", "atan2f", "atan2l",
        "cbrt", "cbrtf", "cbrtl", "ceil", "ceilf", "ceill",
        "copysign", "copysignf", "copysignl", "cos", "cosf", "cosl",
        "cosh", "coshf", "coshl", "erf", "erff", "erfl",
        "erfc", "erfcf", "erfcl", "exp", "expf", "expl",
        "exp2", "exp2f", "exp2l", "expm1", "expm1f", "expm1l",
        "fabs", "fabsf", "fabsl", "fdim", "fdimf", "fdiml",
        "floor", "floorf", "floorl", "fma", "fmaf", "fmal",
        "fmax", "fmaxf", "fmaxl", "fmin", "fminf", "fminl",
        "fmod", "fmodf", "fmodl", "frexp", "frexpf", "frexpl",
        "hypot", "hypotf", "hypotl", "ilogb", "ilogbf", "ilogbl",
        "ldexp", "ldexpf", "ldexpl", "lgamma", "lgammaf", "lgammal",
        "llrint", "llrintf", "llrintl", "llround", "llroundf", "llroundl",
        "log", "logf", "logl", "log10", "log10f", "log10l",
        "log1p", "log1pf", "log1pl", "log2", "log2f", "log2l",
        "logb", "logbf", "logbl", "lrint", "lrintf", "lrintl",
        "lround", "lroundf", "lroundl", "modf", "modff", "modfl",
        "nearbyint", "nearbyintf", "nearbyintl", "nextafter", "nextafterf", "nextafterl",
        "pow", "powf", "powl", "remainder", "remainderf", "remainderl",
        "remquo", "remquof", "remquol", "rint", "rintf", "rintl",
        "round", "roundf", "roundl", "scalbln", "scalblnf", "scalblnl",
        "scalbn", "scalbnf", "scalbnl", "sin", "sinf", "sinl",
        "sinh", "sinhf", "sinhl", "sqrt", "sqrtf", "sqrtl",
        "tan", "tanf", "tanl", "tanh", "tanhf", "tanhl",
        "tgamma", "tgammaf", "tgammal", "trunc", "truncf", "truncl",
    };
    NamedMDNode *DI = Mod.getOrInsertNamedMetadata(nos::DeclaredImportsMetadata);
    Metadata *LibC = MDString::get(Ctx, "c");
    for (const char *Name : CMathLibcalls)
      DI->addOperand(MDNode::get(Ctx, {MDString::get(Ctx, Name), LibC}));
  }
}

/// 呼び出しの形の印の値（docs/nos.md の 3.5）。rustc の側の名前で、印の番号は common/nos.h の物にする。
enum class LLVMRustNOSShapeKind {
  Void,
  Bool,
  S8,
  U8,
  S16,
  U16,
  S32,
  U32,
  I64,
  Ptr,
  I128,
  F16,
  BF16,
  F32,
  F64,
  F128,
  Vec,
  AggFloat,
  AggData,
};

struct LLVMRustNOSShapeValue {
  LLVMRustNOSShapeKind Kind;
  uint64_t Bytes;
  uint64_t Align;
};

static void appendShapeWord(std::string &Out, uint64_t Word) {
  for (unsigned I = 0; I < 8; ++I)
    Out.push_back(static_cast<char>(Word >> (8 * I)));
}

static void appendShapeValue(std::string &Out,
                             const LLVMRustNOSShapeValue &Value) {
  switch (Value.Kind) {
  case LLVMRustNOSShapeKind::Void:
    return appendShapeWord(Out, NOS_SHAPE_VAL_VOID);
  case LLVMRustNOSShapeKind::Bool:
    return appendShapeWord(Out, NOS_SHAPE_VAL_BOOL);
  case LLVMRustNOSShapeKind::S8:
    return appendShapeWord(Out, NOS_SHAPE_VAL_S8);
  case LLVMRustNOSShapeKind::U8:
    return appendShapeWord(Out, NOS_SHAPE_VAL_U8);
  case LLVMRustNOSShapeKind::S16:
    return appendShapeWord(Out, NOS_SHAPE_VAL_S16);
  case LLVMRustNOSShapeKind::U16:
    return appendShapeWord(Out, NOS_SHAPE_VAL_U16);
  case LLVMRustNOSShapeKind::S32:
    return appendShapeWord(Out, NOS_SHAPE_VAL_S32);
  case LLVMRustNOSShapeKind::U32:
    return appendShapeWord(Out, NOS_SHAPE_VAL_U32);
  case LLVMRustNOSShapeKind::I64:
    return appendShapeWord(Out, NOS_SHAPE_VAL_I64);
  case LLVMRustNOSShapeKind::Ptr:
    return appendShapeWord(Out, NOS_SHAPE_VAL_PTR);
  case LLVMRustNOSShapeKind::I128:
    return appendShapeWord(Out, NOS_SHAPE_VAL_I128);
  case LLVMRustNOSShapeKind::F16:
    return appendShapeWord(Out, NOS_SHAPE_VAL_F16);
  case LLVMRustNOSShapeKind::BF16:
    return appendShapeWord(Out, NOS_SHAPE_VAL_BF16);
  case LLVMRustNOSShapeKind::F32:
    return appendShapeWord(Out, NOS_SHAPE_VAL_F32);
  case LLVMRustNOSShapeKind::F64:
    return appendShapeWord(Out, NOS_SHAPE_VAL_F64);
  case LLVMRustNOSShapeKind::F128:
    return appendShapeWord(Out, NOS_SHAPE_VAL_F128);
  case LLVMRustNOSShapeKind::Vec:
    appendShapeWord(Out, NOS_SHAPE_VAL_VEC);
    return appendShapeWord(Out, Value.Bytes);
  case LLVMRustNOSShapeKind::AggFloat:
  case LLVMRustNOSShapeKind::AggData:
    appendShapeWord(Out, Value.Kind == LLVMRustNOSShapeKind::AggFloat
                             ? NOS_SHAPE_VAL_AGG_FLOAT
                             : NOS_SHAPE_VAL_AGG_DATA);
    appendShapeWord(Out, Value.Bytes);
    return appendShapeWord(Out, Value.Align);
  }
  report_fatal_error("unknown .NOS shape value");
}

/// 関数 Fn の呼び出しの形の印（docs/nos.md の 3.5）。Result が null なら、形の無い印（言語の前の段が作った宣言で、
/// 中核のライブラリーからの libcall ではない）。
extern "C" void LLVMRustNOSSetShape(LLVMValueRef Fn, bool Variadic, bool Wide,
                                    const LLVMRustNOSShapeValue *Result,
                                    const LLVMRustNOSShapeValue *Params,
                                    size_t Count) {
  Function &F = *cast<Function>(unwrap(Fn));
  if (!Result) {
    F.addFnAttr(nos::ShapeAttr);
    return;
  }
  std::string Shape;
  appendShapeWord(Shape, NOS_SHAPE_FN);
  appendShapeWord(Shape, (Variadic ? NOS_SHAPE_FN_VARIADIC : 0) |
                             (Wide ? NOS_SHAPE_FN_WIDE : 0));
  appendShapeValue(Shape, *Result);
  appendShapeWord(Shape, Count);
  for (const LLVMRustNOSShapeValue &Param : ArrayRef(Params, Count))
    appendShapeValue(Shape, Param);
  F.addFnAttr(nos::ShapeAttr, toHex(Shape, /*LowerCase=*/true));
}

/// 前向きの CFI の、関数の型の文字列 Type の識別子（Nocturne の docs/nocturne-native-abi.md の §0「前向きの CFI」）。
extern "C" uint64_t LLVMRustNOSForwardCFITypeId(const char *Type,
                                                size_t TypeLen) {
  return getKCFITypeID(StringRef(Type, TypeLen));
}

/// 関数単位の #[target_feature(enable = "...")] で有効になった LLVM サブターゲット機能
/// （"+pclmul,+sha,..."）を Nocturne の機能名へ変換し、nocturne-assumes 属性を付ける。
/// 呼ぶ側が CPU の申告を確かめてから呼ぶ関数の塊を ASSUMED にする（docs/nos.md 5.1）。
extern "C" void LLVMRustNOSSetAssumes(LLVMValueRef Fn, const char *Features,
                                      size_t FeaturesLen) {
  Function &F = *cast<Function>(unwrap(Fn));
  StringRef Raw(Features, FeaturesLen);
  SmallVector<StringRef, 16> Items;
  Raw.split(Items, ',', /*MaxSplit=*/-1, /*KeepEmpty=*/false);
  StringSet<> Enabled;
  for (StringRef Item : Items) {
    if (Item.consume_front("+") && !Item.empty())
      Enabled.insert(Item);
  }
  if (Enabled.empty())
    return;

  struct NocturneFeatEntry {
    const char *Name;
    const char *LLVM;
  };
  static constexpr NocturneFeatEntry Table[] = {
#define X86_NOCTURNE_FEATURE(NAME, LLVM) {NAME, LLVM},
#include "llvm/TargetParser/X86NocturneFeatures.def"
#undef X86_NOCTURNE_FEATURE
  };

  SmallVector<StringRef, 16> Matched;
  for (const NocturneFeatEntry &E : Table) {
    StringRef L(E.LLVM);
    if (L.empty())
      continue;
    SmallVector<StringRef, 4> Parts;
    L.split(Parts, ',', /*MaxSplit=*/-1, /*KeepEmpty=*/false);
    bool AllMatch = !Parts.empty();
    for (StringRef Part : Parts) {
      if (!Enabled.contains(Part)) {
        AllMatch = false;
        break;
      }
    }
    if (AllMatch)
      Matched.push_back(E.Name);
  }
  if (Matched.empty())
    return;
  std::string Joined;
  for (size_t I = 0; I < Matched.size(); ++I) {
    if (I > 0)
      Joined.push_back(',');
    Joined.append(Matched[I].data(), Matched[I].size());
  }
  F.addFnAttr(nos::AssumesAttr, Joined);
}
