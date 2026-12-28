//! The ray-traced reflections themselves: every frame whose scene was
//! captured (`capture`), an acceleration structure over its triangles and a
//! trace of every reflecting pixel's ray against it, recorded in place of the
//! screen-space march of `android::ssr`, whose surfaces, strength, compose
//! and look knobs they share.
//!
//! The driver on the GPU this was written on (NVIDIA 580 on FreeBSD) has no
//! hardware acceleration structures or ray queries, so both are compute
//! shaders of ours (`build.comp`, and `ssr/ssr.comp` with `RT`): a linear
//! BVH (Morton codes of the triangle centres, a bitonic sort, the hierarchy
//! from the sorted codes and the boxes from the leaves up), rebuilt from
//! nothing every frame, and a stack traversal of it for one pixel of every
//! 2 by 2 block, spread back over the pixels of the same surface by a
//! depth-aware upsample.
//!
//! What it reflects is what the engine drew in the scene passes this frame,
//! and nothing else: the triangles it rasterised with colour writes. What
//! the engine did not draw (behind the camera, culled, hidden parts) cannot
//! be hit.
//!
//! The work is recorded by `ssr::record` when the reflections are on and
//! these are (`INTOXICATED_RT=1`, which turns the reflections on as well,
//! devctl `rt on|off`): after the depth copy, the build, then the trace into
//! a buffer of ours and the upsample into the reflections' trace image,
//! which their compose blends in as it does the march's.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use super::super::depth_capture::{
    ComputePipelineCreateInfo, CreateFn, DescriptorBufferInfo, DescriptorImageInfo, DescriptorPoolCreateInfo,
    DescriptorPoolSize, DescriptorSetAllocateInfo, DescriptorSetLayoutBinding, DescriptorSetLayoutCreateInfo,
    DestroyFn, ImageViewCreateInfo, PipelineLayoutCreateInfo, PipelineShaderStageCreateInfo, PushConstantRange,
    SamplerCreateInfo, ShaderModuleCreateInfo, WriteDescriptorSet,
};
use super::super::frame_capture::{device_fn, Dev, MemoryBarrier};
use super::capture::{self, check, make_buffer, memory_types, Owned};
use super::pace;
use super::props;

const ST_SHADER_MODULE_CREATE_INFO: i32 = 16;
const ST_PIPELINE_SHADER_STAGE_CREATE_INFO: i32 = 18;
const ST_COMPUTE_PIPELINE_CREATE_INFO: i32 = 29;
const ST_PIPELINE_LAYOUT_CREATE_INFO: i32 = 30;
const ST_DESCRIPTOR_SET_LAYOUT_CREATE_INFO: i32 = 32;
const ST_DESCRIPTOR_POOL_CREATE_INFO: i32 = 33;
const ST_DESCRIPTOR_SET_ALLOCATE_INFO: i32 = 34;
const ST_WRITE_DESCRIPTOR_SET: i32 = 35;
const ST_MEMORY_BARRIER: i32 = 46;
const ST_QUERY_POOL_CREATE_INFO: i32 = 11;
const ST_IMAGE_CREATE_INFO: u32 = 14;
const ST_IMAGE_VIEW_CREATE_INFO: i32 = 15;
const ST_SAMPLER_CREATE_INFO: i32 = 31;
const ST_MEMORY_ALLOCATE_INFO: i32 = 5;
const ST_IMAGE_MEMORY_BARRIER: i32 = 45;
const FORMAT_RGBA8: u32 = 37;
const USAGE_SAMPLED: u32 = 0x4;
/// `VK_IMAGE_USAGE_STORAGE_BIT` (`USAGE_STORAGE` is the buffers').
const USAGE_STORAGE_IMAGE: u32 = 0x8;
const VIEW_2D_ARRAY: u32 = 5;
const LAYOUT_GENERAL: i32 = 1;
const DESCRIPTOR_STORAGE_IMAGE: u32 = 3;
const DESCRIPTOR_COMBINED_IMAGE_SAMPLER: u32 = 1;
const DESCRIPTOR_UNIFORM_BUFFER: u32 = 6;
const USAGE_UNIFORM: u32 = 0x10;
/// The engine's per-frame uniform block, as far as the trace reads it
/// (61 vec4s; see ssr.comp).
const FRAME_BLOCK_BYTES: u64 = 61 * 16;
/// The four matrices into the engine's shadow map.
const CASCADES_BYTES: u64 = 4 * 64;
const LAYOUT_SHADER_READ_ONLY: i32 = 5;

const SHADER_STAGE_COMPUTE: u32 = 0x20;
const BIND_POINT_COMPUTE: u32 = 1;
const DESCRIPTOR_STORAGE_BUFFER: u32 = 7;
const STAGE_COMPUTE: u32 = 0x800;
const STAGE_TRANSFER: u32 = 0x1000;
const STAGE_BOTTOM_OF_PIPE: u32 = 0x2000;
const ACCESS_SHADER_READ: u32 = 0x20;
const ACCESS_SHADER_WRITE: u32 = 0x40;
const ACCESS_TRANSFER_READ: u32 = 0x800;
const ACCESS_TRANSFER_WRITE: u32 = 0x1000;
const USAGE_TRANSFER_SRC: u32 = 0x1;
const USAGE_TRANSFER_DST: u32 = 0x2;
const USAGE_STORAGE: u32 = 0x20;
const USAGE_INDIRECT: u32 = 0x100;
const STAGE_DRAW_INDIRECT: u32 = 0x2;
const ACCESS_INDIRECT_COMMAND_READ: u32 = 0x1;
const QUERY_TYPE_TIMESTAMP: u32 = 2;
const QUERY_RESULT_64: u32 = 0x1;
const QUERY_RESULT_WITH_AVAILABILITY: u32 = 0x4;

const SPIRV_FIT: &[u32] = include!(concat!(env!("OUT_DIR"), "/rt_build_fit.spv.rs"));
const SPIRV_INSERT: &[u32] = include!(concat!(env!("OUT_DIR"), "/rt_build_insert.spv.rs"));
const SPIRV_GATHER: &[u32] = include!(concat!(env!("OUT_DIR"), "/rt_build_gather.spv.rs"));
const SPIRV_CAST: &[u32] = include!(concat!(env!("OUT_DIR"), "/rt_build_cast.spv.rs"));
const SPIRV_PREP: &[u32] = include!(concat!(env!("OUT_DIR"), "/rt_build_prep.spv.rs"));
const SPIRV_SORT_LOCAL: &[u32] = include!(concat!(env!("OUT_DIR"), "/rt_build_sort_local.spv.rs"));
const SPIRV_SORT_GLOBAL: &[u32] = include!(concat!(env!("OUT_DIR"), "/rt_build_sort_global.spv.rs"));
const SPIRV_BUILD: &[u32] = include!(concat!(env!("OUT_DIR"), "/rt_build_build.spv.rs"));
const SPIRV_BOUNDS: &[u32] = include!(concat!(env!("OUT_DIR"), "/rt_build_bounds.spv.rs"));
/// `ssr/ssr.comp` with `RT`, and with `RT` and `UPSAMPLE`.
const SPIRV_TRACE: &[u32] = include!(concat!(env!("OUT_DIR"), "/ssr_rt_trace.spv.rs"));
const SPIRV_UPSAMPLE: &[u32] = include!(concat!(env!("OUT_DIR"), "/ssr_rt_upsample.spv.rs"));
/// The same without the pixels' own rays: with them in it, used or not, it
/// took nearly twice as long.
const SPIRV_UPSAMPLE_PLAIN: &[u32] = include!(concat!(env!("OUT_DIR"), "/ssr_rt_upsample_plain.spv.rs"));
/// `ssr/ssr.comp` with `RT` and `ENVMAP`.
const SPIRV_ENV: &[u32] = include!(concat!(env!("OUT_DIR"), "/ssr_rt_env.spv.rs"));
/// `ssr/ssr.comp` with `RT` and `GI`, with `RT` and `GIAPPLY`, and with
/// `RT` and `GIFILTER`.
const SPIRV_GI: &[u32] = include!(concat!(env!("OUT_DIR"), "/ssr_rt_gi.spv.rs"));
const SPIRV_GI_APPLY: &[u32] = include!(concat!(env!("OUT_DIR"), "/ssr_rt_gi_apply.spv.rs"));
const SPIRV_GI_FILTER: &[u32] = include!(concat!(env!("OUT_DIR"), "/ssr_rt_gi_filter.spv.rs"));
/// `ssr/ssr.comp` with `RT` and `RTEMPORAL`, and with `RT` and `RRESOLVE`.
const SPIRV_TEMPORAL: &[u32] = include!(concat!(env!("OUT_DIR"), "/ssr_rt_temporal.spv.rs"));
const SPIRV_RESOLVE: &[u32] = include!(concat!(env!("OUT_DIR"), "/ssr_rt_resolve.spv.rs"));
/// `ssr/ssr.comp` with `RT` and `LIGHTS`.
const SPIRV_LIGHTS: &[u32] = include!(concat!(env!("OUT_DIR"), "/ssr_rt_lights.spv.rs"));
/// `ssr/ssr.comp` with `RT` and `RBLUR`.
const SPIRV_SUN: &[u32] = include!(concat!(env!("OUT_DIR"), "/ssr_rt_sun.spv.rs"));
/// With `RT` and `PROPS`: the owner's own objects.
const SPIRV_PROPS: &[u32] = include!(concat!(env!("OUT_DIR"), "/ssr_rt_props.spv.rs"));
/// With `RT` and `OWN`: what those objects reflect.
const SPIRV_OWN: &[u32] = include!(concat!(env!("OUT_DIR"), "/ssr_rt_own.spv.rs"));
const SPIRV_BLUR: &[u32] = include!(concat!(env!("OUT_DIR"), "/ssr_rt_blur.spv.rs"));
/// `store.comp`.
const SPIRV_STORE: &[u32] = include!(concat!(env!("OUT_DIR"), "/rt_store.spv.rs"));

const PREP: usize = 0;
const SORT_LOCAL: usize = 1;
const SORT_GLOBAL: usize = 2;
const BUILD: usize = 3;
const BOUNDS: usize = 4;
const TRACE: usize = 5;
const UPSAMPLE: usize = 6;
const FIT: usize = 7;
const INSERT: usize = 8;
const GATHER: usize = 9;
const ENV: usize = 10;
const GI: usize = 11;
const GI_APPLY: usize = 12;
const GI_FILTER: usize = 13;
const TEMPORAL: usize = 14;
const RESOLVE: usize = 15;
const LIGHTS: usize = 16;
const BLUR: usize = 17;
const STORE: usize = 18;
const SUN: usize = 19;
const PROPS: usize = 20;
const OWN: usize = 21;
/// The shadow maps' parts into the cache (`capture::Cast`).
const CAST: usize = 22;
const UPSAMPLE_PLAIN: usize = 23;
const PIPELINES: usize = 24;
/// The bindings of our set: 0 the capture, 2 the sorted keys, 3 the nodes,
/// 4 the parents, 5 the flags, 6 the globals, 7 the traced blocks, 8 the
/// triangles to trace, 9 the cache, 10 this frame's draws, 11 its textures
/// by serial, 12 the environment, 13 and 14 the indirect light, 15 and 16
/// the filtered indirect light, 17 the triangles that give off light, 18
/// and 19 the reflections' history, 20 the Neon lights per screen tile, 27
/// the world's light, 30 the spheres around the owner's own objects.
const BINDINGS: [u32; 30] = [0, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30];
/// Captured draws a frame the motion can match (`capture::frame_motion_draws`).
const MAX_MOTION_DRAWS: usize = 4096;
/// Screen tiles of the Neon light lists (`LIGHT_TILE` in ssr.comp), and
/// bytes a tile (`LIGHTS_PER_TILE` entries).
const LIGHT_TILE: u32 = 16;
const TILE_BYTES: u64 = 8 * 8;
/// Bytes of the reflections' history a pixel (`ssr.comp` `refl_a`).
const REFL_BYTES: u64 = 16;
/// The world's light (`ssr.comp` `WORLD_CELLS`): 262144 cells, 16 bytes each.
const WORLD_BYTES: u64 = 16 * 262144;
/// Bytes of the indirect light a 2 by 2 block.
const GI_BYTES: u64 = 32;
/// The environment: 256 by 256 directions, 16 bytes each.
const ENV_BYTES: u64 = 16 * 256 * 256;
/// Slots in the cache of static triangles (128 bytes each): as many as the
/// capture has room for (see `capture::capacity_triangles`).
fn slots() -> u32 {
    capture::capacity_triangles().next_power_of_two() as u32
}
const SLOT_BYTES: u64 = 128;
/// Triangles the list to trace holds (96 bytes each): this frame's and the
/// cache's.
fn listed() -> u64 {
    capture::capacity_triangles()
}
const TRI_BYTES: u64 = 96;
/// Draws a frame can tell the build about (16 bytes each), and the entries
/// of the serial-to-texture table (8 bytes each).
const MAX_DRAWS: usize = 4096;
/// The draws, then the materials' texture scales (`build.comp` MATERIALS).
const DRAWS_BYTES: u64 = 16 * (MAX_DRAWS + capture::MAX_MATERIALS) as u64;
const TEX_MAP: usize = 1024;
/// Textures in the trace's set 2.
const TEXTURES: u32 = capture::MAX_TEXTURES as u32;
/// Layers of the tracer's own store of textures, its levels, and the place in
/// the table its first layer has (`KEPT_PLACE` in ssr.comp).
const KEPT: usize = 256;
const KEPT_LEVELS: usize = 8;
const KEPT_PLACE: u32 = 65536;
/// New textures copied into it a frame at most, and the frames after which
/// one in use is copied again (the engine may have loaded a finer one into
/// the same image), one a frame.
const COPIES: usize = 8;
const COPY_AGAIN: u64 = 60;

/// The side of the store's layers: 512 texels (about 340 MiB in all) with 8
/// GB of video memory or more, else 256 (about 85 MiB).
fn kept_side(heap: Option<u64>) -> u32 {
    if heap.is_some_and(|h| h >= 7 << 30) { 512 } else { 256 }
}

/// Which texture each layer of the store holds. The engine binds a texture
/// only while it draws something with it; what the cache has of the rest of
/// the room is shown with these copies, which also outlive the engine's own.
#[derive(Default)]
struct Kept {
    /// (serial, the frame it was last bound, the frame it was last copied).
    layers: Vec<(u32, u64, u64)>,
    frame: u64,
}

impl Kept {
    /// This frame's textures by place: which of them to copy, as (place,
    /// layer).
    fn frame(&mut self, now: &[u32]) -> Vec<(u32, u32)> {
        self.frame += 1;
        let frame = self.frame;
        for l in self.layers.iter_mut().filter(|l| now.contains(&l.0)) {
            l.1 = frame;
        }
        let mut copies = Vec::new();
        for (place, &serial) in now.iter().enumerate() {
            if copies.len() == COPIES {
                break;
            }
            if self.layers.iter().any(|l| l.0 == serial) {
                continue;
            }
            let new = (serial, frame, frame);
            let layer = if self.layers.len() < KEPT {
                self.layers.push(new);
                self.layers.len() - 1
            } else {
                // The one unused for longest gives way; none in use does.
                let oldest = (0..KEPT).min_by_key(|&i| self.layers[i].1).expect("it has layers");
                if self.layers[oldest].1 == frame {
                    break;
                }
                self.layers[oldest] = new;
                oldest
            };
            copies.push((place as u32, layer as u32));
        }
        if copies.is_empty() {
            let due = (0..self.layers.len()).filter(|&i| self.layers[i].1 == frame && frame - self.layers[i].2 >= COPY_AGAIN);
            if let Some(i) = due.min_by_key(|&i| self.layers[i].2) {
                self.layers[i].2 = frame;
                let place = now.iter().position(|&s| s == self.layers[i].0).expect("bound this frame");
                copies.push((place as u32, i as u32));
            }
        }
        copies
    }

    /// The table from a texture's serial to its place plus one: this frame's
    /// own where it is bound, else its layer of the store.
    fn table(&self, now: &[u32]) -> Vec<[u32; 2]> {
        let mut map = vec![[0u32; 2]; TEX_MAP];
        let bound = now.iter().enumerate().map(|(place, &s)| (s, place as u32 + 1));
        let kept = self.layers.iter().enumerate().filter(|(_, l)| !now.contains(&l.0)).map(|(i, l)| (l.0, KEPT_PLACE + i as u32 + 1));
        for (serial, place) in bound.chain(kept) {
            if let Some(e) = (0..4).map(|i| (serial as usize + i) % TEX_MAP).find(|&e| map[e][0] == 0) {
                map[e] = [serial, place];
            }
        }
        map
    }
}

/// The table from a colour texture's serial to the place of its metal and
/// roughness picture plus one, those placed from `first` on.
fn rough_table(maps: &[(u32, u64, u32, bool)], first: usize) -> Vec<[u32; 2]> {
    let mut map = vec![[0u32; 2]; TEX_MAP];
    for (i, &(serial, _, _, red)) in maps.iter().enumerate() {
        if let Some(e) = (0..4).map(|i| (serial as usize + i) % TEX_MAP).find(|&e| map[e][0] == 0) {
            map[e] = [serial, (first + i) as u32 + 1 | u32::from(red) << 31];
        }
    }
    map
}

/// The store's image: its memory, the view of all of it, one of each level,
/// and its side.
#[derive(Default)]
struct KeptImage {
    image: u64,
    memory: u64,
    view: u64,
    levels: [u64; KEPT_LEVELS],
    side: u32,
}

/// Bytes of the globals (`build.comp`'s `Globals`) and of what `rt stats`
/// reads back of them.
const GLOBALS_BYTES: u64 = 512;
/// Behind them, the tiles the player's own objects show in (`ssr.comp`
/// OWN_TILES_AT, OWN_TILES_MOST: enough up to 5120x2880).
const OWN_TILES_BYTES: u64 = 4 * 262_144;
const GLOBALS_READ: usize = 99;
/// The motion's counts in the globals (`motion_known`, `motion_moving`).
const GLOBALS_MOTION: u64 = 324;
/// Our mapped copy of the globals' first `GLOBALS_READ` words.
const READBACK_BYTES: u64 = 512;
/// Byte offset of `full_rate` in the globals.
const GLOBALS_FULL_RATE: u64 = 208;
/// Bytes per traced 2 by 2 block.
const BLOCK_BYTES: u64 = 16;
/// The blocks buffer has room for at least this extent's.
const ROOM_FOR: [u32; 2] = [3840, 2160];

// Match half_size() in ssr.comp, including partial edge blocks.
fn grid_count(extent: [u32; 2], scale: u32) -> u64 {
    extent[0].div_ceil(scale) as u64 * extent[1].div_ceil(scale) as u64
}

fn reflection_capacity(extent: [u32; 2], scale: u32) -> u64 {
    grid_count([extent[0].max(ROOM_FOR[0]), extent[1].max(ROOM_FOR[1])], scale)
}

/// GI uses at least two pixels per side, even with full-rate reflections.
pub(crate) fn blocks_of(extent: [u32; 2]) -> u64 {
    grid_count(extent, 2)
}

/// Keys one local sort dispatch handles.
const BLOCK: u32 = 1024;

/// `build.comp`'s push constants.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct BuildParams {
    pub n: u32,
    pub cap: u32,
    pub k: u32,
    pub j: u32,
    pub current: u32,
    pub flags: u32,
    pub slot_count: u32,
    pub size: u32,
    pub draw_count: u32,
    /// The cache's reach, the draws matched for the motion, and the first
    /// triangle of the owner's own objects.
    pub pad: [u32; 3],
}

