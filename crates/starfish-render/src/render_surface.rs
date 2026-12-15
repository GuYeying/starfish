use std::sync::atomic::Ordering;
use std::sync::Arc;
use wgpu::{Device, Queue, Surface, SurfaceCapabilities, SurfaceTexture, TextureFormat};
use crate::render_pass::attachments::{ColorAttachment, DepthAttachment};
use crate::settings::SurfaceSettings;
use wgpu::{CommandBuffer};
use wgpu::{TextureView};


//管理每帧的数据的
static FB_DUMP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 帧缓冲取证 dump 开关（诊断——present 内 resolve 后采样帧缓冲并落
/// console_log；Android 上 dev_log 可取证）
pub fn set_fb_dump(on: bool) {
    FB_DUMP.store(on, Ordering::SeqCst);
}

/// 回读像素 → (r, g, b, a)。交换链在 Windows/macOS 常为 Bgra8（回读字节
/// 序 B,G,R,A），而 BMP 取证口、probe 网格口都按 RGBA 解释——不经此换算
/// 就会把 R/B 写反。present 直上屏走交换链原格式，不经本口，所以真实窗口
/// 颜色不受影响，问题只出在离线诊断回读这一侧。
fn readback_rgba(format: TextureFormat, px: &[u8]) -> [u8; 4] {
    match format {
        TextureFormat::Bgra8Unorm | TextureFormat::Bgra8UnormSrgb => {
            [px[2], px[1], px[0], px[3]]
        }
        _ => [px[0], px[1], px[2], px[3]],
    }
}

pub struct RenderSurface{
    surface: Arc<wgpu::Surface<'static>>,          // 渲染表面（对应窗口）
    device: Arc<wgpu::Device>,                // GPU逻辑设备（核心）
    queue: Arc<wgpu::Queue>,                  // GPU命令队列

    config: wgpu::SurfaceConfiguration,

    // 帧
    color_format:TextureFormat,
    color_frame: Option<SurfaceTexture>,//当前帧
    last_presented: Option<wgpu::Texture>,//上一已呈现帧（回读取证用）
    color_view:  Option<Arc<TextureView>>,   //当前活动渲染目标视图（MSAA 开启时为多重采样视图）
    color_attachment : Option<ColorAttachment>,
    // 交换链视图（每帧换新；MSAA 关闭时与 color_view 相同）
    swapchain_view: Option<Arc<TextureView>>,

    // 深度缓冲
    depth_format:  TextureFormat,
    depth_texture: wgpu::Texture,
    depth_view:    Arc<TextureView>,
    depth_attachment : DepthAttachment,

    // MSAA
    sample_count: u32,
    msaa_texture: Option<wgpu::Texture>,
    msaa_view: Option<Arc<TextureView>>,

    pending_cmds: Vec<CommandBuffer>,

    // 启动期诊断（ms 级定位——首帧上屏时刻 + probe 快照自耗累计）
    first_present_done: std::cell::Cell<bool>,
    present_count: std::cell::Cell<u32>,
    snapshot_ms: std::cell::Cell<u128>,
    snapshot_count: std::cell::Cell<u32>,

    // screen-probe 呈现快照（present 时刻拷贝——Surface Texture present
    // 后即毁，事后拷贝 = DestroyedResource 毒提交，DX12 实测 2026-10-30）
    probe_buf: Option<wgpu::Buffer>,   // MAP_READ|COPY_DST（bpr×h）
    probe_size: (u32, u32),            // 缓冲对应的帧尺寸
    probe_bpr: u32,
    // map_async 在途接收端（回调由 poll 冲刷；RefCell = probe 只借 &self）
    probe_pend: std::cell::RefCell<Option<std::sync::mpsc::Receiver<Vec<u8>>>>,
    probe_pixels: std::cell::RefCell<Option<Vec<u8>>>,   // 最新完成快照
}

impl RenderSurface{

