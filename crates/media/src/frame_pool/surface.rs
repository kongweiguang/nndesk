//! 跨平台视频帧表面抽象与零拷贝 GPU 表面句柄（`MacPixelBufferSurface`、`D3d11SharedVideoSurface`、`DecodedSurface`）。
//!
//! @author kongweiguang

use nndesk_session_core::ports::media::{DecodedFrame, PixelFormat};

use super::PooledBuffer;

/// 跨平台 GPU 表面后端标识，为零拷贝管线预留稳定契约。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum GpuSurfaceBackend {
    D3D11Texture2D,
    CvPixelBuffer,
    DmaBuf,
}

/// 跨平台视频帧表面抽象：承载池化 CPU 帧与 GPU 零拷贝句柄分支。
#[derive(Debug)]
pub enum FrameSurface {
    Cpu {
        width: u32,
        height: u32,
        stride: u32,
        pixel_format: PixelFormat,
        buffer: PooledBuffer,
    },
    GpuHandle {
        backend: GpuSurfaceBackend,
        width: u32,
        height: u32,
        pixel_format: PixelFormat,
        shared_handle: u64,
    },
}

impl FrameSurface {
    /// 返回表面像素宽度。
    pub fn width(&self) -> u32 {
        match self {
            Self::Cpu { width, .. } | Self::GpuHandle { width, .. } => *width,
        }
    }
    /// 返回表面像素高度。
    pub fn height(&self) -> u32 {
        match self {
            Self::Cpu { height, .. } | Self::GpuHandle { height, .. } => *height,
        }
    }
    /// 返回表面像素格式。
    pub fn pixel_format(&self) -> PixelFormat {
        match self {
            Self::Cpu { pixel_format, .. } | Self::GpuHandle { pixel_format, .. } => *pixel_format,
        }
    }
    /// 判断当前表面是否位于 GPU 显存零拷贝路径。
    pub fn is_gpu_surface(&self) -> bool {
        matches!(self, Self::GpuHandle { .. })
    }
}

/// macOS 零拷贝硬件解码视频表面：直接持有 `IOSurface`-backed `CFRetained<CVPixelBuffer>`。
#[cfg(target_os = "macos")]
#[derive(Clone, Debug)]
pub struct MacPixelBufferSurface {
    pub pixel_buffer: objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>,
    pub frame_seq: u64,
    pub capture_timestamp_us: u64,
    pub decode_time_us: u32,
    pub width: u32,
    pub height: u32,
    pub is_hdr10: bool,
    pub is_chroma_444: bool,
}

// SAFETY: CoreVideo `CVPixelBuffer` 引用计数线程安全，且解码完成后仅作只读采样。
#[cfg(target_os = "macos")]
unsafe impl Send for MacPixelBufferSurface {}
#[cfg(target_os = "macos")]
unsafe impl Sync for MacPixelBufferSurface {}

/// Windows 零拷贝硬件解码视频表面：直接持有 D3D11 解码输出 `ID3D11Texture2D` 与子资源切片，
/// 以及可选的跨设备共享 DXGI 句柄、所属适配器 `LUID` 与 `IDXGIKeyedMutex` 消费者获取键值。
#[cfg(windows)]
#[derive(Clone, Debug)]
pub struct D3d11SharedVideoSurface {
    pub texture: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    pub array_slice: u32,
    pub dxgi_format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    pub frame_seq: u64,
    pub capture_timestamp_us: u64,
    pub decode_time_us: u32,
    pub width: u32,
    pub height: u32,
    pub is_hdr10: bool,
    pub is_chroma_444: bool,
    /// 若已由解码器导出至 `D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX` 共享环纹理，则为对应共享句柄。
    pub shared_handle: Option<u64>,
    /// 源纹理所属 D3D11 设备对应的 `DXGI_ADAPTER_DESC::AdapterLuid` `(LowPart, HighPart)`。
    pub adapter_luid: Option<(u32, i32)>,
    /// 消费端调用 `IDXGIKeyedMutex::AcquireSync` 时应使用的同步键（生产端完成后释放的键）。
    pub keyed_mutex_acquire_key: Option<u64>,
    /// 消费端完成采样/Blit 后调用 `IDXGIKeyedMutex::ReleaseSync` 归还给生产端的同步键。
    pub keyed_mutex_release_key: Option<u64>,
}

