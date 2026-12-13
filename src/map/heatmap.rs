//! 2-pass wgpu heatmap: additive Gaussian accumulation into a half-res
//! density texture (Pass 1 in `prepare`), log-ramp composite (Pass 2 in
//! `paint`). See the GPS density map spec §4.4.

use std::sync::Arc;

use crate::map::MapLayerMode;

#[derive(Copy, Clone, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
pub struct PointInstance {
    pub mercator_x: f32,
    pub mercator_y: f32,
    pub weight: f32,
    pub _pad: f32,
}

/// GPU uniforms. Layout is all-scalar in WGSL (see `UNIFORMS_WGSL`) so
/// the Rust `Pod` layout matches byte-for-byte. `_pad` makes the struct
/// 80 bytes (16-aligned) rather than the plan's 68.
#[derive(Copy, Clone, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
pub struct HeatmapUniforms {
    pub view_min: [f32; 2],
    pub view_max: [f32; 2],
    pub viewport_size: [f32; 2],
    pub point_radius_px: f32,
    pub max_density: f32,
    pub opacity: f32,
    pub rect_min: [f32; 2],
    pub rect_size: [f32; 2],
    pub _pad: [f32; 7],
}

/// Heatmap opacity by zoom and layer mode. `Auto`: 1.0 below z11,
/// smoothstep down to 0.0 across 11..=13, 0.0 above. `Heat`/`Pins`
/// override at every zoom. Complementary to `markers_opacity` in
/// `Auto`, so the two layers crossfade instead of overlapping.
pub fn heatmap_opacity(zoom: f64, mode: MapLayerMode) -> f32 {
    let z = zoom as f32;
    match mode {
        MapLayerMode::Heat => 1.0,
        MapLayerMode::Pins => 0.0,
        MapLayerMode::Auto => 1.0 - smoothstep(11.0, 13.0, z),
    }
}

