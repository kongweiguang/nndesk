//! 单张关键帧的回执状态。只有交付估计器在锁内写入，发送循环可无锁读取。
//! @author kongweiguang

use std::sync::atomic::{AtomicU8, Ordering};

const INACTIVE: u8 = 0;
const WAITING: u8 = 1;
const DELIVERED: u8 = 2;

/// 提前登记首图不会阻塞旧对端。撤销等待和确认交付必须是两个不同的状态。
#[derive(Debug, Default)]
pub(crate) struct KeyframeReceipt(AtomicU8);

impl KeyframeReceipt {
    /// 仅对估计器仍持有的未签收关键帧切换等待状态，旧流失效时不能抵扣未发送字节。
    pub(crate) fn set_waiting(&self, enabled: bool) {
        self.0
            .store(if enabled { WAITING } else { INACTIVE }, Ordering::Release);
    }

    /// 仅在屏幕、路径、序号和累计字节全部校验通过后调用，随即移出待签收列表。
    pub(crate) fn confirm(&self) {
        self.0.store(DELIVERED, Ordering::Release);
    }

    /// 只有协商完成且尚未收到回执时，才允许额外暂停采集。
    pub(crate) fn is_waiting(&self) -> bool {
        self.0.load(Ordering::Acquire) == WAITING
    }

    /// 已签收的关键帧可释放自身占用的排队预算，不涉及其后的增量。
    pub(crate) fn is_delivered(&self) -> bool {
        self.0.load(Ordering::Acquire) == DELIVERED
    }
}
