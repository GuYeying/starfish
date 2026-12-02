//! 批处理执行体（契约 §六 Batch / ADR-5 即时 API × 延迟提交）
//!
//! 即时绘制的 CPU 侧积攒：顶点按**纹理 × 相机（MVP）切换**切段（同纹理
//! 同相机连续绘制合并，任一切换 = flush 边界），`encode` 时一条 render
//! pass 走完（填充流 + 线流各一次管线切换）。quad 与 mesh 同路（统一
//! 顶点 pos3+uv2+color4）。
//!
//! **per-draw 相机/变换（渲染统一 draw 面）**：
//! - `set_mvp(Some(mvp))` = 会话级相机切换（段边界；`None` = Auto 兜底
//!   ——pack 时按目标尺寸现算）；group0 相机 bind 从 pass 级降到**段级**
//!   （先例 = group1 纹理段级切换；material 管线缓存 key 不含相机 bind
//!   ——bind 仅作布局推导，零膨胀）
//!
//! 纯色路径（`texture: None`）解析到 Gpu 的 1×1 白纹理——三路（精灵/
//! 图元/文字图集）同一着色器同一管线族（见 `shader/sprite.wgsl`）。
//!
//! v1 简化（P3 优化位）：顶点缓冲按需增长常驻（[`VertexPool`]），非
//! 环形复用；图元几何来自 `base::gfx::geometry::shape2d` 的 [`Geometry`]。

use std::sync::Arc;

use glam::Mat4;
use starfish_gfx::geometry::Geometry;
use starfish_gfx::VertexBuf;
use starfish_render::bind_group::bind_group::BindGroup;
use starfish_render::render_pass::attachments::{ColorAttachment, DepthAttachment};
use starfish_render::render_pass::render_pass::RenderPass;
use wgpu::util::DeviceExt;

use super::texture::Texture;
use super::material::{DrawState, SpriteBlend};
use starfish_render::pipeline::{BlendMode, CullMode, DepthMode};
use super::Gpu;

/// 图元几何的拓扑归类（base [`Geometry`] 不携带拓扑，由调用方声明）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeometryKind {
    /// 三角填充（shape2d 的 rect/circle/ellipse/polygon/capsule 填充版）
    Filled,
    /// 线段（LineList，1px——rect_outline/circle_outline/line/polyline）
    Line,
}

/// 精灵顶点：pos3 + uv2 + color4（"统一顶点布局"；与 base::font::TextVertex
/// 同布局——同一管线语义族）
#[derive(Clone, Copy, Debug, bytemuck::Zeroable, bytemuck::Pod)]
#[repr(C)]
pub struct SpriteVertex {
    pub pos: [f32; 3],
    pub uv: [f32; 2],
    pub color: [f32; 4],
}

impl SpriteVertex {
    /// 顶点布局（`mesh_builder` / 管线模板用）
    pub fn layout() -> Vec<wgpu::VertexFormat> {
        vec![
            wgpu::VertexFormat::Float32x3,
            wgpu::VertexFormat::Float32x2,
            wgpu::VertexFormat::Float32x4,
        ]
    }

    /// 顶点字节大小（32）
    pub const SIZE: usize = std::mem::size_of::<Self>();
}

/// 一个纹理段：同纹理 + 同相机的连续顶点区间（任一切换 = 段边界）
///
/// `key/view = None` 即纯色段（白纹理，encode 时解析到 [`Gpu::white`]）；
/// `mvp = None` 即 Auto 兜底段（encode 时按目标尺寸现算）。
pub(crate) struct Segment {
    pub key: Option<usize>,
    pub view: Option<Arc<wgpu::TextureView>>,
    pub mvp: Option<Mat4>,
    /// 段级混合/剔除（管线变体选择键——2026-11-27 per-call 参数化：
    /// draw_batch/draw_surface 的 blend/cull kwargs 落此，省全局状态）
    pub blend: SpriteBlend,
    pub cull: CullMode,
    /// 段级深度覆盖（None = 跟随通道深度；Some(false) = 关深度测试
    /// ——3D 场景里调试线恒压最前的通道）
    pub depth: Option<bool>,
    pub start: u32,
    pub end: u32,
}

/// 单拓扑顶点流（填充流 / 线流）
#[derive(Default)]
pub(crate) struct Stream {
    vertices: Vec<SpriteVertex>,
    segments: Vec<Segment>,
}

impl Stream {
    fn new() -> Self {
        Self {
            vertices: Vec::new(),
            segments: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.vertices.is_empty()
    }

    /// 顶点组入流（段边界 = 纹理切换 ∪ 相机切换；返回本组区间 [start, end)）
    fn push(
        &mut self,
        texture: Option<&Texture>,
        mvp: Option<Mat4>,
        blend: SpriteBlend,
        cull: CullMode,
        depth: Option<bool>,
        vs: impl IntoIterator<Item = SpriteVertex>,
    ) -> std::ops::Range<u32> {
        let vs: Vec<_> = vs.into_iter().collect();
        if vs.is_empty() {
            let end = self.vertices.len() as u32;
            return end..end;
        }

        let key = texture.map(Texture::cache_key);
        let need_new = match (self.segments.last(), &key, &mvp) {
            (None, _, _) => true,
            (Some(last), k, m) => {
                last.key != *k
                    || last.mvp != *m
                    || last.blend != blend
                    || last.cull != cull
                    || last.depth != depth
            }
        };
        let start = self.vertices.len() as u32;
        self.vertices.extend(vs);
        let end = self.vertices.len() as u32;
        if need_new {
            self.segments.push(Segment {
                key,
                view: texture.map(Texture::view),
                mvp,
                blend,
                cull,
                depth,
                start,
                end,
            });
        } else if let Some(last) = self.segments.last_mut() {
            last.end = end;
        }
        start..end
    }

    fn clear(&mut self) {
        self.vertices.clear();
        self.segments.clear();
    }

    fn vertex_bytes(&self) -> &[u8] {
        bytemuck::cast_slice(&self.vertices)
    }
}

/// 顶点组拓扑（基层接口的流选择 + 管线解释约定）
///
/// 流按拓扑分仓：Triangles 入填充流（三角形列表管线）、Lines 入线流
/// （线段列表管线）——同流内段边界只由纹理/相机切换决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchTopology {
    /// 三角列表：vertices 按 **3 个一组**解释（一顶点组 = N 个三角）
    Triangles,
    /// 线段列表：vertices 按 **2 个一组**解释
    Lines,
}

