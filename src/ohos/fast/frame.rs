// Copyright 2022-2025 Zed Industries, Inc.; Copyright 2026 Longbridge.
// SPDX-License-Identifier: Apache-2.0
// Adapted from gpui-fast-wgpu 0.1.23 for the OHOS vertex-buffer renderer.
//! A single vertex-buffer upload for the frame graph, followed by ordered
//! draws of root content, rounded groups and cached scroll tiles. The GLES
//! backend uses the native OHOS vertex layouts, without storage buffers.

use std::{borrow::Cow, ops::Range};

use anyhow::{Context as _, Result};
use gpui::{AtlasTextureId, PathCurve, PathPaint, PathTile, PrimitiveBatch, Scene};

use crate::ohos::wgpu_atlas::WgpuAtlas;
use crate::ohos::wgpu_renderer::fast::bind_groups::BindGroupCache;
use crate::ohos::wgpu_renderer::fast::layers::{composite, raster, TileCache};
use crate::ohos::wgpu_renderer::fast::pass_state::PassState;
use crate::ohos::wgpu_renderer::{
    InstanceBinding, PathDataTexture, WgpuBindGroupLayouts, WgpuPipelines, WgpuRenderer,
};

/// The renderer's state that outlives a frame.
#[derive(Default)]
pub(crate) struct FrameState {
    pub(crate) bind_groups: BindGroupCache,
    pub(crate) layers: TileCache,
    path_data: Option<PathDataTexture>,
    path_paints: Vec<PathPaint>,
    path_curves: Vec<PathCurve>,
    path_tiles: Vec<PathTile>,
}

/// The GPU objects a frame is recorded with, borrowed from whoever owns them:
/// the on-screen renderer, or the pixel tests' surfaceless harness.
pub(crate) struct FrameTarget<'a> {
    pub(crate) dynamic_textures: &'a crate::ohos::dynamic_textures::DynamicTextures,
    pub(crate) device: &'a wgpu::Device,
    pub(crate) queue: &'a wgpu::Queue,
    pub(crate) pipelines: &'a WgpuPipelines,
    pub(crate) bind_group_layouts: &'a WgpuBindGroupLayouts,
    pub(crate) atlas: &'a WgpuAtlas,
    pub(crate) atlas_sampler: &'a wgpu::Sampler,
    pub(crate) globals_bind_group: &'a wgpu::BindGroup,
    pub(crate) instance_buffer: &'a wgpu::Buffer,
    /// The buffer behind the globals bind groups, and where in it the gamma
    /// parameters are, for tile globals to share them.
    pub(crate) globals_buffer: &'a wgpu::Buffer,
    pub(crate) gamma_offset: u64,
    pub(crate) gamma_size: u64,
    /// The format of the frame's texture, which tiles share.
    pub(crate) format: wgpu::TextureFormat,
    pub(crate) premultiplied_alpha: bool,
}

/// The surface renderer and GPU tests record through this same interface.
pub(crate) trait FrameHost {
    fn frame_state(&mut self) -> &mut FrameState;
    fn reserve_instance_data(&mut self, size: u64) -> Result<()>;
    fn target(&self) -> FrameTarget<'_>;
}

impl FrameHost for WgpuRenderer {
    fn frame_state(&mut self) -> &mut FrameState {
        &mut self.fast_frame
    }

    fn reserve_instance_data(&mut self, size: u64) -> Result<()> {
        anyhow::ensure!(
            size <= self.device.limits().max_buffer_size.min(256 * 1024 * 1024),
            "scene instance data exceeds device buffer limit: {size}"
        );
        while size > self.instance_buffer_capacity {
            self.grow_instance_buffer();
        }
        Ok(())
    }

    fn target(&self) -> FrameTarget<'_> {
        FrameTarget {
            dynamic_textures: &self.dynamic_textures,
            device: &self.device,
            queue: &self.queue,
            pipelines: &self.pipelines,
            bind_group_layouts: &self.bind_group_layouts,
            atlas: &self.atlas,
            atlas_sampler: &self.atlas_sampler,
            globals_bind_group: &self.globals_bind_group,
            instance_buffer: &self.instance_buffer,
            globals_buffer: &self.globals_buffer,
            gamma_offset: self.gamma_offset,
            gamma_size: size_of::<super::super::GammaParams>() as u64,
            format: self.surface_config.format,
            premultiplied_alpha: self.surface_config.alpha_mode
                == wgpu::CompositeAlphaMode::PreMultiplied,
        }
    }
}

