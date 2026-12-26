#![allow(unused)]
#![allow(clippy::identity_op)]

use bytemuck_derive::{Pod, Zeroable};
use glam::prelude::*;
use palette::Srgba;
use palette::cast::ComponentsInto;
use rustc_hash::FxHashMap as HashMap;
use rustc_hash::FxHashSet as HashSet;
use std::collections::BinaryHeap;
use std::num::{NonZeroU32, NonZeroU64};
use std::ops::Range;
use std::sync::Arc;
use std::sync::RwLock;
use strum::EnumCount;
use wgpu::util::DeviceExt;
use wgpu::{
    BindGroup, BindGroupLayout, Buffer, BufferDescriptor, BufferUsages, Color, ColorTargetState,
    Device, Extent3d, IndexFormat, RenderPass, RenderPipeline, Sampler, ShaderModule, Texture,
    TextureView,
};
use winit::dpi::PhysicalSize;

use crate::graphics::{
    self, Camera, DrawSpace, IntoGpuColor, RenderContext, Texture2D, TextureBundle,
    TextureBundleLoadSettings, TextureHandle,
    graphics_system::GraphicsSystem,
    helpers::{
        batchquadvertex::*,
        coord_mapping,
        quad_geometry::{quad_corners, top_left_offset},
    },
    texture_atlas::DynamicTextureAtlas,
};
use crate::{
    assets::{AssetHandle, AssetSystem},
    utils::*,
};

/// Specifies how to draw the quad.
#[derive(Debug, Clone, PartialEq)]
pub enum QuadTex {
    /// Just draws a colored quad
    None,
    /// Draws the quad using this texture, tinted by color
    Texture(TextureHandle),
}
/// Specifies how to draw the quad.
#[derive(Debug, Clone, PartialEq)]
enum InternalQuadTex {
    /// Uses the single white pixel texture
    None(TextureHandle),
    /// Draws the quad using this texture, tinted by color
    Texture(TextureHandle),
    /// Draws a colored circle
    Circle { normalized_thickness: f32 },
}

#[derive(Debug, Clone, PartialEq)]
struct Quad {
    topleft: Vec2,
    size: Vec2,
    angle: f32,
    /// If there is a texture set, this tints the texture, otherwise the quad will have this color
    color: [f32; 4],
    texture: InternalQuadTex,
}

/// A simple wrapper that stores a quad and a corresponding layer
/// and texture atlas index for use in the binary heap
#[derive(Debug)]
struct BatchQuadEntry {
    layer: i32,
    draw_space: DrawSpace,
    used_texture_atlas_idx: usize,
    quad: Quad,
}
impl PartialEq for BatchQuadEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for BatchQuadEntry {}
// Equality follows the ordering keys; geometry containing floats is not Eq.
// sorts first by layer then by draw space and then by used_texture_atlas_idx
impl Ord for BatchQuadEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.layer
            .cmp(&other.layer)
            .then(self.draw_space.cmp(&other.draw_space))
            .then(
                self.used_texture_atlas_idx
                    .cmp(&other.used_texture_atlas_idx),
            )
    }
}

impl PartialOrd for BatchQuadEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

type QuadHeap = BinaryHeap<std::cmp::Reverse<BatchQuadEntry>>;

#[derive(Debug)]
struct Batch {
    atlas_idx: usize,
    vertices_range: Range<u64>,
    indices_end: u32,
    layer: i32,
    draw_space: DrawSpace,
}

/// This is only used internally to tell the render method where it is drawing
#[derive(Debug, strum::EnumCount, strum::FromRepr, strum::AsRefStr, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
enum BatchRenderTarget {
    Game,
    Surface,
}
impl Default for BatchRenderTarget {
    fn default() -> Self {
        return Self::Surface;
    }
}
impl BatchRenderTarget {
    fn preferred_texture_filtering(&self) -> wgpu::FilterMode {
        match self {
            Self::Game => wgpu::FilterMode::Nearest,
            Self::Surface => wgpu::FilterMode::Linear,
        }
    }
}

#[derive(Debug)]
struct CollectedQuadData {
    target: BatchRenderTarget,
    ctx: Arc<RwLock<GeeseContextHandle<BatchRenderer>>>,
    quads_to_draw: QuadHeap,
    /// This is filled whenever we get an AssetChanged event and then when we create the batches, we check if the quad's texture
    /// is in this set (so it has changed), and if so, we remove and re-add it to our atlasses.
    changed_asset_ids: HashSet<u64>,
    batches: Vec<Batch>,
    vertices_to_draw: Vec<QuadVertex>,