/// gfx 几何段：GPU 侧驻留的完整图元（顶点缓冲一次性上传，绘制零拷贝）
///
/// 段序恒在填充流 / 线流之后（三流不保 push 序——与既有两流同一取舍，
/// 见 [`Batch`] 文档）。`buf` 自带拓扑/剔除/深度/混合；本结构的
/// `depth` / `blend` 是段级覆盖（`draw_batch` 的 kwargs），`None` = 用
/// buf 自身的值。
pub(crate) struct GeoItem {
    pub buf: Arc<VertexBuf>,
    pub mvp: Option<Mat4>,
    pub depth: Option<bool>,
    pub blend: Option<SpriteBlend>,
    pub wireframe: bool,
}

/// 顶点批处理（pygame 词汇 draw::* 的执行体；base 风格公开面——
/// 契约 §六 标注 pub(crate)，因验收探针在 examples/ 独立 crate 需要
/// 公开面，P3 draw::* 仍在其上包 pygame 词汇，见 changelog 批次六）
///
/// **绘制状态机（渲染统一 draw 面）**：`set_mvp` 为会话级状态（Batch
/// 挂在目标上，状态跨 push 持续；会话开始由 RenderPass 重置）——后续
/// 全部 push 按 `cur_mvp`（段边界）分组。会话 model 变换已删除
/// （2026-11-28——set_transform 退役，per-call transform= py 侧烘焙）。
#[derive(Default)]
pub struct Batch {
    tris: Stream,
    lines: Stream,
    /// gfx 几何段（GPU 侧驻留；encode 尾部按序直绘，不经顶点展开）
    geos: Vec<GeoItem>,
    cur_mvp: Option<Mat4>,
    /// 段级深度覆盖（sticky；None = 跟随通道深度——3D 场景里
    /// gfxdraw.set_depth(f, False) 让调试线恒压最前）
    cur_depth: Option<bool>,
    /// one-shot 线框模式（true = 下一次 draw 渲染为三角网格边线）
    pub cur_wireframe: bool,
    /// one-shot 绘制色（gfxdraw 图元用；默认紫色，draw 后重置）
    pub cur_color: [f32; 4],
}

/// gfxdraw 图元默认色（调试紫——开发者忘 set_color 时一眼可辨）
pub const DEFAULT_DRAW_COLOR: [f32; 4] = [0.5, 0.0, 0.5, 1.0];

impl Batch {
    pub fn new() -> Self {
        Self {
            tris: Stream::new(),
            lines: Stream::new(),
            geos: Vec::new(),
            cur_mvp: None,
            cur_depth: None,
            cur_wireframe: false,
            cur_color: DEFAULT_DRAW_COLOR,
        }
    }

    // ── 绘制状态机（per-draw 相机/变换）────────────────────────────

    /// 会话级相机切换（后续 push 进新段；`None` = Auto 兜底——pack 时按
    /// 目标尺寸现算）
    pub fn set_mvp(&mut self, mvp: Option<Mat4>) {
        self.cur_mvp = mvp;
    }

    /// 回 Auto 兜底相机
    pub fn reset_mvp(&mut self) {
        self.cur_mvp = None;
    }

    /// 当前相机状态快照（fill 等"恒默认段"语义的保存/恢复口）
    pub fn mvp_snapshot(&self) -> Option<Mat4> {
        self.cur_mvp
    }

    /// 段级深度覆盖（sticky——后续 push 全带此覆盖；None = 回跟随通道）
    ///
    /// 3D 场景主屏深度恒开，线与网格同 pass 时会被网格挡住；`Some(false)`
    /// 让段走"恒通过 + 不写"的深度变体（`DepthMode::Always` +
    /// `depth_write(false)`）——深度附件仍在场（管线与 pass 兼容），但
    /// 不参与测试 = 画在已着色画面之上，调试线恒压最前。
    pub fn set_depth(&mut self, depth: Option<bool>) {
        self.cur_depth = depth;
    }

    /// 当前深度覆盖快照
    pub fn depth_snapshot(&self) -> Option<bool> {
        self.cur_depth
    }

    /// one-shot 线框模式（下一次 draw 渲染为三角网格边线——呈现原始
    /// 三角化的边，是什么形式就是什么形式）
    pub fn set_wireframe(&mut self, enabled: bool) {
        self.cur_wireframe = enabled;
    }

    /// one-shot 绘制色（下一次 gfxdraw 图元用此色；draw 后重置回紫色）
    pub fn set_color(&mut self, color: [f32; 4]) {
        self.cur_color = color;
    }

    /// 是否无待提交绘制
    pub fn is_empty(&self) -> bool {
        self.tris.is_empty() && self.lines.is_empty() && self.geos.is_empty()
    }

