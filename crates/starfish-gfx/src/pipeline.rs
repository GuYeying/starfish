//! 形状渲染标准对象工厂
//!
//! 产出**标准渲染对象**（Mesh / BindGroup / RenderPipeline），
//! 绘制与 examples/02-04 完全同构。每个工厂都可绕过：
//! 顶点可自建（[`ShapeVertex`] + `mesh_builder`）、着色器可替换（[`SHAPE_WGSL`]）、
//! 管线可用 `render_pipeline_builder_2d/3d` 自装配。
//!
//! 管线状态走 [`PipelineOptions`]：拓扑 / 深度 / 采样数 / 混合 / 剔除
//! 五件一起决定变体，按「颜色格式 × 这五件」惰性缓存——同帧反复建
//! 只命中一次真实创建。

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use wgpu::{BufferUsages, PrimitiveTopology};

use starfish_render::bind_group::bind_group::BindGroup;
use starfish_render::mesh::mesh::Mesh;
use starfish_render::pipeline::{BlendMode, CullMode, RenderPipeline};
use starfish_render::render_resource_access::RenderResourceAccess;
use starfish_render::shader_module::shader_module::ShaderModule;

use super::ShapeVertex;
use super::geometry::Geometry;

/// 形状着色器源码（内嵌；填充与线段两管线共用）
pub const SHAPE_WGSL: &str = include_str!("shape.wgsl");

/// 形状着色器（vs_main / fs_main）
pub fn shader(access: &RenderResourceAccess) -> Arc<ShaderModule> {
    access
        .shader_module_builder(SHAPE_WGSL)
        .build(Some("shape_shader"))
}

/// 几何数据 → 标准 [`Mesh`]（带索引缓冲；顶点缓冲带 COPY_DST 支持实时更新）
///
/// 实时更新走标准写入：
/// `access.write_vertex_buffer(&mesh, geometry.vertices_bytes())` +
/// `access.write_index_buffer(&mesh, geometry.indices_bytes())`。
pub fn shape_mesh(access: &RenderResourceAccess, geometry: &Geometry) -> Mesh {
    let builder = access
        .mesh_builder(ShapeVertex::layout(), geometry.vertices_bytes().to_vec())
        .with_vertex_usages(BufferUsages::VERTEX | BufferUsages::COPY_DST);
    if geometry.indices.is_empty() {
        builder.build(None, None)
    } else {
        builder
            .with_short_indices(geometry.indices.clone())
            .build(None, None)
    }
}

/// 管线状态五件（不复用 pygame 的 DrawState——gfx 不依赖 pygame）
#[derive(Clone, Copy, Debug)]
pub struct PipelineOptions {
    pub topology: PrimitiveTopology,
    pub depth: bool,
    pub sample_count: u32,
    pub blend: BlendMode,
    pub cull: CullMode,
}

impl PipelineOptions {
    fn base(topology: PrimitiveTopology, depth: bool, sample_count: u32) -> Self {
        Self {
            topology,
            depth,
            sample_count: sample_count.max(1),
            // 缺省 = 2D 的直觉值：alpha 混合、不剔除
            blend: BlendMode::Alpha,
            cull: CullMode::None,
        }
    }

    /// 2D 三角填充：像素正交、无深度、alpha、不剔除
    pub fn fill_2d(sample_count: u32) -> Self {
        Self::base(PrimitiveTopology::TriangleList, false, sample_count)
    }

    /// 3D 三角填充：世界坐标、开深度、alpha、不剔除
    pub fn fill_3d(sample_count: u32) -> Self {
        Self::base(PrimitiveTopology::TriangleList, true, sample_count)
    }

    /// 2D 线段：LineList 1px
    pub fn lines_2d(sample_count: u32) -> Self {
        Self::base(PrimitiveTopology::LineList, false, sample_count)
    }

    /// 3D 线段：LineList 1px，深度开启
    pub fn lines_3d(sample_count: u32) -> Self {
        Self::base(PrimitiveTopology::LineList, true, sample_count)
    }