/// Whether the trace replaces the march, while the reflections are on
/// (`super::ON`, with the switch on at start).
pub(crate) fn is_on() -> bool {
    super::requested() && super::ON.load(Relaxed)
}

pub(crate) fn set_on(v: bool) {
    super::ON.store(v, Relaxed);
    super::super::ssr::rt_switched();
}

/// Where a hit's colour comes from: its own (texture times colour) lit as
/// the engine lights it (its sun, with a ray for the shadow, and ambient,
/// from its per-frame uniform block; the default), its own times the
/// measured exposure, that mixed with a quarter of the screen's where the
/// screen shows it, or the screen's wherever it shows it (the first way).
/// `INTOXICATED_RT_SHADE`, devctl `rt shade`.
pub const SHADE_ENV: &str = "INTOXICATED_RT_SHADE";
pub(crate) const SHADES: [&str; 4] = ["lit", "own", "mix", "screen"];
static SHADE: OnceLock<std::sync::atomic::AtomicUsize> = OnceLock::new();

fn shade() -> &'static std::sync::atomic::AtomicUsize {
    SHADE.get_or_init(|| {
        let v = std::env::var(SHADE_ENV).ok();
        let i = v.as_deref().and_then(|v| SHADES.iter().position(|s| *s == v.trim())).unwrap_or(0);
        if let Some(v) = v.filter(|v| !SHADES.contains(&v.trim())) {
            println!("[android] vulkan: rt: {SHADE_ENV}={v} is not one of {}; own", SHADES.join(", "));
        }
        std::sync::atomic::AtomicUsize::new(i)
    })
}

pub(crate) fn set_shade(name: &str) -> Result<(), String> {
    let i = SHADES.iter().position(|s| *s == name).ok_or_else(|| format!("rt shade {}", SHADES.join("|")))?;
    shade().store(i, Relaxed);
    Ok(())
}

/// `ssr.comp` flags: bit 12 the engine's light is bound, bit 13 shade lit
/// (bits 8 to 11 are the colour format's).
const FLAG_LIGHT: u32 = 1 << 12;
const FLAG_LIT: u32 = 1 << 13;

/// The trace's push constant flags for the shade (`ssr.comp`: bit 3 the
/// screen's colour, bit 4 a quarter of it).
pub(crate) fn shade_flags() -> u32 {
    match shade().load(Relaxed) {
        1 => 0,
        2 => 16,
        3 => 8,
        _ => FLAG_LIT,
    }
}

/// The environment built from the sky the screen shows, for rays that meet
/// nothing: on unless `INTOXICATED_RT_ENV=0`; devctl `rt env on|off`.
pub const ENV_ENV: &str = "INTOXICATED_RT_ENV";
static ENV_ON: OnceLock<AtomicBool> = OnceLock::new();
const FLAG_NO_ENV: u32 = 32;
/// The indirect light was computed this frame before the reflections
/// (`ssr.comp` `gi_at`).
const FLAG_GI: u32 = 1 << 14;
/// Bytes of the list of triangles that give off light (`MAX_EMITTERS` in
/// `rt/build.comp`), and where their count is in the globals.
const EMITTERS_BYTES: u64 = 4 * 16384;
const GLOBALS_EMITTERS: u64 = 304;
/// `emitter_floor` in the shaders' block.
const GLOBALS_EMITTER_FLOOR: u64 = 340;
/// `sun_size`, after it.
const GLOBALS_SUN_SIZE: u64 = 344;
/// `sscale`, the last of them.
const GLOBALS_SUN_SCALE: u64 = 364;
/// Which own sky, how bright and its clock, one after another.
const GLOBALS_OWN_SKY: u64 = 368;
/// `own_groups`: a VkDispatchIndirectCommand.
const GLOBALS_OWN_GROUPS: u64 = 380;
/// `unseen_n` in the shaders' block.
const GLOBALS_UNSEEN: u64 = 392;

/// The player's own sky (`own_sky` in `ssr.comp`): 0 the game's, 1 stars, 2
/// stars and an aurora. Everything of it is worked out, no picture is used.
static OWN_SKY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static SKY_GAIN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x3f80_0000);

pub(crate) fn own_sky() -> u32 {
    OWN_SKY.load(Relaxed)
}

pub(crate) fn set_own_sky(v: f32) -> Result<(), String> {
    if ![0.0, 1.0, 2.0].contains(&v) {
        return Err("the sky is 0 (the game's), 1 (stars) or 2 (aurora)".into());
    }
    OWN_SKY.store(v as u32, Relaxed);
    Ok(())
}

pub(crate) fn sky_gain() -> f32 {
    f32::from_bits(SKY_GAIN.load(Relaxed))
}

pub(crate) fn set_sky_gain(v: f32) -> Result<(), String> {
    if !(0.0..=4.0).contains(&v) {
        return Err("the sky's brightness is 0 to 4".into());
    }
    SKY_GAIN.store(v.to_bits(), Relaxed);
    Ok(())
}

/// Seconds since the first look, started over after three hours, before the
/// shader's numbers get coarse.
fn sky_clock() -> f32 {
    static FROM: OnceLock<std::time::Instant> = OnceLock::new();
    (FROM.get_or_init(std::time::Instant::now).elapsed().as_secs_f64() % 10_800.0) as f32
}
/// The sun's radius seen from the ground, as a tangent, twice the real one:
/// the engine's own shadows are softer than the real sun's.
const SUN_SIZE: f32 = 0.0093;
/// The sun's shadows are traced (`ssr.comp` SUN) in place of the engine's
/// shadow map: on unless `INTOXICATED_RT_SHADOWS=0`; devctl `rt shadows
/// on|off`, and `rt shadow-soft 0..8` for how soft they are.
pub const SHADOWS_ENV: &str = "INTOXICATED_RT_SHADOWS";
const FLAG_SUN: u32 = 1 << 26;
/// The engine's map has no cascades (`capture::SunMap`): one matrix, in the
/// frame's block.
const FLAG_SUN_PLAIN: u32 = 1 << 29;
/// There are objects of the owner's own (`props`).
const FLAG_PROPS: u32 = 1 << 30;
static SHADOWS_ON: OnceLock<AtomicBool> = OnceLock::new();
static SUN_SOFT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1f32.to_bits());

fn shadows_switch() -> &'static AtomicBool {
    SHADOWS_ON.get_or_init(|| AtomicBool::new(std::env::var(SHADOWS_ENV).map_or(true, |v| v.trim() != "0")))
}

pub(crate) fn shadows_on() -> bool {
    shadows_switch().load(Relaxed)
}

pub(crate) fn set_shadows(on: bool) {
    shadows_switch().store(on, Relaxed);
}

pub(crate) fn sun_soft() -> f32 {
    f32::from_bits(SUN_SOFT.load(Relaxed))
}

pub(crate) fn set_sun_soft(v: f32) -> Result<(), String> {
    if !(0.0..=8.0).contains(&v) {
        return Err("rt shadow-soft 0 to 8".into());
    }
    SUN_SOFT.store(v.to_bits(), Relaxed);
    Ok(())
}

/// How large a triangle only the shadow maps have drawn must look from the
/// camera to be traced (its longest side over its distance), from how many of
/// them passed the last size and how many others there were. The sort works on
/// a power of two: they get what is left below the next one, and only where
/// that is next to nothing the one after it. (In a room of 110 thousand
/// triangles 34 thousand more doubled the sort.)
fn next_cast_size(size: f32, unseen: u32, others: u32) -> f32 {
    let room = |n: u32| n.saturating_sub(others) as f32 * 0.9;
    let step = others.max(1 << 14).next_power_of_two();
    let room = if room(step) >= 6000.0 { room(step) } else { room(2 * step) }.min(40000.0);
    let n = unseen as f32;
    if n > room {
        (size * (n / room).sqrt().clamp(1.02, 1.5)).min(1.0)
    } else if n < 0.8 * room {
        (size * 0.98).max(CAST_SIZE)
    } else {
        size
    }
}
const CAST_SIZE: f32 = 0.02;
/// devctl's `rt still-frames` and `rt forget`.
pub(crate) static STILL_FRAMES: AtomicU32 = AtomicU32::new(0);
pub(crate) static FORGET: AtomicBool = AtomicBool::new(false);

/// Frames in a row a triangle must have been drawn at the same place to be
/// remembered when the camera turns away from it, from the time between
/// frames: a tenth of a second. (In view it takes `STABLE`, `build.comp`.)
/// Twelve for these too, as it was, meant most of a second at 15 frames a
/// second, and a quick look around was forgotten. Three at least: something
/// that moves every other frame is no part of the place.
fn still_frames(frame_us: f32) -> u32 {
    let asked = STILL_FRAMES.load(Relaxed);
    if asked != 0 {
        return asked;
    }
    ((100_000.0 / frame_us.max(1.0)).ceil() as u32).clamp(3, 12)
}

/// The next `emitter_floor`, from how many Neon triangles passed the last
/// one: about as many as every tile looks at each frame (`LIGHT_CANDIDATES`,
/// 512). With all of them listed (11 to 27 thousand in one place) a tile saw
/// 512 at random, and a large one close by was seldom among them.
fn next_emitter_floor(floor: f32, listed: u32) -> f32 {
    match listed {
        256..=480 => floor,
        0..=255 => (floor * 0.8).max(1e-7),
        _ => (floor.max(1e-7) * (listed as f32 / 400.0).clamp(1.05, 4.0)).min(1.0),
    }
}
/// The blocks' sizes in the globals (`rscale`, `gscale`).
const GLOBALS_SCALES: u64 = 308;
/// Pixels may trace their own reflection ray (`ssr.comp`'s upsample) only
/// while the blocks are their finest, 2 by 2.
const FLAG_FULL_RATE: u32 = 1 << 15;
/// The reflections keep a history per pixel (`ssr.comp` RTEMPORAL), and
/// their rays move around their blocks from frame to frame.
const FLAG_TEMPORAL: u32 = 1 << 16;
/// Keep checking the receiving material beyond the normal smoothing range:
/// terrain and characters do not reflect at any distance.
const FLAG_TERRAIN: u32 = 1 << 17;
/// The engine's light grid is bound (`ssr.comp` `light_at`).
const FLAG_GRID: u32 = 1 << 18;
/// The engine's cube map of the sky is bound (`ssr.comp` `engine_sky`).
const FLAG_SKY: u32 = 1 << 20;
/// The indirect light is kept for places off the screen too (`ssr.comp`
/// `world_light`): on unless `INTOXICATED_RT_WORLD=0`; devctl `rt world
/// on|off`.
pub const WORLD_ENV: &str = "INTOXICATED_RT_WORLD";
const FLAG_WORLD: u32 = 1 << 25;
/// Each surface reflects by its own metal and roughness pictures
/// (`ssr.comp` `material_at`): on unless `INTOXICATED_RT_MATERIALS=0`; devctl
/// `rt materials on|off`.
pub const MATERIALS_ENV: &str = "INTOXICATED_RT_MATERIALS";
const FLAG_MATERIALS: u32 = 1 << 19;
/// Reflections follow the bumps of the surface (`ssr.comp` `bumped`): on
/// unless `INTOXICATED_RT_BUMPS=0`; devctl `rt bumps on|off`.
pub const BUMPS_ENV: &str = "INTOXICATED_RT_BUMPS";
const FLAG_BUMPS: u32 = 1 << 27;
static BUMPS_ON: OnceLock<AtomicBool> = OnceLock::new();

fn bumps_switch() -> &'static AtomicBool {
    BUMPS_ON.get_or_init(|| AtomicBool::new(std::env::var(BUMPS_ENV).map_or(true, |v| v.trim() != "0")))
}

pub(crate) fn bumps_on() -> bool {
    bumps_switch().load(Relaxed)
}

pub(crate) fn set_bumps(on: bool) {
    bumps_switch().store(on, Relaxed);
}

static MATERIALS_ON: OnceLock<AtomicBool> = OnceLock::new();

fn materials_switch() -> &'static AtomicBool {
    MATERIALS_ON.get_or_init(|| AtomicBool::new(std::env::var(MATERIALS_ENV).map_or(true, |v| v.trim() != "0")))
}

pub(crate) fn materials_on() -> bool {
    materials_switch().load(Relaxed)
}

pub(crate) fn set_materials(on: bool) {
    materials_switch().store(on, Relaxed);
}
static WORLD_ON: OnceLock<AtomicBool> = OnceLock::new();

fn world_switch() -> &'static AtomicBool {
    WORLD_ON.get_or_init(|| AtomicBool::new(std::env::var(WORLD_ENV).map_or(true, |v| v.trim() != "0")))
}

pub(crate) fn world_on() -> bool {
    world_switch().load(Relaxed)
}

pub(crate) fn set_world(on: bool) {
    world_switch().store(on, Relaxed);
}

/// Mirrors in mirrors: how many times more a reflection ray goes on from a
/// surface that reflects itself, 0 to 15 (10 unless `INTOXICATED_RT_BOUNCES`
/// says; devctl `rt bounces N`). In the flags' bits 21 to 24.
pub const BOUNCES_ENV: &str = "INTOXICATED_RT_BOUNCES";
const BOUNCES_SHIFT: u32 = 21;
const BOUNCES_DEFAULT: u32 = 10;
static BOUNCES: OnceLock<std::sync::atomic::AtomicU32> = OnceLock::new();

fn bounces() -> &'static std::sync::atomic::AtomicU32 {
    BOUNCES.get_or_init(|| {
        let set = std::env::var(BOUNCES_ENV).ok().and_then(|v| parse_bounces(&v));
        std::sync::atomic::AtomicU32::new(set.unwrap_or(BOUNCES_DEFAULT))
    })
}

fn parse_bounces(v: &str) -> Option<u32> {
    v.trim().parse().ok().filter(|n| *n <= 15)
}

pub(crate) fn bounces_now() -> u32 {
    bounces().load(Relaxed)
}

pub(crate) fn set_bounces(v: &str) -> Result<(), String> {
    bounces().store(parse_bounces(v).ok_or("rt bounces 0 to 15")?, Relaxed);
    Ok(())
}

const IMAGE_CUBE_COMPATIBLE: u32 = 0x10;
/// The engine's light grid lights what the rays hit (its lamps, and how much
/// sky and sun reaches each place): on unless `INTOXICATED_RT_GRID=0`;
/// devctl `rt grid on|off`.
pub const GRID_ENV: &str = "INTOXICATED_RT_GRID";
static GRID_ON: OnceLock<AtomicBool> = OnceLock::new();

fn grid_switch() -> &'static AtomicBool {
    GRID_ON.get_or_init(|| AtomicBool::new(std::env::var(GRID_ENV).map_or(true, |v| v.trim() != "0")))
}

pub(crate) fn set_grid(on: bool) {
    grid_switch().store(on, Relaxed);
}
/// The reflections' blocks, pixels a side: `INTOXICATED_RT_BLOCK` 1 or 2
/// (2 unless set); devctl `rt blocks 1|2`.
pub const BLOCK_ENV: &str = "INTOXICATED_RT_BLOCK";

/// The soft look (`INTOXICATED_RT_SOFT=1`, devctl `rt soft on|off`): rays
/// on blocks of `SOFT_BLOCK` pixels, then a wide blur stretched down the
/// screen that stops only where the receiving surface changes.
pub const SOFT_ENV: &str = "INTOXICATED_RT_SOFT";
const SOFT_BLOCK: u32 = 4;
static SOFT_ON: OnceLock<AtomicBool> = OnceLock::new();

fn soft_switch() -> &'static AtomicBool {
    SOFT_ON.get_or_init(|| AtomicBool::new(std::env::var(SOFT_ENV).is_ok_and(|v| v.trim() == "1")))
}

pub(crate) fn soft_on() -> bool {
    soft_switch().load(Relaxed)
}

pub(crate) fn set_soft(on: bool) {
    soft_switch().store(on, Relaxed);
}

fn block_switch() -> &'static std::sync::atomic::AtomicU32 {
    static B: OnceLock<std::sync::atomic::AtomicU32> = OnceLock::new();
    B.get_or_init(|| std::sync::atomic::AtomicU32::new(if std::env::var(BLOCK_ENV).is_ok_and(|v| v.trim() == "1") { 1 } else { 2 }))
}

pub(crate) fn block_size() -> u32 {
    block_switch().load(Relaxed)
}

/// With a ray a pixel: those whose surface has no bumps to show, or is
/// rough, share one between four (`ssr.comp` g_may_share). On; devctl `rt
/// share on|off`, to measure and compare.
const FLAG_SHARE: u32 = 1 << 28;
static SHARE: AtomicBool = AtomicBool::new(true);

pub(crate) fn set_share(on: bool) {
    SHARE.store(on, Relaxed);
}

/// devctl `rt bench`: the times start anew.
pub(crate) fn clear_times() {
    let mut st = state();
    st.stats.build_ms.clear();
    st.stats.trace_ms.clear();
    st.stats.parts_ms.iter_mut().for_each(|q| q.clear());
}

pub(crate) fn set_block_size(v: &str) -> Result<(), String> {
    let n = v.trim().parse().ok().filter(|n| matches!(n, 1 | 2)).ok_or("rt blocks 1 or 2 (pixels a side)")?;
    block_switch().store(n, Relaxed);
    Ok(())
}
/// The GPU time the build and the trace together should stay under (ms),
/// looked at every `BUDGET_FRAMES` frames; `MAX_COARSER` steps at most.
const BUDGET_MS: f64 = 4.5;
const BUDGET_FRAMES: u32 = 120;
const MAX_COARSER: u32 = 2;
/// Looks in a row the budget must agree on before it steps.
const BUDGET_HOLD: i32 = 3;

/// This frame's captured draws (first triangle, triangles, key), each with
/// the first triangle of the same draw the frame before (the same key, its
/// same occurrence in the frame, as many triangles), or !0: at most
/// `MAX_MOTION_DRAWS`, in order. `last` becomes this frame's.
pub(crate) fn match_draws(now: &[[u32; 3]], last: &mut std::collections::HashMap<(u32, u32), (u32, u32)>) -> Vec<[u32; 4]> {
    let mut seen: std::collections::HashMap<u32, u32> = std::collections::HashMap::with_capacity(now.len());
    let mut out = Vec::with_capacity(now.len().min(MAX_MOTION_DRAWS));
    let mut next = std::collections::HashMap::with_capacity(now.len());
    for &[first, tris, key] in now {
        let nth = seen.entry(key).or_insert(0);
        let before = last.get(&(key, *nth)).filter(|&&(_, n)| n == tris).map_or(!0, |&(f, _)| f);
        next.insert((key, *nth), (first, tris));
        *nth += 1;
        if out.len() < MAX_MOTION_DRAWS {
            out.push([first, tris, before, 0]);
        }
    }
    *last = next;
    out
}

/// The indirect light's blocks, pixels a side, for an output of `extent`:
/// about 600,000 blocks at most (2 by 2 up to about 2.4 million pixels, 3
/// by 3 up to about 5.4 million, as 3440x1440, else 4 by 4). Near a step
/// the size `last` had is kept within 10% of it, so a window resized
/// around the step does not swing between the two.
pub(crate) fn gi_scale(extent: [u32; 2], last: u32) -> u32 {
    let pixels = extent[0] as f64 * extent[1] as f64;
    let pick = |p: f64| if p <= 2.4e6 { 2 } else if p <= 5.4e6 { 3 } else { 4 };
    let now = pick(pixels);
    if (2..=4).contains(&last) && (pick(pixels * 1.1) == last || pick(pixels / 1.1) == last) {
        return last;
    }
    now
}

