//! `HookCaptureState` 账本释放、跨 owner 修饰键补发与权威修饰键重建操作。
//!
//! 设计原因：
//! - 将状态机的释放屏障生成、跨会话交接和权威修饰键快照逻辑从主路由 `route()` 分离，
//!   避免 `win_key_hook_capture/mod.rs` 膨胀，同时保持所有按键归属不变量集中于同一类型。
//!
//! @author kongweiguang

use std::collections::HashSet;

use nndesk_proto::{KeyState, ModifierFlags, ReliableInputEvent, protocol::hid::usage};

use super::{
    HookCaptureState, HookKeyDelivery, HookKeyRoute, HookPhysicalModifiers, KeyboardCaptureMode,
    KeyboardCaptureTarget, OwnedPhysicalKey, modifier_flags_from_phys, release_modifier_flags,
};

impl HookCaptureState {
    /// 仅释放指定 owner 仍按住的物理键并发送成对释放 + `ReleaseAllModifiers` 屏障；
    /// 只有原始 Down 曾被本钩子拦截的键才继续等待并抑制真实 KeyUp。
    pub fn release_owner(&mut self, owner: u64) -> Vec<HookKeyDelivery> {
        let keys: Vec<(u32, OwnedPhysicalKey)> = self
            .owned_down
            .iter()
            .filter(|(_, key)| key.owner == owner)
            .map(|(vk, key)| (*vk, key.clone()))
            .collect();
        for (vk, owned) in &keys {
            self.owned_down.remove(vk);
            if owned.local_down_suppressed {
                self.suppressed_until_up.insert(*vk);
            }
        }
        self.build_release_deliveries(keys, Some(owner))
    }

    /// 切换活跃查看器时仅释放其他会话遗留按键；捕获前已按住的合成键不加入本地抬起抑制账本。
    pub fn release_owners_except(&mut self, keep_owner: u64) -> Vec<HookKeyDelivery> {
        let keys: Vec<(u32, OwnedPhysicalKey)> = self
            .owned_down
            .iter()
            .filter(|(_, key)| key.owner != keep_owner)
            .map(|(vk, key)| (*vk, key.clone()))
            .collect();
        for (vk, owned) in &keys {
            self.owned_down.remove(vk);
            if owned.local_down_suppressed {
                self.suppressed_until_up.insert(*vk);
            }
        }
        let owners: HashSet<u64> = keys.iter().map(|(_, key)| key.owner).collect();
        self.build_release_deliveries_with_owners(keys, owners)
    }

    /// 释放全部仍按住的物理键并发送释放 + `ReleaseAllModifiers` 屏障；保留既有待抬起抑制并增量合并本次拦截键。
    pub fn release_all(&mut self) -> Vec<HookKeyDelivery> {
        let keys: Vec<(u32, OwnedPhysicalKey)> = self.owned_down.drain().collect::<Vec<_>>();
        let owners: HashSet<u64> = keys.iter().map(|(_, key)| key.owner).collect();
        for (vk, owned) in &keys {
            if owned.local_down_suppressed {
                self.suppressed_until_up.insert(*vk);
            }
        }
        let deliveries = self.build_release_deliveries_with_owners(keys, owners);
        self.pseudo_altgr_ctrl_vk = None;
        deliveries
    }

    /// 记录修饰键按下并生成带自身修饰位的 Pressed 事件；成对携带 VK/扫描码，同时保留原物理 Down 是否被本钩子拦截的语义。
    pub(super) fn push_modifier_press(
        &mut self,
        route: &mut HookKeyRoute,
        target: &KeyboardCaptureTarget,
        physical_key: (u32, u32),
        hid_usage: u16,
        effective_phys: HookPhysicalModifiers,
        local_down_suppressed: bool,
    ) {
        let (vk_code, scancode) = physical_key;
        let mut flags = modifier_flags_from_phys(&effective_phys);
        let self_bit = match hid_usage {
            usage::SHIFT_LEFT | usage::SHIFT_RIGHT => Some(ModifierFlags::SHIFT),
            usage::CONTROL_LEFT | usage::CONTROL_RIGHT => Some(ModifierFlags::CTRL),
            usage::ALT_LEFT | usage::ALT_RIGHT => Some(ModifierFlags::ALT),
            usage::META_LEFT | usage::META_RIGHT => Some(ModifierFlags::META),
            _ => None,
        };
        if let Some(bit) = self_bit {
            flags = flags.with(bit);
        }
        self.owned_down.insert(
            vk_code,
            OwnedPhysicalKey {
                owner: target.registration_id,
                hid_usage,
                scancode,
                modifiers: flags,
                is_modifier: true,
                local_down_suppressed,
            },
        );
        route.deliveries.push(HookKeyDelivery {
            owner: target.registration_id,
            event: ReliableInputEvent::Key {
                scancode,
                hid_usage: Some(hid_usage),
                state: KeyState::Pressed,
                modifiers: flags,
            },
        });
    }