    /// 清空（present/flush 后由目标调用；**状态不清**——跨 pack 的绘制
    /// 状态机持续，会话开始由 RenderPass 显式重置）
    pub fn clear(&mut self) {
        self.tris.clear();
        self.lines.clear();
        self.geos.clear();
    }

    /// draw 消费收口：one-shot 状态复位（线框/色——物体级零泄漏）。
    /// camera **不在此清**（视角级语义：一个会话一个视角，多视角靠
    /// set_camera 分段）。
    fn end_draw(&mut self) {
        self.cur_wireframe = false;
        self.cur_color = DEFAULT_DRAW_COLOR;
    }

    // ── 基层接口：顶点组直入 ────────────────────────────────────────
    // quad/triangle/线段/几何 全部经此入流——上层只负责把图元展开成
    // 顶点组；纹理切段、相机切段、拓扑分仓、打包上屏由流统一处理。

    /// 顶点组直入（基层接口；顶点按 `cur_mvp` 分段）。
    ///
    /// - `topo`：Triangles = 每 **3** 顶点一三角（三角形列表管线）；
    ///   Lines = 每 **2** 顶点一线段。不对齐尾组会被管线丢弃——上层
    ///   展开时保证整组。
    /// - `texture`：None = 1×1 白纹理（纯色路径）。
    /// - 段边界：同流内纹理/相机/状态切换；返回本组流内区间。
    ///
    /// 本口沿用会话线框态（旧 draw 函数族）；统一绘制口走
    /// [`Batch::push_vertices_state`] 显式携带状态。
    pub fn push_vertices(
        &mut self,
        topo: BatchTopology,
        texture: Option<&Texture>,
        vertices: &[SpriteVertex],
    ) -> std::ops::Range<u32> {
        let wireframe = self.cur_wireframe;
        self.push_vertices_state(topo, texture, vertices, DrawState::default(), wireframe)
    }

    /// 显式状态的顶点入流（**段级记录**：混合/剔除随段走，提交不读全局）
    pub fn push_vertices_state(
        &mut self,
        topo: BatchTopology,
        texture: Option<&Texture>,
        vertices: &[SpriteVertex],
        state: DrawState,
        wireframe: bool,
    ) -> std::ops::Range<u32> {
        let mvp = self.cur_mvp;
        let depth = self.cur_depth;
        // 线框：三角形 → 三条边（6 顶点入线流）
        if wireframe && topo == BatchTopology::Triangles {
            let mut edges: Vec<SpriteVertex> = Vec::with_capacity(vertices.len() * 2);
            for tri in vertices.chunks(3) {
                if tri.len() == 3 {
                    edges.push(tri[0]); edges.push(tri[1]);
                    edges.push(tri[1]); edges.push(tri[2]);
                    edges.push(tri[2]); edges.push(tri[0]);
                }
            }
            return self.lines.push(texture, mvp, state.blend, state.cull, depth, edges);
        }
        match topo {
            BatchTopology::Triangles => self.tris.push(texture, mvp, state.blend, state.cull, depth, vertices.to_vec()),
            BatchTopology::Lines => self.lines.push(texture, mvp, state.blend, state.cull, depth, vertices.to_vec()),
        }
    }

    /// 矩形 quad（x/y/w/h，中心原点坐标系；全 uv）
    ///
    /// `texture = None` → 1×1 白纹理（纯色路径）
    pub fn push_quad(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        color: [f32; 4],
        texture: Option<&Texture>,
    ) {
        self.push_quad_uv(x, y, w, h, [0.0, 0.0, 1.0, 1.0], color, texture);
    }

    /// 背景填充 quad（**远平面 z_view=-1.0**——深度会话语义 2026-11-12
    /// 修 / 2026-11-20 纠偏）：fill 是"背景"而非普通图元——普通 quad 的
    /// z=0 在深度会话 = 深度 0.0（最近），全屏写满后 3D 内容（深度
    /// 0.1~0.98）Less/LessEqual 全拒 = 深度会话黑屏（gfx3d_demo 0/35
    /// 像素实证）。背景恒最远：RH 视空间前方恒负 z，far=1 正交映射下
    /// **z_view=-1.0 → NDC z=+1.0（最远）→ 深度 1.0**，后续 3D 全部通过
    /// （LessEqual 1.0）。普通会话无深度测试，z 值无感。
    /// ⚠️ 曾写 z=+1.0——RH directx 正交 z 映射 = -2·z_view-1（glam
    /// orthographic::<true,false,false>，near=0 far=1），+1.0 在相机
    /// **背后** → NDC z=-3 → 裁剪面剔除 = **fill 全部消失**（11-18 两段
    /// 式统一换 ortho 变体后显形；所有案例 fill 恒近黑故两日无人察觉
    /// ——BMP 像素真值取证实锤 2026-11-20）
    pub fn push_fill_quad(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        color: [f32; 4],
    ) {
        let v = |px: f32, py: f32| SpriteVertex {
            pos: [px, py, -1.0],
            uv: [0.5, 0.5],
            color,
        };
        let (x1, y1) = (x + w, y + h);
        self.push_vertices(
            BatchTopology::Triangles,
            None,
            &[
                v(x, y),
                v(x1, y),
                v(x1, y1),
                v(x, y),
                v(x1, y1),
                v(x, y1),
            ],
        );
    }

