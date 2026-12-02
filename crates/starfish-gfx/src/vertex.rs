//! 几何顶点：pos3 + uv2 + color4（与 pygame::render 的 `SpriteVertex` 同布局）
//!
//! 32 字节三属性，location 0/1/2——与 `sprite.wgsl` 的顶点接口逐位对齐：
//! 同一份顶点数据既能进 gfx 的纯色管线，也能进 pygame 的精灵管线。
//! 纯色图元 uv 取 (0.5, 0.5)（白纹理全域等价，uv 不参与输出）。

use wgpu::VertexFormat;

/// 几何顶点（与 `shape.wgsl` / `sprite.wgsl` 顶点布局对应）
///
/// 公开类型：开发者可绕过形状生成器直接构造自定义几何。
#[derive(Clone, Copy, Debug, bytemuck::Zeroable, bytemuck::Pod)]
#[repr(C)]
pub struct ShapeVertex {
    pub pos: [f32; 3],
    pub uv: [f32; 2],
    pub color: [f32; 4],
}

impl ShapeVertex {
    /// 纯色顶点（uv 置 (0.5, 0.5)——纯色路径不读 uv）
    pub const fn new(pos: [f32; 3], color: [f32; 4]) -> Self {
        Self {
            pos,
            uv: [0.5, 0.5],
            color,
        }
    }

    /// 带 uv 的顶点（将来贴图形状走这条）
    pub const fn with_uv(pos: [f32; 3], uv: [f32; 2], color: [f32; 4]) -> Self {
        Self { pos, uv, color }
    }

    /// 顶点布局（`resouce.mesh_builder` 用；三属性 = 32 字节）
    pub fn layout() -> Vec<VertexFormat> {
        vec![
            VertexFormat::Float32x3,
            VertexFormat::Float32x2,
            VertexFormat::Float32x4,
        ]
    }

    /// 顶点字节大小（32）
    pub const fn size() -> usize {
        std::mem::size_of::<Self>()
    }
}
