#![recursion_limit = "256"]

use encase::{ShaderType, UniformBuffer};
use glam::prelude::*;
use granular_core::{
    filewatcher::{self, FileWatcher},
    graphics::BindGroupBuilder,
    prelude::*,
};
use rapier2d::dynamics::{RigidBodyBuilder, RigidBodyHandle};
use rustc_hash::FxHashMap as HashMap;
#[cfg(all(not(target_arch = "wasm32"), debug_assertions))]
use std::path::PathBuf;
use std::{borrow::Cow, fmt::Display, ops::Range, sync::Arc};
use wgpu::{Buffer, util::DeviceExt};
use wgsl_preprocessor::include_file;

pub mod prelude {
    pub use super::{AdditionalMatNameFlags, CellStruct, MaterialStruct, UserShaderInput};
    pub use num_enum::IntoPrimitive;
    pub use proc_macros::MatName;
    pub use strum;
    pub use wgsl_preprocessor::include_file;
}

#[doc(hidden)]
pub mod __macro_support {
    pub use num_enum;
    pub use strum;
}

pub const GRID_WIDTH: u32 = 128;
pub const GRID_HEIGHT: u32 = 128;
// Each cell gets one bit inside these integers
pub const NUM_COLLISION_INTEGERS: u32 = (GRID_WIDTH * GRID_HEIGHT).div_ceil(32);
const MAX_NUM_QUEUED_SIMULATION_STEPS: u32 = 16;

mod shader_types;
mod sim_helpers;
use shader_types::{MaybeCell, RB, RBCell};
use sim_helpers::*;
mod sim_physics;
use sim_physics::SimPhysics;

struct CollisionReadback {
    result: Result<(), wgpu::BufferAsyncError>,
    rbs_snapshot: Vec<RB>,
}

use crate::shader_types::{
    MAYBECELL_FLAG_IS_SOME, RBCELL_FLAG_PIXELSCENE_COLOR, RBCELL_FLAG_VALID,
};

/// Is automatically implemented when you add `#[MatName]` (from `granular::simulation::prelude`) to your material name enum
pub trait MatName:
    'static
    + core::fmt::Debug
    + Display
    + Clone
    + Copy
    + core::hash::Hash
    + PartialEq
    + Eq
    + strum::IntoEnumIterator
    + Into<u32>
    + From<u32>
    + AdditionalMatNameFlags
{
}

/// Needs to be implemented for your MatName enum
pub trait AdditionalMatNameFlags {
    fn has_collision(&self) -> bool;
}
const FLAG_METHODS: &[FlagMethod] = &[FlagMethod {
    name: "has_collision",
    call: |x| x.has_collision(),
}];
struct FlagMethod {
    name: &'static str,
    call: fn(&dyn AdditionalMatNameFlags) -> bool,
}

/// Still needs `#[derive(ShaderType, Clone)]` and a `Default` implementation
pub trait MaterialStruct:
    'static + Default + Clone + encase::ShaderType + encase::ShaderSize + encase::internal::WriteInto
{
    fn density(&self) -> f32;
}

pub trait CellStruct:
    Sized
    + 'static
    + Send
    + Sync
    + Default
    + Clone
    + Copy
    + encase::ShaderType
    + encase::ShaderSize
    + encase::internal::WriteInto
{
    fn material_name(&self) -> u32;
    fn set_color(&mut self, new_color: Vec4);
}

/// Use this to pass your shaders to the simulation in `Simulation::init_simulation` or `Simulation::update_user_shaders`
#[derive(Debug, Clone)]
pub struct UserShaderInput {
    /// This is the root shader which includes the other `includes`
    pub main_shader: wgsl_preprocessor::IncludedFile,
    /// All the shader (even nested!) which get included by the `main_shader`
    pub includes: Vec<wgsl_preprocessor::IncludedFile>,
}

#[derive(Debug, Clone)]
struct SimulationPass {
    #[allow(unused)]
    name: String,
    pipeline: wgpu::ComputePipeline,
    dispatch_size: (u32, u32, u32),
}
impl SimulationPass {
    fn new(
        name: impl Into<String>,
        pipeline: wgpu::ComputePipeline,
        dispatch_size: (u32, u32, u32),
    ) -> Self {
        Self {
            name: name.into(),
            pipeline,
            dispatch_size,
        }
    }
}

#[derive(Debug, Clone)]
struct SimulationGpuResources {
    /// GPU buffer into which `cells_cpu_buffer` will get uploaded
    cpu_to_gpu_buffer: wgpu::Buffer,

    /// Is initialized after the user calls init
    simulation_passes: Vec<SimulationPass>,
    compute_pl_layout: Option<wgpu::PipelineLayout>,

    /// The shared bind group layout for the first bindgroup
    sim_bgl_a_b: wgpu::BindGroupLayout,
    /// The Ping-part of the ping pong bindgroup (stuff which changes each frame)
    sim_bind_group1_a: wgpu::BindGroup,
    /// The Pong-part of the ping pong bindgroup (stuff which changes each frame)
    sim_bind_group1_b: wgpu::BindGroup,
    /// Bindgroup for debug purposes
    debug_bind_group: (wgpu::BindGroup, wgpu::BindGroupLayout),
    /// Bindgroup which contains stuff like display texture or materials (which dont change every frame)
    sim_bind_group2: (wgpu::BindGroup, wgpu::BindGroupLayout),
    /// The bindgroup that the user can provide for display etc.
    user_bind_group: Option<(wgpu::BindGroup, wgpu::BindGroupLayout)>,

    /// This is a buffer with dynamic offset. Each time CollectGpuWork is handled,
    /// we check how many simulation steps have been queued and generate a `Params`
    /// struct for each of those upcoming steps. Then we encode all of those `Params`
    /// into this buffer and each simulation step gets a different (dynamic!) offset
    params_buffer: wgpu::Buffer,
    /// The GPU memory containing the materials
    materials_ssbo: Buffer,

    /// GPU storage for the RBCell's
    rb_cells_buffer: wgpu::Buffer,
    /// GPU storage for the RB's
    rbs_buffer: wgpu::Buffer,
    collision_data_buffer: wgpu::Buffer,
    collision_readback_buffer: wgpu::Buffer,
}

struct SharedSimAccess<C: CellStruct> {
    /// Buffer which gets written from the CPU (and basically stores the GPU equivalent of Option<Cell>)
    cells_cpu_buffer: Box<[MaybeCell<C>]>,
    /// Stores which indices of `cells_cpu_buffer` have changed
    cells_dirty_indices: Vec<usize>,
}

/// A falling sand simulation framework. Call `init_simulation` ASAP to initialize the simulation! Otherwise it will not run!
pub struct Simulation<N: MatName, M: MaterialStruct, C: CellStruct> {
    ctx: GeeseContextHandle<Self>,
    // How many times the simulation stepped a nonzero amount of times in the update function
    num_times_stepped: u32,
    is_initialized: bool,
    num_queued_steps: u32,

    gpu_data: SimulationGpuResources,

    /// One simulation pixel will be `display_scale`-many pixels on screen
    display_scale: f32,

    shared: Arc<wasm_sync::RwLock<SharedSimAccess<C>>>,

    /// Shader which **must** contain a definition for `struct Material` and `struct Cell` (with those names)
    user_definitions_shader: Option<UserShaderInput>,
    /// Shader which processes all the cells
    user_cell_process_shader: Option<UserShaderInput>,
    /// Shader, which is run to display the sim
    user_display_shader: Option<UserShaderInput>,