    /// 矩形 quad + 自定 uv 子区域（图集/字体地基）——基层展开糖：
    /// 两三角 (0,1,2)(0,2,3) 六顶点入 Triangles 流（剔除关闭，绕向不敏感）
    pub fn push_quad_uv(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        uv: [f32; 4],
        color: [f32; 4],
        texture: Option<&Texture>,
    ) {
        let v = |px: f32, py: f32, u: f32, t: f32| SpriteVertex {
            pos: [px, py, 0.0],
            uv: [u, 1.0 - t], // v 翻：y up 世界 BL 角配纹理底（调用方 uv = 旧 TL 序）
            color,
        };
        let (x1, y1) = (x + w, y + h);
        let [u0, v0, u1, v1] = uv;
        self.push_vertices(
            BatchTopology::Triangles,
            texture,
            &[
                v(x, y, u0, v0),
                v(x1, y, u1, v0),
                v(x1, y1, u1, v1),
                v(x, y, u0, v0),
                v(x1, y1, u1, v1),
                v(x, y1, u0, v1),
            ],
        );
        self.end_draw();
    }

    /// 任意四角 quad（2D 形态——仿射变形的执行原语；
    /// 角序 TL/TR/BR/BL，两三角 (0,1,2)(0,2,3)）——基层展开糖
    pub fn push_quad_corners(
        &mut self,
        corners: [[f32; 2]; 4],
        uvs: [[f32; 2]; 4],
        color: [f32; 4],
        texture: Option<&Texture>,
    ) {
        let corners3: [[f32; 3]; 4] = corners.map(|p| [p[0], p[1], 0.0]);
        self.push_quad_corners_3d(corners3, uvs, color, texture);
    }

    /// 任意四角 quad（**3D 形态**——角带 z；调用方自烘变换。角序
    /// TL/TR/BR/BL，两三角 (0,1,2)(0,2,3)）
    pub fn push_quad_corners_3d(
        &mut self,
        corners: [[f32; 3]; 4],
        uvs: [[f32; 2]; 4],
        color: [f32; 4],
        texture: Option<&Texture>,
    ) {
        let wireframe = self.cur_wireframe;
        self.push_quad_corners_3d_state(
            corners,
            uvs,
            color,
            texture,
            DrawState::default(),
            wireframe,
        );
    }

    /// 显式状态的任意四角 quad（draw_surface 统一口）
    pub fn push_quad_corners_3d_state(
        &mut self,
        corners: [[f32; 3]; 4],
        uvs: [[f32; 2]; 4],
        color: [f32; 4],
        texture: Option<&Texture>,
        state: DrawState,
        wireframe: bool,
    ) {
        let v = |p: [f32; 3], t: [f32; 2]| SpriteVertex {
            pos: p, // 不在这里烘——push_vertices 统一 bake（双烘 = 矩阵平方 = 镜像抵消/旋转加倍 bug）
            uv: [t[0], 1.0 - t[1]], // v 翻：y up 世界 BL 角配纹理底
            color,
        };
        let [c0, c1, c2, c3] = corners;
        let [u0, u1, u2, u3] = uvs;
        self.push_vertices_state(
            BatchTopology::Triangles,
            texture,
            &[
                v(c0, u0),
                v(c1, u1),
                v(c2, u2),
                v(c0, u0),
                v(c2, u2),
                v(c3, u3),
            ],
            state,
            wireframe,
        );
        self.end_draw();
    }

    /// base 图元几何入批（`shape2d` 家族产出；z 透传、颜色烘焙为调用色）
    ///
    /// **GLES 兼容（批次二十四）**：三角形以“退化四边形”入队——每三角形
    /// (a,b,c) 展开为 quad_corners [a,b,c,c]（第二三角 acc 退化零面积），
    /// 与 quad 同一条被实证的顶点路径；直接三角段在部分 GLES 驱动上
    /// 静默不显示（Android 真机实测，quad 路径正常）。
    pub fn push_geometry(
        &mut self,
        kind: GeometryKind,
        geometry: &Geometry,
        offset: [f32; 2],
        color: [f32; 4],
    ) {
        let wireframe = self.cur_wireframe;
        self.expand_geometry(kind, geometry, offset, color, DrawState::default(), wireframe);
        self.end_draw();
    }

