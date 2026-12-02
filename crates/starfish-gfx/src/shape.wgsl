// 几何形状着色器（填充/线段两管线共用，仅拓扑不同）
//
// 顶点布局与 pygame::render 的 sprite.wgsl 同构（pos3 + uv2 + color4，
// location 0/1/2）：同一份 ShapeVertex 数据两条管线都能吃。
// group0 = 相机（MVP，像素正交或世界 view-proj 均可）
//
// 两个片元入口：
// * `fs_main` —— 纯色直出（2D 与线段的缺省；color 就是 color）
// * `fs_lit`  —— 面法线明暗（3D 填充缺省）。顶点不带法线，用屏幕空间导数
//   求面法线（flat shading，每个三角一色阶）；双面取 |dot|，正好服务
//   单面板双面可见的约定。棱边因此自然显形，且顶点布局不变。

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
    // 插值后的裁剪空间坐标（供 fs_lit 重建视空间位置；纯色入口不用）
    @location(1) clip: vec4f,
};

@vertex
fn vs_main(in: VertexInput) -> VertexOutput {
    var out: VertexOutput;
    out.position = camera.mvp * vec4(in.pos, 1.0);
    out.color = in.color;
    out.clip = out.position;
    return out;
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4f {
    return in.color;
}

@fragment
fn fs_lit(in: VertexOutput) -> @location(0) vec4f {
    // 视空间位置：clip.xy 与 clip.w（= 视深度 -z）就够——横向只差一个
    // 常量缩放，不影响法线方向。直接对 NDC 求差分会失真：透视下 NDC 的
    // z 被压缩近两个数量级，法线会全部塌到 (0,0,1)、明暗消失（实测）。
    let p = vec3f(in.clip.x, in.clip.y, -in.clip.w);
    let c = cross(dpdx(p), dpdy(p));
    let len = length(c);
    // 退化三角（不足一像素）叉积近零，归一化会出 NaN：兜底为正对相机的面
    let n = select(vec3f(0.0, 0.0, 1.0), c / len, len > 1e-12);
    // 视空间固定主光（右上偏前），双面取绝对值 → 背向面也不黑透
    let l = normalize(vec3f(-0.35, 0.62, 0.70));
    let shade = 0.55 + 0.45 * abs(dot(n, l));
    return vec4f(in.color.rgb * shade, in.color.a);
}