    /// Collected as paths to all parts (including user shaders) which form the main compute shader
    /// Mainly used for change detection and then reloading.
    #[cfg(all(not(target_arch = "wasm32"), debug_assertions))]
    shader_paths: Vec<PathBuf>,

    params: shader_types::Params,
    /// This is used for the dynamic-offset buffer. See SimulationGpuResources.params_buffer docs
    params_stride: u64,

    /// The handle to the texture which stores the color output of the simulation
    display_tex_handle: AssetHandle<TextureBundle>,
    /// The handle to the texture which stores debug stuff of the simulation
    debug_tex_handle: AssetHandle<TextureBundle>,

    /// Maps the enum values to an index in `materials`
    material_names: HashMap<N, usize>,
    /// Contains the materials, like they would be laid out in GPU memory
    materials: Vec<Option<M>>,

    /// The wrapper around Rapier2D
    physics: SimPhysics,
    // Size of total nr cells
    rb_cells_cpu: Box<[RBCell<C>]>,

    rb_cells_dirty_range: Range<usize>,
    /// CPU side storage of the GPU representation of Rigidbodies
    rbs: Vec<RB>,
    /// Maps a rapier RigidBodyHandle to an index into rbs
    rapier_rb_to_sim_rb: HashMap<RigidBodyHandle, usize>,
    /// Maps an index into rbs to a rapier RigidBodyHandle
    sim_rb_to_rapier_rb: HashMap<usize, RigidBodyHandle>,
    collision_readback_running: bool,
    debugdraw_colliders: bool,
}
impl<N: MatName, M: MaterialStruct, C: CellStruct> Simulation<N, M, C> {
    fn update(&mut self, _: &granular_core::events::timing::FixedTick<5000>) {
        if !self.is_initialized {
            return;
        }

        self.num_queued_steps = (self.num_queued_steps + 1).min(MAX_NUM_QUEUED_SIMULATION_STEPS);

        // if !self.collision_readback_running && self.num_times_stepped > 0 {
        //     context.encoder.copy_buffer_to_buffer(
        //         &self.collision_data_buffer,
        //         0,
        //         &self.collision_readback_buffer,
        //         0,
        //         self.collision_readback_buffer.size(),
        //     );
        // }

        // if !self.collision_readback_running && self.num_times_stepped > 0 {
        //     let mut future_exec = self.ctx.get_mut::<FutureExecutor>();
        //     let staging = self.collision_readback_buffer.clone();
        //     let rbs_snapshot = self.rbs.clone();
        //     let (tx, rx) = futures_channel::oneshot::channel();
        //     staging
        //         .slice(..)
        //         .map_async(wgpu::MapMode::Read, move |result| {
        //             let _ = tx.send(result);
        //         });
        //     future_exec.spawn(async move {
        //         let result = rx.await.expect("Mapping callback dropped");
        //         CollisionReadback {
        //             result,
        //             rbs_snapshot,
        //         }
        //     });
        //     drop(future_exec);
        //     self.collision_readback_running = true;
        // }

        self.num_times_stepped += 1;
    }

    // fn after_update(&mut self, _: &granular_core::graphics::events::FinishSimulation) {
    //     if self.collision_readback_running {
    //         self.collision_readback_buffer.unmap();
    //         self.collision_readback_running = false;
    //     }
    // }

    fn on_collect_gpu_work(&mut self, event: &crate::graphics::events::CollectGpuWork) {
        // gpu data, do steps
        // render
        if self.num_queued_steps == 0 {
            return;
        }

        let default_mat = M::default();
        let mut materials_buffer = encase::StorageBuffer::new(Vec::<u8>::new());
        let mats = self
            .materials
            .clone()
            .iter_mut()
            .map(|v| {
                if v.is_none() {
                    default_mat.clone()
                } else {
                    v.clone().unwrap()
                }
            })
            .collect::<Vec<M>>();
        let _ = materials_buffer.write(&mats);

        // Now clone all wgpu handles
        let gpu_data = self.gpu_data.clone();
        let shared_clone = self.shared.clone();

        // this is the size that the dynamic-offset params buffer needs to have this time
        // (since that varies based on self.num_queued_steps)
        // the buffer data for all the params of each queued update step
        assert!(self.num_queued_steps <= MAX_NUM_QUEUED_SIMULATION_STEPS);
        let params_buffer_size = self.params_stride as usize * self.num_queued_steps as usize;
        let mut params_buffer_bytes = vec![0; params_buffer_size];
        // buffer data for 1x Params (gets reused and then written into params_buffer_bytes in the loop)
        let mut one_params_bytes: [u8; size_of::<shader_types::Params>()] =
            [0; size_of::<shader_types::Params>()];
        // to be used inside the collector closure
        let starting_simulation_frame = self.params.tick;
        // Now "simulate" the upcoming values for Params and write them into the params dynamic-offset buffer
        for i in 0..self.num_queued_steps {
            // do other param updating here
            let mut writer = UniformBuffer::new(&mut one_params_bytes);
            let _ = writer.write(&self.params);
            let offset = i as usize * self.params_stride as usize;
            params_buffer_bytes[offset..offset + one_params_bytes.len()]
                .copy_from_slice(&one_params_bytes);
            self.params.tick += 1;
        }
        // variable which can be moved inside the collector closure
        let steps_queued = self.num_queued_steps;
        assert_eq!(
            starting_simulation_frame + self.num_queued_steps,
            self.params.tick
        );
        let params_stride = self.params_stride as u32;
        self.num_queued_steps = 0;

        event.collector.push(move |context| {
            // Updates the GPU-side materials buffer with the CPU data
            context
                .queue
                .write_buffer(&gpu_data.materials_ssbo, 0, &materials_buffer.into_inner());
            // Writes all the instances of Params (for each next queued step) into the shared dynamic-offset buffer
            context
                .queue
                .write_buffer(&gpu_data.params_buffer, 0, &params_buffer_bytes);

            let shared_lock = shared_clone.read().unwrap();
            if !shared_lock.cells_dirty_indices.is_empty() {
                let mut staging = context
                    .queue
                    .write_buffer_with(
                        &gpu_data.cpu_to_gpu_buffer,
                        0,
                        shared_lock.cells_cpu_buffer.size(),
                    )
                    .expect("Invalid buffer write");

                encase::StorageBuffer::new(EncaseStaging(&mut staging))
                    .write(shared_lock.cells_cpu_buffer.as_ref())
                    .expect("encase serialization failed");

                drop(shared_lock);
                let mut shared_lock = shared_clone.write().unwrap();
                let indices: Vec<usize> = std::mem::take(&mut shared_lock.cells_dirty_indices);
                for idx in indices {
                    // set is_some to false
                    shared_lock.cells_cpu_buffer[idx].flags &= !MAYBECELL_FLAG_IS_SOME;
                }
                drop(shared_lock);
            } else {
                drop(shared_lock);
            }

            let mut current_simulation_frame = starting_simulation_frame;
            for step in 0..steps_queued {
                #[cfg(feature = "trace")]
                profiling::scope!("simulation step");

                // offset of this step's Params in the shared dynamic-offset params buffer
                let dynamic_params_offset = step * params_stride;

                for pass in &gpu_data.simulation_passes {
                    #[cfg(feature = "trace")]
                    profiling::scope!(&pass.name);

                    #[cfg(feature = "trace")]
                    let mut compute_pass = profiler_scope.scoped_compute_pass(pass.name);
                    #[cfg(not(feature = "trace"))]
                    let mut compute_pass =
                        context
                            .encoder
                            .begin_compute_pass(&wgpu::ComputePassDescriptor {
                                label: Some(&pass.name),
                                timestamp_writes: None,
                            });
                    compute_pass.set_pipeline(&pass.pipeline);
                    if current_simulation_frame.is_multiple_of(2) {
                        compute_pass.set_bind_group(
                            0,
                            &gpu_data.sim_bind_group1_a,
                            &[dynamic_params_offset],
                        );
                    } else {
                        compute_pass.set_bind_group(
                            0,
                            &gpu_data.sim_bind_group1_b,
                            &[dynamic_params_offset],
                        );
                    }
                    compute_pass.set_bind_group(1, &gpu_data.sim_bind_group2.0, &[]);
                    if let Some(user_bg) = &gpu_data.user_bind_group {
                        compute_pass.set_bind_group(2, &user_bg.0, &[]);
                    }
                    compute_pass.set_bind_group(4, &gpu_data.debug_bind_group.0, &[]);
                    compute_pass.dispatch_workgroups(
                        pass.dispatch_size.0,
                        pass.dispatch_size.1,
                        pass.dispatch_size.2,
                    );
                }

                current_simulation_frame += 1;
            }
        });

        {

            // {
            //     // Write updated Rigidbody transforms to the sim buffer
            //     let mut staging = context
            //         .queue
            //         .write_buffer_with(&self.rbs_buffer, 0, self.rbs.size())
            //         .expect("Invalid buffer write");
            //     encase::StorageBuffer::new(EncaseStaging(&mut staging))
            //         .write(&self.rbs)
            //         .expect("encase serialization failed");
            // }
            // if !self.rb_cells_dirty_range.is_empty() {
            //     let dirty = &self.rb_cells_cpu[self.rb_cells_dirty_range.clone()];
            //     let offset_bytes = self.rb_cells_cpu[0..self.rb_cells_dirty_range.start].size();
            //     let size_bytes = dirty.size();

            //     let mut staging = context
            //         .queue
            //         .write_buffer_with(&self.rb_cells_buffer, offset_bytes.get(), size_bytes)
            //         .expect("Invalid buffer write");

            //     encase::StorageBuffer::new(EncaseStaging(&mut staging))
            //         .write(dirty)
            //         .expect("encase serialization failed");
            //     self.rb_cells_dirty_range = Range::default();
            // }
        }
    }