    atlasses_dirty: bool,
    // FIXME: Right now, only the layout of the first rendertarget is used (in Geese::new and on_assetchange)
    atlas_bgl: BindGroupLayout,
    texture_atlasses: Vec<(DynamicTextureAtlas, BindGroup)>,
}
impl CollectedQuadData {
    const DEFAULT_TEXATLAS_WIDTH: u32 = 2048;
    const DEFAULT_TEXATLAS_HEIGHT: u32 = 2048;

    fn new(target: BatchRenderTarget, ctx: Arc<RwLock<GeeseContextHandle<BatchRenderer>>>) -> Self {
        let (device, queue) = {
            let lock = ctx.read().unwrap();
            let graphics_sys = lock.get::<GraphicsSystem>();
            (graphics_sys.device().clone(), graphics_sys.queue().clone())
        };
        let atlas_bgl = Self::create_atlas_bind_group_layout(&device);

        let target_name = target.as_ref();
        let atlas_name = format!("BatchRenderer CollectedQuadData({target_name}) atlas");
        let first_atlas = DynamicTextureAtlas::new(
            &atlas_name,
            &device,
            &queue,
            Self::DEFAULT_TEXATLAS_WIDTH,
            Self::DEFAULT_TEXATLAS_HEIGHT,
            target.preferred_texture_filtering(),
        );
        let first_atlas_bg = Self::create_bind_group_for_atlas(&device, &atlas_bgl, &first_atlas);
        let mut texture_atlasses = vec![(first_atlas, first_atlas_bg)];

        Self {
            target,
            ctx,
            quads_to_draw: QuadHeap::new(),
            changed_asset_ids: HashSet::default(),
            batches: vec![],
            vertices_to_draw: Vec::with_capacity(1000),

            atlasses_dirty: false,
            atlas_bgl,
            texture_atlasses,
        }
    }

