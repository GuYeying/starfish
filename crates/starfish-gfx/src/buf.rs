//! GPU 侧几何缓冲：把 [`Shape`] 一次上传成标准 `Mesh`，之后每次绘制零拷贝。
//!
//! 与 [`crate::shape_mesh`] 的分工：
//!
//! * `shape_mesh` 只建顶点/索引缓冲，拓扑、剔除、深度、混合全由调用方另管；
//! * [`VertexBuf`] 把「几何 + 这四件状态」封成一个可绘制单元——一个 buf
//!   就是一个完整的图元，绘制时只需 `draw(pass, pipeline, camera)`。
//!
//! `gen_*`（[`crate::prim`]）产出 CPU 的 `Shape`；第一次真正绘制前调用
//! [`VertexBuf::from_shape`] 落到显存，此后每帧只有 `set_mesh + draw_indexed`
//! ——不再有顶点展开，也不再重复上传。
//!
//! ```ignore
//! let shape = gfx::prim::circle(50.0, 48);
//! let buf = gfx::VertexBuf::from_shape(&access, &shape);
//!
//! // 每帧
//! let opts = buf.options(target.sample_count());
//! let pipeline = gfx::shape_pipeline(&access, &camera_bind, buf.mesh(), opts);
//! buf.draw(&mut pass, &pipeline, &camera_bind);
//! ```

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::Arc;

use wgpu::{BufferUsages, IndexFormat, PrimitiveTopology};

use starfish_render::bind_group::bind_group::BindGroup;
use starfish_render::mesh::mesh::Mesh;
use starfish_render::pipeline::{BlendMode, CullMode, DepthMode, RenderPipeline};
use starfish_render::render_pass::render_pass::RenderPass;
use starfish_render::render_resource_access::RenderResourceAccess;

use super::geometry::Geometry;
use super::pipeline::{shape_mesh, PipelineOptions, Shading};
use super::prim::{Cull, Shape, Topology};

/// 几何的 GPU 侧驻留（顶点 + 索引 + 图元状态）
///
/// 顶点布局与 [`crate::ShapeVertex`] 一致（32 字节 `pos3 + uv2 + color4`），
/// 与 `starfish-pygame` 的 `SpriteVertex` 逐位同构——同一个显存缓冲既能
/// 走 gfx 的 `shape.wgsl`，也能进 pygame 的批顶点语义。
pub struct VertexBuf {
    mesh: Mesh,
    /// 图元拓扑（决定管线：三角填充 / 线段）
    pub topology: Topology,
    /// 剔除约定（闭实体背剔）
    pub cull: Cull,
    /// 是否参与深度测试（`false` = 恒压最前，3D 场景里的调试层）
    pub depth: bool,
    /// 是否吃面法线光（3D 体 true、2D 与线 false；见 [`PipelineOptions::shading`]）
    pub shaded: bool,
    /// 混合档
    pub blend: BlendMode,
    vertex_count: u32,
    index_count: u32,
    /// 索引快照（u16；空 = 顺序流）。只为线框索引生成保留——几何很小，
    /// `Mesh` 本身不回读显存。
    index_snapshot: Vec<u16>,
    /// 线框索引（三角边去重后展平；首次线框绘制时建）
    wire: RefCell<Option<Arc<wgpu::Buffer>>>,
    /// 线框索引条数
    wire_count: RefCell<u32>,
}

impl VertexBuf {
    /// 从图元结果建（拓扑/剔除/面着色随 `Shape` 走）
    pub fn from_shape(access: &RenderResourceAccess, shape: &Shape) -> Self {
        let mut buf = Self::from_parts(access, &shape.geometry, shape.topology, shape.cull);
        buf.shaded = shape.shaded;
        buf
    }

    /// 从几何 + 显式拓扑/剔除建（自定义流的入口；不带面着色，要就自己开）
    pub fn from_parts(
        access: &RenderResourceAccess,
        geometry: &Geometry,
        topology: Topology,
        cull: Cull,
    ) -> Self {
        let mesh = shape_mesh(access, geometry);
        let vertex_count = geometry.vertices.len() as u32;
        let index_count = if geometry.indices.is_empty() {
            vertex_count
        } else {
            geometry.indices.len() as u32
        };
        Self {
            mesh,
            topology,
            cull,
            depth: false,
            shaded: false,
            blend: BlendMode::Alpha,
            vertex_count,
            index_count,
            index_snapshot: geometry.indices.clone(),
            wire: RefCell::new(None),
            wire_count: RefCell::new(0),
        }
    }

    /// 开/关深度测试（返回自身，链式）
    pub fn with_depth(mut self, depth: bool) -> Self {
        self.depth = depth;
        self
    }

