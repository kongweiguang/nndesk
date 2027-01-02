//! Windows DXGI 桌面复制会话启动重试、延迟恢复构造与输出事务性重开子模块。
//!
//! 拆离自 `win_dxgi.rs` 以独立承载 `DuplicateOutput1` 初始化状态机与拓扑漂移重试。
//!
//! @author kongweiguang

use std::{thread, time::Instant};

use nndesk_application::{AppError, ports::media::DisplayInfo};
use nndesk_domain::CursorCaptureMode;
use tracing::{debug, warn};
use windows::Win32::Graphics::{
    Direct3D11::ID3D11Device,
    Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput},
};

use super::{
    DxgiScreenCapturer,
    identity::{
        DuplicationInitError, MAX_DXGI_REOPEN_ATTEMPTS, classify_missing_dxgi_binding,
        query_display_rotation, resolve_reopened_dxgi_binding_with_retry,
        select_dxgi_binding_index_for_device, select_output_index_by_identity,
        should_defer_dxgi_startup_recovery_for_hresult, validate_reopened_dxgi_output_desc,
    },
};
use crate::{
    capture::{
        rotation::DisplayRotation,
        win_desktop_wake::{
            is_current_process_system_privilege, should_trigger_wake_pulse,
            startup_capture_retry_budget, sync_current_thread_to_input_desktop,
            wake_windows_display,
        },
        win_dxgi_bridge::{
            CrossAdapterTextureBridge, StagingTextureCache, duplicate_output_prefer_v5,
        },
        win_dxgi_enum::{
            collect_canonical_windows_displays, collect_output_bindings, utf16_null_terminated,
        },
        win_dxgi_gpu::{
            DxgiMetadataExtractor, GpuCopyTextureCache, create_adapter_d3d11_device,
            device_matches_adapter,
        },
    },
    frame_pool::FrameBufferPool,
};

impl DxgiScreenCapturer {
    /// 创建并初始化 DXGI 桌面复制采集器；`display_id` 为 `None` 时自动绑定主显示器。
    pub fn new(display_id: Option<u16>, pool: FrameBufferPool) -> Result<Self, AppError> {
        Self::new_with_device(display_id, pool, None)
    }

    /// 创建 DXGI 桌面复制采集器并尝试复用外部（如硬件编码器）的 `ID3D11Device`：
    /// - 启动前先将当前采集 OS 线程附着至活动输入桌面（含 `Winlogon` 锁屏安全桌面）；
    /// - 遇显示器熄屏或桌面切换瞬态错误（如 `0x80070005` / 暂无活跃输出）时，主动唤醒显示器并在有界预算内重试，
    ///   避免息屏首连瞬间秒断；
    /// - 同物理 GPU LUID 时直接共享设备实现真 VRAM 零拷贝采集；跨适配器 LUID 时自动建桥安全上传至编码 GPU。
    pub fn new_with_device(
        display_id: Option<u16>,
        pool: FrameBufferPool,
        shared_device: Option<ID3D11Device>,
    ) -> Result<Self, AppError> {
        let budget = startup_capture_retry_budget(is_current_process_system_privilege());
        let mut last_wake: Option<Instant> = None;

        for attempt in 1..=budget.max_attempts {
            let _ = sync_current_thread_to_input_desktop();
            match Self::try_init_once(display_id, pool.clone(), shared_device.clone(), last_wake) {
                Ok(capturer) => return Ok(capturer),
                Err(init_err) => {
                    if !init_err.recoverable {
                        return Err(init_err.error);
                    }
                    if attempt >= budget.max_attempts {
                        if should_defer_dxgi_startup_recovery_for_hresult(
                            init_err.recoverable,
                            init_err.hresult,
                        ) {
                            warn!(
                                attempts = budget.max_attempts,
                                error = %init_err.error,
                                "DXGI 启动期重试预算耗尽但错误可恢复（锁屏/熄屏过渡态），以延迟恢复态启动采集器保持会话存活"
                            );
                            return Ok(Self::new_deferred_recovery(
                                display_id,
                                pool,
                                shared_device,
                                last_wake,
                            ));
                        }
                        return Err(init_err.error);
                    }
                    let now = Instant::now();
                    if should_trigger_wake_pulse(last_wake, now, budget.wake_cooldown) {
                        let _ = wake_windows_display();
                        last_wake = Some(now);
                    }
                    debug!(
                        attempt,
                        max_attempts = budget.max_attempts,
                        error = %init_err.error,
                        "DXGI 启动期遭遇熄屏或桌面过渡态，已触发唤醒并等待重试"
                    );
                    thread::sleep(budget.retry_interval);
                }
            }
        }

        Err(AppError::Media(
            "DXGI 桌面复制初始化超出最大唤醒重试次数".to_owned(),
        ))
    }