/// The indirect light's blocks, pixels a side, set by hand: 2 to 4, 0 for
/// by the output's size (`gi_scale`) and the budget. `INTOXICATED_RT_GI_BLOCKS`
/// or devctl `rt gi-blocks N`; smaller is sharper and dearer.
pub const GI_BLOCKS_ENV: &str = "INTOXICATED_RT_GI_BLOCKS";
static GI_BLOCKS: OnceLock<std::sync::atomic::AtomicU32> = OnceLock::new();

fn parse_gi_blocks(v: &str) -> Option<u32> {
    v.trim().parse().ok().filter(|n| matches!(n, 0 | 2..=4))
}

fn gi_blocks() -> &'static std::sync::atomic::AtomicU32 {
    GI_BLOCKS.get_or_init(|| {
        std::sync::atomic::AtomicU32::new(std::env::var(GI_BLOCKS_ENV).ok().and_then(|v| parse_gi_blocks(&v)).unwrap_or(0))
    })
}

pub(crate) fn gi_blocks_now() -> u32 {
    gi_blocks().load(Relaxed)
}

pub(crate) fn set_gi_blocks(v: &str) -> Result<(), String> {
    gi_blocks().store(parse_gi_blocks(v).ok_or("rt gi-blocks takes 2 to 4, or 0 for by itself")?, Relaxed);
    Ok(())
}

fn env_switch() -> &'static AtomicBool {
    ENV_ON.get_or_init(|| AtomicBool::new(std::env::var(ENV_ENV).map_or(true, |v| v.trim() != "0")))
}

pub(crate) fn env_on() -> bool {
    env_switch().load(Relaxed)
}

pub(crate) fn set_env(on: bool) {
    env_switch().store(on, Relaxed);
}

/// A debug view in place of the reflections: devctl `rt view
/// off|normal|source|category` (`ssr.comp`: flags bits 6 and 7; category
/// colours what each ray hit by kind).
pub(crate) const VIEWS: [&str; 4] = ["off", "normal", "source", "category"];
static VIEW: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub(crate) fn set_view(name: &str) -> Result<(), String> {
    let i = VIEWS.iter().position(|v| *v == name).ok_or_else(|| format!("rt view {}", VIEWS.join("|")))?;
    VIEW.store(i as u32, Relaxed);
    Ok(())
}

/// The camera as last measured.
pub(crate) fn camera() -> Option<props::edit::Camera> {
    camera_of(state().stats.fit)
}

fn camera_of(fit: Option<[u32; GLOBALS_READ]>) -> Option<props::edit::Camera> {
    let w = fit.filter(|w| w[2] != 0)?;
    let at = |i: usize| std::array::from_fn(|k| f32::from_bits(w[i + k]));
    Some(props::edit::Camera { at: at(16), right: at(20), up: at(24), forward: at(28), tan: [f32::from_bits(w[4]), f32::from_bits(w[5])] })
}

pub(crate) fn view_flags() -> u32 {
    VIEW.load(Relaxed) << 6 | if props::count() > 0 { FLAG_PROPS } else { 0 }
}

/// How far from the camera cached triangles are traced, in studs
/// (`INTOXICATED_RT_REACH`, 512 unless set; twice it they are dropped).
pub const REACH_ENV: &str = "INTOXICATED_RT_REACH";

fn reach() -> f32 {
    static R: OnceLock<f32> = OnceLock::new();
    *R.get_or_init(|| std::env::var(REACH_ENV).ok().and_then(|v| v.trim().parse::<f32>().ok()).filter(|r| *r >= 16.0).unwrap_or(512.0))
}

/// Diffuse indirect light (experimental): `INTOXICATED_RT_GI=1` at start
/// makes room for it and turns it on; devctl `rt gi on|off`.
pub const GI_ENV: &str = "INTOXICATED_RT_GI";
static GI_ON: OnceLock<AtomicBool> = OnceLock::new();

/// How strongly the indirect light's bounces show: what the screen and the
/// traced rays bring in (not the open sky, not Neon) is taken this many
/// times over (`INTOXICATED_RT_GI_GAIN`, 0 to 4, 2.2 unless set; devctl
/// `rt gi-gain <x>`).
pub const GI_GAIN_ENV: &str = "INTOXICATED_RT_GI_GAIN";
const GI_GAIN: f32 = 2.2;
static GI_GAIN_BITS: OnceLock<std::sync::atomic::AtomicU32> = OnceLock::new();

fn gi_gain_bits() -> &'static std::sync::atomic::AtomicU32 {
    GI_GAIN_BITS.get_or_init(|| {
        let v = std::env::var(GI_GAIN_ENV).ok().and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| (0.0..=4.0).contains(v));
        std::sync::atomic::AtomicU32::new(v.unwrap_or(GI_GAIN).to_bits())
    })
}

pub(crate) fn gi_gain() -> f32 {
    f32::from_bits(gi_gain_bits().load(Relaxed))
}

/// How strongly Neon lights the indirect light, times its engine brightness
/// (`INTOXICATED_RT_NEON_GAIN`, 0 to 4, 1.6 unless set; devctl `rt
/// neon-gain <x>`). It was a fixed half before, which the owner found weak
/// beside the vending machines' panels.
pub const NEON_GAIN_ENV: &str = "INTOXICATED_RT_NEON_GAIN";
const NEON_GAIN: f32 = 1.6;
static NEON_GAIN_BITS: OnceLock<std::sync::atomic::AtomicU32> = OnceLock::new();

fn neon_gain_bits() -> &'static std::sync::atomic::AtomicU32 {
    NEON_GAIN_BITS.get_or_init(|| {
        let v = std::env::var(NEON_GAIN_ENV).ok().and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| (0.0..=4.0).contains(v));
        std::sync::atomic::AtomicU32::new(v.unwrap_or(NEON_GAIN).to_bits())
    })
}

pub(crate) fn neon_gain() -> f32 {
    f32::from_bits(neon_gain_bits().load(Relaxed))
}

pub(crate) fn set_neon_gain(v: f32) -> Result<(), String> {
    if !(0.0..=4.0).contains(&v) {
        return Err("rt neon-gain takes 0 to 4".into());
    }
    neon_gain_bits().store(v.to_bits(), Relaxed);
    Ok(())
}

pub(crate) fn set_gi_gain(v: f32) -> Result<(), String> {
    if !(0.0..=4.0).contains(&v) {
        return Err("rt gi-gain takes 0 to 4".into());
    }
    gi_gain_bits().store(v.to_bits(), Relaxed);
    Ok(())
}

/// Whether the bloom adds what the ray-traced reflections and indirect
/// light have above white (`INTOXICATED_RT_GLOW=0` or devctl `rt glow
/// off` leaves it out).
pub const GLOW_ENV: &str = "INTOXICATED_RT_GLOW";
static GLOW_ON: OnceLock<AtomicBool> = OnceLock::new();

fn glow_switch() -> &'static AtomicBool {
    GLOW_ON.get_or_init(|| AtomicBool::new(std::env::var(GLOW_ENV).map_or(true, |v| v.trim() != "0")))
}

pub(crate) fn glow_on() -> bool {
    glow_switch().load(Relaxed)
}

pub(crate) fn set_glow(on: bool) {
    glow_switch().store(on, Relaxed);
}

pub(crate) fn gi_requested() -> bool {
    std::env::var(GI_ENV).is_ok_and(|v| v.trim() == "1")
}

fn gi_switch() -> &'static AtomicBool {
    GI_ON.get_or_init(|| AtomicBool::new(gi_requested()))
}

pub(crate) fn gi_on() -> bool {
    gi_switch().load(Relaxed)
}

pub(crate) fn set_gi(on: bool) -> Result<(), String> {
    if on && !gi_requested() {
        return Err(format!("the indirect light has no room in this run ({GI_ENV}=1 at start makes it)"));
    }
    gi_switch().store(on, Relaxed);
    Ok(())
}

/// devctl `rt dump-cache <path>`: armed for the next frame, then written.
static CACHE_DUMP_NEXT: AtomicBool = AtomicBool::new(false);

/// How many keys to sort for `triangles`: a power of two with room to grow,
/// at least one block and at most the capacity's power of two.
pub(crate) fn sort_size(triangles: u64, capacity: u64) -> u32 {
    let want = (triangles + triangles / 4 + 4096).max(BLOCK as u64);
    let cap = capacity.next_power_of_two().max(BLOCK as u64);
    want.next_power_of_two().min(cap) as u32
}

/// The dispatches of one bitonic sort of `n` keys: (pipeline, k, j, groups).
pub(crate) fn sort_plan(n: u32) -> Vec<(usize, u32, u32, u32)> {
    let mut plan = vec![(SORT_LOCAL, 0, 0, n / BLOCK)];
    let mut k = 2 * BLOCK;
    while k <= n {
        let mut j = k / 2;
        while j >= BLOCK {
            plan.push((SORT_GLOBAL, k, j, (n / 2).div_ceil(256)));
            j /= 2;
        }
        plan.push((SORT_LOCAL, k, 0, n / BLOCK));
        k *= 2;
    }
    plan
}

struct Fns {
    create_shader_module: CreateFn<ShaderModuleCreateInfo>,
    destroy_shader_module: DestroyFn,
    create_compute_pipelines: extern "C" fn(Dev, u64, u32, *const ComputePipelineCreateInfo, *const c_void, *mut u64) -> i32,
    destroy_pipeline: DestroyFn,
    create_set_layout: CreateFn<DescriptorSetLayoutCreateInfo>,
    destroy_set_layout: DestroyFn,
    create_pipeline_layout: CreateFn<PipelineLayoutCreateInfo>,
    destroy_pipeline_layout: DestroyFn,
    create_descriptor_pool: CreateFn<DescriptorPoolCreateInfo>,
    destroy_descriptor_pool: DestroyFn,
    allocate_descriptor_sets: extern "C" fn(Dev, *const DescriptorSetAllocateInfo, *mut u64) -> i32,
    update_descriptor_sets: extern "C" fn(Dev, u32, *const WriteDescriptorSet, u32, *const c_void),
    create_query_pool: CreateFn<[u32; 8]>,
    destroy_query_pool: DestroyFn,
    #[allow(clippy::type_complexity)]
    get_query_pool_results: extern "C" fn(Dev, u64, u32, u32, usize, *mut c_void, u64, u32) -> i32,
    cmd_bind_pipeline: extern "C" fn(*mut c_void, u32, u64),
    #[allow(clippy::type_complexity)]
    cmd_bind_descriptor_sets: extern "C" fn(*mut c_void, u32, u64, u32, u32, *const u64, u32, *const u32),
    cmd_push_constants: extern "C" fn(*mut c_void, u64, u32, u32, u32, *const c_void),
    cmd_dispatch: extern "C" fn(*mut c_void, u32, u32, u32),
    cmd_dispatch_indirect: extern "C" fn(*mut c_void, u64, u64),
    cmd_fill_buffer: extern "C" fn(*mut c_void, u64, u64, u64, u32),
    cmd_reset_query_pool: extern "C" fn(*mut c_void, u64, u32, u32),
    cmd_write_timestamp: extern "C" fn(*mut c_void, u32, u64, u32),
    cmd_update_buffer: extern "C" fn(*mut c_void, u64, u64, u64, *const c_void),
    create_image: CreateFn<[u32; 22]>,
    destroy_image: DestroyFn,
    image_requirements: extern "C" fn(Dev, u64, *mut super::super::frame_capture::MemoryRequirements),
    bind_image_memory: extern "C" fn(Dev, u64, u64, u64) -> i32,
    create_image_view: CreateFn<ImageViewCreateInfo>,
    destroy_image_view: DestroyFn,
    create_sampler: CreateFn<SamplerCreateInfo>,
    destroy_sampler: DestroyFn,
}

impl Fns {
    fn resolve(d: Dev) -> Result<Fns, String> {
        Ok(Fns {
            create_shader_module: device_fn(d, c"vkCreateShaderModule")?,
            destroy_shader_module: device_fn(d, c"vkDestroyShaderModule")?,
            create_compute_pipelines: device_fn(d, c"vkCreateComputePipelines")?,
            destroy_pipeline: device_fn(d, c"vkDestroyPipeline")?,
            create_set_layout: device_fn(d, c"vkCreateDescriptorSetLayout")?,
            destroy_set_layout: device_fn(d, c"vkDestroyDescriptorSetLayout")?,
            create_pipeline_layout: device_fn(d, c"vkCreatePipelineLayout")?,
            destroy_pipeline_layout: device_fn(d, c"vkDestroyPipelineLayout")?,
            create_descriptor_pool: device_fn(d, c"vkCreateDescriptorPool")?,
            destroy_descriptor_pool: device_fn(d, c"vkDestroyDescriptorPool")?,
            allocate_descriptor_sets: device_fn(d, c"vkAllocateDescriptorSets")?,
            update_descriptor_sets: device_fn(d, c"vkUpdateDescriptorSets")?,
            create_query_pool: device_fn(d, c"vkCreateQueryPool")?,
            destroy_query_pool: device_fn(d, c"vkDestroyQueryPool")?,
            get_query_pool_results: device_fn(d, c"vkGetQueryPoolResults")?,
            cmd_bind_pipeline: device_fn(d, c"vkCmdBindPipeline")?,
            cmd_bind_descriptor_sets: device_fn(d, c"vkCmdBindDescriptorSets")?,
            cmd_push_constants: device_fn(d, c"vkCmdPushConstants")?,
            cmd_dispatch: device_fn(d, c"vkCmdDispatch")?,
            cmd_dispatch_indirect: device_fn(d, c"vkCmdDispatchIndirect")?,
            cmd_fill_buffer: device_fn(d, c"vkCmdFillBuffer")?,
            cmd_reset_query_pool: device_fn(d, c"vkCmdResetQueryPool")?,
            cmd_write_timestamp: device_fn(d, c"vkCmdWriteTimestamp")?,
            cmd_update_buffer: device_fn(d, c"vkCmdUpdateBuffer")?,
            create_image: device_fn(d, c"vkCreateImage")?,
            destroy_image: device_fn(d, c"vkDestroyImage")?,
            image_requirements: device_fn(d, c"vkGetImageMemoryRequirements")?,
            bind_image_memory: device_fn(d, c"vkBindImageMemory")?,
            create_image_view: device_fn(d, c"vkCreateImageView")?,
            destroy_image_view: device_fn(d, c"vkDestroyImageView")?,
            create_sampler: device_fn(d, c"vkCreateSampler")?,
            destroy_sampler: device_fn(d, c"vkDestroySampler")?,
        })
    }
}

const RING: usize = 16;
/// The most memory the own objects' triangles wait in. While a large scene is
/// dragged about it is then sent less often than every frame.
const MOST_UPLOAD: u64 = 128 << 20;

/// One version of the own objects' triangles, in memory the card copies from.
struct Upload {
    buffer: Owned,
    at: usize,
    room: u64,
    version: u64,
    triangles: usize,
    /// The frame that copied from it last (`Gpu::recorded`).
    used: u64,
}
const STAMPS: usize = 8;
const WINDOW: usize = 512;

#[derive(Default)]
pub(crate) struct Stats {
    pub frames: u64,
    pub skipped: u64,
    pub last_skip: Option<String>,
    /// Build and trace milliseconds, the last [`WINDOW`] frames.
    pub build_ms: std::collections::VecDeque<f64>,
    pub trace_ms: std::collections::VecDeque<f64>,
    /// The trace's parts: the Neon tiles, the indirect light's rays, its
    /// filter, the reflections (with their history and blur), and of those
    /// the rays, the upsample, the history and blur.
    pub parts_ms: [std::collections::VecDeque<f64>; 6],
    /// What keeps the frame rate the player asked for.
    pub pace: pace::Pace,
    pub keys: u32,
    /// The blocks' sizes in pixels a side: the reflections', the indirect
    /// light's.
    pub scales: (u32, u32),
    pub viewport: [u32; 2],
    /// The globals as last read back (`build.comp`'s `Globals`).
    pub fit: Option<[u32; GLOBALS_READ]>,
    /// The frame the cache was last copied out at, for `rt dump-cache`.
    pub cache_dumped_at: u64,
    /// The engine's light was bound for the last trace.
    pub light: bool,
    /// The engine's light grid was bound.
    pub grid: bool,
    /// The engine's cube map of the sky was bound.
    pub sky: bool,
    /// The textures the tracer keeps copies of.
    pub kept: usize,
    /// The material blocks the frame's textures are scaled by.
    pub materials: usize,
    /// The metal and roughness pictures bound.
    pub rough_maps: usize,
    /// And those of the bumps.
    pub bump_maps: usize,
    /// The engine's shadow map of the sun was bound.
    pub sun: bool,
    /// That map has no cascades.
    pub sun_plain: bool,
}

struct Gpu {
    device: usize,
    fns: Fns,
    buffers: capture::Fns,
    set_layout: u64,
    build_layout: u64,
    trace_layout: u64,
    shaders: [u64; PIPELINES],
    pipelines: [u64; PIPELINES],
    pool: u64,
    set: u64,
    /// The capture buffers the set names.
    xfb: u64,
    sorted: Owned,
    nodes: Owned,
    parents: Owned,
    flags: Owned,
    globals: Owned,
    blocks: Owned,
    tris: Owned,
    slots: Owned,
    draws: Owned,
    tex_map: Owned,
    env: Owned,
    /// The indirect light, this frame's and the last one's in turn (room
    /// for every block when `INTOXICATED_RT_GI=1` at start, else a token).
    gi: [Owned; 2],
    gi_room: u64,
    /// The GI filter's buffers, 8 bytes a block.
    gi_filtered: [Owned; 2],
    /// This frame's triangles that give off light, by index.
    emitters: Owned,
    /// The owner's own objects: their triangles, one part a frame in flight
    /// (host-visible; which version each holds), and their bounds.
    props: Vec<Upload>,
    /// Frames recorded, for `Upload::used`.
    recorded: u64,
    prop_bounds: Owned,
    /// The reflections' history, this frame's and the last one's, and the
    /// pixels it has room for.
    refl: [Owned; 2],
    /// The indirect light at places in the world, on the screen or not.
    world: Owned,
    /// The traced sun per block, by the frame's parity.
    sun: [Owned; 2],
    pixel_room: u64,
    /// The Neon lights per screen tile, and the tiles it has room for.
    tiles: Owned,
    tile_room: u64,
    /// The motion: this frame's draws with where each was the frame before
    /// (16 bytes a draw), each captured triangle's middle and size this
    /// frame and the last (by parity), its move since the last frame, and
    /// the reflections' blocks' moves (`build.comp` INSERT, `ssr.comp`).
    motion_draws: Owned,
    tri_marks: Owned,
    tri_motion: Owned,
    block_motion: Owned,
    /// The upsampled indirect light per pixel, this frame's and the last
    /// one's (16 bytes a pixel of `pixel_room` with the GI asked for at
    /// start, else a token), and its size in bytes.
    gi_px: [Owned; 2],
    gi_px_room: u64,
    /// The last frame's draws, (key, occurrence) to first triangle.
    last_draws: std::collections::HashMap<(u32, u32), (u32, u32)>,
    /// The ring slot of the last trace, whose set 2 the apply pass binds.
    last_slot: usize,
    /// A zeroed stand-in for the engine's per-frame uniform block.
    no_frame_block: Owned,
    /// Set 2 of the trace: the frame's textures, one set per ring slot, and
    /// its layout; a 1 by 1 image of ours fills the places no texture takes.
    /// Host-visible: a copy of the cache, made for `rt dump-cache`.
    cache_copy: Owned,
    cache_copy_ptr: usize,
    tex_layout: u64,
    tex_pool: u64,
    tex_sets: [u64; RING],
    sampler: u64,
    /// The 1 by 1 images (image, memory, view), 2D, 3D and a cube.
    dummies: [(u64, u64, u64); 3],
    dummy_ready: bool,
    kept: Kept,
    kept_image: KeptImage,
    /// The blocks were cleared once (they carry the last frame's results).
    blocks_cleared: bool,
    last_extent: [u32; 2],
    /// Steps the time budget has coarsened the blocks by (0 to
    /// `MAX_COARSER`), the frames since it last looked, and the scales the
    /// buffers' contents were made at.
    coarser: u32,
    /// When the last frame was traced, and the time between frames.
    last_trace: Option<std::time::Instant>,
    frame_us: f32,
    budget_frames: u32,
    /// Looks in a row that wanted the same step (+ coarser, - finer).
    budget_votes: i32,
    /// The indirect light's blocks before the budget's steps (`gi_scale`).
    gi_base: u32,
    scales: (u32, u32),
    /// Host-visible: a copy of the globals (the camera FIT measured).
    readback: Owned,
    readback_ptr: usize,
    emitter_floor: f32,
    cast_size: f32,
    /// Blocks `blocks` has room for.
    block_room: u64,
    /// Keys the buffers have room for.
    keys: u32,
    query_pool: u64,
    pending: [bool; RING],
    next_slot: usize,
}