    /// Creates the BGL for the texture atlas
    fn create_atlas_bind_group_layout(device: &Device) -> BindGroupLayout {
        device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Atlas bind group layout"),
            entries: &[
                // Texture
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                // Sampler
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        })
    }

    /// Creates the bind group for the texture atlas
    fn create_bind_group_for_atlas(
        device: &Device,
        atlas_bgl: &BindGroupLayout,
        atlas: &DynamicTextureAtlas,
    ) -> BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(atlas.view()),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(atlas.sampler()),
                },
            ],
            layout: atlas_bgl,
            label: Some(&format!("Bind group for {:?}", atlas)),
        })
    }

    fn insert_texture_into_atlas(&mut self, handle: &TextureHandle) -> usize {
        let texture_size = {
            let c = self.ctx.read().unwrap();
            let asset_sys = c.get::<AssetSystem>();
            let tex = asset_sys.get(handle).unwrap().texture();
            UVec2::new(tex.size().width, tex.size().height)
        };
        let mut used_texture_atlas_idx = 0;
        for (idx, (atlas, _)) in self.texture_atlasses.iter_mut().enumerate() {
            if atlas.add_texture(handle.clone(), texture_size).is_ok() {
                used_texture_atlas_idx = idx;
                break;
            }
        }
        used_texture_atlas_idx
    }

    fn clear(&mut self) {
        self.quads_to_draw.clear();
        self.changed_asset_ids.clear();
        self.batches.clear();
        self.vertices_to_draw.clear();
    }

    /// Handles batching and issuing draw calls accordingly
    fn create_batches(&mut self, max_textures: u32) {
        let total_quads_to_draw = self.quads_to_draw.len();

        let mut previous_layer = 0;
        let mut previous_atlas_index = 0;
        let mut previous_draw_space = DrawSpace::World;
        let mut first_iteration = true;
        let mut num_quads_in_batch = 0;
        let mut last_batch_end_quad_idx: u64 = 0;
        let mut total_quads_processed = 0;
        loop {
            let current_quad = self.quads_to_draw.pop();
            // We have reached the end of the heap
            if current_quad.is_none() {
                break;
            };
            let entry = current_quad.unwrap().0;
            let quad = entry.quad;
            let current_layer = entry.layer;
            // this is mutable because it might get changed later when we assign a new atlas because the texture has changed
            let mut current_atlas_index = entry.used_texture_atlas_idx;
            let current_draw_space = entry.draw_space;
            // Since the quads are ordered by layer, this means that we have now iterated through
            // all quads in this layer and we need to create a batch with the last ones
            if !first_iteration
                && (current_layer != previous_layer
                    || current_atlas_index != previous_atlas_index
                    || current_draw_space != previous_draw_space)
            {
                let vertices_range = (last_batch_end_quad_idx * 4)..(total_quads_processed * 4);
                let indices_end = num_quads_in_batch as u32 * 6;
                self.batches.push(Batch {
                    atlas_idx: previous_atlas_index,
                    vertices_range,
                    indices_end,
                    layer: previous_layer,
                    draw_space: previous_draw_space,
                });
                last_batch_end_quad_idx = total_quads_processed;
                num_quads_in_batch = 0;
            }

            let center = quad.topleft - top_left_offset(quad.size, current_draw_space);
            let quad_pts = quad_corners(center, quad.size, quad.angle, current_draw_space);

            // Add the vertices of the quad to vertices, respecting size and attributes
            self.vertices_to_draw.reserve(4);
            #[allow(clippy::needless_range_loop)]
            for v in 0..4 {
                let vertex_pos = quad_pts[v];
                let mut vertex_tex_coords = Vec2::ZERO;

                let quad_shape = match &quad.texture {
                    InternalQuadTex::None(handle) | InternalQuadTex::Texture(handle) => {
                        if self.changed_asset_ids.contains(handle.id()) {
                            let mut prev_atlas = &mut self.texture_atlasses[current_atlas_index].0;
                            // remove the tex from the atlas it is currently in
                            prev_atlas.remove_texture(handle.clone());
                            // and find a new atlas which has enough space to fit the texture (since texture size could have changed, this might not be the same atlas)
                            current_atlas_index = self.insert_texture_into_atlas(handle);
                        }
                        let (atlas_tex_coords_start, atlas_tex_coords_end) = self.texture_atlasses
                            [current_atlas_index]
                            .0
                            .get_texture_coords(handle)
                            .expect("Texture coords should exist for each quad");

                        vertex_tex_coords = match v {
                            // Top left
                            0 => atlas_tex_coords_start,
                            // Bottom left
                            1 => Vec2::new(atlas_tex_coords_start.x, atlas_tex_coords_end.y),
                            // Bottom right
                            2 => atlas_tex_coords_end,
                            // Top right
                            3 => Vec2::new(atlas_tex_coords_end.x, atlas_tex_coords_start.y),
                            _ => unreachable!(),
                        };

                        VertexShape::Textured {}
                    }
                    InternalQuadTex::Circle {
                        normalized_thickness,
                    } => {
                        vertex_tex_coords = quad_corners(
                            Vec2::ZERO,
                            Vec2::ONE * 2.0,
                            0.0,
                            DrawSpace::SurfacePixels,
                        )[v];
                        VertexShape::Circle {
                            thickness: *normalized_thickness,
                        }
                    }
                };

                self.vertices_to_draw.push(QuadVertex::new(
                    vertex_pos,
                    quad.color,
                    vertex_tex_coords,
                    quad_shape,
                ));
            }

            first_iteration = false;
            previous_layer = current_layer;
            previous_atlas_index = current_atlas_index;
            previous_draw_space = current_draw_space;
            num_quads_in_batch += 1;
            total_quads_processed += 1;
        }

        // Create the last batch of this frame (with the remaining quads)
        let vertices_range = ((last_batch_end_quad_idx) * 4)..(self.vertices_to_draw.len() as u64);
        let indices_end = num_quads_in_batch as u32 * 6;
        self.batches.push(Batch {
            atlas_idx: previous_atlas_index,
            vertices_range,
            indices_end,
            layer: previous_layer,
            draw_space: previous_draw_space,
        });
    }
}

type SharedQuadData = Arc<wasm_sync::RwLock<[CollectedQuadData; BatchRenderTarget::COUNT]>>;

/// This is a collection of wgpu data which is cheap to clone (since its all just handles)
#[derive(Clone)]
struct BatchRendererGpuResources {
    vertex_buffer: wgpu::Buffer,
    index_buffer: wgpu::Buffer,

