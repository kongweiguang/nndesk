//! 端口映射规则与隧道生命周期编排服务，拦截端口绑定冲突并经 Plane 3 批量流建立转发通道。
//!
//! @author kongweiguang

use std::{
    collections::BTreeMap,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use nndesk_domain::PortMappingRule;
use nndesk_protocol::{BulkFrame, PortForwardFrame};
use uuid::Uuid;

use crate::{error::AppError, ports::transport::BulkStream};

/// 端口映射用例编排服务，维护规则集不变量并编排 `PortForwardFrame` 开闭握手。
pub struct PortForwardService {
    rules: Mutex<BTreeMap<Uuid, PortMappingRule>>,
    next_stream_id: AtomicU64,
}

impl Default for PortForwardService {
    /// 与 `new()` 保持一致，确保隧道流编号始终从 1 开始而非 0。
    fn default() -> Self {
        Self::new()
    }
}

impl PortForwardService {
    /// 创建空的端口映射编排服务。
    pub fn new() -> Self {
        Self {
            rules: Mutex::new(BTreeMap::new()),
            next_stream_id: AtomicU64::new(1),
        }
    }

    /// 返回当前全部端口映射规则。
    pub fn list_rules(&self) -> Vec<PortMappingRule> {
        let guard = self.rules.lock().unwrap_or_else(|p| p.into_inner());
        guard.values().cloned().collect()
    }

    /// 添加或更新端口映射规则；若校验失败或与已有启用规则监听地址冲突则拒绝。
    pub fn upsert_rule(&self, rule: PortMappingRule) -> Result<(), AppError> {
        rule.validate()?;
        let mut guard = self.rules.lock().unwrap_or_else(|p| p.into_inner());
        if rule.enabled {
            for existing in guard.values() {
                if existing.enabled && rule.conflicts_with(existing) {
                    return Err(AppError::Conflict(format!(
                        "端口映射规则 '{}' 与 '{}' 在 {}:{} 存在监听冲突",
                        rule.name, existing.name, rule.bind_host, rule.bind_port
                    )));
                }
            }
        }
        guard.insert(rule.id, rule);
        Ok(())
    }

    /// 删除指定端口映射规则，返回是否存在并删除。
    pub fn remove_rule(&self, rule_id: Uuid) -> bool {
        let mut guard = self.rules.lock().unwrap_or_else(|p| p.into_inner());
        guard.remove(&rule_id).is_some()
    }

    /// 在指定 Plane 3 `BulkStream` 上按规则打开一条远端端口转发隧道并等待对端确认。
    pub async fn open_tunnel(
        &self,
        rule_id: Uuid,
        stream: &dyn BulkStream,
    ) -> Result<u64, AppError> {
        let rule = {
            let guard = self.rules.lock().unwrap_or_else(|p| p.into_inner());
            guard
                .get(&rule_id)
                .cloned()
                .ok_or_else(|| AppError::NotFound(format!("未找到端口映射规则 {rule_id}")))?
        };
        if !rule.enabled {
            return Err(AppError::InvalidState(format!(
                "端口映射规则 '{}' 当前处于禁用状态",
                rule.name
            )));
        }

        let stream_id = self.next_stream_id.fetch_add(1, Ordering::Relaxed);
        stream
            .send_frame(&BulkFrame::PortForward(PortForwardFrame::Open {
                stream_id,
                rule_id: rule.id,
                protocol: rule.protocol,
                target_host: rule.target_host,
                target_port: rule.target_port,
            }))
            .await?;

        match stream.recv_frame().await? {
            Some(BulkFrame::PortForward(PortForwardFrame::OpenAck {
                stream_id: ack_id,
                accepted: true,
                ..
            })) if ack_id == stream_id => Ok(stream_id),
            Some(BulkFrame::PortForward(PortForwardFrame::OpenAck {
                stream_id: ack_id,
                accepted: false,
                reason,
            })) if ack_id == stream_id => Err(AppError::Transport(
                reason.unwrap_or_else(|| "对端拒绝打开端口转发隧道".to_owned()),
            )),
            other => Err(AppError::Transport(format!(
                "打开端口转发隧道收到非预期帧：{other:?}"
            ))),
        }
    }

    /// 向对端发送关闭端口转发隧道通知。
    pub async fn close_tunnel(
        &self,
        stream_id: u64,
        reason: Option<String>,
        stream: &dyn BulkStream,
    ) -> Result<(), AppError> {
        stream
            .send_frame(&BulkFrame::PortForward(PortForwardFrame::Close {
                stream_id,
                reason,
            }))
            .await
    }
}