    fn on_game_render(&mut self, _: &graphics::events::RecordGameRenderingCommands) {
        let mut renderer = self.ctx.get_mut::<BatchRenderer>();
        let size = Vec2::new(GRID_WIDTH as f32, GRID_HEIGHT as f32) * self.display_scale;
        renderer.draw_quad_with_bottomleft(
            Vec2::ZERO,
            size,
            0.0,
            palette::named::WHITE,
            QuadTex::Texture(self.display_tex_handle.clone()),
            -10,
            DrawSpace::World,
        );
        renderer.mark_quad_texture_dirty(self.display_tex_handle.clone());
        renderer.draw_quad_with_bottomleft(
            Vec2::ZERO,
            size,
            0.0,
            palette::named::WHITE,
            QuadTex::Texture(self.debug_tex_handle.clone()),
            -9,
            DrawSpace::World,
        );
        renderer.mark_quad_texture_dirty(self.debug_tex_handle.clone());
    }

    fn on_collision_buffer_map(
        &mut self,
        event: &crate::future_executor::events::FutureReady<CollisionReadback>,
    ) {
        if !self.is_initialized || !self.collision_readback_running {
            return;
        }
        // if let Err(e) = &event.0.result {
        //     error!("Error while mapping collision readback buffer: {}", e);
        //     self.collision_readback_buffer.unmap();
        //     self.collision_readback_running = false;
        //     return;
        // }

        // let no_rbs = event.0.rbs_snapshot.is_empty();
        // let (world_voxels, rb_voxels) = {
        //     let mapped = self.collision_readback_buffer.slice(..).get_mapped_range();
        //     if let Err(e) = mapped {
        //         error!("Error while mapping collision readback buffer: {}", e);
        //         self.collision_readback_buffer.unmap();
        //         self.collision_readback_running = false;
        //         return;
        //     }
        //     let mapped = mapped.unwrap();

        //     let rbs = &event.0.rbs_snapshot;

        //     let mut world_voxels: Vec<IVec2> = Vec::new();
        //     let mut rb_voxels: Vec<Vec<(IVec2, f32)>> =
        //         (0..rbs.len()).map(|_| Vec::new()).collect();

        //     let mut current_rb_index = 0usize;
        //     let (chunks, remainder) = mapped.as_chunks::<4>();
        //     assert!(remainder.is_empty());

        //     for (word_idx, bytes) in chunks.iter().enumerate() {
        //         let mut bits = u32::from_le_bytes(*bytes);

        //         if word_idx < NUM_COLLISION_INTEGERS as usize {
        //             // World mask: bit index -> world grid position.
        //             while bits != 0 {
        //                 let bit = bits.trailing_zeros() as usize;
        //                 bits &= bits - 1;

        //                 let cell_idx = word_idx * 32 + bit;
        //                 // Ignore padding bits in the final world word.
        //                 if cell_idx >= Self::total_nr_cells() {
        //                     break;
        //                 }
        //                 let x = cell_idx % GRID_WIDTH as usize;
        //                 let y = cell_idx / GRID_WIDTH as usize;
        //                 world_voxels.push(IVec2::new(x as i32, y as i32));
        //             }
        //         } else {
        //             if no_rbs {
        //                 break;
        //             }

        //             // RB mask: bit index -> global rb_cells index.
        //             let rb_word_idx = word_idx - NUM_COLLISION_INTEGERS as usize;

        //             while bits != 0 {
        //                 let bit = bits.trailing_zeros() as usize;
        //                 let cell_idx = rb_word_idx * 32 + bit;
        //                 bits &= bits - 1;

        //                 // Advance to the body whose range could contain this cell.
        //                 while current_rb_index < rbs.len()
        //                     && cell_idx >= rbs[current_rb_index].rbcells_end as usize
        //                 {
        //                     current_rb_index += 1;
        //                 }

        //                 if current_rb_index == rbs.len() {
        //                     break;
        //                 }

        //                 let rb = &rbs[current_rb_index];
        //                 // Skip gaps between allocated body ranges, if any.
        //                 if cell_idx < rb.rbcells_start as usize {
        //                     continue;
        //                 }
        //                 let pos = self.rb_cells_cpu[cell_idx].rb_local_pos;
        //                 let matname: N = self.rb_cells_cpu[cell_idx]
        //                     .inner_cell
        //                     .material_name()
        //                     .into();
        //                 let mat_idx = self.material_names[&matname];
        //                 let material = self.materials[mat_idx].as_ref();

        //                 let density = if let Some(mat) = material {
        //                     mat.density()
        //                 } else {
        //                     error!(
        //                         "Did not find a material for material name {mat_idx}! Make sure to register the material before via `add_material`."
        //                     );
        //                     0.0
        //                 };
        //                 rb_voxels[current_rb_index].push((pos, density));
        //             }
        //         }
        //     }

        //     (world_voxels, rb_voxels)
        // };
        // debug!("Unmap colbuffer");
        // self.collision_readback_buffer.unmap();
        // self.physics.update_world_collider(world_voxels);

        // if !no_rbs {
        //     for (idx, voxels) in rb_voxels.into_iter().enumerate() {
        //         let rb_handle = self.sim_rb_to_rapier_rb[&idx];
        //         if voxels.is_empty() {
        //             trace!(
        //                 "Frame: {}, RB {idx} had zero colliders after simulation updated his colliders. Removing from simulation...",
        //                 self.frame
        //             );
        //             // self.remove_rigidbody(rb_handle);
        //         } else {
        //             // let _ = self.physics.update_rb_collider(rb_handle, &voxels);
        //         }
        //     }
        // }
        // self.collision_readback_running = false;
    }

