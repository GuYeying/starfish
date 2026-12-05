use wgpu::RenderPass as WgpuRenderPass;

use crate::{
    bind_group::bind_group::BindGroup,
    mesh::mesh::Mesh,
    pipeline::RenderPipeline,
};

use wgpu::Buffer;

pub struct RenderPass<'a> {
    inner: WgpuRenderPass<'a>,
}

impl<'a> RenderPass<'a> {
    pub(crate) fn new(inner: WgpuRenderPass<'a>) -> Self {
        Self {
            inner,
        }
    }

    // =========================
    // Pipeline
    // =========================
    pub fn set_pipeline(&mut self, pipeline: &RenderPipeline) {
        self.inner.set_pipeline(pipeline.pipeline());
    }

    // =========================
    // BindGroup
    // =========================
    pub fn set_bind_group(
        &mut self,
        index: u32,
        group: &BindGroup,
    ) {
        self.inner.set_bind_group(
            index,
            group.bind_group(),
            &[],
        );
    }


    pub fn set_bind_groups(
        &mut self,
        groups: &[(u32, &BindGroup)],
    ) {
        for (slot, g) in groups {
            self.set_bind_group(*slot, g);
        }
    }

    // =========================
    // Vertex / Index (底层能力)
    // =========================
    pub  fn set_vertex_buffer(&mut self, slot: u32, buffer: &Buffer) {
        self.inner.set_vertex_buffer(slot, buffer.slice(..));
    }

    pub fn set_index_buffer(&mut self, buffer: &Buffer, format: wgpu::IndexFormat) {
        self.inner.set_index_buffer(buffer.slice(..), format);
    }

    // =========================
    // Mesh（高级封装）
    // =========================
    pub fn set_mesh(&mut self, mesh: &Mesh) {
        self.inner.set_vertex_buffer(0, mesh.vertex_buffer().slice(..));

        if mesh.has_index_buffer() {
            self.inner.set_index_buffer(
                mesh.index_buffer().unwrap().slice(..),
                mesh.index_format().unwrap(),
            );
        }
    }

    pub fn draw_mesh(&mut self, mesh: &Mesh) {
        self.inner.set_vertex_buffer(0, mesh.vertex_buffer().slice(..));
        if mesh.has_index_buffer() {
            self.inner.set_index_buffer(
                mesh.index_buffer().unwrap().slice(..),
                mesh.index_format().unwrap());
            self.inner.draw_indexed(0..mesh.index_count(), 0, 0..1);
        } else {
            self.draw(
                0..mesh.vertex_count(),
                0..1,
            );
        }
    }


    pub fn draw_mesh_instanced(
        &mut self,
        mesh: &Mesh,
        instances: std::ops::Range<u32>,
    ) {
        self.set_mesh(mesh);

        if mesh.has_index_buffer() {
            self.draw_indexed(
                0..mesh.index_count(),
                0,
                instances,
            );
        } else {
            self.draw(
                0..mesh.vertex_count(),
                instances,
            );
        }
    }

    // =========================
    // Draw
    // =========================
    pub fn draw(
        &mut self,
        vertices: std::ops::Range<u32>,
        instances: std::ops::Range<u32>,
    ) {
        self.inner.draw(vertices, instances);
    }

    pub fn draw_indexed(
        &mut self,
        indices: std::ops::Range<u32>,
        base_vertex: i32,
        instances: std::ops::Range<u32>,
    ) {
        self.inner.draw_indexed(indices, base_vertex, instances);
    }

    // =========================
    // Indirect Draw（GPU Driven基础）
    // =========================
    pub fn draw_indirect(&mut self, buffer: &wgpu::Buffer, offset: u64) {
        self.inner.draw_indirect(buffer, offset);
    }

    pub fn draw_indexed_indirect(&mut self, buffer: &wgpu::Buffer, offset: u64) {
        self.inner.draw_indexed_indirect(buffer, offset);
    }

    // =========================
    // State（基础GPU状态）
    // =========================
    pub fn set_viewport(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        min_depth: f32,
        max_depth: f32,
    ) {
        self.inner.set_viewport(x, y, w, h, min_depth, max_depth);
    }

    pub fn set_scissor_rect(
        &mut self,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) {
        self.inner.set_scissor_rect(x, y, w, h);
    }

    pub fn set_stencil_reference(&mut self, value: u32) {
        self.inner.set_stencil_reference(value);
    }

    pub fn set_blend_constant(&mut self, color: wgpu::Color) {
        self.inner.set_blend_constant(color);
    }

    // =========================
    // Occlusion Query（遮挡查询）
    // =========================
    /// 开始一个遮挡查询槽位。
    ///
    /// 前提：通道创建时挂了 `occlusion_query_set`（`CommandEncoder::
    /// begin_render_pass` 的第五个参数），且 `query_index` 落在该 set 的
    /// `count` 之内——未挂或越界都是 wgpu 校验错误。
    ///
    /// 语义：**0 = 全遮，非 0 = 有采样通过**。具体数值后端相关——
    /// WebGPU 规范把它定义成 boolean，但原生后端不做归一化（DX12 实测
    /// 返回通过深度测试的采样计数，Vulkan / Metal 同为计数）。想拿比例
    /// 得自己除分辨率，且只在 native 上成立。
    pub fn begin_occlusion_query(&mut self, query_index: u32) {
        self.inner.begin_occlusion_query(query_index);
    }

    /// 结束当前遮挡查询。与 [`Self::begin_occlusion_query`] 成对，
    /// 不允许嵌套。
    pub fn end_occlusion_query(&mut self) {
        self.inner.end_occlusion_query();
    }