#[derive(Default)]
struct State {
    gpus: Vec<Gpu>,
    failed: Vec<(usize, String)>,
    stats: Stats,
    reported: std::collections::HashSet<String>,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.get_or_init(|| Mutex::new(State::default())).lock().unwrap_or_else(|e| e.into_inner())
}

impl Gpu {
    fn destroy(self) {
        let (d, none) = (self.device as Dev, std::ptr::null());
        let f = &self.fns;
        for p in self.pipelines.into_iter().filter(|&p| p != 0) {
            (f.destroy_pipeline)(d, p, none);
        }
        for s in self.shaders.into_iter().filter(|&s| s != 0) {
            (f.destroy_shader_module)(d, s, none);
        }
        for l in [self.build_layout, self.trace_layout].into_iter().filter(|&l| l != 0) {
            (f.destroy_pipeline_layout)(d, l, none);
        }
        if self.set_layout != 0 {
            (f.destroy_set_layout)(d, self.set_layout, none);
        }
        if self.pool != 0 {
            (f.destroy_descriptor_pool)(d, self.pool, none);
        }
        if self.query_pool != 0 {
            (f.destroy_query_pool)(d, self.query_pool, none);
        }
        if self.tex_pool != 0 {
            (f.destroy_descriptor_pool)(d, self.tex_pool, none);
        }
        if self.tex_layout != 0 {
            (f.destroy_set_layout)(d, self.tex_layout, none);
        }
        if self.sampler != 0 {
            (f.destroy_sampler)(d, self.sampler, none);
        }
        for v in self.kept_image.levels.into_iter().filter(|&v| v != 0) {
            (f.destroy_image_view)(d, v, none);
        }
        let kept = (self.kept_image.image, self.kept_image.memory, self.kept_image.view);
        for (image, memory, view) in self.dummies.into_iter().chain([kept]) {
            if view != 0 {
                (f.destroy_image_view)(d, view, none);
            }
            if image != 0 {
                (f.destroy_image)(d, image, none);
            }
            if memory != 0 {
                (self.buffers.free_memory)(d, memory, none);
            }
        }
        for o in [
            self.sorted,
            self.nodes,
            self.parents,
            self.flags,
            self.globals,
            self.blocks,
            self.tris,
            self.slots,
            self.draws,
            self.tex_map,
            self.env,
            self.gi[0],
            self.gi[1],
            self.gi_filtered[0],
            self.gi_filtered[1],
            self.emitters,
            self.prop_bounds,
            self.refl[0],
            self.refl[1],
            self.tiles,
            self.motion_draws,
            self.tri_marks,
            self.tri_motion,
            self.block_motion,
            self.gi_px[0],
            self.gi_px[1],
            self.no_frame_block,
            self.sun[0],
            self.sun[1],
            self.readback,
            self.cache_copy,
        ]
        .into_iter()
        .chain(self.props.iter().map(|u| u.buffer))
        {
            if o.buffer != 0 {
                (self.buffers.destroy_buffer)(d, o.buffer, none);
            }
            if o.memory != 0 {
                (self.buffers.free_memory)(d, o.memory, none);
            }
        }
    }

    /// Makes sure the own objects' triangles lie where the frame can copy them
    /// from, and says which of `props` that is. When there is no room for the
    /// newest version it is the one before, if that has as many: the
    /// objects' ranges are told apart by where they start.
    fn upload(&mut self, own: &props::Own) -> Result<usize, String> {
        let now = self.recorded;
        let i = match self.props.iter().position(|u| u.version == own.version) {
            Some(i) => i,
            None => match self.send(own) {
                Ok(i) => i,
                Err(why) => (0..self.props.len()).filter(|&i| self.props[i].version != 0 && self.props[i].triangles == own.triangles).max_by_key(|&i| self.props[i].version).ok_or(why)?,
            },
        };
        self.props[i].used = now;
        Ok(i)
    }

    /// Writes the triangles into memory that no frame on its way reads.
    fn send(&mut self, own: &props::Own) -> Result<usize, String> {
        let now = self.recorded;
        let bytes = own.triangles as u64 * capture::TRIANGLE_BYTES;
        let free = |u: &Upload| u.used + RING as u64 <= now;
        let i = match self.props.iter().position(|u| free(u) && u.room >= bytes) {
            Some(i) => i,
            None => {
                let d = self.device as Dev;
                // Small ones make way for one that is large enough.
                while let Some(i) = self.props.iter().position(free) {
                    let old = self.props.swap_remove(i).buffer;
                    // SAFETY: ours, and no frame reads it any more.
                    (self.buffers.destroy_buffer)(d, old.buffer, std::ptr::null());
                    (self.buffers.free_memory)(d, old.memory, std::ptr::null());
                }
                let room = bytes.next_multiple_of(1 << 20);
                if self.props.iter().map(|u| u.room).sum::<u64>() + room > MOST_UPLOAD {
                    return Err("frames on their way still hold all the memory for them".into());
                }
                // SAFETY: a new buffer of this device's.
                let buffer = make_buffer(&self.buffers, d, &memory_types()?, room, USAGE_TRANSFER_SRC, true)?;
                let mut at = std::ptr::null_mut();
                // SAFETY: its memory was just made and can be mapped.
                let mapped = check((self.buffers.map_memory)(d, buffer.memory, 0, room, 0, &mut at), "vkMapMemory");
                // One that could not be mapped has no room and is cleared away.
                let room = if mapped.is_ok() { room } else { 0 };
                self.props.push(Upload { buffer, at: at as usize, room, version: 0, triangles: 0, used: 0 });
                mapped?;
                self.props.len() - 1
            }
        };
        let floats = props::vertices();
        let n = floats.len().min(bytes as usize / 4);
        let u = &mut self.props[i];
        // SAFETY: our mapping of `room` bytes, which no frame reads.
        unsafe { std::ptr::copy_nonoverlapping(floats.as_ptr(), u.at as *mut f32, n) };
        (u.version, u.triangles) = (own.version, own.triangles);
        Ok(i)
    }

    fn barrier(&self, cmd: *mut c_void, src_stage: u32, src: u32) {
        let b = MemoryBarrier {
            s_type: ST_MEMORY_BARRIER,
            p_next: std::ptr::null(),
            src_access_mask: src,
            dst_access_mask: ACCESS_SHADER_READ | ACCESS_SHADER_WRITE,
        };
        (self.buffers.pipeline_barrier)(cmd, src_stage, STAGE_COMPUTE, 0, 1, &b, 0, std::ptr::null(), 0, std::ptr::null());
    }

    /// The build and trace milliseconds this slot held, when they are in,
    /// and the trace's parts (see `Stats::parts_ms`).
    fn collect(&mut self, slot: usize, period_ns: f64, mask: u64) -> Option<(f64, f64, [f64; 6])> {
        if !self.pending[slot] || self.query_pool == 0 {
            return None;
        }
        let mut out = [0u64; 2 * STAMPS];
        let rc = (self.fns.get_query_pool_results)(
            self.device as Dev,
            self.query_pool,
            (slot * STAMPS) as u32,
            STAMPS as u32,
            std::mem::size_of_val(&out),
            out.as_mut_ptr().cast(),
            16,
            QUERY_RESULT_64 | QUERY_RESULT_WITH_AVAILABILITY,
        );
        self.pending[slot] = false;
        if rc != 0 || out.chunks(2).any(|c| c[1] == 0) {
            return None;
        }
        let ms = |a: u64, b: u64| super::super::ssr::ticks_to_ms(a, b, mask, period_ns);
        let t = |i: usize| out[2 * i];
        Some((
            ms(t(0), t(1)),
            ms(t(1), t(7)),
            [ms(t(1), t(2)), ms(t(2), t(3)), ms(t(3), t(4)), ms(t(4), t(7)), ms(t(4), t(5)), ms(t(5), t(6))],
        ))
    }
}

fn shader(f: &Fns, d: Dev, code: &[u32]) -> Result<u64, String> {
    let info = ShaderModuleCreateInfo {
        s_type: ST_SHADER_MODULE_CREATE_INFO,
        p_next: std::ptr::null(),
        flags: 0,
        code_size: std::mem::size_of_val(code),
        code: code.as_ptr(),
    };
    let mut m = 0;
    check((f.create_shader_module)(d, &info, std::ptr::null(), &mut m), "vkCreateShaderModule")?;
    Ok(m)
}

fn make_gpu(device: usize, ssr_set_layout: u64, timed: bool, extent: [u32; 2]) -> Result<Gpu, String> {
    let d = device as Dev;
    let c = capture::frame_captured(device).ok_or("the scene was not captured")?;
    let (xfb, capacity) = (c.xfb, c.room);
    let keys = sort_size(listed(), listed());
    let room = [extent[0].max(ROOM_FOR[0]), extent[1].max(ROOM_FOR[1])];
    let mut g = Gpu {
        device,
        fns: Fns::resolve(d)?,
        buffers: capture::Fns::resolve(d)?,
        set_layout: 0,
        build_layout: 0,
        trace_layout: 0,
        shaders: [0; PIPELINES],
        pipelines: [0; PIPELINES],
        pool: 0,
        set: 0,
        xfb,
        sorted: Owned::default(),
        nodes: Owned::default(),
        parents: Owned::default(),
        flags: Owned::default(),
        globals: Owned::default(),
        blocks: Owned::default(),
        tris: Owned::default(),
        slots: Owned::default(),
        draws: Owned::default(),
        tex_map: Owned::default(),
        env: Owned::default(),
        gi: [Owned::default(); 2],
        gi_room: if gi_requested() { GI_BYTES * blocks_of(room) } else { 64 },
        gi_filtered: [Owned::default(); 2],
        emitters: Owned::default(),
        props: Vec::new(),
        recorded: 0,
        prop_bounds: Owned::default(),
        refl: [Owned::default(); 2],
        world: Owned::default(),
        sun: [Owned::default(); 2],
        // Room for 3440x1440 at least, so a window made fullscreen there
        // keeps its reflections' history.
        pixel_room: extent[0].max(3440) as u64 * extent[1].max(1440) as u64,
        tiles: Owned::default(),
        motion_draws: Owned::default(),
        tri_marks: Owned::default(),
        tri_motion: Owned::default(),
        block_motion: Owned::default(),
        gi_px: [Owned::default(); 2],
        gi_px_room: 0,
        last_draws: std::collections::HashMap::new(),
        tile_room: grid_count(room, LIGHT_TILE),
        last_slot: 0,
        no_frame_block: Owned::default(),
        cache_copy: Owned::default(),
        cache_copy_ptr: 0,
        tex_layout: 0,
        tex_pool: 0,
        tex_sets: [0; RING],
        sampler: 0,
        dummies: [(0, 0, 0); 3],
        dummy_ready: false,
        kept: Kept::default(),
        kept_image: KeptImage::default(),
        blocks_cleared: false,
        last_extent: [0; 2],
        coarser: 0,
        budget_votes: 0,
        gi_base: 0,
        last_trace: None,
        frame_us: 16_667.0,
        budget_frames: 0,
        scales: (0, 0),
        readback: Owned::default(),
        readback_ptr: 0,
        emitter_floor: 1e-7,
        cast_size: 0.1,
        // Soft reflections can be switched off live. Reserve both the
        // reflection and motion grids at the finest selectable scale.
        // One pixel a side can be chosen at any time: room for that at this
        // size.
        block_room: reflection_capacity(extent, 2).max(grid_count(extent, 1)),
        keys,
        query_pool: 0,
        pending: [false; RING],
        next_slot: 0,
    };
    match fill_gpu(&mut g, ssr_set_layout, capacity, timed) {
        Ok(()) => Ok(g),
        Err(e) => {
            g.destroy();
            Err(e)
        }
    }
}

/// Set 2 of the trace (the frame's textures): its layout, a pool with one
/// set per ring slot, our sampler and the 1 by 1 image that fills the places
/// no texture takes.
fn make_textures(g: &mut Gpu, types: &[u32]) -> Result<(), String> {
    let d = g.device as Dev;
    let none: *const c_void = std::ptr::null();
    let f = &g.fns;
    // 0 the textures, 1 the engine's per-frame uniform block (its light), 2
    // its light grid (the lamps, then the sky and sun), 3
    // its cube map of the sky, 6 and 7 its shadow map of the sun and the
    // matrices into it.
    let bindings = [
        DescriptorSetLayoutBinding {
            binding: 0,
            kind: DESCRIPTOR_COMBINED_IMAGE_SAMPLER,
            count: TEXTURES,
            stages: SHADER_STAGE_COMPUTE,
            immutable_samplers: none.cast(),
        },
        DescriptorSetLayoutBinding {
            binding: 1,
            kind: DESCRIPTOR_UNIFORM_BUFFER,
            count: 1,
            stages: SHADER_STAGE_COMPUTE,
            immutable_samplers: none.cast(),
        },
        DescriptorSetLayoutBinding {
            binding: 2,
            kind: DESCRIPTOR_COMBINED_IMAGE_SAMPLER,
            count: 2,
            stages: SHADER_STAGE_COMPUTE,
            immutable_samplers: none.cast(),
        },
        DescriptorSetLayoutBinding {
            binding: 3,
            kind: DESCRIPTOR_COMBINED_IMAGE_SAMPLER,
            count: 1,
            stages: SHADER_STAGE_COMPUTE,
            immutable_samplers: none.cast(),
        },
        DescriptorSetLayoutBinding {
            binding: 4,
            kind: DESCRIPTOR_COMBINED_IMAGE_SAMPLER,
            count: 1,
            stages: SHADER_STAGE_COMPUTE,
            immutable_samplers: none.cast(),
        },
        DescriptorSetLayoutBinding {
            binding: 6,
            kind: DESCRIPTOR_COMBINED_IMAGE_SAMPLER,
            count: 1,
            stages: SHADER_STAGE_COMPUTE,
            immutable_samplers: none.cast(),
        },
        DescriptorSetLayoutBinding {
            binding: 7,
            kind: DESCRIPTOR_UNIFORM_BUFFER,
            count: 1,
            stages: SHADER_STAGE_COMPUTE,
            immutable_samplers: none.cast(),
        },
        DescriptorSetLayoutBinding {
            binding: 5,
            kind: DESCRIPTOR_STORAGE_IMAGE,
            count: KEPT_LEVELS as u32,
            stages: SHADER_STAGE_COMPUTE,
            immutable_samplers: none.cast(),
        },
    ];
    let layout = DescriptorSetLayoutCreateInfo {
        s_type: ST_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
        p_next: none,
        flags: 0,
        count: bindings.len() as u32,
        bindings: bindings.as_ptr(),
    };
    check((f.create_set_layout)(d, &layout, none, &mut g.tex_layout), "vkCreateDescriptorSetLayout")?;
    let sizes = [
        DescriptorPoolSize { kind: DESCRIPTOR_COMBINED_IMAGE_SAMPLER, count: (TEXTURES + 5) * RING as u32 },
        DescriptorPoolSize { kind: DESCRIPTOR_STORAGE_IMAGE, count: (KEPT_LEVELS * RING) as u32 },
        DescriptorPoolSize { kind: DESCRIPTOR_UNIFORM_BUFFER, count: 2 * RING as u32 },
    ];
    let pool = DescriptorPoolCreateInfo {
        s_type: ST_DESCRIPTOR_POOL_CREATE_INFO,
        p_next: none,
        flags: 0,
        max_sets: RING as u32,
        count: sizes.len() as u32,
        sizes: sizes.as_ptr(),
    };
    check((f.create_descriptor_pool)(d, &pool, none, &mut g.tex_pool), "vkCreateDescriptorPool")?;
    let layouts = [g.tex_layout; RING];
    let alloc = DescriptorSetAllocateInfo {
        s_type: ST_DESCRIPTOR_SET_ALLOCATE_INFO,
        p_next: none,
        pool: g.tex_pool,
        count: RING as u32,
        layouts: layouts.as_ptr(),
    };
    check((f.allocate_descriptor_sets)(d, &alloc, g.tex_sets.as_mut_ptr()), "vkAllocateDescriptorSets")?;
    let sampler = SamplerCreateInfo {
        s_type: ST_SAMPLER_CREATE_INFO,
        p_next: none,
        flags: 0,
        mag_filter: 1,
        min_filter: 1,
        mipmap_mode: 1,
        address: [0; 3],
        mip_lod_bias: 0.0,
        anisotropy_enable: 0,
        max_anisotropy: 1.0,
        compare_enable: 0,
        compare_op: 0,
        min_lod: 0.0,
        max_lod: 16.0,
        border_color: 0,
        unnormalized: 0,
    };
    check((f.create_sampler)(d, &sampler, none, &mut g.sampler), "vkCreateSampler")?;
    make_dummy(g, types, 1, 0)?;
    make_dummy(g, types, 2, 1)?;
    make_dummy(g, types, 3, 2)?;
    make_kept(g, types)
}