    pub fn update_rb_force(&mut self, delta: Vec2) {
        if self.rbs.is_empty() {
            return;
        }
        let rb = self
            .physics
            .get_rigidbody(*self.rapier_rb_to_sim_rb.keys().nth(0).unwrap());
        rb.reset_forces(false);
        rb.add_force(delta, true);
    }

    pub fn toggle_debugdraw_colliders(&mut self) {
        self.debugdraw_colliders = !self.debugdraw_colliders;
    }

    fn on_display_game_render(&mut self, _: &graphics::events::RecordUiRenderingCommands) {
        if !self.debugdraw_colliders {
            return;
        }
        let disp_scale = self.display_scale;
        let mut debug = self.ctx.get_mut::<DebugDraw>();

        let color = vec4(0.0, 1.0, 0.2, 0.8);
        let thickness = 0.1 * disp_scale;
        let layer = 100;
        let draw_space = DrawSpace::World;

        self.physics.draw_each_collider(
            &mut *debug,
            |debug, center, size, angle| {
                debug.draw_rect_center(
                    center * disp_scale,
                    size * disp_scale,
                    angle,
                    color,
                    thickness,
                    layer,
                    draw_space,
                );
            },
            |debug, center, radius| {
                debug.draw_circle(
                    center * disp_scale,
                    radius * disp_scale,
                    thickness,
                    color,
                    layer,
                    draw_space,
                );
            },
            |debug, points| {
                let scaled: Vec<Vec2> = points.iter().map(|&point| point * disp_scale).collect();
                debug.draw_polyline(&scaled, color, thickness, layer, draw_space);
            },
        );
    }

    fn fixed_step(&mut self, _: &crate::events::timing::PhysicsTick) {
        if !self.is_initialized {
            return;
        }
        self.physics.step();

        for (rb_handle, rb_idx) in &self.rapier_rb_to_sim_rb {
            let pose = self.physics.get_rigidbody_pose(*rb_handle);
            // debug!("pos: {}", pose.0);
            self.rbs[*rb_idx].position = pose.0;
            self.rbs[*rb_idx].angle_degrees = pose.1.to_degrees();
            // self.rbs[*rb_idx].angle_degrees = (self.frame as f32 / 100.0).to_degrees();
        }
    }

    /// Call this to initialize the simulation. Before calling this, the simulation will not run!
    /// `definitions_shader` **must** contain a definition for `struct Material` and `struct Cell` (with those names)
    pub fn init_simulation(
        &mut self,
        definitions_shader: UserShaderInput,
        cell_process_shader: UserShaderInput,
        display_shader: UserShaderInput,
        bindgroup: (wgpu::BindGroup, wgpu::BindGroupLayout),
    ) {
        self.user_definitions_shader = Some(definitions_shader);
        self.user_cell_process_shader = Some(cell_process_shader);
        self.user_display_shader = Some(display_shader);
        self.gpu_data.user_bind_group = Some(bindgroup);
        self.rebuild_pipelines();
        self.num_queued_steps = 0;
        self.is_initialized = true;
    }

    pub fn update_user_shaders(
        &mut self,
        definitions_shader: UserShaderInput,
        cell_process_shader: UserShaderInput,
        display_shader: UserShaderInput,
    ) {
        self.user_definitions_shader = Some(definitions_shader);
        self.user_cell_process_shader = Some(cell_process_shader);
        self.user_display_shader = Some(display_shader);
    }

    /// Inserts a new material definition into the simulation
    pub fn add_material(&mut self, material_name: N, material_def: M) {
        // Finds the first None index in self.materials and inserts the material_def there.
        // If nothing is free, inserts material_def at the end of self.materials
        let index = if let Some((i, slot)) = self
            .materials
            .iter_mut()
            .enumerate()
            .find(|(_, mat)| mat.is_none())
        {
            *slot = Some(material_def);
            i
        } else {
            let i = self.materials.len();
            self.materials.push(Some(material_def));
            i
        };
        self.material_names.insert(material_name, index);
    }

    #[inline(always)]
    fn pos_to_idx(&self, pos: IVec2) -> usize {
        (pos.y * GRID_WIDTH as i32 + pos.x) as usize
    }

    pub fn set_cell(&mut self, pos: IVec2, cell: C) {
        let idx = self.pos_to_idx(pos);
        let mut lock = self.shared.write().unwrap();
        lock.cells_cpu_buffer[idx].inner_cell = cell;
        lock.cells_cpu_buffer[idx].flags = MAYBECELL_FLAG_IS_SOME;
        lock.cells_dirty_indices.push(idx);
    }

    #[cfg(all(not(target_arch = "wasm32"), debug_assertions))]
    fn on_filechange(&mut self, event: &filewatcher::events::FilesChanged) {
        for path in &event.paths {
            if self.shader_paths.contains(path) {
                self.rebuild_pipelines();
            }
        }
    }

