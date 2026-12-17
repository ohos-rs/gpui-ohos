use super::{
    presentation::Presentation,
    wgpu_atlas::WgpuAtlas,
    wgpu_context::{DeviceErrorState, WgpuContext},
};
#[cfg(feature = "fast")]
#[path = "fast/mod.rs"]
mod fast;

use bytemuck::{Pod, Zeroable};
use gpui::{
    get_gamma_correction_ratios, Bounds, DevicePixels, GpuSpecs, MonochromeSprite, PathCurve,
    PathPaint, PathTile, PolychromeSprite, Quad, ScaledPixels, Scene, Shadow, Size, Underline,
};
#[cfg(not(feature = "fast"))]
use gpui::{AtlasTextureId, PrimitiveBatch};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
#[cfg(not(feature = "fast"))]
use std::cell::RefCell;
use std::num::NonZeroU64;
#[cfg(not(feature = "fast"))]
use std::ops::Range;
use std::sync::Arc;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct GlobalParams {
    viewport_size: [f32; 2],
    premultiplied_alpha: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct PodBounds {
    origin: [f32; 2],
    size: [f32; 2],
}

impl From<Bounds<ScaledPixels>> for PodBounds {
    fn from(bounds: Bounds<ScaledPixels>) -> Self {
        Self {
            origin: [bounds.origin.x.0, bounds.origin.y.0],
            size: [bounds.size.width.0, bounds.size.height.0],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct GammaParams {
    gamma_ratios: [f32; 4],
    grayscale_enhanced_contrast: f32,
    subpixel_enhanced_contrast: f32,
    _pad: [f32; 2],
}

pub(crate) struct PathDataTexture {
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    width: u32,
    height: u32,
    staging: Vec<u8>,
}

impl PathDataTexture {
    const TEXEL_BYTES: usize = 16;

    pub(crate) fn upload<'a>(
        slot: &'a mut Option<Self>,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layout: &wgpu::BindGroupLayout,
        paints: &[PathPaint],
        curves: &[PathCurve],
    ) -> anyhow::Result<&'a wgpu::BindGroup> {
        const {
            assert!(size_of::<PathPaint>() == 112);
            assert!(std::mem::offset_of!(PathPaint, bounds) == 0);
            assert!(std::mem::offset_of!(PathPaint, content_mask) == 16);
            assert!(std::mem::offset_of!(PathPaint, color) == 32);
            assert!(std::mem::offset_of!(PathPaint, even_odd) == 104);
            assert!(size_of::<PathCurve>() == 40);
            assert!(std::mem::offset_of!(PathCurve, p0) == 0);
            assert!(std::mem::offset_of!(PathCurve, p1) == 8);
            assert!(std::mem::offset_of!(PathCurve, a) == 16);
            assert!(std::mem::offset_of!(PathCurve, b) == 24);
            assert!(std::mem::offset_of!(PathCurve, sign) == 32);
        }
        let paint_bytes = unsafe { WgpuRenderer::instance_bytes(paints) };
        let curve_bytes = unsafe { WgpuRenderer::instance_bytes(curves) };
        let curve_word_base = u32::try_from(4usize + paints.len() * 28)
            .map_err(|_| anyhow::anyhow!("path paint data exceeds u32 word index"))?;
        let total_bytes = Self::TEXEL_BYTES
            .checked_add(paint_bytes.len())
            .and_then(|n| n.checked_add(curve_bytes.len()))
            .ok_or_else(|| anyhow::anyhow!("path data size overflow"))?;
        let required_texels = total_bytes.div_ceil(Self::TEXEL_BYTES).max(1);
        let max_dim = device.limits().max_texture_dimension_2d as usize;
        anyhow::ensure!(
            required_texels <= max_dim.saturating_mul(max_dim),
            "path data ({required_texels} texels) exceeds max 2D texture capacity"
        );

        let needs_realloc = slot.as_ref().is_none_or(|existing| {
            (existing.width as usize).saturating_mul(existing.height as usize) < required_texels
        });
        if needs_realloc {
            let target_texels = required_texels
                .next_power_of_two()
                .max(256)
                .min(max_dim.saturating_mul(max_dim));
            let width = target_texels.min(max_dim).max(1) as u32;
            let height = target_texels.div_ceil(width as usize).min(max_dim).max(1) as u32;
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("path_data_texture"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba32Uint,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("path_data_bind_group"),
                layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                }],
            });
            let staging = slot.take().map(|old| old.staging).unwrap_or_default();
            *slot = Some(Self {
                texture,
                bind_group,
                width,
                height,
                staging,
            });
        }

        let data = slot.as_mut().expect("path data texture allocated");
        let (upload_width, upload_rows) = if required_texels <= data.width as usize {
            (required_texels as u32, 1u32)
        } else {
            (
                data.width,
                required_texels.div_ceil(data.width as usize) as u32,
            )
        };
        let upload_bytes = (upload_width as usize) * (upload_rows as usize) * Self::TEXEL_BYTES;
        data.staging.clear();
        data.staging.reserve(upload_bytes);
        let header: [u32; 4] = [curve_word_base, 0, 0, 0];
        data.staging.extend_from_slice(bytemuck::bytes_of(&header));
        data.staging.extend_from_slice(paint_bytes);
        data.staging.extend_from_slice(curve_bytes);
        data.staging.resize(upload_bytes, 0);

        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &data.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &data.staging,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(upload_width * Self::TEXEL_BYTES as u32),
                rows_per_image: None,
            },
            wgpu::Extent3d {
                width: upload_width,
                height: upload_rows,
                depth_or_array_layers: 1,
            },
        );
        Ok(&data.bind_group)
    }

    #[cfg(feature = "fast")]
    pub(crate) fn bind_group(&self) -> &wgpu::BindGroup {
        &self.bind_group
    }
}