/// Marker (dot/badge) opacity by zoom and layer mode. `Auto`: 0.0
/// below z11, smoothstep up to 1.0 across 11..=13, 1.0 above.
/// `Heat`/`Pins` override at every zoom.
pub fn markers_opacity(zoom: f64, mode: MapLayerMode) -> f32 {
    let z = zoom as f32;
    match mode {
        MapLayerMode::Heat => 0.0,
        MapLayerMode::Pins => 1.0,
        MapLayerMode::Auto => smoothstep(11.0, 13.0, z),
    }
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Screen-space splat radius in logical px, monotonic, clamped
/// [20, 56]. The 20px floor (feathered kernel notwithstanding) keeps
/// neighboring corridor points overlapping smoothly in Heat mode and
/// low-zoom Auto instead of reading as separate discs.
pub fn point_radius_px(zoom: f64) -> f32 {
    (10.0 * 2f32.powf((zoom as f32 - 10.0) / 3.0)).clamp(20.0, 56.0)
}

/// Adaptive log-ramp normalizer: keeps a small trip cluster visible
/// next to a huge home cluster. The `sqrt(n) * 1.5` scale is tuned so a
/// few-hundred-photo folder's dense stops reach the yellow/red end of
/// the ramp (`t = ln(1+d)/ln(1+d_max)` ≳ 0.5) while single photos stay
/// soft blue (t ≈ 0.2); a much larger multiplier left even dense stops
/// stuck in cyan.
pub fn estimate_dmax(visible: usize) -> f32 {
    ((visible as f32).sqrt() * 1.5).clamp(6.0, 512.0)
}

/// Logical rect -> physical pixels (returns min and size).
pub fn physical_rect(rect: egui::Rect, pixels_per_point: f32) -> ([f32; 2], [f32; 2]) {
    (
        [rect.min.x * pixels_per_point, rect.min.y * pixels_per_point],
        [
            rect.width() * pixels_per_point,
            rect.height() * pixels_per_point,
        ],
    )
}

/// Mercator grid cell for the points-cache key: instance lists are
/// rebuilt only when the quantized viewport bounds, the time range, or
/// the photo generation change.
pub const CACHE_CELL: f64 = 1.0 / 1024.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HeatmapCacheKey {
    pub min: [f64; 2],
    pub max: [f64; 2],
    pub time_range: (i64, i64),
    pub generation: u64,
}

pub fn heatmap_cache_key(
    min: [f64; 2],
    max: [f64; 2],
    time_range: (i64, i64),
    generation: u64,
) -> HeatmapCacheKey {
    let quantize = |v: f64| (v.clamp(0.0, 1.0) / CACHE_CELL).floor() * CACHE_CELL;
    HeatmapCacheKey {
        min: [quantize(min[0]), quantize(min[1])],
        max: [quantize(max[0]), quantize(max[1])],
        time_range,
        generation,
    }
}

/// Cached heatmap instances for a viewport. Free function (rather than
/// a `MapState` method) so the map closure can call it with disjoint
/// field borrows while the widget holds `&mut memory`.
pub fn points_for_viewport(
    index: &crate::map::spatial::SpatialIndex,
    min: [f64; 2],
    max: [f64; 2],
    time_range: (i64, i64),
    generation: u64,
    cache_key: &mut Option<HeatmapCacheKey>,
    cache: &mut Arc<Vec<PointInstance>>,
) -> Arc<Vec<PointInstance>> {
    let key = heatmap_cache_key(min, max, time_range, generation);
    if *cache_key == Some(key) {
        return Arc::clone(cache);
    }
    // Expand by one cell so panning inside a cell never starves edges.
    let expanded_min = [
        (key.min[0] - CACHE_CELL).clamp(0.0, 1.0),
        (key.min[1] - CACHE_CELL).clamp(0.0, 1.0),
    ];
    let expanded_max = [
        (key.max[0] + CACHE_CELL).clamp(0.0, 1.0),
        (key.max[1] + CACHE_CELL).clamp(0.0, 1.0),
    ];
    let indices = index.query_viewport(expanded_min, expanded_max, time_range);
    *cache = Arc::new(
        indices
            .iter()
            .map(|&i| {
                let photo = &index.photos()[i as usize];
                PointInstance {
                    mercator_x: photo.mercator[0] as f32,
                    mercator_y: photo.mercator[1] as f32,
                    weight: 1.0,
                    _pad: 0.0,
                }
            })
            .collect(),
    );
    *cache_key = Some(key);
    Arc::clone(cache)
}

pub struct HeatmapPaint {
    pub uniforms: HeatmapUniforms,
    pub points: Arc<Vec<PointInstance>>,
    /// Logical (egui-point) map rect; converted to physical pixels in
    /// `prepare` via the screen descriptor.
    pub logical_rect: egui::Rect,
    /// Format of the egui render pass this callback paints into.
    pub target_format: wgpu::TextureFormat,
}

const UNIFORMS_WGSL: &str = r"
struct Uniforms {
    view_min_x: f32, view_min_y: f32,
    view_max_x: f32, view_max_y: f32,
    viewport_size_x: f32, viewport_size_y: f32,
    point_radius_px: f32,
    max_density: f32,
    opacity: f32,
    rect_min_x: f32, rect_min_y: f32,
    rect_size_x: f32, rect_size_y: f32,
    _pad0: f32, _pad1: f32, _pad2: f32, _pad3: f32,
    _pad4: f32, _pad5: f32, _pad6: f32,
};
";

const ACCUM_VERTEX_WGSL: &str = r"
struct Point { mercator_x: f32, mercator_y: f32, weight: f32, _pad: f32 };
@group(0) @binding(0) var<uniform> u: Uniforms;
@group(0) @binding(1) var<storage, read> points: array<Point>;
struct VertexOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) local: vec2<f32>,
    @location(1) weight: f32,
};
@vertex fn vs_main(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> VertexOut {
    var corners = array<vec2<f32>, 6>(
        vec2(-1.0, -1.0), vec2(1.0, -1.0), vec2(-1.0, 1.0),
        vec2(-1.0, 1.0), vec2(1.0, -1.0), vec2(1.0, 1.0),
    );
    let corner = corners[vi];
    let p = points[ii];
    let view_min = vec2(u.view_min_x, u.view_min_y);
    let view_max = vec2(u.view_max_x, u.view_max_y);
    let uv = (vec2(p.mercator_x, p.mercator_y) - view_min) / (view_max - view_min);
    // Mercator y grows southward (down); clip-space y grows upward.
    let center_ndc = vec2(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
    let offset_ndc = corner * (u.point_radius_px / vec2(u.viewport_size_x, u.viewport_size_y)) * vec2(2.0, -2.0);
    var out: VertexOut;
    out.pos = vec4(center_ndc + offset_ndc, 0.0, 1.0);
    out.local = corner;
    out.weight = p.weight;
    return out;
}
";

const ACCUM_FRAG_R16: &str = r"
@fragment fn fs_main(in: VertexOut) -> @location(0) f32 {
    let r2 = dot(in.local, in.local);
    if (r2 > 1.0) { discard; }
    // C1 kernel: (1-r^2)^2 reaches exact zero with zero slope at the
    // rim (vs the old exp(-3.5) ~= 0.03 truncation step that left a
    // hard disc edge); 2.5 compensates the narrowing vs the old 3.5.
    let falloff = 1.0 - r2;
    let w = exp(-r2 * 2.5) * falloff * falloff;
    return w * in.weight;
}
";

const ACCUM_FRAG_RGBA: &str = r"
@fragment fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let r2 = dot(in.local, in.local);
    if (r2 > 1.0) { discard; }
    let falloff = 1.0 - r2;
    let w = exp(-r2 * 2.5) * falloff * falloff;
    return vec4(w * in.weight, 0.0, 0.0, 0.0);
}
";

const COMPOSITE_WGSL: &str = r"
@group(0) @binding(0) var<uniform> u: Uniforms;
@group(0) @binding(1) var density: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
@vertex fn vs_main(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
    var pos = array<vec2<f32>, 3>(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0));
    let p = pos[vi];
    return vec4(p, 0.0, 1.0);
}
fn ramp(t: f32) -> vec4<f32> {
    let c0 = vec4(0.10, 0.35, 1.00, 0.30);
    let c1 = vec4(0.00, 0.85, 1.00, 0.50);
    let c2 = vec4(0.15, 1.00, 0.35, 0.70);
    let c3 = vec4(1.00, 0.90, 0.10, 0.85);
    let c4 = vec4(1.00, 0.15, 0.05, 1.00);
    var c: vec4<f32>;
    if (t < 0.25) { c = mix(c0, c1, t / 0.25); }
    else if (t < 0.50) { c = mix(c1, c2, (t - 0.25) / 0.25); }
    else if (t < 0.75) { c = mix(c2, c3, (t - 0.50) / 0.25); }
    else { c = mix(c3, c4, (t - 0.75) / 0.25); }
    // Alpha envelope (overrides the stop alphas): 0 at t=0 so the
    // density tail feathers instead of clipping at a hard edge,
    // quickly to ~0.35 by t=0.08 so isolated single-photo stops stay
    // visible at high max_density, then through the existing stops.
    if (t < 0.08) { c.a = 0.35 * smoothstep(0.0, 0.08, t); }
    else if (t < 0.25) { c.a = mix(0.35, 0.50, (t - 0.08) / 0.17); }
    else if (t < 0.50) { c.a = mix(0.50, 0.70, (t - 0.25) / 0.25); }
    else if (t < 0.75) { c.a = mix(0.70, 0.85, (t - 0.50) / 0.25); }
    else { c.a = mix(0.85, 1.00, (t - 0.75) / 0.25); }
    return c;
}
@fragment fn fs_main(@builtin(position) frag: vec4<f32>) -> @location(0) vec4<f32> {
    let uv = (frag.xy - vec2(u.rect_min_x, u.rect_min_y)) / vec2(u.rect_size_x, u.rect_size_y);
    if (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0) { discard; }
    let d = textureSample(density, samp, uv).r;
    if (d < 0.001) { discard; }
    let t = clamp(log(1.0 + d) / log(1.0 + u.max_density), 0.0, 1.0);
    var c = ramp(t);
    c.a *= u.opacity;
    if (c.a < 0.004) { discard; }
    return c;
}
";

