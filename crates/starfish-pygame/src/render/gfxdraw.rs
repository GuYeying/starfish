//! gfxdraw 段：GPU 侧驻留图元的**绘制实现**（与 Python `pygame.gfxdraw` 对齐）
//!
//! pygame 的绘制有两条承载：
//!
//! - 顶点流（[`Batch`](super::batch::Batch) 的填充流 / 线流）——fill、blit、
//!   font、`vertices` / `geometry` 都往这里灌 `SpriteVertex`，每帧按纹理 ×
//!   相机切段重发；
//! - **几何段**（本模块）——`gfxdraw.VertexBuf` / `draw_batch` 的形态：
//!   顶点早已在显存里（[`VertexBuf`] 一次上传），段里只存指向它的句柄与
//!   段级覆盖（相机 / 深度 / 混合 / 线框），提交时零展开、零上传。
//!
//! 之所以单独成模块：几何段的绘制语义**只服务 gfxdraw**——它走的是 gfx 的
//! `shape.wgsl` 形状管线（不是 sprite 管线）、深度要按附件在场性三态映射
//! （[`DepthMode::Disabled`] / [`Always`](DepthMode::Always) /
//! [`Standard`](DepthMode::Standard)）、线框要另取一条 LineList 变体。
//! 这些决定与 sprite 段无关，混在 `batch.rs` 里会让"批处理"这一层看不出
//! 自己到底在管几条管线。
//!
//! 边界：顶点流仍归 [`batch`](super::batch)；本模块只碰几何段，且段序恒在
//! 填充流 / 线流之后（三流不保 push 序——见 `Batch` 文档）。

use std::sync::Arc;

use glam::Mat4;

use starfish_gfx::{shape_pipeline, Shading, Topology, VertexBuf};
use starfish_render::pipeline::DepthMode;
use starfish_render::render_pass::render_pass::RenderPass;

use super::batch::{seg_cam_bind, EncodeCtx};
use super::material::SpriteBlend;

/// 几何段条目：一个 GPU 侧驻留图元 + 它的段级覆盖
///
/// `buf` 自带拓扑/剔除/深度/混合；这里的 `depth` / `blend` 是段级覆盖
/// （`draw_batch` 的 kwargs / 会话 `set_depth`），`None` = 用 buf 自身的值。
/// `mvp` 是 push 时刻的会话相机快照（段边界 = 相机切换）。
pub(crate) struct GeoItem {
    pub buf: Arc<VertexBuf>,
    pub mvp: Option<Mat4>,
    pub depth: Option<bool>,
    pub blend: Option<SpriteBlend>,
    pub wireframe: bool,
}

/// 提交几何段（在 render pass 内、填充流与线流之后调用）
pub(crate) fn encode_geos(pass: &mut RenderPass, geos: &[GeoItem], ctx: &EncodeCtx) {
    for item in geos {
        draw_geo(pass, item, ctx);
    }
}

/// 单条几何段直绘：GPU 侧 mesh + gfx 的 `shape_pipeline`
///
/// 相机 bind 用段级 [`seg_cam_bind`]（group0 binding0 = 64B MVP），与
/// `shape.wgsl` 的布局声明逐位一致——gfx 管线直接吃，无需另建 bind。
fn draw_geo(pass: &mut RenderPass, item: &GeoItem, ctx: &EncodeCtx) {
    // MRT（双输出）只有 sprite 管线支持——几何段跳过（罕见场景挂账）
    if ctx.colors.len() > 1 {
        return;
    }
    let buf = &item.buf;
    // 相机：段级覆盖优先，否则 Auto 兜底；统一左乘呈现拟合（同 sprite 段）
    let mvp = match &item.mvp {
        Some(custom) => ctx.fit * *custom,
        None => ctx.fit * ctx.camera.mvp,
    };
    let cam = seg_cam_bind(ctx.gpu, &mvp);
    let mut opts = buf.options(ctx.samples);
    if let Some(b) = item.blend {
        opts.blend = b.to_blend_mode();
    }
    // 深度三件对齐 pass 的附件在场性（wgpu 严格校验：管线声明与附件格式
    // 必须一致）——
    //   无附件              → Disabled（管线不声明深度目标）
    //   有附件 + 段级 false → Always（占位不参与，恒压最前）
    //   有附件 + 段级 true/None → Standard（跟随通道 = 3D 默认开深度）
    opts.depth = match (ctx.depth.is_some(), item.depth) {
        (false, _) => DepthMode::Disabled,
        (true, Some(false)) => DepthMode::Always,
        (true, Some(true) | None) => DepthMode::Standard,
    };
    let pipeline = shape_pipeline(&ctx.gpu.access, &cam, buf.mesh(), opts);
    if item.wireframe && buf.topology == Topology::Triangles {
        // 线框走独立 LineList 管线（顶点布局相同，仅拓扑不同；线不打光）
        let mut wopts = opts;
        wopts.topology = wgpu::PrimitiveTopology::LineList;
        wopts.shading = Shading::None;
        let wpipeline = shape_pipeline(&ctx.gpu.access, &cam, buf.mesh(), wopts);
        buf.draw_wire(pass, &ctx.gpu.access, &wpipeline, &cam);
    } else {
        buf.draw(pass, &pipeline, &cam);
    }
}