pub struct WgpuSurfaceConfig {
    pub size: Size<DevicePixels>,
    pub transparent: bool,
    pub preferred_present_mode: Option<wgpu::PresentMode>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct PipelineKey {
    surface_format: wgpu::TextureFormat,
    alpha_mode: wgpu::CompositeAlphaMode,
    dual_source_blending: bool,
}

pub(super) struct WgpuPipelines {
    quads: wgpu::RenderPipeline,
    solid_quads: wgpu::RenderPipeline,
    rect_quads: wgpu::RenderPipeline,
    shadows: wgpu::RenderPipeline,
    path_tiles: wgpu::RenderPipeline,
    underlines: wgpu::RenderPipeline,
    mono_sprites: wgpu::RenderPipeline,
    subpixel_sprites: Option<wgpu::RenderPipeline>,
    poly_sprites: wgpu::RenderPipeline,
}

#[derive(Clone)]
pub(super) struct WgpuBindGroupLayouts {
    globals: wgpu::BindGroupLayout,
    textures: wgpu::BindGroupLayout,
    path_data: wgpu::BindGroupLayout,
    #[cfg(feature = "fast")]
    rounded_clip: fast::rounded_clip::Bindings,
}

#[derive(Clone, Copy)]
struct InstanceBinding {
    offset: u64,
    stride: u64,
}

#[cfg(not(feature = "fast"))]
struct SceneInstanceBindings {
    quads: InstanceBinding,
    shadows: InstanceBinding,
    path_tiles: InstanceBinding,
    underlines: InstanceBinding,
    monochrome_sprites: InstanceBinding,
    subpixel_sprites: InstanceBinding,
    polychrome_sprites: InstanceBinding,
}

pub struct WgpuRenderer {
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    surface: Option<wgpu::Surface<'static>>,
    surface_config: wgpu::SurfaceConfiguration,
    max_texture_size: u32,
    device_errors: Arc<DeviceErrorState>,
    pipelines: Arc<WgpuPipelines>,
    bind_group_layouts: WgpuBindGroupLayouts,
    atlas: Arc<WgpuAtlas>,
    #[cfg(feature = "fast")]
    atlas_sampler: wgpu::Sampler,
    globals_buffer: wgpu::Buffer,
    gamma_offset: u64,
    globals_bind_group: wgpu::BindGroup,
    instance_buffer: wgpu::Buffer,
    instance_buffer_capacity: u64,
    #[cfg(not(feature = "fast"))]
    instance_buffer_alignment: u64,
    rendering_params: RenderingParameters,
    adapter_info: wgpu::AdapterInfo,
    #[cfg(feature = "fast")]
    fast_frame: fast::frame::FrameState,
    #[cfg(feature = "fast")]
    dynamic_textures: Arc<super::dynamic_textures::DynamicTextures>,
    #[cfg(not(feature = "fast"))]
    path_data: Option<PathDataTexture>,
    #[cfg(not(feature = "fast"))]
    path_paints: Vec<PathPaint>,
    #[cfg(not(feature = "fast"))]
    path_curves: Vec<PathCurve>,
    #[cfg(not(feature = "fast"))]
    path_tiles: Vec<PathTile>,
    #[cfg(not(feature = "fast"))]
    path_tile_starts: Vec<usize>,
    #[cfg(not(feature = "fast"))]
    polychrome_sprites: RefCell<Vec<PolychromeSprite>>,
}

impl WgpuRenderer {
    fn create_surface<W: HasWindowHandle + HasDisplayHandle>(
        instance: &wgpu::Instance,
        window: &W,
    ) -> anyhow::Result<wgpu::Surface<'static>> {
        let window_handle = window
            .window_handle()
            .map_err(|e| anyhow::anyhow!("Failed to get window handle: {e}"))?;
        let display_handle = window
            .display_handle()
            .map_err(|e| anyhow::anyhow!("Failed to get display handle: {e}"))?;

        let target = wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: Some(display_handle.as_raw()),
            raw_window_handle: window_handle.as_raw(),
        };