    /// 开/关面法线光（返回自身，链式；只对三角拓扑生效）
    pub fn with_shaded(mut self, shaded: bool) -> Self {
        self.shaded = shaded;
        self
    }

    /// 改混合档（返回自身，链式）
    pub fn with_blend(mut self, blend: BlendMode) -> Self {
        self.blend = blend;
        self
    }

    /// 底层 mesh（`shape_pipeline` 需要它推顶点布局）
    pub fn mesh(&self) -> &Mesh {
        &self.mesh
    }

    /// 顶点数（上传时的版本，非实时查询）
    pub fn vertex_count(&self) -> u32 {
        self.vertex_count
    }

    /// 索引数（无索引几何 = 顶点数）
    pub fn index_count(&self) -> u32 {
        self.index_count
    }

    /// 本 buf 的管线状态（`sample_count` 由渲染目标给，其余取自 buf）
    pub fn options(&self, sample_count: u32) -> PipelineOptions {
        PipelineOptions {
            topology: match self.topology {
                Topology::Triangles => PrimitiveTopology::TriangleList,
                Topology::Lines => PrimitiveTopology::LineList,
            },
            depth: if self.depth {
                DepthMode::Standard
            } else {
                DepthMode::Disabled
            },
            sample_count: sample_count.max(1),
            blend: self.blend,
            cull: match self.cull {
                Cull::None => CullMode::None,
                Cull::Back => CullMode::Back,
            },
            // 面着色由**图元自己声明**（不是按深度猜——主屏恒带深度附件，
            // 按深度判会把 2D 也乘上光照、颜色变脏）。线没有面，恒不打光。
            shading: if self.shaded && self.topology == Topology::Triangles {
                Shading::Flat
            } else {
                Shading::None
            },
            no_color_write: false,
        }
    }

    /// 绘制（`pipeline` 须由 [`crate::shape_pipeline`] 按同一 `options` 取得）
    pub fn draw(&self, pass: &mut RenderPass, pipeline: &RenderPipeline, camera_bind: &BindGroup) {
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, camera_bind);
        pass.draw_mesh(&self.mesh);
    }

    /// 线框绘制（三角网格边线；首次调用生成去重边索引，之后零重建）
    ///
    /// `pipeline` 必须是 **LineList 拓扑**（顶点布局与本体一致，只是拓扑
    /// 不同——用 [`Self::options`] 改 `topology` 后另取一条即可）。
    /// 线拓扑的 buf 走本口与 [`Self::draw`] 等价（边就是线本身）。
    pub fn draw_wire(
        &self,
        pass: &mut RenderPass,
        access: &RenderResourceAccess,
        pipeline: &RenderPipeline,
        camera_bind: &BindGroup,
    ) {
        if self.topology == Topology::Lines {
            return self.draw(pass, pipeline, camera_bind);
        }
        self.ensure_wire(access);
        let wire = self.wire.borrow();
        let Some(buf) = wire.as_ref() else {
            return;
        };
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, camera_bind);
        pass.set_vertex_buffer(0, self.mesh.vertex_buffer());
        pass.set_index_buffer(buf.as_ref(), IndexFormat::Uint32);
        pass.draw_indexed(0..*self.wire_count.borrow(), 0, 0..1);
    }

    fn ensure_wire(&self, access: &RenderResourceAccess) {
        if self.wire.borrow().is_some() {
            return;
        }
        let indices = self.wire_indices();
        if indices.is_empty() {
            return;
        }
        let bytes: &[u8] = bytemuck::cast_slice(&indices);
        let buf = access.create_raw_buffer(
            Some("gfx_wire_index"),
            bytes.len() as u64,
            BufferUsages::INDEX | BufferUsages::COPY_DST,
        );
        access.write_buffer(&buf, 0, bytes);
        *self.wire_count.borrow_mut() = indices.len() as u32;
        *self.wire.borrow_mut() = Some(buf);
    }

    /// 三角边去重（每三角三条边，`(min, max)` 归一后进集合）
    fn wire_indices(&self) -> Vec<u32> {
        let tris: Vec<[u32; 3]> = if self.index_snapshot.is_empty() {
            (0..self.vertex_count / 3)
                .map(|i| [i * 3, i * 3 + 1, i * 3 + 2])
                .collect()
        } else {
            self.index_snapshot
                .chunks_exact(3)
                .map(|c| [c[0] as u32, c[1] as u32, c[2] as u32])
                .collect()
        };
        let mut set: HashSet<(u32, u32)> = HashSet::with_capacity(tris.len() * 3 / 2);
        for t in tris {
            for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
                set.insert(if a < b { (a, b) } else { (b, a) });
            }
        }
        let mut out: Vec<u32> = Vec::with_capacity(set.len() * 2);
        for (a, b) in set {
            out.push(a);
            out.push(b);
        }
        out
    }
}