struct HeatmapResources {
    accum_pipeline: wgpu::RenderPipeline,
    composite_pipeline: wgpu::RenderPipeline,
    accum_layout: wgpu::BindGroupLayout,
    composite_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniform_buffer: wgpu::Buffer,
    points_buffer: Option<wgpu::Buffer>,
    points_capacity: usize,
    density_texture: Option<wgpu::Texture>,
    density_view: Option<wgpu::TextureView>,
    density_size: [u32; 2],
    density_format: wgpu::TextureFormat,
    accum_bind_group: Option<wgpu::BindGroup>,
    composite_bind_group: Option<wgpu::BindGroup>,
}

impl HeatmapResources {
    fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let density_format = if device.adapter_info().backend == wgpu::Backend::Dx12 {
            wgpu::TextureFormat::R16Float
        } else {
            wgpu::TextureFormat::Rgba16Float
        };
        let uniform_layout_entry = wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(
                    std::mem::size_of::<HeatmapUniforms>() as u64
                ),
            },
            count: None,
        };
        let accum_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("heatmap_accum_layout"),
            entries: &[
                uniform_layout_entry,
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let composite_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("heatmap_composite_layout"),
            entries: &[
                uniform_layout_entry,
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let accum_layout_pipeline =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("heatmap_accum_pipeline_layout"),
                bind_group_layouts: &[Some(&accum_layout)],
                immediate_size: 0,
            });
        let composite_layout_pipeline =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("heatmap_composite_pipeline_layout"),
                bind_group_layouts: &[Some(&composite_layout)],
                immediate_size: 0,
            });

        let accum_frag = if density_format == wgpu::TextureFormat::R16Float {
            ACCUM_FRAG_R16
        } else {
            ACCUM_FRAG_RGBA
        };
        let accum_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("heatmap_accum"),
            source: wgpu::ShaderSource::Wgsl(
                format!("{UNIFORMS_WGSL}{ACCUM_VERTEX_WGSL}{accum_frag}").into(),
            ),
        });
        let composite_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("heatmap_composite"),
            source: wgpu::ShaderSource::Wgsl(format!("{UNIFORMS_WGSL}{COMPOSITE_WGSL}").into()),
        });

        let additive = Some(wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
        });
        let primitive = wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            strip_index_format: None,
            front_face: wgpu::FrontFace::Ccw,
            cull_mode: None,
            ..Default::default()
        };
        let accum_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("heatmap_accum"),
            layout: Some(&accum_layout_pipeline),
            vertex: wgpu::VertexState {
                module: &accum_shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            primitive,
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &accum_shader,
                entry_point: Some("fs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: density_format,
                    blend: additive,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let alpha_blend = Some(wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::SrcAlpha,
                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                operation: wgpu::BlendOperation::Add,
            },
        });
        let composite_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("heatmap_composite"),
            layout: Some(&composite_layout_pipeline),
            vertex: wgpu::VertexState {
                module: &composite_shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            primitive,
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &composite_shader,
                entry_point: Some("fs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: alpha_blend,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("heatmap_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });
        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("heatmap_uniforms"),
            size: std::mem::size_of::<HeatmapUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Self {
            accum_pipeline,
            composite_pipeline,
            accum_layout,
            composite_layout,
            sampler,
            uniform_buffer,
            points_buffer: None,
            points_capacity: 0,
            density_texture: None,
            density_view: None,
            density_size: [0, 0],
            density_format,
            accum_bind_group: None,
            composite_bind_group: None,
        }
    }

    fn ensure_density(&mut self, device: &wgpu::Device, size: [u32; 2]) {
        if self.density_size == size && self.density_view.is_some() {
            return;
        }
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("heatmap_density"),
            size: wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.density_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        self.density_view = Some(texture.create_view(&wgpu::TextureViewDescriptor::default()));
        self.density_texture = Some(texture);
        self.density_size = size;
        self.composite_bind_group = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("heatmap_composite"),
            layout: &self.composite_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.uniform_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(
                        self.density_view.as_ref().expect("view just created"),
                    ),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        }));
    }

    fn ensure_points_buffer(&mut self, device: &wgpu::Device, count: usize) {
        if self.points_capacity >= count && self.points_buffer.is_some() {
            return;
        }
        let capacity = count.max(self.points_capacity * 2).max(1024);
        self.points_buffer = Some(device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("heatmap_points"),
            size: (capacity * std::mem::size_of::<PointInstance>()) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        }));
        self.points_capacity = capacity;
        self.accum_bind_group = Some(
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("heatmap_accum"),
                layout: &self.accum_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.uniform_buffer.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: self
                            .points_buffer
                            .as_ref()
                            .expect("buffer just created")
                            .as_entire_binding(),
                    },
                ],
            }),
        );
    }
}

