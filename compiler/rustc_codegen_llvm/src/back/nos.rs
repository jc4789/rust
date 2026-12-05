//! .NOS（Nocturne の docs/nos.md）のオブジェクトとイメージの、rustc の側。形式を読み書きするのは LLVM（その .NOS の
//! 出力と、Nocturne の木の common/nos_read.h の読み手）で、ここはそれを rustc の流れにつなぐ。
//!
//! - rlib と静的なライブラリーは、入力の .NOBJ を nos-link の部分リンクでまとめた一つの .NOBJ（5.5）。アーカイブの
//!   形式は無い。rlib のメンバーのうちオブジェクトでないデータ（メタデータなど）は、名前を添付の名前にした塊
//!   ATTACHED を一つ持つ .NOBJ として入る。
//! - dylib と proc-macro のメタデータは、イメージの添付のデータ（3.9）。

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use rustc_codegen_ssa::back::archive::{
    ArchiveBuilder, ArchiveEntryKind, ArchiveSymbols, MetadataPosition,
};
use rustc_codegen_ssa::back::link::linker_and_flavor;
use rustc_codegen_ssa::back::metadata::{DYLIB_METADATA_NAME, DefaultMetadataLoader};
use rustc_data_structures::memmap::Mmap;
use rustc_data_structures::owned_slice::{OwnedSlice, try_slice_owned};
use rustc_metadata::creader::MetadataLoader;
use rustc_session::Session;
use rustc_target::spec::{BinaryFormat, Target};

use crate::back::write::create_informational_target_machine;
use crate::llvm;

/// rlib のメタデータの添付の名前（rustc_codegen_ssa の `link_rlib` が包む区画の名前）。
const RLIB_METADATA_NAME: &str = ".rmeta";

/// 名前 `name` の添付のデータを、`data` の中の範囲で返す。無ければ `None`。
pub(crate) fn find_attached<'a>(data: &'a [u8], name: &str) -> Result<Option<&'a [u8]>, String> {
    let mut offset = 0;
    let mut size = 0;
    let mut lookup = llvm::NOSLookup::Invalid;
    let error = llvm::build_string(|error| {
        lookup = unsafe {
            llvm::LLVMRustNOSFindAttached(
                data.as_ptr(),
                data.len(),
                name.as_ptr().cast(),
                name.len(),
                &mut offset,
                &mut size,
                error,
            )
        };
    })
    .unwrap_or_default();
    match lookup {
        llvm::NOSLookup::Found => Ok(Some(&data[offset..offset + size])),
        llvm::NOSLookup::Missing => Ok(None),
        llvm::NOSLookup::Invalid => Err(error),
    }
}

/// イメージの頭の名前。ほかのイメージは、これをライブラリーの名前としてインポートする。
pub(crate) fn image_name(path: &Path) -> Result<String, String> {
    let file =
        File::open(path).map_err(|e| format!("failed to open '{}': {e}", path.display()))?;
    let data = unsafe { Mmap::map(file) }
        .map_err(|e| format!("failed to mmap '{}': {e}", path.display()))?;
    let mut ok = false;
    let mut error = String::new();
    let name = llvm::build_string(|name| {
        error = llvm::build_string(|error| {
            ok = unsafe { llvm::LLVMRustNOSImageName(data.as_ptr(), data.len(), name, error) };
        })
        .unwrap_or_default();
    })
    .map_err(|_| format!("the image name of '{}' is not UTF-8", path.display()))?;
    if ok { Ok(name) } else { Err(format!("'{}': {error}", path.display())) }
}

/// 添付の名前 `name` の中身 `data` だけを持つ .NOBJ。rlib のメンバーにするデータを包む。
pub(crate) fn create_wrapper_file(
    sess: &Session,
    name: String,
    data: &[u8],
) -> (Vec<u8>, MetadataPosition) {
    let tm = create_informational_target_machine(sess);
    let mut ok = false;
    let object = llvm::build_byte_buffer(|out| {
        ok = unsafe {
            llvm::LLVMRustNOSWriteAttachedObject(
                tm.raw(),
                name.as_ptr().cast(),
                name.len(),
                data.as_ptr(),
                data.len(),
                out,
            )
        };
    });
    if !ok {
        let error = llvm::last_error().unwrap_or_default();
        sess.dcx().fatal(format!("could not write the .NOBJ for `{name}`: {error}"));
    }
    (object, MetadataPosition::First)
}

