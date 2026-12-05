use crate::spec::{Arch, StackProbeType, Target, TargetMetadata, TargetOptions, base};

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
        data_layout: "e-m:e-p272:64:64-i64:64-i128:128-n8:16:32:64-S128".into(),
        options: TargetOptions {
            // 命令の下限は x86-64-v3 と FSGSBASE（clang の Nocturne の既定と同じ。下限の名前は Nocturne の
            // common/x86_64/cpu_baseline.h）。下限の上の命令は、CPU の申告で選ぶ関数の任意の道
            // （`#[target_feature]`）の中だけに出る。
            cpu: "x86-64-v3".into(),
            features: "+fsgsbase".into(),
            // CMPXCHG16B は下限の機能。
            max_atomic_width: Some(128),
            stack_probes: StackProbeType::Inline,
            ..base::nocturne::opts()
        },
    }
}
