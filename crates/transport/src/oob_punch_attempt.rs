//! OOB 打洞单轮路径证据记账、握手确认状态机（Attempt）与异步收包辅助。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, VecDeque},
    future::poll_fn,
    io,
    net::SocketAddr,
    task::Poll,
    time::Duration,
};

use tokio::{io::ReadBuf, net::UdpSocket, time::Instant};

use crate::{
    oob_punch_engine::{CHALLENGE_INTERVAL, NOMINATED, Path, REPLY_QUEUE_CAP},
    oob_punch_schedule::MAX_PEER_REFLEXIVE,
    oob_punch_targets::PunchSchedule,
};

pub(crate) struct PathEvidence {
    pub(crate) saw_ping: bool,
    pub(crate) replied: bool,
    pub(crate) samples: u8,
    pub(crate) rtt: Duration,
    pub(crate) routable: bool,
    pub(crate) peer_reflexive: bool,
    pub(crate) peer_nominated: bool,
    pub(crate) nomination_replied: bool,
    /// 已应答的提名 Pong 数量，用于丢包场景下的重传收敛诊断。
    pub(crate) nomination_replies: u8,
    pub(crate) created: Instant,
    pub(crate) last_challenge: Option<Instant>,
    pub(crate) challenge_validated: bool,
}

impl Default for PathEvidence {
    fn default() -> Self {
        Self {
            saw_ping: false,
            replied: false,
            samples: 0,
            rtt: Duration::ZERO,
            routable: false,
            peer_reflexive: false,
            peer_nominated: false,
            nomination_replied: false,
            nomination_replies: 0,
            created: Instant::now(),
            last_challenge: None,
            challenge_validated: false,
        }
    }
}

pub(crate) struct Pending {
    pub(crate) sent: Instant,
    pub(crate) target: SocketAddr,
}

pub(crate) struct Attempt {
    pub(crate) leader: bool,
    pub(crate) focus: Option<(Path, Instant)>,
    pub(crate) winner: Option<(Path, Instant)>,
    pub(crate) paths: HashMap<Path, PathEvidence>,
    pub(crate) pending: HashMap<(usize, u16), Pending>,
    pub(crate) replies: VecDeque<(Path, u16)>,
    pub(crate) peer_reflexive_count: usize,
    pub(crate) probe_counter: u64,
}

impl Attempt {
    /// 构造只接受当前轮方向标记的对端探测，leader 负责提名。
    pub(crate) fn new(leader: bool) -> Self {
        Self {
            leader,
            focus: None,
            winner: None,
            paths: HashMap::new(),
            pending: HashMap::new(),
            replies: VecDeque::new(),
            peer_reflexive_count: 0,
            probe_counter: 0,
        }
    }

    /// 插入路径证据；对 peer-reflexive 严格应用上限并在满池时淘汰最早未验证候选。
    pub(crate) fn insert_path(
        &mut self,
        path: Path,
        routable: bool,
        peer_reflexive: bool,
        now: Instant,
    ) {
        if self.paths.contains_key(&path) {
            return;
        }
        if peer_reflexive {
            if self.peer_reflexive_count >= MAX_PEER_REFLEXIVE {
                let eviction = self
                    .paths
                    .iter()
                    .filter(|(_, ev)| ev.peer_reflexive && !ev.routable)
                    .min_by_key(|(_, ev)| ev.created)
                    .map(|(p, _)| *p);
                let Some(evict) = eviction else {
                    return;
                };
                if self.paths.remove(&evict).is_some() {
                    self.peer_reflexive_count = self.peer_reflexive_count.saturating_sub(1);
                }
            }
            self.peer_reflexive_count += 1;
        }
        self.paths.insert(
            path,
            PathEvidence {
                routable,
                peer_reflexive,
                created: now,
                ..Default::default()
            },
        );
    }