    pub(crate) fn new(
        surface: &Arc<Surface<'static>>,
        device:&Arc<Device>,
        queue:&Arc<Queue>,
        size:&(u32, u32),
        surface_settings: SurfaceSettings,
        caps: &SurfaceCapabilities,
        downlevel_caps: &wgpu::DownlevelCapabilities,

    )->Self{

        let depth_format = surface_settings.depth_format.unwrap_or_else( || wgpu::TextureFormat::Depth24Plus);
        // 先读出 MSAA 采样数（to_wgpu 按值消费 settings）
        let sample_count = surface_settings.sample_count.max(1);
        let config = surface_settings.to_wgpu(caps, size, downlevel_caps);


        // ==============================================
        // 创建深度纹理（默认开启；采样数与颜色附件一致）
        // ==============================================
        let color_format = config.format;
        let depth_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("depth_texture"),
            size: wgpu::Extent3d {
                width: config.width,
                height: config.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count,
            dimension: wgpu::TextureDimension::D2,
            format: depth_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let depth_view = Arc::new(depth_texture.create_view(&Default::default()));
        let depth_attachment = DepthAttachment{
            view: depth_view.clone(),
            load: wgpu::LoadOp::Load,
            store: wgpu::StoreOp::Store,
            stencil_ops: None,
            depth_slice: None,

        };

        // ==============================================
        // 创建 MSAA 颜色纹理（sample_count > 1 时；present 时自动 resolve 到交换链）
        // ==============================================
        let (msaa_texture, msaa_view) = if sample_count > 1 {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("msaa_color"),
                size: wgpu::Extent3d {
                    width: config.width,
                    height: config.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count,
                dimension: wgpu::TextureDimension::D2,
                format: color_format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            });
            let view = Arc::new(texture.create_view(&Default::default()));
            (Some(texture), Some(view))
        } else {
            (None, None)
        };



        surface.configure(&device, &config);



        Self{
            surface:surface.clone(),
            device: device.clone(),
            queue: queue.clone(),

            config: config,

            color_format: color_format,
            color_frame: None,
            color_view: None,
            color_attachment: None,
            swapchain_view: None,
            last_presented: None,

            probe_buf: None,
            probe_size: (0, 0),
            probe_bpr: 0,
            probe_pend: std::cell::RefCell::new(None),
            probe_pixels: std::cell::RefCell::new(None),
            first_present_done: std::cell::Cell::new(false),
            present_count: std::cell::Cell::new(0),
            snapshot_ms: std::cell::Cell::new(0),
            snapshot_count: std::cell::Cell::new(0),

            depth_format:depth_format,
            depth_texture:depth_texture,
            depth_view:depth_view,
            depth_attachment:depth_attachment,

            sample_count,
            msaa_texture,
            msaa_view,

            pending_cmds: Vec::new(),


        }
    }