impl egui_wgpu::CallbackTrait for HeatmapPaint {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        screen_descriptor: &egui_wgpu::ScreenDescriptor,
        encoder: &mut wgpu::CommandEncoder,
        resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let ppp = screen_descriptor.pixels_per_point;
        let (rect_min, rect_size) = physical_rect(self.logical_rect, ppp);
        let tex_size = [
            ((rect_size[0] * 0.5) as u32).max(1),
            ((rect_size[1] * 0.5) as u32).max(1),
        ];

        let res = match resources.get_mut::<HeatmapResources>() {
            Some(res) => res,
            None => {
                resources.insert(HeatmapResources::new(device, self.target_format));
                resources
                    .get_mut::<HeatmapResources>()
                    .expect("heatmap resources just inserted")
            }
        };
        res.ensure_density(device, tex_size);
        res.ensure_points_buffer(device, self.points.len());

        // Physical-pixel uniforms: rect in framebuffer px, splat radius
        // in half-res texture px (logical radius * ppp / 2).
        let mut uniforms = self.uniforms;
        uniforms.rect_min = rect_min;
        uniforms.rect_size = rect_size;
        uniforms.viewport_size = [tex_size[0] as f32, tex_size[1] as f32];
        uniforms.point_radius_px = self.uniforms.point_radius_px * ppp * 0.5;
        queue.write_buffer(&res.uniform_buffer, 0, bytemuck::bytes_of(&uniforms));
        if let Some(buffer) = &res.points_buffer
            && !self.points.is_empty()
        {
            queue.write_buffer(buffer, 0, bytemuck::cast_slice(&self.points));
        }

