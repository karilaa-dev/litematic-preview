use crate::{
    assets::{Assets, WIDTH},
    mesh::{Mesh, Vertex},
};
use anyhow::{Context, Result};
use wgpu::{self as w, util::DeviceExt};
pub(crate) struct Gpu {
    device: w::Device,
    queue: w::Queue,
    opaque: w::RenderPipeline,
    blend: w::RenderPipeline,
    group: w::BindGroup,
    pub name: String,
}
const FORMAT: w::TextureFormat = w::TextureFormat::Rgba8Unorm;
impl Gpu {
    pub async fn new(assets: &Assets) -> Result<Self> {
        // wgpu-hal 24's WGL backend creates a detached hidden-window thread
        // and registers a global class using its module's window procedure.
        // Neither can safely outlive an unloadable Explorer extension.
        let instance = w::Instance::new(&w::InstanceDescriptor {
            #[cfg(windows)]
            backends: w::Backends::DX12 | w::Backends::VULKAN,
            ..Default::default()
        });
        let adapter = instance
            .request_adapter(&w::RequestAdapterOptions {
                power_preference: w::PowerPreference::LowPower,
                ..Default::default()
            })
            .await
            .context("no graphics adapter")?;
        let info = adapter.get_info();
        let name = format!("{} ({:?})", info.name, info.backend);
        let (device, queue) = adapter
            .request_device(
                &w::DeviceDescriptor {
                    label: Some("Litematic Preview"),
                    required_limits: w::Limits::downlevel_defaults(),
                    ..Default::default()
                },
                None,
            )
            .await?;
        let atlas = w::Extent3d {
            width: WIDTH as u32,
            height: (assets.pixels.len() / (4 * WIDTH)) as u32,
            depth_or_array_layers: 1,
        };
        let texture = device.create_texture(&w::TextureDescriptor {
            label: Some("block atlas"),
            size: atlas,
            mip_level_count: 1,
            sample_count: 1,
            dimension: w::TextureDimension::D2,
            format: FORMAT,
            usage: w::TextureUsages::TEXTURE_BINDING | w::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            texture.as_image_copy(),
            &assets.pixels,
            w::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(WIDTH as u32 * 4),
                rows_per_image: None,
            },
            atlas,
        );
        let view = texture.create_view(&Default::default());
        let sampler = device.create_sampler(&Default::default());
        let layout = device.create_bind_group_layout(&w::BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                w::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: w::ShaderStages::FRAGMENT,
                    ty: w::BindingType::Texture {
                        sample_type: w::TextureSampleType::Float { filterable: true },
                        view_dimension: w::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                w::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: w::ShaderStages::FRAGMENT,
                    ty: w::BindingType::Sampler(w::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let group = device.create_bind_group(&w::BindGroupDescriptor {
            label: None,
            layout: &layout,
            entries: &[
                w::BindGroupEntry {
                    binding: 0,
                    resource: w::BindingResource::TextureView(&view),
                },
                w::BindGroupEntry {
                    binding: 1,
                    resource: w::BindingResource::Sampler(&sampler),
                },
            ],
        });
        let shader = device.create_shader_module(w::include_wgsl!("shader.wgsl"));
        let pipeline_layout = device.create_pipeline_layout(&w::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let pipeline = |blend: bool| {
            device.create_render_pipeline(&w::RenderPipelineDescriptor {
                label: Some(if blend { "glass" } else { "opaque and cutout" }),
                layout: Some(&pipeline_layout),
                vertex: w::VertexState {
                    module: &shader,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[w::VertexBufferLayout {
                        array_stride: size_of::<Vertex>() as u64,
                        step_mode: w::VertexStepMode::Vertex,
                        attributes: &w::vertex_attr_array![0=>Float32x3,1=>Float32x2,2=>Unorm8x4],
                    }],
                },
                primitive: Default::default(),
                depth_stencil: Some(w::DepthStencilState {
                    format: w::TextureFormat::Depth24Plus,
                    depth_write_enabled: !blend,
                    depth_compare: w::CompareFunction::LessEqual,
                    stencil: Default::default(),
                    bias: Default::default(),
                }),
                multisample: Default::default(),
                fragment: Some(w::FragmentState {
                    module: &shader,
                    entry_point: Some("fs"),
                    compilation_options: Default::default(),
                    targets: &[Some(w::ColorTargetState {
                        format: FORMAT,
                        blend: blend.then_some(w::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                        write_mask: w::ColorWrites::ALL,
                    })],
                }),
                multiview: None,
                cache: None,
            })
        };
        let opaque = pipeline(false);
        let blend = pipeline(true);
        Ok(Self {
            device,
            queue,
            opaque,
            blend,
            group,
            name,
        })
    }
    pub fn draw(&self, mesh: &Mesh, size: u32) -> Result<Vec<u8>> {
        if mesh.indices.is_empty() {
            return Ok(vec![0; (size * size * 4) as usize]);
        }
        let extent = w::Extent3d {
            width: size,
            height: size,
            depth_or_array_layers: 1,
        };
        let texture = |format, usage| {
            self.device.create_texture(&w::TextureDescriptor {
                label: None,
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: w::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
            })
        };
        let color = texture(
            FORMAT,
            w::TextureUsages::RENDER_ATTACHMENT | w::TextureUsages::COPY_SRC,
        );
        let depth = texture(
            w::TextureFormat::Depth24Plus,
            w::TextureUsages::RENDER_ATTACHMENT,
        );
        let buffer = |contents, usage| {
            self.device
                .create_buffer_init(&w::util::BufferInitDescriptor {
                    label: None,
                    contents,
                    usage,
                })
        };
        let vertices = buffer(
            bytemuck::cast_slice(&mesh.vertices),
            w::BufferUsages::VERTEX,
        );
        let indices = buffer(bytemuck::cast_slice(&mesh.indices), w::BufferUsages::INDEX);
        let pitch = (size * 4).div_ceil(256) * 256;
        let read = self.device.create_buffer(&w::BufferDescriptor {
            label: Some("offscreen readback"),
            size: u64::from(pitch * size),
            usage: w::BufferUsages::COPY_DST | w::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&w::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(w::RenderPassColorAttachment {
                    view: &color.create_view(&Default::default()),
                    resolve_target: None,
                    ops: w::Operations {
                        load: w::LoadOp::Clear(w::Color::TRANSPARENT),
                        store: w::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(w::RenderPassDepthStencilAttachment {
                    view: &depth.create_view(&Default::default()),
                    depth_ops: Some(w::Operations {
                        load: w::LoadOp::Clear(1.),
                        store: w::StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_vertex_buffer(0, vertices.slice(..));
            pass.set_index_buffer(indices.slice(..), w::IndexFormat::Uint32);
            pass.set_bind_group(0, &self.group, &[]);
            pass.set_pipeline(&self.opaque);
            pass.draw_indexed(0..mesh.opaque_indices, 0, 0..1);
            if mesh.indices.len() as u32 > mesh.opaque_indices {
                pass.set_pipeline(&self.blend);
                pass.draw_indexed(mesh.opaque_indices..mesh.indices.len() as u32, 0, 0..1);
            }
        }
        enc.copy_texture_to_buffer(
            color.as_image_copy(),
            w::TexelCopyBufferInfo {
                buffer: &read,
                layout: w::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pitch),
                    rows_per_image: None,
                },
            },
            extent,
        );
        let submission = self.queue.submit([enc.finish()]);
        let slice = read.slice(..);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        slice.map_async(w::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        self.device
            .poll(w::Maintain::WaitForSubmissionIndex(submission));
        rx.recv()??;
        let mapped = slice.get_mapped_range();
        let mut out = Vec::with_capacity((size * size * 4) as usize);
        for row in mapped.chunks_exact(pitch as usize) {
            out.extend_from_slice(&row[..(size * 4) as usize]);
        }
        drop(mapped);
        read.unmap();
        Ok(out)
    }
}