    /// 改混合档（Alpha 缺省；NoBlend / Additive / Multiply / Custom）
    pub fn with_blend(mut self, blend: BlendMode) -> Self {
        self.blend = blend;
        self
    }

    /// 改剔除（闭实体背剔用 [`CullMode::Back`]）
    pub fn with_cull(mut self, cull: CullMode) -> Self {
        self.cull = cull;
        self
    }
}

/// 管线变体键（颜色格式 × 拓扑 × 深度 × 采样数 × 混合 × 剔除）
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct VariantKey {
    format: wgpu::TextureFormat,
    /// 0 = TriangleList，1 = LineList
    topology: u8,
    depth: bool,
    sample_count: u32,
    blend: BlendMode,
    cull: CullMode,
}

thread_local! {
    /// 变体缓存。只服务 [`ShapeVertex`] 布局的 mesh——自建布局请直接用
    /// `render_pipeline_builder_2d/3d` 自装配。
    static VARIANTS: RefCell<HashMap<VariantKey, Arc<RenderPipeline>>> =
        RefCell::new(HashMap::new());
}

/// 按状态五件取（或建）一条管线。
///
/// `camera_bind` 提供 group0 布局（64B MVP uniform）；同一 access 下
/// 不同 bind group 只要布局相同即可共用缓存命中。
pub fn shape_pipeline(
    access: &RenderResourceAccess,
    camera_bind: &BindGroup,
    mesh: &Mesh,
    opts: PipelineOptions,
) -> Arc<RenderPipeline> {
    let key = VariantKey {
        format: access.color_format(),
        topology: if opts.topology == PrimitiveTopology::LineList {
            1
        } else {
            0
        },
        depth: opts.depth,
        sample_count: opts.sample_count.max(1),
        blend: opts.blend,
        cull: opts.cull,
    };
    if let Some(hit) = VARIANTS.with(|c| c.borrow().get(&key).cloned()) {
        return hit;
    }
    // 未命中才建 shader + 管线（键含全部状态，label 仅首次生效）
    let shader = shader(access);
    let builder = if opts.depth {
        access.render_pipeline_builder_3d(&shader)
    } else {
        access.render_pipeline_builder_2d(&shader)
    };
    let pipeline = builder
        .topology(opts.topology)
        .blend(opts.blend)
        .cull(opts.cull)
        .sample_count(key.sample_count)
        .build(&[camera_bind], mesh, Some("gfx_shape"));
    VARIANTS.with(|c| c.borrow_mut().insert(key, pipeline.clone()));
    pipeline
}

/// 形状填充管线（2D：像素正交；Alpha 混合；深度关闭）
pub fn fill_pipeline_2d(
    access: &RenderResourceAccess,
    camera_bind: &BindGroup,
    mesh: &Mesh,
    sample_count: u32,
) -> Arc<RenderPipeline> {
    shape_pipeline(access, camera_bind, mesh, PipelineOptions::fill_2d(sample_count))
}

/// 形状填充管线（3D：世界坐标；深度测试开启，可被场景遮挡）
pub fn fill_pipeline_3d(
    access: &RenderResourceAccess,
    camera_bind: &BindGroup,
    mesh: &Mesh,
    sample_count: u32,
) -> Arc<RenderPipeline> {
    shape_pipeline(access, camera_bind, mesh, PipelineOptions::fill_3d(sample_count))
}

/// 线段管线（2D：LineList，1px；用于描边/调试线）
pub fn line_pipeline_2d(
    access: &RenderResourceAccess,
    camera_bind: &BindGroup,
    mesh: &Mesh,
    sample_count: u32,
) -> Arc<RenderPipeline> {
    shape_pipeline(access, camera_bind, mesh, PipelineOptions::lines_2d(sample_count))
}

/// 线段管线（3D：LineList，1px；深度测试开启）
pub fn line_pipeline_3d(
    access: &RenderResourceAccess,
    camera_bind: &BindGroup,
    mesh: &Mesh,
    sample_count: u32,
) -> Arc<RenderPipeline> {
    shape_pipeline(access, camera_bind, mesh, PipelineOptions::lines_3d(sample_count))
}