    /// 构造延迟恢复态 DXGI 采集器（`duplication: None`）：
    /// 由运行期 `acquire_and_process` 周期性切桌面、触发唤醒并重试 `init_duplication_for`，
    /// 确保锁屏/息屏时连接不断并在解锁瞬间自动恢复画面。
    fn new_deferred_recovery(
        display_id: Option<u16>,
        pool: FrameBufferPool,
        shared_device: Option<ID3D11Device>,
        last_wake_at: Option<Instant>,
    ) -> Self {
        let bindings = collect_output_bindings().unwrap_or_default();
        let matched = match display_id {
            Some(id) => bindings.iter().find(|b| b.info.id == id),
            None => bindings
                .iter()
                .find(|b| b.info.is_primary)
                .or_else(|| bindings.first()),
        };
        let (selected_display_id, selected_display_info) = match matched {
            Some(binding) => (binding.info.id, binding.info.clone()),
            None => (display_id.unwrap_or(0), DisplayInfo::default()),
        };
        Self {
            pool,
            selected_display_id,
            selected_display_info,
            shared_device,
            uses_shared_device: false,
            device: None,
            context: None,
            output: None,
            output_device_name: [0; 32],
            duplication: None,
            hdr_converter: None,
            rotation: DisplayRotation::Identity,
            rotation_converter: None,
            rotation_gpu_unavailable: false,
            staging_cache: StagingTextureCache::new(),
            gpu_copy_cache: GpuCopyTextureCache::new(),
            cross_adapter_bridge: CrossAdapterTextureBridge::new(),
            metadata: DxgiMetadataExtractor::new(),
            cursor_capture_mode: CursorCaptureMode::Separate,
            has_presented_initial_frame: false,
            last_wake_at,
        }
    }

    /// 执行单次 DXGI 输出枚举与桌面复制会话初始化，区分可重试瞬态错误、`GdiOnly` 规范目标与不存在 ID。
    fn try_init_once(
        display_id: Option<u16>,
        pool: FrameBufferPool,
        shared_device: Option<ID3D11Device>,
        last_wake_at: Option<Instant>,
    ) -> Result<Self, DuplicationInitError> {
        let canonical = collect_canonical_windows_displays().map_err(DuplicationInitError::from)?;
        let bindings: Vec<_> = canonical
            .iter()
            .filter_map(|entry| entry.dxgi_binding.clone())
            .collect();
        if canonical.is_empty() && bindings.is_empty() {
            return Err(DuplicationInitError {
                error: AppError::Media("未检测到任何活跃的桌面 DXGI 显示器".to_owned()),
                hresult: None,
                recoverable: true,
            });
        }
        let target_index = select_output_index_by_identity(
            &bindings,
            |binding| binding.info.name.as_str(),
            |binding| binding.info.id,
            |binding| binding.info.is_primary,
            None,
            display_id,
        )
        .ok_or_else(|| DuplicationInitError {
            error: classify_missing_dxgi_binding(&canonical, None, display_id),
            hresult: None,
            recoverable: false,
        })?;
        let target = &bindings[target_index];
        let target_id = target.info.id;
        let mut capturer = Self {
            pool,
            selected_display_id: target_id,
            selected_display_info: target.info.clone(),
            shared_device,
            uses_shared_device: false,
            device: None,
            context: None,
            output: None,
            output_device_name: [0; 32],
            duplication: None,
            hdr_converter: None,
            rotation: DisplayRotation::Identity,
            rotation_converter: None,
            rotation_gpu_unavailable: false,
            staging_cache: StagingTextureCache::new(),
            gpu_copy_cache: GpuCopyTextureCache::new(),
            cross_adapter_bridge: CrossAdapterTextureBridge::new(),
            metadata: DxgiMetadataExtractor::new(),
            cursor_capture_mode: CursorCaptureMode::Separate,
            has_presented_initial_frame: false,
            last_wake_at,
        };
        capturer.init_duplication_for_detailed(target_id, false, None)?;
        Ok(capturer)
    }

