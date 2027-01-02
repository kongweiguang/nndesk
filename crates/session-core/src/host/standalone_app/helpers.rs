//! 独立应用目录描述符、图标批查与预览缩放判定纯函数。
//!
//! @author kongweiguang

use crate::{ControlMessage as Message, DiscoveredWindow as Window, DiscoveredWindowKind as Kind};
use nndesk_proto::{
    RemoteAppWindowDescriptor as Descriptor, RemoteAppWindowKind, RemoteAppWindowState as State,
};

/// 拖动时最后一条提交自带完整尺寸，预览不排队也不产生账本写入。
pub fn resize_preview(message: &Message) -> bool {
    matches!(
        message,
        Message::AppWindowCommand {
            command: nndesk_proto::RemoteAppWindowCommand::Resize { commit: false, .. },
            ..
        }
    )
}

/// 按请求上限截断而不是按成功数截断，防止大量缺失图标放大磁盘访问。
pub fn app_icons(paths: Vec<String>, mut extract: impl FnMut(&str) -> Option<Vec<u8>>) -> Message {
    use nndesk_proto::{AppIconPayload, MAX_APP_ICON_BYTES, MAX_APP_ICONS, MAX_APP_PATH_BYTES};
    let icons = paths
        .into_iter()
        .take(MAX_APP_ICONS)
        .filter(|path| path.len() <= MAX_APP_PATH_BYTES)
        .filter_map(|path| {
            let png_bytes = extract(&path)?;
            (1..=MAX_APP_ICON_BYTES)
                .contains(&png_bytes.len())
                .then_some(AppIconPayload { path, png_bytes })
        })
        .collect();
    Message::AppIconsResponse { icons }
}

/// 发现尺寸是物理像素，编码补边不能改变窗口坐标系。
pub fn descriptor(window: &Window) -> Descriptor {
    Descriptor {
        window_id: window.window_id,
        parent_window_id: window.parent_window_id,
        app_id: window.app_id.clone(),
        title: window.title.chars().take(512).collect(),
        kind: match window.kind {
            Kind::Main => RemoteAppWindowKind::Main,
            Kind::ModalDialog => RemoteAppWindowKind::ModalDialog,
            _ => RemoteAppWindowKind::Secondary,
        },
        x: window.rect.x,
        y: window.rect.y,
        width: window.rect.width.max(0) as u32,
        height: window.rect.height.max(0) as u32,
        dpi_scale_percent: window.dpi_scale_percent,
        minimized: window.minimized,
        maximized: window.maximized,
        focused: window.focused,
        stream_slot: None,
        generation: 0,
        state: State::PausedBudget,
    }
}