    /// 展开共用体（push_geometry / push_stream 共用——GLES 退化四边形
    /// 序列 / 线流展开）。会话变换已删除（2026-11-28）——调用方自烘
    /// （单烘定约 2026-11-21 的历史教训保留：变换只在一处烘）
    fn expand_geometry(
        &mut self,
        kind: GeometryKind,
        geometry: &Geometry,
        offset: [f32; 2],
        color: [f32; 4],
        state: DrawState,
        wireframe: bool,
    ) {
        let v = |sv: &starfish_gfx::ShapeVertex| SpriteVertex {
            pos: [sv.pos[0] + offset[0], sv.pos[1] + offset[1], sv.pos[2]],
            // 白纹理全域白，uv 取值不影响纯色输出
            uv: [0.5, 0.5],
            color,
        };
        match kind {
            GeometryKind::Filled => {
                // 三角形 → 退化四边形序列（GLES 兼容——直接三角段曾在
                // 部分驱动上静默不显示，Android 真机实测；直三角直入待
                // 真机复验后可切 push_vertices(Triangles) 免退化顶点）
                let mut tris: Vec<[SpriteVertex; 3]> = Vec::new();
                if geometry.indices.is_empty() {
                    for t in geometry.vertices.chunks(3) {
                        if t.len() == 3 {
                            tris.push([v(&t[0]), v(&t[1]), v(&t[2])]);
                        }
                    }
                } else {
                    for idx in geometry.indices.chunks(3) {
                        if idx.len() == 3 {
                            // 越界防御（push 口收用户任意数据——索引越界
                            // 跳过该组，不 panic 崩解释器）
                            let n = geometry.vertices.len();
                            if (idx[0] as usize) < n
                                && (idx[1] as usize) < n
                                && (idx[2] as usize) < n
                            {
                                tris.push([
                                    v(&geometry.vertices[idx[0] as usize]),
                                    v(&geometry.vertices[idx[1] as usize]),
                                    v(&geometry.vertices[idx[2] as usize]),
                                ]);
                            }
                        }
                    }
                }
                for tri in &tris {
                    self.push_vertices_state(
                        BatchTopology::Triangles,
                        None,
                        &[
                            tri[0], tri[1], tri[2], // (a,b,c)
                            tri[0], tri[2], tri[2], // (a,c,c)=退化
                        ],
                        state,
                        wireframe,
                    );
                }
            }
            GeometryKind::Line => {
                let n = geometry.vertices.len();
                let verts: Vec<SpriteVertex> = if geometry.indices.is_empty() {
                    geometry.vertices.iter().map(|sv| v(sv)).collect()
                } else {
                    // 越界防御（同 Filled 分支——push 口用户数据不 panic）
                    geometry
                        .indices
                        .iter()
                        .filter(|&&i| (i as usize) < n)
                        .map(|&i| v(&geometry.vertices[i as usize]))
                        .collect()
                };
                self.push_vertices_state(BatchTopology::Lines, None, &verts, state, false);
            }
        }
    }

    /// 顶点位置流入批（gfxdraw push 主口的底层；**sticky 语义——不触发
    /// end_draw 状态重置**，color/model/wireframe/topology 跨 push 持续，
    /// 与 draw 函数族的 one-shot 分立）。
    ///
    /// points = 扁平 f32 `[x,y,z × N]`；indices = 索引（空切片 = 逐 3
    /// 一切三角 / 逐 2 一切线段）；topo 由会话状态传入（draw_test
    /// push 用例的断言通道）。
    pub fn push_stream(
        &mut self,
        topo: BatchTopology,
        points: &[f32],
        indices: &[u16],
        color: [f32; 4],
    ) {
        let wireframe = self.cur_wireframe;
        self.push_stream_state(topo, points, indices, color, DrawState::default(), wireframe);
        // sticky：不调 end_draw——状态跨 push 持续
    }

    /// 显式状态的 push 流（统一绘制口入口——线框也随调用走，不落回会话）
    pub fn push_stream_state(
        &mut self,
        topo: BatchTopology,
        points: &[f32],
        indices: &[u16],
        color: [f32; 4],
        state: DrawState,
        wireframe: bool,
    ) {
        // pos 流 → ShapeVertex（死色占位——push_geometry 同款：色由调用
        // 参数统一烘焙）
        let verts: Vec<starfish_gfx::ShapeVertex> = points
            .chunks_exact(3)
            .map(|p| starfish_gfx::ShapeVertex::new([p[0], p[1], p[2]], color))
            .collect();
        let geometry = Geometry::indexed(verts, indices.to_vec());
        let kind = match topo {
            BatchTopology::Triangles => GeometryKind::Filled,
            BatchTopology::Lines => GeometryKind::Line,
        };
        self.expand_geometry(kind, &geometry, [0.0, 0.0], color, state, wireframe);
        // 不调 end_draw——变换/色仍为会话态（与旧 push 语义一致）
    }

    /// gfx 几何直入（GPU 侧驻留图元——顶点零展开、多次绘制零拷贝）
    ///
    /// `blend` = 段级覆盖（`None` 用 buf 自身档位）；深度取会话态
    /// （[`Self::set_depth`]），`None` 时回落 buf 的 `depth`。
    /// 段序恒在填充/线流之后——三流的次序取舍见 [`Batch`] 文档。
    pub fn push_vertex_buf(
        &mut self,
        buf: Arc<VertexBuf>,
        blend: Option<SpriteBlend>,
        wireframe: bool,
    ) {
        self.geos.push(GeoItem {
            buf,
            mvp: self.cur_mvp,
            depth: self.cur_depth,
            blend,
            wireframe,
        });
    }

    /// 待提交 quad 数（诊断用；图元按 3 顶点折算）
    pub fn len(&self) -> usize {
        (self.tris.vertices.len() + self.lines.vertices.len()) / 6 + self.geos.len()
    }

    /// 首个顶点位置（测试观察绘制顺序用；空批 = None）
    #[cfg(test)]
    pub fn first_vertex_pos(&self) -> Option<[f32; 3]> {
        self.tris.vertices.first().map(|v| v.pos)
    }
}

// ── 提交（目标层调用；pub(crate) 面）─────────────────────────────

/// 编码上下文（目标层拼装；附件直用 starfish-render 类型——与
/// OverlayCtx 同轨，无中间转换层。`formats` 平行携带颜色格式供管线
/// 变体选取：附件本体无格式字段）
pub(crate) struct EncodeCtx<'a> {
    pub gpu: &'a Gpu,
    pub camera: &'a super::target::CameraRig,
    /// 段级自定义相机（set_camera）的呈现拟合：draw_stream 统一左乘，
    /// 与 Auto 兜底（pack 已把 fit 组合进 camera.mvp）同一 letterbox
    /// 映射。离屏 Surface / MRT 逻辑==物理 → 恒 identity
    pub fit: Mat4,
    /// 颜色附件（1 个 = 普通 pass；N 个 = MRT）
    pub colors: Vec<ColorAttachment>,
    /// 颜色附件格式（平行数组——管线选取用）
    pub formats: Vec<wgpu::TextureFormat>,
    pub depth: Option<DepthAttachment>,
    pub samples: u32,
    /// 裁剪矩形（scissor；`set_clip` 的执行形态）
    pub scissor: Option<[u32; 4]>,
    /// 白纹理 bind（纯色段直引 Gpu 本体字段；不经缓存表）
    pub white_bind: &'a BindGroup,
}

