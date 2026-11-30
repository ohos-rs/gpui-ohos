#[cfg(feature = "fast")]
use super::path_targets::PathTargets;
use super::{presentation::Presentation, wgpu_atlas::WgpuAtlas, wgpu_context::WgpuContext};
#[cfg(feature = "fast")]
#[path = "fast/mod.rs"]
mod fast;

use bytemuck::{Pod, Zeroable};
#[cfg(not(feature = "fast"))]
use gpui::{AtlasTextureId, PaintedPath, PathCurve, PathPaint, PathTile, PrimitiveBatch};
#[cfg(feature = "fast")]
use gpui::Point;
use gpui::{
    Background, Bounds, DevicePixels, GpuSpecs, MonochromeSprite, PolychromeSprite, Quad,
    ScaledPixels, Scene, Shadow, Size, Underline, get_gamma_correction_ratios,
};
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

#[cfg(not(feature = "fast"))]
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct PathDataBases {
    curve_word_base: u32,
    paint_word_base: u32,
    pad0: u32,
    pad1: u32,
}

#[cfg(not(feature = "fast"))]
const PATH_DATA_BASES_SIZE: NonZeroU64 = match NonZeroU64::new(std::mem::size_of::<PathDataBases>() as u64) {
    Some(size) => size,
    None => unreachable!(),
};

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

#[cfg(feature = "fast")]
#[derive(Clone, Debug)]
#[repr(C)]
struct PathSprite {
    bounds: Bounds<ScaledPixels>,
}

#[cfg(feature = "fast")]
#[derive(Clone, Debug)]
#[repr(C)]
struct PathRasterizationVertex {
    xy_position: Point<ScaledPixels>,
    st_position: Point<f32>,
    color: Background,
    bounds: Bounds<ScaledPixels>,
}

pub struct WgpuSurfaceConfig {
    pub size: Size<DevicePixels>,
    pub transparent: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct PipelineKey {
    surface_format: wgpu::TextureFormat,
    alpha_mode: wgpu::CompositeAlphaMode,
    path_sample_count: u32,
    dual_source_blending: bool,
}

pub(super) struct WgpuPipelines {
    quads: wgpu::RenderPipeline,
    solid_quads: wgpu::RenderPipeline,
    rect_quads: wgpu::RenderPipeline,
    shadows: wgpu::RenderPipeline,
    #[cfg(feature = "fast")]
    path_rasterization: wgpu::RenderPipeline,
    #[cfg(feature = "fast")]
    paths: wgpu::RenderPipeline,
    #[cfg(not(feature = "fast"))]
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
    #[cfg(not(feature = "fast"))]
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

#[cfg(not(feature = "fast"))]
const PATH_DATA_TEXEL_BYTES: u32 = 16;

#[cfg(not(feature = "fast"))]
struct PathDataStorage {
    width: u32,
    height: u32,
    max_texture_dimension: u32,
    texture: wgpu::Texture,
    bases_buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    paints: Vec<PathPaint>,
    curves: Vec<PathCurve>,
    tiles: Vec<PathTile>,
    packed_bytes: Vec<u8>,
}

#[cfg(not(feature = "fast"))]
impl PathDataStorage {
    fn new(device: &wgpu::Device, layout: &wgpu::BindGroupLayout) -> Self {
        let max_texture_dimension = device.limits().max_texture_dimension_2d;
        // Keeping width a multiple of 16 texels ensures row_bytes is a multiple of 256.
        let width = (max_texture_dimension.min(2048) / 16 * 16).max(16);
        let height = 1;
        let texture = Self::create_texture(device, width, height);
        let bases_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("path_data_bases"),
            size: std::mem::size_of::<PathDataBases>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = Self::create_bind_group(device, layout, &texture, &bases_buffer);
        Self {
            width,
            height,
            max_texture_dimension,
            texture,
            bases_buffer,
            bind_group,
            paints: Vec::new(),
            curves: Vec::new(),
            tiles: Vec::new(),
            packed_bytes: Vec::new(),
        }
    }

