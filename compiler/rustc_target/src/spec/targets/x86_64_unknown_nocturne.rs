use crate::spec::{
    Arch, Cc, LinkerFlavor, StackProbeType, Target, TargetMetadata, TargetOptions, base,
};

pub(crate) fn target() -> Target {
    Target {
        llvm_target: "x86_64-unknown-nocturne".into(),
        metadata: TargetMetadata {
            description: Some("x86_64 Nocturne OS".into()),
            tier: Some(3),
            host_tools: Some(true),
            std: Some(true),
        },
        pointer_width: 64,
        arch: Arch::X86_64,
        data_layout:
            "e-m:e-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-f80:128-n8:16:32:64-S128".into(),
        options: TargetOptions {
            // 命令の下限は x86-64-v4（AVX-512 の F・BW・CD・DQ・VL。clang の Nocturne の既定と同じ）。関数の呼び方
            // （Nocturne の docs/nocturne-native-abi.md の §0）は 256 bit と 512 bit の値を ymm と zmm 一つで渡すので、
            // AVX-512 が無いと LLVM は一つの値を二つのレジスターに分ける。
            cpu: "x86-64-v4".into(),
            max_atomic_width: Some(64),
            stack_probes: StackProbeType::Inline,
            // clang の既定の target はホストのもの：いつも言う。
            pre_link_args: TargetOptions::link_args(
                LinkerFlavor::Nos(Cc::Yes),
                &["--target=x86_64-unknown-nocturne"],
            ),
            ..base::nocturne::opts()
        },
    }
}