/// clip Rect → 合法 scissor（钳入目标界内；零面积 → None）
pub(crate) fn scissor_from(clip: crate::IRect, size: (u32, u32)) -> Option<[u32; 4]> {
    let x0 = clip[0].max(0) as u32;
    let y0 = clip[1].max(0) as u32;
    if x0 >= size.0 || y0 >= size.1 || clip[2] <= 0 || clip[3] <= 0 {
        return None;
    }
    let w = (clip[2] as u32).min(size.0 - x0);
    let h = (clip[3] as u32).min(size.1 - y0);
    Some([x0, y0, w, h])
}

/// 段相机 bind（一次性 uniform + bind——段数 = 纹理 × 相机组合，量小；
/// 与 "每 pack 一次性 buffer" 同款防覆盖定约，按段复制使各段命令引用
/// 各自独立数据）
fn seg_cam_bind(gpu: &Gpu, mvp: &Mat4) -> BindGroup {
    let cam_buf = Arc::new(gpu.device.create_buffer_init(
        &wgpu::util::BufferInitDescriptor {
            label: Some("pygame_camera_mvp_seg"),
            contents: bytemuck::bytes_of(&mvp.to_cols_array_2d()),
            usage: wgpu::BufferUsages::UNIFORM,
        },
    ));
    gpu.access
        .bind_group_builder()
        .uniform_raw(0, cam_buf, 64)
        .build(Some("pygame_camera_bind_seg"))
}

/// 批 → 命令缓冲（一条 render pass：填充流 + 线流）。空批返回 None。
///
/// 深度格式恒 Depth24Plus（base SurfaceSettings 默认同源）；
/// 颜色目标 >1 时切 MRT 管线（双输出着色器）。
pub(crate) fn encode(batch: &Batch, ctx: &mut EncodeCtx) -> Option<wgpu::CommandBuffer> {
    if batch.is_empty() {
        // 空批：无插入发生，待摘队列照清（防零绘制帧下挂起键堆积）
        ctx.gpu.drain_unbinds();
        return None;
    }

    // 纹理 bind group 预建（段级，按纹理指针缓存；纯色段 = 白纹理本体直引）
    for seg in batch.tris.segments.iter().chain(&batch.lines.segments) {
        if let (Some(key), Some(view)) = (&seg.key, &seg.view) {
            ctx.gpu.ensure_bind_view(*key, view.clone());
        }
    }

    let color_attachments: Vec<Option<ColorAttachment>> =
        ctx.colors.iter().map(|c| Some(c.clone())).collect();
    let depth_attachment = ctx.depth.clone();
    let color_refs: Vec<&Option<ColorAttachment>> = color_attachments.iter().collect();

    let mut encoder = ctx.gpu.access.create_command_encoder();
    let mut pass = encoder.begin_render_pass(
        "pygame_batch",
        &color_refs,
        depth_attachment,
        None,
        None,
        None,
    );

    // set_clip：裁剪矩形作用于整个 pass（面级状态；须在 draw 之前设置）
    if let Some([x, y, w, h]) = ctx.scissor {
        pass.set_scissor_rect(x, y, w, h);
    }
    if !batch.tris.is_empty() {
        draw_stream(&mut pass, &batch.tris, false, ctx);
    }
    if !batch.lines.is_empty() {
        draw_stream(&mut pass, &batch.lines, true, ctx);
    }
    // gfx 几何段（GPU 侧驻留图元）：第三顺位——不同流不保 push 序，
    // 与既有「三角流 → 线流」同一取舍。管线走 gfx 的变体缓存。
    for item in &batch.geos {
        draw_geo(&mut pass, item, ctx);
    }
    pass.end();
    // 帧内死纹理孤儿条目就地摘除（2026-11-08 泄漏三段）：encode 内
    // ensure_bind_view 的插入在本函数发生——Drop 入队的待摘键在此统一
    // 清（时序不变式：插入后必有同尾 drain，孤儿零存活；命令缓冲已
    // 引用全部 bind group，摘除不影响本帧呈现）。
    ctx.gpu.drain_unbinds();
    Some(encoder.finish())
}

/// gfx 几何段直绘：GPU 侧 mesh + gfx 的 `shape_pipeline`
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
    //   无附件            → Disabled（管线不声明深度目标）
    //   有附件 + 段级 false → Always（占位不参与，恒压最前）
    //   有附件 + 段级 true/None → Standard（跟随通道 = 3D 默认开深度）
    opts.depth = match (ctx.depth.is_some(), item.depth) {
        (false, _) => DepthMode::Disabled,
        (true, Some(false)) => DepthMode::Always,
        (true, Some(true) | None) => DepthMode::Standard,
    };
    // 面着色跟**最终**深度走（不是 buf 的固有 depth 字段——那只是缺省，
    // 段级覆盖不看它）：真 3D 三角填充才打光，2D/占位/线一律纯色
    opts.shading = if matches!(opts.depth, DepthMode::Standard | DepthMode::Reverse)
        && buf.topology == starfish_gfx::Topology::Triangles
    {
        starfish_gfx::Shading::Flat
    } else {
        starfish_gfx::Shading::None
    };
    let pipeline = starfish_gfx::shape_pipeline(&ctx.gpu.access, &cam, buf.mesh(), opts);
    if item.wireframe && buf.topology == starfish_gfx::Topology::Triangles {
        // 线框走独立 LineList 管线（顶点布局相同，仅拓扑不同；线不打光）
        let mut wopts = opts;
        wopts.topology = wgpu::PrimitiveTopology::LineList;
        wopts.shading = starfish_gfx::Shading::None;
        let wpipeline = starfish_gfx::shape_pipeline(&ctx.gpu.access, &cam, buf.mesh(), wopts);
        buf.draw_wire(pass, &ctx.gpu.access, &wpipeline, &cam);
    } else {
        buf.draw(pass, &pipeline, &cam);
    }
}

