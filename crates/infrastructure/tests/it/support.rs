//! `tests/it.rs` 共享确定性测试替身与构造器，消除各测试文件重复手抄的 trait 样板。
//!
//! @author kongweiguang

#![allow(dead_code)]

use std::{
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};

use nndesk_application::ports::system::ClipboardPayload;
use nndesk_domain::PrivacyScreenMode;
use nndesk_infrastructure::{
    ClipboardBackend, HostAudioMuteBaseline, InfraError, MemoryClipboardBackend,
    SystemControlBackend,
};

/// 通用观测型 `SystemControlBackend` 测试替身：按配置记录操作序列、注入单类故障并模拟端点基线。
#[derive(Default)]
pub struct RecordingControlBackend {
    pub events: Mutex<Vec<String>>,
    pub privacy_modes: Mutex<Vec<PrivacyScreenMode>>,
    pub mute_calls: Mutex<Vec<bool>>,
    pub host_muted: AtomicBool,
    pub fail_lock_input_enable: bool,
    pub fail_lock_input_disable: bool,
    pub fail_send_sas: bool,
    pub fail_shutdown: bool,
    pub fail_host_audio_mute: bool,
    pub reported_effective_mode: Option<PrivacyScreenMode>,
    pub record_privacy_mode: bool,
    pub use_endpoint_baseline: bool,
    pub fail_apply_baseline: AtomicBool,
    pub fail_restore_baseline: AtomicBool,
    pub capture_calls: AtomicUsize,
    pub captured_mute: Mutex<Option<bool>>,
    pub applied_targets: Mutex<Vec<(Vec<String>, bool)>>,
    pub restored_baselines: Mutex<Vec<HostAudioMuteBaseline>>,
}

impl RecordingControlBackend {
    pub fn record(&self, event: impl Into<String>) {
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(event.into());
    }

    pub fn snapshot(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn privacy_history(&self) -> Vec<PrivacyScreenMode> {
        self.privacy_modes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn mute_history(&self) -> Vec<bool> {
        self.mute_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub fn restored(&self) -> Vec<HostAudioMuteBaseline> {
        self.restored_baselines
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

impl SystemControlBackend for RecordingControlBackend {
    fn lock_screen(&self) -> Result<(), InfraError> {
        self.record("lock_screen");
        Ok(())
    }

    fn sign_out(&self) -> Result<(), InfraError> {
        self.record("sign_out");
        Ok(())
    }

    fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        if self.fail_send_sas {
            return Err(InfraError::PermissionDenied {
                action: "send_ctrl_alt_del",
                reason: "模拟非系统服务上下文缺少 SendSAS 权限".to_owned(),
            });
        }
        self.record("send_ctrl_alt_del");
        Ok(())
    }

    fn restart(&self) -> Result<(), InfraError> {
        self.record("restart");
        Ok(())
    }

    fn shutdown(&self) -> Result<(), InfraError> {
        if self.fail_shutdown {
            return Err(InfraError::PermissionDenied {
                action: "shutdown",
                reason: "模拟缺少 SeShutdownPrivilege".to_owned(),
            });
        }
        self.record("shutdown");
        Ok(())
    }

    fn set_remote_input_locked(&self, locked: bool) -> Result<(), InfraError> {
        if locked && self.fail_lock_input_enable {
            return Err(InfraError::PermissionDenied {
                action: "lock_remote_input",
                reason: "模拟 BlockInput 拒绝访问".to_owned(),
            });
        }
        if !locked && self.fail_lock_input_disable {
            return Err(InfraError::SystemControl {
                action: "lock_remote_input",
                reason: "模拟解除输入锁失败".to_owned(),
            });
        }
        self.record(format!("input_locked:{locked}"));
        Ok(())
    }

    fn set_privacy_screen(&self, enabled: bool) -> Result<(), InfraError> {
        let mode = if enabled {
            PrivacyScreenMode::BlackoutCurtain
        } else {
            PrivacyScreenMode::Off
        };
        self.record(format!("privacy_screen:{enabled}"));
        self.privacy_modes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(mode);
        Ok(())
    }

    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), InfraError> {
        if self.record_privacy_mode {
            self.record(format!("privacy_mode:{mode:?}"));
            self.privacy_modes
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(mode);
            Ok(())
        } else {
            self.set_privacy_screen(mode != PrivacyScreenMode::Off)
        }
    }

    fn effective_privacy_mode(&self, state_mode: PrivacyScreenMode) -> PrivacyScreenMode {
        self.reported_effective_mode.unwrap_or(state_mode)
    }

    fn set_host_audio_muted(&self, muted: bool) -> Result<bool, InfraError> {
        if self.use_endpoint_baseline {
            return Err(InfraError::Unsupported {
                feature: "host_audio_mute",
                reason: "端点感知后端仅通过基线接口操作".to_owned(),
            });
        }
        if self.fail_host_audio_mute {
            return Err(InfraError::Unsupported {
                feature: "host_audio_mute",
                reason: "模拟平台不支持扬声器静音控制".to_owned(),
            });
        }
        let prev = self.host_muted.swap(muted, Ordering::SeqCst);
        self.record(format!("host_audio_muted:{muted}"));
        self.mute_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(muted);
        Ok(prev)
    }

    fn capture_host_audio_mute_baseline(
        &self,
        muted: bool,
    ) -> Result<HostAudioMuteBaseline, InfraError> {
        if !self.use_endpoint_baseline {
            return Ok(HostAudioMuteBaseline::Bool(
                self.set_host_audio_muted(muted)?,
            ));
        }
        self.capture_calls.fetch_add(1, Ordering::SeqCst);
        *self.captured_mute.lock().unwrap_or_else(|p| p.into_inner()) = Some(muted);
        Ok(HostAudioMuteBaseline::Endpoints(vec![
            ("console-endpoint".to_owned(), false),
            ("multimedia-endpoint".to_owned(), true),
        ]))
    }

    fn capture_host_audio_mute_baseline_read_only(
        &self,
    ) -> Result<Option<HostAudioMuteBaseline>, InfraError> {
        if !self.use_endpoint_baseline {
            return Ok(None);
        }
        self.capture_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Some(HostAudioMuteBaseline::Endpoints(vec![
            ("console-endpoint".to_owned(), false),
            ("multimedia-endpoint".to_owned(), true),
        ])))
    }

    fn apply_host_audio_baseline_target(
        &self,
        baseline: &HostAudioMuteBaseline,
        muted: bool,
    ) -> Result<bool, InfraError> {
        if !self.use_endpoint_baseline {
            return self.set_host_audio_muted(muted);
        }
        let HostAudioMuteBaseline::Endpoints(endpoints) = baseline else {
            return Err(InfraError::Unsupported {
                feature: "host_audio_mute",
                reason: "测试后端仅接受端点基线".to_owned(),
            });
        };
        self.applied_targets
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((endpoints.iter().map(|(id, _)| id.clone()).collect(), muted));
        *self.captured_mute.lock().unwrap_or_else(|p| p.into_inner()) = Some(muted);
        if self.fail_apply_baseline.load(Ordering::SeqCst) {
            return Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: "模拟端点部分写入后失败".to_owned(),
            });
        }
        Ok(endpoints.first().map(|(_, state)| *state).unwrap_or(false))
    }

