use crate::{
    assets::{Assets, WIDTH},
    camera::Projection,
    mesh::{Mesh, Vertex},
};
use anyhow::{Context, Result};
use std::sync::{Mutex, OnceLock};
use wgpu as w;

const FORMAT: w::TextureFormat = w::TextureFormat::Rgba8Unorm;

#[derive(Default)]
struct Scratch {
    sample_cap: [u32; 2],
    color: Option<w::Texture>,
    color_view: Option<w::TextureView>,
    depth: Option<w::Texture>,
    depth_view: Option<w::TextureView>,
    resolve_cap: [u32; 2],
    resolve_tex: Option<w::Texture>,
    resolve_view: Option<w::TextureView>,
    resolve_bg: Option<w::BindGroup>,
    resident_mesh: Option<u64>,
    vb: Option<w::Buffer>,
    vb_cap: usize,
    ib: Option<w::Buffer>,
    ib_cap: usize,
    read: Option<w::Buffer>,
    read_cap: u64,
}

pub(crate) struct Gpu {
    device: w::Device,
    queue: w::Queue,
    shader: w::ShaderModule,
    pipeline_layout: w::PipelineLayout,
    solid: w::RenderPipeline,
    cutout: OnceLock<w::RenderPipeline>,
    blend: OnceLock<w::RenderPipeline>,
    resolve_layout: OnceLock<w::BindGroupLayout>,
    resolve_2x: OnceLock<w::RenderPipeline>,
    group: w::BindGroup,
    camera: w::Buffer,
    scratch: Mutex<Scratch>,
    pub max_tex_dim: u32,
    pub name: String,
}

fn round_cap(n: u32, max_dim: u32) -> u32 {
    n.div_ceil(64).saturating_mul(64).min(max_dim)
}

impl Gpu {
    #[cfg(test)]
    pub async fn new(assets: &Assets) -> Result<Self> {
        Self::new_inner(assets, true).await
    }

    pub async fn new_preferred(assets: &Assets) -> Result<Self> {
        let mode = std::env::var("LITEMATIC_GPU").ok();
        if mode.as_deref() == Some("cpu") {
            anyhow::bail!("CPU rasterizer requested");
        }
        let allow_software = matches!(mode.as_deref(), Some("software" | "any"));
        Self::new_inner(assets, allow_software).await
    }