fn draw_stream(pass: &mut RenderPass, stream: &Stream, lines: bool, ctx: &EncodeCtx) {
    // 逐段管线变体选择（2026-11-27 per-call blend/cull 参数化——段级
    // 记录驱动；变体按需编译缓存命中 = 切换零重建）
    //
    // 深度 = 段级覆盖优先（`set_depth(Some(false))` 走无深度管线——
    // 3D 场景里调试线恒压最前），否则跟随通道深度（`ctx.depth`）。
    let seg_pipeline = |seg: &Segment, ctx: &EncodeCtx| -> Arc<starfish_render::pipeline::RenderPipeline> {
        // MRT 路径暂不参数化 blend/cull（罕见场景挂账）——恒全局态
        if ctx.colors.len() > 1 {
            ctx.gpu
                .material
                .pipeline_mrt(ctx.gpu, &ctx.camera.bind, &ctx.formats, ctx.samples, lines)
        } else {
            // 深度策略：通道有深度时才谈得上覆盖；`seg.depth = Some(false)`
            // 走"恒通过 + 不写"（深度附件在场但不参与 = 恒压最前）
            let depth = match (ctx.depth.is_some(), seg.depth) {
                (false, _) => None,
                (true, Some(false)) => Some(false),
                (true, _) => Some(true),
            };
            ctx.gpu.material.pipeline_with(
                ctx.gpu, &ctx.camera.bind, ctx.formats[0], ctx.samples, lines,
                depth, seg.blend, seg.cull,
            )
        }
    };
    // 顶点数据内联一次性 buffer：命令缓冲引用各自独立的数据，天然免疫
    // "同帧多次 pack 的 write_buffer 互相覆盖"（批次九实测坑）。
    // P3 优化位：append-only arena + slice 偏移（需 base RenderPass 支持）。
    let buf = Arc::new(
        ctx.gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("pygame_batch_vbo"),
                contents: stream.vertex_bytes(),
                usage: wgpu::BufferUsages::VERTEX,
            }),
    );
    pass.set_vertex_buffer(0, &buf);
    let binds = ctx.gpu.binds.borrow();
    for seg in &stream.segments {
        // 相机 bind 段级（渲染统一 draw 面）：None = Auto 兜底（pack 时
        // 按目标尺寸现算的 ctx.camera.mvp）；Some = 会话 set_camera——
        // 统一左乘呈现拟合收进画布子矩形（相机一律按逻辑画布构造，
        // Android 窗口化下与 Auto 同一 letterbox；桌面/离屏 fit 恒等）
        let mvp = match &seg.mvp {
            Some(custom) => ctx.fit * *custom,
            // 两段式统一（2026-11-18）：None 段相机 = 屏上相机
            // （world→画布基底）——与 Some 段同款左乘呈现拟合
            None => ctx.fit * ctx.camera.mvp,
        };
        // 逐段管线变体（2026-11-27 per-call blend/cull——段级记录驱动，
        // 变体按需编译缓存命中 = 切换零重建）
        let pipeline = seg_pipeline(seg, ctx);
        pass.set_pipeline(&pipeline);
        let seg_bind = seg_cam_bind(ctx.gpu, &mvp);
        // group0 = 相机（段级 MVP）；group1 = 纹理/白纹理
        pass.set_bind_group(0, &seg_bind);
        match (&seg.key, &seg.view) {
            (Some(key), _) => {
                if let Some(b) = binds.get(key) {
                    pass.set_bind_group(1, b);
                }
            }
            (None, _) => pass.set_bind_group(1, ctx.white_bind),
        }
        pass.draw(seg.start..seg.end, 0..1);
    }
}

#[cfg(test)]
mod batch_tests {
    use super::*;

    const WHITE: [f32; 4] = [1.0, 1.0, 1.0, 1.0];

    /// 手写 quad 顶点组（与 push_quad 同坐标同 UV，基层等价性对照组）
    fn quad_verts(x: f32, y: f32) -> [SpriteVertex; 6] {
        let vx = |px: f32, py: f32, u: f32, t: f32| SpriteVertex {
            pos: [px, py, 0.0],
            uv: [u, 1.0 - t], // v 翻后语义（与 push_quad 内翻一致）
            color: WHITE,
        };
        [
            vx(x, y, 0.0, 0.0),
            vx(x + 30.0, y, 1.0, 0.0),
            vx(x + 30.0, y + 40.0, 1.0, 1.0),
            vx(x, y, 0.0, 0.0),
            vx(x + 30.0, y + 40.0, 1.0, 1.0),
            vx(x, y + 40.0, 0.0, 1.0),
        ]
    }

