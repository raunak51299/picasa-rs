//! wgpu device, surface, photo textures, and egui overlay rendering.

mod mipmap;
mod quad_pipeline;

use std::sync::Arc;

use anyhow::{Context, Result};
use egui_wgpu::{Renderer as EguiRenderer, RendererOptions, ScreenDescriptor};
use winit::dpi::PhysicalSize;
use winit::window::Window;

use crate::loader::decoder::{DecodedFit, FullImage};
use mipmap::MipmapGenerator;
use quad_pipeline::{PhotoUniforms, QuadPipelines, ShadowUniforms};

const DIM_BACKDROP_ALPHA: f64 = 0.75;
const PHOTO_TEXTURE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

/// Device limits this viewer actually needs, derived from the
/// adapter's: wgpu's defaults everywhere (no storage buffers or push
/// constants are used anywhere, including egui-wgpu), except the 2D
/// texture dimension, which keeps the adapter's maximum so large
/// photos are not silently capped at the 8192px default on adapters
/// that support more. Requesting the adapter maximum for everything
/// (`adapter.limits()`) also permits absurd buffer/texture-array
/// sizes the driver then has to budget bookkeeping for.
fn requested_limits(adapter_limits: &wgpu::Limits) -> wgpu::Limits {
    wgpu::Limits {
        max_texture_dimension_2d: adapter_limits.max_texture_dimension_2d,
        ..wgpu::Limits::default()
    }
}

/// One GPU texture level (a photo's fit or full level), with its sampled
/// bind group. `opaque` is true when every texel's alpha is 255, which
/// fill/blend decisions downstream may rely on.
pub struct PhotoTexture {
    pub width: u32,
    pub height: u32,
    pub opaque: bool,
    _texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
}

impl Drop for PhotoTexture {
    fn drop(&mut self) {
        // Return the allocation immediately instead of waiting for the last
        // in-flight submission that referenced it.
        self._texture.destroy();
    }
}

/// Pure level choice behind [`GpuPhoto::level`], generic so the selection
/// matrix is testable without a GPU device: the full level only when it
/// exists *and* was requested, otherwise the fit level.
fn select_level<'a, T>(fit: &'a T, full: &'a Option<T>, use_full: bool) -> &'a T {
    match (use_full, full) {
        (true, Some(full)) => full,
        _ => fit,
    }
}

/// Whether every RGBA pixel is fully opaque. A buffer that does not form
/// whole pixels is judged on its whole-pixel prefix; callers validate the
/// exact length before upload, so this only sees well-formed buffers.
fn rgba_is_opaque(rgba: &[u8]) -> bool {
    rgba.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 255)
}

pub struct GpuPhoto {
    /// EXIF-oriented dimensions.
    pub display_width: u32,
    pub display_height: u32,
    /// Raw texture dimensions of the fit level, before EXIF orientation.
    pub texture_width: u32,
    pub texture_height: u32,
    uv_row0: [f32; 2],
    uv_row1: [f32; 2],
    uv_offset: [f32; 2],
    fit: PhotoTexture,
    full: Option<PhotoTexture>,
}

impl GpuPhoto {
    /// The texture level to draw: `full` when present and `use_full` was
    /// requested, otherwise `fit`.
    pub fn level(&self, use_full: bool) -> &PhotoTexture {
        select_level(&self.fit, &self.full, use_full)
    }

    /// Whether the level [`GpuPhoto::level`] would select is fully opaque.
    // Retained level-query API from the fit/full split; no current
    // caller (the draw path blends by draw alpha, not texel opacity),
    // but `update_photo` keeps the underlying flag current for it.
    #[allow(dead_code)]
    pub fn opaque_level(&self, use_full: bool) -> bool {
        self.level(use_full).opaque
    }

    /// Whether a full-resolution level has been attached.
    pub fn has_full(&self) -> bool {
        self.full.is_some()
    }

    /// Raw texture dimensions of the full level, when present (used for
    /// retained-memory accounting; the fit level is `texture_width` /
    /// `texture_height`).
    pub fn full_dimensions(&self) -> Option<(u32, u32)> {
        self.full.as_ref().map(|full| (full.width, full.height))
    }
}

