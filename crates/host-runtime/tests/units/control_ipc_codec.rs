//! `control_ipc::codec` 硬件编码偏好发布裁决的纯单元测试。
//!
//! @author kongweiguang

use nndesk_domain::VideoCodecKind;
use nndesk_media::{
    CodecBackendKind, CodecDescriptor, CodecProbeReport, HardwareCodecGuardState,
    IsolatedCodecProbeOutcome, build_capabilities_from_descriptors,
    software_only_codec_probe_report,
};

use super::resolve_published_hardware_encoder_preference;

/// 构造声明具备硬件 H.264 编码器的确定性报告，避免测试依赖真实 GPU。
fn hardware_encoder_report() -> CodecProbeReport {
    let encoders = vec![CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::NvencNative,
        friendly_name: "Test NVENC H.264".to_owned(),
        is_hardware: true,
        score: CodecBackendKind::NvencNative.priority_score(),
    }];
    let decoders = Vec::new();
    let capabilities = build_capabilities_from_descriptors(&encoders, &decoders);
    CodecProbeReport {
        encoders,
        decoders,
        capabilities,
        preprobed_format_support: None,
    }
}

/// 构造给定报告与护盾状态的探测输出，集中复用避免测试样例重复样板代码。
fn outcome_with(
    report: CodecProbeReport,
    guard_state: HardwareCodecGuardState,
) -> IsolatedCodecProbeOutcome {
    IsolatedCodecProbeOutcome {
        report,
        guard_state,
        freshly_tripped_fault: false,
    }
}

/// 校验平台支持标志、护盾状态、策略/用户门控与 `has_encoder_override` 的全部组合分支。
#[test]
fn resolve_published_hardware_encoder_preference_covers_all_branches() {
    let hw_report = hardware_encoder_report();
    let sw_report = software_only_codec_probe_report();
    let active_hw = outcome_with(
        hw_report.clone(),
        HardwareCodecGuardState::Active {
            hw_encoder: true,
            hw_decoder: false,
        },
    );
    let active_sw = outcome_with(
        sw_report.clone(),
        HardwareCodecGuardState::SoftwareOnlyNoHardware,
    );
    let unsupported_with_hw_report =
        outcome_with(hw_report, HardwareCodecGuardState::PlatformUnsupported);
    let unsupported_sw = outcome_with(sw_report, HardwareCodecGuardState::PlatformUnsupported);

    // 平台不支持且无测试注入时，即便报告误宣称具备硬编能力也必须返回 false。
    assert!(!resolve_published_hardware_encoder_preference(
        true, true, false, &active_hw, false,
    ));
    // 平台支持但护盾为 PlatformUnsupported 且无测试注入时，也必须保持 false。
    assert!(!resolve_published_hardware_encoder_preference(
        true,
        true,
        true,
        &unsupported_with_hw_report,
        false,
    ));

    // 存在 encoder_override 时，只要配置偏好与用户开关均为真，Linux/PlatformUnsupported 也应保留硬编通路。
    assert!(resolve_published_hardware_encoder_preference(
        true,
        true,
        false,
        &unsupported_sw,
        true,
    ));
    assert!(resolve_published_hardware_encoder_preference(
        true,
        true,
        true,
        &unsupported_sw,
        true,
    ));

    // 策略配置或用户任一关闭时，即便存在 encoder_override 也绝不可旁路门控。
    assert!(!resolve_published_hardware_encoder_preference(
        false, true, true, &active_hw, true,
    ));
    assert!(!resolve_published_hardware_encoder_preference(
        true, false, true, &active_hw, true,
    ));

    // 正常支持平台按真实报告是否包含硬件编码器决定结果。
    assert!(resolve_published_hardware_encoder_preference(
        true, true, true, &active_hw, false,
    ));
    assert!(!resolve_published_hardware_encoder_preference(
        true, true, true, &active_sw, false,
    ));
}
