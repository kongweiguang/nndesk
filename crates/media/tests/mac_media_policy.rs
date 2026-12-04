//! macOS 原生媒体与输入跨平台策略全量单元测试（可在 Windows/Linux/macOS 三端 100% 运行）：
//! 覆盖 `annex_b` Annex-B ↔ AVCC/HVCC 双向转换与参数集提取/剥离/变更检测/截断流防御、
//! `mac_vt_policy` 全分支策略与 `-12903` 恢复状态机、Retina 逻辑点坐标换算、
//! Grapheme 字素簇 ≤20 UTF-16 分块、连击 `clickState`、权威 `CGEventFlags`、
//! 滚轮 `Pixel`/`Line` + `Shift+Scroll` 以及 CoreAudio Process Tap 版本门控与无锁环形缓冲。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_application::ports::media::DisplayInfo;
use nndesk_domain::{ColorDepth, VideoCodecKind};
use nndesk_media::{
    audio::mac_coreaudio_tap::{
        LockFreeAudioRingBuffer, parse_macos_product_version, supports_coreaudio_process_tap,
    },
    codec::{
        annex_b::{
            ANNEX_B_START_CODE, ParameterSetCache, annex_b_to_length_prefixed,
            append_vt_sample_to_annex_b, contains_idr, is_idr_nal, is_parameter_set_nal,
            iter_annex_b_nals, iter_length_prefixed_nals, length_prefixed_to_annex_b,
            nal_unit_type,
        },
        mac_vt_policy::{
            VT_INVALID_SESSION_ERR, VtColorPrimaries, VtColorimetry, VtDecodeRecoveryState,
            VtEncodeSeqGate, VtTransferFunction, VtYCbCrMatrix, cap_expected_fps,
            data_rate_limit_bytes_per_sec, select_vt_colorimetry, should_apply_data_rate_limits,
            should_try_low_latency,
        },
    },
    input::mac_cgevent::{
        CG_EVENT_FLAG_ALPHA_SHIFT, CG_EVENT_FLAG_ALTERNATE, CG_EVENT_FLAG_COMMAND,
        CG_EVENT_FLAG_CONTROL, CG_EVENT_FLAG_NUMERIC_PAD, CG_EVENT_FLAG_SECONDARY_FN,
        CG_EVENT_FLAG_SHIFT, MAC_SCROLL_LINES_PER_NOTCH, MAX_CGEVENT_UTF16_UNITS,
        MacClickStateTracker, MacLogicalDisplayRect, MacScrollAction, MacScrollUnit,
        build_authoritative_cg_flags, chunk_unicode_for_cgevent, compute_mac_scroll_action,
        map_normalized_to_mac_logical_point, split_grapheme_clusters,
    },
};
use nndesk_protocol::{ModifierFlags, MouseButton};

/// 验证 Annex-B（3 字节与 4 字节起始码混合）↔ AVCC/HVCC 双向无损互转，覆盖 1/2/4 字节长度字段。
#[test]
fn annex_b_and_length_prefixed_bidirectional_roundtrip() {
    // 构造混合 3 字节与 4 字节起始码的 H.264 帧：SPS (0x67) + PPS (0x68) + IDR (0x65)
    let sps = [0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9];
    let pps = [0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];
    let idr = [0x65, 0x88, 0x84, 0x00, 0x10, 0x20, 0x30];

    let mut annex_b = Vec::new();
    annex_b.extend_from_slice(&[0, 0, 1]);
    annex_b.extend_from_slice(&sps);
    annex_b.extend_from_slice(&ANNEX_B_START_CODE);
    annex_b.extend_from_slice(&pps);
    annex_b.extend_from_slice(&[0, 0, 1]);
    annex_b.extend_from_slice(&idr);

    let mut avcc = Vec::new();
    let count = annex_b_to_length_prefixed(&annex_b, None, &mut avcc).expect("annex_b -> avcc");
    assert_eq!(count, 3);

    let parsed = iter_length_prefixed_nals(&avcc, 4).expect("parse 4-byte avcc");
    assert_eq!(parsed, vec![sps.as_slice(), pps.as_slice(), idr.as_slice()]);

    let mut back_to_annex_b = Vec::new();
    let out_count =
        length_prefixed_to_annex_b(&avcc, 4, &mut back_to_annex_b).expect("avcc -> annex_b");
    assert_eq!(out_count, 3);
    let roundtrip_bodies: Vec<&[u8]> = iter_annex_b_nals(&back_to_annex_b)
        .into_iter()
        .map(|n| n.body)
        .collect();
    assert_eq!(
        roundtrip_bodies,
        vec![sps.as_slice(), pps.as_slice(), idr.as_slice()]
    );

    // 验证 1 字节与 2 字节长度前缀解析及转换
    let avcc_1b = [3u8, 0x65, 0xAA, 0xBB, 2u8, 0x41, 0xCC];
    let nals_1b = iter_length_prefixed_nals(&avcc_1b, 1).expect("1-byte length prefix");
    assert_eq!(nals_1b, vec![&[0x65, 0xAA, 0xBB][..], &[0x41, 0xCC][..]]);

    let avcc_2b = [0u8, 2u8, 0x67, 0x42, 0u8, 3u8, 0x68, 0xCE, 0x3C];
    let mut annex_from_2b = Vec::new();
    assert_eq!(
        length_prefixed_to_annex_b(&avcc_2b, 2, &mut annex_from_2b).expect("2-byte avcc"),
        2
    );
    assert_eq!(
        iter_annex_b_nals(&annex_from_2b)
            .into_iter()
            .map(|n| n.body)
            .collect::<Vec<_>>(),
        vec![&[0x67, 0x42][..], &[0x68, 0xCE, 0x3C][..]]
    );
}