/// メタデータの読み手。.NOS の target では、rlib と dylib のメタデータを添付のデータから読み、ほかの target は
/// 既定の読み手に任せる。
pub(crate) struct LlvmMetadataLoader;

fn load_attached(path: &Path, name: &str) -> Result<OwnedSlice, String> {
    let file =
        File::open(path).map_err(|e| format!("failed to open file '{}': {e}", path.display()))?;
    let data = unsafe { Mmap::map(file) }
        .map_err(|e| format!("failed to mmap file '{}': {e}", path.display()))?;
    try_slice_owned(data, |data| {
        find_attached(data, name)
            .map_err(|e| format!("'{}': {e}", path.display()))?
            .ok_or_else(|| format!("no attached `{name}` in '{}'", path.display()))
    })
}

impl MetadataLoader for LlvmMetadataLoader {
    fn get_rlib_metadata(&self, target: &Target, path: &Path) -> Result<OwnedSlice, String> {
        match target.binary_format {
            BinaryFormat::Nos => load_attached(path, RLIB_METADATA_NAME),
            _ => DefaultMetadataLoader.get_rlib_metadata(target, path),
        }
    }

    fn get_dylib_metadata(&self, target: &Target, path: &Path) -> Result<OwnedSlice, String> {
        match target.binary_format {
            BinaryFormat::Nos => load_attached(path, DYLIB_METADATA_NAME),
            _ => DefaultMetadataLoader.get_dylib_metadata(target, path),
        }
    }
}

/// rlib と静的なライブラリー：入力の .NOBJ を、nos-link の部分リンク（`--kind=object`）で一つの .NOBJ にする。
/// 部分リンクは全部の塊と翻訳単位の番号を残し、イメージを結ぶリンカーが使われない翻訳単位を捨てる（docs/nos.md
/// の 5.5）。
pub(crate) struct NosObjectBuilder<'a> {
    sess: &'a Session,
    inputs: Vec<PathBuf>,
}

impl<'a> NosObjectBuilder<'a> {
    pub(crate) fn new(sess: &'a Session) -> Self {
        NosObjectBuilder { sess, inputs: Vec::new() }
    }

    fn add(&mut self, path: &Path) {
        if !self.inputs.iter().any(|input| input == path) {
            self.inputs.push(path.to_path_buf());
        }
    }
}

impl ArchiveBuilder for NosObjectBuilder<'_> {
    fn add_file(&mut self, path: &Path, _kind: ArchiveEntryKind) {
        self.add(path);
    }

    fn add_archive(
        &mut self,
        archive: &Path,
        _kind: rustc_codegen_ssa::back::archive::AddArchiveKind<'_>,
    ) -> io::Result<()> {
        self.add(archive);
        Ok(())
    }

    fn build(self: Box<Self>, output: &Path, symbols: Option<ArchiveSymbols>) -> bool {
        if symbols.is_some_and(|symbols| symbols.hide || symbols.rename_suffix.is_some()) {
            self.sess.dcx().fatal(
                "a .NOBJ keeps the names of its objects: hiding and renaming the symbols of a \
                 static library is not available",
            );
        }
        if self.inputs.is_empty() {
            return false;
        }
        let (linker, _) = linker_and_flavor(self.sess);
        let mut out = OsString::from("--out=");
        out.push(output);
        let result = Command::new(&linker).arg("--kind=object").arg(out).args(&self.inputs).output();
        match result {
            Ok(result) if result.status.success() => true,
            Ok(result) => self.sess.dcx().fatal(format!(
                "`{}` could not join the objects of '{}':\n{}",
                linker.display(),
                output.display(),
                String::from_utf8_lossy(&result.stderr)
            )),
            Err(error) => {
                self.sess.dcx().fatal(format!("could not run `{}`: {error}", linker.display()))
            }
        }
    }
}