    render_pipeline: wgpu::RenderPipeline,

    globals_bind_group_layout: BindGroupLayout,
    world_game_bind_group: wgpu::BindGroup,
    world_surface_bind_group: wgpu::BindGroup,
    surface_pixels_bind_group: wgpu::BindGroup,
    ui_points_bind_group: wgpu::BindGroup,
}

/// A simple batch renderer that supports layering of quads
pub struct BatchRenderer {
    ctx: Arc<wasm_sync::RwLock<GeeseContextHandle<Self>>>,

    /// Specifies in which heap inside of `quads_to_draw` new quads will be recorded
    current_target: BatchRenderTarget,
    /// Each BatchRenderTarget will have its own data for quads which need to be drawn
    quad_data: SharedQuadData,

    gpu_data: BatchRendererGpuResources,
    clear_color: Color,
    // Resource creation/ asset management
    combined_vertices_to_draw: Vec<QuadVertex>,
    index_format: IndexFormat,
    shader_handle: AssetHandle<ShaderModule>,
    white_pixel_handle: TextureHandle,
}
#[allow(clippy::too_many_arguments)]
#[profiling::all_functions]
impl BatchRenderer {
    const MAX_QUAD_COUNT: usize = 20000;
    const MAX_VERTEX_COUNT: usize = BatchRenderer::MAX_QUAD_COUNT * 4;
    const MAX_INDEX_COUNT: usize = BatchRenderer::MAX_QUAD_COUNT * 6;

    fn on_record_game_commands(&mut self, _: &graphics::events::RecordGameRenderingCommands) {
        self.set_current_render_target(BatchRenderTarget::Game);
    }

    fn on_record_ui_commands(&mut self, _: &graphics::events::RecordUiRenderingCommands) {
        self.set_current_render_target(BatchRenderTarget::Surface);
    }