/// The store of textures' image (see `Kept`), in the general layout for
/// good, and its places in every slot's set 2.
fn make_kept(g: &mut Gpu, types: &[u32]) -> Result<(), String> {
    let d = g.device as Dev;
    let none: *const c_void = std::ptr::null();
    let f = &g.fns;
    let out = &mut g.kept_image;
    out.side = kept_side(capture::device_local_heap());
    // The words of `make_dummy`.
    let mut image = [0u32; 22];
    image[0] = ST_IMAGE_CREATE_INFO;
    image[5] = 1;
    image[6] = FORMAT_RGBA8;
    image[7] = out.side;
    image[8] = out.side;
    image[9] = 1;
    image[10] = KEPT_LEVELS as u32;
    image[11] = KEPT as u32;
    image[12] = 1;
    image[14] = USAGE_SAMPLED | USAGE_STORAGE_IMAGE;
    check((f.create_image)(d, &image, none, &mut out.image), "vkCreateImage")?;
    let mut req = super::super::frame_capture::MemoryRequirements::default();
    (f.image_requirements)(d, out.image, &mut req);
    let index = (0..types.len())
        .find(|&i| req.memory_type_bits & (1 << i) != 0 && types[i] & 1 != 0)
        .ok_or("no device-local memory type fits the textures' store")?;
    let alloc = super::super::frame_capture::MemoryAllocateInfo {
        s_type: ST_MEMORY_ALLOCATE_INFO,
        p_next: none,
        allocation_size: req.size,
        memory_type_index: index as u32,
    };
    check((g.buffers.allocate_memory)(d, &alloc, none, &mut out.memory), "vkAllocateMemory")?;
    check((f.bind_image_memory)(d, out.image, out.memory, 0), "vkBindImageMemory")?;
    let image = out.image;
    let view = |first: u32, count: u32, to: &mut u64| {
        let info = ImageViewCreateInfo {
            s_type: ST_IMAGE_VIEW_CREATE_INFO,
            p_next: none,
            flags: 0,
            image,
            view_type: VIEW_2D_ARRAY,
            format: FORMAT_RGBA8,
            components: [0; 4],
            range: super::super::frame_capture::ImageSubresourceRange {
                aspect_mask: 1,
                base_mip_level: first,
                level_count: count,
                base_array_layer: 0,
                layer_count: KEPT as u32,
            },
        };
        check((f.create_image_view)(d, &info, none, to), "vkCreateImageView")
    };
    view(0, KEPT_LEVELS as u32, &mut out.view)?;
    for (i, v) in out.levels.iter_mut().enumerate() {
        view(i as u32, 1, v)?;
    }
    let all = DescriptorImageInfo { sampler: g.sampler, view: out.view, layout: LAYOUT_GENERAL };
    let levels = out.levels.map(|view| DescriptorImageInfo { sampler: 0, view, layout: LAYOUT_GENERAL });
    for set in g.tex_sets {
        let write = WriteDescriptorSet {
            s_type: ST_WRITE_DESCRIPTOR_SET,
            p_next: none,
            set,
            binding: 4,
            element: 0,
            count: 1,
            kind: DESCRIPTOR_COMBINED_IMAGE_SAMPLER,
            image: &all,
            buffer: std::ptr::null(),
            texel_views: std::ptr::null(),
        };
        (f.update_descriptor_sets)(d, 1, &write, 0, none);
        let write = WriteDescriptorSet { binding: 5, count: KEPT_LEVELS as u32, kind: DESCRIPTOR_STORAGE_IMAGE, image: levels.as_ptr(), ..write };
        (f.update_descriptor_sets)(d, 1, &write, 0, none);
    }
    Ok(())
}

/// A 1 by 1 image that fills a place nothing takes: `kind` 1 for 2D, 2 for
/// 3D, 3 for a cube (six layers of a 2D image; the view types' numbers).
fn make_dummy(g: &mut Gpu, types: &[u32], kind: u32, which: usize) -> Result<(), String> {
    let d = g.device as Dev;
    let none: *const c_void = std::ptr::null();
    let f = &g.fns;
    let out = &mut g.dummies[which];
    // `VkImageCreateInfo` as words: sType, 2D or 3D, R8G8B8A8_UNORM, 1x1x1, one
    // level and layer, one sample, optimal tiling, sampled, undefined.
    let mut image = [0u32; 22];
    image[0] = ST_IMAGE_CREATE_INFO;
    let layers = if kind == 3 { 6 } else { 1 };
    image[4] = if kind == 3 { IMAGE_CUBE_COMPATIBLE } else { 0 };
    image[5] = if kind == 3 { 1 } else { kind };
    image[6] = FORMAT_RGBA8;
    image[7] = 1;
    image[8] = 1;
    image[9] = 1;
    image[10] = 1;
    image[11] = layers;
    image[12] = 1;
    image[14] = USAGE_SAMPLED;
    check((f.create_image)(d, &image, none, &mut out.0), "vkCreateImage")?;
    let mut req = super::super::frame_capture::MemoryRequirements::default();
    (f.image_requirements)(d, out.0, &mut req);
    let index = (0..types.len())
        .find(|&i| req.memory_type_bits & (1 << i) != 0 && types[i] & 1 != 0)
        .ok_or("no device-local memory type fits the image")?;
    let alloc = super::super::frame_capture::MemoryAllocateInfo {
        s_type: ST_MEMORY_ALLOCATE_INFO,
        p_next: none,
        allocation_size: req.size,
        memory_type_index: index as u32,
    };
    check((g.buffers.allocate_memory)(d, &alloc, none, &mut out.1), "vkAllocateMemory")?;
    check((f.bind_image_memory)(d, out.0, out.1, 0), "vkBindImageMemory")?;
    let view = ImageViewCreateInfo {
        s_type: ST_IMAGE_VIEW_CREATE_INFO,
        p_next: none,
        flags: 0,
        image: out.0,
        view_type: kind,
        format: FORMAT_RGBA8,
        components: [0; 4],
        range: super::super::frame_capture::ImageSubresourceRange {
            aspect_mask: 1,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: layers,
        },
    };
    check((f.create_image_view)(d, &view, none, &mut out.2), "vkCreateImageView")
}

fn fill_gpu(g: &mut Gpu, ssr_set_layout: u64, capacity: u64, timed: bool) -> Result<(), String> {
    let d = g.device as Dev;
    let none: *const c_void = std::ptr::null();
    let types = memory_types()?;
    let n = g.keys as u64;
    let usage = USAGE_STORAGE | USAGE_TRANSFER_DST;
    g.sorted = make_buffer(&g.buffers, d, &types, 8 * n, usage, false)?;
    g.nodes = make_buffer(&g.buffers, d, &types, 64 * n, usage, false)?;
    g.parents = make_buffer(&g.buffers, d, &types, 4 * 2 * n, usage, false)?;
    g.flags = make_buffer(&g.buffers, d, &types, 4 * n, usage, false)?;
    g.globals = make_buffer(&g.buffers, d, &types, GLOBALS_BYTES + OWN_TILES_BYTES, usage | USAGE_INDIRECT, false)?;
    g.blocks = make_buffer(&g.buffers, d, &types, BLOCK_BYTES * g.block_room, usage, false)?;
    g.tris = make_buffer(&g.buffers, d, &types, TRI_BYTES * listed(), usage, false)?;
    g.slots = make_buffer(&g.buffers, d, &types, SLOT_BYTES * slots() as u64, usage, false)?;
    g.draws = make_buffer(&g.buffers, d, &types, DRAWS_BYTES, usage, false)?;
    g.tex_map = make_buffer(&g.buffers, d, &types, 24 * TEX_MAP as u64, usage, false)?;
    g.env = make_buffer(&g.buffers, d, &types, ENV_BYTES, usage, false)?;
    g.gi = [
        make_buffer(&g.buffers, d, &types, g.gi_room, usage, false)?,
        make_buffer(&g.buffers, d, &types, g.gi_room, usage, false)?,
    ];
    g.gi_filtered = [
        make_buffer(&g.buffers, d, &types, g.gi_room / 4, usage, false)?,
        make_buffer(&g.buffers, d, &types, g.gi_room / 4, usage, false)?,
    ];
    g.emitters = make_buffer(&g.buffers, d, &types, EMITTERS_BYTES, usage, false)?;
    g.prop_bounds = make_buffer(&g.buffers, d, &types, props::BOUNDS_BYTES, usage, false)?;
    g.refl = [
        make_buffer(&g.buffers, d, &types, REFL_BYTES * g.pixel_room, usage, false)?,
        make_buffer(&g.buffers, d, &types, REFL_BYTES * g.pixel_room, usage, false)?,
    ];
    g.world = make_buffer(&g.buffers, d, &types, WORLD_BYTES, usage, false)?;
    g.sun = [
        make_buffer(&g.buffers, d, &types, 8 * g.block_room, usage, false)?,
        make_buffer(&g.buffers, d, &types, 8 * g.block_room, usage, false)?,
    ];
    g.tiles = make_buffer(&g.buffers, d, &types, 2 * TILE_BYTES * g.tile_room, usage, false)?;
    g.motion_draws = make_buffer(&g.buffers, d, &types, 16 * MAX_MOTION_DRAWS as u64, usage, false)?;
    g.tri_marks = make_buffer(&g.buffers, d, &types, 2 * 16 * listed(), usage, false)?;
    g.tri_motion = make_buffer(&g.buffers, d, &types, 16 * listed(), usage, false)?;
    g.block_motion = make_buffer(&g.buffers, d, &types, 8 * g.block_room, usage, false)?;
    g.gi_px_room = if gi_requested() { 16 * g.pixel_room } else { 64 };
    g.gi_px = [
        make_buffer(&g.buffers, d, &types, g.gi_px_room, usage, false)?,
        make_buffer(&g.buffers, d, &types, g.gi_px_room, usage, false)?,
    ];
    g.no_frame_block = make_buffer(&g.buffers, d, &types, FRAME_BLOCK_BYTES, USAGE_UNIFORM | USAGE_TRANSFER_DST, false)?;
    make_textures(g, &types)?;
    g.readback = make_buffer(&g.buffers, d, &types, READBACK_BYTES, USAGE_TRANSFER_DST, true)?;
    let mut mapped = std::ptr::null_mut();
    check((g.buffers.map_memory)(d, g.readback.memory, 0, READBACK_BYTES, 0, &mut mapped), "vkMapMemory")?;
    g.readback_ptr = mapped as usize;
    let f = &g.fns;
    let bindings: Vec<DescriptorSetLayoutBinding> = BINDINGS
        .into_iter()
        .map(|b| DescriptorSetLayoutBinding {
            binding: b,
            kind: DESCRIPTOR_STORAGE_BUFFER,
            count: 1,
            stages: SHADER_STAGE_COMPUTE,
            immutable_samplers: none.cast(),
        })
        .collect();
    let layout = DescriptorSetLayoutCreateInfo {
        s_type: ST_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
        p_next: none,
        flags: 0,
        count: bindings.len() as u32,
        bindings: bindings.as_ptr(),
    };
    check((f.create_set_layout)(d, &layout, none, &mut g.set_layout), "vkCreateDescriptorSetLayout")?;
    let build_push = PushConstantRange { stages: SHADER_STAGE_COMPUTE, offset: 0, size: std::mem::size_of::<BuildParams>() as u32 };
    let info = PipelineLayoutCreateInfo {
        s_type: ST_PIPELINE_LAYOUT_CREATE_INFO,
        p_next: none,
        flags: 0,
        set_layout_count: 1,
        set_layouts: &g.set_layout,
        push_constant_count: 1,
        push_constants: &build_push,
    };
    check((f.create_pipeline_layout)(d, &info, none, &mut g.build_layout), "vkCreatePipelineLayout")?;
    // The trace: the reflections' own set and push constants, then ours,
    // then the textures.
    let trace_sets = [ssr_set_layout, g.set_layout, g.tex_layout];
    let trace_push = PushConstantRange {
        stages: SHADER_STAGE_COMPUTE,
        offset: 0,
        size: std::mem::size_of::<super::super::ssr::Params>() as u32,
    };
    let info = PipelineLayoutCreateInfo {
        s_type: ST_PIPELINE_LAYOUT_CREATE_INFO,
        p_next: none,
        flags: 0,
        set_layout_count: 3,
        set_layouts: trace_sets.as_ptr(),
        push_constant_count: 1,
        push_constants: &trace_push,
    };
    check((f.create_pipeline_layout)(d, &info, none, &mut g.trace_layout), "vkCreatePipelineLayout")?;
    let codes: [&[u32]; PIPELINES] = [
        SPIRV_PREP,
        SPIRV_SORT_LOCAL,
        SPIRV_SORT_GLOBAL,
        SPIRV_BUILD,
        SPIRV_BOUNDS,
        SPIRV_TRACE,
        SPIRV_UPSAMPLE,
        SPIRV_FIT,
        SPIRV_INSERT,
        SPIRV_GATHER,
        SPIRV_ENV,
        SPIRV_GI,
        SPIRV_GI_APPLY,
        SPIRV_GI_FILTER,
        SPIRV_TEMPORAL,
        SPIRV_RESOLVE,
        SPIRV_LIGHTS,
        SPIRV_BLUR,
        SPIRV_STORE,
        SPIRV_SUN,
        SPIRV_PROPS,
        SPIRV_OWN,
        SPIRV_CAST,
        SPIRV_UPSAMPLE_PLAIN,
    ];
    for (i, code) in codes.into_iter().enumerate() {
        g.shaders[i] = shader(f, d, code)?;
        let pipeline = ComputePipelineCreateInfo {
            s_type: ST_COMPUTE_PIPELINE_CREATE_INFO,
            p_next: none,
            flags: 0,
            stage: PipelineShaderStageCreateInfo {
                s_type: ST_PIPELINE_SHADER_STAGE_CREATE_INFO,
                p_next: none,
                flags: 0,
                stage: SHADER_STAGE_COMPUTE,
                module: g.shaders[i],
                name: c"main".as_ptr(),
                specialization: none,
            },
            layout: if matches!(i, TRACE | UPSAMPLE | UPSAMPLE_PLAIN | GATHER | ENV | GI | GI_APPLY | GI_FILTER | TEMPORAL | RESOLVE | LIGHTS | BLUR | STORE | SUN | PROPS | OWN | CAST) { g.trace_layout } else { g.build_layout },
            base_pipeline: 0,
            base_pipeline_index: -1,
        };
        check((f.create_compute_pipelines)(d, 0, 1, &pipeline, none, &mut g.pipelines[i]), "vkCreateComputePipelines")?;
    }
    let size = DescriptorPoolSize { kind: DESCRIPTOR_STORAGE_BUFFER, count: BINDINGS.len() as u32 };
    let pool = DescriptorPoolCreateInfo { s_type: ST_DESCRIPTOR_POOL_CREATE_INFO, p_next: none, flags: 0, max_sets: 1, count: 1, sizes: &size };
    check((f.create_descriptor_pool)(d, &pool, none, &mut g.pool), "vkCreateDescriptorPool")?;
    let alloc = DescriptorSetAllocateInfo {
        s_type: ST_DESCRIPTOR_SET_ALLOCATE_INFO,
        p_next: none,
        pool: g.pool,
        count: 1,
        layouts: &g.set_layout,
    };
    check((f.allocate_descriptor_sets)(d, &alloc, &mut g.set), "vkAllocateDescriptorSets")?;
    let infos = [
        DescriptorBufferInfo { buffer: g.xfb, offset: 0, range: capacity },
        DescriptorBufferInfo { buffer: g.sorted.buffer, offset: 0, range: 8 * n },
        DescriptorBufferInfo { buffer: g.nodes.buffer, offset: 0, range: 64 * n },
        DescriptorBufferInfo { buffer: g.parents.buffer, offset: 0, range: 8 * n },
        DescriptorBufferInfo { buffer: g.flags.buffer, offset: 0, range: 4 * n },
        DescriptorBufferInfo { buffer: g.globals.buffer, offset: 0, range: GLOBALS_BYTES + OWN_TILES_BYTES },
        DescriptorBufferInfo { buffer: g.blocks.buffer, offset: 0, range: BLOCK_BYTES * g.block_room },
        DescriptorBufferInfo { buffer: g.tris.buffer, offset: 0, range: TRI_BYTES * listed() },
        DescriptorBufferInfo { buffer: g.slots.buffer, offset: 0, range: SLOT_BYTES * slots() as u64 },
        DescriptorBufferInfo { buffer: g.draws.buffer, offset: 0, range: DRAWS_BYTES },
        DescriptorBufferInfo { buffer: g.tex_map.buffer, offset: 0, range: 24 * TEX_MAP as u64 },
        DescriptorBufferInfo { buffer: g.env.buffer, offset: 0, range: ENV_BYTES },
        DescriptorBufferInfo { buffer: g.gi[0].buffer, offset: 0, range: g.gi_room },
        DescriptorBufferInfo { buffer: g.gi[1].buffer, offset: 0, range: g.gi_room },
        DescriptorBufferInfo { buffer: g.gi_filtered[0].buffer, offset: 0, range: g.gi_room / 4 },
        DescriptorBufferInfo { buffer: g.gi_filtered[1].buffer, offset: 0, range: g.gi_room / 4 },
        DescriptorBufferInfo { buffer: g.emitters.buffer, offset: 0, range: EMITTERS_BYTES },
        DescriptorBufferInfo { buffer: g.refl[0].buffer, offset: 0, range: REFL_BYTES * g.pixel_room },
        DescriptorBufferInfo { buffer: g.refl[1].buffer, offset: 0, range: REFL_BYTES * g.pixel_room },
        DescriptorBufferInfo { buffer: g.tiles.buffer, offset: 0, range: 2 * TILE_BYTES * g.tile_room },
        DescriptorBufferInfo { buffer: g.motion_draws.buffer, offset: 0, range: 16 * MAX_MOTION_DRAWS as u64 },
        DescriptorBufferInfo { buffer: g.tri_marks.buffer, offset: 0, range: 2 * 16 * listed() },
        DescriptorBufferInfo { buffer: g.tri_motion.buffer, offset: 0, range: 16 * listed() },
        DescriptorBufferInfo { buffer: g.block_motion.buffer, offset: 0, range: 8 * g.block_room },
        DescriptorBufferInfo { buffer: g.gi_px[0].buffer, offset: 0, range: g.gi_px_room },
        DescriptorBufferInfo { buffer: g.gi_px[1].buffer, offset: 0, range: g.gi_px_room },
        DescriptorBufferInfo { buffer: g.world.buffer, offset: 0, range: WORLD_BYTES },
        DescriptorBufferInfo { buffer: g.sun[0].buffer, offset: 0, range: 8 * g.block_room },
        DescriptorBufferInfo { buffer: g.sun[1].buffer, offset: 0, range: 8 * g.block_room },
        DescriptorBufferInfo { buffer: g.prop_bounds.buffer, offset: 0, range: props::BOUNDS_BYTES },
    ];
    debug_assert_eq!(infos.len(), BINDINGS.len());
    let writes: Vec<WriteDescriptorSet> = infos
        .iter()
        .zip(BINDINGS)
        .map(|(info, binding)| WriteDescriptorSet {
            s_type: ST_WRITE_DESCRIPTOR_SET,
            p_next: none,
            set: g.set,
            binding,
            element: 0,
            count: 1,
            kind: DESCRIPTOR_STORAGE_BUFFER,
            image: none.cast(),
            buffer: info,
            texel_views: none.cast(),
        })
        .collect();
    (f.update_descriptor_sets)(d, writes.len() as u32, writes.as_ptr(), 0, none);
    if timed {
        // `VkQueryPoolCreateInfo`: sType, pNext, flags, queryType,
        // queryCount, pipelineStatistics, as 32-bit words.
        let mut q = [0u32; 8];
        q[0] = ST_QUERY_POOL_CREATE_INFO as u32;
        q[5] = QUERY_TYPE_TIMESTAMP;
        q[6] = (RING * STAMPS) as u32;
        check((f.create_query_pool)(d, &q, none, &mut g.query_pool), "vkCreateQueryPool")?;
    }
    Ok(())
}