#[cfg(windows)]
impl D3d11SharedVideoSurface {
    /// 尝试导出底层纹理的共享 DXGI 句柄（优先返回已导出的共享环句柄）。
    pub fn try_shared_handle(&self) -> Option<u64> {
        if let Some(handle) = self.shared_handle.filter(|&h| h != 0) {
            return Some(handle);
        }
        use windows::{Win32::Graphics::Dxgi::IDXGIResource, core::Interface};
        let dxgi: IDXGIResource = self.texture.cast().ok()?;
        let handle = unsafe { dxgi.GetSharedHandle().ok()? };
        (!handle.is_invalid()).then_some(handle.0 as usize as u64)
    }
}

// SAFETY: D3D11 设备已启用 `ID3D11Multithread` 保护，COM 引用计数本身原子线程安全。
#[cfg(windows)]
unsafe impl Send for D3d11SharedVideoSurface {}
#[cfg(windows)]
unsafe impl Sync for D3d11SharedVideoSurface {}

/// 主控端零拷贝解码输出统一抽象：硬解直出 GPU 表面，软解/无头/`LOSSLESS_STILL` 无缝回退池化 CPU BGRA8。
#[derive(Debug)]
pub enum DecodedSurface {
    #[cfg(target_os = "macos")]
    GpuMac(MacPixelBufferSurface),
    #[cfg(windows)]
    GpuWin(D3d11SharedVideoSurface),
    CpuBgra(DecodedFrame),
}

impl DecodedSurface {
    /// 返回表面对应的协议帧序号。
    pub fn frame_seq(&self) -> u64 {
        match self {
            #[cfg(target_os = "macos")]
            Self::GpuMac(s) => s.frame_seq,
            #[cfg(windows)]
            Self::GpuWin(s) => s.frame_seq,
            Self::CpuBgra(f) => f.frame_seq,
        }
    }
    /// 返回表面像素宽度。
    pub fn width(&self) -> u32 {
        match self {
            #[cfg(target_os = "macos")]
            Self::GpuMac(s) => s.width,
            #[cfg(windows)]
            Self::GpuWin(s) => s.width,
            Self::CpuBgra(f) => f.width,
        }
    }
    /// 返回表面像素高度。
    pub fn height(&self) -> u32 {
        match self {
            #[cfg(target_os = "macos")]
            Self::GpuMac(s) => s.height,
            #[cfg(windows)]
            Self::GpuWin(s) => s.height,
            Self::CpuBgra(f) => f.height,
        }
    }
    /// 返回单帧解码微秒耗时。
    pub fn decode_time_us(&self) -> u32 {
        match self {
            #[cfg(target_os = "macos")]
            Self::GpuMac(s) => s.decode_time_us,
            #[cfg(windows)]
            Self::GpuWin(s) => s.decode_time_us,
            Self::CpuBgra(f) => f.decode_time_us,
        }
    }
    /// 判断当前帧是否走 GPU 零拷贝表面。
    pub fn is_gpu_surface(&self) -> bool {
        !matches!(self, Self::CpuBgra(_))
    }
    /// 若为 CPU BGRA8 帧则返回底层 `Vec<u8>` 供缓冲池回收。
    pub fn into_recyclable_cpu_buf(self) -> Option<Vec<u8>> {
        match self {
            Self::CpuBgra(frame) => Some(frame.data),
            #[cfg(target_os = "macos")]
            Self::GpuMac(_) => None,
            #[cfg(windows)]
            Self::GpuWin(_) => None,
        }
    }
}
