//! Windows DXGI 跨适配器四槽环形纹理池单元测试（自 `tests/unit/bridge_ring.rs` 迁入标准子模块）。
//!
//! @author kongweiguang

use super::*;
use windows::Win32::Graphics::{
    Direct3D::D3D_DRIVER_TYPE_WARP,
    Direct3D11::{D3D11_SDK_VERSION, D3D11CreateDevice},
};

/// 软件设备也能验证真实 COM 纹理不别名和格式失效，无需双显卡环境。
#[test]
fn bridge_rotates_and_invalidates_ring() {
    let mut device = None;
    let create_res = unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_WARP,
            Default::default(),
            Default::default(),
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
    };
    assert!(
        create_res.is_ok(),
        "D3D11CreateDevice(WARP) 失败：{create_res:?}"
    );
    let Some(device) = device else {
        panic!("D3D11CreateDevice(WARP) 未返回有效设备");
    };
    let mut bridge = CrossAdapterTextureBridge::new();
    let mut desc = D3D11_TEXTURE2D_DESC {
        Width: 64,
        Height: 64,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        ..Default::default()
    };
    let mut textures = Vec::with_capacity(5);
    for idx in 0..5 {
        match bridge.ensure_encoder_texture(&device, &desc) {
            Ok(tex) => textures.push(tex),
            Err(err) => panic!("第 {idx} 次 ensure_encoder_texture 失败：{err}"),
        }
    }
    for (index, texture) in textures[..4].iter().enumerate() {
        assert!(!textures[..index].contains(texture));
    }
    assert_eq!(textures[0], textures[4]);
    desc.Width *= 2;
    let resized = match bridge.ensure_encoder_texture(&device, &desc) {
        Ok(tex) => tex,
        Err(err) => panic!("扩容后 ensure_encoder_texture 失败：{err}"),
    };
    assert!(!textures.contains(&resized));
    assert_eq!(bridge.textures.allocated_slot_count(), 1);
    desc.Format = DXGI_FORMAT_R16G16B16A16_FLOAT;
    let reformatted = match bridge.ensure_encoder_texture(&device, &desc) {
        Ok(tex) => tex,
        Err(err) => panic!("切换格式后 ensure_encoder_texture 失败：{err}"),
    };
    assert_ne!(reformatted, resized);
    assert_eq!(bridge.textures.allocated_slot_count(), 1);
}
