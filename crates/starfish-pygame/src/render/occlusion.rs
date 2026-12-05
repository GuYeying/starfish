//! 遮挡查询探针（[`Screen`] 的 GPU 可见性判定口）
//!
//! 用途：粗筛之后问一句"这个东西真的会被挡住吗"——视锥剔除、距离剔除
//! 之后剩下的候选，用它决定要不要画高模、要不要更动画。
//!
//! **为什么不是 batch 的一部分**：本层的 draw 全是入队（[`super::batch`]），
//! 提交时三流还会重排（填充 → 线 → 几何段），所以"在两次 draw 之间开
//! 一条查询"在这套模型里没有语义。探针走的是另一条线——叠加通道
//! （[`Screen::run_overlay_r`] → [`super::target::OverlayCtx::with_occlusion_pass`]），
//! 一条独立 pass 里逐槽 `begin → draw → end`，顺序即提交序。
//!
//! **时序**（GPU 物理约束，不是设计选择）：
//! - 提交必须在本帧 `pack` 之后——探针的深度是 **Load 承接**的场景深度，
//!   场景没画完就没有遮挡物；
//! - 结果下一帧才拿得到（要等 GPU 跑完 + 回读）。`test()` 提交本帧、
//!   `results()` 取上一次的，两者刻意分开：提交点和消费点通常隔着几百行
//!   游戏逻辑。
//!
//! **槽位由调用方管理**：`test()` 传 `(slot, buf, model)`，`results()` 按
//! 槽号回 `(slot, visible)`。物体销毁了就不传它，下一帧它自然从结果里消失
//! ——没有 `remove()` / `clear()` 这类会话状态。

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use glam::Mat4;

use starfish_gfx::{shape_pipeline, Shading, VertexBuf};
use starfish_render::pipeline::DepthMode;
use starfish_render::render_resource_access::QueryReadback;

use super::batch::seg_cam_bind;
use super::target::Screen;
use super::Gpu;
use crate::camera::Camera as GameCamera;

/// 回读状态：空闲 / 已提交待映射 / 已发起映射
///
/// 「已提交待映射」这一档是必需的：命令挂在 RenderSurface 的 pending 队列
/// 里，`present` 才真正入队 GPU——在那之前 `map_async` 会立刻成功并读到
/// 未写入的零缓冲（实测首帧三槽全 False 的假象）。所以映射推到**下一次
/// `test()`**（此时上一帧必然已 present）。
const READ_IDLE: u8 = 0;
const READ_AWAIT_SUBMIT: u8 = 1;
const READ_PENDING: u8 = 2;

/// 映射回调的结果标志：0 = 未完成，1 = 成功，2 = 失败
const MAP_NONE: u8 = 0;
const MAP_OK: u8 = 1;
const MAP_FAIL: u8 = 2;

/// 遮挡探针：一组固定槽位的 query set + 回读通道 + 上次结果
///
/// 容量在 [`Self::new`] 时定死——`test()` 传超出的条目会被丢弃并告警；
/// 需要更多槽位就重建一个探针（重建 = 重建 query set，不该逐帧做）。
pub struct OcclusionProbe {
    gpu: Arc<Gpu>,
    query_set: wgpu::QuerySet,
    readback: QueryReadback,
    count: u32,
    /// 本帧已提交的帧序号（防一帧多次提交——单组 query set 会互相覆盖）
    submitted_seq: Cell<u64>,
    /// 最近一次提交的槽位表（与 readback 里的数据配套）
    reading_slots: RefCell<Vec<u32>>,
    /// 最近一次成功读出的结果
    last: RefCell<Vec<(u32, bool)>>,
    /// 回读状态机
    read_state: Cell<u8>,
    /// map_async 回调写入的结果标志（Arc 供 'static 回调捕获）
    map_flag: Arc<AtomicU8>,
}

