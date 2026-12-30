//! 突发交付速率的策略边界。每个连接内部共享配置，采样时仍使用当前路径与 RTT。
//! @author kongweiguang

use std::sync::{Arc, RwLock};

use nndesk_domain::TransportPathKind;

use crate::{
    abr::AbrController, abr_config::AbrConfig, video_delivery_feedback::DeliveryRateBounds,
};

/// 保存配置副本，不持有控制器。发送时无须反向获取调码率或屏幕槽位锁。
#[derive(Debug, Default, Clone)]
pub(crate) struct VideoBurstPolicy(Arc<RwLock<AbrConfig>>);

impl VideoBurstPolicy {
    /// 只接收已经生效的策略。整份替换，避免重配中途混用新上限与旧的公共中继标记。
    pub(crate) fn publish(&self, controller: &AbrController) {
        self.0
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clone_from(&controller.config);
    }

    /// 单屏常规速率已经分摊，路径上限与拥塞窗口仍为所有屏幕共有，分别只分一次。
    pub(crate) fn bounds(
        &self,
        path: TransportPathKind,
        rtt_ms: u32,
        active: usize,
        r0_bps: u64,
        cwnd_bps: Option<u64>,
    ) -> DeliveryRateBounds {
        let slots = active.max(1) as u64;
        let cap = self
            .0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .effective_path_bitrate_cap(path, rtt_ms);
        DeliveryRateBounds {
            r0_bps,
            policy_cap_bps: (u64::from(cap) * 125 / slots).max(1),
            cwnd_cap_bps: cwnd_bps.map(|bps| (bps / slots).max(1)),
            aggregate_display_cap_bps: None,
        }
    }
}