/// Record the build and the trace into `cmd` in place of the march, with
/// the reflections' `ssr_set` bound as set 0 and their push constants
/// `params`. `Ok(false)`: not traced this frame (off, or nothing captured),
/// and the march should run.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record(
    cmd: *mut c_void,
    device: usize,
    ssr_set_layout: u64,
    ssr_set: u64,
    params: &super::super::ssr::Params,
    extent: [u32; 2],
    period_ns: f64,
    mask: u64,
) -> Result<bool, String> {
    let _timed = capture::Timed::start();
    if !is_on() {
        return Ok(false);
    }
    let Some(cap) = capture::frame_captured(device) else {
        let mut st = state();
        st.stats.skipped += 1;
        st.stats.last_skip = Some("the scene was not captured this frame".into());
        return Ok(false);
    };
    let mut st = state();
    if let Some((_, why)) = st.failed.iter().find(|(d, _)| *d == device) {
        return Err(why.clone());
    }
    if !st.gpus.iter().any(|g| g.device == device) {
        match make_gpu(device, ssr_set_layout, mask != 0, extent) {
            Ok(g) => {
                let line = format!("ray tracing on device 0x{device:x}: up to {} triangles sorted", g.keys);
                if st.reported.insert(line.clone()) {
                    println!("[android] vulkan: rt: {line}");
                }
                st.gpus.push(g);
            }
            Err(why) => {
                st.failed.push((device, why.clone()));
                return Err(why);
            }
        }
    }
    let (xfb, capacity, bytes) = (cap.xfb, cap.capacity, cap.bytes);
    let captured = bytes / capture::TRIANGLE_BYTES;
    let own = props::frame((capacity / capture::TRIANGLE_BYTES).saturating_sub(captured) as usize);
    let st = &mut *st;
    let g = st.gpus.iter_mut().find(|g| g.device == device).expect("made above");
    // Without room for them only the objects are missing.
    let (own, own_at) = match own.map(|o| g.upload(&o).map(|at| (o, at))) {
        Some(Ok((o, at))) => (Some(o), at),
        None => (None, 0),
        Some(Err(why)) => {
            let line = format!("the own objects are not drawn: {why}");
            if st.reported.insert(line.clone()) {
                println!("[android] vulkan: rt: {line}");
            }
            (None, 0)
        }
    };
    let triangles = captured + own.as_ref().map_or(0, |o| o.triangles as u64);
    if g.xfb != xfb {
        return Err("the capture buffer changed".into());
    }
    // Grown since then: two pixels a side.
    let (finest, light_finest, most_bounces) = pace::limits(st.stats.pace.frame(std::time::Instant::now(), pace::target()));
    let side = block_size().max(finest);
    let fine = if grid_count(extent, side) > g.block_room { 2 } else { side };
    let rscale = if soft_on() { SOFT_BLOCK } else { fine };
    // The shadows' blocks: never one pixel, which took 28 ms at 3440x1440 for
    // soft ones; the edges of sharp ones have a ray for every pixel anyway.
    let sun_side = fine.max(2);
    if grid_count(extent, fine) > g.block_room || grid_count(extent, LIGHT_TILE) > g.tile_room {
        return Err(format!("the scene ({}x{}) is larger than the trace has room for", extent[0], extent[1]));
    }
    // This frame's triangles and the cache's from the last report (the
    // list is cut at `n` when the cache grew since).
    let cached_last = st.stats.fit.map_or(0, |w| w[3] as u64);
    let n = sort_size(triangles + cached_last, g.keys as u64);
    let slot = g.next_slot;
    g.next_slot = (slot + 1) % RING;
    g.recorded += 1;
    if let Some((b, t, parts)) = g.collect(slot, period_ns, mask) {
        let [p0, p1, p2, p3, p4, p5] = &mut st.stats.parts_ms;
        for (q, v) in [
            (&mut st.stats.build_ms, b),
            (&mut st.stats.trace_ms, t),
            (p0, parts[0]),
            (p1, parts[1]),
            (p2, parts[2]),
            (p3, parts[3]),
            (p4, parts[4]),
            (p5, parts[5]),
        ] {
            if q.len() == WINDOW {
                q.pop_front();
            }
            q.push_back(v);
        }
    }
    st.stats.keys = n;
    st.stats.frames += 1;
    let dump_cache = CACHE_DUMP_NEXT.swap(false, Relaxed);
    if dump_cache && g.cache_copy.buffer == 0 {
        let types = memory_types()?;
        g.cache_copy = make_buffer(&g.buffers, g.device as Dev, &types, SLOT_BYTES * slots() as u64, USAGE_TRANSFER_DST, true)?;
        let mut mapped = std::ptr::null_mut();
        check((g.buffers.map_memory)(g.device as Dev, g.cache_copy.memory, 0, SLOT_BYTES * slots() as u64, 0, &mut mapped), "vkMapMemory")?;
        g.cache_copy_ptr = mapped as usize;
    }
    // The blocks' size: the reflections' `INTOXICATED_RT_BLOCK` pixels a
    // side (2 unless set to 1), never coarser; the indirect light's from
    // the output's size (`gi_scale`), a pixel coarser for each budget step.
    // The budget steps only after it held for `BUDGET_HOLD` looks in a row
    // (over it to coarsen, under 40% of it to refine), so it does not swing;
    // the indirect light's history is carried across a change (the GI pass
    // finds it on the last frame's grid), not cleared.
    // Only while the indirect light runs: with it off the trace is small
    // and the budget would refine the light's blocks for nothing, to coarsen
    // them again once it is back (seen in Work at a Pizza Place).
    if gi_on() {
        g.budget_frames += 1;
    } else {
        g.budget_frames = 0;
        g.budget_votes = 0;
    }
    if g.budget_frames >= BUDGET_FRAMES {
        g.budget_frames = 0;
        let mean = |q: &std::collections::VecDeque<f64>| q.iter().rev().take(60).sum::<f64>() / q.len().clamp(1, 60) as f64;
        // The build does not shrink with the blocks: the trace gets what
        // the budget leaves it, never under 1 ms.
        let room = (BUDGET_MS - mean(&st.stats.build_ms)).max(1.0);
        let trace = mean(&st.stats.trace_ms);
        let want: i32 = if trace > room && g.coarser < MAX_COARSER {
            1
        } else if trace < 0.4 * room && g.coarser > 0 {
            -1
        } else {
            0
        };
        g.budget_votes = if want == 0 || want.signum() != g.budget_votes.signum() { want } else { g.budget_votes + want };
        if g.budget_votes.abs() >= BUDGET_HOLD {
            g.coarser = (g.coarser as i32 + g.budget_votes.signum()) as u32;
            g.budget_votes = 0;
        }
    }
    g.gi_base = gi_scale(extent, g.gi_base);
    // Never coarser than 3 by 3 up to 5.4 million pixels (3440x1440), 4 by
    // 4 above: coarser blocks showed as steps (the owner, 5 by 5 at
    // 3440x1440).
    let gi_most = if g.gi_base <= 3 { 3 } else { 4 };
    let gi_side = match gi_blocks().load(Relaxed) {
        0 => (g.gi_base + g.coarser).min(gi_most),
        n => n,
    }
    .max(light_finest);
    let scales = (rscale, gi_side);
    let previous = g.scales;
    g.scales = scales;
    st.stats.scales = scales;
    st.stats.viewport = extent;
    let resized = g.last_extent != extent;
    g.last_extent = extent;
    let clear_blocks = resized || previous.0 != scales.0;
    let first_clear = !g.blocks_cleared;
    g.blocks_cleared = true;
    let dummy_was_ready = g.dummy_ready;
    g.dummy_ready = true;
    if g.readback_ptr != 0 {
        // SAFETY: our mapping of `READBACK_BYTES`, written by an earlier frame's
        // copy; a torn or old value only skews the report.
        let words: [u32; GLOBALS_READ] = unsafe { std::ptr::read_volatile(g.readback_ptr as *const [u32; GLOBALS_READ]) };
        st.stats.fit = Some(words);
        g.emitter_floor = next_emitter_floor(g.emitter_floor, words[GLOBALS_EMITTERS as usize / 4]);
        let unseen = words[GLOBALS_UNSEEN as usize / 4];
        g.cast_size = next_cast_size(g.cast_size, unseen, (triangles as u32).saturating_add(words[3]).saturating_sub(unseen));
    }
    let f = &g.fns;
    let timed = g.query_pool != 0;
    let stamp = |i: usize| {
        if timed {
            (f.cmd_write_timestamp)(cmd, STAGE_BOTTOM_OF_PIPE, g.query_pool, (slot * STAMPS + i) as u32);
        }
    };
    if timed {
        (f.cmd_reset_query_pool)(cmd, g.query_pool, (slot * STAMPS) as u32, STAMPS as u32);
    }
    stamp(0);
    // The last frame's trace has read our buffers before they are cleared.
    (g.buffers.pipeline_barrier)(cmd, STAGE_COMPUTE, STAGE_TRANSFER | STAGE_COMPUTE, 0, 0, std::ptr::null(), 0, std::ptr::null(), 0, std::ptr::null());
    // The globals' counts each frame (the first four words, and the
    // cache's drops and misses); the rest is kept, cleared once with the
    // cache and the blocks.
    (f.cmd_fill_buffer)(cmd, g.globals.buffer, 0, 16, 0);
    if FORGET.swap(false, Relaxed) {
        (f.cmd_fill_buffer)(cmd, g.slots.buffer, 0, SLOT_BYTES * slots() as u64, 0);
    }
    (f.cmd_fill_buffer)(cmd, g.globals.buffer, 132, 12, 0);
    (f.cmd_fill_buffer)(cmd, g.globals.buffer, 160, 4, 0);
    // `full_rate`: std430 puts the `sky` vec4 before it at 192, so 208.
    (f.cmd_fill_buffer)(cmd, g.globals.buffer, GLOBALS_FULL_RATE, 4, 0);
    (f.cmd_fill_buffer)(cmd, g.globals.buffer, GLOBALS_EMITTERS, 4, 0);
    (f.cmd_fill_buffer)(cmd, g.globals.buffer, GLOBALS_UNSEEN, 4, 0);
    (f.cmd_fill_buffer)(cmd, g.globals.buffer, GLOBALS_MOTION, 8, 0);
    (f.cmd_fill_buffer)(cmd, g.flags.buffer, 0, 4 * n as u64, 0);
    if resized && !first_clear {
        // camera.w marks the previous frame valid. Both history buffers
        // change row stride with the viewport, even on the same swapchain.
        (f.cmd_fill_buffer)(cmd, g.globals.buffer, 28, 4, 0);
    }
    if first_clear {
        (f.cmd_fill_buffer)(cmd, g.globals.buffer, 16, GLOBALS_BYTES - 16, 0);
        (f.cmd_fill_buffer)(cmd, g.slots.buffer, 0, SLOT_BYTES * slots() as u64, 0);
        (f.cmd_fill_buffer)(cmd, g.env.buffer, 0, ENV_BYTES, 0);
        (f.cmd_fill_buffer)(cmd, g.world.buffer, 0, WORLD_BYTES, 0);
        (f.cmd_fill_buffer)(cmd, g.sun[0].buffer, 0, 8 * g.block_room, 0);
        (f.cmd_fill_buffer)(cmd, g.sun[1].buffer, 0, 8 * g.block_room, 0);
        (f.cmd_fill_buffer)(cmd, g.no_frame_block.buffer, 0, FRAME_BLOCK_BYTES, 0);
    }
    // The per-block buffers, when the blocks' size changed (their
    // contents index the old grid).
    if clear_blocks {
        (f.cmd_fill_buffer)(cmd, g.blocks.buffer, 0, BLOCK_BYTES * g.block_room, 0);
    }
    if first_clear {
        (f.cmd_fill_buffer)(cmd, g.gi[0].buffer, 0, g.gi_room, 0);
        (f.cmd_fill_buffer)(cmd, g.gi[1].buffer, 0, g.gi_room, 0);
        (f.cmd_fill_buffer)(cmd, g.gi_px[0].buffer, 0, g.gi_px_room, 0);
        (f.cmd_fill_buffer)(cmd, g.gi_px[1].buffer, 0, g.gi_px_room, 0);
        (f.cmd_fill_buffer)(cmd, g.gi_filtered[0].buffer, 0, g.gi_room / 4, 0);
        (f.cmd_fill_buffer)(cmd, g.gi_filtered[1].buffer, 0, g.gi_room / 4, 0);
        (f.cmd_fill_buffer)(cmd, g.refl[0].buffer, 0, REFL_BYTES * g.pixel_room, 0);
        (f.cmd_fill_buffer)(cmd, g.refl[1].buffer, 0, REFL_BYTES * g.pixel_room, 0);
    }
    (f.cmd_fill_buffer)(cmd, g.globals.buffer, GLOBALS_SUN_SCALE, 4, sun_side);
    (f.cmd_fill_buffer)(cmd, g.globals.buffer, GLOBALS_OWN_GROUPS, 4, 0);
    (f.cmd_fill_buffer)(cmd, g.globals.buffer, GLOBALS_OWN_GROUPS + 4, 8, 1);
    (f.cmd_fill_buffer)(cmd, g.globals.buffer, GLOBALS_OWN_SKY, 4, own_sky());
    (f.cmd_fill_buffer)(cmd, g.globals.buffer, GLOBALS_OWN_SKY + 4, 4, sky_gain().to_bits());
    (f.cmd_fill_buffer)(cmd, g.globals.buffer, GLOBALS_OWN_SKY + 8, 4, sky_clock().to_bits());
    (f.cmd_fill_buffer)(cmd, g.globals.buffer, GLOBALS_SCALES, 4, scales.0);
    (f.cmd_fill_buffer)(cmd, g.globals.buffer, GLOBALS_SCALES + 4, 4, scales.1);
    (f.cmd_fill_buffer)(cmd, g.globals.buffer, GLOBALS_SCALES + 12, 4, gi_gain().to_bits());
    (f.cmd_fill_buffer)(cmd, g.globals.buffer, GLOBALS_MOTION + 8, 4, neon_gain().to_bits());
    (f.cmd_fill_buffer)(cmd, g.globals.buffer, GLOBALS_EMITTER_FLOOR, 4, g.emitter_floor.to_bits());
    (f.cmd_fill_buffer)(cmd, g.globals.buffer, GLOBALS_SUN_SIZE, 4, (SUN_SIZE * sun_soft()).to_bits());
    // The grid the indirect light's history was made on (0 before any).
    (f.cmd_fill_buffer)(cmd, g.globals.buffer, GLOBALS_SCALES + 8, 4, if first_clear { scales.1 } else { previous.1.max(1) });
    g.barrier(cmd, STAGE_TRANSFER | STAGE_COMPUTE, ACCESS_TRANSFER_WRITE | ACCESS_SHADER_WRITE);
    let current = (triangles.min(capacity / capture::TRIANGLE_BYTES)) as u32;
    // This frame's draws and textures: the draws' codes by first triangle,
    // the views into set 2 (our image where there is none) and the table
    // from serial to place.
    let (draws, textures) = capture::frame_textures(device);
    // (first triangle, texture code, emission, blends).
    let draws: Vec<[u32; 4]> = draws.iter().take(MAX_DRAWS).map(|d| [d[0], d[1], d[3], d[2]]).collect();
    let serials: Vec<u32> = textures.iter().map(|t| t.0).collect();
    let copies = g.kept.frame(&serials);
    let mut map = g.kept.table(&serials);
    // The metal and roughness pictures after the colours', in a second table
    // from the colour's serial (bit 31: roughness in red, no metal).
    let [mut rough_maps, mut bump_maps] = capture::frame_surface_maps(device);
    rough_maps.truncate((TEXTURES as usize).saturating_sub(textures.len()));
    map.extend(rough_table(&rough_maps, textures.len()));
    // Then those of the bumps, in a third.
    bump_maps.truncate((TEXTURES as usize).saturating_sub(textures.len() + rough_maps.len()));
    map.extend(rough_table(&bump_maps, textures.len() + rough_maps.len()));
    st.stats.bump_maps = bump_maps.len();
    st.stats.rough_maps = rough_maps.len();
    st.stats.kept = g.kept.layers.len();
    let mut infos: Vec<DescriptorImageInfo> = textures
        .iter()
        .map(|&(_, view, layout)| (view, layout))
        .chain(rough_maps.iter().chain(&bump_maps).map(|&(_, view, layout, _)| (view, layout)))
        .map(|(view, layout)| DescriptorImageInfo { sampler: g.sampler, view, layout: layout as i32 })
        .collect();
    infos.resize_with(TEXTURES as usize, || DescriptorImageInfo { sampler: g.sampler, view: g.dummies[0].2, layout: LAYOUT_SHADER_READ_ONLY });
    let write = WriteDescriptorSet {
        s_type: ST_WRITE_DESCRIPTOR_SET,
        p_next: std::ptr::null(),
        set: g.tex_sets[slot],
        binding: 0,
        element: 0,
        count: TEXTURES,
        kind: DESCRIPTOR_COMBINED_IMAGE_SAMPLER,
        image: infos.as_ptr(),
        buffer: std::ptr::null(),
        texel_views: std::ptr::null(),
    };
    (f.update_descriptor_sets)(g.device as Dev, 1, &write, 0, std::ptr::null());
    // The engine's per-frame uniform block where a captured draw read one
    // large enough, else a zeroed one of ours.
    let block = capture::frame_block(device).filter(|b| b.2 >= FRAME_BLOCK_BYTES);
    let block_info = match block {
        Some((buffer, offset, _)) => DescriptorBufferInfo { buffer, offset, range: FRAME_BLOCK_BYTES },
        None => DescriptorBufferInfo { buffer: g.no_frame_block.buffer, offset: 0, range: FRAME_BLOCK_BYTES },
    };
    let write = WriteDescriptorSet {
        s_type: ST_WRITE_DESCRIPTOR_SET,
        p_next: std::ptr::null(),
        set: g.tex_sets[slot],
        binding: 1,
        element: 0,
        count: 1,
        kind: DESCRIPTOR_UNIFORM_BUFFER,
        image: std::ptr::null(),
        buffer: &block_info,
        texel_views: std::ptr::null(),
    };
    (f.update_descriptor_sets)(g.device as Dev, 1, &write, 0, std::ptr::null());
    st.stats.light = block.is_some();
    // Its light grid where a captured draw of this frame read it, else our
    // image, which FLAG_GRID keeps from being read.
    let grid = capture::light_grid(device).filter(|_| block.is_some());
    let grid_infos = [0, 1].map(|i| match grid {
        Some(views) => DescriptorImageInfo { sampler: g.sampler, view: views[i].0, layout: views[i].1 as i32 },
        None => DescriptorImageInfo { sampler: g.sampler, view: g.dummies[1].2, layout: LAYOUT_SHADER_READ_ONLY },
    });
    let write = WriteDescriptorSet {
        s_type: ST_WRITE_DESCRIPTOR_SET,
        p_next: std::ptr::null(),
        set: g.tex_sets[slot],
        binding: 2,
        element: 0,
        count: 2,
        kind: DESCRIPTOR_COMBINED_IMAGE_SAMPLER,
        image: grid_infos.as_ptr(),
        buffer: std::ptr::null(),
        texel_views: std::ptr::null(),
    };
    (f.update_descriptor_sets)(g.device as Dev, 1, &write, 0, std::ptr::null());
    st.stats.grid = grid.is_some();
    let sky = capture::sky(device).filter(|_| block.is_some());
    let sky_info = match sky {
        Some((view, layout)) => DescriptorImageInfo { sampler: g.sampler, view, layout: layout as i32 },
        None => DescriptorImageInfo { sampler: g.sampler, view: g.dummies[2].2, layout: LAYOUT_SHADER_READ_ONLY },
    };
    let write = WriteDescriptorSet { binding: 3, count: 1, image: &sky_info, ..write };
    (f.update_descriptor_sets)(g.device as Dev, 1, &write, 0, std::ptr::null());
    st.stats.sky = sky.is_some();
    // Its shadow map of the sun, the same way.
    let sun = capture::sun_map(device).filter(|_| block.is_some());
    let map_info = match sun {
        Some(((view, layout), _)) => DescriptorImageInfo { sampler: g.sampler, view, layout: layout as i32 },
        None => DescriptorImageInfo { sampler: g.sampler, view: g.dummies[0].2, layout: LAYOUT_SHADER_READ_ONLY },
    };
    let (buffer, offset) = sun.map(|s| s.1).filter(|b| b.0 != 0).unwrap_or((g.no_frame_block.buffer, 0));
    st.stats.sun_plain = sun.is_some_and(|s| s.1 .0 == 0);
    let cascades = DescriptorBufferInfo { buffer, offset, range: CASCADES_BYTES };
    let writes = [
        WriteDescriptorSet { binding: 6, count: 1, image: &map_info, ..write },
        WriteDescriptorSet { binding: 7, count: 1, kind: DESCRIPTOR_UNIFORM_BUFFER, image: std::ptr::null(), buffer: &cascades, ..write },
    ];
    (f.update_descriptor_sets)(g.device as Dev, 2, writes.as_ptr(), 0, std::ptr::null());
    st.stats.sun = sun.is_some();
    capture::count_sun(sun.is_some());
    if !draws.is_empty() {
        (f.cmd_update_buffer)(cmd, g.draws.buffer, 0, 16 * draws.len() as u64, draws.as_ptr().cast());
    }
    // Each material's texture scale, the first value of its block.
    let materials = capture::frame_materials(device);
    for (i, &(buffer, offset, bytes)) in materials.iter().enumerate().take(capture::MAX_MATERIALS) {
        let region = [offset, 16 * (MAX_DRAWS + i) as u64, bytes];
        (g.buffers.copy_buffer)(cmd, buffer, g.draws.buffer, 1, region.as_ptr());
    }
    st.stats.materials = materials.len();
    // The draws matched to the last frame's (same key, same occurrence of
    // it), for the motion of what moves.
    let matched = match_draws(&capture::frame_motion_draws(device), &mut g.last_draws);
    if !matched.is_empty() {
        (f.cmd_update_buffer)(cmd, g.motion_draws.buffer, 0, 16 * matched.len() as u64, matched.as_ptr().cast());
    }
    (f.cmd_update_buffer)(cmd, g.tex_map.buffer, 0, 24 * TEX_MAP as u64, map.as_ptr().cast());
    if !dummy_was_ready {
        // Our images, never written, in the layout their descriptors name.
        let b = g.dummies.map(|(image, _, _)| super::super::frame_capture::ImageMemoryBarrier {
            s_type: ST_IMAGE_MEMORY_BARRIER,
            p_next: std::ptr::null(),
            src_access_mask: 0,
            dst_access_mask: ACCESS_SHADER_READ,
            old_layout: 0,
            new_layout: LAYOUT_SHADER_READ_ONLY,
            src_queue_family_index: !0,
            dst_queue_family_index: !0,
            image,
            subresource_range: super::super::frame_capture::ImageSubresourceRange {
                aspect_mask: 1,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: !0,
            },
        });
        (g.buffers.pipeline_barrier)(cmd, STAGE_TRANSFER, STAGE_COMPUTE, 0, 0, std::ptr::null(), 0, std::ptr::null(), b.len() as u32, b.as_ptr().cast());
        let whole = super::super::frame_capture::ImageSubresourceRange { level_count: !0, ..b[0].subresource_range };
        let kept = super::super::frame_capture::ImageMemoryBarrier {
            dst_access_mask: ACCESS_SHADER_READ | ACCESS_SHADER_WRITE,
            new_layout: LAYOUT_GENERAL,
            image: g.kept_image.image,
            subresource_range: whole,
            ..b[0]
        };
        (g.buffers.pipeline_barrier)(cmd, STAGE_TRANSFER, STAGE_COMPUTE, 0, 0, std::ptr::null(), 0, std::ptr::null(), 1, (&raw const kept).cast());
    }
    g.barrier(cmd, STAGE_TRANSFER | STAGE_COMPUTE, ACCESS_TRANSFER_WRITE | ACCESS_SHADER_WRITE);
    // The owner's own objects after the captured triangles.
    if let Some(own) = &own {
        let source = g.props[own_at].buffer.buffer;
        let region = [0, bytes, own.triangles as u64 * capture::TRIANGLE_BYTES];
        (g.buffers.copy_buffer)(cmd, source, g.xfb, 1, region.as_ptr());
        let bounds = props::bounds(captured as u32, camera_of(st.stats.fit));
        (f.cmd_update_buffer)(cmd, g.prop_bounds.buffer, 0, 16 * bounds.len() as u64, bounds.as_ptr().cast());
        g.barrier(cmd, STAGE_TRANSFER, ACCESS_TRANSFER_WRITE);
    }
    let mut bp = BuildParams {
        n,
        cap: listed() as u32,
        k: 0,
        j: 0,
        current,
        flags: u32::from(cap.whole),
        slot_count: slots(),
        size: extent[0] | (extent[1] << 16),
        draw_count: draws.len() as u32,
        pad: [reach().to_bits(), matched.len() as u32, if own.is_some() { captured as u32 } else { 0 }],
    };
    let dispatch = |pipeline: usize, bp: &BuildParams, groups: u32, layout: u64| {
        (f.cmd_bind_pipeline)(cmd, BIND_POINT_COMPUTE, g.pipelines[pipeline]);
        (f.cmd_push_constants)(
            cmd,
            layout,
            SHADER_STAGE_COMPUTE,
            0,
            std::mem::size_of::<BuildParams>() as u32,
            (bp as *const BuildParams).cast(),
        );
        (f.cmd_dispatch)(cmd, groups.max(1), 1, 1);
        g.barrier(cmd, STAGE_COMPUTE, ACCESS_SHADER_WRITE);
    };
    let all_sets = [ssr_set, g.set, g.tex_sets[slot]];
    if !copies.is_empty() {
        // The textures not kept yet, each level of its own; they write
        // apart from each other and read only the engine's.
        (f.cmd_bind_descriptor_sets)(cmd, BIND_POINT_COMPUTE, g.trace_layout, 0, 3, all_sets.as_ptr(), 0, std::ptr::null());
        (f.cmd_bind_pipeline)(cmd, BIND_POINT_COMPUTE, g.pipelines[STORE]);
        for &(place, layer) in &copies {
            for level in 0..KEPT_LEVELS as u32 {
                let push = [place, layer, level, g.kept_image.side];
                (f.cmd_push_constants)(cmd, g.trace_layout, SHADER_STAGE_COMPUTE, 0, 16, push.as_ptr().cast());
                let groups = (g.kept_image.side >> level).div_ceil(8);
                (f.cmd_dispatch)(cmd, groups, groups, 1);
            }
        }
        g.barrier(cmd, STAGE_COMPUTE, ACCESS_SHADER_WRITE);
    }
    (f.cmd_bind_descriptor_sets)(cmd, BIND_POINT_COMPUTE, g.build_layout, 0, 1, &g.set, 0, std::ptr::null());
    // (The camera by the engine's own triangles alone.)
    dispatch(FIT, &BuildParams { current: current.min(captured as u32), ..bp }, 1, g.build_layout);
    dispatch(INSERT, &bp, current.div_ceil(256), g.build_layout);
    // GATHER reads the reflections' copy of the depth too.
    (f.cmd_bind_descriptor_sets)(cmd, BIND_POINT_COMPUTE, g.trace_layout, 0, 3, all_sets.as_ptr(), 0, std::ptr::null());
    let cast = cap.cast.taken as u32;
    if cast > 0 {
        let first = (capacity / capture::TRIANGLE_BYTES) as u32;
        dispatch(CAST, &BuildParams { current: cast, pad: [bp.pad[0], 0, first], ..bp }, cast.div_ceil(256), g.trace_layout);
    }
    // (`draw_count` there: the frames in which every shadow's part is seen.)
    let round = if cast > 0 { cap.cast.round.max(1) } else { 0 };
    dispatch(GATHER, &BuildParams { draw_count: round, k: g.cast_size.to_bits(), j: still_frames(g.frame_us), ..bp }, slots().div_ceil(256), g.trace_layout);
    if dump_cache {
        // The cache as GATHER left it, for `rt dump-cache`.
        let to_copy = MemoryBarrier { s_type: ST_MEMORY_BARRIER, p_next: std::ptr::null(), src_access_mask: ACCESS_SHADER_WRITE, dst_access_mask: ACCESS_TRANSFER_READ };
        (g.buffers.pipeline_barrier)(cmd, STAGE_COMPUTE, STAGE_TRANSFER, 0, 1, &to_copy, 0, std::ptr::null(), 0, std::ptr::null());
        let region = [0u64, 0, SLOT_BYTES * slots() as u64];
        (g.buffers.copy_buffer)(cmd, g.slots.buffer, g.cache_copy.buffer, 1, region.as_ptr());
        st.stats.cache_dumped_at = st.stats.frames;
    }
    (f.cmd_bind_descriptor_sets)(cmd, BIND_POINT_COMPUTE, g.build_layout, 0, 1, &g.set, 0, std::ptr::null());
    let b = g.build_layout;
    dispatch(PREP, &bp, n.div_ceil(256), b);
    for (pipeline, k, j, groups) in sort_plan(n) {
        bp.k = k;
        bp.j = j;
        dispatch(pipeline, &bp, groups, b);
    }
    bp.k = 0;
    bp.j = 0;
    dispatch(BUILD, &bp, n.div_ceil(256), b);
    dispatch(BOUNDS, &bp, n.div_ceil(256), b);
    // The camera FIT measured, for `rt stats`.
    let to_host = MemoryBarrier { s_type: ST_MEMORY_BARRIER, p_next: std::ptr::null(), src_access_mask: ACCESS_SHADER_WRITE, dst_access_mask: ACCESS_TRANSFER_READ };
    (g.buffers.pipeline_barrier)(cmd, STAGE_COMPUTE, STAGE_TRANSFER, 0, 1, &to_host, 0, std::ptr::null(), 0, std::ptr::null());
    let region = [0u64, 0, 4 * GLOBALS_READ as u64];
    (g.buffers.copy_buffer)(cmd, g.globals.buffer, g.readback.buffer, 1, region.as_ptr());
    stamp(1);
    (f.cmd_bind_descriptor_sets)(cmd, BIND_POINT_COMPUTE, g.trace_layout, 0, 3, all_sets.as_ptr(), 0, std::ptr::null());
    let mut tp = *params;
    tp.flags |= FLAG_TERRAIN;
    if !env_on() {
        tp.flags |= FLAG_NO_ENV;
    }
    if st.stats.light {
        tp.flags |= FLAG_LIGHT;
    }
    if st.stats.grid && grid_switch().load(Relaxed) {
        tp.flags |= FLAG_GRID;
    }
    if st.stats.sky {
        tp.flags |= FLAG_SKY;
    }
    tp.flags |= bounces().load(Relaxed).min(most_bounces) << BOUNCES_SHIFT;
    if bumps_on() {
        tp.flags |= FLAG_BUMPS;
    }
    if materials_on() {
        tp.flags |= FLAG_MATERIALS;
    }
    if world_switch().load(Relaxed) {
        tp.flags |= FLAG_WORLD;
    }
    let gi_run = gi_on() && g.gi_room >= GI_BYTES * blocks_of(extent);
    if gi_run {
        tp.flags |= FLAG_GI;
    }
    if scales.0 == 2 && g.coarser == 0 {
        tp.flags |= FLAG_FULL_RATE;
    }
    if scales.0 == 1 && SHARE.load(Relaxed) && extent[0] as u64 * extent[1] as u64 <= g.pixel_room {
        tp.flags |= FLAG_SHARE;
    }
    let temporal = extent[0] as u64 * extent[1] as u64 <= g.pixel_room;
    if temporal {
        tp.flags |= FLAG_TEMPORAL;
    }
    let push = |q: &super::super::ssr::Params| {
        (f.cmd_push_constants)(
            cmd,
            g.trace_layout,
            SHADER_STAGE_COMPUTE,
            0,
            std::mem::size_of::<super::super::ssr::Params>() as u32,
            (q as *const super::super::ssr::Params).cast(),
        );
    };
    // One invocation a block, the reflections' or the indirect light's.
    let half = |pipeline: usize| {
        // (The environment pass takes a quarter of the pixels, 2 by 2.)
        let s = match pipeline {
            GI | GI_FILTER => scales.1,
            ENV => 2,
            SUN => sun_side,
            _ => scales.0,
        };
        (f.cmd_bind_pipeline)(cmd, BIND_POINT_COMPUTE, g.pipelines[pipeline]);
        (f.cmd_dispatch)(cmd, extent[0].div_ceil(s).div_ceil(8), extent[1].div_ceil(s).div_ceil(8), 1);
    };
    if own.is_some() {
        // Before everything else, which takes them for the scene's.
        let mut pp = tp;
        // Whether the shadows are traced (`steps`).
        pp.steps = u32::from(shadows_on());
        if st.stats.sun {
            pp.flags |= FLAG_SUN | if st.stats.sun_plain { FLAG_SUN_PLAIN } else { 0 };
        }
        push(&pp);
        (f.cmd_bind_pipeline)(cmd, BIND_POINT_COMPUTE, g.pipelines[PROPS]);
        (f.cmd_dispatch)(cmd, extent[0].div_ceil(8), extent[1].div_ceil(8), 1);
        g.barrier(cmd, STAGE_COMPUTE, ACCESS_SHADER_WRITE);
    }
    push(&tp);
    // The sky the opaque copy shows, into the environment, a quarter of the
    // pixels a frame.
    half(ENV);
    g.barrier(cmd, STAGE_COMPUTE, ACCESS_SHADER_WRITE);
    if shadows_on() && st.stats.sun {
        half(SUN);
        g.barrier(cmd, STAGE_COMPUTE, ACCESS_SHADER_WRITE);
    }
    if gi_run {
        // The indirect light first, so the reflections can show it (flags
        // bit 14): one ray a block, accumulated over frames, then filtered
        // by three a-trous passes 1, 2 and 4 blocks apart (the step in
        // `steps`); applied after the reflections' compose (see
        // `record_gi_apply`). First the Neon lights each screen tile takes.
        let tiles = [extent[0].div_ceil(LIGHT_TILE), extent[1].div_ceil(LIGHT_TILE)];
        if tiles[0] as u64 * tiles[1] as u64 <= g.tile_room {
            (f.cmd_bind_pipeline)(cmd, BIND_POINT_COMPUTE, g.pipelines[LIGHTS]);
            push(&super::super::ssr::Params { steps: 0, ..tp });
            (f.cmd_dispatch)(cmd, tiles[0].div_ceil(8), tiles[1].div_ceil(8), 1);
            g.barrier(cmd, STAGE_COMPUTE, ACCESS_SHADER_WRITE);
            // Then their rays, one invocation a tile and light (`steps` 1).
            push(&super::super::ssr::Params { steps: 1, ..tp });
            (f.cmd_dispatch)(cmd, (tiles[0] * 8).div_ceil(8), tiles[1].div_ceil(8), 1);
            g.barrier(cmd, STAGE_COMPUTE, ACCESS_SHADER_WRITE);
            push(&tp);
        }
        stamp(2);
        half(GI);
        stamp(3);
        for step in [1u32, 2, 4] {
            g.barrier(cmd, STAGE_COMPUTE, ACCESS_SHADER_WRITE);
            push(&super::super::ssr::Params { steps: step, ..tp });
            half(GI_FILTER);
        }
        g.barrier(cmd, STAGE_COMPUTE, ACCESS_SHADER_WRITE);
        push(&tp);
    } else {
        stamp(2);
        stamp(3);
    }
    stamp(4);
    // One ray per 2 by 2 block, then every pixel from the blocks around it.
    half(TRACE);
    stamp(5);
    g.barrier(cmd, STAGE_COMPUTE, ACCESS_SHADER_WRITE);
    (f.cmd_bind_pipeline)(cmd, BIND_POINT_COMPUTE, g.pipelines[if tp.flags & FLAG_FULL_RATE != 0 { UPSAMPLE } else { UPSAMPLE_PLAIN }]);
    (f.cmd_dispatch)(cmd, extent[0].div_ceil(8), extent[1].div_ceil(8), 1);
    stamp(6);
    if temporal {
        // Each pixel's history (by the frame's parity), then that into the
        // trace image the compose reads. How long it keeps goes by the time
        // between frames (`steps`, in microseconds), evened out.
        let now = std::time::Instant::now();
        let us = g.last_trace.replace(now).map_or(16_667.0, |t| (now - t).as_micros() as f32).clamp(1000.0, 200_000.0);
        g.frame_us += 0.1 * (us - g.frame_us);
        push(&super::super::ssr::Params { steps: g.frame_us as u32, ..tp });
        for pipeline in [TEMPORAL, RESOLVE] {
            g.barrier(cmd, STAGE_COMPUTE, ACCESS_SHADER_WRITE);
            (f.cmd_bind_pipeline)(cmd, BIND_POINT_COMPUTE, g.pipelines[pipeline]);
            (f.cmd_dispatch)(cmd, extent[0].div_ceil(8), extent[1].div_ceil(8), 1);
        }
        push(&tp);
        if soft_on() {
            // The soft look's blur, across then down (`steps`).
            (f.cmd_bind_pipeline)(cmd, BIND_POINT_COMPUTE, g.pipelines[BLUR]);
            for step in [1u32, 2] {
                g.barrier(cmd, STAGE_COMPUTE, ACCESS_SHADER_WRITE);
                push(&super::super::ssr::Params { steps: step, ..tp });
                (f.cmd_dispatch)(cmd, extent[0].div_ceil(8), extent[1].div_ceil(8), 1);
            }
        }
    }
    if own.is_some() {
        g.barrier(cmd, STAGE_COMPUTE, ACCESS_SHADER_WRITE);
        push(&tp);
        (f.cmd_bind_pipeline)(cmd, BIND_POINT_COMPUTE, g.pipelines[OWN]);
        // Only where they show (`own_groups`).
        let b = MemoryBarrier {
            s_type: ST_MEMORY_BARRIER,
            p_next: std::ptr::null(),
            src_access_mask: ACCESS_SHADER_WRITE,
            dst_access_mask: ACCESS_INDIRECT_COMMAND_READ,
        };
        (g.buffers.pipeline_barrier)(cmd, STAGE_COMPUTE, STAGE_DRAW_INDIRECT, 0, 1, &b, 0, std::ptr::null(), 0, std::ptr::null());
        (f.cmd_dispatch_indirect)(cmd, g.globals.buffer, GLOBALS_OWN_GROUPS);
    }
    stamp(7);
    if timed {
        g.pending[slot] = true;
    }
    g.last_slot = slot;
    capture::traced();
    Ok(true)
}