/// 验证 H.264 SPS/PPS 与 HEVC VPS/SPS/PPS 的提取、剥离、字节级变更检测与 IDR 前置补齐。
#[test]
fn parameter_set_extraction_stripping_and_change_detection() {
    // --- H.264 路径 ---
    let sps_v1 = [0x67, 0x42, 0xE0, 0x1F];
    let sps_v2 = [0x67, 0x64, 0x00, 0x28];
    let pps_v1 = [0x68, 0xCE, 0x3C, 0x80];
    let idr = [0x65, 0x88, 0x80, 0x01];
    let p_slice = [0x41, 0x9A, 0x02];

    assert_eq!(nal_unit_type(VideoCodecKind::H264, &sps_v1), Some(7));
    assert!(is_parameter_set_nal(VideoCodecKind::H264, &sps_v1));
    assert!(is_parameter_set_nal(VideoCodecKind::H264, &pps_v1));
    assert!(is_idr_nal(VideoCodecKind::H264, &idr));
    assert!(!is_idr_nal(VideoCodecKind::H264, &p_slice));

    let mut frame1 = Vec::new();
    for nal in [&sps_v1[..], &pps_v1[..], &idr[..]] {
        frame1.extend_from_slice(&ANNEX_B_START_CODE);
        frame1.extend_from_slice(nal);
    }

    let mut cache = ParameterSetCache::new();
    let mut avcc = Vec::new();
    let u1 = cache
        .extract_and_strip_to_avcc(VideoCodecKind::H264, &frame1, &mut avcc)
        .expect("extract H.264 frame1");
    assert!(u1.summary.has_sps && u1.summary.has_pps && u1.summary.has_idr);
    assert!(u1.changed);
    assert!(u1.complete);
    assert_eq!(u1.vcl_nal_count, 1);
    assert_eq!(cache.raw_sps(), Some(sps_v1.as_slice()));
    assert_eq!(cache.raw_pps(), Some(pps_v1.as_slice()));
    assert_eq!(
        iter_length_prefixed_nals(&avcc, 4).expect("stripped avcc"),
        vec![idr.as_slice()]
    );

    // 相同参数集换用 3 字节起始码时不应误报 changed=true
    let mut frame1_3b = Vec::new();
    frame1_3b.extend_from_slice(&[0, 0, 1]);
    frame1_3b.extend_from_slice(&sps_v1);
    frame1_3b.extend_from_slice(&[0, 0, 1]);
    frame1_3b.extend_from_slice(&pps_v1);
    frame1_3b.extend_from_slice(&[0, 0, 1]);
    frame1_3b.extend_from_slice(&p_slice);
    avcc.clear();
    let u2 = cache
        .extract_and_strip_to_avcc(VideoCodecKind::H264, &frame1_3b, &mut avcc)
        .expect("extract H.264 frame2");
    assert!(!u2.changed, "仅起始码长度变化不应视为参数集变更");
    assert!(u2.complete);
    assert!(!u2.summary.has_idr);

    // SPS 实质变更时必须触发 changed=true
    let mut frame3 = Vec::new();
    frame3.extend_from_slice(&ANNEX_B_START_CODE);
    frame3.extend_from_slice(&sps_v2);
    frame3.extend_from_slice(&ANNEX_B_START_CODE);
    frame3.extend_from_slice(&idr);
    avcc.clear();
    let u3 = cache
        .extract_and_strip_to_avcc(VideoCodecKind::H264, &frame3, &mut avcc)
        .expect("extract H.264 frame3");
    assert!(u3.changed);
    assert_eq!(cache.raw_sps(), Some(sps_v2.as_slice()));

    // --- HEVC 路径：VPS(32) / SPS(33) / PPS(34) / IDR_W_RADL(19) ---
    let vps = [32u8 << 1, 0x01, 0x0C, 0x01];
    let hsps = [33u8 << 1, 0x01, 0x01, 0x60];
    let hpps = [34u8 << 1, 0x01, 0xC1, 0x72];
    let hidr = [19u8 << 1, 0x01, 0xAF, 0x00];

    assert_eq!(nal_unit_type(VideoCodecKind::Hevc, &vps), Some(32));
    assert!(is_parameter_set_nal(VideoCodecKind::Hevc, &vps));
    assert!(is_parameter_set_nal(VideoCodecKind::Hevc, &hsps));
    assert!(is_parameter_set_nal(VideoCodecKind::Hevc, &hpps));
    assert!(is_idr_nal(VideoCodecKind::Hevc, &hidr));

    let mut hvcc_payload = Vec::new();
    hvcc_payload.extend_from_slice(&(hidr.len() as u32).to_be_bytes());
    hvcc_payload.extend_from_slice(&hidr);

    let mut vt_annex_b = Vec::new();
    append_vt_sample_to_annex_b(
        &[&vps, &hsps, &hpps],
        &hvcc_payload,
        4,
        true,
        &mut vt_annex_b,
    )
    .expect("VT HEVC IDR -> Annex-B");
    assert!(contains_idr(VideoCodecKind::Hevc, &vt_annex_b));

    let mut hevc_cache = ParameterSetCache::new();
    let mut hvcc_stripped = Vec::new();
    let hu = hevc_cache
        .extract_and_strip_to_avcc(VideoCodecKind::Hevc, &vt_annex_b, &mut hvcc_stripped)
        .expect("extract HEVC");
    assert!(hu.summary.has_vps && hu.summary.has_sps && hu.summary.has_pps && hu.summary.has_idr);
    assert!(hu.changed && hu.complete);
    assert_eq!(hu.vcl_nal_count, 1);
    assert_eq!(hevc_cache.raw_vps(), Some(vps.as_slice()));
    assert_eq!(hevc_cache.raw_sps(), Some(hsps.as_slice()));
    assert_eq!(hevc_cache.raw_pps(), Some(hpps.as_slice()));
    assert_eq!(hvcc_stripped, hvcc_payload);
}