    fn on_collect_gpu_work(&mut self, event: &graphics::events::CollectGpuWork) {
        let gpu_data = self.gpu_data.clone();
        let mut working_quaddata = self.quad_data.clone();
        let render_view = self.ctx.read().unwrap().get::<Camera>().render_view();

        let viewport = render_view.game_viewport_surface_px;
        let surface_size = render_view.presentation_settings.surface_size;
        let idx_format = self.index_format;
        let clearcolor = self.clear_color;

        let layer_range = i32::MIN..i32::MAX;

        event.collector.push(move |render_context| {
            #[cfg(feature = "trace")]
            let prof = render_context.profiler.lock().unwrap();
            #[cfg(feature = "trace")]
            let mut profiler_scope = prof.scope("BatchRenderer render", &mut context.encoder);

            let mut do_clear = true;
            let mut vertex_buffer_offset = 0;
            for data in working_quaddata.write().unwrap().iter_mut() {
                if data.quads_to_draw.is_empty() && !do_clear {
                    continue;
                }

                data.create_batches(render_context.device.limits().max_bindings_per_bind_group / 2);
                // meaning if we will want to render quads with textures, which havent been rendered to any atlas yet or have changed
                if data.atlasses_dirty {
                    let mut atlas_encoder = render_context.device.create_command_encoder(
                        &wgpu::CommandEncoderDescriptor {
                            label: Some("Atlas command encoder"),
                        },
                    );

                    {
                        let lock = data.ctx.read().unwrap();
                        let asset_sys = lock.get::<AssetSystem>();
                        for (atlas, _) in &mut data.texture_atlasses {
                            atlas.rebuild_atlas(
                                |handle| asset_sys.get(handle).unwrap().texture(),
                                &mut atlas_encoder,
                            );
                        }
                    }
                    render_context.queue.submit(Some(atlas_encoder.finish()));
                    data.atlasses_dirty = false;
                }

                let vertex_slice: &[u8] = bytemuck::cast_slice(&data.vertices_to_draw);
                vertex_buffer_offset += vertex_slice.len() as u64;
                // Write the data from vertices to the vertex buffer
                // if this panics, increase MAX_QUAD_COUNT
                render_context.queue.write_buffer(
                    &gpu_data.vertex_buffer,
                    0,
                    bytemuck::cast_slice(&data.vertices_to_draw),
                );

                let (rpass_view, target_size) = match data.target {
                    BatchRenderTarget::Game => (
                        &render_context.game_view,
                        coord_mapping::game_target_size(
                            render_view.presentation_settings.game_resolution,
                        ),
                    ),
                    BatchRenderTarget::Surface => (&render_context.surface_view, surface_size),
                };
                let rpass_desc = wgpu::RenderPassDescriptor {
                    label: Some(&format!(
                        "BatchRenderer {} render pass",
                        data.target.as_ref()
                    )),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: rpass_view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: match do_clear {
                                true => wgpu::LoadOp::Clear(clearcolor),
                                false => wgpu::LoadOp::Load,
                            },
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                };
                do_clear = false;

                #[cfg(feature = "trace")]
                let mut rpass = profiler_scope.scoped_render_pass("main render pass", rpass_desc);
                #[cfg(not(feature = "trace"))]
                let mut rpass = render_context.encoder.begin_render_pass(&rpass_desc);

                // Matrices include presentation placement. Never apply the viewport twice.
                rpass.set_viewport(
                    0.0,
                    0.0,
                    target_size.x as f32,
                    target_size.y as f32,
                    0.0,
                    1.0,
                );

                for batch in &data.batches {
                    rpass.set_pipeline(&gpu_data.render_pipeline);

                    let globals = match (batch.draw_space, data.target) {
                        (DrawSpace::World, BatchRenderTarget::Game) => {
                            rpass.set_scissor_rect(0, 0, target_size.x, target_size.y);
                            &gpu_data.world_game_bind_group
                        }
                        (DrawSpace::World, BatchRenderTarget::Surface) => {
                            rpass.set_scissor_rect(
                                viewport.origin.x,
                                viewport.origin.y,
                                viewport.size.x,
                                viewport.size.y,
                            );
                            &gpu_data.world_surface_bind_group
                        }
                        (DrawSpace::SurfacePixels, BatchRenderTarget::Surface) => {
                            rpass.set_scissor_rect(0, 0, surface_size.x, surface_size.y);
                            &gpu_data.surface_pixels_bind_group
                        }
                        (DrawSpace::UiPoints, BatchRenderTarget::Surface) => {
                            rpass.set_scissor_rect(0, 0, surface_size.x, surface_size.y);
                            &gpu_data.ui_points_bind_group
                        }
                        _ => panic!("SurfacePixels and UiPoints require the surface render phase"),
                    };
                    rpass.set_bind_group(0, globals, &[]);

                    rpass.set_index_buffer(gpu_data.index_buffer.slice(..), idx_format);
                    rpass.set_vertex_buffer(
                        0,
                        gpu_data.vertex_buffer.slice(
                            (batch.vertices_range.start * VERTEX_SIZE as u64)
                                ..(batch.vertices_range.end * VERTEX_SIZE as u64),
                        ),
                    );

                    rpass.set_bind_group(1, &data.texture_atlasses[batch.atlas_idx].1, &[]);
                    rpass.draw_indexed(0..batch.indices_end, 0, 0..1);
                }

                data.clear();
            }
        });
    }

    fn set_current_render_target(&mut self, new_target: BatchRenderTarget) {
        if new_target != self.current_target {
            self.current_target = new_target;
        }
    }

    /// Records a new quad that needs to be drawn this frame with positive angles rotating CCW in World and CW in SurfacePixels/UiPoints.
    pub fn draw_quad<C: IntoGpuColor>(
        &mut self,
        topleft: Vec2,
        size: Vec2,
        angle: f32,
        color: C,
        texture: QuadTex,
        layer: i32,
        draw_space: DrawSpace,
    ) {
        assert!(topleft.is_finite() && size.is_finite() && angle.is_finite());
        assert!(size.x >= 0.0 && size.y >= 0.0);
        let mut used_texture_atlas_idx = 0;
        let mut internal_tex = match texture {
            // the white pixel/ circle is always in the first atlas since we add in in the new() function
            QuadTex::None => {
                used_texture_atlas_idx = 0;
                InternalQuadTex::None(self.white_pixel_handle.clone())
            }
            QuadTex::Texture(handle) => {
                let mut has_texture = false;
                for (idx, (atlas, _)) in self.quad_data.read().unwrap()
                    [self.current_target as usize]
                    .texture_atlasses
                    .iter()
                    .enumerate()
                {
                    if atlas.contains_texture(&handle) {
                        has_texture = true;
                        used_texture_atlas_idx = idx;
                        break;
                    }
                }
                if !has_texture {
                    let mut lock = self.quad_data.write().unwrap();
                    lock[self.current_target as usize].atlasses_dirty = true;
                    lock[self.current_target as usize].insert_texture_into_atlas(&handle);
                }
                InternalQuadTex::Texture(handle)
            }
        };

        let rgba: [f32; 4] = color.into_gpu_color();
        self.quad_data.write().unwrap()[self.current_target as usize]
            .quads_to_draw
            .push(std::cmp::Reverse(BatchQuadEntry {
                layer,
                draw_space,
                used_texture_atlas_idx,
                quad: Quad {
                    topleft,
                    size,
                    angle,
                    color: rgba,
                    texture: internal_tex,
                },
            }));
    }

