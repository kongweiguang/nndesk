//! macOS 零拷贝采集循环热重配（`Reconfigure`）决策纯函数：
//! 集中处理 `PermissionDenied` 致命上报、瞬态失败保留旧形状但放行码率/帧率更新，以及成功路径重置判定。
//!
//! @author kongweiguang

use std::time::Duration;

use nndesk_application::{AppError, ports::media::EncoderConfig};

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
#[path = "../../tests/units/mac_reconfigure.rs"]
mod tests;