/// Where one scene's primitives landed in the instance buffer.
pub(crate) struct SceneUpload {
    quads: InstanceBinding,
    shadows: InstanceBinding,
    underlines: InstanceBinding,
    monochrome_sprites: InstanceBinding,
    subpixel_sprites: InstanceBinding,
    polychrome_sprites: InstanceBinding,
}

/// A scene the frame draws, with its paths packed into the frame's shared tile array.
struct PlannedScene<'a> {
    scene: &'a Scene,
    path_tile_starts: Vec<usize>,
    groups: Vec<GroupPlan>,
}

struct GroupPlan {
    texture: u32,
    content: usize,
}

pub(crate) struct DrawGraph<'a> {
    scenes: &'a [PlannedScene<'a>],
    uploads: &'a [SceneUpload],
}

fn plan_scene<'a>(
    scene: &'a Scene,
    scenes: &mut Vec<PlannedScene<'a>>,
    paints: &mut Vec<PathPaint>,
    curves: &mut Vec<PathCurve>,
    tiles: &mut Vec<PathTile>,
) -> usize {
    let mut groups = Vec::new();
    for sprite in &scene.polychrome_sprites {
        let Some(frame) =
            crate::ohos::wgpu_renderer::fast::rounded_clip::group(scene, sprite.tile.texture_id)
        else {
            continue;
        };
        let child = frame.content.scene().expect("rounded clip content");
        let content = plan_scene(child, scenes, paints, curves, tiles);
        groups.push(GroupPlan {
            texture: sprite.tile.texture_id.index,
            content,
        });
    }
    let mut path_tile_starts = Vec::new();
    if !scene.paths.is_empty() {
        path_tile_starts.reserve(scene.paths.len() + 1);
        for path in &scene.paths {
            path_tile_starts.push(tiles.len());
            path.append_to(paints, curves, tiles);
        }
        path_tile_starts.push(tiles.len());
    }
    let index = scenes.len();
    scenes.push(PlannedScene {
        scene,
        path_tile_starts,
        groups,
    });
    index
}

/// Records `scene` into `frame_view`, cleared to `clear` first, and submits it.
pub(crate) fn record_into(
    host: &mut impl FrameHost,
    scene: &Scene,
    frame_view: &wgpu::TextureView,
    clear: wgpu::Color,
) -> Result<Option<wgpu::SubmissionIndex>> {
    // State can change while the host lends out the native GPU resources.
    let mut state = std::mem::take(host.frame_state());
    let result = record_with(host, &mut state, scene, frame_view, clear);
    *host.frame_state() = state;
    result
}

fn record_with(
    host: &mut impl FrameHost,
    state: &mut FrameState,
    scene: &Scene,
    frame_view: &wgpu::TextureView,
    clear: wgpu::Color,
) -> Result<Option<wgpu::SubmissionIndex>> {
    state.bind_groups.begin_frame();

    // The layer tiles to rasterize before the frame draws them.
    let planned = state
        .layers
        .begin_frame(&scene.layers, composite::composited_tiles(scene));
    let rasters = raster::plan(&scene.layers, &planned);

    let mut paints = std::mem::take(&mut state.path_paints);
    let mut curves = std::mem::take(&mut state.path_curves);
    let mut tiles = std::mem::take(&mut state.path_tiles);
    let mut scenes = Vec::with_capacity(rasters.len() + 1);
    let mut raster_indices = Vec::with_capacity(rasters.len());
    for raster in &rasters {
        raster_indices.push(plan_scene(
            &raster.scene,
            &mut scenes,
            &mut paints,
            &mut curves,
            &mut tiles,
        ));
    }
    plan_scene(scene, &mut scenes, &mut paints, &mut curves, &mut tiles);

    let result = upload(host, &scenes, &tiles)
        .with_context(|| {
            format!(
                "scene too large: {} paths, {} shadows, {} quads, {} underlines, {} monochrome sprites, {} subpixel sprites, {} polychrome sprites, {} layer tiles to rasterize",
                scene.paths.len(),
                scene.shadows.len(),
                scene.quads.len(),
                scene.underlines.len(),
                scene.monochrome_sprites.len(),
                scene.subpixel_sprites.len(),
                scene.polychrome_sprites.len(),
                rasters.len(),
            )
        })
        .and_then(|(uploads, path_tiles)| {
            let target = host.target();
            if !paints.is_empty() {
                PathDataTexture::upload(
                    &mut state.path_data,
                    target.device,
                    target.queue,
                    &target.bind_group_layouts.path_data,
                    &paints,
                    &curves,
                )?;
            }
            state.layers.prepare(&target, &scene.layers, &planned);
            Ok(record(
                &target,
                state,
                scene,
                frame_view,
                clear,
                &rasters,
                &raster_indices,
                &scenes,
                &uploads,
                path_tiles,
            ))
        });
    if result.is_err() {
        // The tiles this frame was to rasterize were not.
        state.layers.clear();
    }

    paints.clear();
    curves.clear();
    tiles.clear();
    state.path_paints = paints;
    state.path_curves = curves;
    state.path_tiles = tiles;
    result
}