pub struct PhotoDraw<'a> {
    pub photo: &'a GpuPhoto,
    /// Draw the full-resolution level when present (zoomed past fit);
    /// falls back to the fit level inside [`GpuPhoto::level`].
    pub use_full: bool,
    pub center: [f32; 2],
    pub half_size: [f32; 2],
    pub angle: f32,
    pub alpha: f32,
}

fn photo_uniforms(
    draw: &PhotoDraw<'_>,
    gamma_target: bool,
    screen_size: [f32; 2],
) -> PhotoUniforms {
    PhotoUniforms {
        center: draw.center,
        half_size: draw.half_size,
        angle: draw.angle,
        alpha: draw.alpha,
        gamma: if gamma_target { 1.0 } else { 0.0 },
        _pad: 0.0,
        screen_size,
        uv_row0: draw.photo.uv_row0,
        uv_row1: draw.photo.uv_row1,
        uv_offset: draw.photo.uv_offset,
    }
}

pub struct Renderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    format: wgpu::TextureFormat,
    transparent: bool,
    backdrop_alpha: f64,
    /// Solid clear color overriding the transparent/opaque backdrop when set
    /// (windowed-mode solid black/white backdrop styles).
    solid_backdrop: Option<wgpu::Color>,
    gamma_target: bool,
    max_texture_side: u32,
    gpu_name: String,
    quad: QuadPipelines,
    mipmaps: MipmapGenerator,
    /// Created lazily so the first photo can be presented before egui's
    /// shader pipeline and font atlas are ready.
    egui_renderer: Option<EguiRenderer>,
    /// True while the window has no drawable client area, such as when it is
    /// minimized. The surface keeps its last valid configuration and frames
    /// are skipped until a real size returns.
    suspended: bool,
}