    fn create_texture(device: &wgpu::Device, width: u32, height: u32) -> wgpu::Texture {
        device.create_texture(&wgpu::TextureDescriptor {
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
        })
    }

    fn create_bind_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        texture: &wgpu::Texture,
        bases_buffer: &wgpu::Buffer,
    ) -> wgpu::BindGroup {
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("path_data_bind_group"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: bases_buffer,
                        offset: 0,
                        size: Some(PATH_DATA_BASES_SIZE),
                    }),
                },
            ],
        })
    }

    fn prepare_and_upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layout: &wgpu::BindGroupLayout,
        paths: &[PaintedPath],
    ) -> anyhow::Result<()> {
        self.paints.clear();
        self.curves.clear();
        self.tiles.clear();
        for path in paths {
            path.append_to(&mut self.paints, &mut self.curves, &mut self.tiles);
        }
        if self.tiles.is_empty() {
            return Ok(());
        }

        self.packed_bytes.clear();
        let curve_bytes = unsafe { WgpuRenderer::instance_bytes(&self.curves) };
        self.packed_bytes.extend_from_slice(curve_bytes);
        let aligned_paint_offset = self
            .packed_bytes
            .len()
            .next_multiple_of(PATH_DATA_TEXEL_BYTES as usize);
        self.packed_bytes.resize(aligned_paint_offset, 0);
        let paint_word_base = u32::try_from(aligned_paint_offset / 4)
            .map_err(|_| anyhow::anyhow!("path curve data exceeds u32 word addressing"))?;
        let paint_bytes = unsafe { WgpuRenderer::instance_bytes(&self.paints) };
        self.packed_bytes.extend_from_slice(paint_bytes);

        let row_bytes = (self.width * PATH_DATA_TEXEL_BYTES) as usize;
        let needed_rows = (self.packed_bytes.len().div_ceil(row_bytes) as u32).max(1);
        anyhow::ensure!(
            needed_rows <= self.max_texture_dimension,
            "path data requires {needed_rows} rows, exceeding max texture dimension {}",
            self.max_texture_dimension
        );
        self.packed_bytes
            .resize(needed_rows as usize * row_bytes, 0);

        if needed_rows > self.height {
            let new_height = needed_rows
                .next_power_of_two()
                .min(self.max_texture_dimension);
            self.texture = Self::create_texture(device, self.width, new_height);
            self.height = new_height;
            self.bind_group =
                Self::create_bind_group(device, layout, &self.texture, &self.bases_buffer);
        }

        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &self.packed_bytes,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row_bytes as u32),
                rows_per_image: Some(needed_rows),
            },
            wgpu::Extent3d {
                width: self.width,
                height: needed_rows,
                depth_or_array_layers: 1,
            },
        );

        let bases = PathDataBases {
            curve_word_base: 0,
            paint_word_base,
            pad0: 0,
            pad1: 0,
        };
        queue.write_buffer(&self.bases_buffer, 0, bytemuck::bytes_of(&bases));
        Ok(())
    }
}

pub struct WgpuRenderer {
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    surface: wgpu::Surface<'static>,
    surface_config: wgpu::SurfaceConfiguration,
    pipelines: Arc<WgpuPipelines>,
    bind_group_layouts: WgpuBindGroupLayouts,
    atlas: Arc<WgpuAtlas>,
    #[cfg(feature = "fast")]
    atlas_sampler: wgpu::Sampler,
    globals_buffer: wgpu::Buffer,
    #[cfg(feature = "fast")]
    path_globals_offset: u64,
    gamma_offset: u64,
    globals_bind_group: wgpu::BindGroup,
    #[cfg(feature = "fast")]
    path_globals_bind_group: wgpu::BindGroup,
    instance_buffer: wgpu::Buffer,
    instance_buffer_capacity: u64,
    #[cfg(not(feature = "fast"))]
    instance_buffer_alignment: u64,
    #[cfg(feature = "fast")]
    path_targets: Option<PathTargets>,
    rendering_params: RenderingParameters,
    adapter_info: wgpu::AdapterInfo,
    #[cfg(feature = "fast")]
    fast_frame: fast::frame::FrameState,
    #[cfg(feature = "fast")]
    dynamic_textures: Arc<super::dynamic_textures::DynamicTextures>,
    #[cfg(not(feature = "fast"))]
    path_data: PathDataStorage,
    #[cfg(not(feature = "fast"))]
    polychrome_sprites: RefCell<Vec<PolychromeSprite>>,
}