/// After the reflections' compose has written its result: the indirect
/// light applied to it, when it is on and was traced this frame, and the
/// glow above white the bloom is to add (`ssr.comp` GIAPPLY). The same
/// sets as the trace; `params` the reflections' push constants. Whether it
/// ran (the bloom then reads the glow).
pub(crate) fn record_gi_apply(cmd: *mut c_void, device: usize, ssr_set: u64, params: &super::super::ssr::Params, extent: [u32; 2]) -> bool {
    let st = state();
    let Some(g) = st.gpus.iter().find(|g| g.device == device) else { return false };
    let gi = gi_on() && g.gi_room >= GI_BYTES * blocks_of(extent) && st.stats.light;
    let f = &g.fns;
    let sets = [ssr_set, g.set, g.tex_sets[g.last_slot]];
    (f.cmd_bind_descriptor_sets)(cmd, BIND_POINT_COMPUTE, g.trace_layout, 0, 3, sets.as_ptr(), 0, std::ptr::null());
    let mut tp = *params;
    if st.stats.light {
        tp.flags |= FLAG_LIGHT;
    }
    if st.stats.grid && grid_switch().load(Relaxed) {
        tp.flags |= FLAG_GRID;
    }
    if st.stats.sky {
        tp.flags |= FLAG_SKY;
    }
    tp.flags |= bounces().load(Relaxed).min(pace::limits(st.stats.pace.step()).2) << BOUNCES_SHIFT;
    if world_switch().load(Relaxed) {
        tp.flags |= FLAG_WORLD;
    }
    if gi {
        tp.flags |= FLAG_GI;
    }
    if shadows_on() && st.stats.sun {
        tp.flags |= FLAG_SUN;
        if st.stats.sun_plain {
            tp.flags |= FLAG_SUN_PLAIN;
        }
    }
    (f.cmd_push_constants)(
        cmd,
        g.trace_layout,
        SHADER_STAGE_COMPUTE,
        0,
        std::mem::size_of::<super::super::ssr::Params>() as u32,
        (&tp as *const super::super::ssr::Params).cast(),
    );
    (f.cmd_bind_pipeline)(cmd, BIND_POINT_COMPUTE, g.pipelines[GI_APPLY]);
    (f.cmd_dispatch)(cmd, extent[0].div_ceil(8), extent[1].div_ceil(8), 1);
    glow_on()
}