/// Each scene keeps its own instance ranges, but all scene and path tile data
/// share one staging allocation. Preserve OHOS image flags inside child scenes.
fn upload(
    host: &mut impl FrameHost,
    scenes: &[PlannedScene],
    path_tiles: &[PathTile],
) -> Result<(Vec<SceneUpload>, InstanceBinding)> {
    const SCENE_ARRAYS: usize = 6;
    let mut encoded = Vec::with_capacity(scenes.len());
    {
        let target = host.target();
        for planned in scenes {
            let mut scratch = Vec::new();
            let flags = target
                .atlas
                .encode_image_alpha(&planned.scene.polychrome_sprites, &mut scratch);
            if flags.as_ptr() == planned.scene.polychrome_sprites.as_ptr() {
                encoded.push(Cow::Borrowed(planned.scene.polychrome_sprites.as_slice()));
            } else {
                encoded.push(Cow::Owned(scratch));
            }
        }
    }
    let mut arrays = Vec::with_capacity(scenes.len() * SCENE_ARRAYS + 1);
    // SAFETY: GPUI primitives and path tiles are repr(C) plain data, with
    // layouts shared by the native OHOS vertex declarations and WGSL inputs.
    unsafe {
        for (planned, polychrome) in scenes.iter().zip(&encoded) {
            let scene = planned.scene;
            arrays.extend([
                WgpuRenderer::instance_bytes(&scene.quads),
                WgpuRenderer::instance_bytes(&scene.shadows),
                WgpuRenderer::instance_bytes(&scene.underlines),
                WgpuRenderer::instance_bytes(&scene.monochrome_sprites),
                WgpuRenderer::instance_bytes(&scene.subpixel_sprites),
                WgpuRenderer::instance_bytes(polychrome.as_ref()),
            ]);
        }
        arrays.push(WgpuRenderer::instance_bytes(path_tiles));
    }
    let mut strides = [
        size_of::<gpui::Quad>(),
        size_of::<gpui::Shadow>(),
        size_of::<gpui::Underline>(),
        size_of::<gpui::MonochromeSprite>(),
        size_of::<gpui::SubpixelSprite>(),
        size_of::<gpui::PolychromeSprite>(),
    ]
    .repeat(scenes.len());
    strides.push(size_of::<PathTile>());
    let mut offsets = Vec::with_capacity(arrays.len());
    let mut end = 0u64;
    for bytes in &arrays {
        let offset = end.next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT);
        offsets.push(offset);
        end = offset
            .checked_add((bytes.len() as u64).max(16))
            .context("scene upload overflow")?;
    }
    let end = end.next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT);
    host.reserve_instance_data(end)?;
    let target = host.target();
    if arrays.iter().any(|data| !data.is_empty()) {
        let mut view = target
            .queue
            .write_buffer_with(
                target.instance_buffer,
                0,
                wgpu::BufferSize::new(end).context("empty instance upload")?,
            )
            .context("instance upload rejected")?;
        let mut cursor = 0;
        for (&offset, data) in offsets.iter().zip(&arrays) {
            let offset = offset as usize;
            if cursor < offset {
                view.slice(cursor..offset).fill(0);
            }
            let next = offset + data.len();
            view.slice(offset..next).copy_from_slice(data);
            cursor = next;
        }
        if cursor < end as usize {
            view.slice(cursor..end as usize).fill(0);
        }
    }
    let bind = |index: usize| InstanceBinding {
        offset: offsets[index],
        stride: strides[index] as u64,
    };
    let uploads = (0..scenes.len())
        .map(|scene| {
            let first = scene * SCENE_ARRAYS;
            SceneUpload {
                quads: bind(first),
                shadows: bind(first + 1),
                underlines: bind(first + 2),
                monochrome_sprites: bind(first + 3),
                subpixel_sprites: bind(first + 4),
                polychrome_sprites: bind(first + 5),
            }
        })
        .collect();
    let path_tiles = bind(scenes.len() * SCENE_ARRAYS);
    Ok((uploads, path_tiles))
}