    /// Records a new quad that needs to be drawn this frame. Draws the quad with its center at the `center` position and extending `size/2` to either side with positive angles rotating CCW in World and CW in SurfacePixels/UiPoints.
    pub fn draw_quad_with_center<C: IntoGpuColor>(
        &mut self,
        center: Vec2,
        size: Vec2,
        angle: f32,
        color: C,
        texture: QuadTex,
        layer: i32,
        draw_space: DrawSpace,
    ) {
        let topleft = center + top_left_offset(size, draw_space);
        self.draw_quad(topleft, size, angle, color, texture, layer, draw_space);
    }

    /// Records a new quad that needs to be drawn this frame. With positive angles rotating CCW in World and CW in SurfacePixels/UiPoints.
    pub fn draw_quad_with_bottomleft<C: IntoGpuColor>(
        &mut self,
        bottomleft: Vec2,
        size: Vec2,
        angle: f32,
        color: C,
        texture: QuadTex,
        layer: i32,
        draw_space: DrawSpace,
    ) {
        let topleft = bottomleft + Vec2::new(0.0, draw_space.top_sign() * size.y);
        self.draw_quad(topleft, size, angle, color, texture, layer, draw_space);
    }

    /// Notifies the BatchRenderer that this texture has changed it's content and needs to be updated
    pub fn mark_quad_texture_dirty(&mut self, texture: AssetHandle<TextureBundle>) {
        let mut data = self.quad_data.write().unwrap();
        for (idx, (atlas, _)) in data[self.current_target as usize]
            .texture_atlasses
            .iter_mut()
            .enumerate()
        {
            if atlas.contains_texture(&texture) {
                atlas.mark_texture_dirty(texture);
                data[self.current_target as usize].atlasses_dirty = true;
                break;
            }
        }
    }

    /// Records a new circle that needs to be drawn this frame
    pub fn draw_circle<C: IntoGpuColor>(
        &mut self,
        center: Vec2,
        radius: f32,
        thickness_px: f32,
        color: C,
        layer: i32,
        draw_space: DrawSpace,
    ) {
        let size = vec2(radius, radius);
        let topleft = center + top_left_offset(size, draw_space);

        let normalized_thickness = if radius == 0.0 {
            0.0
        } else {
            thickness_px / radius
        };

        let rgba: [f32; 4] = color.into_gpu_color();
        self.quad_data.write().unwrap()[self.current_target as usize]
            .quads_to_draw
            .push(std::cmp::Reverse(BatchQuadEntry {
                layer,
                draw_space,
                used_texture_atlas_idx: 0,
                quad: Quad {
                    topleft,
                    size,
                    angle: 0.0,
                    color: rgba,
                    texture: InternalQuadTex::Circle {
                        normalized_thickness,
                    },
                },
            }));
    }

    /// Reloads parts of the renderer depending on what asset changed. Ignored on wasm
    #[cfg(not(target_arch = "wasm32"))]
    fn on_assetchange(&mut self, event: &crate::assets::events::AssetChanged) {
        let lock = self.ctx.read().unwrap();
        let asset_sys = lock.get::<AssetSystem>();
        if event.asset_id == **self.shader_handle.id() {
            let graphics_sys = lock.get::<GraphicsSystem>();
            self.gpu_data.render_pipeline = Self::create_render_pipeline(
                graphics_sys.device(),
                &[
                    Some(&self.gpu_data.globals_bind_group_layout),
                    Some(&self.quad_data.read().unwrap()[0].atlas_bgl),
                ],
                asset_sys.get(&self.shader_handle).unwrap(),
                graphics_sys.get_game_view_format(),
            );
        } else {
            self.quad_data.write().unwrap()[self.current_target as usize]
                .changed_asset_ids
                .insert(event.asset_id);
        }
    }

