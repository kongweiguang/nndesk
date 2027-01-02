//! macOS 零拷贝采集循环热重配（`Reconfigure`）决策纯函数：
//! 集中处理 `PermissionDenied` 致命上报、瞬态失败保留旧形状但放行码率/帧率更新，以及成功路径重置判定。
//!
//! @author kongweiguang

use std::time::Duration;

use nndesk_session_core::{AppError, ports::media::EncoderConfig};

use crate::pipeline::still_keepalive::{
    EncoderPipelineShape, pin_reconfigure_to_captured_dimensions, target_frame_interval,
};

/// `Reconfigure` 命令经采集器热更新尝试后的确定性执行计划。
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum MacReconfigurePlan {
    /// 命中权限拒绝等不可恢复错误：向 `fatal_exit` 发送说明并立即终止采集循环。
    Fatal { message: String },
    /// 瞬态失败：保留旧已确认宽高/色彩格式（不改 `last_shape`），仍下发新码率与帧率。
    KeepShapeUpdateRate {
        encoder_cfg: EncoderConfig,
        frame_interval: Duration,
    },
    /// 采集器配置成功：更新 `last_shape`、下发完整配置，并按形状变化重置静帧/请求 IDR。
    ApplyFull {
        encoder_cfg: EncoderConfig,
        frame_interval: Duration,
        next_shape: EncoderPipelineShape,
        reset_still_cache: bool,
        request_idr: bool,
    },
}

/// 根据 `reconfigure_stream` 结果生成零拷贝管线热重配决策。
///
/// 设计约束与取舍：
/// - `AppError::PermissionDenied` 必须转为 `Fatal` 立即终止会话，避免黑屏静默挂死；
/// - 瞬态拒绝不能丢弃 ABR 的 `bitrate_kbps` / `target_fps` 调节，因此以旧已确认 `width`/`height`/`chroma`/`color_depth`
///   合并请求中的速率参数继续推进 `active_cfg`、`frame_interval` 与编码邮箱。
pub(crate) fn plan_mac_reconfigure(
    reconfigure_result: Result<(), AppError>,
    mut requested_cfg: EncoderConfig,
    last_shape: Option<EncoderPipelineShape>,
    active_cfg: &EncoderConfig,
    scaled_output_size: Option<(u32, u32)>,
    captured_dimensions: Option<(u32, u32)>,
) -> MacReconfigurePlan {
    match reconfigure_result {
        Err(err @ AppError::PermissionDenied(_)) => MacReconfigurePlan::Fatal {
            message: format!("被控端屏幕录制权限被拒绝，无法继续共享画面：{err}"),
        },
        Err(_) => {
            let confirmed_shape =
                last_shape.unwrap_or_else(|| EncoderPipelineShape::from_config(active_cfg));
            requested_cfg.width = confirmed_shape.width;
            requested_cfg.height = confirmed_shape.height;
            requested_cfg.chroma = confirmed_shape.chroma;
            requested_cfg.color_depth = confirmed_shape.color_depth;
            let frame_interval = target_frame_interval(requested_cfg.target_fps);
            MacReconfigurePlan::KeepShapeUpdateRate {
                encoder_cfg: requested_cfg,
                frame_interval,
            }
        }
        Ok(()) => {
            if let Some((scaled_w, scaled_h)) = scaled_output_size {
                requested_cfg.width = scaled_w;
                requested_cfg.height = scaled_h;
            } else {
                pin_reconfigure_to_captured_dimensions(&mut requested_cfg, captured_dimensions);
            }
            let frame_interval = target_frame_interval(requested_cfg.target_fps);
            let next_shape = EncoderPipelineShape::from_config(&requested_cfg);
            let dimensions_changed = last_shape.is_some_and(|prev| {
                prev.width != next_shape.width || prev.height != next_shape.height
            });
            let color_format_changed = last_shape.is_some_and(|prev| {
                prev.chroma != next_shape.chroma || prev.color_depth != next_shape.color_depth
            });
            MacReconfigurePlan::ApplyFull {
                encoder_cfg: requested_cfg,
                frame_interval,
                next_shape,
                reset_still_cache: dimensions_changed,
                request_idr: dimensions_changed || color_format_changed,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    //! macOS 零拷贝管线 `Reconfigure` 决策跨平台回归测试。
    //!
    //! @author kongweiguang

    use std::time::Duration;

    use nndesk_proto::{ChromaSubsampling, ColorDepth};
    use nndesk_session_core::{AppError, ports::media::EncoderConfig};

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
}
