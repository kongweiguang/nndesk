//! 进程级剪贴板写盘令牌栅栏与出站去重代次守卫。
//!
//! 拆分自 `clipboard/mod.rs`，隔离并发会话取消时的写盘防覆盖语义与 `A -> B -> A`
//! 出站摘要代次失效逻辑。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

/// 进程级剪贴板写盘栅栏：每个剪贴板写入者持有唯一令牌，退役后其已排队但未执行的阻塞写必须放弃。
///
/// 设计原因：`arboard` 写盘运行在 `spawn_blocking` 线程，取消异步 Future 无法中断已在执行的
/// 阻塞调用；只有用进程级令牌栅栏在真正触碰 OS 剪贴板前复核，才能保证已取消会话不会覆盖
/// 新会话刚写入的剪贴板内容，同时不误伤并存的其它活跃会话。
static NEXT_CLIPBOARD_WRITE_TOKEN: AtomicU64 = AtomicU64::new(1);
static RETIRED_CLIPBOARD_WRITE_TOKENS: OnceLock<Mutex<VecDeque<u64>>> = OnceLock::new();
/// 退役令牌环形记录上限：只需覆盖当前并发会话数若干倍，避免无限增长。
const RETIRED_WRITE_TOKEN_MEMORY: usize = 256;

/// 申请一个唯一的剪贴板写盘令牌，供单次会话写盘生命周期使用。
pub fn acquire_clipboard_write_token() -> u64 {
    NEXT_CLIPBOARD_WRITE_TOKEN.fetch_add(1, Ordering::AcqRel)
}

/// 写盘令牌守卫：持有唯一令牌，Drop 时自动退役。
///
/// 设计原因：写入任务被 `abort()` 时不会执行任何收尾代码，只有 RAII 才能在 Future 被丢弃时
/// 退役令牌，从而让已排队但未执行的 `spawn_blocking` 写盘在真正触碰 OS 剪贴板前放弃。
#[derive(Debug)]
pub struct ClipboardWriteToken(u64);

impl ClipboardWriteToken {
    /// 取得一个唯一的写盘令牌。
    pub fn acquire() -> Self {
        Self(acquire_clipboard_write_token())
    }

    /// 返回令牌编号，供阻塞写盘前复核。
    pub fn id(&self) -> u64 {
        self.0
    }
}

impl Drop for ClipboardWriteToken {
    /// 任务结束或被中止时一律退役令牌。
    fn drop(&mut self) {
        retire_clipboard_write_token(self.0);
    }
}

/// 退役指定令牌：此后该令牌已排队但未落盘的阻塞写不得再触碰 OS 剪贴板。
pub fn retire_clipboard_write_token(token: u64) {
    let retired = RETIRED_CLIPBOARD_WRITE_TOKENS.get_or_init(|| Mutex::new(VecDeque::new()));
    let mut retired = retired.lock().unwrap_or_else(|error| error.into_inner());
    if retired.len() >= RETIRED_WRITE_TOKEN_MEMORY {
        retired.pop_front();
    }
    retired.push_back(token);
}

/// 判断写盘令牌是否仍有效；已退役令牌的迟到阻塞写必须放弃，避免覆盖新会话剪贴板。
pub fn clipboard_write_token_is_active(token: u64) -> bool {
    RETIRED_CLIPBOARD_WRITE_TOKENS.get().is_none_or(|retired| {
        !retired
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(&token)
    })
}

/// 出站剪贴板去重代次。
///
/// 设计原因：远端写入本机剪贴板（A→B）后，本地刻意重新复制回原内容（A）时，若仍沿用
/// “上次已发送摘要”抑制，第二次 A 会被误判为已同步而永远到不了对端。每次远端覆盖本机
/// 剪贴板都必须推进代次，发送侧只在代次未变且摘要相同才允许抑制。
#[derive(Clone, Debug, Default)]
pub struct ClipboardOutboundGuard {
    generation: Arc<AtomicU64>,
}

impl ClipboardOutboundGuard {
    /// 创建初始代次的出站去重守卫。
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回当前代次快照。
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// 本机剪贴板被远端覆盖后作废全部历史出站摘要。
    pub fn invalidate(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// 跳过"上次已发送摘要"的抑制判定应结合代次，使 `A → B → A` 的第二次 `A` 必定重发。
    pub fn is_duplicate(
        &self,
        last_sent: Option<(u64, blake3::Hash)>,
        digest: blake3::Hash,
    ) -> bool {
        last_sent
            .is_some_and(|(generation, sent)| generation == self.generation() && sent == digest)
    }
}