    pub fn get_surface_size(&self) -> UVec2 {
        let l = self.ctx.read().unwrap();
        let size = l.get::<GraphicsSystem>().get_surface_resolution();
        UVec2::new(size.width, size.height)
    }

    /// Helper function for creating a new render pipeline
    fn create_render_pipeline(
        device: &Device,
        bind_group_layouts: &[Option<&BindGroupLayout>],
        shader: &ShaderModule,
        surface_format: wgpu::TextureFormat,
    ) -> RenderPipeline {
        // IDEA: Create pipelines with different bind group layouts beforehand
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("main"),
            bind_group_layouts,
            immediate_size: 0,
        });
        let color_state = Some(wgpu::ColorTargetState {
            format: surface_format,
            blend: Some(wgpu::BlendState::ALPHA_BLENDING),
            write_mask: wgpu::ColorWrites::ALL,
        });
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("batch renderer pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: shader,
                entry_point: Some("vert_main"),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: VERTEX_SIZE as wgpu::BufferAddress,
                    step_mode: wgpu::VertexStepMode::Vertex, // position        color       tex_coords
                    attributes: &VERTEX_ATTR,
                })],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: shader,
                entry_point: Some("fragment_main"),
                targets: &[color_state],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                front_face: wgpu::FrontFace::Ccw,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        })
    }

    /// Creates the BGL for the Globals struct in the shader
    fn create_globals_bind_group_layout(device: &Device) -> BindGroupLayout {
        device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Globals bind group layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: Some(NonZeroU64::new(64).unwrap()),
                },
                count: None,
            }],
        })
    }

    /// Creates the bind group for the Globals struct in the shader
    fn create_globals_bind_group(
        device: &wgpu::Device,
        globals_layout: &BindGroupLayout,
        shaderglobals: &Buffer,
    ) -> BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: shaderglobals.as_entire_binding(),
            }],
            layout: globals_layout,
            label: Some("Globals bind group"),
        })
    }

    /// Creates an array of indices, following the typical quad indexing method (0-1-2, 2-3-0)
    fn create_indices() -> [u32; BatchRenderer::MAX_INDEX_COUNT] {
        let mut indices: [u32; BatchRenderer::MAX_INDEX_COUNT] =
            [0; BatchRenderer::MAX_INDEX_COUNT];
        let mut offset = 0;
        (0..BatchRenderer::MAX_INDEX_COUNT)
            .step_by(6)
            .for_each(|i| {
                indices[i + 0] = 0 + offset;
                indices[i + 1] = 1 + offset;
                indices[i + 2] = 2 + offset;

                indices[i + 3] = 2 + offset;
                indices[i + 4] = 3 + offset;
                indices[i + 5] = 0 + offset;

                offset += 4;
            });
        indices
    }
}

impl GeeseSystem for BatchRenderer {
    const DEPENDENCIES: geese::Dependencies = dependencies()
        .with::<Mut<GraphicsSystem>>()
        .with::<Mut<AssetSystem>>()
        .with::<Mut<Camera>>();

    #[cfg(target_arch = "wasm32")]
    const EVENT_HANDLERS: EventHandlers<Self> = event_handlers()
        .with(Self::on_record_game_commands)
        .with(Self::on_record_ui_commands)
        .with(Self::on_collect_gpu_work);
    #[cfg(not(target_arch = "wasm32"))]
    const EVENT_HANDLERS: EventHandlers<Self> = event_handlers()
        .with(Self::on_assetchange)
        .with(Self::on_record_game_commands)
        .with(Self::on_record_ui_commands)
        .with(Self::on_collect_gpu_work);