/// 验证 AVCC/HVCC 截断流、零长 NAL、非法长度宽度防御及失败时 `out` 缓冲原子回滚。
#[test]
fn truncated_and_malformed_avcc_streams_are_rejected_atomically() {
    let prefix = b"PRESERVE";
    let mut out = prefix.to_vec();

    // 1. 截断长度前缀（不足 4 字节）
    assert!(length_prefixed_to_annex_b(&[0x00, 0x00, 0x01], 4, &mut out).is_err());
    assert_eq!(out, prefix);

    // 2. 声明长度超过剩余字节数
    let truncated_payload = [0x00, 0x00, 0x00, 0x10, 0x65, 0x88, 0x84];
    assert!(length_prefixed_to_annex_b(&truncated_payload, 4, &mut out).is_err());
    assert_eq!(out, prefix);

    // 3. 第二条 NAL 截断时必须连同第一条一并回滚
    let partial_second = [
        0x00, 0x00, 0x00, 0x02, 0x65, 0x01, // 合法第一条
        0x00, 0x00, 0x00, 0x05, 0x41, 0x02, // 第二条声明 5 字节仅剩 2 字节
    ];
    assert!(length_prefixed_to_annex_b(&partial_second, 4, &mut out).is_err());
    assert_eq!(out, prefix);

    // 4. 零长度 NAL 必须拒绝
    let zero_len = [0x00, 0x00, 0x00, 0x00];
    assert!(length_prefixed_to_annex_b(&zero_len, 4, &mut out).is_err());
    assert_eq!(out, prefix);

    // 5. 非法长度字段宽度（0 / 3 / 8）必须拒绝
    for invalid_width in [0usize, 3, 5, 8] {
        assert!(iter_length_prefixed_nals(&[0x01, 0x65], invalid_width).is_err());
    }

    // 6. VideoToolbox 封装辅助遇空参数集或截断载荷均原子回滚
    assert!(
        append_vt_sample_to_annex_b(&[&[][..]], &[0, 0, 0, 1, 0x65], 4, true, &mut out).is_err()
    );
    assert_eq!(out, prefix);
    assert!(
        append_vt_sample_to_annex_b(&[&[0x67, 0x42][..]], &truncated_payload, 4, true, &mut out)
            .is_err()
    );
    assert_eq!(out, prefix);

    // 7. 孤立尾随 Annex-B 起始码不会 panic 且被安全忽略
    let orphan_start_code = [0x00, 0x00, 0x00, 0x01];
    assert!(iter_annex_b_nals(&orphan_start_code).is_empty());
}