    async fn new_inner(assets: &Assets, allow_software: bool) -> Result<Self> {
        // wgpu-hal 24's WGL backend creates a detached hidden-window thread
        // and registers a global class using its module's window procedure.
        // Neither can safely outlive an unloadable Explorer extension.
        // Limiting to primary backends also skips slow GLES/EGL probing.
        let backends = if cfg!(windows) {
            w::Backends::DX12 | w::Backends::VULKAN
        } else {
            w::Backends::VULKAN | w::Backends::METAL
        };
        let instance = w::Instance::new(&w::InstanceDescriptor {
            backends,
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
        if !allow_software && info.device_type == w::DeviceType::Cpu {
            anyhow::bail!("software adapter skipped");
        }
        let name = format!("{} ({:?})", info.name, info.backend);
        let max_tex_dim = adapter.limits().max_texture_dimension_2d.clamp(2048, 4096);
        let mut limits = w::Limits::downlevel_defaults();
        limits.max_texture_dimension_2d = max_tex_dim;
        let (device, queue) = adapter
            .request_device(
                &w::DeviceDescriptor {
                    label: Some("Litematic Preview"),
                    required_limits: limits,
                    ..Default::default()
                },
                None,
            )
            .await?;
        let atlas = w::Extent3d {
            width: WIDTH as u32,
            height: assets.atlas_height() as u32,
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
        assets.with_pixels(true, |pixels| {
            queue.write_texture(
                texture.as_image_copy(),
                pixels,
                w::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(WIDTH as u32 * 4),
                    rows_per_image: None,
                },
                atlas,
            );
        });
        let view = texture.create_view(&Default::default());
        let sampler = device.create_sampler(&Default::default());
        let camera = device.create_buffer(&w::BufferDescriptor {
            label: Some("camera transform"),
            size: 64,
            usage: w::BufferUsages::UNIFORM | w::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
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
                w::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: w::ShaderStages::VERTEX,
                    ty: w::BindingType::Buffer {
                        ty: w::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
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
                w::BindGroupEntry {
                    binding: 2,
                    resource: camera.as_entire_binding(),
                },
            ],
        });
        let shader = device.create_shader_module(w::include_wgsl!("shader.wgsl"));
        let pipeline_layout = device.create_pipeline_layout(&w::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let solid = Self::make_pipeline(&device, &shader, &pipeline_layout, "fs_solid", false);
        Ok(Self {
            device,
            queue,
            shader,
            pipeline_layout,
            solid,
            cutout: OnceLock::new(),
            blend: OnceLock::new(),
            resolve_layout: OnceLock::new(),
            resolve_2x: OnceLock::new(),
            group,
            camera,
            scratch: Mutex::new(Scratch::default()),
            max_tex_dim,
            name,
        })
    }

    fn make_pipeline(
        device: &w::Device,
        shader: &w::ShaderModule,
        layout: &w::PipelineLayout,
        frag_entry: &str,
        blend: bool,
    ) -> w::RenderPipeline {
        device.create_render_pipeline(&w::RenderPipelineDescriptor {
            label: Some(frag_entry),
            layout: Some(layout),
            vertex: w::VertexState {
                module: shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[w::VertexBufferLayout {
                    array_stride: size_of::<Vertex>() as u64,
                    step_mode: w::VertexStepMode::Vertex,
                    attributes: &w::vertex_attr_array![0=>Float32x3,1=>Float32x2,2=>Unorm8x4],
                }],
            },
            primitive: w::PrimitiveState {
                cull_mode: Some(w::Face::Back),
                ..Default::default()
            },
            depth_stencil: Some(w::DepthStencilState {
                format: w::TextureFormat::Depth24Plus,
                depth_write_enabled: !blend,
                depth_compare: w::CompareFunction::LessEqual,
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: Default::default(),
            fragment: Some(w::FragmentState {
                module: shader,
                entry_point: Some(frag_entry),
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
    }

    fn cutout_pipeline(&self) -> &w::RenderPipeline {
        self.cutout.get_or_init(|| {
            Self::make_pipeline(
                &self.device,
                &self.shader,
                &self.pipeline_layout,
                "fs_alpha",
                false,
            )
        })
    }

    fn blend_pipeline(&self) -> &w::RenderPipeline {
        self.blend.get_or_init(|| {
            Self::make_pipeline(
                &self.device,
                &self.shader,
                &self.pipeline_layout,
                "fs_alpha",
                true,
            )
        })
    }

    fn resolve_bind_group_layout(&self) -> &w::BindGroupLayout {
        self.resolve_layout.get_or_init(|| {
            self.device
                .create_bind_group_layout(&w::BindGroupLayoutDescriptor {
                    label: Some("resolve layout"),
                    entries: &[w::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: w::ShaderStages::FRAGMENT,
                        ty: w::BindingType::Texture {
                            sample_type: w::TextureSampleType::Float { filterable: false },
                            view_dimension: w::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    }],
                })
        })
    }

    fn resolve_2x_pipeline(&self) -> &w::RenderPipeline {
        self.resolve_2x.get_or_init(|| {
            let layout = self
                .device
                .create_pipeline_layout(&w::PipelineLayoutDescriptor {
                    label: Some("resolve pipeline layout"),
                    bind_group_layouts: &[self.resolve_bind_group_layout()],
                    push_constant_ranges: &[],
                });
            self.device
                .create_render_pipeline(&w::RenderPipelineDescriptor {
                    label: Some("resolve 2x"),
                    layout: Some(&layout),
                    vertex: w::VertexState {
                        module: &self.shader,
                        entry_point: Some("vs_resolve"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    primitive: Default::default(),
                    depth_stencil: None,
                    multisample: Default::default(),
                    fragment: Some(w::FragmentState {
                        module: &self.shader,
                        entry_point: Some("fs_resolve_2x"),
                        compilation_options: Default::default(),
                        targets: &[Some(w::ColorTargetState {
                            format: FORMAT,
                            blend: None,
                            write_mask: w::ColorWrites::ALL,
                        })],
                    }),
                    multiview: None,
                    cache: None,
                })
        })
    }

    fn draw_inner(
        &self,
        mesh: &Mesh,
        view: Option<&Projection>,
        size: [u32; 2],
        scale: u32,
        resolve_on_gpu: bool,
    ) -> Result<Vec<u8>> {
        let samples = size.map(|n| n * scale);
        let [width, height] = if resolve_on_gpu { size } else { samples };
        if mesh.indices.is_empty() {
            return Ok(vec![0; (width * height * 4) as usize]);
        }
        let mut s = self.scratch.lock().unwrap_or_else(|e| e.into_inner());

        if samples[0] > s.sample_cap[0] || samples[1] > s.sample_cap[1] {
            let cap_w = round_cap(samples[0].max(s.sample_cap[0]), self.max_tex_dim);
            let cap_h = round_cap(samples[1].max(s.sample_cap[1]), self.max_tex_dim);
            let extent = w::Extent3d {
                width: cap_w,
                height: cap_h,
                depth_or_array_layers: 1,
            };
            let color = self.device.create_texture(&w::TextureDescriptor {
                label: Some("offscreen color"),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: w::TextureDimension::D2,
                format: FORMAT,
                usage: w::TextureUsages::RENDER_ATTACHMENT
                    | w::TextureUsages::COPY_SRC
                    | w::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let depth = self.device.create_texture(&w::TextureDescriptor {
                label: Some("offscreen depth"),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: w::TextureDimension::D2,
                format: w::TextureFormat::Depth24Plus,
                usage: w::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            });
            s.color_view = Some(color.create_view(&Default::default()));
            s.depth_view = Some(depth.create_view(&Default::default()));
            s.color = Some(color);
            s.depth = Some(depth);
            s.resolve_bg = None;
            s.sample_cap = [cap_w, cap_h];
        }

        let do_resolve = resolve_on_gpu && scale == 2;
        if do_resolve {
            if width > s.resolve_cap[0] || height > s.resolve_cap[1] {
                let cap_w = round_cap(width.max(s.resolve_cap[0]), self.max_tex_dim);
                let cap_h = round_cap(height.max(s.resolve_cap[1]), self.max_tex_dim);
                let resolve_tex = self.device.create_texture(&w::TextureDescriptor {
                    label: Some("offscreen resolve"),
                    size: w::Extent3d {
                        width: cap_w,
                        height: cap_h,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: w::TextureDimension::D2,
                    format: FORMAT,
                    usage: w::TextureUsages::RENDER_ATTACHMENT | w::TextureUsages::COPY_SRC,
                    view_formats: &[],
                });
                s.resolve_view = Some(resolve_tex.create_view(&Default::default()));
                s.resolve_tex = Some(resolve_tex);
                s.resolve_cap = [cap_w, cap_h];
            }
            if s.resolve_bg.is_none() {
                let bg = self.device.create_bind_group(&w::BindGroupDescriptor {
                    label: Some("resolve bg"),
                    layout: self.resolve_bind_group_layout(),
                    entries: &[w::BindGroupEntry {
                        binding: 0,
                        resource: w::BindingResource::TextureView(s.color_view.as_ref().unwrap()),
                    }],
                });
                s.resolve_bg = Some(bg);
            }
        }

        let v_bytes: &[u8] = bytemuck::cast_slice(&mesh.vertices);
        if v_bytes.len() > s.vb_cap {
            let cap = v_bytes.len().next_power_of_two().max(4096);
            s.vb = Some(self.device.create_buffer(&w::BufferDescriptor {
                label: Some("mesh vertices"),
                size: cap as u64,
                usage: w::BufferUsages::VERTEX | w::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
            s.vb_cap = cap;
        }

        let i_bytes: &[u8] = bytemuck::cast_slice(&mesh.indices);
        if i_bytes.len() > s.ib_cap {
            let cap = i_bytes.len().next_power_of_two().max(4096);
            s.ib = Some(self.device.create_buffer(&w::BufferDescriptor {
                label: Some("mesh indices"),
                size: cap as u64,
                usage: w::BufferUsages::INDEX | w::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
            s.ib_cap = cap;
        }
        // Scale, orbit and resize reuse the uploaded world geometry. A thumbnail
        // or a different pane can replace these shared scratch buffers.
        let id = view.map(|p| p.mesh_id);
        if id.is_none() || s.resident_mesh != id {
            self.queue.write_buffer(s.vb.as_ref().unwrap(), 0, v_bytes);
            self.queue.write_buffer(s.ib.as_ref().unwrap(), 0, i_bytes);
            s.resident_mesh = id;
        }
        if let Some(p) = view.filter(|p| !p.glass_indices.is_empty()) {
            self.queue.write_buffer(
                s.ib.as_ref().unwrap(),
                u64::from(mesh.opaque_indices) * 4,
                bytemuck::cast_slice(&p.glass_indices),
            );
        }
        let transform = view.map_or(glam::Mat4::IDENTITY, |p| p.transform);
        self.queue.write_buffer(
            &self.camera,
            0,
            bytemuck::cast_slice(&transform.to_cols_array()),
        );

        let pitch = (width * 4).div_ceil(256) * 256;
        let read_bytes = u64::from(pitch) * u64::from(height);
        if read_bytes > s.read_cap {
            let cap = read_bytes.next_power_of_two().max(65536);
            s.read = Some(self.device.create_buffer(&w::BufferDescriptor {
                label: Some("offscreen readback"),
                size: cap,
                usage: w::BufferUsages::COPY_DST | w::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            }));
            s.read_cap = cap;
        }

        let mut enc = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_render_pass(&w::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(w::RenderPassColorAttachment {
                    view: s.color_view.as_ref().unwrap(),
                    resolve_target: None,
                    ops: w::Operations {
                        load: w::LoadOp::Clear(w::Color::TRANSPARENT),
                        store: w::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(w::RenderPassDepthStencilAttachment {
                    view: s.depth_view.as_ref().unwrap(),
                    depth_ops: Some(w::Operations {
                        load: w::LoadOp::Clear(1.),
                        store: w::StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_viewport(0.0, 0.0, samples[0] as f32, samples[1] as f32, 0.0, 1.0);
            pass.set_scissor_rect(0, 0, samples[0], samples[1]);
            pass.set_vertex_buffer(0, s.vb.as_ref().unwrap().slice(..v_bytes.len() as u64));
            pass.set_index_buffer(
                s.ib.as_ref().unwrap().slice(..i_bytes.len() as u64),
                w::IndexFormat::Uint32,
            );
            pass.set_bind_group(0, &self.group, &[]);
            if mesh.solid_indices > 0 {
                pass.set_pipeline(&self.solid);
                if let Some(p) = view.filter(|_| mesh.has_orbit_buckets) {
                    let vis = p.visible_buckets();
                    for (b, range) in mesh.solid_buckets.iter().enumerate() {
                        if vis[b] && !range.is_empty() {
                            pass.draw_indexed(range.clone(), 0, 0..1);
                        }
                    }
                } else {
                    pass.draw_indexed(0..mesh.solid_indices, 0, 0..1);
                }
            }
            if mesh.opaque_indices > mesh.solid_indices {
                pass.set_pipeline(self.cutout_pipeline());
                if let Some(p) = view.filter(|_| mesh.has_orbit_buckets) {
                    let vis = p.visible_buckets();
                    for (b, range) in mesh.cutout_buckets.iter().enumerate() {
                        if vis[b] && !range.is_empty() {
                            pass.draw_indexed(range.clone(), 0, 0..1);
                        }
                    }
                } else {
                    pass.draw_indexed(mesh.solid_indices..mesh.opaque_indices, 0, 0..1);
                }
            }
            let blend_end = match view {
                Some(p) => mesh.opaque_indices + p.glass_indices.len() as u32,
                None => mesh.indices.len() as u32,
            };
            if blend_end > mesh.opaque_indices {
                pass.set_pipeline(self.blend_pipeline());
                pass.draw_indexed(mesh.opaque_indices..blend_end, 0, 0..1);
            }
        }

        if do_resolve {
            let mut pass = enc.begin_render_pass(&w::RenderPassDescriptor {
                label: Some("resolve 2x"),
                color_attachments: &[Some(w::RenderPassColorAttachment {
                    view: s.resolve_view.as_ref().unwrap(),
                    resolve_target: None,
                    ops: w::Operations {
                        load: w::LoadOp::Clear(w::Color::TRANSPARENT),
                        store: w::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_viewport(0.0, 0.0, width as f32, height as f32, 0.0, 1.0);
            pass.set_scissor_rect(0, 0, width, height);
            pass.set_pipeline(self.resolve_2x_pipeline());
            pass.set_bind_group(0, s.resolve_bg.as_ref().unwrap(), &[]);
            pass.draw(0..3, 0..1);
        }

        let copy_tex = if do_resolve {
            s.resolve_tex.as_ref().unwrap()
        } else {
            s.color.as_ref().unwrap()
        };
        let copy_extent = w::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let read = s.read.as_ref().unwrap();
        enc.copy_texture_to_buffer(
            copy_tex.as_image_copy(),
            w::TexelCopyBufferInfo {
                buffer: read,
                layout: w::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pitch),
                    rows_per_image: None,
                },
            },
            copy_extent,
        );
        let submission = self.queue.submit([enc.finish()]);
        let slice = read.slice(..read_bytes);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        slice.map_async(w::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        self.device
            .poll(w::Maintain::WaitForSubmissionIndex(submission));
        rx.recv()??;
        let mapped = slice.get_mapped_range();
        let row_bytes = (width * 4) as usize;
        let mut out = Vec::with_capacity(row_bytes * height as usize);
        if pitch as usize == row_bytes {
            out.extend_from_slice(&mapped);
        } else {
            for row in mapped.chunks_exact(pitch as usize) {
                out.extend_from_slice(&row[..row_bytes]);
            }
        }
        drop(mapped);
        read.unmap();
        Ok(out)
    }

    #[cfg(test)]
    pub fn draw(&self, mesh: &Mesh, size: u32) -> Result<Vec<u8>> {
        self.draw_inner(mesh, None, [size; 2], 1, false)
    }

    pub fn draw_resolved(
        &self,
        mesh: &Mesh,
        view: Option<&Projection>,
        size: [u32; 2],
        scale: u32,
    ) -> Result<Vec<u8>> {
        let mut rgba = self.draw_inner(mesh, view, size, scale, true)?;
        if scale == 1 && (mesh.opaque_indices as usize) < mesh.indices.len() {
            // Unpremultiply only translucent pixels in place; opaque and empty pixels are unchanged.
            for px in rgba.as_chunks_mut::<4>().0 {
                let a = u32::from(px[3]);
                if a > 0 && a < 255 {
                    let half = a / 2;
                    px[0] = ((u32::from(px[0]) * 255 + half) / a).min(255) as u8;
                    px[1] = ((u32::from(px[1]) * 255 + half) / a).min(255) as u8;
                    px[2] = ((u32::from(px[2]) * 255 + half) / a).min(255) as u8;
                }
            }
        }
        Ok(rgba)
    }
}