    fn new(mut ctx: geese::GeeseContextHandle<Self>) -> Self {
        let graphics_sys = ctx.get::<GraphicsSystem>();
        let device = graphics_sys.device();

        let vertex_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("BatchRenderer vertex buffer"),
            size: (BatchRenderer::MAX_VERTEX_COUNT * size_of::<QuadVertex>()) as u64,
            usage: BufferUsages::VERTEX | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let indices = BatchRenderer::create_indices();
        let index_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Index Buffer"),
            contents: bytemuck::cast_slice(&indices),
            usage: wgpu::BufferUsages::INDEX,
        });

        // Set up a white 1x1 texture
        let queue = graphics_sys.queue();
        let white_pixel = TextureBundle::new(
            device,
            queue,
            "White pixel texture",
            wgpu::TextureDescriptor {
                size: wgpu::Extent3d::default(),
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8UnormSrgb,
                usage: wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::COPY_SRC,
                label: Some("White pixel texture descriptor"),
                view_formats: &[],
            },
            &wgpu::TextureViewDescriptor::default(),
            &wgpu::SamplerDescriptor {
                label: Some("white pixel sampler"),
                address_mode_u: wgpu::AddressMode::ClampToEdge,
                address_mode_v: wgpu::AddressMode::ClampToEdge,
                address_mode_w: wgpu::AddressMode::ClampToEdge,
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                //mipmap_filter: wgpu::FilterMode::Nearest,
                ..Default::default()
            },
            Some((
                &[255, 255, 255, 255],
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(4),
                    rows_per_image: None,
                },
            )),
        );

        let camera = ctx.get::<Camera>();
        let globals_bind_group_layout = Self::create_globals_bind_group_layout(device);

        let world_game_bind_group = Self::create_globals_bind_group(
            device,
            &globals_bind_group_layout,
            camera.world_to_game_clip_buffer(),
        );
        let world_surface_bind_group = Self::create_globals_bind_group(
            device,
            &globals_bind_group_layout,
            camera.world_to_surface_clip_buffer(),
        );
        let surface_pixels_bind_group = Self::create_globals_bind_group(
            device,
            &globals_bind_group_layout,
            camera.surface_pixels_to_clip_buffer(),
        );
        let ui_points_bind_group = Self::create_globals_bind_group(
            device,
            &globals_bind_group_layout,
            camera.ui_points_to_clip_buffer(),
        );
        drop(graphics_sys);
        drop(camera);

        let wrapped_ctx = Arc::new(wasm_sync::RwLock::new(ctx));
        let mut quad_data = core::array::from_fn(|idx| {
            CollectedQuadData::new(
                BatchRenderTarget::from_repr(idx).unwrap(),
                wrapped_ctx.clone(),
            )
        });

        let white_pixel_handle = {
            let mut lock = wrapped_ctx.write().unwrap();
            let mut asset_sys = lock.get_mut::<AssetSystem>();
            asset_sys.register(white_pixel)
        };
        // Insert the white pixel into each first atlas
        for data in &mut quad_data {
            data.texture_atlasses[0]
                .0
                .add_texture(white_pixel_handle.clone(), UVec2::new(1, 1));
        }

        let shader_handle = {
            let mut lock = wrapped_ctx.write().unwrap();
            lock.get_mut::<AssetSystem>()
                .load(asset_source!("../shaders/batch_renderer.wgsl"), ())
                .unwrap()
        };
        let render_pipeline = {
            let lock = wrapped_ctx.read().unwrap();
            let graphics_sys = lock.get::<GraphicsSystem>();
            Self::create_render_pipeline(
                graphics_sys.device(),
                &[
                    Some(&globals_bind_group_layout),
                    Some(&quad_data[0].atlas_bgl),
                ],
                lock.get::<AssetSystem>().get(&shader_handle).unwrap(),
                graphics_sys.get_game_view_format(),
            )
        };
        let quad_data = Arc::new(wasm_sync::RwLock::new(quad_data));
        let gpu_data = BatchRendererGpuResources {
            vertex_buffer,
            index_buffer,
            render_pipeline,

            globals_bind_group_layout,
            world_game_bind_group,
            world_surface_bind_group,
            surface_pixels_bind_group,
            ui_points_bind_group,
        };

        Self {
            ctx: wrapped_ctx,

            current_target: BatchRenderTarget::default(),
            quad_data,

            gpu_data,
            clear_color: Color::BLACK,
            combined_vertices_to_draw: Vec::with_capacity(2000),
            index_format: wgpu::IndexFormat::Uint32,
            shader_handle,
            white_pixel_handle,
        }
    }
}