/// 验证 `mac_vt_policy` 低延迟策略、H.264 Level 5.2 帧率封顶、`DataRateLimits` 与 VUI 色彩映射全分支。
#[test]
fn mac_vt_policy_encoder_rules_cover_all_branches() {
    // Apple Silicon vs Intel 低延迟决策
    assert!(should_try_low_latency(VideoCodecKind::H264, true));
    assert!(should_try_low_latency(VideoCodecKind::H264, false));
    assert!(should_try_low_latency(VideoCodecKind::Hevc, true));
    assert!(
        !should_try_low_latency(VideoCodecKind::Hevc, false),
        "Intel x86_64 HEVC 低延迟易失败应直接走标准速率控制"
    );
    assert!(!should_try_low_latency(VideoCodecKind::Av1, true));

    // DataRateLimits：低延迟禁用防丢帧，标准模式启用
    assert!(!should_apply_data_rate_limits(true));
    assert!(should_apply_data_rate_limits(false));
    assert_eq!(data_rate_limit_bytes_per_sec(20_000), 2_500_000);
    assert_eq!(data_rate_limit_bytes_per_sec(0), 1);

    // H.264 Level 5.2 (MaxMBPS = 2_073_600) 封顶计算
    // 4K (3840x2160): 240 * 135 = 32400 MB/frame -> 2_073_600 / 32400 = 64 fps
    assert_eq!(cap_expected_fps(VideoCodecKind::H264, 3840, 2160, 120), 64);
    assert_eq!(cap_expected_fps(VideoCodecKind::H264, 3840, 2160, 60), 60);
    // 5K (5120x2880): 320 * 180 = 57600 MB/frame -> 36 fps
    assert_eq!(cap_expected_fps(VideoCodecKind::H264, 5120, 2880, 60), 36);
    // 1080p (1920x1080): 120 * 68 = 8160 MB/frame -> 254 fps，144fps 不受限
    assert_eq!(cap_expected_fps(VideoCodecKind::H264, 1920, 1080, 144), 144);
    // HEVC 不受 H.264 Level 5.2 限制
    assert_eq!(cap_expected_fps(VideoCodecKind::Hevc, 3840, 2160, 120), 120);
    // 非法零尺寸原样返回
    assert_eq!(cap_expected_fps(VideoCodecKind::H264, 0, 1080, 60), 60);

    // VUI 色彩空间映射：SDR BT.709 vs HDR10 BT.2020-PQ
    let sdr = select_vt_colorimetry(VideoCodecKind::H264, ColorDepth::Bit8);
    assert_eq!(sdr, VtColorimetry::sdr_bt709());
    assert_eq!(sdr.primaries, VtColorPrimaries::ItuR709);
    assert_eq!(sdr.transfer, VtTransferFunction::ItuR709);
    assert_eq!(sdr.matrix, VtYCbCrMatrix::ItuR709);
    assert!(!sdr.is_hdr10);

    // H.264 即使传入 Bit10 也回落 BT.709 SDR
    assert_eq!(
        select_vt_colorimetry(VideoCodecKind::H264, ColorDepth::Bit10),
        VtColorimetry::sdr_bt709()
    );
    assert_eq!(
        select_vt_colorimetry(VideoCodecKind::Hevc, ColorDepth::Bit8),
        VtColorimetry::sdr_bt709()
    );

    let hdr = select_vt_colorimetry(VideoCodecKind::Hevc, ColorDepth::Bit10);
    assert_eq!(hdr, VtColorimetry::hdr10_bt2020_pq());
    assert_eq!(hdr.primaries, VtColorPrimaries::ItuR2020);
    assert_eq!(hdr.transfer, VtTransferFunction::SmpteSt2084Pq);
    assert_eq!(hdr.matrix, VtYCbCrMatrix::ItuR2020);
    assert!(hdr.is_hdr10);

    let bt601 = VtColorimetry::sdr_bt601();
    assert_eq!(bt601.primaries, VtColorPrimaries::SmpteC);
    assert_eq!(bt601.transfer, VtTransferFunction::ItuR709);
    assert_eq!(bt601.matrix, VtYCbCrMatrix::ItuR601);
    assert!(!bt601.is_hdr10);

    let bt2020_sdr = VtColorimetry::sdr_bt2020();
    assert_eq!(bt2020_sdr.primaries, VtColorPrimaries::ItuR2020);
    assert_eq!(bt2020_sdr.transfer, VtTransferFunction::ItuR709);
    assert_eq!(bt2020_sdr.matrix, VtYCbCrMatrix::ItuR2020);
    assert!(!bt2020_sdr.is_hdr10);
}