    /// 补发捕获启动时仍被物理按住但尚未转发过的修饰键（如切换查看器时仍按住 Ctrl）；
    /// 这些 Down 只补齐远端状态，不代表钩子拦截原始物理 Down，所以对应真实 KeyUp 本地放行。
    pub(super) fn synthesize_missing_modifiers(
        &mut self,
        target: &KeyboardCaptureTarget,
        phys: HookPhysicalModifiers,
        exclude_hid: Option<u16>,
    ) -> HookKeyRoute {
        let effective = self.effective_modifiers_input(phys);
        let mut candidates = Vec::new();
        let allow_win = target.mode == KeyboardCaptureMode::Desktop && target.capture_system_combos;
        // 左右 Win 必须分别合成：只按住 Right Win 时绝不能凭空造出一个 Left Win（那个幻影键永远等不到抬起）。
        for (present, vk, hid) in [
            (effective.lctrl, 0xA2u32, usage::CONTROL_LEFT),
            (effective.rctrl, 0xA3, usage::CONTROL_RIGHT),
            (effective.lalt, 0xA4, usage::ALT_LEFT),
            (effective.ralt, 0xA5, usage::ALT_RIGHT),
            (effective.lshift, 0xA0, usage::SHIFT_LEFT),
            (effective.rshift, 0xA1, usage::SHIFT_RIGHT),
            (allow_win && effective.lwin, 0x5B, usage::META_LEFT),
            (allow_win && effective.rwin, 0x5C, usage::META_RIGHT),
        ] {
            if !present || exclude_hid == Some(hid) {
                continue;
            }
            if self.suppressed_until_up.contains(&vk)
                || self
                    .owned_down
                    .values()
                    .any(|key| key.owner == target.registration_id && key.hid_usage == hid)
            {
                continue;
            }
            candidates.push((vk, hid));
        }
        let mut route = HookKeyRoute::default();
        for (vk, hid) in candidates {
            let flags = modifier_flags_from_phys(&effective);
            // 若该修饰键此前由其他 Owner 持有，先向旧 Owner 补发 Released 并继承原始本地抑制来源，
            // 防止间接跨 Owner 补发覆盖旧归属并意外放行原本被抑制的物理抬起。
            let local_down_suppressed = match self.owned_down.get(&vk).cloned() {
                Some(existing) if existing.owner != target.registration_id => {
                    let suppressed = existing.local_down_suppressed;
                    let released = self.release_single_owned(vk, existing);
                    route.deliveries.extend(released.deliveries);
                    suppressed
                }
                Some(existing) => existing.local_down_suppressed,
                None => false,
            };
            self.owned_down.insert(
                vk,
                OwnedPhysicalKey {
                    owner: target.registration_id,
                    hid_usage: hid,
                    scancode: 0,
                    modifiers: flags,
                    is_modifier: true,
                    local_down_suppressed,
                },
            );
            route.deliveries.push(HookKeyDelivery {
                owner: target.registration_id,
                event: ReliableInputEvent::Key {
                    scancode: 0,
                    hid_usage: Some(hid),
                    state: KeyState::Pressed,
                    modifiers: flags,
                },
            });
        }
        route
    }

    /// 本地保留快捷键触发前释放已拥有按键；仅抑制钩子拦截过的原始 Down 对应的后续本地 KeyUp。
    pub(super) fn release_owned_for_local_action(&mut self, active_owner: u64) -> HookKeyRoute {
        let keys: Vec<(u32, OwnedPhysicalKey)> = self.owned_down.drain().collect();
        for (vk, key) in &keys {
            if key.local_down_suppressed {
                self.suppressed_until_up.insert(*vk);
            }
        }
        let mut owners: HashSet<u64> = keys.iter().map(|(_, key)| key.owner).collect();
        owners.insert(active_owner);
        HookKeyRoute {
            suppress_local: true,
            deliveries: self.build_release_deliveries_with_owners(keys, owners),
            local_action: None,
            local_action_owner: None,
        }
    }

    /// 释放单个被新目标覆盖的旧归属按键（仅在修饰键跨 owner 交接时使用）。
    ///
    /// 设计原因：新目标需要先收到旧归属的精确 Released，随后由交接路径补发新归属的修饰键按下，
    /// 避免跨会话切换时直接吞掉重复按下导致新目标丢失修饰键状态。
    pub(super) fn release_single_owned(
        &mut self,
        vk: u32,
        owned: OwnedPhysicalKey,
    ) -> HookKeyRoute {
        self.owned_down.remove(&vk);
        HookKeyRoute {
            suppress_local: true,
            deliveries: vec![HookKeyDelivery {
                owner: owned.owner,
                event: ReliableInputEvent::Key {
                    scancode: owned.scancode,
                    hid_usage: Some(owned.hid_usage),
                    state: KeyState::Released,
                    modifiers: release_modifier_flags(owned.modifiers, owned.hid_usage),
                },
            }],
            local_action: None,
            local_action_owner: None,
        }
    }

