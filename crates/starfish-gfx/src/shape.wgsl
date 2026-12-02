// 几何形状着色器（填充/线段两管线共用，仅拓扑不同）
//
// 顶点布局与 pygame::render 的 sprite.wgsl 同构（pos3 + uv2 + color4，
// location 0/1/2）：同一份 ShapeVertex 数据两条管线都能吃。
// group0 = 相机（MVP，像素正交或世界 view-proj 均可）
// 纯色语义 = 「纹理取白 × 顶点色」；本管线无纹理，直接输出顶点色，
// uv 先占位（将来贴图形状不换布局）。

struct Camera {
    mvp: mat4x4<f32>,
};

@group(0) @binding(0) var<uniform> camera: Camera;

struct VertexInput {
    @location(0) pos: vec3f,
    @location(1) uv: vec2f,
    @location(2) color: vec4f,
};

struct VertexOutput {
    @builtin(position) position: vec4f,
    @location(0) color: vec4f,
};

@vertex
fn vs_main(in: VertexInput) -> VertexOutput {
    var out: VertexOutput;
    out.position = camera.mvp * vec4(in.pos, 1.0);
    out.color = in.color;
    return out;
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4f {
    return in.color;
}