    /// 同步当前采集线程至最新活动输入桌面并重建 `IDXGIOutputDuplication`，保留底层可恢复错误判定。
    ///
    /// 事务约束：必须先解析目标是否具备有效 DXGI 绑定，再清理旧身份与释放旧复制句柄，
    /// 防止切换到 `GdiOnly`、缺失设备名或不存在的 `display_id` 时破坏原先仍在正常采集的会话。
    pub(super) fn init_duplication_for_detailed(
        &mut self,
        display_id: u16,
        explicit_switch: bool,
        target_device_name: Option<&str>,
    ) -> Result<(), DuplicationInitError> {
        let explicit_device_name = if let Some(raw_name) = target_device_name {
            let trimmed = raw_name.trim();
            if trimmed.is_empty() {
                return Err(DuplicationInitError {
                    error: AppError::NotFound(format!("DXGI 显示器 #{display_id} 缺少有效设备名")),
                    hresult: None,
                    recoverable: false,
                });
            }
            Some(trimmed)
        } else {
            None
        };
        let stored_device_name = (!explicit_switch && self.output_device_name[0] != 0)
            .then(|| utf16_null_terminated(&self.output_device_name));
        let active_desktop = sync_current_thread_to_input_desktop();
        // 先完成重新枚举与 `output.GetDesc()` 身份/附着校验，再清理旧身份与旧复制句柄；
        // 两次工厂枚举间发生拓扑漂移时有界重试，耗尽或缺失绑定均保留既有会话不动。
        let reopened =
            resolve_reopened_dxgi_binding_with_retry(MAX_DXGI_REOPEN_ATTEMPTS, |attempt_idx| {
                let canonical = collect_canonical_windows_displays()
                    .map_err(|err| (DuplicationInitError::from(err), false))?;
                let bindings: Vec<_> = canonical
                    .iter()
                    .filter_map(|entry| entry.dxgi_binding.clone())
                    .collect();
                if bindings.is_empty() && canonical.is_empty() {
                    return Err((
                        DuplicationInitError {
                            error: AppError::Media("无可用活跃 DXGI 显示输出".to_owned()),
                            hresult: None,
                            recoverable: true,
                        },
                        false,
                    ));
                }
                let binding_index = if let Some(device_name) = explicit_device_name {
                    select_dxgi_binding_index_for_device(
                        &bindings,
                        |binding| binding.info.name.as_str(),
                        |binding| binding.info.id,
                        display_id,
                        device_name,
                    )
                    .ok_or_else(|| {
                        (
                            DuplicationInitError {
                                error: classify_missing_dxgi_binding(
                                    &canonical,
                                    Some(device_name),
                                    Some(display_id),
                                ),
                                hresult: None,
                                recoverable: false,
                            },
                            false,
                        )
                    })?
                } else {
                    select_output_index_by_identity(
                        &bindings,
                        |binding| binding.info.name.as_str(),
                        |binding| binding.info.id,
                        |binding| binding.info.is_primary,
                        stored_device_name.as_deref(),
                        Some(display_id),
                    )
                    .ok_or_else(|| {
                        (
                            DuplicationInitError {
                                error: classify_missing_dxgi_binding(
                                    &canonical,
                                    stored_device_name.as_deref(),
                                    Some(display_id),
                                ),
                                hresult: None,
                                recoverable: false,
                            },
                            false,
                        )
                    })?
                };
                let binding = bindings[binding_index].clone();

                // SAFETY: 标准 Win32 DXGI 工厂枚举与输出描述查询，全部返回值显式校验且不触碰现有会话。
                unsafe {
                    let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(|err| {
                        (
                            DuplicationInitError::from(AppError::Media(format!(
                                "CreateDXGIFactory1 失败：{err}"
                            ))),
                            false,
                        )
                    })?;
                    let adapter: IDXGIAdapter1 = factory
                        .EnumAdapters1(binding.adapter_index)
                        .map_err(|err| {
                            debug!(
                                attempt = attempt_idx + 1,
                                max_attempts = MAX_DXGI_REOPEN_ATTEMPTS,
                                adapter_index = binding.adapter_index,
                                error = %err,
                                "DXGI 重开 EnumAdapters1 失败，准备重新枚举"
                            );
                            (
                                DuplicationInitError {
                                    error: AppError::Media(format!("EnumAdapters1 失败：{err}")),
                                    hresult: None,
                                    recoverable: false,
                                },
                                true,
                            )
                        })?;
                    let output: IDXGIOutput =
                        adapter.EnumOutputs(binding.output_index).map_err(|err| {
                            debug!(
                                attempt = attempt_idx + 1,
                                max_attempts = MAX_DXGI_REOPEN_ATTEMPTS,
                                adapter_index = binding.adapter_index,
                                output_index = binding.output_index,
                                error = %err,
                                "DXGI 重开 EnumOutputs 失败，准备重新枚举"
                            );
                            (
                                DuplicationInitError {
                                    error: AppError::Media(format!("EnumOutputs 失败：{err}")),
                                    hresult: None,
                                    recoverable: false,
                                },
                                true,
                            )
                        })?;
                    let output_desc = output.GetDesc().map_err(|err| {
                        debug!(
                            attempt = attempt_idx + 1,
                            max_attempts = MAX_DXGI_REOPEN_ATTEMPTS,
                            error = %err,
                            "DXGI 重开 IDXGIOutput::GetDesc 失败，准备重新枚举"
                        );
                        (
                            DuplicationInitError {
                                error: AppError::Media(format!("IDXGIOutput::GetDesc 失败：{err}")),
                                hresult: None,
                                recoverable: false,
                            },
                            true,
                        )
                    })?;
                    let opened_name = utf16_null_terminated(&output_desc.DeviceName);
                    if let Err(err) = validate_reopened_dxgi_output_desc(
                        &binding.info.name,
                        &opened_name,
                        output_desc.AttachedToDesktop.as_bool(),
                    ) {
                        warn!(
                            attempt = attempt_idx + 1,
                            max_attempts = MAX_DXGI_REOPEN_ATTEMPTS,
                            expected = %binding.info.name,
                            actual = %opened_name,
                            attached = output_desc.AttachedToDesktop.as_bool(),
                            error = %err,
                            "DXGI 重开输出描述校验失败，准备重新枚举"
                        );
                        return Err((
                            DuplicationInitError {
                                error: err,
                                hresult: None,
                                recoverable: false,
                            },
                            true,
                        ));
                    }
                    Ok((factory, adapter, output, output_desc, opened_name, binding))
                }
            })?;
        let (_factory, adapter, output, output_desc, opened_name, binding) = reopened;

        if explicit_switch {
            self.clear_output_identity();
        }
        self.reset_duplication();

        // SAFETY: `adapter` 与 `output` 已通过 `output.GetDesc()` 身份及桌面附着校验，此处安全建设备并提交。
        unsafe {
            let mut bound = None;
            if let Some(shared) = &self.shared_device
                && device_matches_adapter(shared, &adapter)
                && let Ok(ctx) = shared.GetImmediateContext()
                && let Ok(dup) = duplicate_output_prefer_v5(&output, shared)
            {
                bound = Some((shared.clone(), ctx, dup, true));
            }

            let (device, context, duplication, shared_flag) = match bound {
                Some(tuple) => tuple,
                None => {
                    // `create_adapter_d3d11_device` 已完整遍历三级标志与 11_1..9_1 全部特性级别；
                    // 全部梯队均失败属于适配器/驱动确定性不支持，绝不触发息屏鼠标唤醒休眠循环，立即交由上层降级 GDI。
                    let (dev, ctx) = create_adapter_d3d11_device(&adapter).map_err(|failure| {
                        DuplicationInitError {
                            error: failure.error,
                            hresult: failure.hresult,
                            recoverable: false,
                        }
                    })?;
                    let dup = duplicate_output_prefer_v5(&output, &dev)?;
                    (dev, ctx, dup, false)
                }
            };

            let rotation = query_display_rotation(&duplication, &output_desc)
                .map_err(DuplicationInitError::from)?;
            let output_device_name = output_desc.DeviceName;
            let mut selected_info = binding.info.clone();
            selected_info.name = opened_name;

            if self.selected_display_id != binding.info.id {
                self.metadata.reset_for_display_change();
            }
            self.selected_display_id = binding.info.id;
            self.selected_display_info = selected_info;
            self.device = Some(device);
            self.context = Some(context);
            self.output = Some(output);
            self.output_device_name = output_device_name;
            self.duplication = Some(duplication);
            self.rotation = rotation;
            self.rotation_converter = None;
            self.rotation_gpu_unavailable = false;
            self.uses_shared_device = shared_flag;
            debug!(
                display_id = binding.info.id,
                device_name = %self.selected_display_info.name,
                model_name = ?binding.info.model_name,
                width = binding.info.width,
                height = binding.info.height,
                rotation = ?rotation,
                is_virtual = binding.info.is_virtual,
                shared_device = shared_flag,
                desktop = ?active_desktop,
                "DXGI Desktop Duplication 初始化完成"
            );
        }
        Ok(())
    }
}
