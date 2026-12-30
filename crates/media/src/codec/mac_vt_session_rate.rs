//! 两条 VideoToolbox 送编路径共用的码率调整与降档保护。仅由编码线程操作，不进入异步回调。
//! @author kongweiguang

use std::ffi::c_void;

use nndesk_application::ports::media::EncoderConfig;
use nndesk_domain::VideoCodecKind;
use tracing::{debug, warn};

use super::{VtCompressionSessionGuard, build_configured_vt_session, log_if_rejected};
use crate::codec::{
    clamp_encoder_bitrate_bps, clamp_encoder_bitrate_kbps,
    mac_vt_ffi::{
        K_VT_COMP_PROP_AVERAGE_BIT_RATE, K_VT_COMP_PROP_EXPECTED_FRAME_RATE,
        VtCompressionOutputCallback, VtCompressionSessionRef, vt_set_data_rate_limit,
        vt_set_i32_property,
    },
    mac_vt_policy::{
        VtDataRateLimit, VtRateWindow, cap_expected_fps, compute_data_rate_limit,
        should_apply_data_rate_limits,
    },
};

impl VtCompressionSessionGuard {
    /// 仅在大幅降档与显式刷新重合时替换会话。旧硬编可能仍按原预算生成整帧，挤占后续的低码率预算。
    /// 调用方须确认没有旧帧在途，并复用当前会话的回调与稳定地址。新会话首帧必定是关键帧。
    /// 预建失败或实际硬件格式不一致时，保留已热调参的旧会话，不能取消关键帧请求。
    pub(crate) fn prepare_cut_keyframe(
        &mut self,
        cfg: &EncoderConfig,
        chroma_444: bool,
        hdr10: bool,
        callback: VtCompressionOutputCallback,
        refcon: *mut c_void,
    ) -> bool {
        if !self.rate_window.is_first_frame_after_cut() {
            return false;
        }
        let next =
            match build_configured_vt_session(VideoCodecKind::Hevc, cfg, false, callback, refcon) {
                Ok(next) => next,
                Err(err) => {
                    warn!(%err, "无法预建降档关键帧会话，保留原硬编");
                    return false;
                }
            };
        if !next.using_hardware || next.actual_chroma_444 != chroma_444 || next.is_hdr10 != hdr10 {
            warn!("降档关键帧会话的实际编码格式不一致，保留原硬编");
            return false;
        }
        *self = next.guard;
        true
    }

    /// 若驱动拒绝短窗口，立即回退到同一码率的正常预算，避免遗留旧的高上限。
    fn set_rate_limit(&mut self, limit: VtDataRateLimit, kbps: u32) {
        let status = vt_set_data_rate_limit(self.raw, limit);
        log_if_rejected("DataRateLimits", status);
        if status != 0 && limit != compute_data_rate_limit(kbps) {
            self.rate_window = VtRateWindow::default();
            log_if_rejected(
                "DataRateLimits",
                vt_set_data_rate_limit(self.raw, compute_data_rate_limit(kbps)),
            );
        }
    }

    /// 仅编码线程可以写入 VT 属性。异步入口必须等到离开回调锁并准备送下一帧时再处理跳帧。
    pub(crate) fn recover_after_drop(&mut self, cfg: &EncoderConfig) {
        if let Some(limit) = self.rate_window.after_drop(cfg.bitrate_kbps) {
            self.set_rate_limit(limit, clamp_encoder_bitrate_kbps(cfg.bitrate_kbps));
        }
    }

    /// 同步与零拷贝入口共享同一份码率历史。只在过渡结束时恢复原来的半秒窗口。
    pub(crate) fn raw_for_frame(&mut self, cfg: &EncoderConfig) -> VtCompressionSessionRef {
        if self.rate_window.restore_before_frame(cfg.target_fps) {
            let limit = compute_data_rate_limit(clamp_encoder_bitrate_kbps(cfg.bitrate_kbps));
            log_if_rejected("DataRateLimits", vt_set_data_rate_limit(self.raw, limit));
        }
        self.raw
    }

    /// 升码率时先更新平均值，降码率时先收紧限额，避免更新期间短暂放宽预算。
    /// 约束：平均码率 kbps 与 `AverageBitRate` bps 统一经共享编码器码率契约归一，保留 51/106 kbps 多屏低份额。
    pub(crate) fn apply_rate_and_fps(
        &mut self,
        codec: VideoCodecKind,
        config: &EncoderConfig,
        prev_bitrate_kbps: Option<u32>,
        low_latency: bool,
        using_hardware: bool,
    ) {
        let raw = self.raw;
        let clamped_kbps = clamp_encoder_bitrate_kbps(config.bitrate_kbps);
        // 上限 500_000 kbps -> 500_000_000 bps，正值且小于 i32::MAX，显式钳制保证转换绝对安全。
        let bitrate_bps =
            clamp_encoder_bitrate_bps(config.bitrate_kbps).min(i32::MAX as u32) as i32;
        // 首次送帧前没有旧预算，软件回退也不参与硬件保护。两者仍保持原有属性写入顺序。
        let limit = should_apply_data_rate_limits(low_latency).then(|| {
            let history = prev_bitrate_kbps.filter(|_| using_hardware);
            self.rate_window
                .reconfigure(codec, history, clamped_kbps, config.target_fps)
        });
        let lowering =
            prev_bitrate_kbps.is_some_and(|prev| clamped_kbps < clamp_encoder_bitrate_kbps(prev));

        let expected_fps =
            cap_expected_fps(codec, config.width, config.height, config.target_fps.max(1));
        if expected_fps != config.target_fps {
            debug!(
                requested = config.target_fps,
                capped = expected_fps,
                "H.264 ExpectedFrameRate 已按 Level 5.2 MaxMBPS 封顶"
            );
        }

        // SAFETY: 系统静态键只读。
        unsafe {
            if lowering && let Some(limit) = limit {
                self.set_rate_limit(limit, clamped_kbps);
                log_if_rejected(
                    "AverageBitRate",
                    vt_set_i32_property(raw, K_VT_COMP_PROP_AVERAGE_BIT_RATE, bitrate_bps),
                );
            } else {
                log_if_rejected(
                    "AverageBitRate",
                    vt_set_i32_property(raw, K_VT_COMP_PROP_AVERAGE_BIT_RATE, bitrate_bps),
                );
                if let Some(limit) = limit {
                    self.set_rate_limit(limit, clamped_kbps);
                }
            }
            log_if_rejected(
                "ExpectedFrameRate",
                vt_set_i32_property(
                    raw,
                    K_VT_COMP_PROP_EXPECTED_FRAME_RATE,
                    i32::from(expected_fps),
                ),
            );
        }
    }
}
