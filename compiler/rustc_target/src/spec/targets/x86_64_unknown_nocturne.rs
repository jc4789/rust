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
            cpu: "x86-64".into(),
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
