//! Windows Media Foundation 后端（SourceReader：解复用+解码一体）
//!
//! **硬解唯一策略**（lib.rs 契约）：必须给 SourceReader 挂上 D3D11 设备管理器
//! （`MF_SOURCE_READER_D3D_MANAGER` + `IMFDXGIDeviceManager`），解码才会走
//! DXVA 的硬件 MFT；不挂的话 MF 会**静默**退到系统软解 MFT —— 1080p@30fps
//! 实测吃满 1.5 个核，这正是"CPU 突然变高"的来源。所以这里两处硬约束：
//!
//! 1. 打不开 D3D11 设备/管理器 → 直接报错，不建 reader；
//! 2. 拿到的样本不是 GPU 纹理（`IMFDXGIBuffer`）→ 说明解码器偷偷换成了软解，
//!    同样报错，绝不下传。
//!
//! 输出：GPU 上的 NV12 纹理 → 每帧拷到 staging 纹理（GPU→CPU 一次 2~3MB 拷贝，
//! 比整帧软解便宜一个数量级）→ 现有 `yuv::nv12_to_rgba` 转 RGBA → wgpu 纹理。

use std::time::Duration;

use windows::core::Interface;
use windows::core::Result as WResult;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext,
    ID3D11Multithread, ID3D11Resource, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation as mf;
use windows::Win32::Media::MediaFoundation::{
    IMFDXGIBuffer, IMFDXGIDeviceManager, MFCreateDXGIDeviceManager,
    MF_SOURCE_READER_D3D_MANAGER,
};

use super::{DecodedFrame, DecodeBackend, FramePixels, Poll, VideoError};

/// 视频流索引常量（强类型 i32 → u32）
const VIDEO_STREAM: u32 = mf::MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// 输出帧宽上限（超过就等比缩小，缩放发生在 GPU 上）。1080p 整帧每帧要搬
/// 3.1MB NV12 + 8.3MB RGBA，缩到 1280 宽后 CPU 侧拷贝/转换降到 1/3。
const MAX_OUT_W: u32 = 1280;

/// MF 平台生命周期（Startup/Shutdown 配对；MF 内部引用计数，重复 Startup 安全）
struct MfGuard;

impl MfGuard {
    fn new() -> WResult<Self> {
        unsafe {
            // COM 初始化（幂等：已初始化返回 S_FALSE，放行）
            let hr = windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
            );
            let _ = hr;
            mf::MFStartup(mf::MF_VERSION, mf::MFSTARTUP_NOSOCKET)?;
        }
        Ok(Self)
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = mf::MFShutdown();
        }
    }
}

/// D3D11 硬解支撑：设备 + MF 设备管理器 + 复用一块 CPU 可读的 staging 纹理
struct Dxva {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    manager: IMFDXGIDeviceManager,
    staging: Option<(u32, u32, ID3D11Texture2D)>,
}

impl Dxva {
    fn new() -> WResult<Self> {
        unsafe {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            let mut created = false;
            for level in [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1] {
                if D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    windows::Win32::Foundation::HMODULE::default(),
                    D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&[level]),
                    windows::Win32::Graphics::Direct3D11::D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .is_ok()
                {
                    created = true;
                    break;
                }
            }
            if !created {
                return Err(windows::core::Error::from(windows::Win32::Foundation::E_FAIL));
            }
            let device = device.ok_or(windows::core::Error::from(
                windows::Win32::Foundation::E_POINTER,
            ))?;
            let context = context.ok_or(windows::core::Error::from(
                windows::Win32::Foundation::E_POINTER,
            ))?;
            // MF 的解码器会在自己的线程上用这个设备，必须开多线程保护
            if let Ok(mt) = context.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }
            let mut token = 0u32;
            let mut manager: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or(windows::core::Error::from(
                windows::Win32::Foundation::E_POINTER,
            ))?;
            manager.ResetDevice(&device, token)?;
            Ok(Self {
                device,
                context,
                manager,
                staging: None,
            })
        }
    }

    /// GPU 纹理的某个子资源 → CPU 上的 NV12（返回 (缓冲, 行距)）。
    /// 总长按 `行距 × 高 × 3/2` 取，`yuv::nv12_to_rgba` 会自己反推对齐高。
    fn download(
        &mut self,
        tex: &ID3D11Texture2D,
        sub: u32,
        w: u32,
        h: u32,
    ) -> WResult<(Vec<u8>, usize)> {
        unsafe {
            let reuse = match &self.staging {
                Some((sw, sh, t)) if *sw == w && *sh == h => Some(t.clone()),
                _ => None,
            };
            let staging = match reuse {
                Some(t) => t,
                None => {
                    let desc = D3D11_TEXTURE2D_DESC {
                        Width: w,
                        Height: h,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_NV12,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        MiscFlags: 0,
                    };
                    let mut t: Option<ID3D11Texture2D> = None;
                    self.device.CreateTexture2D(&desc, None, Some(&mut t))?;
                    let t = t.ok_or(windows::core::Error::from(
                        windows::Win32::Foundation::E_POINTER,
                    ))?;
                    self.staging = Some((w, h, t.clone()));
                    t
                }
            };
            let dst: ID3D11Resource = staging.cast()?;
            let src: ID3D11Resource = tex.cast()?;
            self.context
                .CopySubresourceRegion(&dst, 0, 0, 0, 0, &src, sub, None);

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let pitch = mapped.RowPitch as usize;
            let total = pitch * (h as usize) * 3 / 2;
            let mut out = vec![0u8; total];
            std::ptr::copy_nonoverlapping(mapped.pData as *const u8, out.as_mut_ptr(), total);
            self.context.Unmap(&dst, 0);
            Ok((out, pitch))
        }
    }
}

