//! macOS 零拷贝管线 `Reconfigure` 决策跨平台回归测试。
//!
//! @author kongweiguang

use std::time::Duration;

use nndesk_application::{AppError, ports::media::EncoderConfig};
use nndesk_domain::{ChromaSubsampling, ColorDepth};

use super::{MacReconfigurePlan, plan_mac_reconfigure};
use crate::pipeline::still_keepalive::EncoderPipelineShape;

/// 构造测试用基准编码配置。
fn base_cfg() -> EncoderConfig {
    EncoderConfig {
        width: 1920,
        height: 1080,
        bitrate_kbps: 4_000,
        target_fps: 30,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: false,
    }
}

/// `PermissionDenied` 必须映射为 `Fatal` 上报，不得被当作瞬态警告吞掉。
#[test]
fn permission_denied_escalates_to_fatal_exit() {
    let active = base_cfg();
    let req = base_cfg();
    let plan = plan_mac_reconfigure(
        Err(AppError::PermissionDenied("TCC denied".to_owned())),
        req,
        Some(EncoderPipelineShape::from_config(&active)),
        &active,
        None,
        None,
    );
    match plan {
        MacReconfigurePlan::Fatal { message } => {
            assert!(
                message.contains("权限被拒绝") && message.contains("TCC denied"),
                "致命错误文案应保留原始权限原因：{message}"
            );
        }
        other => panic!("PermissionDenied 必须返回 Fatal，实际：{other:?}"),
    }
}

/// 瞬态 SCK 配置失败必须保留旧已确认宽高/色彩格式，同时放行新的码率与帧率更新。
#[test]
fn transient_error_keeps_confirmed_shape_but_updates_bitrate_and_fps() {
    let active = base_cfg();
    let last_shape = EncoderPipelineShape::from_config(&active);
    let mut req = active.clone();
    req.width = 2560;
    req.height = 1440;
    req.chroma = ChromaSubsampling::Yuv444;
    req.color_depth = ColorDepth::Bit10;
    req.bitrate_kbps = 12_000;
    req.target_fps = 60;

    let plan = plan_mac_reconfigure(
        Err(AppError::Media("SCK transient busy".to_owned())),
        req,
        Some(last_shape),
        &active,
        Some((2560, 1440)),
        Some((1920, 1080)),
    );
    match plan {
        MacReconfigurePlan::KeepShapeUpdateRate {
            encoder_cfg,
            frame_interval,
        } => {
            assert_eq!(encoder_cfg.width, 1920);
            assert_eq!(encoder_cfg.height, 1080);
            assert_eq!(encoder_cfg.chroma, ChromaSubsampling::Yuv420);
            assert_eq!(encoder_cfg.color_depth, ColorDepth::Bit8);
            assert_eq!(encoder_cfg.bitrate_kbps, 12_000);
            assert_eq!(encoder_cfg.target_fps, 60);
            assert_eq!(frame_interval, Duration::from_micros(1_000_000 / 60));
        }
        other => panic!("瞬态错误应返回 KeepShapeUpdateRate，实际：{other:?}"),
    }
}

/// 成功重配时应用 SCK 缩放输出尺寸，并按尺寸/色彩变化准确标记静帧缓存重置与 IDR。
#[test]
fn successful_reconfigure_applies_scaled_size_and_flags_idr() {
    let active = base_cfg();
    let last_shape = EncoderPipelineShape::from_config(&active);
    let mut req = active.clone();
    req.bitrate_kbps = 8_000;
    req.target_fps = 60;

    let plan = plan_mac_reconfigure(
        Ok(()),
        req,
        Some(last_shape),
        &active,
        Some((1600, 900)),
        Some((1920, 1080)),
    );
    match plan {
        MacReconfigurePlan::ApplyFull {
            encoder_cfg,
            frame_interval,
            next_shape,
            reset_still_cache,
            request_idr,
        } => {
            assert_eq!(encoder_cfg.width, 1600);
            assert_eq!(encoder_cfg.height, 900);
            assert_eq!(encoder_cfg.bitrate_kbps, 8_000);
            assert_eq!(frame_interval, Duration::from_micros(1_000_000 / 60));
            assert_eq!(next_shape.width, 1600);
            assert_eq!(next_shape.height, 900);
            assert!(reset_still_cache);
            assert!(request_idr);
        }
        other => panic!("成功重配应返回 ApplyFull，实际：{other:?}"),
    }
}
