//! 形状渲染标准对象工厂
//!
//! 产出**标准渲染对象**（Mesh / BindGroup / RenderPipeline），
//! 绘制与 examples/02-04 完全同构。每个工厂都可绕过：
//! 顶点可自建（[`ShapeVertex`] + `mesh_builder`）、着色器可替换（[`SHAPE_WGSL`]）、
//! 管线可用 `render_pipeline_builder_2d/3d` 自装配。
//!
//! 管线状态走 [`PipelineOptions`]：拓扑 / 深度 / 采样数 / 混合 / 剔除 /
//! 面着色六件一起决定变体，按「颜色格式 × 这六件」惰性缓存——同帧反复建
//! 只命中一次真实创建。

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use wgpu::{BufferUsages, PrimitiveTopology};

use starfish_render::bind_group::bind_group::BindGroup;
use starfish_render::mesh::mesh::Mesh;
use starfish_render::pipeline::{BlendMode, CullMode, DepthMode, RenderPipeline};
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

/// 面着色档（选片元入口；顶点布局与数据都不变）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Shading {
    /// 纯色直出——`color` 就是最终像素色（2D 与线段的缺省）
    None,
    /// 面法线明暗——按三角朝向给固定主光的兰伯特亮度（3D 填充缺省）。
    /// 顶点不带法线，法线由片元在 NDC 上差分求得，因此是 **flat**：
    /// 每个三角一色阶，棱边自然显形。
    Flat,
}

/// 管线状态六件（不复用 pygame 的 DrawState——gfx 不依赖 pygame）
#[derive(Clone, Copy, Debug)]
pub struct PipelineOptions {
    pub topology: PrimitiveTopology,
    /// 深度模式：
    ///
    /// * [`DepthMode::Disabled`]（2D 缺省）——管线不声明深度目标，只能进
    ///   **无深度附件**的 pass；
    /// * [`DepthMode::Always`]——深度附件在场但不参与（compare=Always、
    ///   不写），2D 图元进 3D 场景 pass 的正确形态；
    /// * [`DepthMode::Standard`]（3D 缺省）——正常深度测试。
    ///
    /// 选错档会被 wgpu 校验拒（附件格式不匹配）——pass 有没有深度附件
    /// 由调用方按目标声明。
    pub depth: DepthMode,
    pub sample_count: u32,
    pub blend: BlendMode,
    pub cull: CullMode,
    /// 面着色（2D 与线段缺省 [`Shading::None`]，3D 填充缺省 [`Shading::Flat`]）
    pub shading: Shading,
    /// 不写颜色（`ColorWrites::EMPTY`）：深度照测、片元照跑，但一个颜色
    /// 通道都不落盘。遮挡探针用——探针的包围盒必须参与深度测试又绝不能
    /// 在画面上留痕（`StoreOp::Discard` 是错的：D3D12 的 render-pass
    /// discard 会把**整个**目标内容置为未定义，之前画的东西一起丢）。
    pub no_color_write: bool,
}

impl PipelineOptions {
    fn base(topology: PrimitiveTopology, depth: DepthMode, sample_count: u32) -> Self {
        Self {
            topology,
            depth,
            sample_count: sample_count.max(1),
            // 缺省 = 2D 的直觉值：alpha 混合、不剔除、纯色
            blend: BlendMode::Alpha,
            cull: CullMode::None,
            shading: Shading::None,
            no_color_write: false,
        }
    }

    /// 2D 三角填充：像素正交、不声明深度、alpha、不剔除、纯色
    pub fn fill_2d(sample_count: u32) -> Self {
        Self::base(
            PrimitiveTopology::TriangleList,
            DepthMode::Disabled,
            sample_count,
        )
    }

    /// 3D 三角填充：世界坐标、标准深度、alpha、不剔除、面法线明暗
    pub fn fill_3d(sample_count: u32) -> Self {
        let mut opts = Self::base(
            PrimitiveTopology::TriangleList,
            DepthMode::Standard,
            sample_count,
        );
        opts.shading = Shading::Flat;
        opts
    }

    /// 2D 线段：LineList 1px、不声明深度
    pub fn lines_2d(sample_count: u32) -> Self {
        Self::base(PrimitiveTopology::LineList, DepthMode::Disabled, sample_count)
    }

    /// 3D 线段：LineList 1px、标准深度
    pub fn lines_3d(sample_count: u32) -> Self {
        Self::base(PrimitiveTopology::LineList, DepthMode::Standard, sample_count)
    }

    /// 改深度模式（2D 图元进带深度附件的 pass 用 [`DepthMode::Always`]）
    pub fn with_depth_mode(mut self, depth: DepthMode) -> Self {
        self.depth = depth;
        self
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

    /// 改面着色（[`Shading::Flat`] 开明暗，[`Shading::None`] 纯色）
    pub fn with_shading(mut self, shading: Shading) -> Self {
        self.shading = shading;
        self
    }

    /// 不写颜色（遮挡探针的深灰形态——见 [`Self::no_color_write`]）
    pub fn with_no_color_write(mut self, on: bool) -> Self {
        self.no_color_write = on;
        self
    }
}

/// 管线变体键（颜色格式 × 拓扑 × 深度 × 采样数 × 混合 × 剔除 × 面着色）
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct VariantKey {
    format: wgpu::TextureFormat,
    /// 0 = TriangleList，1 = LineList
    topology: u8,
    depth: DepthMode,
    sample_count: u32,
    blend: BlendMode,
    cull: CullMode,
    shading: Shading,
    no_color_write: bool,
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
        shading: opts.shading,
        no_color_write: opts.no_color_write,
    };
    if let Some(hit) = VARIANTS.with(|c| c.borrow().get(&key).cloned()) {
        return hit;
    }
    // 未命中才建 shader + 管线（键含全部状态，label 仅首次生效）
    // 统一 2D 基底（cull/blend/拓扑都被下面覆盖）再按档设深度三件：
    // Disabled = 无深度目标；Always = 有目标但不测不写；Standard = 正常测试
    let shader = shader(access);
    let writes_depth = matches!(opts.depth, DepthMode::Standard | DepthMode::Reverse);
    let fragment_entry = match opts.shading {
        Shading::None => "fs_main",
        Shading::Flat => "fs_lit",
    };
    let pipeline = {
        let mut builder = access
            .render_pipeline_builder_2d(&shader)
            .depth_mode(opts.depth)
            .depth_write(writes_depth)
            .topology(opts.topology)
            .blend(opts.blend)
            .cull(opts.cull)
            .fragment_entry(fragment_entry.to_string())
            .sample_count(key.sample_count);
        if opts.no_color_write {
            // 深度专用形态：颜色目标挂上（满足 pass 校验）但写掩码全关
            builder.color_targets(&vec![Some(wgpu::ColorTargetState {
                format: access.color_format(),
                blend: None,
                write_mask: wgpu::ColorWrites::empty(),
            })]);
        }
        builder.build(&[camera_bind], mesh, Some("gfx_shape"))
    };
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