#[allow(clippy::too_many_arguments)]
fn record(
    target: &FrameTarget,
    state: &FrameState,
    scene: &Scene,
    frame_view: &wgpu::TextureView,
    clear: wgpu::Color,
    rasters: &[raster::TileRaster],
    raster_indices: &[usize],
    scenes: &[PlannedScene],
    uploads: &[SceneUpload],
    path_tiles: InstanceBinding,
) -> Option<wgpu::SubmissionIndex> {
    let graph = DrawGraph { scenes, uploads };
    let mut encoder = target
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("main_encoder"),
        });
    // Scenes are planned and uploaded tiles first, the frame's own last.
    for (index, tile) in rasters.iter().enumerate() {
        let scene_index = raster_indices[index];
        raster::rasterize(
            target,
            state,
            &mut encoder,
            &scene.layers,
            tile,
            &uploads[scene_index],
            path_tiles,
            &scenes[scene_index].path_tile_starts,
            &graph,
        );
    }
    let main = scenes.len() - 1;
    draw_scene(
        target,
        state,
        &mut encoder,
        &SceneDraw {
            scene,
            upload: &uploads[main],
            path_tiles,
            path_tile_starts: &scenes[main].path_tile_starts,
            view: frame_view,
            clear: Some(clear),
            label: "main_pass",
            globals: target.globals_bind_group,
            graph: &graph,
        },
    );
    target.queue.submit(std::iter::once(encoder.finish()))
}

/// A scene to draw, where, and with what.
pub(crate) struct SceneDraw<'a> {
    pub(crate) scene: &'a Scene,
    pub(crate) upload: &'a SceneUpload,
    pub(crate) path_tiles: InstanceBinding,
    pub(crate) path_tile_starts: &'a [usize],
    pub(crate) view: &'a wgpu::TextureView,
    pub(crate) clear: Option<wgpu::Color>,
    pub(crate) label: &'a str,
    /// The globals the scene's primitives are drawn with.
    pub(crate) globals: &'a wgpu::BindGroup,
    pub(crate) graph: &'a DrawGraph<'a>,
}

struct DrawStep<'a> {
    scene: &'a Scene,
    upload: &'a SceneUpload,
    path_tile_starts: &'a [usize],
    batch: PrimitiveBatch,
    clip: Option<usize>,
}

#[allow(clippy::too_many_arguments)]
fn collect_steps<'a>(
    scene: &'a Scene,
    upload: &'a SceneUpload,
    path_tile_starts: &'a [usize],
    graph: &'a DrawGraph<'a>,
    clips: &mut Vec<crate::ohos::wgpu_renderer::fast::rounded_clip::Clip>,
    binding: Option<usize>,
    steps: &mut Vec<DrawStep<'a>>,
    clip_sets: &mut Vec<Vec<crate::ohos::wgpu_renderer::fast::rounded_clip::Clip>>,
) {
    for batch in scene.batches() {
        if let PrimitiveBatch::PolychromeSprites {
            texture_id,
            ref range,
        } = &batch
        {
            if crate::ohos::wgpu_renderer::fast::rounded_clip::group(scene, *texture_id).is_some() {
                let plan = graph
                    .scenes
                    .iter()
                    .find(|plan| std::ptr::eq(plan.scene, scene))
                    .expect("planned clip scene");
                let group = plan
                    .groups
                    .iter()
                    .find(|group| group.texture == texture_id.index)
                    .expect("planned clip group");
                let child = &graph.scenes[group.content];
                for index in range.clone() {
                    clips.push(crate::ohos::wgpu_renderer::fast::rounded_clip::Clip::new(
                        &scene.polychrome_sprites[index],
                        child.scene,
                    ));
                    let child_binding = clip_sets.len();
                    clip_sets.push(clips.clone());
                    collect_steps(
                        child.scene,
                        &graph.uploads[group.content],
                        &child.path_tile_starts,
                        graph,
                        clips,
                        Some(child_binding),
                        steps,
                        clip_sets,
                    );
                    clips.pop();
                }
                continue;
            }
        }
        steps.push(DrawStep {
            scene,
            upload,
            path_tile_starts,
            batch,
            clip: binding,
        });
    }
}