    // =========================
    // Debug
    // =========================
    pub fn push_debug_group(&mut self, label: &str) {
        self.inner.push_debug_group(label);
    }

    pub fn pop_debug_group(&mut self) {
        self.inner.pop_debug_group();
    }

    pub fn insert_debug_marker(&mut self, label: &str) {
        self.inner.insert_debug_marker(label);
    }



    pub fn into_inner(self)->wgpu::RenderPass<'a>{
        self.inner
    }

    pub fn inner(&self)->&wgpu::RenderPass<'a>{
        &self.inner
    }

    pub fn inner_mut(&mut self)->&mut wgpu::RenderPass<'a>{
        &mut self.inner
    }

    
    /// 结束渲染通道。
    ///
    /// **按值消费 `self` 是刻意设计**（为 Python 绑定的 with 语法预留
    /// `__exit__` 能力，设计意图见 `reference/pygame兼容层模块架构.md` §三）：
    /// move 语义使"通道恰好结束一次"成为类型级保证——结束后 pass 对象
    /// 已被消费，二次结束与结束后续用在类型上不可表达；Python 侧
    /// `with` 块的 `__exit__` 将直接调用本方法完成所有权交接。
    pub fn end(self){

    }

}

// ── 遮挡查询全链路单测（headless，无需窗口）──────────────────────
//
// 验的是"我们这层的封装是否真的把三个环节接上"：
// begin/end 透传 → resolve → read_query_results 读回。
// 不测具体遮挡几何（那是 GPU 的事），只测语义：画了的槽位 = 1，
// 空槽位 = 0。
#[cfg(all(test, not(target_arch = "wasm32")))]
mod occlusion_tests {
    use super::*;
    use crate::command_encoder::CommandEncoder;
    use crate::render_pass::attachments::ColorAttachment;
    use std::sync::Arc;

    const WGSL: &str = r#"
        @vertex
        fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
            var p = array<vec2<f32>, 3>(
                vec2<f32>(-1.0, -1.0),
                vec2<f32>( 3.0, -1.0),
                vec2<f32>(-1.0,  3.0),
            );
            return vec4<f32>(p[i], 0.0, 1.0);
        }
        @fragment
        fn fs() -> @location(0) vec4<f32> { return vec4<f32>(1.0); }
    "#;

    #[test]
    fn occlusion_query_roundtrip() {
        let instance = wgpu::Instance::new(
            wgpu::InstanceDescriptor::new_without_display_handle(),
        );
        let Ok(adapter) = pollster::block_on(
            instance.request_adapter(&wgpu::RequestAdapterOptions::default()),
        ) else {
            eprintln!("跳过：本机无可用 GPU 适配器");
            return;
        };
        let Ok((device, queue)) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("occlusion_test"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                experimental_features: wgpu::ExperimentalFeatures::disabled(),
                memory_hints: Default::default(),
                trace: wgpu::Trace::Off,
            },
        )) else {
            eprintln!("跳过：设备创建失败");
            return;
        };
        let device = Arc::new(device);
        let queue = Arc::new(queue);

        let access = crate::render_resource_access::RenderResourceAccess::new(
            device.clone(),
            queue.clone(),
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureFormat::Depth24Plus,
        );

        // 64×64 离屏目标
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("occ_target"),
            size: wgpu::Extent3d {
                width: 64,
                height: 64,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let target = Arc::new(tex.create_view(&Default::default()));

        // 最简管线：顶点索引生成全屏三角，无 bind group
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("occ_shader"),
            source: wgpu::ShaderSource::Wgsl(WGSL.into()),
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("occ_pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::TextureFormat::Rgba8Unorm.into())],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });

        let query_set = device.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("occ"),
            ty: wgpu::QueryType::Occlusion,
            count: 2,
        });
        let readback = access.create_query_readback(Some("occ"), 2);

        let attachment = ColorAttachment {
            view: target,
            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            store: wgpu::StoreOp::Store,
            resolve_target: None,
            depth_slice: None,
        };
        let attachments = [Some(attachment)];

        let mut encoder =
            CommandEncoder::new(device.create_command_encoder(&Default::default()));
        {
            let refs: Vec<&Option<ColorAttachment>> = attachments.iter().collect();
            let mut pass = encoder.begin_render_pass(
                "occ",
                &refs,
                None,
                None,
                Some(&query_set),
                None,
            );
            pass.inner_mut().set_pipeline(&pipeline);
            // 槽位 0：画满屏三角——必有采样通过 → 期望 1
            pass.begin_occlusion_query(0);
            pass.inner_mut().draw(0..3, 0..1);
            pass.end_occlusion_query();
            // 槽位 1：只开不画 → 期望 0
            pass.begin_occlusion_query(1);
            pass.end_occlusion_query();
            pass.end();
        }
        encoder.resolve_query_set(&query_set, 0..2, &readback.resolve, 0);
        queue.submit([encoder.finish()]);

        let values = access.read_query_results(&readback);
        // wgpu 文档写的是 "0 or 1 as a boolean"，但原生后端不做归一化：
        // DX12 实测返回通过深度测试的**采样计数**（这里是 64×64=4096），
        // Vulkan / Metal 同为计数。只有 WebGPU 规范才把它定义成 bool。
        // 所以接口只能承诺「0 = 全遮，非 0 = 有可见」。
        assert!(
            values[0] > 0,
            "槽位 0 画了满屏三角，应有采样通过，实得 {}",
            values[0]
        );
        assert_eq!(values[1], 0, "槽位 1 只开不画，必须为 0");
        assert_eq!(values.len(), 2);
    }
}