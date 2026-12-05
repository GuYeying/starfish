use std::sync::Arc;
use wgpu::{Sampler, SamplerBorderColor, TextureFormat};
use wgpu::SamplerDescriptor as WgpuSamplerDescriptor;
use starfish_std::error::Error;
use crate::bind_group::builder::BindGroupBuilder;
use crate::bind_group::storage_buffer::StorageBuffer;
use crate::bind_group::struct_layout::StructLayout;
use crate::bind_group::uniform_buffer::UniformBuffer;
use crate::command_encoder::CommandEncoder;
use crate::mesh::builder::MeshBuilder;
use crate::mesh::mesh::Mesh;
use crate::pipeline::{ComputePipelineBuilder, RenderPipelineBuilder};
use crate::sampler_desc::SamplerDescriptor;
use crate::shader_module::builder::ShaderModuleBuilder;
use crate::shader_module::shader_module::ShaderModule;
use crate::resources::image::{Image, ImageData};
use super::texture::{Texture,TextureDescriptor};



pub struct RenderResourceAccess{
    device: Arc<wgpu::Device>,                // GPU逻辑设备（核心）
    queue: Arc<wgpu::Queue>,                  // GPU命令队列
    default_color_format:TextureFormat,
    default_depth_format:TextureFormat,
}

/// 查询结果回读对（wgpu 30 的拆段形态）
///
/// `MAP_READ` 不能与 `QUERY_RESOLVE` 共存于同一个 buffer（wgpu 30 校验：
/// `MAP` 只能配反向的 `COPY`），所以回读必须两段：
/// `resolve_query_set` 写 [`Self::resolve`]（QUERY_RESOLVE | COPY_SRC），
/// 再 `copy_buffer_to_buffer` 进 [`Self::staging`]（MAP_READ | COPY_DST），
/// 最后映射 staging。把这对强耦合 buffer 绑在一起，调用方不用记两套 usage。
pub struct QueryReadback {
    /// `resolve_query_set` 的目标（QUERY_RESOLVE | COPY_SRC）
    pub resolve: wgpu::Buffer,
    /// 映射读出的中转（MAP_READ | COPY_DST）
    pub staging: wgpu::Buffer,
    count: u32,
}

impl QueryReadback {
    /// 槽位数
    pub fn count(&self) -> u32 {
        self.count
    }
}


