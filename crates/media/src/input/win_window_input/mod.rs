//! 每个连接只允许一个持键目标；最终身份检查和注入在同一输入线程执行。
//!
//! @author kongweiguang

mod coordinator;
mod dispatch;
mod engine;
mod target;
mod types;

pub(in crate::input) use self::coordinator::{
    desktop_input_owner, enter_desktop_input, enter_desktop_input_if_owner, release_desktop_input,
};
pub use self::coordinator::{
    InputCoordinator, held_window_input, inject_window_input, inspect_window_input,
    rebind_window_input, release_window_input, release_window_input_for_window,
};
pub use self::engine::WindowInputEngine;
use self::target::absolute_from_pixel;
#[cfg(test)]
use self::target::classify_geometry;
pub use self::target::{InputTarget, Win32InputSystem, WindowInputSystem, blocked_key, map_point};
use self::types::{
    CheckKind, HeldInput, WindowGuard, outcome_from_pause, outcome_requires_release,
    outcome_to_app_error, release_error_outcome, release_validation, resolve_inspection,
};
pub use self::types::{
    InputBlockReason, InputDispatch, InputOwner, WindowInputOutcome, WindowInputRebind,
    claims_input_ownership,
};
pub(super) use super::win_sendinput::*;
pub(super) use super::win_sendinput_worker::{
    build_unicode_input_batch, encode_mouse_button_flags, query_virtual_desktop_bounds,
    shared_win_sendinput_worker,
};
#[cfg(test)]
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};
#[cfg(test)]
use super::VirtualDesktopBounds;
#[cfg(test)]
use nndesk_application::{
    AppError, DiscoveredWindow as Window, DiscoveredWindowRect as Rect, WindowDiscoveryPort,
    WindowInstanceToken,
};
#[cfg(test)]
use nndesk_domain::SessionId;
#[cfg(test)]
use nndesk_protocol::{
    AppWindowInputEvent as Event, AppWindowPauseReason as Pause, KeyState, ModifierFlags as Mods,
    MouseButton, NormalizedCoord,
};
#[cfg(test)]
use windows::Win32::UI::Input::KeyboardAndMouse::INPUT_MOUSE;

#[cfg(test)]
mod tests;