/// 验证 `VtDecodeRecoveryState` 对 `kVTInvalidSessionErr (-12903)` 休眠重建、连续 3 次错误重建及 250ms IDR 节流。
#[test]
fn vt_decode_recovery_handles_invalid_session_and_250ms_idr_throttle() {
    let t0 = Instant::now();
    let mut state = VtDecodeRecoveryState::new();
    assert!(!state.is_awaiting_idr());
    assert_eq!(state.gate_incoming_frame(false, t0), (true, false));

    // 1. 休眠唤醒命中 -12903：立即触发重建 + 立即放行首个 IDR 请求
    let a1 = state.on_decode_error(VT_INVALID_SESSION_ERR, t0);
    assert!(a1.should_recreate_session);
    assert!(a1.should_request_idr);
    assert!(state.is_awaiting_idr());
    assert_eq!(state.session_recreate_count(), 1);
    assert_eq!(state.consecutive_errors(), 0);

    // 2. 100ms 内到达非 IDR 帧被拦截且受 250ms 节流不重复请求 IDR
    assert_eq!(
        state.gate_incoming_frame(false, t0 + Duration::from_millis(100)),
        (false, false)
    );
    // 3. 250ms 窗口后非 IDR 帧再次允许触发一次 IDR 请求
    assert_eq!(
        state.gate_incoming_frame(false, t0 + Duration::from_millis(250)),
        (false, true)
    );
    // 4. IDR 到达立即放行并退出等待态
    assert_eq!(
        state.gate_incoming_frame(true, t0 + Duration::from_millis(300)),
        (true, false)
    );
    assert!(!state.is_awaiting_idr());

    // 5. 普通非 -12903 错误在成功解码后清零连续错误计数；连续累计 3 次才触发重建
    let t1 = t0 + Duration::from_secs(1);
    let e0 = state.on_decode_error(-12909, t1);
    assert!(!e0.should_recreate_session);
    assert_eq!(state.consecutive_errors(), 1);
    state.on_decode_success();
    assert_eq!(state.consecutive_errors(), 0);
    assert_eq!(
        state.gate_incoming_frame(true, t1 + Duration::from_millis(10)),
        (true, false)
    );

    let t2 = t1 + Duration::from_secs(1);
    let e1 = state.on_decode_error(-12909, t2);
    assert!(!e1.should_recreate_session);
    assert!(e1.should_request_idr);
    let e2 = state.on_decode_error(-12909, t2 + Duration::from_millis(50));
    assert!(!e2.should_recreate_session);
    assert!(!e2.should_request_idr, "50ms 内应受 250ms 节流抑制");
    let e3 = state.on_decode_error(-12909, t2 + Duration::from_millis(260));
    assert!(e3.should_recreate_session);
    assert!(e3.should_request_idr);
    assert_eq!(state.session_recreate_count(), 2);

    state.reset();
    assert!(!state.is_awaiting_idr());
    assert_eq!(state.consecutive_errors(), 0);
}