    fn restore_host_audio_baseline(
        &self,
        baseline: &HostAudioMuteBaseline,
    ) -> Result<(), InfraError> {
        if !self.use_endpoint_baseline {
            let HostAudioMuteBaseline::Bool(prev) = baseline else {
                return Ok(());
            };
            self.set_host_audio_muted(*prev)?;
            return Ok(());
        }
        self.restored_baselines
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(baseline.clone());
        if self.fail_restore_baseline.load(Ordering::SeqCst) {
            return Err(InfraError::SystemControl {
                action: "host_audio_mute",
                reason: "模拟端点恢复失败".to_owned(),
            });
        }
        Ok(())
    }
}

/// 包装 `MemoryClipboardBackend` 的可配置剪贴板替身，避免各回归测试重复实现全套 `ClipboardBackend`。
pub struct DelegatingClipboardBackend {
    pub inner: MemoryClipboardBackend,
    pub own_virtual_seq: AtomicU64,
    pub non_payload_format: AtomicBool,
}

impl DelegatingClipboardBackend {
    pub fn with_own_virtual_seq(seq: u64) -> Self {
        Self {
            inner: MemoryClipboardBackend::new(),
            own_virtual_seq: AtomicU64::new(seq),
            non_payload_format: AtomicBool::new(false),
        }
    }

    pub fn with_non_payload_format(flag: bool) -> Self {
        Self {
            inner: MemoryClipboardBackend::new(),
            own_virtual_seq: AtomicU64::new(0),
            non_payload_format: AtomicBool::new(flag),
        }
    }
}

impl ClipboardBackend for DelegatingClipboardBackend {
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        self.inner.read_raw()
    }

    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        self.inner.write_raw(payload)
    }

    fn change_sequence(&self) -> Option<u64> {
        self.inner.change_sequence()
    }

    fn read_files_raw(&self) -> Result<Vec<PathBuf>, InfraError> {
        self.inner.read_files_raw()
    }

    fn write_files_raw(&self, paths: &[PathBuf]) -> Result<(), InfraError> {
        self.inner.write_files_raw(paths)
    }

    fn is_privacy_marked(&self) -> bool {
        self.inner.is_privacy_marked()
    }

    fn has_non_empty_non_payload_format(&self) -> bool {
        self.non_payload_format.load(Ordering::Acquire)
            || self.inner.has_non_empty_non_payload_format()
    }

    fn is_virtual_clipboard_origin(&self) -> bool {
        self.inner.is_virtual_clipboard_origin()
    }

    fn is_own_virtual_sequence(&self, seq: u64) -> bool {
        let target = self.own_virtual_seq.load(Ordering::Acquire);
        target != 0 && seq == target
    }
}