    fn rebuild_pipelines(&mut self) {
        self.gpu_data.compute_pl_layout = Some(
            self.ctx
                .get::<GraphicsSystem>()
                .device()
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("compute pipeline layout"),
                    bind_group_layouts: &[
                        Some(&self.gpu_data.sim_bgl_a_b),
                        Some(&self.gpu_data.sim_bind_group2.1),
                        self.gpu_data.user_bind_group.as_ref().map(|v| &v.1),
                        None,
                        Some(&self.gpu_data.debug_bind_group.1),
                    ],
                    immediate_size: 0,
                }),
        );
        self.build_compute_shader();
    }

    /// Assembles the compute shader and returns the shader source as well as a list of dependencies
    fn build_compute_shader(&mut self) {
        let Some(definitions_shader) = self.user_definitions_shader.clone() else {
            error!("User definitions shader not set!");
            return;
        };
        let Some(process_shader) = self.user_cell_process_shader.clone() else {
            error!("User cell process shader not set!");
            return;
        };
        let Some(display_shader) = self.user_display_shader.clone() else {
            error!("User display shader not set!");
            return;
        };

        let mut all_dependencies = vec![];
        #[cfg(all(not(target_arch = "wasm32"), debug_assertions))]
        let shader_dump_dir = std::env::current_exe()
            .unwrap()
            .with_file_name("shader-build");
        #[cfg(all(not(target_arch = "wasm32"), debug_assertions))]
        std::fs::create_dir_all(&shader_dump_dir).unwrap();

        let definitions_shader_res = wgsl_preprocessor::Preprocessor::new(
            definitions_shader.main_shader,
            definitions_shader.includes,
        )
        .build();
        if let Err(e) = definitions_shader_res {
            error!("Error while preprocessing users definition shader: {}", e);
            return;
        }
        let mut definitions_shader = definitions_shader_res.unwrap();
        all_dependencies.push(definitions_shader.dependencies.clone());

        let mut flagmethods_sources = HashMap::default();
        for method in FLAG_METHODS {
            let signature = format!(
                "fn matname_{}(material: u32) -> bool {{\nswitch material {{\n",
                method.name
            );
            flagmethods_sources.insert(method.name, signature);
        }

        let mut material_constants = String::new();
        for mat_name in N::iter() {
            let mat_idx: u32 = mat_name.into();
            let matname_string = format!("MAT_{}", mat_name.to_string().to_uppercase());
            let const_mat_wgsl_string = format!("const {}: u32 = {};\n", matname_string, mat_idx);
            material_constants.push_str(&const_mat_wgsl_string);

            for method in FLAG_METHODS {
                let flag_value = (method.call)(&mat_name);
                // I know this is the same formatting Rust uses, but I want to be explicit
                let flag_value_str = if flag_value { "true" } else { "false" };
                let case_string = format!(
                    "case {} {{\nreturn {};\n}}\n",
                    matname_string, flag_value_str
                );
                let source = flagmethods_sources.get_mut(&method.name).unwrap();
                source.push_str(&case_string);
            }
        }
        material_constants.push('\n');

        let mut combined_flag_sources = String::new();
        for method in FLAG_METHODS {
            let source = flagmethods_sources.get_mut(&method.name).unwrap();
            source.push_str("case default {\nreturn false;\n}\n");
            source.push_str("}}\n\n");
            combined_flag_sources.push_str(source);
        }

        let inserted_source = format!("{}\n\n{}", material_constants, combined_flag_sources);
        definitions_shader.source.insert_str(0, &inserted_source);

        // Definitions shader is the first shader, so just validate it alone
        if let Err(e) = validate_wgsl(&definitions_shader.source) {
            error!(
                "Error while validating user definitions shader with inserted material name constants: {}",
                e
            );
            #[cfg(all(not(target_arch = "wasm32"), debug_assertions))]
            {
                let dumppath = shader_dump_dir.join("user_definitions.wgsl");
                let _ = std::fs::write(&dumppath, definitions_shader.source);
                error!("Shader source written to: {}", dumppath.display());
            }
            return;
        }

        let process_shader_res = wgsl_preprocessor::Preprocessor::new(
            process_shader.main_shader,
            process_shader.includes,
        )
        .build();
        if let Err(e) = process_shader_res {
            error!("Error while preprocessing users cell process shader: {}", e);
            return;
        }
        let process_shader = process_shader_res.unwrap();
        all_dependencies.push(process_shader.dependencies.clone());

        // Since the processing shader can use stuff before it, we need to make sure that stuff exists
        let mut compute_to_process_preprocessor = wgsl_preprocessor::Preprocessor::new(
            include_file!("shaders/compute_to_1process.wgsl"),
            vec![
                include_file!("shaders/shared.wgsl"),
                include_file!("shaders/debug_print.wgsl"),
                include_file!("shaders/blend_modes.wgsl"),
                include_file!("shaders/actions.wgsl"),
            ],
        );
        compute_to_process_preprocessor.define_value("GRID_WIDTH", GRID_WIDTH);
        compute_to_process_preprocessor.define_value("GRID_HEIGHT", GRID_HEIGHT);
        compute_to_process_preprocessor
            .define_value("NUM_COLLISION_INTEGERS", NUM_COLLISION_INTEGERS);
        compute_to_process_preprocessor
            .define_value("USER_DEFINITIONS_SHADER", definitions_shader.source);
        compute_to_process_preprocessor
            .define_value("USER_CELL_PROCESS_SHADER", process_shader.source);
        let compute_to_process_res = compute_to_process_preprocessor.build();
        if let Err(e) = compute_to_process_res {
            error!(
                "Error while preprocessing simulation shader until (incl.) users cell process shader: {}",
                e
            );
            return;
        }
        let compute_to_process_shader = compute_to_process_res.unwrap();
        all_dependencies.push(compute_to_process_shader.dependencies.clone());
        if let Err(e) = validate_wgsl(&compute_to_process_shader.source) {
            error!(
                "Error while validating simulation shader until (incl.) users cell process shader: {}",
                e
            );
            #[cfg(all(not(target_arch = "wasm32"), debug_assertions))]
            {
                let dumppath = shader_dump_dir.join("cell_process_shader.wgsl");
                let _ = std::fs::write(&dumppath, compute_to_process_shader.source);
                error!("Shader source written to: {}", dumppath.display());
            }
            return;
        }

        let display_shader_res = wgsl_preprocessor::Preprocessor::new(
            display_shader.main_shader,
            display_shader.includes,
        )
        .build();
        if let Err(e) = display_shader_res {
            error!("Error while preprocessing users display shader: {}", e);
            return;
        }
        let display_shader = display_shader_res.unwrap();
        all_dependencies.push(display_shader.dependencies.clone());

        let mut compute_to_display_preprocessor = wgsl_preprocessor::Preprocessor::new(
            include_file!("shaders/compute_to_2display.wgsl"),
            vec![],
        );
        compute_to_display_preprocessor.define_value("USER_DISPLAY_SHADER", display_shader.source);
        let compute_to_display_res = compute_to_display_preprocessor.build();
        if let Err(e) = compute_to_display_res {
            error!(
                "Error while preprocessing simulation shader until (incl.) users display shader: {}",
                e
            );
            return;
        }
        let compute_to_display_shader = compute_to_display_res.unwrap();
        all_dependencies.push(compute_to_display_shader.dependencies.clone());

        let process_and_display_shader_src = format!(
            "{}\n\n{}",
            compute_to_process_shader.source, compute_to_display_shader.source
        );
        if let Err(e) = validate_wgsl(&process_and_display_shader_src) {
            error!(
                "Error while validating simulation shader until (incl.) users display shader: {}",
                e
            );
            #[cfg(all(not(target_arch = "wasm32"), debug_assertions))]
            {
                let dumppath = shader_dump_dir.join("display_shader.wgsl");
                let _ = std::fs::write(&dumppath, process_and_display_shader_src);
                error!("Shader source written to: {}", dumppath.display());
            }
            return;
        }

        let mut compute_shader = wgsl_preprocessor::Preprocessor::new(
            include_file!("shaders/compute_to_3end.wgsl"),
            vec![],
        );
        let compute_shader_res = compute_shader.build();
        if let Err(e) = compute_shader_res {
            error!(
                "Error while preprocessing simulation compute to the end shader: {}",
                e
            );
            return;
        }
        let compute_shader = compute_shader_res.unwrap();
        all_dependencies.push(compute_shader.dependencies.clone());

        let full_shader_source = format!(
            "{}\n\n{}",
            process_and_display_shader_src, compute_shader.source
        );

        #[cfg(all(not(target_arch = "wasm32"), debug_assertions))]
        {
            self.shader_paths = all_dependencies.into_iter().flatten().collect();
            for path in &self.shader_paths {
                self.ctx.get_mut::<FileWatcher>().watch(path, true);
            }
        }

        #[cfg(all(not(target_arch = "wasm32"), debug_assertions))]
        {
            let dumppath = shader_dump_dir.join("full_simulation_shader.wgsl");
            let _ = std::fs::write(&dumppath, &full_shader_source);
        }

        let graphics_sys = self.ctx.get::<GraphicsSystem>();
        let device = graphics_sys.device();
        let shader_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Simulation main compute shader"),
            source: wgpu::ShaderSource::Wgsl(Cow::Owned(full_shader_source)),
        });
        self.gpu_data.simulation_passes = Self::create_simulation_passes(
            device,
            self.gpu_data.compute_pl_layout.as_ref().unwrap(),
            &shader_module,
        )
    }

    fn create_simulation_passes(
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        compute_shader: &wgpu::ShaderModule,
    ) -> Vec<SimulationPass> {
        let full_grid_dispatch = (GRID_WIDTH.div_ceil(8), GRID_HEIGHT.div_ceil(8), 1);
        let collision_dispatch = (NUM_COLLISION_INTEGERS.div_ceil(64), 1, 1);

        vec![
            SimulationPass::new(
                "prepare compute pass",
                device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("prepare compute pipeline"),
                    layout: Some(layout),
                    module: compute_shader,
                    entry_point: Some("prepare"),
                    compilation_options: Default::default(),
                    cache: None,
                }),
                full_grid_dispatch,
            ),
            SimulationPass::new(
                "insert bodies compute pass",
                device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("insert bodies compute pipeline"),
                    layout: Some(layout),
                    module: compute_shader,
                    entry_point: Some("insert_bodies"),
                    compilation_options: Default::default(),
                    cache: None,
                }),
                full_grid_dispatch,
            ),
            SimulationPass::new(
                "compose grid compute pass",
                device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("compose grid compute pipeline"),
                    layout: Some(layout),
                    module: compute_shader,
                    entry_point: Some("compose_grid"),
                    compilation_options: Default::default(),
                    cache: None,
                }),
                full_grid_dispatch,
            ),
            SimulationPass::new(
                "propose compute pass",
                device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("propose compute pipeline"),
                    layout: Some(layout),
                    module: compute_shader,
                    entry_point: Some("propose"),
                    compilation_options: Default::default(),
                    cache: None,
                }),
                full_grid_dispatch,
            ),
            SimulationPass::new(
                "resolve compute pass",
                device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("resolve compute pipeline"),
                    layout: Some(layout),
                    module: compute_shader,
                    entry_point: Some("resolve"),
                    compilation_options: Default::default(),
                    cache: None,
                }),
                full_grid_dispatch,
            ),
            SimulationPass::new(
                "commit compute pass",
                device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("commit compute pipeline"),
                    layout: Some(layout),
                    module: compute_shader,
                    entry_point: Some("commit"),
                    compilation_options: Default::default(),
                    cache: None,
                }),
                full_grid_dispatch,
            ),
            SimulationPass::new(
                "display compute pass",
                device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("display compute pipeline"),
                    layout: Some(layout),
                    module: compute_shader,
                    entry_point: Some("display"),
                    compilation_options: Default::default(),
                    cache: None,
                }),
                full_grid_dispatch,
            ),
            SimulationPass::new(
                "extract bodies compute pass",
                device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("extract bodies compute pipeline"),
                    layout: Some(layout),
                    module: compute_shader,
                    entry_point: Some("extract_bodies"),
                    compilation_options: Default::default(),
                    cache: None,
                }),
                full_grid_dispatch,
            ),
            SimulationPass::new(
                "create collision compute pass",
                device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("create collision compute pipeline"),
                    layout: Some(layout),
                    module: compute_shader,
                    entry_point: Some("create_collision"),
                    compilation_options: Default::default(),
                    cache: None,
                }),
                collision_dispatch,
            ),
        ]
    }

    fn create_maybecell(cell: Option<C>) -> shader_types::MaybeCell<C> {
        match cell {
            Some(c) => shader_types::MaybeCell {
                inner_cell: c,
                flags: MAYBECELL_FLAG_IS_SOME,
            },
            None => shader_types::MaybeCell {
                inner_cell: C::default(),
                flags: 0,
            },
        }
    }

    const fn total_nr_cells() -> usize {
        (GRID_WIDTH * GRID_HEIGHT) as usize
    }

    pub fn add_rigidbody(&mut self, rb_image_bytes: &[u8], filler_cell: C) -> anyhow::Result<()> {
        let mut image =
            image::load_from_memory(rb_image_bytes).expect("failed to decode embedded image");
        image
            .set_color_space(image::metadata::Cicp::SRGB)
            .expect("failed to set srgb color space");
        image
            .convert_color_space(
                image::metadata::Cicp::SRGB_LINEAR,
                image::ConvertColorOptions::default(),
                image::ColorType::Rgba32F,
            )
            .expect("failed to convert image to linear sRGB");
        let image = image.to_rgba8();

        let mut collider_pixels = vec![];

        let new_rb_index = self.rbs.len();
        let start_index = self.rbs.last().map_or(0, |v| v.rbcells_end);
        let pixel_count = image.width() * image.height();
        let end_index = start_index + pixel_count;

        let img_center = ivec2(image.width() as i32 / 2, image.height() as i32 / 2);

        for (idx, (x, y, pixel)) in image.enumerate_pixels().enumerate() {
            #[allow(unused)]
            let [r, g, b, a] = pixel.0;
            if a == 0 {
                continue;
            }

            let flags = RBCELL_FLAG_VALID | RBCELL_FLAG_PIXELSCENE_COLOR;

            let mut inner_cell = if a == 0 { C::default() } else { filler_cell };
            inner_cell.set_color(vec4(r as f32, g as f32, b as f32, a as f32) / 255.0);

            let pix_local_pos_in_rb = ivec2(x as i32 - img_center.x, img_center.y - y as i32);

            let matname: N = inner_cell.material_name().into();
            if matname.has_collision() {
                let mat_idx = self.material_names[&matname];
                let density = self.materials[mat_idx].as_ref().ok_or(anyhow::anyhow!("Did not find a material for the provided material name! Make sure to register the material before via `add_material`."))?.density();
                collider_pixels.push((pix_local_pos_in_rb, density));
            }

            self.rb_cells_cpu[start_index as usize + idx] = RBCell {
                inner_cell,
                rb_local_pos: pix_local_pos_in_rb,
                rb_index: new_rb_index as u32,
                flags,
            };
        }

        let position = vec2(50.0, 150.0);
        let rb_handle = self.physics.create_rigidbody(
            RigidBodyBuilder::dynamic(),
            position,
            (0.0f32).to_radians(),
            &collider_pixels,
        );

        self.rapier_rb_to_sim_rb.insert(rb_handle, new_rb_index);
        self.sim_rb_to_rapier_rb.insert(new_rb_index, rb_handle);

        self.rbs.push(RB {
            position,
            angle_degrees: 0.0,
            rbcells_start: start_index,
            rbcells_end: end_index,
        });

        let added = start_index as usize..end_index as usize;
        if self.rb_cells_dirty_range.is_empty() {
            self.rb_cells_dirty_range = added;
        } else {
            self.rb_cells_dirty_range.start = self.rb_cells_dirty_range.start.min(added.start);
            self.rb_cells_dirty_range.end = self.rb_cells_dirty_range.end.max(added.end);
        }

        Ok(())
    }

    pub fn remove_rigidbody(&mut self, rb_handle: RigidBodyHandle) {
        let idx = self.rapier_rb_to_sim_rb[&rb_handle];
        self.rapier_rb_to_sim_rb.remove(&rb_handle);
        self.rbs.remove(idx);
        self.physics.remove_rigidbody(rb_handle);
        self.sim_rb_to_rapier_rb.remove(&idx);
    }

    const SHARED_EVENT_HANDLERS: EventHandlers<Self> = event_handlers()
        .with(Self::update)
        .with(Self::on_collect_gpu_work)
        .with(Self::on_game_render)
        .with(Self::on_display_game_render)
        .with(Self::on_collision_buffer_map)
        .with(Self::fixed_step);
}
impl<N: MatName, M: MaterialStruct, C: CellStruct> GeeseSystem for Simulation<N, M, C> {
    const DEPENDENCIES: Dependencies = dependencies()
        .with::<Mut<GraphicsSystem>>()
        .with::<Mut<BatchRenderer>>()
        .with::<Mut<DebugDraw>>()
        .with::<Camera>()
        .with::<Mut<AssetSystem>>()
        .with::<Mut<FutureExecutor>>()
        .with::<Mut<FileWatcher>>();