/// 验证 Retina 2x / 1.5x / 多屏负坐标下逻辑点坐标换算精确且绝不越界。
#[test]
fn mac_retina_logical_point_coordinate_mapping_is_exact() {
    // 2x Retina 内建屏：物理 2560x1600, scale=200% -> 逻辑 1280x800, 原点 (0, 0)
    let retina = DisplayInfo {
        id: 0,
        name: "Built-in Retina Display".to_owned(),
        model_name: Some("Built-in Retina Display".to_owned()),
        width: 2560,
        height: 1600,
        refresh_hz: 120,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: false,
        scale_percent: 200,
        dpi_scale_percent: 200,
    };
    let rect = MacLogicalDisplayRect::from_display_info(&retina);
    assert!((rect.logical_width - 1280.0).abs() < 1e-6);
    assert!((rect.logical_height - 800.0).abs() < 1e-6);

    assert_eq!(map_normalized_to_mac_logical_point(rect, 0, 0), (0.0, 0.0));
    assert_eq!(
        map_normalized_to_mac_logical_point(rect, u16::MAX, u16::MAX),
        (1279.0, 799.0)
    );
    let (mid_x, mid_y) = map_normalized_to_mac_logical_point(rect, 32768, 32768);
    assert!((mid_x - 639.5).abs() < 0.05, "mid_x={mid_x}");
    assert!((mid_y - 399.5).abs() < 0.05, "mid_y={mid_y}");

    // 左侧负坐标 4K 2x 外接屏：物理 3840x2160, scale=200%, 逻辑原点 (-1920, 0) -> 逻辑 [-1920..-1] x [0..1079]
    let left_4k = DisplayInfo {
        id: 1,
        name: "External 4K".to_owned(),
        model_name: Some("External 4K".to_owned()),
        width: 3840,
        height: 2160,
        refresh_hz: 60,
        x: -1920,
        y: 0,
        is_primary: false,
        is_virtual: false,
        scale_percent: 200,
        dpi_scale_percent: 200,
    };
    let left_rect = MacLogicalDisplayRect::from_display_info(&left_4k);
    assert_eq!(
        map_normalized_to_mac_logical_point(left_rect, 0, 0),
        (-1920.0, 0.0)
    );
    assert_eq!(
        map_normalized_to_mac_logical_point(left_rect, u16::MAX, u16::MAX),
        (-1.0, 1079.0)
    );
}

/// 验证 Grapheme 字素簇切分与 ≤20 UTF-16 码元分块：覆盖 ASCII、中文、代理对 Emoji、ZWJ 家庭与国旗。
#[test]
fn mac_unicode_grapheme_chunking_respects_20_utf16_limit_and_clusters() {
    assert!(chunk_unicode_for_cgevent("").is_empty());

    // 1. 复合 Emoji（ZWJ 家庭、双字符国旗、肤色修饰与组合音标）不被拆散
    let complex = "e\u{0301}👨‍👩‍👧‍👦🇨🇳👍🏽你好";
    let clusters = split_grapheme_clusters(complex);
    assert_eq!(clusters, vec!["e\u{0301}", "👨‍👩‍👧‍👦", "🇨🇳", "👍🏽", "你", "好"]);

    let chunks = chunk_unicode_for_cgevent(complex);
    assert!(!chunks.is_empty());
    let mut reconstructed = String::new();
    for chunk in &chunks {
        assert!(!chunk.is_empty() && chunk.len() <= MAX_CGEVENT_UTF16_UNITS);
        // 每一块都必须是合法无残缺代理对的 UTF-16 序列
        let part = String::from_utf16(chunk).expect("每块必须为完整合法 UTF-16，绝不拆裂代理对");
        reconstructed.push_str(&part);
    }
    assert_eq!(reconstructed, complex);

    // 2. 长中英混合 + Emoji 文本（>60 UTF-16 码元）严格每块 <= 20 且完整拼回原文
    let long_text = "Hello NNDesk 远程桌面测试 🚀🎉🔥👨‍👩‍👧‍👦 1234567890ABCDEFGHIJ 测试收尾";
    let long_chunks = chunk_unicode_for_cgevent(long_text);
    assert!(long_chunks.len() >= 3);
    let mut joined = String::new();
    for chunk in &long_chunks {
        assert!(!chunk.is_empty() && chunk.len() <= MAX_CGEVENT_UTF16_UNITS);
        joined.push_str(&String::from_utf16(chunk).expect("chunk 必须是合法 UTF-16"));
    }
    assert_eq!(joined, long_text);

    // 3. CRLF 保持在同一字素簇
    assert_eq!(split_grapheme_clusters("a\r\nb"), vec!["a", "\r\n", "b"]);
}