impl Renderer {
    pub fn new(window: Arc<Window>) -> Result<Self> {
        let size = window.inner_size();
        let width = size.width.max(1);
        let height = size.height.max(1);

        // DX12 is the best-behaved backend on Windows here: the Intel Vulkan
        // driver crashes inside vkCreateDevice, and DXGI exposes transparent
        // composition modes that Vulkan on this machine does not.
        #[cfg(target_os = "windows")]
        let backends = wgpu::Backends::DX12;
        #[cfg(not(target_os = "windows"))]
        let backends = wgpu::Backends::PRIMARY;

        // A DirectComposition-backed swapchain is the only DX12 presentation
        // path that advertises alpha composition modes. With it, the dimmed
        // backdrop is blended with the desktop instead of covering it.
        #[cfg(target_os = "windows")]
        let backend_options = {
            let mut options = wgpu::BackendOptions::from_env_or_default();
            options.dx12.presentation_system = wgpu::Dx12SwapchainKind::DxgiFromVisual;
            log::info!("presentation: DirectComposition visual (transparent swapchain)");
            options
        };
        #[cfg(not(target_os = "windows"))]
        let backend_options = wgpu::BackendOptions::from_env_or_default();

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            backend_options,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        log::info!(
            "startup[{:.1}ms]: wgpu instance created",
            crate::startup_ms()
        );

        let surface = instance
            .create_surface(window)
            .context("could not create a wgpu surface for the window")?;
        log::info!(
            "startup[{:.1}ms]: wgpu surface created",
            crate::startup_ms()
        );

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            // The Intel iGPU DX12 driver intermittently corrupts the font
            // atlas (stray solid boxes under glyph descenders); a discrete GPU
            // renders it correctly. Without one this still picks the iGPU.
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .context("no compatible GPU adapter was found")?;
        log::info!("startup[{:.1}ms]: adapter selected", crate::startup_ms());

        let adapter_info = adapter.get_info();
        log::info!(
            "using GPU: {} ({:?}, {:?})",
            adapter_info.name,
            adapter_info.backend,
            adapter_info.device_type
        );

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("picasa-rs-device"),
            required_limits: requested_limits(&adapter.limits()),
            // Our allocations are upload-once/read-many textures and a
            // handful of tiny uniform buffers: tell wgpu to budget
            // memory for that pattern instead of its latency-tuned
            // default.
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        }))
        .context("could not create a wgpu device")?;
        // Surface validation errors as logs instead of wgpu's default
        // debug panic / release silence, so a driver quirk degrades the
        // affected draw rather than taking the viewer down with it.
        device.on_uncaptured_error(std::sync::Arc::new(|error: wgpu::Error| {
            log::error!("wgpu validation error: {error}");
        }));
        log::info!("startup[{:.1}ms]: device created", crate::startup_ms());

        let capabilities = surface.get_capabilities(&adapter);
        if capabilities.formats.is_empty() {
            anyhow::bail!("the window surface has no supported texture formats");
        }

        // Prefer a non-sRGB surface: egui expects gamma-space output, and the
        // photo shader encodes gamma itself when the target is not sRGB.
        let format = capabilities
            .formats
            .iter()
            .copied()
            .find(|format| !format.is_srgb())
            .unwrap_or(capabilities.formats[0]);

        let mut config = surface
            .get_default_config(&adapter, width, height)
            .context("the surface is not compatible with the selected adapter")?;
        config.format = format;
        config.width = width;
        config.height = height;
        config.desired_maximum_frame_latency = 2;
        config.present_mode = if capabilities
            .present_modes
            .contains(&wgpu::PresentMode::Fifo)
        {
            wgpu::PresentMode::Fifo
        } else {
            *capabilities
                .present_modes
                .first()
                .unwrap_or(&wgpu::PresentMode::Fifo)
        };

        // PreMultiplied is the only transparent mode whose blend semantics
        // match both our photo shader and egui's premultiplied output. If the
        // compositor cannot do it, fall back to an opaque dark backdrop.
        let transparent = capabilities
            .alpha_modes
            .contains(&wgpu::CompositeAlphaMode::PreMultiplied);
        config.alpha_mode = if transparent {
            wgpu::CompositeAlphaMode::PreMultiplied
        } else {
            log::warn!("compositor does not support PreMultiplied alpha; using an opaque backdrop");
            wgpu::CompositeAlphaMode::Opaque
        };

        surface.configure(&device, &config);
        log::info!("startup[{:.1}ms]: surface configured", crate::startup_ms());

        let quad = QuadPipelines::new(&device, format);
        log::info!(
            "startup[{:.1}ms]: quad pipelines ready",
            crate::startup_ms()
        );
        let mipmaps = MipmapGenerator::new(&device, PHOTO_TEXTURE_FORMAT);
        log::info!(
            "startup[{:.1}ms]: photo pipelines ready",
            crate::startup_ms()
        );
        let max_texture_side = device.limits().max_texture_dimension_2d;

        log::info!(
            "surface: {:?}, alpha mode {:?}, transparent={}, max texture {}px",
            format,
            config.alpha_mode,
            transparent,
            max_texture_side
        );

        // A window launched minimized/zero-sized starts suspended (like
        // `resize` would leave it) instead of presenting a 1x1 frame.
        let suspended = !has_drawable_area(PhysicalSize::new(config.width, config.height));

        Ok(Self {
            device,
            queue,
            surface,
            config,
            format,
            transparent,
            backdrop_alpha: DIM_BACKDROP_ALPHA,
            solid_backdrop: None,
            gamma_target: !format.is_srgb(),
            max_texture_side,
            gpu_name: adapter_info.name.clone(),
            quad,
            mipmaps,
            egui_renderer: None,
            suspended,
        })
    }

    pub fn max_texture_side(&self) -> u32 {
        self.max_texture_side
    }

    /// Name of the GPU adapter selected at creation (for the About tab).
    pub fn gpu_name(&self) -> &str {
        &self.gpu_name
    }

    /// Size of the currently configured surface, in pixels. Rendering must
    /// use this rather than the window size so egui's scissor always matches
    /// the render target, even when a redraw arrives before its resize event.
    pub fn surface_size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    /// Opacity of the desktop scrim behind the photo, from 0.0 to 1.0.
    pub fn set_backdrop_alpha(&mut self, alpha: f32) {
        self.backdrop_alpha = f64::from(alpha.clamp(0.0, 1.0));
    }

    /// Solid backdrop clear color, or `None` for the scrim/opaque branches.
    pub fn set_solid_backdrop(&mut self, color: Option<wgpu::Color>) {
        self.solid_backdrop = color;
    }

    /// Surface format egui draws into (for egui-wgpu paint callbacks
    /// that build their own pipelines for the same render pass).
    pub fn surface_format(&self) -> wgpu::TextureFormat {
        self.format
    }

    fn ensure_egui(&mut self) {
        if self.egui_renderer.is_some() {
            return;
        }

        let start = std::time::Instant::now();
        self.egui_renderer = Some(EguiRenderer::new(
            &self.device,
            self.format,
            RendererOptions::default(),
        ));
        log::info!(
            "egui renderer ready in {:.1}ms",
            start.elapsed().as_secs_f64() * 1000.0
        );
    }

    pub fn resize(&mut self, size: PhysicalSize<u32>) {
        if !has_drawable_area(size) {
            // A minimized window reports a zero-sized client area. Keep the
            // surface at its last valid size and skip frames; reconfiguring
            // at the 1x1 clamp would make the next scissor, which is built
            // for the previous frame size, invalid.
            self.suspended = true;
            return;
        }
        self.suspended = false;
        if size.width == self.config.width && size.height == self.config.height {
            return;
        }
        self.config.width = size.width;
        self.config.height = size.height;
        self.surface.configure(&self.device, &self.config);
    }

    /// Create a GPU texture (with mipmaps and sampled bind group) from any
    /// decoded image's raw RGBA pixels. Used for both the fit and full
    /// levels of a photo. Takes the image by value so the CPU pixel
    /// buffer is dropped the moment the upload copies it to the GPU
    /// (see `create_texture_rgba`) instead of lingering in the caller.
    pub fn create_texture(&self, img: FullImage) -> Result<PhotoTexture> {
        if let Some(problem) =
            texture_buffer_problem(img.width, img.height, img.width, img.height, img.rgba.len())
        {
            anyhow::bail!("photo {}x{} rejected: {problem}", img.width, img.height);
        }
        self.create_texture_rgba(img.rgba, img.width, img.height, "photo_texture")
    }

    fn create_texture_rgba(
        &self,
        rgba: Vec<u8>,
        width: u32,
        height: u32,
        label: &'static str,
    ) -> Result<PhotoTexture> {
        if let Some(problem) = texture_buffer_problem(width, height, width, height, rgba.len()) {
            anyhow::bail!("texture {width}x{height} rejected: {problem}");
        }
        let t0 = std::time::Instant::now();
        let mip_level_count = width.max(height).max(1).ilog2() + 1;
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };

        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size,
            mip_level_count,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: PHOTO_TEXTURE_FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });

        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4 * width),
                rows_per_image: Some(height),
            },
            size,
        );
        // write_texture copies into a staging buffer before returning,
        // so the CPU pixels are dead weight from here on: free them
        // before mip generation instead of holding tens of MB during it.
        let opaque = rgba_is_opaque(&rgba);
        drop(rgba);

        let t_upload = t0.elapsed();
        self.mipmaps
            .generate(&self.device, &self.queue, &texture, mip_level_count);
        let t_mips = t0.elapsed();

        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("photo_texture_bind_group"),
            layout: &self.quad.texture_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.quad.sampler),
                },
            ],
        });

        log::debug!(
            "create_texture {}x{} ({}): upload {:?}, mips {:?}, total {:?}",
            width,
            height,
            label,
            t_upload,
            t_mips - t_upload,
            t0.elapsed()
        );

        Ok(PhotoTexture {
            width,
            height,
            opaque,
            _texture: texture,
            bind_group,
        })
    }

    /// Create a photo from a decode-to-fit level: the fit texture is the
    /// level's own dimensions, while `display_*` are the oriented
    /// *source* dimensions so the camera framing matches the native
    /// image (and a later full level never pops it). The UV transform
    /// depends only on orientation, so it comes from a tiny `FullImage`
    /// shim carrying the source dimensions and no pixels.
    pub fn create_photo_from_fit(&self, fit: DecodedFit) -> Result<GpuPhoto> {
        let DecodedFit {
            path,
            rgba,
            width,
            height,
            source_width,
            source_height,
            orientation,
        } = fit;
        let texture = self.create_texture_rgba(rgba, width, height, "photo_texture")?;
        let shim = FullImage {
            path,
            rgba: Vec::new(),
            width: source_width,
            height: source_height,
            orientation,
        };
        let (uv_row0, uv_row1, uv_offset) = shim.uv_transform();
        let (display_width, display_height) = shim.display_size();

        Ok(GpuPhoto {
            display_width,
            display_height,
            texture_width: width,
            texture_height: height,
            uv_row0,
            uv_row1,
            uv_offset,
            fit: texture,
            full: None,
        })
    }

    /// Attach (or replace) the full-resolution level of an existing photo.
    /// Display dimensions are left untouched so a late full level can never
    /// pop the camera framing; `texture_width`/`texture_height` keep
    /// describing the fit level.
    pub fn add_full_level(&self, photo: &mut GpuPhoto, full: FullImage) -> Result<()> {
        // The full level keeps its mip chain: it is also drawn
        // minified on the way back out from 1:1 toward fit, where a
        // mip-less level aliases badly (measured 5.6x high-frequency
        // energy at 26% zoom in Step 2b of the RAM work).
        photo.full = Some(self.create_texture(full)?);
        Ok(())
    }

    /// Replace the pixels of a photo's fit texture, keeping its bind group
    /// and dimensions (the full level, if any, is untouched). Used for
    /// animation frames; the caller must pass the texture's exact
    /// dimensions.
    pub fn update_photo(&self, photo: &mut GpuPhoto, rgba: &[u8], width: u32, height: u32) {
        if let Some(problem) = texture_buffer_problem(
            photo.texture_width,
            photo.texture_height,
            width,
            height,
            rgba.len(),
        ) {
            log::error!("skipping frame upload: {problem}");
            return;
        }

        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &photo.fit._texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4 * width),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );

        let mip_level_count = width.max(height).max(1).ilog2() + 1;
        self.mipmaps.generate(
            &self.device,
            &self.queue,
            &photo.fit._texture,
            mip_level_count,
        );
        // The new frame replaces the fit pixels wholesale, so its
        // opacity replaces whatever the previous frame (or still)
        // reported.
        photo.fit.opaque = rgba_is_opaque(rgba);
    }

    /// Draw one frame. `paint_jobs` must already be tessellated by egui.
    ///
    /// Returns whether a frame was actually submitted to the surface. Surface
    /// acquisition can decline a frame (occluded, timed out, or reconfigured),
    /// and callers must not treat that as content on screen.
    pub fn render(
        &mut self,
        photo: Option<PhotoDraw<'_>>,
        underlay: Option<PhotoDraw<'_>>,
        paint_jobs: &[egui::ClippedPrimitive],
        mut textures_delta: egui::TexturesDelta,
        screen: ScreenDescriptor,
    ) -> Result<bool> {
        // Consume the deltas up front: egui 0.37 panics if a TexturesDelta
        // with pending set/free entries is dropped, including on early returns.
        if !paint_jobs.is_empty()
            || !textures_delta.set.is_empty()
            || !textures_delta.free.is_empty()
        {
            self.ensure_egui();
        }
        if let Some(egui_renderer) = self.egui_renderer.as_mut() {
            for (id, deltas) in &textures_delta.set {
                for delta in deltas {
                    egui_renderer.update_texture(&self.device, &self.queue, *id, delta);
                }
            }
            textures_delta.set.clear();
            for id in &textures_delta.free {
                egui_renderer.free_texture(id);
            }
            textures_delta.free.clear();
        }

        if self.suspended {
            return Ok(false);
        }

        let mut suboptimal = false;
        let surface_texture = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture) => texture,
            wgpu::CurrentSurfaceTexture::Suboptimal(texture) => {
                suboptimal = true;
                texture
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(false);
            }
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&self.device, &self.config);
                return Ok(false);
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                log::warn!("surface lost; reconfiguring");
                self.surface.configure(&self.device, &self.config);
                return Ok(false);
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                anyhow::bail!("wgpu validation error while acquiring the surface texture");
            }
        };

        let view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame_encoder"),
            });

        let user_command_buffers = match self.egui_renderer.as_mut() {
            Some(egui_renderer) => egui_renderer.update_buffers(
                &self.device,
                &self.queue,
                &mut encoder,
                paint_jobs,
                &screen,
            ),
            None => Vec::new(),
        };

        let screen_size = [
            screen.size_in_pixels[0] as f32,
            screen.size_in_pixels[1] as f32,
        ];
        if let Some(draw) = &underlay {
            let uniforms = photo_uniforms(draw, self.gamma_target, screen_size);
            self.quad.write_underlay(&self.queue, &uniforms);
        }
        if let Some(draw) = &photo {
            let uniforms = photo_uniforms(draw, self.gamma_target, screen_size);
            self.quad.write_photo(&self.queue, &uniforms);
        }
        // The shadow follows the topmost photo actually drawn: the
        // main photo when present, otherwise the crossfade underlay.
        // A wide, low-alpha penumbra reads as a soft shadow rather
        // than a dark halo around the photo.
        if let Some(draw) = photo.as_ref().or(underlay.as_ref()) {
            let expand = (draw.half_size[0].min(draw.half_size[1]) * 0.55).clamp(28.0, 72.0);
            let shadow = ShadowUniforms {
                center: [draw.center[0], draw.center[1] + 14.0],
                half_size: draw.half_size,
                angle: draw.angle,
                expand,
                alpha: 0.38 * draw.alpha,
                radius: 10.0,
                screen_size,
                _pad: [0.0; 2],
            };
            self.quad.write_shadow(&self.queue, &shadow);
        }

        let clear = if let Some(color) = self.solid_backdrop {
            color
        } else if self.transparent {
            wgpu::Color {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: self.backdrop_alpha,
            }
        } else {
            wgpu::Color {
                r: 0.015,
                g: 0.015,
                b: 0.02,
                a: 1.0,
            }
        };

        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("photo_pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(clear),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                })
                .forget_lifetime();

            if photo.is_some() || underlay.is_some() {
                pass.set_pipeline(&self.quad.shadow_pipeline);
                pass.set_bind_group(0, self.quad.shadow_bind_group(), &[]);
                pass.draw(0..6, 0..1);
            }
            // The previous photo (underlay, opaque) is drawn first,
            // beneath the main photo, so the translucent scrim never
            // shows through the photo area while loading.
            if let Some(draw) = &underlay {
                pass.set_pipeline(&self.quad.photo_pipeline);
                pass.set_bind_group(0, self.quad.underlay_bind_group(), &[]);
                pass.set_bind_group(1, &draw.photo.level(draw.use_full).bind_group, &[]);
                pass.draw(0..6, 0..1);
            }
            if let Some(draw) = &photo {
                pass.set_pipeline(&self.quad.photo_pipeline);
                pass.set_bind_group(0, self.quad.photo_bind_group(), &[]);
                pass.set_bind_group(1, &draw.photo.level(draw.use_full).bind_group, &[]);
                pass.draw(0..6, 0..1);
            }

            if let Some(egui_renderer) = self.egui_renderer.as_ref() {
                egui_renderer.render(&mut pass, paint_jobs, &screen);
            }
        }

        if !user_command_buffers.is_empty() {
            self.queue.submit(user_command_buffers);
        }
        self.queue.submit(Some(encoder.finish()));
        self.queue.present(surface_texture);
        if suboptimal {
            // The frame was presented, but the swapchain wants a
            // reconfigure (size/format drift); apply it now so the next
            // frame is optimal instead of waiting for an Outdated.
            self.surface.configure(&self.device, &self.config);
        }

        Ok(true)
    }
}