    /// 将待释放按键按「非修饰键先、修饰键后」排序并补齐 ReleaseAllModifiers 屏障。
    fn build_release_deliveries(
        &self,
        keys: Vec<(u32, OwnedPhysicalKey)>,
        active_owner: Option<u64>,
    ) -> Vec<HookKeyDelivery> {
        let mut owners: HashSet<u64> = keys.iter().map(|(_, key)| key.owner).collect();
        if let Some(owner) = active_owner {
            owners.insert(owner);
        }
        self.build_release_deliveries_with_owners(keys, owners)
    }

    /// 对指定按键集合与受影响会话集合生成有序释放序列和修饰键清空屏障。
    fn build_release_deliveries_with_owners(
        &self,
        mut keys: Vec<(u32, OwnedPhysicalKey)>,
        owners: HashSet<u64>,
    ) -> Vec<HookKeyDelivery> {
        keys.sort_by_key(|(_, key)| (key.is_modifier, key.hid_usage));
        let mut deliveries = Vec::with_capacity(keys.len() + owners.len());
        for (_, key) in keys {
            deliveries.push(HookKeyDelivery {
                owner: key.owner,
                event: ReliableInputEvent::Key {
                    scancode: key.scancode,
                    hid_usage: Some(key.hid_usage),
                    state: KeyState::Released,
                    modifiers: release_modifier_flags(key.modifiers, key.hid_usage),
                },
            });
        }
        for owner in owners {
            deliveries.push(HookKeyDelivery {
                owner,
                event: ReliableInputEvent::ReleaseAllModifiers,
            });
        }
        deliveries
    }

    /// 判断当前已拥有按键账本中是否存在指定 HID Usage。
    pub(super) fn owned_has_hid(&self, hid_usage: u16) -> bool {
        self.owned_down
            .values()
            .any(|key| key.hid_usage == hid_usage)
    }

    /// 以钩子自有物理键账本为权威重建修饰键状态，最后统一清除 AltGr 伪 Ctrl。
    ///
    /// 设计原因：`WH_KEYBOARD_LL` 在 Windows 更新异步键盘状态**之前**被调用，钩子一旦抑制修饰键按下，
    /// `GetAsyncKeyState` 可能持续报 `false`；若直接采信采样值，被抑制的 Ctrl 会让后续
    /// `1`/`C`/`V`/`M` 全部退化成普通字符输入。因此：
    /// - 已由本钩子转发（`owned_down`）的修饰键一侧一律视为按下；
    /// - 已抑制并等待物理抬起（`suppressed_until_up`）的一侧一律视为未按下；
    /// - 只有钩子从未观测过的修饰键一侧才沿用异步采样，兼容捕获激活前就已按住的修饰键。
    pub(super) fn effective_modifiers_input(
        &self,
        sampled: HookPhysicalModifiers,
    ) -> HookPhysicalModifiers {
        let side = |hid_usage: u16, vk_code: u32| self.observed_modifier_side(hid_usage, vk_code);
        let mut phys = HookPhysicalModifiers {
            lctrl: side(usage::CONTROL_LEFT, 0xA2).unwrap_or(sampled.lctrl),
            rctrl: side(usage::CONTROL_RIGHT, 0xA3).unwrap_or(sampled.rctrl),
            lalt: side(usage::ALT_LEFT, 0xA4).unwrap_or(sampled.lalt),
            ralt: side(usage::ALT_RIGHT, 0xA5).unwrap_or(sampled.ralt),
            lshift: side(usage::SHIFT_LEFT, 0xA0).unwrap_or(sampled.lshift),
            rshift: side(usage::SHIFT_RIGHT, 0xA1).unwrap_or(sampled.rshift),
            lwin: side(usage::META_LEFT, 0x5B).unwrap_or(sampled.lwin),
            rwin: side(usage::META_RIGHT, 0x5C).unwrap_or(sampled.rwin),
            ..HookPhysicalModifiers::default()
        };
        // 通用位一律由左右两侧推导，不再直接采信可能陈旧的合并采样位。
        phys.ctrl = phys.lctrl || phys.rctrl;
        phys.alt = phys.lalt || phys.ralt;
        phys.shift = phys.lshift || phys.rshift;
        if self.pseudo_altgr_ctrl_vk.is_some() {
            phys.ctrl = false;
            phys.lctrl = false;
            phys.rctrl = false;
        }
        phys
    }

    /// 返回单侧修饰键的权威按下态：`Some(true)` 已转发按下，`Some(false)` 已抑制待抬起，`None` 未观测。
    fn observed_modifier_side(&self, hid_usage: u16, vk_code: u32) -> Option<bool> {
        if self.owned_has_hid(hid_usage) {
            Some(true)
        } else if self.suppressed_until_up.contains(&vk_code) {
            Some(false)
        } else {
            None
        }
    }

    /// 计算当前有效修饰键位图。
    pub(super) fn effective_modifiers(&self, phys: HookPhysicalModifiers) -> ModifierFlags {
        let effective = self.effective_modifiers_input(phys);
        modifier_flags_from_phys(&effective)
    }
}
