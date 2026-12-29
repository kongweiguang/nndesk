//! 同账号受信任设备显式接管协议扩展回归测试（Issue #74）：
//! 1. `FEAT_SAME_ACCOUNT_TAKEOVER == 1 << 22` 且不并入 `KNOWN_FEATURE_BITS`（组合根显式宣告）；
//! 2. 三个新变体严格追加在 `ControlMessage` 尾部（判别子 76 / 77 / 78），不改变既有变体序号；
//! 3. `required_feature_bit` / `has_required_features` 门控准确且编解码零误差。

use nndesk_protocol::{
    ControlMessage, CursorStateUpdate, CursorStreamScope, FEAT_SAME_ACCOUNT_TAKEOVER,
    KNOWN_FEATURE_BITS, MAX_CONTROL_MESSAGE_DISCRIMINANT, SessionTakeoverConflict,
    decode_control_frame, encode_control_frame,
};

#[test]
fn same_account_takeover_feature_bit_is_explicit_opt_in() {
    assert_eq!(FEAT_SAME_ACCOUNT_TAKEOVER, 1 << 22);
    assert_eq!(
        KNOWN_FEATURE_BITS & FEAT_SAME_ACCOUNT_TAKEOVER,
        0,
        "FEAT_SAME_ACCOUNT_TAKEOVER 应由已适配组合根显式宣告，避免未适配跨仓端误收新变体"
    );
    assert_eq!(MAX_CONTROL_MESSAGE_DISCRIMINANT, 78);
}

#[test]
fn same_account_takeover_variants_preserve_discriminants_and_roundtrip() {
    // 确认既有最后一个变体 CursorState 仍为判别子 75。
    let prev_tail = ControlMessage::CursorState(CursorStateUpdate {
        stream: CursorStreamScope::Display {
            display_id: 0,
            binding_generation: 1,
        },
        epoch: 1,
        sequence: 1,
        visible: true,
        x_norm: 32768,
        y_norm: 32768,
        shape_id: 0,
        shape: None,
    });
    let prev_wire = encode_control_frame(&prev_tail).expect("encode CursorState");
    assert_eq!(prev_wire[4], 75);

    let cases = [
        (
            76u8,
            ControlMessage::SessionTakeoverRequest {
                force_replace_desktop: true,
            },
        ),
        (
            77u8,
            ControlMessage::SessionTakeoverConflict(SessionTakeoverConflict {
                holder_name: "Office-PC".to_owned(),
                takeover_allowed: true,
                reason: "SessionConflict { active_kind: Desktop }".to_owned(),
            }),
        ),
        (
            78u8,
            ControlMessage::SessionTakenOver {
                by_client_name: "iPhone".to_owned(),
                reason: "会话已被您的另一台设备（iPhone）接管".to_owned(),
            },
        ),
    ];

    for (expected_discriminant, msg) in cases {
        assert_eq!(msg.required_feature_bit(), FEAT_SAME_ACCOUNT_TAKEOVER);
        assert!(!msg.has_required_features(KNOWN_FEATURE_BITS));
        assert!(msg.has_required_features(KNOWN_FEATURE_BITS | FEAT_SAME_ACCOUNT_TAKEOVER));

        let wire = encode_control_frame(&msg).expect("encode takeover message");
        assert_eq!(wire[4], expected_discriminant);
        let decoded = decode_control_frame(&wire).expect("decode takeover message");
        assert_eq!(decoded, msg);
    }
}