    /// 仅排队有效响应的最短去重队列，满时丢弃重复而非阻塞后续反探。
    pub(crate) fn queue_reply(&mut self, path: Path, seq: u16) {
        if self.replies.len() < REPLY_QUEUE_CAP && !self.replies.contains(&(path, seq)) {
            if seq & NOMINATED != 0 {
                // 提名应答优先排入队首，保证控制通道第一时间重传提名 Pong。
                self.replies.push_front((path, seq));
            } else {
                self.replies.push_back((path, seq));
            }
        }
    }

    /// 取出第一条当前可安全发送的回复；预测窗口内的“序号外”回复保留在队列中等待窗口关闭或备用套接字，绝不静默丢弃。
    pub(crate) fn pop_routable_reply(
        &mut self,
        schedule: &PunchSchedule,
        window_open: bool,
    ) -> Option<(Path, u16, usize)> {
        let pos = self.replies.iter().position(|(path, _)| {
            schedule
                .route_off_prediction(path.0, path.1, window_open)
                .is_some()
        })?;
        let (path, seq) = self.replies.remove(pos)?;
        let reply_socket = schedule.route_off_prediction(path.0, path.1, window_open)?;
        Some((path, seq, reply_socket))
    }

    /// 到期清空 tentative focus 证据；继续保留扫描预算探测其他候选。
    pub(crate) fn expire_focus(&mut self, now: Instant) {
        if let Some((_, deadline)) = self.focus
            && now >= deadline
        {
            self.focus = None;
        }
    }

    /// 选择下一条 Ping 路径：挑战优先于轮换，focus 占 3/4 探测但每 4 次必让出一次备选扫描。
    /// 第四项表示该路径是否来自计划序列（用于推进预测窗口计数）。
    pub(crate) fn next_probe_path(
        &mut self,
        schedule: &mut PunchSchedule,
        retired: &[bool],
        now: Instant,
    ) -> Option<(usize, SocketAddr, bool, bool)> {
        self.probe_counter = self.probe_counter.wrapping_add(1);
        let challenge = self
            .paths
            .iter()
            .filter(|(_, ev)| {
                ev.peer_reflexive
                    && !ev.routable
                    && ev.last_challenge.is_none_or(|sent| {
                        now.saturating_duration_since(sent) >= CHALLENGE_INTERVAL
                    })
            })
            .min_by_key(|(_, ev)| ev.created)
            .map(|(path, _)| *path);
        if let Some(path) = challenge
            && self.probe_counter.is_multiple_of(2)
            && !retired.get(path.0).copied().unwrap_or(false)
        {
            if let Some(ev) = self.paths.get_mut(&path) {
                ev.last_challenge = Some(now);
            }
            return Some((path.0, path.1, false, false));
        }
        let focus_active = self
            .focus
            .filter(|(_, deadline)| now < *deadline)
            .map(|(path, _)| path);
        if let Some(path) = focus_active
            && self.probe_counter % 4 != 3
            && !retired.get(path.0).copied().unwrap_or(false)
        {
            return Some((path.0, path.1, true, false));
        }
        // 跳过已退役套接字的调度项，最多尝试整个序列一轮。
        let len = schedule.sequence().len();
        for _ in 0..len {
            let (socket, addr) = schedule.next()?;
            if retired.get(socket).copied().unwrap_or(false) {
                continue;
            }
            let is_focus = focus_active.is_some_and(|focus| focus == (socket, addr));
            return Some((socket, addr, is_focus, true));
        }
        None
    }
}

/// 借用 socket 注册同一个 waker，取消即解除所有读操作，无需后台任务或 Arc 回收。
pub(crate) async fn receive(
    sockets: &[UdpSocket],
    cursor: usize,
    bytes: &mut [u8],
) -> io::Result<(Path, usize)> {
    poll_fn(|cx| {
        for offset in 0..sockets.len() {
            let index = (cursor + offset) % sockets.len();
            let mut buffer = ReadBuf::new(bytes);
            match sockets[index].poll_recv_from(cx, &mut buffer) {
                Poll::Ready(result) => {
                    return Poll::Ready(result.map(|addr| ((index, addr), buffer.filled().len())));
                }
                Poll::Pending => (),
            }
        }
        Poll::Pending
    })
    .await
}