    #[test]
    fn quad_family_equivalent_through_base() {
        // push_quad 与手写顶点组（同坐标）逐顶点一致——基层等价性
        let mut a = Batch::new();
        a.push_quad(10.0, 20.0, 30.0, 40.0, WHITE, None);
        let mut b = Batch::new();
        b.push_vertices(BatchTopology::Triangles, None, &quad_verts(10.0, 20.0));
        assert_eq!(a.tris.vertices.len(), b.tris.vertices.len());
        for (x, y) in a.tris.vertices.iter().zip(b.tris.vertices.iter()) {
            assert_eq!(x.pos, y.pos);
            assert_eq!(x.uv, y.uv);
            assert_eq!(x.color, y.color);
        }
        assert_eq!(a.tris.segments.len(), b.tris.segments.len());
    }

    #[test]
    fn topology_splits_streams() {
        let mut b = Batch::new();
        b.push_vertices(BatchTopology::Triangles, None, &quad_verts(0.0, 0.0));
        b.push_vertices(
            BatchTopology::Lines,
            None,
            &[
                SpriteVertex { pos: [0.0, 0.0, 0.0], uv: [0.0; 2], color: WHITE },
                SpriteVertex { pos: [1.0, 1.0, 0.0], uv: [0.0; 2], color: WHITE },
            ],
        );
        assert_eq!(b.tris.vertices.len(), 6);
        assert_eq!(b.lines.vertices.len(), 2);
    }

    #[test]
    fn same_texture_continues_segment() {
        let mut b = Batch::new();
        b.push_vertices(BatchTopology::Triangles, None, &quad_verts(0.0, 0.0));
        b.push_vertices(BatchTopology::Triangles, None, &quad_verts(50.0, 0.0));
        assert_eq!(b.tris.vertices.len(), 12);
        assert_eq!(b.tris.segments.len(), 1, "同纹理（None）续段不开新段");
    }

    #[test]
    fn empty_group_is_noop() {
        let mut b = Batch::new();
        let r = b.push_vertices(BatchTopology::Triangles, None, &[]);
        assert!(r.is_empty());
        assert!(b.is_empty());
        assert!(b.tris.segments.is_empty(), "空组不得产生空段");
    }

    #[test]
    fn push_geometry_lines_route_through_base() {
        // 线段几何经基层入线流（2 顶点一组；填充流保持空）
        let geo = starfish_gfx::geometry::shape2d::line(
            [0.0, 0.0].into(),
            [10.0, 10.0].into(),
            WHITE,
        );
        let expect = geo.vertices.len();
        let mut b = Batch::new();
        b.push_geometry(GeometryKind::Line, &geo, [0.0, 0.0], WHITE);
        assert_eq!(b.lines.vertices.len(), expect);
        assert!(b.tris.is_empty());
    }

    #[test]
    fn push_geometry_filled_degenerate_path_unchanged() {
        // 填充几何保持退化四边形实证路径（GLES 兼容）：每三角 6 顶点
        let tri = starfish_gfx::geometry::shape2d::circle(
            [100.0, 100.0].into(),
            30.0,
            3,
            WHITE,
        );
        let expect_tris = if tri.indices.is_empty() {
            tri.vertices.len() / 3
        } else {
            tri.indices.len() / 3
        };
        let mut b = Batch::new();
        b.push_geometry(GeometryKind::Filled, &tri, [0.0, 0.0], WHITE);
        assert_eq!(
            b.tris.vertices.len(),
            expect_tris * 6,
            "每三角退化展开为 6 顶点（零面积第二三角）"
        );
    }

    #[test]
    fn mvp_switch_splits_segment() {
        // 相机切换 = 段边界（渲染统一 draw 面）——同纹理不同 MVP 分两段
        let mut b = Batch::new();
        b.push_vertices(BatchTopology::Triangles, None, &quad_verts(0.0, 0.0));
        b.set_mvp(Some(Mat4::from_translation(glam::Vec3::ONE)));
        b.push_vertices(BatchTopology::Triangles, None, &quad_verts(50.0, 0.0));
        assert_eq!(b.tris.segments.len(), 2, "MVP 切换开新段");
        b.reset_mvp();
        b.push_vertices(BatchTopology::Triangles, None, &quad_verts(100.0, 0.0));
        assert_eq!(b.tris.segments.len(), 3, "回 Auto 又一段");
        // 同 MVP 续段
        b.push_vertices(BatchTopology::Triangles, None, &quad_verts(150.0, 0.0));
        assert_eq!(b.tris.segments.len(), 3, "同 MVP 同纹理续段");
    }

    #[test]
    fn push_quad_vertices_verbatim() {
        // 会话 model 变换已删除（2026-11-28——per-call transform= py 侧
        // 烘焙）——顶点原样入流，无隐藏矩阵
        let mut b = Batch::new();
        b.push_vertices(BatchTopology::Triangles, None, &quad_verts(0.0, 0.0));
        let first = b.tris.vertices.first().expect("顶点已入流");
        assert_eq!(first.pos, [0.0, 0.0, 0.0], "顶点原样（无 model 烘）");
    }

    #[test]
    fn one_shot_state_resets_per_draw() {
        // one-shot 线框/色：draw 消费后自动复位（零泄漏——第二个 draw
        // 忘 set 不复用上一个物体的状态）
        let mut b = Batch::new();
        b.set_wireframe(true);
        b.set_color([1.0, 0.0, 0.0, 1.0]);
        b.push_quad(0.0, 0.0, 10.0, 10.0, [1.0, 0.0, 0.0, 1.0], None);
        assert!(!b.cur_wireframe, "线框已消费复位");
        assert_eq!(b.cur_color, DEFAULT_DRAW_COLOR, "色已消费复位");
    }
}