/// Validate that `rgba_len` bytes exactly back a `width`x`height` RGBA
/// texture of `texture_width`x`texture_height`. Runtime-checked (not
/// `debug_assert`): a mismatched upload is a wgpu validation error —
/// panic in debug builds, silent corruption risk in release — whereas
/// callers here can degrade (skip the frame / fail the photo) instead.
/// `None` means the buffer is exact.
fn texture_buffer_problem(
    texture_width: u32,
    texture_height: u32,
    width: u32,
    height: u32,
    rgba_len: usize,
) -> Option<&'static str> {
    if texture_width == 0 || texture_height == 0 || width == 0 || height == 0 {
        return Some("zero-sized texture");
    }
    if width != texture_width || height != texture_height {
        return Some("frame dimensions do not match the texture");
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    match expected {
        None => Some("texture dimensions overflow"),
        Some(expected) if rgba_len != expected => {
            Some("pixel buffer length does not match texture dimensions")
        }
        Some(_) => None,
    }
}

/// True when a client area is large enough to hold a frame. A minimized
/// window reports zero (or, through the 1x1 clamp, one) pixels per side.
fn has_drawable_area(size: PhysicalSize<u32>) -> bool {
    size.width > 1 && size.height > 1
}

#[cfg(test)]
mod tests {
    use super::{
        has_drawable_area, requested_limits, rgba_is_opaque, select_level, texture_buffer_problem,
    };
    use winit::dpi::PhysicalSize;

