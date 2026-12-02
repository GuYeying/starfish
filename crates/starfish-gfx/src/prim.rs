//! 图元生成器：`pygame.gfxdraw.gen_*` 语义的 Rust 落位
//!
//! 与 [`crate::geometry::shape2d`] / [`crate::geometry::shape3d`] 的分工：
//! geometry 是"给中心 / 颜色 / 分段的纯几何"，本模块是**图元语义层**——
//! 原点居中、白色、默认密度，拓扑与剔除约定随结果一起返回。
//!
//! 绑定层（pygamest）只做 Python 收参与类型转换：`gen_circle(r, 48)` 一行
//! 调 [`circle`]，不再自己拼中心点、默认段数和拓扑标记。

use glam::{Vec2, Vec3};

use crate::geometry::{Geometry, shape2d, shape3d};

/// 图元拓扑（消费方按此选管线：三角填充 / 线段）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Topology {
    /// 三角列表（填充族）
    Triangles,
    /// 线段列表（线族，1px）
    Lines,
}

/// 剔除约定（闭实体 = Back，开薄面与 2D = None）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cull {
    None,
    Back,
}

/// 图元生成结果：几何 + 拓扑 + 剔除 + 面着色，约定随数据走（调用方无需记忆）
#[derive(Debug, Clone)]
pub struct Shape {
    pub geometry: Geometry,
    pub topology: Topology,
    pub cull: Cull,
    /// 画的时候是否吃面法线光（2D 平面恒 false——纯色语义；3D 体 true）
    pub shaded: bool,
}

impl Shape {
    /// 2D 填充（三角拓扑，不剔除，**纯色**）
    fn filled(g: Geometry) -> Self {
        Self {
            geometry: g,
            topology: Topology::Triangles,
            cull: Cull::None,
            shaded: false,
        }
    }

    /// 3D 单面板（三角拓扑，不剔除，打光——朝向决定亮度，双面可见）
    fn sheet(g: Geometry) -> Self {
        Self {
            geometry: g,
            topology: Topology::Triangles,
            cull: Cull::None,
            shaded: true,
        }
    }

    /// 线族（线段拓扑，不剔除；线没有面，恒不打光）
    fn lines(g: Geometry) -> Self {
        Self {
            geometry: g,
            topology: Topology::Lines,
            cull: Cull::None,
            shaded: false,
        }
    }

    /// 闭实体填充（三角拓扑，背剔——绕序外向，打光）
    fn solid(g: Geometry) -> Self {
        Self {
            geometry: g,
            topology: Topology::Triangles,
            cull: Cull::Back,
            shaded: true,
        }
    }
}

/// 图元基色（纯色路径——颜色由绘制方统一给，这里只是占位）
const WHITE: [f32; 4] = [1.0; 4];

// ── 2D ──────────────────────────────────────────────────────────

/// 填充圆（原点中心，扇形三角化；`segments` 最小 3）
pub fn circle(radius: f32, segments: u32) -> Shape {
    Shape::filled(shape2d::circle(Vec2::ZERO, radius, segments.max(3), WHITE))
}

/// 圆轮廓（原点中心，LineList；`segments` 最小 3）
pub fn circle_outline(radius: f32, segments: u32) -> Shape {
    Shape::lines(shape2d::circle_outline(
        Vec2::ZERO,
        radius,
        segments.max(3),
        WHITE,
    ))
}

/// 填充矩形（原点中心，`w × h`）
pub fn rect(w: f32, h: f32) -> Shape {
    let (hw, hh) = (w * 0.5, h * 0.5);
    Shape::filled(shape2d::rect(
        glam::vec2(-hw, -hh),
        glam::vec2(hw, hh),
        WHITE,
    ))
}

/// 矩形轮廓（原点中心，LineList）
pub fn rect_outline(w: f32, h: f32) -> Shape {
    let (hw, hh) = (w * 0.5, h * 0.5);
    Shape::lines(shape2d::rect_outline(
        glam::vec2(-hw, -hh),
        glam::vec2(hw, hh),
        WHITE,
    ))
}