impl RenderResourceAccess {
    pub(crate) fn new(
        device: Arc<wgpu::Device>,                // GPU逻辑设备（核心）
        queue:  Arc<wgpu::Queue>,                  // GPU命令队列 
        default_color_format:TextureFormat,
        default_depth_format:TextureFormat,
    )->Self{
        device.on_uncaptured_error(
            Arc::new(|err| {
                starfish_debug::log_error!(format!(
                    "WGPU 底层验证错误: {err}
完整详情:
{err:#?}"
                ))
            })
        );
        Self{
            device: device,
            queue:  queue,
            default_color_format,
            default_depth_format,
        }
    }





    /// 默认颜色格式（管线变体按格式分套——交换链与离屏格式不同的键）
    pub fn color_format(&self) -> TextureFormat {
        self.default_color_format
    }

    /// 默认深度格式
    pub fn depth_format(&self) -> TextureFormat {
        self.default_depth_format
    }

    pub fn update_uniform_buffer(&self,buffer:&mut UniformBuffer){        buffer.upload(&self.queue);
    }

    pub fn update_storage_buffer(&self,buffer:&mut StorageBuffer){
        buffer.upload(&self.queue);
    }


    pub fn write_vertex_buffer(&self,mesh:&Mesh,data:&[u8]){
        mesh.write_vertex_data(&self.queue,data)
    }

    pub fn write_index_buffer(&self,mesh:&Mesh,data:&[u8])->Result<(),Error>{
         mesh.write_index_data(&self.queue,data)
    }


    // =========================
    // 查询（Occlusion / Timestamp）
    // =========================

    /// 创建查询集
    ///
    /// 时间戳需要 `Features::TIMESTAMP_QUERY`（`features::core()` 默认已含）。
    /// 结果回读流程：`CommandEncoder::resolve_query_set` →
    /// 回读缓冲 `map_async` → `get_mapped_range`。
    pub fn create_query_set(
        &self,
        label: Option<&str>,
        count: u32,
        ty: wgpu::QueryType,
    ) -> Arc<wgpu::QuerySet> {
        Arc::new(self.device.create_query_set(&wgpu::QuerySetDescriptor {
            label,
            count,
            ty,
        }))
    }

    /// 创建查询结果回读对（resolve 目标 + staging）
    ///
    /// wgpu 30 不允许 `MAP_READ` 与 `QUERY_RESOLVE` 共存于同一个 buffer
    /// （校验原文：`MAP` usage can only be combined with the opposite
    /// `COPY`），所以回读必须两段走——这个结构把强耦合的一对绑在一起，
    /// 调用方不用自己记两套 usage。
    ///
    /// 用法：`resolve_query_set(..., &rb.resolve, 0)` → 提交 → 下一帧/帧末
    /// [`Self::read_query_results`]。
    pub fn create_query_readback(&self, label: Option<&str>, count: u32) -> QueryReadback {
        let count = count.max(1);
        let size = (count as u64) * 8;
        let resolve_label = label.map(|l| format!("{l}_resolve"));
        let staging_label = label.map(|l| format!("{l}_staging"));
        let resolve = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: resolve_label.as_deref(),
            size,
            usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let staging = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: staging_label.as_deref(),
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        QueryReadback { resolve, staging, count }
    }

    /// 同步读取查询结果（`resolve_query_set` 写进 [`QueryReadback::resolve`] 的 u64 数组）
    ///
    /// 内部：`copy_buffer_to_buffer(resolve → staging)` → 独立提交 →
    /// `map_async` → `poll(Wait)`。**会阻塞等 GPU**——调试 / 离线分析用，
    /// 逐帧循环里别在这里等。调用前须已提交含 `resolve_query_set` 的命令
    /// 缓冲，否则读到的是上一次的值。
    ///
    /// 语义：遮挡查询 **0 = 全遮，非 0 = 有采样通过**（原生后端返回计数、
    /// 不做归一化，DX12 实测为通过像素数；WebGPU 规范才是 boolean）；
    /// 时间戳是原始 tick（乘 [`wgpu::Queue::get_timestamp_period`] 得纳秒）。
    /// 映射失败返回空 Vec。
    pub fn read_query_results(&self, readback: &QueryReadback) -> Vec<u64> {
        let size = (readback.count as u64) * 8;
        let mut encoder = self.create_command_encoder();
        encoder.copy_buffer_to_buffer(&readback.resolve, 0, &readback.staging, 0, size);
        self.queue.submit([encoder.finish()]);

        let slice = readback.staging.slice(0..size);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res.is_ok());
        });
        // 等 GPU 完成并在本线程冲刷回调（wgpu 的 map 回调跑在 poll 调用线程）
        let _ = self.device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: None,
        });
        if rx.try_recv() != Ok(true) {
            return Vec::new();
        }
        let out = match slice.get_mapped_range() {
            Ok(view) => {
                let values: Vec<u64> = view
                    .chunks_exact(8)
                    .map(|c| u64::from_ne_bytes(c.try_into().expect("8 字节分块")))
                    .collect();
                // 先释放视图再 unmap（视图借用期未结束不能解映射）
                drop(view);
                values
            }
            Err(_) => Vec::new(),
        };
        readback.staging.unmap();
        out
    }

    /// 创建裸缓冲（查询结果、staging、uniform 等原始用途；参数开放，语义同 wgpu）
    pub fn create_raw_buffer(
        &self,
        label: Option<&str>,
        size: u64,
        usage: wgpu::BufferUsages,
    ) -> Arc<wgpu::Buffer> {
        Arc::new(self.device.create_buffer(&wgpu::BufferDescriptor {
            label,
            size,
            usage,
            mapped_at_creation: false,
        }))
    }

    /// 向裸缓冲写入数据（`queue.write_buffer` 语义：命令提交前生效）
    pub fn write_buffer(&self, buffer: &wgpu::Buffer, offset: u64, data: &[u8]) {
        self.queue.write_buffer(buffer, offset, data);
    }


    // =========================
    // 纹理数据更新
    // =========================

    /// 部分更新纹理数据（动态纹理 / 字体图集 / 视频帧上传）
    ///
    /// * `layout`：CPU 侧数据排布（offset / bytes_per_row / rows_per_image）；
    ///   全量覆写一层 mip 时可传默认值（`bytes_per_row` 需 256 字节对齐时由调用方补 padding）
    /// * `origin` / `size`：GPU 侧目标子区域
    ///
    /// ```ignore
    /// access.write_texture(&texture, &rgba_bytes, 0,
    ///     wgpu::Origin3d::ZERO,
    ///     wgpu::Extent3d { width: 64, height: 64, depth_or_array_layers: 1 },
    ///     wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(256), rows_per_image: None });
    /// ```
    pub fn write_texture(
        &self,
        texture: &Texture,
        data: &[u8],
        mip_level: u32,
        origin: wgpu::Origin3d,
        size: wgpu::Extent3d,
        layout: wgpu::TexelCopyBufferLayout,
    ) {
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: texture.inner(),
                mip_level,
                origin,
                aspect: wgpu::TextureAspect::All,
            },
            data,
            layout,
            size,
        );
    }








    pub fn create_uniform_buffer(&self,layout: &Arc<StructLayout>)->UniformBuffer{
        UniformBuffer::new(&self.device, layout)
    }

    pub fn create_storage_buffer(&self,layout: &Arc<StructLayout>, count: usize, label: Option<&str>)->StorageBuffer{
        StorageBuffer::new(&self.device, layout, count, label)
    }



    pub fn create_sampler(&self,label: &str,config:&SamplerDescriptor)->Sampler{
        // 边框色仅在 ClampToBorder 寻址下生效。WebGL2 无 sampler 边框色
        // API（glow sampler_parameter_f32_slice 对 f32 切片硬 panic——
        // wgpu-hal gles 已知缺口：WebGPU 后端不踩，手机浏览器 GLES 回退
        // 即炸 2026-11-13 实测）——web 侧恒 None（ClampToBorder 边界黑，
        // 其余寻址模式零差）
        #[cfg(target_arch = "wasm32")]
        let border_color = None;
        #[cfg(not(target_arch = "wasm32"))]
        let border_color = if config.use_white_border() {
            Some(SamplerBorderColor::OpaqueWhite)
        } else {
            None
        };

        let desc = WgpuSamplerDescriptor {
            label: Some(label),
            address_mode_u: config.address_u(),
            address_mode_v: config.address_v(),
            address_mode_w: config.address_w(),

            min_filter: config.min_filter(),
            mag_filter: config.mag_filter(),
            mipmap_filter: config.mipmap_filter(),

            lod_min_clamp: 0.0,
            lod_max_clamp: 100.0,

            compare: config.compare(),
            anisotropy_clamp: config.anisotropy(),
            border_color,
        };

        self.device.create_sampler(&desc)
    }

    /**
    该函数等价于create_texture_from_rgba8_2d
    */
    pub fn create_texture(&self,label: &str,image_data: &ImageData,desc: TextureDescriptor)->Texture{
        let  image = &Image::new(image_data);
        Texture::from_rgba8_2d(&self.device, &self.queue, label, image, desc)
    }

    /// 空 2D 数据纹理（rgba32float 等 GPU 侧写入通路——见
    /// [`Texture::empty_2d_data`]；texelFetch 读、不采样不过滤）
    pub fn create_texture_data_2d(
        &self,
        label: &str,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
    ) -> Texture {
        Texture::empty_2d_data(&self.device, label, width, height, format)
    }

    pub fn create_texture_from_rgba8_1d(&self,label: &str,image_data: &ImageData,desc: TextureDescriptor)->Texture{
        let  image = &Image::new(image_data);
        Texture::from_rgba8_1d(&self.device,  &self.queue, label, image, desc)
    }

    pub fn create_texture_from_rgba8_2d(
        &self,
        label: &str,
        image_data: &ImageData,
        desc: TextureDescriptor,
    ) -> Texture
    {   

        let  image = &Image::new(image_data);

        let texture =
            Texture::from_rgba8_2d(
                &self.device,
                &self.queue,
                label,
                image,
                desc,
            );
        texture
    }

    pub fn create_texture_from_rgba8_3d(
        &self,
        label: &str,
        images: &[&ImageData],
        desc: TextureDescriptor
    ) -> Texture {
        // 先收集所有权，存到Vec，生命周期贯穿整个函数
        let owned_images: Vec<Image> = images.iter()
            .map(|data| Image::new(data))
            .collect();
        // 再传切片引用
        Texture::from_rgba8_3d(
            &self.device,
            &self.queue,
            label,
            &owned_images,
            desc
        )
    }

    pub fn create_texture_from_rgba8_cube(
        &self,
        label: &str,
        faces: [&ImageData; 6],
        desc: TextureDescriptor
    ) -> Texture {
        // 生成栈上固定数组，持有所有权
        let face_images = faces.map(|data| Image::new(data));
        Texture::from_rgba8_cube(&self.device, &self.queue, label, &face_images, desc)
    }

    pub fn create_texture_from_rgba8_array(
        &self,
        label: &str,
        images: &[&ImageData],
        desc: TextureDescriptor
    ) -> Texture {
        let owned_images: Vec<Image> = images.iter()
            .map(|data| Image::new(data))
            .collect();
        Texture::from_rgba8_array(
            &self.device,
            &self.queue,
            label,
            &owned_images,
            desc
        )
    }


    pub fn create_command_encoder(&self)->CommandEncoder{
        CommandEncoder::new(self.device.create_command_encoder(&Default::default()))
    }
    

    // 产出MeshBuilder，内部自带上下文引用
    pub fn shader_module_builder(&self,shader:impl Into<String>)->ShaderModuleBuilder{
        ShaderModuleBuilder::new(&self.device, shader)
    }

    pub fn mesh_builder(&self,layout: Vec<wgpu::VertexFormat>,vertices: Vec<u8>,) -> MeshBuilder {
        MeshBuilder::new(&self.device,layout,vertices)
    }

    /// 实例步进网格（instanced draw——见 MeshBuilder::with_instance_stepped）
    pub fn mesh_builder_instance(&self,layout: Vec<wgpu::VertexFormat>,vertices: Vec<u8>,) -> MeshBuilder {
        MeshBuilder::new(&self.device,layout,vertices).with_instance_stepped()
    }

    pub fn bind_group_builder(&self) -> BindGroupBuilder {
        BindGroupBuilder::new(&self.device)
    }

    pub fn compute_pipeline_builder(&self,shader: &Arc<ShaderModule>)->ComputePipelineBuilder{
        ComputePipelineBuilder::new(&self.device,shader)
    }


    pub fn render_pipeline_builder_2d(
        &self, 
        shader: &Arc<ShaderModule>,
    ) -> RenderPipelineBuilder {
        RenderPipelineBuilder::new_2d(
            &self.device,
            self.default_color_format,
            self.default_depth_format,
            &shader,
        )
    }

    pub fn render_pipeline_builder_3d(&self,  shader: &Arc<ShaderModule>) -> RenderPipelineBuilder {
        RenderPipelineBuilder::new_3d(
            &self.device,
            self.default_color_format,
            self.default_depth_format,
            &shader
        )
    }
}