/// 验证连击 `MacClickStateTracker`、权威 `CGEventFlags`、滚轮 `Pixel`/`Line` 与 `Shift+Scroll` 规则。
#[test]
fn mac_click_state_flags_and_scroll_rules_are_accurate() {
    // 双击 / 三击 / 超时 / 移位重置
    let t0 = Instant::now();
    let mut clicks = MacClickStateTracker::default();
    assert_eq!(
        clicks.on_mouse_down(MouseButton::Left, (100.0, 100.0), t0),
        1
    );
    assert_eq!(clicks.current_click_state(MouseButton::Left), 1);
    assert_eq!(
        clicks.on_mouse_down(
            MouseButton::Left,
            (102.0, 101.0),
            t0 + Duration::from_millis(120)
        ),
        2
    );
    assert_eq!(
        clicks.on_mouse_down(
            MouseButton::Left,
            (101.0, 100.0),
            t0 + Duration::from_millis(240)
        ),
        3
    );
    // 切换右键立即重置为 1
    assert_eq!(
        clicks.on_mouse_down(
            MouseButton::Right,
            (101.0, 100.0),
            t0 + Duration::from_millis(260)
        ),
        1
    );
    // 超过 500ms 间隔重置为 1
    assert_eq!(
        clicks.on_mouse_down(
            MouseButton::Right,
            (101.0, 100.0),
            t0 + Duration::from_millis(900)
        ),
        1
    );
    clicks.reset();
    assert_eq!(clicks.current_click_state(MouseButton::Right), 1);

    // 权威 CGEventFlags：无污染且正确合成修饰键 / CapsLock / Fn / Numpad
    let empty_flags = build_authoritative_cg_flags(ModifierFlags::default(), false, Some(0x00));
    assert_eq!(empty_flags, 0);
    let mods = ModifierFlags::default()
        .with(ModifierFlags::SHIFT)
        .with(ModifierFlags::CTRL)
        .with(ModifierFlags::ALT)
        .with(ModifierFlags::META);
    let full_flags = build_authoritative_cg_flags(mods, true, Some(0x67)); // F11
    assert_eq!(
        full_flags,
        CG_EVENT_FLAG_ALPHA_SHIFT
            | CG_EVENT_FLAG_SHIFT
            | CG_EVENT_FLAG_CONTROL
            | CG_EVENT_FLAG_ALTERNATE
            | CG_EVENT_FLAG_COMMAND
            | CG_EVENT_FLAG_SECONDARY_FN
    );
    let arrow_flags = build_authoritative_cg_flags(ModifierFlags::default(), false, Some(0x7B));
    assert_eq!(
        arrow_flags,
        CG_EVENT_FLAG_SECONDARY_FN | CG_EVENT_FLAG_NUMERIC_PAD
    );

    // 滚轮 Line / Pixel 与 Shift+Scroll
    assert_eq!(compute_mac_scroll_action(0, 0, false, false), None);
    assert_eq!(
        compute_mac_scroll_action(0, 1, false, false),
        Some(MacScrollAction {
            unit: MacScrollUnit::Line,
            wheel_y: MAC_SCROLL_LINES_PER_NOTCH,
            wheel_x: 0,
            clear_shift_flag: false,
        })
    );
    // Shift + 垂直滚轮转为水平滚轮并清除本次事件 Shift 标志
    assert_eq!(
        compute_mac_scroll_action(0, -1, false, true),
        Some(MacScrollAction {
            unit: MacScrollUnit::Line,
            wheel_y: 0,
            wheel_x: -MAC_SCROLL_LINES_PER_NOTCH,
            clear_shift_flag: true,
        })
    );
    // 高分辨率 1/120 精细微步使用 Pixel 单位且保证非零最小 1px 响应
    assert_eq!(
        compute_mac_scroll_action(0, 120, true, false),
        Some(MacScrollAction {
            unit: MacScrollUnit::Pixel,
            wheel_y: 12,
            wheel_x: 0,
            clear_shift_flag: false,
        })
    );
    assert_eq!(
        compute_mac_scroll_action(0, -5, true, false),
        Some(MacScrollAction {
            unit: MacScrollUnit::Pixel,
            wheel_y: -1,
            wheel_x: 0,
            clear_shift_flag: false,
        })
    );
}