    #[test]
    fn requested_limits_keep_only_the_texture_ceiling_from_the_adapter() {
        let adapter = wgpu::Limits {
            max_texture_dimension_2d: 16384,
            max_buffer_size: 1 << 62,
            max_storage_buffer_binding_size: 1 << 30,
            ..wgpu::Limits::default()
        };
        let requested = requested_limits(&adapter);
        // The one raised ceiling: large photos stay uncapped.
        assert_eq!(requested.max_texture_dimension_2d, 16384);
        // Everything else falls back to wgpu's conservative defaults
        // rather than the adapter's permissive maxima.
        let defaults = wgpu::Limits::default();
        assert_eq!(requested.max_buffer_size, defaults.max_buffer_size);
        assert_eq!(
            requested.max_storage_buffer_binding_size,
            defaults.max_storage_buffer_binding_size
        );
        assert_eq!(requested.max_bind_groups, defaults.max_bind_groups);
    }

    #[test]
    fn a_minimized_window_has_no_drawable_area() {
        assert!(!has_drawable_area(PhysicalSize::new(0, 0)));
        assert!(!has_drawable_area(PhysicalSize::new(0, 1080)));
        assert!(!has_drawable_area(PhysicalSize::new(1920, 0)));
        assert!(!has_drawable_area(PhysicalSize::new(1, 1)));
    }