impl OcclusionProbe {
    /// 建一个 `count` 槽位的探针（`Screen::occlusion_probe` 是公开入口——
    /// 探针的 GPU 句柄来自屏幕，多窗窗口各建各的）
    pub(crate) fn new(gpu: &Arc<Gpu>, count: u32) -> Self {
        let count = count.max(1);
        let query_set = gpu.device.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("pygame_occlusion_probe"),
            ty: wgpu::QueryType::Occlusion,
            count,
        });
        let readback =
            gpu.access
                .create_query_readback(Some("pygame_occlusion_probe"), count);
        Self {
            gpu: gpu.clone(),
            query_set,
            readback,
            count,
            submitted_seq: Cell::new(u64::MAX),
            reading_slots: RefCell::new(Vec::new()),
            last: RefCell::new(Vec::new()),
            read_state: Cell::new(READ_IDLE),
            map_flag: Arc::new(AtomicU8::new(MAP_NONE)),
        }
    }

    /// 槽位容量
    pub fn count(&self) -> u32 {
        self.count
    }

    /// 提交本帧探测。返回 `false` 表示**没有提交**（本帧已提交过 / 帧未
    /// pack / 表面未就绪）——不是"全部被遮挡"。
    ///
    /// `items` = `(槽号, 包围盒, 模型矩阵)`；槽号由调用方给，`results()`
    /// 原样带回。超出容量的条目丢弃。`camera` = None 走 NDC 直通（与
    /// gfxdraw 的无相机段同域），Some 则 `present_fit × camera.mvp()`。
    pub fn test(
        &self,
        screen: &Screen,
        items: &[(u32, Arc<VertexBuf>, Mat4)],
        camera: Option<&GameCamera>,
    ) -> bool {
        // 上一帧已提交且已 present——现在才发起映射（早于此读的是零缓冲）
        if self.read_state.get() == READ_AWAIT_SUBMIT {
            self.start_map();
        }
        // 再收上一轮的映射结果（staging 还挂着 map 时不能再往里拷）
        self.drive(true);

        if !screen.packed_this_frame() {
            starfish_debug::log_warn!(
                "[occlusion] test 在 pack 之前调用：深度里没有场景内容，探测恒为可见",
            );
            return false;
        }
        let seq = screen.frame_seq();
        if self.submitted_seq.get() == seq {
            starfish_debug::log_warn!("[occlusion] 本帧已提交过，忽略重复调用");
            return false;
        }
        let n = items.len().min(self.count as usize);
        if items.len() > n {
            starfish_debug::log_warn!(&format!(
                "[occlusion] 槽位不足：提交 {} 条，容量 {}，超出部分丢弃",
                items.len(),
                self.count,
            ));
        }

        let fit = screen.present_fit();
        let base = camera.map(|c| c.mvp()).unwrap_or_else(GameCamera::ndc_mvp);
        let samples = screen.sample_count();
        let gpu = &self.gpu;
        let submitted = screen
            .run_overlay_r(|ctx| {
                ctx.with_occlusion_pass(
                    "occlusion_probe",
                    &self.query_set,
                    &self.readback,
                    |pass| {
                        for (i, (_, buf, model)) in items.iter().take(n).enumerate() {
                            let mvp = fit * base * *model;
                            let cam = seg_cam_bind(gpu, &mvp);
                            let mut opts = buf.options(samples);
                            // 探针恒走深度测试：空心包围盒也要被场景真实遮挡
                            opts.depth = DepthMode::Standard;
                            opts.shading = Shading::None;
                            // 不写颜色：包围盒参与深度测试但绝不上屏
                            opts.no_color_write = true;
                            let pipeline = shape_pipeline(&gpu.access, &cam, buf.mesh(), opts);
                            pass.begin_occlusion_query(i as u32);
                            buf.draw(pass, &pipeline, &cam);
                            pass.end_occlusion_query();
                        }
                    },
                );
            })
            .is_some();
        if !submitted {
            return false;
        }

        *self.reading_slots.borrow_mut() = items.iter().take(n).map(|(s, _, _)| *s).collect();
        self.submitted_seq.set(seq);
        // 映射推到下一次 test：等 present 把 copy 真正送进 GPU 队列后再读，
        // 否则 map 会立刻成功并拿到未写入的零缓冲
        self.read_state.set(READ_AWAIT_SUBMIT);
        true
    }

    /// 发起 staging 映射（时机 = 下一帧 `test()` 开头：上一帧的 present
    /// 已发生，copy 命令已入 GPU 队列，这里 map 才会等到真实数据）
    fn start_map(&self) {
        let size = (self.count as u64) * 8;
        let slice = self.readback.staging.slice(0..size);
        let flag = self.map_flag.clone();
        flag.store(MAP_NONE, Ordering::Release);
        slice.map_async(wgpu::MapMode::Read, move |res| {
            flag.store(if res.is_ok() { MAP_OK } else { MAP_FAIL }, Ordering::Release);
        });
        self.read_state.set(READ_PENDING);
    }

    /// 上一次提交的结果。首帧 / 未提交过返回空。
    ///
    /// 非阻塞：GPU 还没跑完就返回**再上一次**的值（实时循环里几乎不会
    /// 发生——一帧的 GPU 工作量远小于一帧的游戏逻辑）。
    pub fn results(&self) -> Vec<(u32, bool)> {
        self.drive(false);
        self.last.borrow().clone()
    }

    /// 驱动回读：`wait` = 阻塞等 GPU（提交点用，保证 staging 空闲），
    /// `false` = 只探一下（消费点用）。
    fn drive(&self, wait: bool) {
        if self.read_state.get() != READ_PENDING {
            return;
        }
        if wait {
            let _ = self.gpu.device.poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            });
        } else {
            let _ = self.gpu.device.poll(wgpu::PollType::Poll);
        }
        let flag = self.map_flag.load(Ordering::Acquire);
        if flag == MAP_NONE {
            return; // GPU 还没好
        }
        let size = (self.count as u64) * 8;
        let slice = self.readback.staging.slice(0..size);
        if flag == MAP_OK {
            if let Ok(view) = slice.get_mapped_range() {
                let values: Vec<u64> = view
                    .chunks_exact(8)
                    .map(|c| u64::from_ne_bytes(c.try_into().expect("8 字节分块")))
                    .collect();
                // 先放视图再 unmap（借用期未结束不能解映射）
                drop(view);
                let slots = self.reading_slots.borrow();
                let out: Vec<(u32, bool)> = slots
                    .iter()
                    .enumerate()
                    .map(|(i, s)| (*s, values.get(i).copied().unwrap_or(0) > 0))
                    .collect();
                drop(slots);
                *self.last.borrow_mut() = out;
            }
        }
        self.readback.staging.unmap();
        self.read_state.set(READ_IDLE);
    }
}

impl Drop for OcclusionProbe {
    fn drop(&mut self) {
        // 映射挂起时直接释放 buffer 会报错——先解映射
        if self.read_state.get() == READ_PENDING {
            self.readback.staging.unmap();
        }
    }
}