impl WgpuRenderer {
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

        // Safety: The caller guarantees that the window handle is valid for the
        // lifetime of this renderer. In practice, the RawWindow struct is created
        // from the native window handles and the surface is dropped before the window.
        let surface = unsafe {
            context
                .instance
                .create_surface_unsafe(target)
                .map_err(|e| anyhow::anyhow!("Failed to create surface: {e}"))?
        };

        let surface_caps = surface.get_capabilities(&context.adapter);
        anyhow::ensure!(
            !surface_caps.formats.is_empty(),
            "Surface has no supported formats for adapter backend {:?}",
            context.adapter.get_info().backend
        );
        anyhow::ensure!(
            !surface_caps.alpha_modes.is_empty(),
            "Surface has no supported alpha modes for adapter backend {:?}",
            context.adapter.get_info().backend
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
            .or_else(|| surface_caps.formats.iter().find(|f| !f.is_srgb()).copied())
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

        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: config.size.width.0 as u32,
            height: config.size.height.0 as u32,
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode,
            view_formats: vec![],
        };
        surface.configure(&context.device, &surface_config);

        let device = Arc::clone(&context.device);
        let queue = Arc::clone(&context.queue);
        let dual_source_blending = context.supports_dual_source_blending();

        let rendering_params = RenderingParameters::new(&context.adapter, surface_format);
        let bind_group_layouts = context
            .render_layouts
            .get_or_init(|| Self::create_bind_group_layouts(&device))
            .clone();
        let key = PipelineKey {
            surface_format,
            alpha_mode,
            path_sample_count: rendering_params.path_sample_count,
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
        let pipelines = context.render_pipelines.get_or_insert_with(key, || {
            Self::create_pipelines(
                &device,
                shader,
                &bind_group_layouts,
                surface_format,
                alpha_mode,
                rendering_params.path_sample_count,
                dual_source_blending,
            )
        });

        let (_atlas, _atlas_sampler_unused, atlas, atlas_sampler) = if let Some(atlas) = existing_atlas {
            let (_, sampler) = atlas.render_resources();
            ((), (), atlas, sampler)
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
            ));
            ((), (), atlas, sampler)
        };
        #[cfg(not(feature = "fast"))]
        let _ = atlas_sampler;

        let uniform_alignment = device.limits().min_uniform_buffer_offset_alignment as u64;
        let globals_size = std::mem::size_of::<GlobalParams>() as u64;
        let gamma_size = std::mem::size_of::<GammaParams>() as u64;
        #[cfg(feature = "fast")]
        let (path_globals_offset, gamma_offset) = {
            let path_globals_offset = globals_size.next_multiple_of(uniform_alignment);
            let gamma_offset =
                (path_globals_offset + globals_size).next_multiple_of(uniform_alignment);
            (path_globals_offset, gamma_offset)
        };
        #[cfg(not(feature = "fast"))]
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

        #[cfg(feature = "fast")]
        let path_globals_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("path_globals_bind_group"),
            layout: &bind_group_layouts.globals,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &globals_buffer,
                        offset: path_globals_offset,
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

        #[cfg(not(feature = "fast"))]
        let path_data = PathDataStorage::new(&device, &bind_group_layouts.path_data);

        let adapter_info = context.adapter.get_info();

        let renderer = Self {
            device,
            queue,
            surface,
            surface_config,
            pipelines,
            bind_group_layouts,
            atlas,
            #[cfg(feature = "fast")]
            atlas_sampler,
            globals_buffer,
            #[cfg(feature = "fast")]
            path_globals_offset,
            gamma_offset,
            globals_bind_group,
            #[cfg(feature = "fast")]
            path_globals_bind_group,
            instance_buffer,
            instance_buffer_capacity: initial_instance_buffer_capacity,
            #[cfg(not(feature = "fast"))]
            instance_buffer_alignment,
            #[cfg(feature = "fast")]
            path_targets: None,
            rendering_params,
            adapter_info,
            #[cfg(feature = "fast")]
            fast_frame: fast::frame::FrameState::default(),
            #[cfg(feature = "fast")]
            dynamic_textures: context.dynamic_textures.clone(),
            #[cfg(not(feature = "fast"))]
            path_data,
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

        #[cfg(not(feature = "fast"))]
        let path_data = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("path_data_layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Uint,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: Some(PATH_DATA_BASES_SIZE),
                    },
                    count: None,
                },
            ],
        });

        WgpuBindGroupLayouts {
            globals,
            textures,
            #[cfg(not(feature = "fast"))]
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
            assert!(std::mem::size_of::<Shadow>() == 112);
            assert!(std::mem::offset_of!(Shadow, order) == 0);
            assert!(std::mem::offset_of!(Shadow, blur_radius) == 4);
            assert!(std::mem::offset_of!(Shadow, bounds) == 8);
            assert!(std::mem::offset_of!(Shadow, corner_radii) == 24);
            assert!(std::mem::offset_of!(Shadow, content_mask) == 40);
            assert!(std::mem::offset_of!(Shadow, color) == 56);
            assert!(std::mem::offset_of!(Shadow, shape_bounds) == 72);
            assert!(std::mem::offset_of!(Shadow, shape_corner_radii) == 88);
            assert!(std::mem::offset_of!(Shadow, inset) == 104);
            assert!(std::mem::offset_of!(Shadow, pad) == 108);
        }
        const ATTRIBUTES: [wgpu::VertexAttribute; 12] = [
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
                format: wgpu::VertexFormat::Float32x4,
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
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 72,
                shader_location: 8,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 80,
                shader_location: 9,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 88,
                shader_location: 10,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 104,
                shader_location: 11,
                format: wgpu::VertexFormat::Uint32,
            },
        ];
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<Shadow>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &ATTRIBUTES,
        }
    }

    #[cfg(feature = "fast")]
    fn path_rasterization_vertex_layout() -> wgpu::VertexBufferLayout<'static> {
        const ATTRIBUTES: [wgpu::VertexAttribute; 11] = [
            wgpu::VertexAttribute {
                offset: 0,
                shader_location: 0,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 8,
                shader_location: 1,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 16,
                shader_location: 2,
                format: wgpu::VertexFormat::Uint32x2,
            },
            wgpu::VertexAttribute {
                offset: 24,
                shader_location: 3,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 40,
                shader_location: 4,
                format: wgpu::VertexFormat::Float32,
            },
            wgpu::VertexAttribute {
                offset: 44,
                shader_location: 5,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 60,
                shader_location: 6,
                format: wgpu::VertexFormat::Float32,
            },
            wgpu::VertexAttribute {
                offset: 64,
                shader_location: 7,
                format: wgpu::VertexFormat::Float32x4,
            },
            wgpu::VertexAttribute {
                offset: 80,
                shader_location: 8,
                format: wgpu::VertexFormat::Float32,
            },
            wgpu::VertexAttribute {
                offset: 88,
                shader_location: 9,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 96,
                shader_location: 10,
                format: wgpu::VertexFormat::Float32x2,
            },
        ];
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<PathRasterizationVertex>() as u64,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &ATTRIBUTES,
        }
    }

    #[cfg(feature = "fast")]
    fn path_sprite_vertex_layout() -> wgpu::VertexBufferLayout<'static> {
        const ATTRIBUTES: [wgpu::VertexAttribute; 2] = [
            wgpu::VertexAttribute {
                offset: 0,
                shader_location: 0,
                format: wgpu::VertexFormat::Float32x2,
            },
            wgpu::VertexAttribute {
                offset: 8,
                shader_location: 1,
                format: wgpu::VertexFormat::Float32x2,
            },
        ];
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<PathSprite>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &ATTRIBUTES,
        }
    }

    #[cfg(not(feature = "fast"))]
    fn path_tile_vertex_layout() -> wgpu::VertexBufferLayout<'static> {
        const {
            assert!(std::mem::size_of::<PathTile>() == 56);
            assert!(std::mem::size_of::<PathCurve>() == 40);
            assert!(std::mem::size_of::<PathPaint>() == 112);
            assert!(std::mem::size_of::<Background>() == 72);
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
        const ATTRIBUTES: [wgpu::VertexAttribute; 9] = [
            wgpu::VertexAttribute {
                offset: 0,
                shader_location: 0,
                format: wgpu::VertexFormat::Uint32,
            },
            wgpu::VertexAttribute {
                offset: 4,
                shader_location: 1,
                format: wgpu::VertexFormat::Uint32,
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
            #[cfg(feature = "fast")]
            assert!(std::mem::offset_of!(MonochromeSprite, pad) == 4);
            #[cfg(not(feature = "fast"))]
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
        path_sample_count: u32,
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
                               sample_count: u32,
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
                    count: sample_count,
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
            1,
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
            1,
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
            1,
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
            1,
            &[],
        );

        #[cfg(not(feature = "fast"))]
        let _ = path_sample_count;

        #[cfg(feature = "fast")]
        let path_rasterization = create_pipeline(
            "path_rasterization",
            "vs_path_rasterization",
            "fs_path_rasterization",
            &[&layouts.globals],
            &[Self::path_rasterization_vertex_layout()],
            wgpu::PrimitiveTopology::TriangleList,
            &[Some(wgpu::ColorTargetState {
                format: surface_format,
                blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            path_sample_count,
            &[],
        );

        #[cfg(feature = "fast")]
        let paths = {
            let paths_blend = wgpu::BlendState {
                color: wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::One,
                    dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                    operation: wgpu::BlendOperation::Add,
                },
                alpha: wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::One,
                    dst_factor: wgpu::BlendFactor::One,
                    operation: wgpu::BlendOperation::Add,
                },
            };

            create_pipeline(
                "paths",
                "vs_path",
                "fs_path",
                &[&layouts.globals, &layouts.textures],
                &[Self::path_sprite_vertex_layout()],
                wgpu::PrimitiveTopology::TriangleStrip,
                &[Some(wgpu::ColorTargetState {
                    format: surface_format,
                    blend: Some(paths_blend),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                1,
                &[],
            )
        };

        #[cfg(not(feature = "fast"))]
        let path_tiles = create_pipeline(
            "path_tiles",
            "vs_path_tile",
            "fs_path_tile",
            &[&layouts.globals, &layouts.path_data],
            &[Self::path_tile_vertex_layout()],
            wgpu::PrimitiveTopology::TriangleStrip,
            &[Some(color_target.clone())],
            1,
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
            1,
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
            1,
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
                1,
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
            1,
            &[],
        );

        WgpuPipelines {
            quads,
            solid_quads,
            rect_quads,
            shadows,
            #[cfg(feature = "fast")]
            path_rasterization,
            #[cfg(feature = "fast")]
            paths,
            #[cfg(not(feature = "fast"))]
            path_tiles,
            underlines,
            mono_sprites,
            subpixel_sprites,
            poly_sprites,
        }
    }

    pub fn update_drawable_size(&mut self, size: Size<DevicePixels>) {
        let width = size.width.0 as u32;
        let height = size.height.0 as u32;

        if width != self.surface_config.width || height != self.surface_config.height {
            self.surface_config.width = width.max(1);
            self.surface_config.height = height.max(1);
            self.surface.configure(&self.device, &self.surface_config);

            #[cfg(feature = "fast")]
            {
                self.path_targets = None;
                self.fast_frame = fast::frame::FrameState::default();
            }
            self.write_global_params(false);
        }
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
        #[cfg(feature = "fast")]
        let path_globals = GlobalParams {
            premultiplied_alpha: 0,
            ..globals
        };

        self.queue
            .write_buffer(&self.globals_buffer, 0, bytemuck::bytes_of(&globals));
        #[cfg(feature = "fast")]
        self.queue.write_buffer(
            &self.globals_buffer,
            self.path_globals_offset,
            bytemuck::bytes_of(&path_globals),
        );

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
        self.atlas.before_frame();

        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) => frame,
            wgpu::CurrentSurfaceTexture::Suboptimal(frame) => {
                drop(frame);
                self.surface.configure(&self.device, &self.surface_config);
                return Presentation::Retry;
            }
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&self.device, &self.surface_config);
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
        if let Err(error) = self.path_data.prepare_and_upload(
            &self.device,
            &self.queue,
            &self.bind_group_layouts.path_data,
            &scene.paths,
        ) {
            log::error!("Failed to prepare OHOS path data: {error:#}");
            self.queue.present(frame);
            return Presentation::Unavailable;
        }

        let instance_bindings = loop {
            let mut instance_offset: u64 = 0;
            if let Some(bindings) = self.write_scene_instances(scene, &mut instance_offset) {
                break bindings;
            }
            if self.instance_buffer_capacity >= 256 * 1024 * 1024 {
                log::error!(
                    "instance buffer size grew too large: {}",
                    self.instance_buffer_capacity
                );
                self.queue.present(frame);
                return Presentation::Unavailable;
            }
            self.grow_instance_buffer();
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

            let mut path_tile_cursor = 0usize;
            for batch in scene.batches() {
                match batch {
                    PrimitiveBatch::Quads(range) => {
                        self.draw_quads(range, instance_bindings.quads, &scene.quads, &mut pass);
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
                        let tiles_start = path_tile_cursor;
                        path_tile_cursor += scene.paths[range]
                            .iter()
                            .map(PaintedPath::tile_count)
                            .sum::<usize>();
                        self.draw_instances_with_texture(
                            tiles_start..path_tile_cursor,
                            instance_bindings.path_tiles,
                            &self.path_data.bind_group,
                            &self.pipelines.path_tiles,
                            &mut pass,
                        );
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
                    PrimitiveBatch::Surfaces(_surfaces) => {
                        // Surfaces are macOS-only for video playback
                    }
                    PrimitiveBatch::NativeViews(_) => {}
                }
            }
        }

        self.queue.submit(std::iter::once(encoder.finish()));
        self.queue.present(frame);
        Presentation::Presented
    }

    #[cfg(not(feature = "fast"))]
    fn draw_monochrome_sprites(
        &self,
        range: Range<usize>,
        texture_id: AtlasTextureId,
        binding: InstanceBinding,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> bool {
        let tex_info = self.atlas.get_texture_info(texture_id);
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
        let tex_info = self.atlas.get_texture_info(texture_id);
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
        let tex_info = self.atlas.get_texture_info(texture_id);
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
                Self::instance_bytes(&self.path_data.tiles),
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
    path_sample_count: u32,
    gamma_ratios: [f32; 4],
    grayscale_enhanced_contrast: f32,
    subpixel_enhanced_contrast: f32,
}

impl RenderingParameters {
    fn new(adapter: &wgpu::Adapter, surface_format: wgpu::TextureFormat) -> Self {
        use std::env;

        let format_features = adapter.get_texture_format_features(surface_format);
        let path_sample_count = [4, 2, 1]
            .into_iter()
            .find(|&n| format_features.flags.sample_count_supported(n))
            .unwrap_or(1);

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
            path_sample_count,
            gamma_ratios,
            grayscale_enhanced_contrast,
            subpixel_enhanced_contrast,
        }
    }
}
