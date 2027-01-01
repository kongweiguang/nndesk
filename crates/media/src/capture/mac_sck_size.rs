//! 将整场会话的能力上限与当前显示器的一次性输出尺寸分开。
//!
//! @author kongweiguang

use nndesk_application::host::auth::fit_dimensions_within_caps;

use crate::codec::mac_vt_policy::{
    resolve_downscale_dimensions, resolve_effective_frame_dimensions,
};

type Size = (u32, u32);

/// SCK 异步重配前已排队的旧帧最多保留一队列，深度与桥接层的 SCStreamConfiguration 一致。
const SCK_QUEUE_DEPTH: u8 = 8;

/// 对超限的旧帧只等待一个队列，随后重建一次。新流仍不合规时显式上报错误。
#[derive(Debug, PartialEq, Eq)]
pub(super) enum FrameAction {
    Accept,
    Discard,
    Rebuild,
    Fail,
}

/// 小屏上无需缩放时仍保留协商上限，以便切屏、恢复及系统调整分辨率时重新计算。
pub(super) struct SckOutputSize {
    pub(super) limit: Option<Size>,
    pub(super) source: Option<Size>,
    requested: Option<Size>,
    pub(super) desired: Option<Size>,
    oversized: u8,
    /// 仅当新 `SCStream` 句柄真实建流成功后置位；未完成重建前不得误报 `Fail`。
    rebuilt_once: bool,
}

impl SckOutputSize {
    /// 旧接口只指定当前屏幕目标，未协商时继续使用原有的缩放取整和动态跟随规则。
    pub(super) fn new(requested: Option<Size>, limit: Option<Size>) -> Self {
        Self {
            limit: limit.filter(|&(w, h)| w >= 2 && h >= 2),
            source: None,
            requested,
            desired: requested,
            oversized: 0,
            rebuilt_once: false,
        }
    }

    /// 初始请求可能已经按协商上限取整，不能将它再次当作缩放上限。
    pub(super) fn initialize(&mut self, source: Size) {
        if self.limit.is_some() {
            self.reconfigure(source, self.requested);
        } else {
            self.desired = self
                .requested
                .and_then(|(w, h)| resolve_downscale_dimensions(source.0, source.1, w, h));
        }
    }

    /// 切屏清除上一块屏的临时请求，但保留整场会话的双端能力交集。
    pub(super) fn select_display(&mut self, source: Size) {
        self.requested = None;
        self.oversized = 0;
        self.rebuilt_once = false;
        self.desired = self.fit(source);
        // 未协商时不跟踪屏幕变更，沿用逐帧上报的实际尺寸，避免切屏后锁在旧尺寸。
        self.source = self.limit.map(|_| source);
    }

    /// 仅保留比协商结果更小的显式请求。改帧率时传回的当前尺寸不得被重复内接。
    pub(super) fn reconfigure(&mut self, source: Size, requested: Option<Size>) {
        self.requested = None;
        self.oversized = 0;
        self.rebuilt_once = false;
        let (w, h) = self.fit(source).unwrap_or(source);
        self.requested = requested.filter(|&(rw, rh)| rw >= 2 && rh >= 2 && (rw < w || rh < h));
        self.source = Some(source);
        self.desired = self.fit(source);
    }

    /// 只在物理尺寸变化时重算。返回值表示底层 SCK 自身的缩放目标是否变化。
    pub(super) fn refresh_source(&mut self, source: Size) -> bool {
        if self.limit.is_none() || self.source == Some(source) || source.0 < 2 || source.1 < 2 {
            return false;
        }
        let previous = self.desired;
        self.oversized = 0;
        self.rebuilt_once = false;
        if self.source.is_none() {
            self.initialize(source);
            return self.desired != previous;
        }
        self.source = Some(source);
        self.desired = self.fit(source);
        previous != self.desired
    }

    /// Metal 接收原始像素，按本次实际输入计算。非 Metal 的缓冲区由 SCK 直接缩放。
    pub(super) fn frame_size(&self, frame: Size, metal: bool) -> Size {
        if metal && self.limit.is_some() {
            if self.source == Some(frame) {
                self.desired.unwrap_or(frame)
            } else {
                self.fit(frame).unwrap_or(frame)
            }
        } else {
            resolve_effective_frame_dimensions(frame.0, frame.1, self.desired, metal)
        }
    }

    /// 配置请求被接受不代表系统已应用，以真实输出为准；仅在真实完成一次新句柄建流后才允许升级为 `Fail`。
    pub(super) fn check_frame(&mut self, frame: Size) -> FrameAction {
        if self.limit.is_none_or(|(w, h)| frame.0 <= w && frame.1 <= h) {
            self.oversized = 0;
            self.rebuilt_once = false;
            return FrameAction::Accept;
        }
        self.oversized = self.oversized.saturating_add(1);
        if self.rebuilt_once {
            FrameAction::Fail
        } else if self.oversized < SCK_QUEUE_DEPTH {
            FrameAction::Discard
        } else {
            FrameAction::Rebuild
        }
    }

    /// 标记当前尺寸配置已经真实完成一次 `SCStream` 句柄重建；后续若仍超限将触发 `Fail`。
    pub(super) fn mark_rebuilt(&mut self) {
        self.rebuilt_once = true;
    }

    /// 查询当前是否处于已达到超限阈值且尚未确认重建的状态。
    pub(super) const fn needs_rebuild(&self) -> bool {
        self.oversized >= SCK_QUEUE_DEPTH && !self.rebuilt_once
    }

    /// 未超限时返回原生跟随标志。握手和两种采集后端共用相同的向下偶数对齐规则。
    fn fit(&self, source: Size) -> Option<Size> {
        let (mut w, mut h) = self.limit?;
        if let Some((rw, rh)) = self.requested {
            w = w.min(rw);
            h = h.min(rh);
        }
        let target = fit_dimensions_within_caps(source.0, source.1, w, h);
        (target != source).then_some(target)
    }
}

#[cfg(test)]
#[path = "../../tests/units/mac_sck_size.rs"]
mod tests;