        // Safety: The caller guarantees that the window handle remains valid until the
        // surface is detached via `unconfigure_surface` or `destroy`.
        unsafe {
            instance
                .create_surface_unsafe(target)
                .map_err(|e| anyhow::anyhow!("Failed to create surface: {e}"))
        }
    }

    fn surface_configuration(
        surface: &wgpu::Surface<'_>,
        adapter: &wgpu::Adapter,
        device: &wgpu::Device,
        config: &WgpuSurfaceConfig,
    ) -> anyhow::Result<wgpu::SurfaceConfiguration> {
        let surface_caps = surface.get_capabilities(adapter);
        anyhow::ensure!(
            !surface_caps.formats.is_empty(),
            "Surface has no supported formats for adapter backend {:?}",
            adapter.get_info().backend
        );
        anyhow::ensure!(
            !surface_caps.alpha_modes.is_empty(),
            "Surface has no supported alpha modes for adapter backend {:?}",
            adapter.get_info().backend
        );
        // Prefer standard 8-bit non-sRGB formats that don't require special features.
        // Other formats like Rgba16Unorm require TEXTURE_FORMAT_16BIT_NORM which may
        // not be available on all devices.
        let preferred_formats = [
            wgpu::TextureFormat::Bgra8Unorm,
            wgpu::TextureFormat::Rgba8Unorm,
        ];
        let surface_format = preferred_formats
            .iter()
            .find(|f| surface_caps.formats.contains(f))
            .copied()
            .or_else(|| {
                surface_caps
                    .formats
                    .iter()
                    .find(|f| !f.has_srgb_suffix())
                    .copied()
            })
            .unwrap_or(surface_caps.formats[0]);

        let pick_alpha_mode =
            |preferences: &[wgpu::CompositeAlphaMode]| -> wgpu::CompositeAlphaMode {
                preferences
                    .iter()
                    .find(|p| surface_caps.alpha_modes.contains(p))
                    .copied()
                    .unwrap_or(surface_caps.alpha_modes[0])
            };

        let transparent_alpha_mode = pick_alpha_mode(&[
            wgpu::CompositeAlphaMode::PreMultiplied,
            wgpu::CompositeAlphaMode::Inherit,
        ]);

        let opaque_alpha_mode = pick_alpha_mode(&[
            wgpu::CompositeAlphaMode::Opaque,
            wgpu::CompositeAlphaMode::Inherit,
        ]);

        let alpha_mode = if config.transparent {
            transparent_alpha_mode
        } else {
            opaque_alpha_mode
        };

        let max_texture_size = device.limits().max_texture_dimension_2d;
        let requested_width = config.size.width.0.max(0) as u32;
        let requested_height = config.size.height.0.max(0) as u32;
        let clamped_width = requested_width.min(max_texture_size).max(1);
        let clamped_height = requested_height.min(max_texture_size).max(1);

        if requested_width > max_texture_size || requested_height > max_texture_size {
            log::warn!(
                "Requested surface size ({}, {}) exceeds maximum texture dimension {}. \
                 Clamping to ({}, {}). Window content may not fill the entire window.",
                requested_width,
                requested_height,
                max_texture_size,
                clamped_width,
                clamped_height
            );
        }

        let present_mode = config
            .preferred_present_mode
            .filter(|mode| surface_caps.present_modes.contains(mode))
            .unwrap_or(wgpu::PresentMode::Fifo);

        Ok(wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: clamped_width,
            height: clamped_height,
            present_mode,
            desired_maximum_frame_latency: 2,
            alpha_mode,
            view_formats: vec![],
        })
    }

    fn configure_surface(
        device: &wgpu::Device,
        surface: &wgpu::Surface<'_>,
        surface_config: &wgpu::SurfaceConfiguration,
    ) -> anyhow::Result<()> {
        let validation_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let oom_scope = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        surface.configure(device, surface_config);
        let oom_error = smol::block_on(oom_scope.pop());
        let error = smol::block_on(validation_scope.pop()).or(oom_error);
        if let Some(error) = error {
            anyhow::bail!("surface configuration failed: {error}");
        }
        Ok(())
    }

    fn get_or_create_pipelines(
        context: &WgpuContext,
        device: &wgpu::Device,
        bind_group_layouts: &WgpuBindGroupLayouts,
        surface_format: wgpu::TextureFormat,
        alpha_mode: wgpu::CompositeAlphaMode,
        dual_source_blending: bool,
    ) -> Arc<WgpuPipelines> {
        let key = PipelineKey {
            surface_format,
            alpha_mode,
            dual_source_blending,
        };
        let shader = context.render_shader.get_or_init(|| {
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("gpui_shaders"),
                source: {
                    #[cfg(feature = "fast")]
                    {
                        fast::rounded_clip::shader_source(include_str!("shaders.wgsl"))
                    }
                    #[cfg(not(feature = "fast"))]
                    {
                        wgpu::ShaderSource::Wgsl(include_str!("shaders.wgsl").into())
                    }
                },
            })
        });
        context.render_pipelines.get_or_insert_with(key, || {
            Self::create_pipelines(
                device,
                shader,
                bind_group_layouts,
                surface_format,
                alpha_mode,
                dual_source_blending,
            )
        })
    }

    /// Creates a new WgpuRenderer from raw window handles.
    ///
    /// # Safety
    /// The caller must ensure that the window handle remains valid for the lifetime
    /// of the returned renderer.
    pub fn new<W: HasWindowHandle + HasDisplayHandle>(
        context: &WgpuContext,
        window: &W,
        config: WgpuSurfaceConfig,
        existing_atlas: Option<Arc<WgpuAtlas>>,
    ) -> anyhow::Result<Self> {
        let surface = Self::create_surface(&context.instance, window)?;
        let surface_config =
            Self::surface_configuration(&surface, &context.adapter, &context.device, &config)?;
        Self::configure_surface(&context.device, &surface, &surface_config)?;

        let surface_format = surface_config.format;
        let alpha_mode = surface_config.alpha_mode;
        let max_texture_size = context.device.limits().max_texture_dimension_2d;

        let device = Arc::clone(&context.device);
        let queue = Arc::clone(&context.queue);
        let dual_source_blending = context.supports_dual_source_blending();

        let rendering_params = RenderingParameters::new();
        let bind_group_layouts = context
            .render_layouts
            .get_or_init(|| Self::create_bind_group_layouts(&device))
            .clone();
        let pipelines = Self::get_or_create_pipelines(
            context,
            &device,
            &bind_group_layouts,
            surface_format,
            alpha_mode,
            dual_source_blending,
        );

        let (atlas, _atlas_sampler) = if let Some(atlas) = existing_atlas {
            let (_, sampler) = atlas.render_resources();
            (atlas, sampler)
        } else {
            let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("atlas_sampler"),
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            });
            let atlas = Arc::new(WgpuAtlas::new(
                Arc::clone(&device),
                Arc::clone(&queue),
                bind_group_layouts.textures.clone(),
                sampler.clone(),
                context.color_texture_format(),
            ));
            (atlas, sampler)
        };

        let uniform_alignment = device.limits().min_uniform_buffer_offset_alignment as u64;
        let globals_size = std::mem::size_of::<GlobalParams>() as u64;
        let gamma_size = std::mem::size_of::<GammaParams>() as u64;
        let gamma_offset = globals_size.next_multiple_of(uniform_alignment);

        let globals_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("globals_buffer"),
            size: gamma_offset + gamma_size,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        #[cfg(not(feature = "fast"))]
        let instance_buffer_alignment = 4;
        let initial_instance_buffer_capacity = 2 * 1024 * 1024;
        let instance_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("instance_buffer"),
            size: initial_instance_buffer_capacity,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let globals_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("globals_bind_group"),
            layout: &bind_group_layouts.globals,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &globals_buffer,
                        offset: 0,
                        size: Some(NonZeroU64::new(globals_size).unwrap()),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &globals_buffer,
                        offset: gamma_offset,
                        size: Some(NonZeroU64::new(gamma_size).unwrap()),
                    }),
                },
            ],
        });

        let adapter_info = context.adapter.get_info();

        let renderer = Self {
            device,
            queue,
            surface: Some(surface),
            surface_config,
            max_texture_size,
            device_errors: Arc::clone(context.errors()),
            pipelines,
            bind_group_layouts,
            atlas,
            #[cfg(feature = "fast")]
            atlas_sampler: _atlas_sampler,
            globals_buffer,
            gamma_offset,
            globals_bind_group,
            instance_buffer,
            instance_buffer_capacity: initial_instance_buffer_capacity,
            #[cfg(not(feature = "fast"))]
            instance_buffer_alignment,
            rendering_params,
            adapter_info,
            #[cfg(feature = "fast")]
            fast_frame: fast::frame::FrameState::default(),
            #[cfg(feature = "fast")]
            dynamic_textures: context.dynamic_textures.clone(),
            #[cfg(not(feature = "fast"))]
            path_data: None,
            #[cfg(not(feature = "fast"))]
            path_paints: Vec::new(),
            #[cfg(not(feature = "fast"))]
            path_curves: Vec::new(),
            #[cfg(not(feature = "fast"))]
            path_tiles: Vec::new(),
            #[cfg(not(feature = "fast"))]
            path_tile_starts: Vec::new(),
            #[cfg(not(feature = "fast"))]
            polychrome_sprites: RefCell::new(Vec::new()),
        };
        renderer.write_global_params(true);
        Ok(renderer)
    }

    fn create_bind_group_layouts(device: &wgpu::Device) -> WgpuBindGroupLayouts {
        let globals =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("globals_layout"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: NonZeroU64::new(
                                std::mem::size_of::<GlobalParams>() as u64
                            ),
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: NonZeroU64::new(
                                std::mem::size_of::<GammaParams>() as u64
                            ),
                        },
                        count: None,
                    },
                ],
            });

        let textures = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("textures_layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let path_data = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("path_data_layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Uint,
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });

        WgpuBindGroupLayouts {
            globals,
            textures,
            path_data,
            #[cfg(feature = "fast")]
            rounded_clip: fast::rounded_clip::Bindings::new(device),
        }
    }

    fn quad_vertex_layout() -> wgpu::VertexBufferLayout<'static> {
        const ATTRIBUTES: [wgpu::VertexAttribute; 15] = [
            wgpu::VertexAttribute {
                offset: 0,
                shader_location: 0,
                format: wgpu::VertexFormat::Uint32x2,
            },
            wgpu::VertexAttribute {
                offset: 8,
                shader_location: 1,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 16,
                shader_location: 2,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 24,
                shader_location: 3,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 32,
                shader_location: 4,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 40,
                shader_location: 5,
                format: wgpu::VertexFormat::Uint32x2,
            },
            wgpu::VertexAttribute {
                offset: 48,
                shader_location: 6,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 64,
                shader_location: 7,
                format: wgpu::VertexFormat::Float32,
            },
            wgpu::VertexAttribute {
                offset: 68,
                shader_location: 8,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 84,
                shader_location: 9,
                format: wgpu::VertexFormat::Float32,
            },
            wgpu::VertexAttribute {
                offset: 88,
                shader_location: 10,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 104,
                shader_location: 11,
                format: wgpu::VertexFormat::Float32,
            },
            wgpu::VertexAttribute {
                offset: 112,
                shader_location: 12,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 128,
                shader_location: 13,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 144,
                shader_location: 14,
                format: wgpu::VertexFormat::Float32x4,
            },
        ];
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<Quad>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &ATTRIBUTES,
        }
    }

    fn shadow_vertex_layout() -> wgpu::VertexBufferLayout<'static> {
        const {
            assert!(size_of::<Shadow>() == 112);
            assert!(std::mem::offset_of!(Shadow, order) == 0);
            assert!(std::mem::offset_of!(Shadow, blur_radius) == 4);
            assert!(std::mem::offset_of!(Shadow, bounds) == 8);
            assert!(std::mem::offset_of!(Shadow, corner_radii) == 24);
            assert!(std::mem::offset_of!(Shadow, content_mask) == 40);
            assert!(std::mem::offset_of!(Shadow, color) == 56);
            assert!(std::mem::offset_of!(Shadow, shape_bounds) == 72);
            assert!(std::mem::offset_of!(Shadow, shape_corner_radii) == 88);
            assert!(std::mem::offset_of!(Shadow, inset) == 104);
        }
        const ATTRIBUTES: [wgpu::VertexAttribute; 9] = [
            wgpu::VertexAttribute {
                offset: 0,
                shader_location: 0,
                format: wgpu::VertexFormat::Uint32,
            },
            wgpu::VertexAttribute {
                offset: 4,
                shader_location: 1,
                format: wgpu::VertexFormat::Float32,
            },
            wgpu::VertexAttribute {
                offset: 8,
                shader_location: 2,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 24,
                shader_location: 3,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 40,
                shader_location: 4,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 56,
                shader_location: 5,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 72,
                shader_location: 6,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 88,
                shader_location: 7,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 104,
                shader_location: 8,
                format: wgpu::VertexFormat::Uint32,
            },
        ];
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<Shadow>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &ATTRIBUTES,
        }
    }

    fn path_tile_vertex_layout() -> wgpu::VertexBufferLayout<'static> {
        const {
            assert!(size_of::<PathTile>() == 56);
            assert!(std::mem::offset_of!(PathTile, paint) == 0);
            assert!(std::mem::offset_of!(PathTile, curve_start) == 4);
            assert!(std::mem::offset_of!(PathTile, curve_count) == 8);
            assert!(std::mem::offset_of!(PathTile, backdrop) == 12);
            assert!(std::mem::offset_of!(PathTile, top_left) == 16);
            assert!(std::mem::offset_of!(PathTile, bottom_right) == 24);
            assert!(std::mem::offset_of!(PathTile, reference) == 32);
            assert!(std::mem::offset_of!(PathTile, curves_top_left) == 40);
            assert!(std::mem::offset_of!(PathTile, curves_bottom_right) == 48);
        }
        const ATTRIBUTES: [wgpu::VertexAttribute; 5] = [
            wgpu::VertexAttribute {
                offset: 0,
                shader_location: 0,
                format: wgpu::VertexFormat::Uint32x3,
            },
            wgpu::VertexAttribute {
                offset: 12,
                shader_location: 1,
                format: wgpu::VertexFormat::Sint32,
            },
            wgpu::VertexAttribute {
                offset: 16,
                shader_location: 2,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 32,
                shader_location: 3,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 40,
                shader_location: 4,
                format: wgpu::VertexFormat::Float32x4,
            },
        ];
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<PathTile>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &ATTRIBUTES,
        }
    }

    fn underline_vertex_layout() -> wgpu::VertexBufferLayout<'static> {
        const {
            assert!(size_of::<Underline>() == 64);
            assert!(std::mem::offset_of!(Underline, order) == 0);
            assert!(std::mem::offset_of!(Underline, bounds) == 8);
            assert!(std::mem::offset_of!(Underline, content_mask) == 24);
            assert!(std::mem::offset_of!(Underline, color) == 40);
            assert!(std::mem::offset_of!(Underline, thickness) == 56);
            assert!(std::mem::offset_of!(Underline, wavy) == 60);
        }
        const ATTRIBUTES: [wgpu::VertexAttribute; 9] = [
            wgpu::VertexAttribute {
                offset: 0,
                shader_location: 0,
                format: wgpu::VertexFormat::Uint32,
            },
            wgpu::VertexAttribute {
                offset: 4,
                shader_location: 1,
                format: wgpu::VertexFormat::Float32,
            },
            wgpu::VertexAttribute {
                offset: 8,
                shader_location: 2,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 16,
                shader_location: 3,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 24,
                shader_location: 4,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 32,
                shader_location: 5,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 40,
                shader_location: 6,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 56,
                shader_location: 7,
                format: wgpu::VertexFormat::Float32,
            },
            wgpu::VertexAttribute {
                offset: 60,
                shader_location: 8,
                format: wgpu::VertexFormat::Uint32,
            },
        ];
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<Underline>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &ATTRIBUTES,
        }
    }

    fn mono_sprite_vertex_layout() -> wgpu::VertexBufferLayout<'static> {
        const {
            assert!(std::mem::offset_of!(MonochromeSprite, order) == 0);
            assert!(std::mem::offset_of!(MonochromeSprite, animation) == 4);
            assert!(std::mem::offset_of!(MonochromeSprite, tile) == 8);
            assert!(std::mem::offset_of!(MonochromeSprite, bounds) == 40);
            assert!(std::mem::offset_of!(MonochromeSprite, content_mask) == 56);
            assert!(std::mem::offset_of!(MonochromeSprite, color) == 72);
            assert!(std::mem::offset_of!(MonochromeSprite, transformation) == 88);
            assert!(std::mem::offset_of!(gpui::SubpixelSprite, order) == 0);
            assert!(std::mem::offset_of!(gpui::SubpixelSprite, pad) == 4);
            assert!(std::mem::offset_of!(gpui::SubpixelSprite, tile) == 8);
            assert!(std::mem::offset_of!(gpui::SubpixelSprite, bounds) == 40);
            assert!(std::mem::offset_of!(gpui::SubpixelSprite, content_mask) == 56);
            assert!(std::mem::offset_of!(gpui::SubpixelSprite, color) == 72);
            assert!(std::mem::offset_of!(gpui::SubpixelSprite, transformation) == 88);
        }
        const ATTRIBUTES: [wgpu::VertexAttribute; 13] = [
            wgpu::VertexAttribute {
                offset: 0,
                shader_location: 0,
                format: wgpu::VertexFormat::Uint32x2,
            },
            wgpu::VertexAttribute {
                offset: 8,
                shader_location: 1,
                format: wgpu::VertexFormat::Uint32x2,
            },
            wgpu::VertexAttribute {
                offset: 16,
                shader_location: 2,
                format: wgpu::VertexFormat::Uint32x2,
            },
            wgpu::VertexAttribute {
                offset: 24,
                shader_location: 3,
                format: wgpu::VertexFormat::Sint32x2,
            },
            wgpu::VertexAttribute {
                offset: 32,
                shader_location: 4,
                format: wgpu::VertexFormat::Sint32x2,
            },
            wgpu::VertexAttribute {
                offset: 40,
                shader_location: 5,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 48,
                shader_location: 6,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 56,
                shader_location: 7,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 64,
                shader_location: 8,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 72,
                shader_location: 9,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 88,
                shader_location: 10,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 96,
                shader_location: 11,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 104,
                shader_location: 12,
                format: wgpu::VertexFormat::Float32x2,
            },
        ];
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<MonochromeSprite>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &ATTRIBUTES,
        }
    }

    fn poly_sprite_vertex_layout() -> wgpu::VertexBufferLayout<'static> {
        const {
            assert!(std::mem::offset_of!(PolychromeSprite, order) == 0);
            assert!(std::mem::offset_of!(PolychromeSprite, pad) == 4);
            assert!(std::mem::offset_of!(PolychromeSprite, tile) == 8);
            assert!(std::mem::offset_of!(PolychromeSprite, grayscale) == 40);
            assert!(std::mem::offset_of!(PolychromeSprite, opacity) == 44);
            assert!(std::mem::offset_of!(PolychromeSprite, bounds) == 48);
            assert!(std::mem::offset_of!(PolychromeSprite, content_mask) == 64);
            assert!(std::mem::offset_of!(PolychromeSprite, corner_radii) == 80);
        }
        const ATTRIBUTES: [wgpu::VertexAttribute; 12] = [
            wgpu::VertexAttribute {
                offset: 0,
                shader_location: 0,
                format: wgpu::VertexFormat::Uint32x2,
            },
            wgpu::VertexAttribute {
                offset: 8,
                shader_location: 1,
                format: wgpu::VertexFormat::Uint32x2,
            },
            wgpu::VertexAttribute {
                offset: 16,
                shader_location: 2,
                format: wgpu::VertexFormat::Uint32x2,
            },
            wgpu::VertexAttribute {
                offset: 24,
                shader_location: 3,
                format: wgpu::VertexFormat::Sint32x2,
            },
            wgpu::VertexAttribute {
                offset: 32,
                shader_location: 4,
                format: wgpu::VertexFormat::Sint32x2,
            },
            wgpu::VertexAttribute {
                offset: 40,
                shader_location: 5,
                format: wgpu::VertexFormat::Uint32,
            },
            wgpu::VertexAttribute {
                offset: 44,
                shader_location: 6,
                format: wgpu::VertexFormat::Float32,
            },
            wgpu::VertexAttribute {
                offset: 48,
                shader_location: 7,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 56,
                shader_location: 8,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 64,
                shader_location: 9,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 72,
                shader_location: 10,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 80,
                shader_location: 11,
                format: wgpu::VertexFormat::Float32x4,
            },
        ];
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<PolychromeSprite>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &ATTRIBUTES,
        }
    }

    fn create_pipelines(
        device: &wgpu::Device,
        shader_module: &wgpu::ShaderModule,
        layouts: &WgpuBindGroupLayouts,
        surface_format: wgpu::TextureFormat,
        alpha_mode: wgpu::CompositeAlphaMode,
        dual_source_blending: bool,
    ) -> WgpuPipelines {
        let blend_mode = match alpha_mode {
            wgpu::CompositeAlphaMode::PreMultiplied => {
                wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING
            }
            _ => wgpu::BlendState::ALPHA_BLENDING,
        };

        let color_target = wgpu::ColorTargetState {
            format: surface_format,
            blend: Some(blend_mode),
            write_mask: wgpu::ColorWrites::ALL,
        };

        let create_pipeline = |name: &str,
                               vs_entry: &str,
                               fs_entry: &str,
                               bind_group_layouts: &[&wgpu::BindGroupLayout],
                               vertex_buffers: &[wgpu::VertexBufferLayout<'_>],
                               topology: wgpu::PrimitiveTopology,
                               color_targets: &[Option<wgpu::ColorTargetState>],
                               constants: &[(&str, f64)]| {
            let vertex_buffers = vertex_buffers.iter().cloned().map(Some).collect::<Vec<_>>();
            let bind_group_layouts = bind_group_layouts
                .iter()
                .copied()
                .map(Some)
                .collect::<Vec<_>>();
            #[cfg(feature = "fast")]
            let bind_group_layouts = {
                let mut layouts_with_clip = bind_group_layouts;
                layouts_with_clip.resize(3, None);
                layouts_with_clip.push(Some(&layouts.rounded_clip.layout));
                layouts_with_clip
            };
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(&format!("{name}_layout")),
                bind_group_layouts: &bind_group_layouts,
                immediate_size: 0,
            });

            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(name),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: shader_module,
                    entry_point: Some(vs_entry),
                    buffers: &vertex_buffers,
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: shader_module,
                    entry_point: Some(fs_entry),
                    targets: color_targets,
                    compilation_options: wgpu::PipelineCompilationOptions {
                        constants,
                        ..Default::default()
                    },
                }),
                primitive: wgpu::PrimitiveState {
                    topology,
                    strip_index_format: None,
                    front_face: wgpu::FrontFace::Ccw,
                    cull_mode: None,
                    polygon_mode: wgpu::PolygonMode::Fill,
                    unclipped_depth: false,
                    conservative: false,
                },
                depth_stencil: None,
                multisample: wgpu::MultisampleState {
                    count: 1,
                    mask: !0,
                    alpha_to_coverage_enabled: false,
                },
                multiview_mask: None,
                cache: None,
            })
        };

        let quads = create_pipeline(
            "quads",
            "vs_quad",
            "fs_quad",
            &[&layouts.globals],
            &[Self::quad_vertex_layout()],
            wgpu::PrimitiveTopology::TriangleStrip,
            &[Some(color_target.clone())],
            &[],
        );

        let solid_quads = create_pipeline(
            "solid_quads",
            "vs_quad",
            "fs_quad",
            &[&layouts.globals],
            &[Self::quad_vertex_layout()],
            wgpu::PrimitiveTopology::TriangleStrip,
            &[Some(color_target.clone())],
            &[("SOLID_QUAD", 1.0)],
        );

        let rect_quads = create_pipeline(
            "rect_quads",
            "vs_quad",
            "fs_quad",
            &[&layouts.globals],
            &[Self::quad_vertex_layout()],
            wgpu::PrimitiveTopology::TriangleStrip,
            &[Some(color_target.clone())],
            &[("SOLID_QUAD", 1.0), ("RECT_QUAD", 1.0)],
        );

        let shadows = create_pipeline(
            "shadows",
            "vs_shadow",
            "fs_shadow",
            &[&layouts.globals],
            &[Self::shadow_vertex_layout()],
            wgpu::PrimitiveTopology::TriangleStrip,
            &[Some(color_target.clone())],
            &[],
        );

        let path_tiles = create_pipeline(
            "path_tiles",
            "vs_path_tile",
            "fs_path_tile",
            &[&layouts.globals, &layouts.path_data],
            &[Self::path_tile_vertex_layout()],
            wgpu::PrimitiveTopology::TriangleStrip,
            &[Some(color_target.clone())],
            &[],
        );

        let underlines = create_pipeline(
            "underlines",
            "vs_underline",
            "fs_underline",
            &[&layouts.globals],
            &[Self::underline_vertex_layout()],
            wgpu::PrimitiveTopology::TriangleStrip,
            &[Some(color_target.clone())],
            &[],
        );

        let mono_sprites = create_pipeline(
            "mono_sprites",
            "vs_mono_sprite",
            "fs_mono_sprite",
            &[&layouts.globals, &layouts.textures],
            &[Self::mono_sprite_vertex_layout()],
            wgpu::PrimitiveTopology::TriangleStrip,
            &[Some(color_target.clone())],
            &[],
        );

        let subpixel_sprites = if dual_source_blending {
            let subpixel_blend = wgpu::BlendState {
                color: wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::Src1,
                    dst_factor: wgpu::BlendFactor::OneMinusSrc1,
                    operation: wgpu::BlendOperation::Add,
                },
                alpha: wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::One,
                    dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                    operation: wgpu::BlendOperation::Add,
                },
            };

            Some(create_pipeline(
                "subpixel_sprites",
                "vs_subpixel_sprite",
                "fs_subpixel_sprite",
                &[&layouts.globals, &layouts.textures],
                &[Self::mono_sprite_vertex_layout()],
                wgpu::PrimitiveTopology::TriangleStrip,
                &[Some(wgpu::ColorTargetState {
                    format: surface_format,
                    blend: Some(subpixel_blend),
                    write_mask: wgpu::ColorWrites::COLOR,
                })],
                &[],
            ))
        } else {
            None
        };

        let poly_sprites = create_pipeline(
            "poly_sprites",
            "vs_poly_sprite",
            "fs_poly_sprite",
            &[&layouts.globals, &layouts.textures],
            &[Self::poly_sprite_vertex_layout()],
            wgpu::PrimitiveTopology::TriangleStrip,
            &[Some(color_target.clone())],
            &[],
        );

        WgpuPipelines {
            quads,
            solid_quads,
            rect_quads,
            shadows,
            path_tiles,
            underlines,
            mono_sprites,
            subpixel_sprites,
            poly_sprites,
        }
    }

    pub fn update_drawable_size(&mut self, size: Size<DevicePixels>) {
        let requested_width = size.width.0.max(0) as u32;
        let requested_height = size.height.0.max(0) as u32;
        let width = requested_width.min(self.max_texture_size).max(1);
        let height = requested_height.min(self.max_texture_size).max(1);

        if requested_width > self.max_texture_size || requested_height > self.max_texture_size {
            log::warn!(
                "Requested drawable size ({}, {}) exceeds maximum texture dimension {}. Clamping to ({}, {}).",
                requested_width,
                requested_height,
                self.max_texture_size,
                width,
                height
            );
        }

        if width != self.surface_config.width || height != self.surface_config.height {
            self.surface_config.width = width;
            self.surface_config.height = height;
            if let Some(surface) = self.surface.as_ref() {
                if let Err(error) =
                    Self::configure_surface(&self.device, surface, &self.surface_config)
                {
                    log::error!("WgpuRenderer: failed to reconfigure surface on resize: {error}");
                }
            }

            #[cfg(feature = "fast")]
            {
                self.fast_frame = fast::frame::FrameState::default();
            }
            self.write_global_params(false);
        }
    }

    pub fn is_surface_configured(&self) -> bool {
        self.surface.is_some()
    }

    pub fn device_lost(&self) -> bool {
        self.device_errors.device_lost()
    }

    /// Release only the native surface while retaining the device, pipelines, atlas,
    /// and GPU buffers across OHOS `SurfaceDestroy` / `SurfaceCreate` transitions.
    pub fn unconfigure_surface(&mut self) {
        self.surface = None;
        #[cfg(feature = "fast")]
        {
            self.fast_frame = fast::frame::FrameState::default();
        }
    }

    /// Attach a recreated native surface to the existing renderer.
    pub fn replace_surface<W: HasWindowHandle + HasDisplayHandle>(
        &mut self,
        context: &WgpuContext,
        window: &W,
        config: WgpuSurfaceConfig,
    ) -> anyhow::Result<()> {
        // Release any previous surface before creating a new one for the same native
        // window; EGL rejects two active EGLSurfaces on one OHNativeWindow.
        self.unconfigure_surface();

        let surface = Self::create_surface(&context.instance, window)?;
        let surface_config =
            Self::surface_configuration(&surface, &context.adapter, &self.device, &config)?;
        Self::configure_surface(&self.device, &surface, &surface_config)?;

        let format_changed = surface_config.format != self.surface_config.format;
        let alpha_mode_changed = surface_config.alpha_mode != self.surface_config.alpha_mode;
        if format_changed || alpha_mode_changed {
            self.pipelines = Self::get_or_create_pipelines(
                context,
                &self.device,
                &self.bind_group_layouts,
                surface_config.format,
                surface_config.alpha_mode,
                context.supports_dual_source_blending(),
            );
        }

        self.surface_config = surface_config;
        self.surface = Some(surface);
        self.write_global_params(format_changed);
        Ok(())
    }

    /// Eagerly drop surface-bound GPU resources before the native window is destroyed.
    pub fn destroy(&mut self) {
        self.unconfigure_surface();
    }

    fn write_global_params(&self, include_gamma: bool) {
        let globals = GlobalParams {
            viewport_size: [
                self.surface_config.width as f32,
                self.surface_config.height as f32,
            ],
            premultiplied_alpha: if self.surface_config.alpha_mode
                == wgpu::CompositeAlphaMode::PreMultiplied
            {
                1
            } else {
                0
            },
            pad: 0,
        };

        self.queue
            .write_buffer(&self.globals_buffer, 0, bytemuck::bytes_of(&globals));

        if include_gamma {
            let gamma_params = GammaParams {
                gamma_ratios: self.rendering_params.gamma_ratios,
                grayscale_enhanced_contrast: self.rendering_params.grayscale_enhanced_contrast,
                subpixel_enhanced_contrast: self.rendering_params.subpixel_enhanced_contrast,
                _pad: [0.0; 2],
            };
            self.queue.write_buffer(
                &self.globals_buffer,
                self.gamma_offset,
                bytemuck::bytes_of(&gamma_params),
            );
        }
    }

    #[allow(dead_code)]
    pub fn viewport_size(&self) -> Size<DevicePixels> {
        Size {
            width: DevicePixels(self.surface_config.width as i32),
            height: DevicePixels(self.surface_config.height as i32),
        }
    }

    pub fn sprite_atlas(&self) -> &Arc<WgpuAtlas> {
        &self.atlas
    }

    pub fn gpu_specs(&self) -> GpuSpecs {
        GpuSpecs {
            is_software_emulated: self.adapter_info.device_type == wgpu::DeviceType::Cpu,
            device_name: self.adapter_info.name.clone(),
            driver_name: self.adapter_info.driver.clone(),
            driver_info: self.adapter_info.driver_info.clone(),
        }
    }

    pub fn draw(&mut self, scene: &Scene) -> Presentation {
        if self.device_lost() {
            log::error!("WgpuRenderer: GPU device lost");
            return Presentation::Unavailable;
        }

        self.atlas.before_frame();

        let frame = {
            let Some(surface) = self.surface.as_ref() else {
                return Presentation::Unavailable;
            };
            match surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(frame) => frame,
                wgpu::CurrentSurfaceTexture::Suboptimal(frame) => {
                    drop(frame);
                    if let Err(error) =
                        Self::configure_surface(&self.device, surface, &self.surface_config)
                    {
                        log::error!(
                            "WgpuRenderer: failed to reconfigure suboptimal surface: {error}"
                        );
                        return Presentation::Unavailable;
                    }
                    return Presentation::Retry;
                }
                wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                    if let Err(error) =
                        Self::configure_surface(&self.device, surface, &self.surface_config)
                    {
                        log::error!("WgpuRenderer: failed to reconfigure lost surface: {error}");
                        return Presentation::Unavailable;
                    }
                    return Presentation::Retry;
                }
                wgpu::CurrentSurfaceTexture::Timeout => {
                    return Presentation::Retry;
                }
                wgpu::CurrentSurfaceTexture::Occluded => {
                    return Presentation::Unavailable;
                }
                wgpu::CurrentSurfaceTexture::Validation => {
                    log::error!("Failed to acquire surface texture: validation error");
                    return Presentation::Unavailable;
                }
            }
        };
        let frame_view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        #[cfg(feature = "fast")]
        {
            let result =
                fast::frame::record_into(self, scene, &frame_view, wgpu::Color::TRANSPARENT);
            self.queue.present(frame);
            match result {
                Ok(_) => Presentation::Presented,
                Err(error) => {
                    log::error!("Failed to record gpui-fast scene: {error:#}");
                    Presentation::Unavailable
                }
            }
        }
        #[cfg(not(feature = "fast"))]
        self.draw_pre_scene(scene, &frame_view, frame)
    }

    #[cfg(not(feature = "fast"))]
    fn draw_pre_scene(
        &mut self,
        scene: &Scene,
        frame_view: &wgpu::TextureView,
        frame: wgpu::SurfaceTexture,
    ) -> Presentation {
        self.path_paints.clear();
        self.path_curves.clear();
        self.path_tiles.clear();
        self.path_tile_starts.clear();
        if !scene.paths.is_empty() {
            self.path_tile_starts.reserve(scene.paths.len() + 1);
            for path in &scene.paths {
                self.path_tile_starts.push(self.path_tiles.len());
                path.append_to(
                    &mut self.path_paints,
                    &mut self.path_curves,
                    &mut self.path_tiles,
                );
            }
            self.path_tile_starts.push(self.path_tiles.len());
        }

        let path_bind_group = if !self.path_paints.is_empty() {
            match PathDataTexture::upload(
                &mut self.path_data,
                &self.device,
                &self.queue,
                &self.bind_group_layouts.path_data,
                &self.path_paints,
                &self.path_curves,
            ) {
                Ok(bind_group) => Some(bind_group.clone()),
                Err(error) => {
                    log::error!("WgpuRenderer: failed to upload path data: {error:#}");
                    self.queue.present(frame);
                    return Presentation::Unavailable;
                }
            }
        } else {
            None
        };

        loop {
            let mut instance_offset: u64 = 0;
            let Some(instance_bindings) = self.write_scene_instances(scene, &mut instance_offset)
            else {
                if self.instance_buffer_capacity >= 256 * 1024 * 1024 {
                    log::error!(
                        "instance buffer size grew too large: {}",
                        self.instance_buffer_capacity
                    );
                    self.queue.present(frame);
                    return Presentation::Unavailable;
                }
                self.grow_instance_buffer();
                continue;
            };

            let mut encoder = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("main_encoder"),
                });

            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("main_pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: frame_view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    ..Default::default()
                });
                pass.set_bind_group(0, &self.globals_bind_group, &[]);

                for batch in scene.batches() {
                    match batch {
                        PrimitiveBatch::Quads(range) => {
                            self.draw_quads(
                                range,
                                instance_bindings.quads,
                                &scene.quads,
                                &mut pass,
                            );
                        }
                        PrimitiveBatch::Shadows(range) => {
                            self.draw_instances(
                                range,
                                instance_bindings.shadows,
                                &self.pipelines.shadows,
                                &mut pass,
                            );
                        }
                        PrimitiveBatch::Paths(range) => {
                            if range.is_empty() || self.path_tile_starts.is_empty() {
                                continue;
                            }
                            let tile_range = self.path_tile_starts[range.start]
                                ..self.path_tile_starts[range.end];
                            if let Some(path_bind_group) = path_bind_group.as_ref() {
                                self.draw_instances_with_texture(
                                    tile_range,
                                    instance_bindings.path_tiles,
                                    path_bind_group,
                                    &self.pipelines.path_tiles,
                                    &mut pass,
                                );
                            }
                        }
                        PrimitiveBatch::Underlines(range) => {
                            self.draw_instances(
                                range,
                                instance_bindings.underlines,
                                &self.pipelines.underlines,
                                &mut pass,
                            );
                        }
                        PrimitiveBatch::MonochromeSprites { texture_id, range } => {
                            self.draw_monochrome_sprites(
                                range,
                                texture_id,
                                instance_bindings.monochrome_sprites,
                                &mut pass,
                            );
                        }
                        PrimitiveBatch::SubpixelSprites { texture_id, range } => {
                            self.draw_subpixel_sprites(
                                range,
                                texture_id,
                                instance_bindings.subpixel_sprites,
                                &mut pass,
                            );
                        }
                        PrimitiveBatch::PolychromeSprites { texture_id, range } => {
                            self.draw_polychrome_sprites(
                                range,
                                texture_id,
                                instance_bindings.polychrome_sprites,
                                &mut pass,
                            );
                        }
                        PrimitiveBatch::Surfaces(_) | PrimitiveBatch::NativeViews(_) => {}
                    }
                }
            }

            self.queue.submit(std::iter::once(encoder.finish()));
            self.queue.present(frame);
            return Presentation::Presented;
        }
    }

    #[cfg(not(feature = "fast"))]
    fn draw_monochrome_sprites(
        &self,
        range: Range<usize>,
        texture_id: AtlasTextureId,
        binding: InstanceBinding,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> bool {
        let Some(tex_info) = self.atlas.get_texture_info(texture_id) else {
            return true;
        };
        self.draw_instances_with_texture(
            range,
            binding,
            &tex_info.bind_group,
            &self.pipelines.mono_sprites,
            pass,
        )
    }

    #[cfg(not(feature = "fast"))]
    fn draw_subpixel_sprites(
        &self,
        range: Range<usize>,
        texture_id: AtlasTextureId,
        binding: InstanceBinding,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> bool {
        let Some(tex_info) = self.atlas.get_texture_info(texture_id) else {
            return true;
        };
        let pipeline = self
            .pipelines
            .subpixel_sprites
            .as_ref()
            .unwrap_or(&self.pipelines.mono_sprites);
        self.draw_instances_with_texture(range, binding, &tex_info.bind_group, pipeline, pass)
    }

    #[cfg(not(feature = "fast"))]
    fn draw_polychrome_sprites(
        &self,
        range: Range<usize>,
        texture_id: AtlasTextureId,
        binding: InstanceBinding,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> bool {
        let Some(tex_info) = self.atlas.get_texture_info(texture_id) else {
            return true;
        };
        self.draw_instances_with_texture(
            range,
            binding,
            &tex_info.bind_group,
            &self.pipelines.poly_sprites,
            pass,
        )
    }

    #[cfg(not(feature = "fast"))]
    fn draw_quads(
        &self,
        range: Range<usize>,
        binding: InstanceBinding,
        quads: &[Quad],
        pass: &mut wgpu::RenderPass<'_>,
    ) -> bool {
        use super::quad_pipeline::QuadPipeline;

        // Only split adjacent runs. Reordering by pipeline would change alpha
        // compositing and overlap between backgrounds, borders and controls.
        let mut start = range.start;
        while start < range.end {
            let kind = QuadPipeline::for_quad(&quads[start]);
            let mut end = start + 1;
            while end < range.end && QuadPipeline::for_quad(&quads[end]) == kind {
                end += 1;
            }
            let pipeline = match kind {
                QuadPipeline::General => &self.pipelines.quads,
                QuadPipeline::Solid => &self.pipelines.solid_quads,
                QuadPipeline::Rect => &self.pipelines.rect_quads,
            };
            if !self.draw_instances(start..end, binding, pipeline, pass) {
                return false;
            }
            start = end;
        }
        true
    }

    #[cfg(not(feature = "fast"))]
    fn draw_instances(
        &self,
        range: Range<usize>,
        binding: InstanceBinding,
        pipeline: &wgpu::RenderPipeline,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> bool {
        let instance_count = range.len() as u32;
        if instance_count == 0 {
            return true;
        }
        let offset = binding.offset + range.start as u64 * binding.stride;
        let size = range.len() as u64 * binding.stride;
        pass.set_pipeline(pipeline);
        pass.set_vertex_buffer(0, self.instance_buffer.slice(offset..offset + size));
        pass.draw(0..4, 0..instance_count);
        true
    }

    #[cfg(not(feature = "fast"))]
    fn draw_instances_with_texture(
        &self,
        range: Range<usize>,
        binding: InstanceBinding,
        texture_bind_group: &wgpu::BindGroup,
        pipeline: &wgpu::RenderPipeline,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> bool {
        let instance_count = range.len() as u32;
        if instance_count == 0 {
            return true;
        }
        let offset = binding.offset + range.start as u64 * binding.stride;
        let size = range.len() as u64 * binding.stride;
        pass.set_pipeline(pipeline);
        pass.set_bind_group(1, texture_bind_group, &[]);
        pass.set_vertex_buffer(0, self.instance_buffer.slice(offset..offset + size));
        pass.draw(0..4, 0..instance_count);
        true
    }

    #[cfg(not(feature = "fast"))]
    fn write_scene_instances(
        &self,
        scene: &Scene,
        instance_offset: &mut u64,
    ) -> Option<SceneInstanceBindings> {
        let mut polychrome = self.polychrome_sprites.borrow_mut();
        let polychrome = self
            .atlas
            .encode_image_alpha(&scene.polychrome_sprites, &mut polychrome);
        // One staging allocation and one queued copy for all instance kinds.
        let data = unsafe {
            [
                Self::instance_bytes(&scene.quads),
                Self::instance_bytes(&scene.shadows),
                Self::instance_bytes(&self.path_tiles),
                Self::instance_bytes(&scene.underlines),
                Self::instance_bytes(&scene.monochrome_sprites),
                Self::instance_bytes(&scene.subpixel_sprites),
                Self::instance_bytes(polychrome),
            ]
        };
        let start = (*instance_offset).next_multiple_of(self.instance_buffer_alignment);
        let mut end = start;
        let mut offsets = [0; 7];
        for (offset, bytes) in offsets.iter_mut().zip(data) {
            *offset = end.next_multiple_of(self.instance_buffer_alignment);
            end = (*offset).checked_add((bytes.len() as u64).max(16))?;
        }
        if end > self.instance_buffer_capacity {
            return None;
        }
        if data.iter().any(|bytes| !bytes.is_empty()) {
            let mut upload = self.queue.write_buffer_with(
                &self.instance_buffer,
                start,
                NonZeroU64::new(end - start)?,
            )?;
            let mut cursor = 0usize;
            for (offset, bytes) in offsets.into_iter().zip(data) {
                let offset = (offset - start) as usize;
                if cursor < offset {
                    upload.slice(cursor..offset).fill(0);
                }
                let data_end = offset + bytes.len();
                upload.slice(offset..data_end).copy_from_slice(bytes);
                cursor = data_end;
            }
            let total_len = (end - start) as usize;
            if cursor < total_len {
                upload.slice(cursor..total_len).fill(0);
            }
        }
        *instance_offset = end;
        Some(SceneInstanceBindings {
            quads: InstanceBinding {
                offset: offsets[0],
                stride: std::mem::size_of::<Quad>() as u64,
            },
            shadows: InstanceBinding {
                offset: offsets[1],
                stride: std::mem::size_of::<Shadow>() as u64,
            },
            path_tiles: InstanceBinding {
                offset: offsets[2],
                stride: std::mem::size_of::<PathTile>() as u64,
            },
            underlines: InstanceBinding {
                offset: offsets[3],
                stride: std::mem::size_of::<Underline>() as u64,
            },
            monochrome_sprites: InstanceBinding {
                offset: offsets[4],
                stride: std::mem::size_of::<MonochromeSprite>() as u64,
            },
            subpixel_sprites: InstanceBinding {
                offset: offsets[5],
                stride: std::mem::size_of::<gpui::SubpixelSprite>() as u64,
            },
            polychrome_sprites: InstanceBinding {
                offset: offsets[6],
                stride: std::mem::size_of::<PolychromeSprite>() as u64,
            },
        })
    }

    unsafe fn instance_bytes<T>(instances: &[T]) -> &[u8] {
        unsafe {
            std::slice::from_raw_parts(
                instances.as_ptr() as *const u8,
                std::mem::size_of_val(instances),
            )
        }
    }

    fn grow_instance_buffer(&mut self) {
        let new_capacity = self.instance_buffer_capacity * 2;
        log::info!("increased instance buffer size to {}", new_capacity);
        self.instance_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("instance_buffer"),
            size: new_capacity,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.instance_buffer_capacity = new_capacity;
    }
}

struct RenderingParameters {
    gamma_ratios: [f32; 4],
    grayscale_enhanced_contrast: f32,
    subpixel_enhanced_contrast: f32,
}

impl RenderingParameters {
    fn new() -> Self {
        use std::env;

        let gamma = env::var("ZED_FONTS_GAMMA")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1.8_f32)
            .clamp(1.0, 2.2);
        let gamma_ratios = get_gamma_correction_ratios(gamma);

        let grayscale_enhanced_contrast = env::var("ZED_FONTS_GRAYSCALE_ENHANCED_CONTRAST")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1.0_f32)
            .max(0.0);

        let subpixel_enhanced_contrast = env::var("ZED_FONTS_SUBPIXEL_ENHANCED_CONTRAST")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.5_f32)
            .max(0.0);

        Self {
            gamma_ratios,
            grayscale_enhanced_contrast,
            subpixel_enhanced_contrast,
        }
    }
}