/// devctl `rt dump-cache <path>`: the cache's live triangles after the next
/// traced frame, one line each: frame first and last seen, frames in a row
/// its place showed empty, the light it gives off (packed), its
/// texture code, its longest edge in studs and its corners.
pub(crate) fn dump_cache(path: &str) -> Result<String, String> {
    let armed_at = state().stats.frames;
    CACHE_DUMP_NEXT.store(true, Relaxed);
    let t0 = std::time::Instant::now();
    loop {
        {
            let st = state();
            if st.stats.cache_dumped_at > armed_at && st.stats.frames >= st.stats.cache_dumped_at + 6 {
                break;
            }
        }
        if t0.elapsed() > std::time::Duration::from_secs(5) {
            CACHE_DUMP_NEXT.store(false, Relaxed);
            return Err("no frame was traced within 5 s".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let st = state();
    let g = st.gpus.first().ok_or("no trace on any device")?;
    // (`build.comp` LIVE.)
    let live_tag = 1;
    // SAFETY: our mapping of the whole copy, written six frames ago.
    let words = unsafe { std::slice::from_raw_parts(g.cache_copy_ptr as *const u32, (SLOT_BYTES / 4 * slots() as u64) as usize) };
    let mut text = String::from("born\tseen\tmisses\temission\tcode\tedge\tA\tB\tC\n");
    let mut live = 0;
    for slot in words.chunks(32) {
        let tag = slot[0];
        if tag == 0 || tag >> 24 != live_tag {
            continue;
        }
        live += 1;
        let p = |i: usize| [f32::from_bits(slot[8 + 3 * i]), f32::from_bits(slot[9 + 3 * i]), f32::from_bits(slot[10 + 3 * i])];
        let (a, b, c) = (p(0), p(1), p(2));
        let d = |x: [f32; 3], y: [f32; 3]| ((x[0] - y[0]).powi(2) + (x[1] - y[1]).powi(2) + (x[2] - y[2]).powi(2)).sqrt();
        let edge = d(a, b).max(d(b, c)).max(d(c, a));
        text.push_str(&format!(
            "{}\t{}\t{}\t{:08x}\t{:08x}\t{edge:.2}\t{:.2},{:.2},{:.2}\t{:.2},{:.2},{:.2}\t{:.2},{:.2},{:.2}\n",
            slot[6], slot[2], slot[3], slot[5], slot[4], a[0], a[1], a[2], b[0], b[1], b[2], c[0], c[1], c[2]
        ));
    }
    drop(st);
    std::fs::write(path, text).map_err(|e| format!("{path}: {e}"))?;
    Ok(format!("{live} cached triangles to {path}"))
}

/// A frame the trace was wanted for but not recorded.
pub(crate) fn failed(why: &str) {
    let mut st = state();
    st.stats.skipped += 1;
    st.stats.last_skip = Some(why.to_string());
    let line = format!("the trace was not recorded: {why} (said once)");
    if st.reported.insert(line.clone()) {
        println!("[android] vulkan: rt: {line}");
    }
}

fn mean(q: &std::collections::VecDeque<f64>) -> f64 {
    if q.is_empty() {
        0.0
    } else {
        q.iter().sum::<f64>() / q.len() as f64
    }
}

/// What the fastest tenth of them stay under: the work itself, without what
/// else the GPU was doing.
fn p10(q: &std::collections::VecDeque<f64>) -> f64 {
    let mut v: Vec<f64> = q.iter().copied().collect();
    v.sort_by(f64::total_cmp);
    v.get(v.len() / 10).copied().unwrap_or(0.0)
}

fn p95(q: &std::collections::VecDeque<f64>) -> f64 {
    let mut v: Vec<f64> = q.iter().copied().collect();
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    v[(v.len() * 95 / 100).min(v.len() - 1)]
}

/// The camera FIT measured and the cache, as `rt stats` reports them.
fn fit_text(fit: Option<[u32; GLOBALS_READ]>) -> String {
    let Some(w) = fit else { return "fit=none".into() };
    let f = |i: usize| f32::from_bits(w[i]);
    if w[2] == 0 {
        return format!("fit=failed fit_samples={}", w[1]);
    }
    format!(
        "fit=ok fit_samples={} fov_x={:.2} fov_y={:.2} near={:.4} forward_len={:.4} world_up={:.3},{:.3},{:.3} exposure={:.3} \
         camera={:.1},{:.1},{:.1} cache_listed={} cache_unseen={} cache_new={} cache_dropped={} cache_full={} cache_generation={} cache_place={} \
         list_cut={} fit_failures={} stale_fits={} full_rate_pixels={} emitters={} motion_known={} motion_moving={}",
        w[1],
        2.0 * f(4).atan().to_degrees(),
        2.0 * f(5).atan().to_degrees(),
        f(6),
        f(7),
        f(8),
        f(9),
        f(10),
        f(14),
        f(16),
        f(17),
        f(18),
        w[3],
        w[GLOBALS_UNSEEN as usize / 4],
        w[35],
        w[33],
        w[34],
        w[32] & 0xff,
        ["checking", "known", "new"].get(w[90] as usize).unwrap_or(&"?"),
        w[40],
        w[41],
        w[84],
        w[GLOBALS_FULL_RATE as usize / 4],
        w[GLOBALS_EMITTERS as usize / 4],
        16 * w[GLOBALS_MOTION as usize / 4],
        16 * w[GLOBALS_MOTION as usize / 4 + 1]
    )
}

pub(crate) fn stats_line() -> String {
    let st = state();
    let s = &st.stats;
    format!(
        "on={} reflections={} shadows={} sun_map={} surface_maps={} bump_maps={} shade={} engine_light={} light_grid={} textures_kept={} materials={} sky={} bounces={} world={} environment={} gi={} gi_gain={:.2} neon_gain={:.2} glow={} view={} soft={} blocks={}x{} gi_blocks={}x{} fps_target={} step={} traced={} skipped={} keys={} viewport={}x{} {} build_ms={:.3} build_p95={:.3} trace_ms={:.3} trace_p95={:.3} trace_p10={:.3} rays_p10={:.3} lights_ms={:.3} gi_ms={:.3} gi_filter_ms={:.3} reflections_ms={:.3} reflections_p95={:.3} reflection_rays_ms={:.3} upsample_ms={:.3} parts_p10={} gpu_samples={}{}",
        is_on(),
        if super::super::ssr::reflections_on() { "on" } else { "off" },
        if shadows_on() { "on" } else { "off" },
        match (s.sun, s.sun_plain) {
            (true, false) => "bound",
            (true, true) => "plain",
            _ => "none",
        },
        s.rough_maps,
        s.bump_maps,
        SHADES[shade().load(Relaxed)],
        if s.light { "bound" } else { "none" },
        if !grid_switch().load(Relaxed) { "off" } else if s.grid { "bound" } else { "none" },
        s.kept,
        s.materials,
        if s.sky { "bound" } else { "none" },
        bounces().load(Relaxed),
        if world_switch().load(Relaxed) { "on" } else { "off" },
        if env_on() { "on" } else { "off" },
        if gi_on() { "on" } else { "off" },
        gi_gain(),
        neon_gain(),
        if glow_on() { "on" } else { "off" },
        VIEWS[VIEW.load(Relaxed) as usize],
        if soft_on() { "on" } else { "off" },
        s.scales.0,
        s.scales.0,
        s.scales.1,
        s.scales.1,
        pace::target(),
        s.pace.step(),
        s.frames,
        s.skipped,
        s.keys,
        s.viewport[0],
        s.viewport[1],
        fit_text(s.fit),
        mean(&s.build_ms),
        p95(&s.build_ms),
        mean(&s.trace_ms),
        p95(&s.trace_ms),
        p10(&s.trace_ms),
        p10(&s.parts_ms[4]),
        mean(&s.parts_ms[0]),
        mean(&s.parts_ms[1]),
        mean(&s.parts_ms[2]),
        mean(&s.parts_ms[3]),
        p95(&s.parts_ms[3]),
        mean(&s.parts_ms[4]),
        mean(&s.parts_ms[5]),
        s.parts_ms.iter().map(|q| format!("{:.2}", p10(q))).collect::<Vec<_>>().join("/"),
        s.build_ms.len(),
        s.last_skip.as_ref().map_or(String::new(), |w| format!(" last_skip={w:?}"))
    )
}

/// Before `vkDestroyDevice` is forwarded.
pub(crate) fn device_destroying(device: *mut c_void) {
    if !super::requested() {
        return;
    }
    let mut st = state();
    let (gone, keep): (Vec<Gpu>, Vec<Gpu>) = std::mem::take(&mut st.gpus).into_iter().partition(|g| g.device == device as usize);
    st.gpus = keep;
    for g in gone {
        g.destroy();
    }
    st.failed.retain(|(d, _)| *d != device as usize);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_surface_s_roughness_picture_is_found_by_its_colour() {
        // 5 and 1029 want the same place.
        let map = rough_table(&[(5, 1, 1, false), (1029, 2, 1, true)], 10);
        assert_eq!((map.len(), map[5], map[6]), (TEX_MAP, [5, 11], [1029, 12 | 1 << 31]));
    }

    #[test]
    fn a_texture_no_longer_bound_is_taken_from_the_store() {
        let place = |map: &[[u32; 2]], serial: u32| (0..4).map(|i| map[(serial as usize + i) % TEX_MAP]).find(|e| e[0] == serial).map(|e| e[1] - 1);
        let mut k = Kept::default();
        // Ten new ones: eight copied at once, the rest the frame after.
        let room: Vec<u32> = (1..=10).collect();
        assert_eq!(k.frame(&room), (0..8).map(|i| (i, i)).collect::<Vec<_>>());
        assert_eq!(k.frame(&room), [(8, 8), (9, 9)]);
        assert!(k.frame(&room).is_empty());
        // Facing a wall: one bound, of its own, the others kept.
        assert_eq!(k.frame(&[50]), [(0, 10)]);
        let map = k.table(&[50]);
        assert_eq!((place(&map, 50), place(&map, 3), place(&map, 11)), (Some(0), Some(KEPT_PLACE + 2), None));
        // One in use is copied again after a while.
        let again: Vec<_> = (0..COPY_AGAIN + 1).flat_map(|_| k.frame(&[50])).collect();
        assert_eq!(again, [(0, 10)]);
        // Full: the one unused for longest gives way, none in use does.
        let many: Vec<u32> = (1000..1000 + KEPT as u32).collect();
        for _ in 0..KEPT / COPIES + 1 {
            k.frame(&many);
        }
        assert!(many.iter().all(|s| k.layers.iter().any(|l| l.0 == *s)));
        assert!(k.frame(&[many.clone(), vec![5000]].concat()).is_empty());
        assert_eq!(k.layers.len(), KEPT);
        assert_eq!((kept_side(Some(12 << 30)), kept_side(Some(4 << 30)), kept_side(None)), (512, 256, 256));
    }

    #[test]
    fn the_neon_list_settles_at_what_a_tile_looks_at() {
        // 20000 triangles whose size from the camera falls off evenly.
        let listed = |floor: f32| (0..20000).filter(|i| 0.5 / (*i as f32 + 1.0) >= floor).count() as u32;
        let mut floor = 1e-7;
        for _ in 0..60 {
            floor = super::next_emitter_floor(floor, listed(floor));
        }
        assert!((256..=480).contains(&listed(floor)), "{} at {floor}", listed(floor));
        assert_eq!(super::next_emitter_floor(floor, listed(floor)), floor);
        assert_eq!(super::next_emitter_floor(1e-7, 3), 1e-7);
    }

    #[test]
    fn what_was_never_seen_does_not_double_the_sort() {
        // As many pass as are at least that large, twice the size a quarter.
        let settle = |others: u32| {
            let passing = |size: f32| (60000.0 * (0.02 / size) * (0.02 / size)) as u32;
            let mut size = 0.1;
            for _ in 0..500 {
                size = super::next_cast_size(size, passing(size), others);
            }
            passing(size)
        };
        let n = settle(110376);
        assert!((10000..=(1 << 17) - 110376).contains(&n), "{n}");
        // No room to speak of below the next power of two.
        assert!((20000..=40000).contains(&settle((1 << 17) - 100)), "{}", settle((1 << 17) - 100));
        assert!((8000..=12384).contains(&settle(4000)), "{}", settle(4000));
    }

    #[test]
    fn a_place_is_remembered_after_a_tenth_of_a_second() {
        assert_eq!([240.0, 120.0, 60.0, 30.0, 13.0, 5.0].map(|fps| super::still_frames(1e6 / fps)), [12, 12, 6, 3, 3, 3]);
        assert_eq!(super::still_frames(0.0), 12);
    }

    #[test]
    fn the_sort_is_sized_with_room_and_planned_in_blocks() {
        assert_eq!(sort_size(0, 2 << 20), 4096);
        assert_eq!(sort_size(100_000, 2 << 20), 131_072);
        assert_eq!(sort_size(10 << 20, 2 << 20), 2 << 20);
        let plan = sort_plan(1024);
        assert_eq!(plan, vec![(SORT_LOCAL, 0, 0, 1)]);
        let plan = sort_plan(8192);
        // k = 2048: j 1024 then local; k = 4096: j 2048, 1024, local; k = 8192: three and local.
        assert_eq!(plan.len(), 1 + (1 + 1) + (2 + 1) + (3 + 1));
        assert!(plan.iter().all(|&(p, k, j, _)| (p == SORT_GLOBAL) == (j >= BLOCK) && (p == SORT_LOCAL || k > j)));
    }

    #[test]
    fn full_rate_reflections_need_a_motion_and_colour_entry_per_pixel() {
        let scene = [3440, 1440];
        assert_eq!(grid_count(scene, 1), 4_953_600);
        assert!(grid_count(scene, 1) > blocks_of(ROOM_FOR));
        assert!(grid_count(scene, 1) <= reflection_capacity([1696, 1364], 1));
        assert_eq!(reflection_capacity([1696, 1364], 2), blocks_of(ROOM_FOR));
        assert_eq!(grid_count([3317, 1389], 4), 830 * 348);
    }

    #[test]
    fn one_ray_per_two_by_two_block() {
        assert_eq!(blocks_of([1667, 1349]), 834 * 675);
        assert_eq!(blocks_of([2, 2]), 1);
        assert!(blocks_of([1667, 1349]) <= blocks_of(ROOM_FOR));
    }

    #[test]
    fn draws_match_by_key_and_occurrence() {
        let mut last = std::collections::HashMap::new();
        assert_eq!(match_draws(&[[0, 10, 7], [10, 5, 7], [15, 3, 9]], &mut last), vec![[0, 10, !0, 0], [10, 5, !0, 0], [15, 3, !0, 0]]);
        // The second frame: the key-9 draw first now, and the second key-7
        // draw with another size matches nothing.
        assert_eq!(match_draws(&[[0, 3, 9], [3, 10, 7], [13, 6, 7]], &mut last), vec![[0, 3, 15, 0], [3, 10, 0, 0], [13, 6, !0, 0]]);
    }

    #[test]
    fn the_indirect_light_is_sized_by_the_output_and_holds_near_a_step() {
        assert_eq!(gi_scale([1667, 1349], 0), 2);
        assert_eq!(gi_scale([3440, 1440], 0), 3);
        assert_eq!(gi_scale([3840, 2160], 0), 4);
        // Just over the 2 by 2 step: kept at 2 by 2 when it was, else 3.
        assert_eq!(gi_scale([1920, 1300], 2), 2);
        assert_eq!(gi_scale([1920, 1300], 0), 3);
        // Far from it, the size follows.
        assert_eq!(gi_scale([3440, 1440], 2), 3);
    }

    /// The members of a shader's `Globals`: type, name and byte offset.
    fn globals_of(shader: &str) -> Vec<(String, String, u64)> {
        let block = shader.split_once("buffer Globals {").expect("the block").1.split_once("};").expect("its end").0;
        let mut at = 0u64;
        block
            .lines()
            .map(|l| l.split("//").next().unwrap_or("").trim())
            .filter(|l| !l.is_empty())
            .map(|l| {
                let (kind, name) = l.trim_end_matches(';').split_once(' ').expect("a type and a name");
                let long = match kind {
                    "uint" | "float" => 4,
                    "vec4" => 16,
                    _ => panic!("{kind}: say here how long it is"),
                };
                let from = at.next_multiple_of(long);
                at = from + long;
                (kind.to_string(), name.trim().to_string(), from)
            })
            .collect()
    }

    #[test]
    fn both_shaders_and_this_file_agree_on_the_globals() {
        // They did not once: the shadows' softness and the frame of the
        // camera's last jump were the same four bytes.
        let build = globals_of(include_str!("build.comp"));
        assert_eq!(build, globals_of(include_str!("../ssr/ssr.comp")));
        let at = |name: &str| build.iter().find(|m| m.1 == name).unwrap_or_else(|| panic!("{name}")).2;
        for (name, here) in [
            ("full_rate", GLOBALS_FULL_RATE),
            ("emitters_n", GLOBALS_EMITTERS),
            ("rscale", GLOBALS_SCALES),
            ("motion_known", GLOBALS_MOTION),
            ("emitter_floor", GLOBALS_EMITTER_FLOOR),
            ("sun_size", GLOBALS_SUN_SIZE),
            ("sscale", GLOBALS_SUN_SCALE),
            ("own_sky", GLOBALS_OWN_SKY),
            ("sky_time", GLOBALS_OWN_SKY + 8),
            ("own_groups", GLOBALS_OWN_GROUPS),
            ("still_so", 4 * 90),
            ("unseen_n", GLOBALS_UNSEEN),
            ("unseen_n", 4 * (GLOBALS_READ as u64 - 1)),
        ] {
            assert_eq!(at(name), here, "{name}");
        }
    }

    #[test]
    fn the_build_parameters_have_the_shader_layout() {
        assert_eq!(std::mem::size_of::<BuildParams>(), 48);
    }
}