    #[test]
    fn texture_buffer_problem_catches_mismatches() {
        // Exact fit is fine.
        assert_eq!(texture_buffer_problem(4, 2, 4, 2, 32), None);
        // Buffer length mismatch.
        assert!(texture_buffer_problem(4, 2, 4, 2, 31).is_some());
        assert!(texture_buffer_problem(4, 2, 4, 2, 33).is_some());
        // Frame dimensions differ from the texture (the animation path).
        assert!(texture_buffer_problem(4, 2, 2, 2, 16).is_some());
        assert!(texture_buffer_problem(4, 2, 4, 3, 48).is_some());
        // Zero-sized anything.
        assert!(texture_buffer_problem(0, 2, 0, 2, 0).is_some());
        assert!(texture_buffer_problem(4, 2, 4, 0, 0).is_some());
    }

    #[test]
    fn a_real_window_has_a_drawable_area() {
        assert!(has_drawable_area(PhysicalSize::new(2, 2)));
        assert!(has_drawable_area(PhysicalSize::new(800, 600)));
        assert!(has_drawable_area(PhysicalSize::new(1920, 1080)));
    }

    #[test]
    fn level_selection_prefers_full_only_when_requested_and_present() {
        let fit = String::from("fit");
        let full = Some(String::from("full"));
        let absent: Option<String> = None;
        assert_eq!(select_level(&fit, &full, true).as_str(), "full");
        assert_eq!(select_level(&fit, &full, false).as_str(), "fit");
        assert_eq!(select_level(&fit, &absent, true).as_str(), "fit");
        assert_eq!(select_level(&fit, &absent, false).as_str(), "fit");
    }

    #[test]
    fn rgba_opacity_requires_every_alpha_to_be_255() {
        assert!(rgba_is_opaque(&[1, 2, 3, 255, 4, 5, 6, 255]));
        assert!(!rgba_is_opaque(&[1, 2, 3, 255, 4, 5, 6, 254]));
        assert!(!rgba_is_opaque(&[0, 0, 0, 0]));
    }
}