/// Records the pass that draws `draw.scene` into `draw.view`.
pub(crate) fn draw_scene(
    target: &FrameTarget,
    state: &FrameState,
    encoder: &mut wgpu::CommandEncoder,
    draw: &SceneDraw,
) {
    let pipelines = target.pipelines;
    let texture_bind_group = |label: &str, view: &wgpu::TextureView| {
        state.bind_groups.texture(
            target.device,
            &target.bind_group_layouts.textures,
            target.atlas_sampler,
            label,
            view,
        )
    };
    let path_data_bind_group = state.path_data.as_ref().map(PathDataTexture::bind_group);

    let mut steps = Vec::new();
    let mut clip_sets = Vec::new();
    collect_steps(
        draw.scene,
        draw.upload,
        draw.path_tile_starts,
        draw.graph,
        &mut Vec::new(),
        None,
        &mut steps,
        &mut clip_sets,
    );
    let clip_data = (!clip_sets.is_empty()).then(|| {
        target
            .bind_group_layouts
            .rounded_clip
            .clip_sets(target.device, target.queue, &clip_sets)
    });
    let clip_binding = clip_data
        .as_ref()
        .map(|data| &data.0)
        .unwrap_or(&target.bind_group_layouts.rounded_clip.unmasked);
    let clip_alignment = clip_data.as_ref().map_or(0, |data| data.1);

    let mut pass = begin_main_pass(encoder, draw.view, draw.label, draw.clear);
    let mut bound = PassState::default();
    for step in steps {
        let upload = step.upload;
        let scene = step.scene;
        let clip_offset = step
            .clip
            .map_or(0, |index| (index as u32 + 1) * clip_alignment);
        pass.set_bind_group(3, clip_binding, &[clip_offset]);
        match step.batch {
            PrimitiveBatch::Quads(range) => {
                use crate::ohos::quad_pipeline::QuadPipeline;
                let mut start = range.start;
                while start < range.end {
                    let kind = QuadPipeline::for_quad(&scene.quads[start]);
                    let mut end = start + 1;
                    while end < range.end && QuadPipeline::for_quad(&scene.quads[end]) == kind {
                        end += 1;
                    }
                    let pipeline = match kind {
                        QuadPipeline::General => &pipelines.quads,
                        QuadPipeline::Solid => &pipelines.solid_quads,
                        QuadPipeline::Rect => &pipelines.rect_quads,
                    };
                    draw_batch(
                        &mut pass,
                        &mut bound,
                        draw.globals,
                        target.instance_buffer,
                        pipeline,
                        &upload.quads,
                        None,
                        start..end,
                    );
                    start = end;
                }
            }
            PrimitiveBatch::Shadows(range) => draw_batch(
                &mut pass,
                &mut bound,
                draw.globals,
                target.instance_buffer,
                &pipelines.shadows,
                &upload.shadows,
                None,
                range,
            ),
            PrimitiveBatch::Paths(range) => {
                if range.is_empty() || step.path_tile_starts.is_empty() {
                    continue;
                }
                let tile_range =
                    step.path_tile_starts[range.start]..step.path_tile_starts[range.end];
                if let Some(path_bind_group) = path_data_bind_group {
                    draw_batch(
                        &mut pass,
                        &mut bound,
                        draw.globals,
                        target.instance_buffer,
                        &pipelines.path_tiles,
                        &draw.path_tiles,
                        Some(path_bind_group),
                        tile_range,
                    );
                }
            }
            PrimitiveBatch::Underlines(range) => draw_batch(
                &mut pass,
                &mut bound,
                draw.globals,
                target.instance_buffer,
                &pipelines.underlines,
                &upload.underlines,
                None,
                range,
            ),
            PrimitiveBatch::MonochromeSprites { texture_id, range } => {
                let Some(texture) = atlas_bind_group(target.atlas, texture_id) else {
                    continue;
                };
                draw_batch(
                    &mut pass,
                    &mut bound,
                    draw.globals,
                    target.instance_buffer,
                    &pipelines.mono_sprites,
                    &upload.monochrome_sprites,
                    Some(&texture),
                    range,
                );
            }
            PrimitiveBatch::SubpixelSprites { texture_id, range } => {
                let Some(texture) = atlas_bind_group(target.atlas, texture_id) else {
                    continue;
                };
                draw_batch(
                    &mut pass,
                    &mut bound,
                    draw.globals,
                    target.instance_buffer,
                    pipelines
                        .subpixel_sprites
                        .as_ref()
                        .unwrap_or(&pipelines.mono_sprites),
                    &upload.subpixel_sprites,
                    Some(&texture),
                    range,
                );
            }
            PrimitiveBatch::PolychromeSprites { texture_id, range }
                if composite::is_layer_texture(texture_id) =>
            {
                let sprites = &scene.polychrome_sprites;
                for run in composite::tile_runs(sprites, range) {
                    let Some(view) = composite::texture_for_batch(
                        &state.layers,
                        texture_id,
                        &sprites[run.clone()],
                    ) else {
                        continue;
                    };
                    draw_batch(
                        &mut pass,
                        &mut bound,
                        draw.globals,
                        target.instance_buffer,
                        &pipelines.poly_sprites,
                        &upload.polychrome_sprites,
                        Some(&texture_bind_group("layer_tile_bind_group", view)),
                        run,
                    );
                }
            }
            PrimitiveBatch::PolychromeSprites { texture_id, range } => {
                let texture =
                    if let Some(id) = gpui::DynamicTextureId::from_atlas_texture_id(texture_id) {
                        let Some(view) = target.dynamic_textures.view(id) else {
                            continue;
                        };
                        texture_bind_group("dynamic_texture_bind_group", &view)
                    } else {
                        let Some(bind_group) = atlas_bind_group(target.atlas, texture_id) else {
                            continue;
                        };
                        bind_group
                    };
                draw_batch(
                    &mut pass,
                    &mut bound,
                    draw.globals,
                    target.instance_buffer,
                    &pipelines.poly_sprites,
                    &upload.polychrome_sprites,
                    Some(&texture),
                    range,
                );
            }
            PrimitiveBatch::Surfaces(_) | PrimitiveBatch::NativeViews(_) => {}
        }
    }
    drop(pass);
}