        let Some(view) = &res.density_view else {
            return Vec::new();
        };
        let Some(bind_group) = &res.accum_bind_group else {
            return Vec::new();
        };
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("heatmap_accumulate"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&res.accum_pipeline);
            pass.set_bind_group(0, bind_group, &[]);
            pass.draw(0..6, 0..self.points.len() as u32);
        }
        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        resources: &egui_wgpu::CallbackResources,
    ) {
        let Some(res) = resources.get::<HeatmapResources>() else {
            return;
        };
        let Some(bind_group) = &res.composite_bind_group else {
            return;
        };
        render_pass.set_pipeline(&res.composite_pipeline);
        render_pass.set_bind_group(0, bind_group, &[]);
        render_pass.draw(0..3, 0..1);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ACCUM_FRAG_R16, ACCUM_FRAG_RGBA, COMPOSITE_WGSL, HeatmapUniforms, PointInstance,
        estimate_dmax, heatmap_opacity, markers_opacity, physical_rect, point_radius_px,
    };
    use crate::map::MapLayerMode;

    #[test]
    fn auto_opacity_bands_crossfade_11_to_13() {
        // Pure heatmap below the crossfade, pure markers above it.
        assert_eq!(heatmap_opacity(10.5, MapLayerMode::Auto), 1.0);
        assert_eq!(markers_opacity(10.5, MapLayerMode::Auto), 0.0);
        assert_eq!(heatmap_opacity(11.0, MapLayerMode::Auto), 1.0);
        assert_eq!(markers_opacity(11.0, MapLayerMode::Auto), 0.0);
        assert_eq!(heatmap_opacity(12.0, MapLayerMode::Auto), 0.5);
        assert_eq!(markers_opacity(12.0, MapLayerMode::Auto), 0.5);
        assert_eq!(heatmap_opacity(13.0, MapLayerMode::Auto), 0.0);
        assert_eq!(markers_opacity(13.0, MapLayerMode::Auto), 1.0);
        assert_eq!(heatmap_opacity(14.0, MapLayerMode::Auto), 0.0);
        assert_eq!(markers_opacity(14.0, MapLayerMode::Auto), 1.0);
    }

    #[test]
    fn layer_mode_overrides_ignore_zoom() {
        for zoom in [10.5, 12.0, 14.0] {
            assert_eq!(heatmap_opacity(zoom, MapLayerMode::Heat), 1.0);
            assert_eq!(markers_opacity(zoom, MapLayerMode::Heat), 0.0);
            assert_eq!(heatmap_opacity(zoom, MapLayerMode::Pins), 0.0);
            assert_eq!(markers_opacity(zoom, MapLayerMode::Pins), 1.0);
        }
    }

    #[test]
    fn auto_opacities_are_complementary_and_monotonic() {
        let mut previous_heat = f32::INFINITY;
        let mut previous_markers = 0.0f32;
        for step in 0..=40 {
            let zoom = step as f64 * 0.5;
            let heat = heatmap_opacity(zoom, MapLayerMode::Auto);
            let markers = markers_opacity(zoom, MapLayerMode::Auto);
            assert!(
                (heat + markers - 1.0).abs() < 0.001,
                "z{zoom}: heat {heat} + markers {markers} != 1"
            );
            assert!(heat <= previous_heat, "z{zoom}: heat rose");
            assert!(markers >= previous_markers, "z{zoom}: markers fell");
            previous_heat = heat;
            previous_markers = markers;
        }
    }

    #[test]
    fn point_radius_is_monotonic_and_clamped() {
        assert_eq!(point_radius_px(10.0), 20.0);
        assert_eq!(point_radius_px(20.0), 56.0);
        let mut previous = 0.0f32;
        for step in 0..=40 {
            let radius = point_radius_px(step as f64 * 0.5);
            assert!((20.0..=56.0).contains(&radius), "step {step}: {radius}");
            assert!(radius >= previous, "step {step}: {radius} < {previous}");
            previous = radius;
        }
    }

    #[test]
    fn shaders_use_feathered_kernel_and_alpha_fade() {
        // Kernel reaches exact zero (C1: zero value and slope) at the
        // rim instead of truncating at exp(-3.5) ~= 0.03 — the hard
        // disc edge that made cluster fringes look scalloped.
        assert!(ACCUM_FRAG_R16.contains("exp(-r2 * 2.5) * falloff * falloff"));
        assert!(ACCUM_FRAG_RGBA.contains("exp(-r2 * 2.5) * falloff * falloff"));
        // Composite: low density discard (tail not clipped early),
        // alpha envelope 0 at t=0 reaching ~0.35 by t=0.08 (isolated
        // stops stay visible at high d_max), final-alpha discard.
        assert!(COMPOSITE_WGSL.contains("d < 0.001"));
        assert!(COMPOSITE_WGSL.contains("0.35 * smoothstep(0.0, 0.08, t)"));
        assert!(COMPOSITE_WGSL.contains("c.a < 0.004"));
    }

    #[test]
    fn estimate_dmax_floors_and_grows() {
        assert_eq!(estimate_dmax(0), 6.0);
        assert!(estimate_dmax(2000) > estimate_dmax(15));
        assert_eq!(estimate_dmax(1_000_000), 512.0);
        // 245-photo trip folder: sqrt(245)*1.5 ≈ 23.5 — low enough that a
        // dense stop (density ~5-10) reaches yellow/red on the log ramp
        // while a single photo (density 1) stays soft blue.
        let dmax = estimate_dmax(245);
        assert!((dmax - 23.5).abs() < 0.6, "dmax(245)={dmax}");
        let t = |d: f32| (1.0 + d).ln() / (1.0 + dmax).ln();
        assert!(t(1.0) < 0.25, "single photo stays blue: t={}", t(1.0));
        assert!(t(6.0) >= 0.5, "dense stop reaches yellow: t={}", t(6.0));
        assert!(t(14.0) >= 0.75, "densest stop reaches red: t={}", t(14.0));
    }

    #[test]
    fn physical_rect_scales_min_and_size() {
        let rect = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(100.0, 50.0));
        let (min, size) = physical_rect(rect, 1.5);
        assert_eq!(min, [15.0, 30.0]);
        assert_eq!(size, [150.0, 75.0]);
    }

    #[test]
    fn points_for_viewport_caches_and_respects_filters() {
        use crate::map::spatial::{GeoPhoto, SpatialIndex, latlon_to_mercator};
        use std::path::PathBuf;
        use std::sync::Arc;

        let mut index = SpatialIndex::new();
        for (name, ts) in [("a.jpg", 100), ("b.jpg", 300)] {
            index.push(GeoPhoto {
                path: PathBuf::from(name),
                lat: 48.858333,
                lon: 2.294444,
                mercator: latlon_to_mercator(48.858333, 2.294444),
                timestamp: ts,
                orientation: 1,
            });
        }
        let merc = latlon_to_mercator(48.858333, 2.294444);
        let min = [merc[0] - 0.001, merc[1] - 0.001];
        let max = [merc[0] + 0.001, merc[1] + 0.001];
        let mut key = None;
        let mut cached = Arc::new(Vec::new());

        let first =
            super::points_for_viewport(&index, min, max, (0, 1000), 1, &mut key, &mut cached);
        assert_eq!(first.len(), 2);
        let second =
            super::points_for_viewport(&index, min, max, (0, 1000), 1, &mut key, &mut cached);
        assert!(Arc::ptr_eq(&first, &second), "unchanged inputs reuse cache");

        let third =
            super::points_for_viewport(&index, min, max, (0, 1000), 2, &mut key, &mut cached);
        assert!(!Arc::ptr_eq(&first, &third), "generation bump rebuilds");

        let filtered =
            super::points_for_viewport(&index, min, max, (400, 500), 2, &mut key, &mut cached);
        assert!(filtered.is_empty(), "time range excludes both photos");
    }

    #[test]
    fn gpu_structs_have_expected_layout() {
        assert_eq!(std::mem::size_of::<PointInstance>(), 16);
        assert_eq!(std::mem::size_of::<HeatmapUniforms>() % 16, 0);
    }
}