/// MF SourceReader 解码器（DXVA 硬解 → GPU NV12 → staging → CPU NV12）
pub(crate) struct MfReader {
    reader: mf::IMFSourceReader,
    dxva: Dxva,
    width: u32,
    height: u32,
    position: Duration,
    _guard: MfGuard,
}

/// 硬解唯一策略前置校验：探测 GPU 是否支持 H.264 VLD 硬解（DXVA）。
///
/// 注意 Windows 现实：标准硬解路径是微软 H.264 MFT + DXVA（注册为软件 MFT、
/// 解码实际跑在 GPU 上），`MFT_ENUM_FLAG_HARDWARE`（驱动自带 MFT）反而枚举不到
/// 大多数机器的硬解能力。故以 D3D11 VideoDevice 的解码配置探测为准——
/// 无硬件解码配置时返回 false，调用方直接报 [`VideoError::NoHardwareDecoder`]。
pub(crate) fn hardware_h264_available() -> bool {
    use windows::Win32::Graphics::Direct3D11::{
        ID3D11VideoDevice, D3D11_VIDEO_DECODER_DESC,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

    let Ok(dev) = Dxva::new() else {
        return false;
    };
    let Ok(video_device) = dev.device.cast::<ID3D11VideoDevice>() else {
        return false;
    };
    let profiles = [
        windows::Win32::Media::DirectShow::DXVA_ModeH264_E,
        windows::Win32::Media::DirectShow::DXVA_ModeH264_F,
        windows::Win32::Media::DirectShow::DXVA_ModeH264_D,
        windows::core::GUID::from_u128(0x1b81be6b_a0c7_11d3_b984_00c04f2e73c5),
    ];
    for profile in profiles {
        let desc = D3D11_VIDEO_DECODER_DESC {
            Guid: profile,
            SampleWidth: 1920,
            SampleHeight: 1080,
            OutputFormat: DXGI_FORMAT_NV12,
        };
        if unsafe { video_device.GetVideoDecoderConfigCount(&desc) }
            .map(|c| c > 0)
            .unwrap_or(false)
        {
            return true;
        }
        if unsafe { video_device.CheckVideoDecoderFormat(&profile, DXGI_FORMAT_NV12) }
            .map(|v| v.as_bool())
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

impl MfReader {
    pub(crate) fn open(path: &str) -> WResult<Self> {
        let guard = MfGuard::new()?;
        // D3D11 设备与 MF 设备管理器：没有它 MF 一定走软解，等于白跑
        let dxva = Dxva::new()?;

        // 本地路径 → file:// URL（MFCreateSourceReaderFromURL 按 URL scheme
        // 解析——裸 "D:\..." 的盘符冒号被误读为 scheme = 0x80070035 网络
        // 路径未找到，桌面实测）。file:/// + 正斜杠绝对路径为规范形态
        let url = windows::core::HSTRING::from(if path.contains("://") {
            path.to_owned()
        } else {
            let canon = std::path::Path::new(path)
                .canonicalize()
                .unwrap_or_else(|_| std::path::PathBuf::from(path));
            // 先剥 \\?\ 扩展前缀再转正斜杠（顺序颠倒则前缀匹配落空）
            let s = canon.to_string_lossy();
            let s = s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned();
            let s = s.replace('\\', "/");
            format!("file:///{s}")
        });

        // 诊断开关：AURORA_MF=none 关掉所有额外属性（对照组用）
        let flag = std::env::var("AURORA_MF").unwrap_or_else(|_| "ll,avp".to_owned());
        let attrs: mf::IMFAttributes = unsafe {
            let mut a: Option<mf::IMFAttributes> = None;
            mf::MFCreateAttributes(&mut a, 4)?;
            let a = a.ok_or(windows::core::Error::from(windows::Win32::Foundation::E_POINTER))?;
            // 硬解的关键：把 D3D11 设备管理器交给 SourceReader
            a.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &dxva.manager)?;
            if flag != "none" {
                a.SetUINT32(&mf::MF_LOW_LATENCY, 1)?;
            }
            // 允许 SourceReader 自行插 Video Processor 做缩放 —— 不打开这个，
            // 给解码器输出类型换尺寸会被拒（0xC00D36B4）
            if flag.contains("avp") {
                a.SetUINT32(&mf::MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
            }
            a
        };
        let reader: mf::IMFSourceReader =
            unsafe { mf::MFCreateSourceReaderFromURL(&url, &attrs)? };

        // 选通视频流，输出重定向为 NV12（配合 D3D 管理器 = DXVA 硬解）
        unsafe {
            reader.SetStreamSelection(VIDEO_STREAM, true)?;
            let out_type = mf::MFCreateMediaType()?;
            out_type.SetGUID(&mf::MF_MT_MAJOR_TYPE, &mf::MFMediaType_Video)?;
            out_type.SetGUID(&mf::MF_MT_SUBTYPE, &mf::MFVideoFormat_NV12)?;
            if flag.contains("avp") {
                if let Ok(native) = reader.GetNativeMediaType(VIDEO_STREAM, 0) {
                    if let Ok(ns) = native.GetUINT64(&mf::MF_MT_FRAME_SIZE) {
                        let (nw, nh) = ((ns >> 32) as u32, ns as u32);
                        if nw > MAX_OUT_W && nh > 0 {
                            let th = (nh as u64 * MAX_OUT_W as u64 / nw as u64) as u32;
                            let th = (th + 1) & !1; // NV12 要求偶数高
                            out_type.SetUINT64(
                                &mf::MF_MT_FRAME_SIZE,
                                ((MAX_OUT_W as u64) << 32) | th as u64,
                            )?;
                        }
                    }
                }
            }
            reader.SetCurrentMediaType(VIDEO_STREAM, None, &out_type)?;
        }

        // 帧尺寸（宽高从实际输出类型读；行距不再取 DEFAULT_STRIDE——硬解路径
        // 下行距由 staging 纹理的 RowPitch 决定，逐帧随样本带回）
        let current: mf::IMFMediaType = unsafe { reader.GetCurrentMediaType(VIDEO_STREAM)? };
        let packed = unsafe { current.GetUINT64(&mf::MF_MT_FRAME_SIZE)? };
        let width = (packed >> 32) as u32;
        let height = packed as u32;

        Ok(Self {
            reader,
            dxva,
            width,
            height,
            position: Duration::ZERO,
            _guard: guard,
        })
    }

    /// 解码下一帧（NV12）；`Ok(None)` = 流结束
    fn read_sample(&mut self) -> Result<Option<DecodedFrame>, VideoError> {
        unsafe {
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample: Option<mf::IMFSample> = None;
            self.reader
                .ReadSample(
                    VIDEO_STREAM,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts),
                    Some(&mut sample),
                )
                .map_err(|e| VideoError::Backend(e.to_string()))?;

            if flags & (mf::MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 && sample.is_none() {
                return Ok(None);
            }
            let Some(sample) = sample else {
                return Ok(None);
            };

            let pts = Duration::from_nanos((ts as u64).saturating_mul(100));

            // 硬解产物是 DXGI 纹理；不是的话说明 MF 偷偷换了软解 —— 直接报错，
            // 按"硬解唯一"契约不能把软解画面上屏。
            let buf0 = sample
                .GetBufferByIndex(0)
                .map_err(|e| VideoError::Backend(e.to_string()))?;
            let dxgi: IMFDXGIBuffer = match buf0.cast() {
                Ok(b) => b,
                Err(_) => {
                    return Err(VideoError::Backend(
                        "硬解未生效：解码样本不是 GPU 纹理（MF 退回了软解）".to_owned(),
                    ))
                }
            };
            let mut ptr: *mut core::ffi::c_void = std::ptr::null_mut();
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut ptr)
                .map_err(|e| VideoError::Backend(e.to_string()))?;
            let tex = ID3D11Texture2D::from_raw(ptr);
            let sub = dxgi
                .GetSubresourceIndex()
                .map_err(|e| VideoError::Backend(e.to_string()))?;
            let (nv12, pitch) = self
                .dxva
                .download(&tex, sub, self.width, self.height)
                .map_err(|e| VideoError::Backend(e.to_string()))?;

            Ok(Some(DecodedFrame {
                pixels: FramePixels::Nv12 { nv12, stride: pitch },
                width: self.width,
                height: self.height,
                pts,
            }))
        }
    }
}

impl DecodeBackend for MfReader {
    fn poll_frame(&mut self) -> Result<Poll, VideoError> {
        let frame = self.read_sample()?;
        Ok(match frame {
            Some(f) => {
                self.position = f.pts;
                Poll::Frame(f)
            }
            None => Poll::Eos,
        })
    }

    fn position(&self) -> Duration {
        self.position
    }
}

#[cfg(test)]
mod tests {
    /// 机器相关诊断（不 assert）：探测本机 GPU H264 硬解能力
    #[test]
    fn probe_hw_available() {
        let ok = super::hardware_h264_available();
        eprintln!("[hw-probe] hardware_h264_available = {ok}");
    }
}
