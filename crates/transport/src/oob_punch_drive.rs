//! OOB 打洞多套接字并发收发主循环与有界节拍发送器。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    io,
    net::SocketAddr,
    time::Duration,
};

use nndesk_application::AppError;
use tokio::{net::UdpSocket, time::Instant};

use crate::{
    oob_punch_attempt::{Attempt, Pending, receive},
    oob_punch_engine::{
        FOLLOWER, GRACE, MAX_RATE, NOMINATED, OobPunchConfig, Path,
        TENTATIVE_DEADLINE, transport,
    },
    oob_punch_schedule::{
        compute_timing_budget, compute_timing_budget_from_effective_v3, create_monotonic_ticker,
        data_rate_pps,
    },
    oob_punch_targets::{PunchSchedule, is_known_remote, nomination_grace},
    oob_punch_wire::{
        PACKET_LEN, PunchKind, decode_punch_packet, derive_punch_key, encode_punch_packet,
    },
    udp_socket::{
        is_transient_udp_recv_error, restore_unicast_ttl, try_get_unicast_ttl, try_set_low_ttl,
    },
};

/// 按统一墙钟截止时间驱动探测与 nomination grace 两阶段：
/// - 15% 速率预留控制通道给 Pong/挑战/提名，探测节拍使用 `MissedTickBehavior::Skip` 单调时钟；
/// - 到达 `probe_deadline` 后停止新探测，但仍允许在 `overall_deadline` 内完成已激活的 nomination grace；
/// - 迟到 nomination 绝不能把轮次顺延超过 `overall_deadline`。
pub(crate) async fn drive<F>(
    sockets: &[UdpSocket],
    config: &OobPunchConfig,
    mut send_hook: Option<F>,
) -> Result<(Path, Duration), AppError>
where
    F: FnMut(usize, SocketAddr, &[u8], SocketAddr) -> io::Result<usize>,
{
    let key = derive_punch_key(
        config.session_nonce,
        &config.local_id,
        &config.remote_id,
        &config.local_cert_sha256,
        &config.remote_cert_sha256,
    );
    let socket_is_ipv6: Vec<bool> = sockets
        .iter()
        .map(|socket| socket.local_addr().map(|addr| addr.is_ipv6()))
        .collect::<io::Result<Vec<_>>>()
        .map_err(transport)?;
    let socket_addrs: Vec<SocketAddr> = sockets
        .iter()
        .map(|socket| socket.local_addr().map_err(transport))
        .collect::<Result<_, _>>()?;
    let mut schedule = PunchSchedule::new(config, &socket_is_ipv6);
    if schedule.sequence().is_empty() {
        return Err(AppError::InvalidState("候选与绑定地址族不匹配".into()));
    }
    let initiator = config.local_id < config.remote_id;
    let total_rate = if let Some(plan) = &config.effective_plan_v3 {
        config
            .max_packets_per_sec
            .min(u32::from(plan.max_packets_per_sec))
            .clamp(1, MAX_RATE)
    } else if let Some(plan) = &config.plan {
        config
            .max_packets_per_sec
            .min(u32::from(plan.max_packets_per_sec))
            .clamp(1, MAX_RATE)
    } else {
        config.max_packets_per_sec.clamp(1, MAX_RATE)
    };
    let raw_interval = Duration::from_nanos(1_000_000_000u64.div_ceil(u64::from(total_rate)));
    let fallback_grace = config
        .nomination_grace
        .unwrap_or_else(|| nomination_grace(raw_interval));
    let timing = if let Some(plan) = &config.effective_plan_v3 {
        // V3 模式下按双方确定性协商的 effective plan 计算 15% 控制通道、估算起喷偏移与统一截止时间。
        let role_initiator = match config.role {
            Some(role) => role == plan.initiator_role,
            None => initiator,
        };
        compute_timing_budget_from_effective_v3(plan, role_initiator, config.signaling_skew)
    } else {
        let probe_dur = config.probe_duration.unwrap_or(config.timeout);
        let difficult_sockets = sockets
            .iter()
            .zip(&socket_is_ipv6)
            .filter(|(_, v6)| !**v6)
            .count()
            .max(1);
        let stable_guesses = config
            .plan
            .as_ref()
            .map(|p| usize::from(p.stable_guess_count))
            .unwrap_or(0);
        // 仅当调用方显式配置 `probe_duration` 或使用 V3 plan 时，grace 独立叠加在 `probe_duration` 之后；
        // 旧版单 `timeout` 配置仍确保 `overall_deadline` 至少覆盖 `timeout` 并在其尾部留出 grace。
        let effective_grace = if config.probe_duration.is_some() {
            fallback_grace
        } else {
            config
                .nomination_grace
                .unwrap_or_else(|| fallback_grace.min(config.timeout / 3))
        };
        let effective_probe = if config.probe_duration.is_some() {
            probe_dur
        } else {
            probe_dur
                .saturating_sub(effective_grace)
                .max(Duration::from_millis(50))
        };
        compute_timing_budget(
            difficult_sockets,
            stable_guesses,
            total_rate,
            effective_probe,
            effective_grace,
            config.signaling_skew,
            false,
        )
    };
    // 总节拍始终受调用方和协商计划中较小的 PPS 限制。
    let interval = raw_interval;
    let data_rate = data_rate_pps(total_rate);
    let data_interval = Duration::from_nanos(1_000_000_000u64.div_ceil(u64::from(data_rate)));
    let nomination_window = timing.nomination_grace;
    let start = Instant::now();
    let spray_start = start + timing.stable_start_delay;
    let probe_deadline = start + timing.probe_duration;
    let overall_deadline = start + timing.overall_duration;
    let mut ticker = create_monotonic_ticker(interval);
    // 独立截止时间保留小数节拍；滑动窗口覆盖控制与数据的全部发送。
    let mut next_total_send = start;
    let mut next_data_send = start;
    let mut recent_sends = VecDeque::new();
    let window_len = schedule.prediction_window();
    let mut window_sent = 0usize;
    let mut attempt = Attempt::new(initiator);
    let mut retired = vec![false; sockets.len()];
    let mut warmed = vec![false; sockets.len()];
    let mut receive_cursor = 0;
    let mut seq = 0u16;
    let mut just_replied = false;
    let mut buffer = [0; PACKET_LEN + 1];

    loop {
        let now = Instant::now();
        if let Some((path, until)) = attempt.winner
            && (now >= until || now >= overall_deadline)
        {
            let rtt = attempt
                .paths
                .get(&path)
                .map(|evidence| evidence.rtt)
                .unwrap_or_default();
            return Ok((path, rtt));
        }
        if now >= overall_deadline {
            return Err(AppError::Timeout("带外打洞".into()));
        }
        // 已过主动探测截止时间但尚无 winner 时仍继续收包等待在途响应直至 overall_deadline。
        attempt.expire_focus(now);

        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(overall_deadline) => continue,
            _ = async {
                if next_total_send > Instant::now() {
                    tokio::select! {
                        _ = ticker.tick() => {},
                        _ = tokio::time::sleep_until(next_total_send) => {},
                    }
                }
            } => {
                let now = Instant::now();
                if now < next_total_send {
                    continue;
                }
                while recent_sends.front().is_some_and(|sent| now.duration_since(*sent) >= Duration::from_secs(1)) {
                    recent_sends.pop_front();
                }
                if recent_sends.len() >= total_rate as usize {
                    next_total_send = recent_sends[0] + Duration::from_secs(1);
                    continue;
                }
                let window_open = window_sent < window_len;
                let has_nominated_or_grace_reply = attempt.winner.is_some()
                    || attempt.replies.iter().any(|(_, number)| number & NOMINATED != 0);
                // 修复 just_replied 抑制提名重传：提名 Pong 或 grace 期内的回复永不被 just_replied 截断。
                let can_reply_now = !just_replied || has_nominated_or_grace_reply;
                let reply = if can_reply_now {
                    attempt.pop_routable_reply(&schedule, window_open)
                } else {
                    None
                };
                if let Some((path, number, reply_socket)) = reply {
                    let packet = encode_punch_packet(PunchKind::Pong, number, config.session_nonce, &key);
                    let result = send_with(sockets, &mut send_hook, &socket_addrs, reply_socket, &packet, path.1).await;
                    let sent_at = Instant::now();
                    recent_sends.push_back(sent_at);
                    next_total_send = advance_pacing_deadline(next_total_send, interval, sent_at);
                    just_replied = true;
                    match result {
                        Ok(_) => {
                            let leader = attempt.leader;
                            let mut nominated_answer = false;
                            let mut routable_now = false;
                            // 关键修复：从辅助套接字发送回复时绝不污染原主套接字证据！
                            if reply_socket == path.0 {
                                if let Some(ev) = attempt.paths.get_mut(&path) {
                                    ev.replied = true;
                                    if number & NOMINATED != 0 {
                                        ev.nomination_replied = true;
                                        ev.nomination_replies = ev.nomination_replies.saturating_add(1);
                                        nominated_answer = true;
                                        routable_now = ev.routable;
                                    }
                                }
                            } else {
                                let aux_path = (reply_socket, path.1);
                                let known = is_known_remote(path.1, config);
                                if !attempt.paths.contains_key(&aux_path) {
                                    attempt.insert_path(aux_path, known, !known, now);
                                }
                                if let Some(ev) = attempt.paths.get_mut(&aux_path) {
                                    ev.replied = true;
                                    if number & NOMINATED != 0 {
                                        ev.nomination_replied = true;
                                        ev.nomination_replies = ev.nomination_replies.saturating_add(1);
                                    }
                                }
                            }
                            if nominated_answer && !leader && routable_now {
                                // 失败方不再“发完一个未确认 Pong 就离场”，但顺延上限严格锁死在 overall_deadline。
                                let until = (now + nomination_window).min(overall_deadline);
                                attempt.winner = Some(match attempt.winner {
                                    Some((existing, deadline)) if existing == path => {
                                        (path, deadline.max(until))
                                    }
                                    other => other.unwrap_or((path, until)),
                                });
                            }
                        }
                        Err(err) if transient_send_error(&err) => (),
                        Err(err) => return Err(transport(err)),
                    }
                    continue;
                }
                if attempt.winner.is_some() || now >= probe_deadline || now < spray_start {
                    // 已提名、过探测截止或等待起喷时保持收包活跃。
                    next_total_send = now + interval;
                    just_replied = false;
                    continue;
                }
                if now < next_data_send {
                    // 下一次数据截止独立于总节拍，不丢失小数间隔。
                    next_total_send = next_data_send;
                    just_replied = false;
                    continue;
                }
                let Some((socket_index, target, focus_probe, from_schedule)) =
                    attempt.next_probe_path(&mut schedule, &retired, now)
                else {
                    next_total_send = now + interval;
                    just_replied = false;
                    continue;
                };
                // 序号保护：预测套接字只允许向计划内预测步骤发送，其余全部改走地址族匹配的备用套接字。
                let Some(socket_index) = schedule.route_off_prediction(
                    socket_index,
                    target,
                    window_sent < window_len,
                ) else {
                    next_total_send = now + interval;
                    just_replied = false;
                    continue;
                };
                if from_schedule && window_sent < window_len {
                    window_sent += 1;
                }
                seq = seq.wrapping_add(1) & !(NOMINATED | FOLLOWER);
                let direction = if attempt.leader { 0 } else { FOLLOWER };
                let nomination = if attempt.leader && focus_probe { NOMINATED } else { 0 };
                let packet = encode_punch_packet(
                    PunchKind::Ping,
                    seq | direction | nomination,
                    config.session_nonce,
                    &key,
                );
                let socket = &sockets[socket_index];
                let mut prewarm_original = None;
                if config.enable_low_ttl_prewarm
                    && !warmed[socket_index]
                    && let Some(original) = try_get_unicast_ttl(socket)
                {
                    warmed[socket_index] = true;
                    if try_set_low_ttl(socket, 3) {
                        prewarm_original = Some(original);
                    }
                }
                let result = send_with(
                    sockets,
                    &mut send_hook,
                    &socket_addrs,
                    socket_index,
                    &packet,
                    target,
                )
                .await;
                if let Some(original) = prewarm_original
                    && !restore_unicast_ttl(socket, original)
                {
                    tracing::warn!(
                        socket = socket_index,
                        "低 TTL 预热后恢复原始跳数失败，弃用该套接字"
                    );
                    retired[socket_index] = true;
                }
                just_replied = false;
                let sent_at = Instant::now();
                recent_sends.push_back(sent_at);
                next_total_send = advance_pacing_deadline(next_total_send, interval, sent_at);
                next_data_send = advance_pacing_deadline(next_data_send, data_interval, sent_at);
                match result {
                    Ok(_) => {
                        attempt.pending.retain(|_, pending| {
                            sent_at.saturating_duration_since(pending.sent) <= Duration::from_secs(3)
                        });
                        attempt.pending.insert(
                            (socket_index, seq | direction | nomination),
                            Pending {
                                sent: sent_at,
                                target,
                            },
                        );
                    }
                    Err(err) if transient_send_error(&err) => (),
                    Err(err) => return Err(transport(err)),
                }
            }
            result = receive(sockets, receive_cursor, &mut buffer) => {
                let (path, size) = match result {
                    Ok(value) => value,
                    Err(err) if is_transient_udp_recv_error(&err) || err.raw_os_error() == Some(10040) => continue,
                    Err(err) => return Err(transport(err)),
                };
                receive_cursor = (path.0 + 1) % sockets.len();
                // 关键顺序：先验证 MAC/轮次，再把来源作为 peer-reflexive 候选，绝不先按 IP 白名单丢弃。
                let Some(packet) = decode_punch_packet(&buffer[..size], config.session_nonce, &key) else {
                    continue;
                };
                let now = Instant::now();
                match packet.kind {
                    PunchKind::Ping => {
                        if (packet.seq & FOLLOWER != 0) != attempt.leader {
                            continue;
                        }
                        if !attempt.paths.contains_key(&path) {
                            let known = is_known_remote(path.1, config);
                            attempt.insert_path(path, known, !known, now);
                        }
                        if let Some(ev) = attempt.paths.get_mut(&path) {
                            ev.saw_ping = true;
                            if packet.seq & NOMINATED != 0 {
                                ev.peer_nominated = true;
                                if !attempt.leader {
                                    attempt.focus = Some((path, now + TENTATIVE_DEADLINE));
                                }
                            }
                        }
                        attempt.queue_reply(path, packet.seq);
                    }
                    PunchKind::Pong => {
                        let Some(pending) = attempt.pending.remove(&(path.0, packet.seq)) else {
                            continue;
                        };
                        let known = is_known_remote(path.1, config);
                        if !attempt.paths.contains_key(&path) {
                            attempt.insert_path(path, false, !known, now);
                        }
                        if !attempt.paths.contains_key(&path) {
                            // 上限已满且无可淘汰项时仍视作一次性 RTT 响应，不建立可提名候选。
                            continue;
                        }
                        let rtt = now.saturating_duration_since(pending.sent);
                        let nominated_pong = packet.seq & NOMINATED != 0;
                        // 只有直发候选或发往该新来源的挑战收到应答才具备可返回性；跨 IP Pong 本身不越过挑战。
                        let validated = known || pending.target == path.1;
                        if !validated {
                            continue;
                        }
                        let mut follower_winner = false;
                        if let Some(ev) = attempt.paths.get_mut(&path) {
                            ev.routable = true;
                            ev.challenge_validated = true;
                            ev.samples = ev.samples.saturating_add(1);
                            ev.rtt = rtt;
                            if !attempt.leader
                                && ev.peer_nominated
                                && ev.nomination_replied
                                && attempt.winner.is_none()
                            {
                                follower_winner = true;
                            }
                        }
                        if attempt.leader {
                            if nominated_pong && attempt.winner.is_none() {
                                attempt.winner = Some((path, (now + GRACE).min(overall_deadline)));
                            } else if !nominated_pong && attempt.winner.is_none() {
                                let should_focus = match attempt.focus {
                                    None => true,
                                    Some((focus, deadline)) => focus != path && now >= deadline,
                                };
                                if should_focus {
                                    attempt.focus = Some((path, now + TENTATIVE_DEADLINE));
                                }
                            }
                        } else if follower_winner && attempt.winner.is_none() {
                            attempt.winner = Some((path, (now + nomination_window).min(overall_deadline)));
                        }
                        let _ = pending.target;
                    }
                }
            }
        }
    }
}

/// 最多保留一个间隔的迟到信用，兼容粗粒度定时器且避免长时间停顿后的突发。
fn advance_pacing_deadline(deadline: Instant, interval: Duration, now: Instant) -> Instant {
    (deadline + interval).max(now.checked_sub(interval).unwrap_or(now))
}

fn transient_send_error(err: &io::Error) -> bool {
    is_transient_udp_recv_error(err)
        || matches!(
            err.kind(),
            io::ErrorKind::NetworkUnreachable | io::ErrorKind::HostUnreachable
        )
}

/// 统一直接发送与测试钩子发送；钩子存在时仍按真实套接字源地址记账。
async fn send_with<F>(
    sockets: &[UdpSocket],
    send_hook: &mut Option<F>,
    socket_addrs: &[SocketAddr],
    socket_index: usize,
    bytes: &[u8],
    target: SocketAddr,
) -> io::Result<usize>
where
    F: FnMut(usize, SocketAddr, &[u8], SocketAddr) -> io::Result<usize>,
{
    if let Some(hook) = send_hook.as_mut() {
        hook(socket_index, socket_addrs[socket_index], bytes, target)
    } else {
        sockets[socket_index].send_to(bytes, target).await
    }
}