/// 验证 CoreAudio Process Tap 14.2+ 版本门控与无锁 SPSC 环形缓冲回绕读写完整性。
#[test]
fn coreaudio_tap_version_gate_and_lockfree_ring_buffer() {
    assert_eq!(parse_macos_product_version("14.2.1"), Some((14, 2)));
    assert_eq!(parse_macos_product_version("15.0\n"), Some((15, 0)));
    assert_eq!(parse_macos_product_version("13.6.9"), Some((13, 6)));
    assert_eq!(parse_macos_product_version(""), None);

    assert!(!supports_coreaudio_process_tap(13, 6));
    assert!(!supports_coreaudio_process_tap(14, 1));
    assert!(supports_coreaudio_process_tap(14, 2));
    assert!(supports_coreaudio_process_tap(15, 0));

    // 无锁 SPSC 环形缓冲：测试跨越末尾边界多次回绕读写无丢样、无错序
    let ring = LockFreeAudioRingBuffer::with_min_capacity(1024);
    assert_eq!(ring.capacity(), 1024);

    let batch1: Vec<f32> = (0..700).map(|i| i as f32).collect();
    assert_eq!(ring.push_slice(&batch1), 700);
    assert_eq!(ring.available_read(), 700);

    let mut out = Vec::new();
    assert_eq!(ring.pop_into(&mut out, 500), 500);
    assert_eq!(out, batch1[..500]);

    // 再次写入 700 个样本（跨越 1024 边界回绕写入）
    let batch2: Vec<f32> = (700..1400).map(|i| i as f32).collect();
    assert_eq!(ring.push_slice(&batch2), 700);
    assert_eq!(ring.available_read(), 900);

    out.clear();
    assert_eq!(ring.pop_into(&mut out, 1000), 900);
    let expected: Vec<f32> = (500..1400).map(|i| i as f32).collect();
    assert_eq!(out, expected);
    assert_eq!(ring.available_read(), 0);
}

/// 验证 `VtEncodeSeqGate` 在编码回调 1s 超时后作废在途序号、标记会话需重建并彻底丢弃迟到旧帧回调。
#[test]
fn vt_encode_seq_gate_rejects_late_callbacks_after_timeout_and_rebuild() {
    let mut gate = VtEncodeSeqGate::new();
    assert!(!gate.needs_session_rebuild());
    assert!(!gate.accept_callback(0));
    assert!(!gate.accept_callback(1));

    // 正常第 1 帧提交与回调匹配
    let seq1 = gate.begin_frame();
    assert_eq!(seq1, 1);
    assert!(gate.accept_callback(seq1));
    // 重复回调同一序号必须被拒绝
    assert!(!gate.accept_callback(seq1));

    // 第 2 帧发生 1s 超时：立即作废在途期望并置位重建标记
    let seq2 = gate.begin_frame();
    assert_eq!(seq2, 2);
    gate.on_timeout();
    assert!(gate.needs_session_rebuild());
    // 迟到的第 2 帧回调必须被静默丢弃
    assert!(!gate.accept_callback(seq2));

    // 会话重建后开始第 3 帧：序号严格递增，迟到旧帧 2 仍被拒绝，仅第 3 帧回调可唤醒
    gate.mark_session_rebuilt();
    assert!(!gate.needs_session_rebuild());
    let seq3 = gate.begin_frame();
    assert_eq!(seq3, 3);
    assert!(!gate.accept_callback(seq2));
    assert!(gate.accept_callback(seq3));
}