fn atlas_bind_group(atlas: &WgpuAtlas, texture_id: AtlasTextureId) -> Option<wgpu::BindGroup> {
    atlas
        .get_texture_info(texture_id)
        .map(|info| info.bind_group)
}

/// Begins a pass that draws into `view`, cleared to `clear` if one is given.
fn begin_main_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    view: &'a wgpu::TextureView,
    label: &str,
    clear: Option<wgpu::Color>,
) -> wgpu::RenderPass<'a> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            resolve_target: None,
            ops: wgpu::Operations {
                load: match clear {
                    Some(color) => wgpu::LoadOp::Clear(color),
                    None => wgpu::LoadOp::Load,
                },
                store: wgpu::StoreOp::Store,
            },
            depth_slice: None,
        })],
        depth_stencil_attachment: None,
        ..Default::default()
    })
}

#[allow(clippy::too_many_arguments)]
fn draw_batch(
    pass: &mut wgpu::RenderPass<'_>,
    state: &mut PassState,
    globals: &wgpu::BindGroup,
    buffer: &wgpu::Buffer,
    pipeline: &wgpu::RenderPipeline,
    instances: &InstanceBinding,
    texture: Option<&wgpu::BindGroup>,
    range: Range<usize>,
) {
    if range.is_empty() {
        return;
    }
    state.set_pipeline(pass, pipeline);
    state.set_bind_group(pass, 0, globals);
    if let Some(texture) = texture {
        state.set_bind_group(pass, 1, texture);
    }
    let start = instances.offset + range.start as u64 * instances.stride;
    let end = instances.offset + range.end as u64 * instances.stride;
    pass.set_vertex_buffer(0, buffer.slice(start..end));
    pass.draw(0..4, 0..range.len() as u32);
}