    /// 获取交换链纹理并录清屏 pass。**未就绪返回 false 跳帧**（不 panic）：
    /// Android 启动期 ANativeWindow 抖动会使 surface 反复"未配置"（wgpu
    /// 内部 panic,实测）,3 次重试内自愈不了的帧直接跳过,下一帧再试——
    /// 对齐引擎"未就绪即跳过"哲学（调用方按 false 跳过本帧渲染与 present）
    pub fn begin_frame(&mut self, clear_color: wgpu::Color,clear_depth:f32) -> bool {
        starfish_std::debug::assert_main_thread("RenderSurface::begin_frame");
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let diag = n < 12 || n % 60 == 0;
        if diag {
            starfish_debug::log_debug!(&format!("[rs] begin_frame #{n} enter"));
        }
        // 获取当前交换链纹理（自愈式）：
        // Outdated/Lost/未配置(panic 经 catch_unwind) → 重建交换链配置与
        //   深度/MSAA 纹理后重试（拖动窗口/最小化/Android 启动期抖动）
        // Timeout/Occluded → 直接重试
        // Validation → 真实错误，跳帧
        if self.color_view.is_none() {
            let mut frame = None;
            let mut last_reason = "3 次重试耗尽";
            for _ in 0..3 {
                // catch_unwind:Surface 未配置/失效时 wgpu 内部直接 panic
                // (wgpu_core "Surface is not configured for presentation",
                //  Android 启动期 ANativeWindow 抖动实测)——按 Outdated 同样
                // 处理:重新 configure 后重试。捕获期挂静默 hook(默认 hook
                // 每次重试都会往 logcat 刷 panic 栈,60fps 下即刷屏)
                let prev_hook = std::panic::take_hook();
                std::panic::set_hook(Box::new(|_| {}));
                let acquired = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.surface.get_current_texture()
                }));
                std::panic::set_hook(prev_hook);
                match acquired {
                    Ok(wgpu::CurrentSurfaceTexture::Success(f))
                    | Ok(wgpu::CurrentSurfaceTexture::Suboptimal(f)) => {
                        // 自愈②（web 尺寸脱节窗口期）：web 表面自动跟随
                        // canvas 位图——帧纹理 ≠ config = set_size/布局
                        // 变化已改位图、而异步 Resized 尚未落地。就地
                        // 重同步（depth/MSAA/config 对齐帧纹理）后重取；
                        // configure 会失效已取帧，必须重取不能用。
                        if f.texture.width() != self.config.width
                            || f.texture.height() != self.config.height
                        {
                            if diag {
                                starfish_debug::log_debug!(&format!(
                                    "[rs] begin_frame #{n} 尺寸脱节 {}x{} → {}x{} 自愈",
                                    self.config.width,
                                    self.config.height,
                                    f.texture.width(),
                                    f.texture.height()
                                ));
                            }
                            self.resize(f.texture.width(), f.texture.height());
                            continue;
                        }
                        frame = Some(f);
                        if diag {
                            starfish_debug::log_debug!(&format!(
                                "[rs] begin_frame #{n} acquire ok"
                            ));
                        }
                        break;
                    }
                    Ok(wgpu::CurrentSurfaceTexture::Outdated
                    | wgpu::CurrentSurfaceTexture::Lost) => {
                        last_reason = "Outdated/Lost";
                        if diag {
                            starfish_debug::log_debug!(&format!(
                                "[rs] begin_frame #{n} acquire Outdated/Lost → 重建重试"
                            ));
                        }
                    }
                    | Err(_) => {
                        last_reason = "acquire Err（已重建交换链）";
                        self.resize(self.config.width, self.config.height);
                    }
                    Ok(wgpu::CurrentSurfaceTexture::Timeout
                    | wgpu::CurrentSurfaceTexture::Occluded) => {
                        last_reason = "Timeout/Occluded";
                    }
                    // Validation（configure 校验错被错误槽吞后面留在解配置
                    // 态——如合成链 ResizeBuffers "window is in use"）：
                    // 同 Err 家族可自愈——重 configure 后重试（在途帧被
                    // DWM 释放后即恢复；耗尽走"本帧跳过"软着陆，不硬崩）
                    Ok(wgpu::CurrentSurfaceTexture::Validation) => {
                        last_reason = "acquire Validation（重 configure 重试）";
                        self.surface.configure(&self.device, &self.config);
                    }
                }
            }
            let Some(frame) = frame else {
                starfish_debug::log_error!(&format!(
                    "[rs] begin_frame #{n} FAIL（3 次重试耗尽）——本帧跳过"
                ));
                starfish_debug::log_error!(&format!(
                    "[rs] begin_frame #{n} FAIL（{last_reason}）——本帧跳过"
                ));
                eprintln!("[starfish] 渲染表面未就绪,本帧跳过(下一帧重试)");
                return false;
            };

            let swapchain_view = Arc::new(frame.texture.create_view(&Default::default()));
            // 活动渲染目标：MSAA 开启时是多重采样纹理，否则直接交换链视图
            let target = self.msaa_view.clone().unwrap_or(swapchain_view.clone());
            self.swapchain_view = Some(swapchain_view);
            self.color_attachment = Some(ColorAttachment{
                view: target.clone(),
                resolve_target: None,
                load: wgpu::LoadOp::Load,
                store: wgpu::StoreOp::Store,
                depth_slice: None
            });
            self.color_frame = Some(frame);
            self.color_view = Some(target);
        }


        let cur_view = self.color_view.as_ref().expect("bbegin_frame: color_view is empty, swap chain texture not acquired");
        let mut encoder = self.device.create_command_encoder(&Default::default());

        // 清屏 + 清深度
        let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("clear_screen"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: cur_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(clear_color),
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &self.depth_view,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(clear_depth),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            occlusion_query_set: None,
            timestamp_writes: None,
            multiview_mask: None,
        });

        drop(_pass);
        let cmd = encoder.finish();
        self.pending_cmds.push(cmd);
        true
    }

    /// 仅缓存命令，延后到present统一提交
    pub fn submit<I: IntoIterator<Item = CommandBuffer>>(&mut self, command_buffers: I) {
        self.pending_cmds.extend(command_buffers.into_iter());
    }
    pub fn submit_single(
        &mut self,
        cmd: CommandBuffer
    ){
        self.pending_cmds.push(cmd);
    }

    pub fn present(&mut self) {
        starfish_std::debug::assert_main_thread("RenderSurface::present");
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let diag = n < 12 || n % 60 == 0;
        // 取出当前帧交换链纹理。begin_frame 未就绪(false)时无帧可提交——
        // 跳过本帧 present(不 panic,对齐"未就绪即跳过")
        let Some(frame) = self.color_frame.take() else {
            starfish_debug::log_debug!("[rs] present 无帧跳过（begin 未就绪）");
            starfish_debug::log_warn!(&format!(
                "[rs] present #{n} 无帧跳过（begin 未就绪）"
            ));
            return;
        };
        // 暂存已呈现纹理（回读取证口——present 后 copy 此图 = 屏幕真实内容）
        self.last_presented = Some(frame.texture.clone());
        if diag {
            starfish_debug::log_debug!(&format!("[rs] present #{n}"));
        }
        // 1. 收集所有待提交命令
        let mut all_commands = std::mem::take(&mut self.pending_cmds);

        // 2. MSAA：空 resolve 通道把多重采样结果解析到交换链。
        //    **必须并入本帧提交**(present 前完成 resolve)——若推迟到下一帧,
        //    resolve 写的是已 present 的旧交换链图像,本帧上屏 = 未渲染黑帧
        //    (Android 严格合成器下即永久黑屏;实测批次 34)
        if let (Some(msaa), Some(swapchain)) = (self.msaa_view.clone(), self.swapchain_view.take()) {
            let mut encoder = self.device.create_command_encoder(&Default::default());
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("msaa_resolve"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &msaa,
                    resolve_target: Some(&swapchain),
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Discard,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
                multiview_mask: None,
            });
            drop(_pass);
            all_commands.push(encoder.finish());
        }
        self.swapchain_view = None;

        // 3. 仅当存在命令时才提交（空帧避免无意义submit）
        starfish_debug::log_debug!(&format!(
            "[rs] present #{n} cmds={} msaa={} {}x{}",
            all_commands.len(),
            self.msaa_view.is_some(),
            self.config.width,
            self.config.height
        ));
        if !all_commands.is_empty() {
            let _submission_idx = self.queue.submit(all_commands);
        }
        // 3.5 帧缓冲取证 dump（诊断：resolve 后、present 前的唯一有效
        //     采样点——set_fb_dump(true) 启用）
        if FB_DUMP.load(Ordering::SeqCst) {
            // Web 交换链纹理无 COPY_SRC 用法（浏览器提供）——先查用法：
            // 毒拷贝命令一旦编码/提交，CommandBuffer 即 Invalid（同
            // screen-probe 修复，2026-10-30）
            if !frame.texture.usage().contains(wgpu::TextureUsages::COPY_SRC) {
                starfish_debug::log_debug!(
                    "[fb-dump] 交换链纹理无 COPY_SRC 用法（web）——跳过本帧取证",
                );
            } else {
            let (w, h) = (self.config.width, self.config.height);
            let bpr = (w * 4).div_ceil(256) * 256;
            let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("starfish_fb_dump"),
                size: (bpr * h) as u64,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let mut enc = self.device.create_command_encoder(&Default::default());
            enc.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &frame.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(bpr),
                        rows_per_image: Some(h),
                    },
                },
                wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            );
            self.queue.submit([enc.finish()]);
            let (tx, rx) = std::sync::mpsc::channel();
            buffer.slice(..).map_async(wgpu::MapMode::Read, move |res| {
                let _ = tx.send(res);
            });
            self.device.poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            });
            let _ = rx.recv();
            let data = match buffer.get_mapped_range(..) {
                Ok(view) => view.to_vec(),
                Err(_) => Vec::new(),
            };
            buffer.unmap();
            // 全帧 BMP 取证（诊断：环境变量 STARFISH_FB_BMP = 输出路径——
            // 逐帧覆写，进程退出时 = 最后呈现帧的像素真值；标定案例
            // 两链对齐裁决专用，绕过截图/DWM 全部环节）
            if let Ok(path) = std::env::var("STARFISH_FB_BMP") {
                if !data.is_empty() {
                    // BMP 24bit：行底对齐 4 字节（RGB 3 通道自对齐——w=800
                    // 时行宽 2400 已 4 对齐；通用起见仍按 padding 写）
                    let row = (w * 3).div_ceil(4) * 4;
                    let mut bmp = Vec::with_capacity(54 + row as usize * h as usize);
                    let file = (54 + row * h) as u32;
                    bmp.extend_from_slice(b"BM");
                    bmp.extend_from_slice(&file.to_le_bytes());
                    bmp.extend_from_slice(&[0u8; 4]);
                    bmp.extend_from_slice(&54u32.to_le_bytes());
                    bmp.extend_from_slice(&40u32.to_le_bytes());
                    bmp.extend_from_slice(&(w as i32).to_le_bytes());
                    bmp.extend_from_slice(&(h as i32).to_le_bytes());
                    bmp.extend_from_slice(&1u16.to_le_bytes());
                    bmp.extend_from_slice(&24u16.to_le_bytes());
                    bmp.extend_from_slice(&[0u8; 24]);
                    for y in (0..h).rev() {
                        for x in 0..w {
                            let off = y as usize * bpr as usize + x as usize * 4;
                            let px = readback_rgba(self.color_format, &data[off..off + 4]);
                            // BMP 24bit 落盘序 = B, G, R
                            bmp.push(px[2]);
                            bmp.push(px[1]);
                            bmp.push(px[0]);
                        }
                        for _ in (w * 3)..row {
                            bmp.push(0);
                        }
                    }
                    let _ = std::fs::write(&path, &bmp);
                }
            }
            let mut out = Vec::new();
            for gy in 0..5u32 {
                for gx in 0..7u32 {
                    let x = (w - 1) * gx / 6;
                    let y = (h - 1) * gy / 4;
                    let off = y as usize * bpr as usize + x as usize * 4;
                    if off + 4 <= data.len() {
                        let px = readback_rgba(self.color_format, &data[off..off + 4]);
                        out.push(format!(
                            "({x},{y})=#{:02X}{:02X}{:02X}",
                            px[0], px[1], px[2]
                        ));
                    }
                }
            }
            starfish_debug::log_debug!(&format!(
                "[fb-dump] {}x{} {}", w, h, out.join(" ")
            ));
            }
        }
        // 3.6 screen-probe 快照（诊断）：趁纹理活着拷进 MAP_READ 缓冲
        //     异步回读（present 后 Surface Texture 即毁——destroyed 后
        //     再拷 = DestroyedResource 毒提交）。COPY_SRC 守卫同 fb-dump
        //    （web 交换链无此用法）。单缓冲 + 在途跳过：probe 是低频
        //     诊断，上一帧快照仍然有效（"最近一次成功呈现的内容"）。
        // 快照降频：每 8 帧一次（首帧必跑）——全屏 GPU→CPU 拷贝均摊
        // 成本 ÷8（Android Maleoon 单次 ~10ms 级，逐帧跑 = 可感知卡顿）
        let snap_due = self.present_count.get() % 8 == 0;
        // wasm32 无 Instant（sys/time/unsupported.rs panic）——计时仅
        // native；wasm 只保留计数
        #[cfg(not(target_arch = "wasm32"))]
        let snap_t0 = std::time::Instant::now();
        {
            let pend = self.probe_pend.borrow().is_some();
            let _ = self.device.poll(wgpu::PollType::Poll);
            self.drain_probe();
            if snap_due && !pend && self.probe_pend.borrow().is_none() {
                let (w, h) = (self.config.width, self.config.height);
                let bpr = (w * 4).div_ceil(256) * 256;
                let need = (bpr * h) as u64;
                let stale = match &self.probe_buf {
                    Some(b) => b.size() != need,
                    None => true,
                };
                if stale {
                    self.probe_buf = Some(self.device.create_buffer(
                        &wgpu::BufferDescriptor {
                            label: Some("starfish_probe_snap"),
                            size: need,
                            usage: wgpu::BufferUsages::MAP_READ
                                | wgpu::BufferUsages::COPY_DST,
                            mapped_at_creation: false,
                        },
                    ));
                    self.probe_size = (w, h);
                    self.probe_bpr = bpr;
                    *self.probe_pixels.borrow_mut() = None;
                }
                if frame.texture.usage().contains(wgpu::TextureUsages::COPY_SRC) {
                    let buf = self.probe_buf.as_ref().unwrap().clone();
                    let mut enc =
                        self.device.create_command_encoder(&Default::default());
                    enc.copy_texture_to_buffer(
                        wgpu::TexelCopyTextureInfo {
                            texture: &frame.texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d::ZERO,
                            aspect: wgpu::TextureAspect::All,
                        },
                        wgpu::TexelCopyBufferInfo {
                            buffer: &buf,
                            layout: wgpu::TexelCopyBufferLayout {
                                offset: 0,
                                bytes_per_row: Some(bpr),
                                rows_per_image: Some(h),
                            },
                        },
                        wgpu::Extent3d {
                            width: w,
                            height: h,
                            depth_or_array_layers: 1,
                        },
                    );
                    self.queue.submit([enc.finish()]);
                    let (tx, rx) = std::sync::mpsc::channel();
                    let buf_cb = buf.clone();
                    buf.slice(..).map_async(wgpu::MapMode::Read, move |res| {
                        // 回调线程 = poll 调用线程（引擎主线程）；读完即 unmap
                        let data = if res.is_ok() {
                            match buf_cb.get_mapped_range(..) {
                                Ok(view) => view.to_vec(),
                                Err(_) => Vec::new(),
                            }
                        } else {
                            Vec::new()
                        };
                        buf_cb.unmap();
                        let _ = tx.send(data);
                    });
                    *self.probe_pend.borrow_mut() = Some(rx);
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                self.snapshot_ms
                    .set(self.snapshot_ms.get() + snap_t0.elapsed().as_micros());
            }
            self.snapshot_count.set(self.snapshot_count.get() + 1);
        }
        // 启动期诊断：首帧上屏时刻（黑屏时长终点）+ 快照自耗累计
        if !self.first_present_done.get() {
            self.first_present_done.set(true);
            starfish_debug::log_debug!(format!(
                "[present] 首帧上屏（黑屏终点）——probe快照自耗 {:.1}ms/{}次 | {}",
                self.snapshot_ms.get() as f64 / 1000.0,
                self.snapshot_count.get(),
                starfish_debug::log::stats_string(),
            ));
        }
        self.present_count.set(self.present_count.get() + 1);
        // 4. 上屏
        self.queue.present(frame);
        // 重置帧状态
        self.color_view = None;
    }


    pub fn resize(&mut self, width: u32, height: u32) {
        starfish_std::debug::assert_main_thread("RenderSurface::resize");
        // 0. 防 0 尺寸
        let width = width.max(1);
        let height = height.max(1);
        // 同尺寸短路（2026-10-26）：set_mode 同步落地 + 事件重放/观察者
        // 会产生重复同尺寸 resize——重配置 + 纹理重建纯浪费，跳过
        if self.config.width == width && self.config.height == height {
            return;
        }

        // 2. 直接修改你原来存的 config
        self.config.width = width;
        self.config.height = height;

        // 3. 用修改后的 config 重新配置 surface
        self.surface.configure(&self.device, &self.config);

        // 4. 重新创建匹配新尺寸的深度纹理
        self.depth_texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("depth_texture"),
            size: wgpu::Extent3d {
                width: self.config.width,
                height: self.config.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: self.sample_count,
            dimension: wgpu::TextureDimension::D2,
            format: self.depth_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        self.depth_view = Arc::new(self.depth_texture.create_view(&Default::default()));
        self.depth_attachment = DepthAttachment{
            view: self.depth_view.clone(),
            load: wgpu::LoadOp::Load,
            store: wgpu::StoreOp::Store,
            stencil_ops: None,
            depth_slice: None,
        };

        // 5. 重建 MSAA 颜色纹理
        if self.sample_count > 1 {
            let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("msaa_color"),
                size: wgpu::Extent3d {
                    width: self.config.width,
                    height: self.config.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: self.sample_count,
                dimension: wgpu::TextureDimension::D2,
                format: self.color_format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            });
            self.msaa_view = Some(Arc::new(texture.create_view(&Default::default())));
            self.msaa_texture = Some(texture);
        }
    }



    pub fn get_current_color_texture_view(&self) -> Option<Arc<TextureView>>{
        self.color_view.clone()
    }

    /// 当前帧交换链纹理（GPU 回读取证用——present 前有效；present 后
    /// color_frame 已收走 = None）
    pub fn current_frame_texture(&self) -> Option<&wgpu::Texture> {
        self.color_frame.as_ref().map(|f| &f.texture)
    }

    /// 当前帧是否已获取（begin_frame 成功 → present 前 = true）
    pub fn has_current_frame(&self) -> bool {
        self.color_frame.is_some()
    }

    /// 上一已呈现帧的纹理（回读取证用——present 后有效，直至该图被
    /// 交换链复用重写）
    pub fn presented_texture(&self) -> Option<&wgpu::Texture> {
        self.last_presented.as_ref()
    }

    /// 收割已完成的 probe 快照映射（poll 回调把像素经通道送来）。
    /// take() 语义：未完成则还回去（避免借用期内二次 borrow_mut）。
    fn drain_probe(&self) {
        let rx = match self.probe_pend.borrow_mut().take() {
            Some(rx) => rx,
            None => return,
        };
        match rx.try_recv() {
            Ok(data) => *self.probe_pixels.borrow_mut() = Some(data),
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                *self.probe_pend.borrow_mut() = Some(rx);
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                *self.probe_pixels.borrow_mut() = Some(Vec::new());
            }
        }
    }

    /// screen-probe 快照网格采样（7×5，元素 = (x, y, [r,g,b,a])）：
    /// 数据源 = 最近一次成功回读的呈现快照（present 时刻拷贝，见
    /// present() 3.6 块）。无快照 = 空 Vec（首帧 / 映射未完成 / web
    /// 交换链无 COPY_SRC）。内部先 poll 冲刷在途映射。
    pub fn probe_snapshot_grid(&self) -> Vec<(u32, u32, [u8; 4])> {
        let _ = self.device.poll(wgpu::PollType::Poll);
        self.drain_probe();
        let pixels = self.probe_pixels.borrow();
        let Some(data) = pixels.as_ref() else {
            return Vec::new();
        };
        let (w, h) = self.probe_size;
        let bpr = self.probe_bpr as usize;
        let mut out = Vec::new();
        for gy in 0..5u32 {
            for gx in 0..7u32 {
                let x = (w - 1) * gx / 6;
                let y = (h - 1) * gy / 4;
                let off = y as usize * bpr + x as usize * 4;
                if off + 4 <= data.len() {
                    let px = readback_rgba(self.color_format, &data[off..off + 4]);
                    out.push((x, y, px));
                }
            }
        }
        out
    }
    pub fn get_current_depth_texture_view(&self)-> Option<Arc<TextureView>>{
        Some(self.depth_view.clone())
    }
    pub fn get_current_color_attachment(&self)->Option<ColorAttachment>{
        self.color_attachment.clone()
    }
    pub fn get_current_depth_attachment(&self)->Option<DepthAttachment>{
        Some(self.depth_attachment.clone())
    }

    /// 表面多重采样数（1 = MSAA 关闭）
    pub fn sample_count(&self) -> u32 {
        self.sample_count
    }

    /// 当前表面配置尺寸（最近一次 configure/resize 的值）
    ///
    /// Web 上窗口真实尺寸经 ResizeObserver 异步到达，可能晚于资源就绪——
    /// 帧循环对比此值与 `ctx.size()`，不一致即调 [`resize`](Self::resize) 自愈
    ///（覆盖"Resized 事件先于异步资源初始化到达"的竞态）。
    pub fn size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    pub fn color_format(&self)->TextureFormat{
        self.color_format.clone()
    }
    pub fn depth_format(&self)->TextureFormat{
        self.depth_format.clone()
    }

    /// 判断传入纹理视图是否等于当前帧颜色视图
    pub fn is_same_color_view(&self, other: &Arc<TextureView>) -> bool {
        let Some(cur) = &self.color_view else {
            return false;
        };
        Arc::as_ptr(cur) == Arc::as_ptr(other)
    }

    /// 校验传入的 ColorAttachment 是否是当前帧有效附件
    pub fn is_valid_color_attachment(&self, attach: &ColorAttachment) -> bool {
        self.is_same_color_view(&attach.view)
    }

    /// 判断传入纹理视图是否等于当前深度视图
    pub fn is_same_depth_view(&self, other: &Arc<TextureView>) -> bool {
        Arc::as_ptr(&self.depth_view) == Arc::as_ptr(other)
    }

    /// 校验传入的 DepthAttachment 是否是当前有效深度附件
    pub fn is_valid_depth_attachment(&self, attach: &DepthAttachment) -> bool {
        self.is_same_depth_view(&attach.view)
    }


}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readback_rgba_bgra_swaps_back_to_rgb() {
        // Bgra8 回读字节序 = B, G, R, A → 换回 R, G, B, A
        let px = [10u8, 20, 30, 40];
        assert_eq!(
            readback_rgba(TextureFormat::Bgra8Unorm, &px),
            [30, 20, 10, 40]
        );
        assert_eq!(
            readback_rgba(TextureFormat::Bgra8UnormSrgb, &px),
            [30, 20, 10, 40]
        );
    }

    #[test]
    fn readback_rgba_rgba_passthrough() {
        let px = [10u8, 20, 30, 40];
        assert_eq!(
            readback_rgba(TextureFormat::Rgba8Unorm, &px),
            [10, 20, 30, 40]
        );
        assert_eq!(
            readback_rgba(TextureFormat::Rgba8UnormSrgb, &px),
            [10, 20, 30, 40]
        );
    }
}