    #[cfg(all(not(target_arch = "wasm32"), debug_assertions))]
    const EVENT_HANDLERS: EventHandlers<Self> =
        Self::SHARED_EVENT_HANDLERS.with(Self::on_filechange);
    #[cfg(any(target_arch = "wasm32", not(debug_assertions)))]
    const EVENT_HANDLERS: EventHandlers<Self> = Self::SHARED_EVENT_HANDLERS;

    fn new(mut ctx: GeeseContextHandle<Self>) -> Self {
        let graphics_sys = ctx.get::<GraphicsSystem>();
        let device = graphics_sys.device();
        let queue = graphics_sys.queue();

        let params = shader_types::Params { tick: 0 };
        let params_alignment = u64::from(device.limits().min_uniform_buffer_offset_alignment);
        let params_stride = (size_of::<shader_types::Params>() as u64).div_ceil(params_alignment)
            * params_alignment;
        let params_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Params buffer"),
            size: params_stride as u64 * MAX_NUM_QUEUED_SIMULATION_STEPS as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let debug_tex = TextureBundle::new(
            device,
            queue,
            "Debug texture",
            wgpu::TextureDescriptor {
                label: Some("debug_tex0"),
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                sample_count: 1,
                size: wgpu::Extent3d {
                    width: GR_W as u32,
                    height: GR_H as u32,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                usage: wgpu::TextureUsages::STORAGE_BINDING
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            },
            &wgpu::TextureViewDescriptor::default(),
            &wgpu::SamplerDescriptor {
                address_mode_u: wgpu::AddressMode::ClampToEdge,
                address_mode_v: wgpu::AddressMode::ClampToEdge,
                address_mode_w: wgpu::AddressMode::ClampToEdge,
                mag_filter: wgpu::FilterMode::Nearest,
                min_filter: wgpu::FilterMode::Nearest,
                mipmap_filter: wgpu::MipmapFilterMode::Nearest,
                ..Default::default()
            },
            None,
        );

        const GR_W: usize = GRID_WIDTH as usize;
        const GR_H: usize = GRID_HEIGHT as usize;

        // Create Vec<C> where C: CellStruct
        let count = Self::total_nr_cells();
        let mut cells = Vec::with_capacity(count);
        cells.resize_with(count, C::default);
        // Cast the cells into an encase buffer
        let mut encase_cells_buffer = encase::StorageBuffer::new(Vec::<u8>::new());
        encase_cells_buffer.write(&cells).unwrap();

        // Create the CPU edit buffer
        let mut cells_cpu_buffer = Vec::with_capacity(count);
        cells_cpu_buffer.resize_with(count, || Self::create_maybecell(None));
        let cells_cpu_buffer = cells_cpu_buffer.into_boxed_slice();
        // Cast the maybecells into an encase buffer
        let mut encase_maybecells_buffer = encase::StorageBuffer::new(Vec::<u8>::new());
        encase_maybecells_buffer.write(&cells_cpu_buffer).unwrap();

        let world_cells_a = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("world cells a buffer"),
            contents: encase_cells_buffer.as_ref(),
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
        });
        let world_cells_b = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("world cells b buffer"),
            contents: encase_cells_buffer.as_ref(),
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
        });
        let current_cells = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("current_cells"),
            contents: encase_cells_buffer.as_ref(),
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
        });
        let cpu_to_gpu_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("cells cpu->gpu buffer"),
            contents: encase_maybecells_buffer.as_ref(),
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
        });
        let cells_desired_ssbo = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("cells desired buffer"),
            contents: encase_cells_buffer.as_ref(),
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
        });

        let intents_ssbo = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("intents buffer"),
            usage: wgpu::BufferUsages::STORAGE,
            mapped_at_creation: false,
            size: size_of::<shader_types::Intent>() as u64 * (GR_W * GR_H) as u64,
        });
        let winners_ssbo = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("winners buffer"),
            usage: wgpu::BufferUsages::STORAGE,
            mapped_at_creation: false,
            size: size_of::<[u32; GR_W * GR_H]>() as u64,
        });
        let accepted_ssbo = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("accepted buffer"),
            usage: wgpu::BufferUsages::STORAGE,
            mapped_at_creation: false,
            size: size_of::<[u32; GR_W * GR_H]>() as u64,
        });

        // Remember to update create_simulation_passes with the new count if this changes
        let count = Self::total_nr_cells();
        // Create the CPU edit buffer
        let mut rb_cells_cpu = Vec::with_capacity(count);
        rb_cells_cpu.resize_with(count, RBCell::default);
        let rb_cells_cpu = rb_cells_cpu.into_boxed_slice();
        // Cast the rbcells into an encase buffer
        let mut encase_rbcells_buffer = encase::StorageBuffer::new(Vec::<u8>::new());
        encase_rbcells_buffer.write(&rb_cells_cpu).unwrap();
        // Create the GPU buffer for it
        let rb_cells_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("rb_cells buffer"),
            contents: encase_rbcells_buffer.as_ref(),
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
        });

        // start off with no Rigidbodies
        let rbs = Vec::<RB>::new();
        // Cast the rbs into an encase buffer
        let mut encase_rbs_buffer = encase::StorageBuffer::new(Vec::<u8>::new());
        encase_rbs_buffer.write(&rbs).unwrap();
        // Create the GPU buffer for it
        let rbs_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("rbs buffer"),
            contents: encase_rbs_buffer.as_ref(),
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
        });

        let count = Self::total_nr_cells();
        let mut metadata = Vec::with_capacity(count);
        metadata.resize_with(count, shader_types::RBWorldMetadata::default);
        // Cast the rbcells into an encase buffer
        let mut encase_metadata_buffer = encase::StorageBuffer::new(Vec::<u8>::new());
        encase_metadata_buffer.write(&metadata).unwrap();
        let rb_metadata_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("rb_metadata buffer"),
            contents: encase_metadata_buffer.as_ref(),
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
        });

        // Cast the rbcells into an encase buffer
        let mut encase_coldata_buffer = encase::StorageBuffer::new(Vec::<u8>::new());
        encase_coldata_buffer
            .write(&shader_types::CollisionData::default())
            .unwrap();
        let collision_data_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("collision_data_buffer buffer"),
            contents: encase_coldata_buffer.as_ref(),
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
        });
        let collision_readback_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Collision readback"),
            size: shader_types::CollisionData::default().size().into(),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        let sim_bind_group1_builder = BindGroupBuilder::new()
            // input_cells
            .add_binding(
                0,
                wgpu::ShaderStages::COMPUTE,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
            )
            .add_binding_with_resource(
                1,
                wgpu::ShaderStages::COMPUTE,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                cpu_to_gpu_buffer.as_entire_binding(),
            )
            // current_cells
            .add_binding_with_resource(
                2,
                wgpu::ShaderStages::COMPUTE,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                current_cells.as_entire_binding(),
            )
            // intents
            .add_binding_with_resource(
                3,
                wgpu::ShaderStages::COMPUTE,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                intents_ssbo.as_entire_binding(),
            )
            // winners
            .add_binding_with_resource(
                4,
                wgpu::ShaderStages::COMPUTE,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                winners_ssbo.as_entire_binding(),
            )
            // accepted
            .add_binding_with_resource(
                5,
                wgpu::ShaderStages::COMPUTE,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                accepted_ssbo.as_entire_binding(),
            )
            // next_cells
            .add_binding(
                6,
                wgpu::ShaderStages::COMPUTE,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
            )
            // params
            .add_binding_with_resource(
                7,
                wgpu::ShaderStages::COMPUTE,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: std::num::NonZeroU64::new(
                        size_of::<shader_types::Params>() as u64
                    ),
                },
                wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &params_buffer,
                    offset: 0,
                    size: std::num::NonZeroU64::new(size_of::<shader_types::Params>() as u64),
                }),
            )
            // desired_cells
            .add_binding_with_resource(
                8,
                wgpu::ShaderStages::COMPUTE,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                cells_desired_ssbo.as_entire_binding(),
            ) // rb_cells
            .add_binding_with_resource(
                9,
                wgpu::ShaderStages::COMPUTE,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                rb_cells_buffer.as_entire_binding(),
            ) // rbs
            .add_binding_with_resource(
                10,
                wgpu::ShaderStages::COMPUTE,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                rbs_buffer.as_entire_binding(),
            ) // rb_metadata
            .add_binding_with_resource(
                11,
                wgpu::ShaderStages::COMPUTE,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                rb_metadata_buffer.as_entire_binding(),
            ) // collision data
            .add_binding_with_resource(
                12,
                wgpu::ShaderStages::COMPUTE,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                collision_data_buffer.as_entire_binding(),
            );

        let (sim_bgl_a_b, sim_bind_group1_a) = sim_bind_group1_builder
            .clone()
            .add_resource_to_binding(0, world_cells_a.as_entire_binding())
            .add_resource_to_binding(6, world_cells_b.as_entire_binding())
            .build("compute bind group A", device);
        let (_, sim_bind_group1_b) = sim_bind_group1_builder
            .clone()
            .add_resource_to_binding(0, world_cells_b.as_entire_binding())
            .add_resource_to_binding(6, world_cells_a.as_entire_binding())
            .build("compute bind group B", device);

        let (debug_bgl, debug_bind_group) = BindGroupBuilder::new()
            .add_binding_with_resource(
                0,
                wgpu::ShaderStages::COMPUTE,
                wgpu::BindingType::StorageTexture {
                    access: wgpu::StorageTextureAccess::WriteOnly,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    view_dimension: wgpu::TextureViewDimension::D2,
                },
                wgpu::BindingResource::TextureView(debug_tex.view()),
            )
            .build("debug compute bind group", device);
        let debug_bind_group = (debug_bind_group, debug_bgl);

        let display_tex = TextureBundle::new(
            device,
            queue,
            "Simulation display texture",
            wgpu::TextureDescriptor {
                label: Some("display tex"),
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                sample_count: 1,
                size: wgpu::Extent3d {
                    width: GR_W as u32,
                    height: GR_H as u32,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                usage: wgpu::TextureUsages::STORAGE_BINDING
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            },
            &wgpu::TextureViewDescriptor::default(),
            &wgpu::SamplerDescriptor {
                address_mode_u: wgpu::AddressMode::ClampToEdge,
                address_mode_v: wgpu::AddressMode::ClampToEdge,
                address_mode_w: wgpu::AddressMode::ClampToEdge,
                mag_filter: wgpu::FilterMode::Nearest,
                min_filter: wgpu::FilterMode::Nearest,
                mipmap_filter: wgpu::MipmapFilterMode::Nearest,
                ..Default::default()
            },
            None,
        );
        let materials_ssbo = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("materials buffer"),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
            size: size_of::<M>() as u64 * 10,
        });
        let (sim_bgl2, sim_bind_group2) = BindGroupBuilder::new()
            .add_binding_with_resource(
                0,
                wgpu::ShaderStages::COMPUTE,
                wgpu::BindingType::StorageTexture {
                    access: wgpu::StorageTextureAccess::WriteOnly,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    view_dimension: wgpu::TextureViewDimension::D2,
                },
                wgpu::BindingResource::TextureView(display_tex.view()),
            )
            .add_binding_with_resource(
                1,
                wgpu::ShaderStages::COMPUTE,
                wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                materials_ssbo.as_entire_binding(),
            )
            .build("sim bind group 2", device);
        let sim_bind_group2 = (sim_bind_group2, sim_bgl2);

        drop(graphics_sys);
        let (display_tex_handle, debug_tex_handle) = {
            let mut asset_sys = ctx.get_mut::<AssetSystem>();
            (
                asset_sys.register(display_tex),
                asset_sys.register(debug_tex),
            )
        };

        let gpu_data = SimulationGpuResources {
            cpu_to_gpu_buffer,
            simulation_passes: vec![],
            compute_pl_layout: None,
            sim_bgl_a_b,
            sim_bind_group1_a,
            sim_bind_group1_b,
            debug_bind_group,
            sim_bind_group2,
            user_bind_group: None,
            params_buffer,
            materials_ssbo,
            rb_cells_buffer,
            rbs_buffer,
            collision_data_buffer,
            collision_readback_buffer,
        };

        let shared = Arc::new(wasm_sync::RwLock::new(SharedSimAccess {
            cells_cpu_buffer,
            cells_dirty_indices: Vec::with_capacity((GRID_WIDTH * GRID_HEIGHT / 2) as usize),
        }));

        Self {
            ctx,

            num_times_stepped: 0,
            is_initialized: false,
            num_queued_steps: 0,

            gpu_data,

            display_scale: 3.5,

            shared,

            user_definitions_shader: None,
            user_cell_process_shader: None,
            user_display_shader: None,

            #[cfg(all(not(target_arch = "wasm32"), debug_assertions))]
            shader_paths: vec![],

            params,
            params_stride,

            display_tex_handle,
            debug_tex_handle,

            material_names: HashMap::default(),
            materials: vec![],

            physics: SimPhysics::new(50),
            rb_cells_cpu,
            rb_cells_dirty_range: Range::default(),
            rbs,
            rapier_rb_to_sim_rb: HashMap::default(),
            sim_rb_to_rapier_rb: HashMap::default(),
            collision_readback_running: false,
            debugdraw_colliders: false,
        }
    }
}