/// 填充椭圆（原点中心，`rx × ry` 半轴）
pub fn ellipse(rx: f32, ry: f32, segments: u32) -> Shape {
    Shape::filled(shape2d::ellipse(
        Vec2::ZERO,
        glam::vec2(rx, ry),
        segments.max(3),
        WHITE,
    ))
}

/// 填充多边形（点即局部坐标，耳切三角化，凹多边形支持）
pub fn polygon(points: &[Vec2]) -> Shape {
    Shape::filled(shape2d::polygon(points, WHITE))
}

/// 多边形轮廓（闭合折线，LineList）
pub fn polygon_outline(points: &[Vec2]) -> Shape {
    Shape::lines(shape2d::polyline(points, true, WHITE))
}

/// 线段（端点即局部坐标，LineList）
pub fn line(x1: f32, y1: f32, x2: f32, y2: f32) -> Shape {
    Shape::lines(shape2d::line(
        glam::vec2(x1, y1),
        glam::vec2(x2, y2),
        WHITE,
    ))
}

/// 圆弧线（原点中心，度数制，0° = +x 逆时针）
///
/// `segments = 0` 走自适应密度：每 ~10° 一段，钳 4..256。
pub fn arc(radius: f32, start_deg: f32, stop_deg: f32, segments: u32) -> Shape {
    let seg = if segments == 0 {
        ((stop_deg - start_deg).abs() / 10.0).ceil().clamp(4.0, 256.0) as u32
    } else {
        segments
    };
    Shape::lines(shape2d::arc(
        Vec2::ZERO,
        radius,
        start_deg,
        stop_deg,
        seg.max(1),
        WHITE,
    ))
}

// ── 3D ──────────────────────────────────────────────────────────

/// 立方体（原点中心，边长 `size`，6 面三角化；背剔）
pub fn cube(size: f32) -> Shape {
    let h = size * 0.5;
    Shape::solid(shape3d::cube(
        glam::vec3(-h, -h, -h),
        glam::vec3(h, h, h),
        WHITE,
    ))
}

/// 球（原点中心，经纬分段；背剔）
pub fn sphere(radius: f32, segments_u: u32, segments_v: u32) -> Shape {
    Shape::solid(shape3d::sphere(
        Vec3::ZERO,
        radius,
        segments_u,
        segments_v,
        WHITE,
    ))
}

/// 任意朝向平面片（center + right/up 基，尺寸沿基向量；不剔除）
pub fn plane(center: Vec3, right: Vec3, up: Vec3, size: Vec2) -> Shape {
    Shape::sheet(shape3d::plane(center, right, up, size, WHITE))
}

/// 轴对齐盒（对角两点；背剔）
pub fn box3(min: Vec3, max: Vec3) -> Shape {
    Shape::solid(shape3d::cube(min, max, WHITE))
}

/// 3D 多边形板（共面点列，Newell 法基三角化；不剔除）
pub fn polygon3d(points: &[Vec3]) -> Shape {
    Shape::sheet(shape3d::polygon_3d(points, WHITE))
}

/// 圆柱（原点 = 柱高中点，沿 +y 挤出；背剔）
pub fn cylinder(radius: f32, height: f32, segments: u32) -> Shape {
    Shape::solid(shape3d::cylinder(
        glam::vec3(0.0, -height * 0.5, 0.0),
        radius,
        height,
        segments,
        WHITE,
    ))
}

/// 圆锥（原点 = 柱高中点，沿 +y 收尖；背剔）
pub fn cone(radius: f32, height: f32, segments: u32) -> Shape {
    Shape::solid(shape3d::cone(
        glam::vec3(0.0, -height * 0.5, 0.0),
        radius,
        height,
        segments,
        WHITE,
    ))
}
