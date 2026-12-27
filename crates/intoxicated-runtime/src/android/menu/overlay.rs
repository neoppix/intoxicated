//! Puts the painted menu on the frame the engine presents: one copy from a
//! buffer into the swapchain image, submitted inside `vkQueuePresentKHR`
//! between the engine's work and the presentation (and before a devctl
//! screenshot, which therefore shows the menu). While the menu is closed the
//! present pays one relaxed atomic load.
//!
//! Every swapchain image has a slot of its own (buffer, command buffer, fence
//! and semaphore), so a slot is only used again once its image has been
//! acquired again, which is after the present that waited on its semaphore.

use std::ffi::c_void;
use std::sync::{Arc, Mutex, MutexGuard};

use super::super::frame_capture::{
    self as fc, device_fn, BufferCreateInfo, BufferImageCopy, CommandBufferAllocateInfo, CommandBufferBeginInfo,
    CommandPoolCreateInfo, Dev, ImageMemoryBarrier, ImageSubresourceLayers, ImageSubresourceRange, MemoryAllocateInfo,
    MemoryBarrier, MemoryRequirements, PhysicalDeviceMemoryProperties, PlainCreateInfo, PresentInfo, SubmitInfo,
};
use super::Frame;

const ST_SUBMIT_INFO: i32 = 4;
const ST_MEMORY_ALLOCATE_INFO: i32 = 5;
const ST_FENCE_CREATE_INFO: i32 = 8;
const ST_SEMAPHORE_CREATE_INFO: i32 = 9;
const ST_BUFFER_CREATE_INFO: i32 = 12;
const ST_COMMAND_POOL_CREATE_INFO: i32 = 39;
const ST_COMMAND_BUFFER_ALLOCATE_INFO: i32 = 40;
const ST_COMMAND_BUFFER_BEGIN_INFO: i32 = 42;
const ST_IMAGE_MEMORY_BARRIER: i32 = 45;

const LAYOUT_TRANSFER_DST: i32 = 7;
const LAYOUT_PRESENT_SRC: i32 = 1_000_001_002;
const STAGE_TRANSFER: u32 = 0x1000;
const STAGE_BOTTOM_OF_PIPE: u32 = 0x2000;
const STAGE_ALL_COMMANDS: u32 = 0x1_0000;
const ACCESS_TRANSFER_WRITE: u32 = 0x1000;
const ACCESS_MEMORY_WRITE: u32 = 0x1_0000;
const BUFFER_USAGE_TRANSFER_SRC: u32 = 0x1;
const MEMORY_VISIBLE_COHERENT: u32 = 0x2 | 0x4;
const POOL_RESET_COMMAND_BUFFER: u32 = 0x2;
const ONE_TIME_SUBMIT: u32 = 0x1;
const FENCE_SIGNALED: u32 = 0x1;
const IGNORED: u32 = !0;
/// How long a slot may still be in use before the frame goes without the menu.
const WAIT_NS: u64 = 100_000_000;

struct Fns {
    create_buffer: extern "C" fn(Dev, *const BufferCreateInfo, *const c_void, *mut u64) -> i32,
    destroy_buffer: extern "C" fn(Dev, u64, *const c_void),
    buffer_requirements: extern "C" fn(Dev, u64, *mut MemoryRequirements),
    allocate_memory: extern "C" fn(Dev, *const MemoryAllocateInfo, *const c_void, *mut u64) -> i32,
    free_memory: extern "C" fn(Dev, u64, *const c_void),
    bind_buffer_memory: extern "C" fn(Dev, u64, u64, u64) -> i32,
    map_memory: extern "C" fn(Dev, u64, u64, u64, u32, *mut *mut c_void) -> i32,
    create_command_pool: extern "C" fn(Dev, *const CommandPoolCreateInfo, *const c_void, *mut u64) -> i32,
    destroy_command_pool: extern "C" fn(Dev, u64, *const c_void),
    allocate_command_buffers: extern "C" fn(Dev, *const CommandBufferAllocateInfo, *mut *mut c_void) -> i32,
    begin: extern "C" fn(*mut c_void, *const CommandBufferBeginInfo) -> i32,
    end: extern "C" fn(*mut c_void) -> i32,
    #[allow(clippy::type_complexity)]
    barrier: extern "C" fn(
        *mut c_void,
        u32,
        u32,
        u32,
        u32,
        *const MemoryBarrier,
        u32,
        *const c_void,
        u32,
        *const ImageMemoryBarrier,
    ),
    copy: extern "C" fn(*mut c_void, u64, u64, i32, u32, *const BufferImageCopy),
    submit: extern "C" fn(*mut c_void, u32, *const SubmitInfo, u64) -> i32,
    create_fence: extern "C" fn(Dev, *const PlainCreateInfo, *const c_void, *mut u64) -> i32,
    destroy_fence: extern "C" fn(Dev, u64, *const c_void),
    wait_fences: extern "C" fn(Dev, u32, *const u64, u32, u64) -> i32,
    reset_fences: extern "C" fn(Dev, u32, *const u64) -> i32,
    create_semaphore: extern "C" fn(Dev, *const PlainCreateInfo, *const c_void, *mut u64) -> i32,
    destroy_semaphore: extern "C" fn(Dev, u64, *const c_void),
}

impl Fns {
    fn resolve(d: Dev) -> Result<Fns, String> {
        Ok(Fns {
            create_buffer: device_fn(d, c"vkCreateBuffer")?,
            destroy_buffer: device_fn(d, c"vkDestroyBuffer")?,
            buffer_requirements: device_fn(d, c"vkGetBufferMemoryRequirements")?,
            allocate_memory: device_fn(d, c"vkAllocateMemory")?,
            free_memory: device_fn(d, c"vkFreeMemory")?,
            bind_buffer_memory: device_fn(d, c"vkBindBufferMemory")?,
            map_memory: device_fn(d, c"vkMapMemory")?,
            create_command_pool: device_fn(d, c"vkCreateCommandPool")?,
            destroy_command_pool: device_fn(d, c"vkDestroyCommandPool")?,
            allocate_command_buffers: device_fn(d, c"vkAllocateCommandBuffers")?,
            begin: device_fn(d, c"vkBeginCommandBuffer")?,
            end: device_fn(d, c"vkEndCommandBuffer")?,
            barrier: device_fn(d, c"vkCmdPipelineBarrier")?,
            copy: device_fn(d, c"vkCmdCopyBufferToImage")?,
            submit: device_fn(d, c"vkQueueSubmit")?,
            create_fence: device_fn(d, c"vkCreateFence")?,
            destroy_fence: device_fn(d, c"vkDestroyFence")?,
            wait_fences: device_fn(d, c"vkWaitForFences")?,
            reset_fences: device_fn(d, c"vkResetFences")?,
            create_semaphore: device_fn(d, c"vkCreateSemaphore")?,
            destroy_semaphore: device_fn(d, c"vkDestroySemaphore")?,
        })
    }
}

/// What one swapchain image's copies use. Handles are 0 until made.
#[derive(Default)]
struct Slot {
    swapchain: u64,
    index: u32,
    cmd: usize,
    fence: u64,
    semaphore: u64,
    buffer: u64,
    memory: u64,
    room: u64,
    mapped: usize,
    /// The painted frames the buffer holds.
    versions: Vec<u64>,
}

struct Gpu {
    device: usize,
    family: u32,
    f: Fns,
    memory: PhysicalDeviceMemoryProperties,
    pool: u64,
    slots: Vec<Slot>,
    /// Semaphores of swapchains that are gone: a present may still have
    /// waited on one, so they are kept until the device goes.
    retired: Vec<u64>,
}

static GPU: Mutex<Option<Gpu>> = Mutex::new(None);
/// Set after a failure: the menu is not tried again on this device.
static BROKEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn gpu() -> MutexGuard<'static, Option<Gpu>> {
    GPU.lock().unwrap_or_else(|e| e.into_inner())
}

fn check(rc: i32, what: &str) -> Result<(), String> {
    if rc == 0 {
        Ok(())
    } else {
        Err(format!("{what} failed ({rc})"))
    }
}

/// A painted pixel (`0xRRGGBB`) as the swapchain's format stores it.
pub(super) fn packer(format: i32) -> Option<fn(u32) -> u32> {
    // 8 bits to 10.
    fn ten(v: u32) -> u32 {
        v << 2 | v >> 6
    }
    match format {
        // B8G8R8A8, UNORM and SRGB: the copy writes the stored bytes, which
        // are what is shown for both.
        44 | 50 => Some(|p| 0xff00_0000 | p),
        37 | 43 => Some(|p| 0xff00_0000 | (p & 255) << 16 | (p & 0xff00) | p >> 16 & 255),
        // A2R10G10B10 and A2B10G10R10.
        58 => Some(|p| 3 << 30 | ten(p >> 16 & 255) << 20 | ten(p >> 8 & 255) << 10 | ten(p & 255)),
        64 => Some(|p| 3 << 30 | ten(p & 255) << 20 | ten(p >> 8 & 255) << 10 | ten(p >> 16 & 255)),
        _ => None,
    }
}

impl Gpu {
    fn new(family: u32) -> Result<Gpu, String> {
        let (device, physical) = fc::current_device().ok_or("no Vulkan device")?;
        let dev = device as Dev;
        let f = Fns::resolve(dev)?;
        let props = super::super::vk_layer::host_instance_proc(c"vkGetPhysicalDeviceMemoryProperties");
        if props.is_null() {
            return Err("driver has no vkGetPhysicalDeviceMemoryProperties".into());
        }
        // SAFETY: resolved by the host loader for exactly this name.
        let props: extern "C" fn(*mut c_void, *mut PhysicalDeviceMemoryProperties) = unsafe { std::mem::transmute(props) };
        // SAFETY: a plain C struct of integers, filled in by the driver.
        let mut memory: PhysicalDeviceMemoryProperties = unsafe { std::mem::zeroed() };
        props(physical as *mut c_void, &mut memory);
        let info = CommandPoolCreateInfo {
            s_type: ST_COMMAND_POOL_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: POOL_RESET_COMMAND_BUFFER,
            queue_family_index: family,
        };
        let mut pool = 0;
        check((f.create_command_pool)(dev, &info, std::ptr::null(), &mut pool), "vkCreateCommandPool")?;
        Ok(Gpu { device, family, f, memory, pool, slots: Vec::new(), retired: Vec::new() })
    }

    fn dev(&self) -> Dev {
        self.device as Dev
    }

    /// The slot of an image, made on its first use.
    fn slot(&mut self, swapchain: u64, index: u32) -> Result<usize, String> {
        if let Some(i) = self.slots.iter().position(|s| s.swapchain == swapchain && s.index == index) {
            return Ok(i);
        }
        let none = std::ptr::null();
        let mut s = Slot { swapchain, index, ..Slot::default() };
        let info = CommandBufferAllocateInfo {
            s_type: ST_COMMAND_BUFFER_ALLOCATE_INFO,
            p_next: none,
            command_pool: self.pool,
            level: 0,
            command_buffer_count: 1,
        };
        let mut cmd = std::ptr::null_mut();
        check((self.f.allocate_command_buffers)(self.dev(), &info, &mut cmd), "vkAllocateCommandBuffers")?;
        s.cmd = cmd as usize;
        let fence = PlainCreateInfo { s_type: ST_FENCE_CREATE_INFO, p_next: none, flags: FENCE_SIGNALED };
        check((self.f.create_fence)(self.dev(), &fence, none, &mut s.fence), "vkCreateFence")?;
        let semaphore = PlainCreateInfo { s_type: ST_SEMAPHORE_CREATE_INFO, p_next: none, flags: 0 };
        let rc = (self.f.create_semaphore)(self.dev(), &semaphore, none, &mut s.semaphore);
        // Kept even on failure, so what was made is destroyed with the rest.
        self.slots.push(s);
        check(rc, "vkCreateSemaphore")?;
        Ok(self.slots.len() - 1)
    }

    fn free_buffer(&mut self, i: usize) {
        let s = &mut self.slots[i];
        let (buffer, memory) = (std::mem::take(&mut s.buffer), std::mem::take(&mut s.memory));
        (s.room, s.mapped) = (0, 0);
        s.versions.clear();
        if buffer != 0 {
            (self.f.destroy_buffer)(self.dev(), buffer, std::ptr::null());
        }
        if memory != 0 {
            // Freeing mapped memory unmaps it.
            (self.f.free_memory)(self.dev(), memory, std::ptr::null());
        }
    }

    /// Room for `bytes` in slot `i`, whose last use is finished.
    fn reserve(&mut self, i: usize, bytes: u64) -> Result<(), String> {
        if self.slots[i].room >= bytes {
            return Ok(());
        }
        self.free_buffer(i);
        let none = std::ptr::null();
        let dev = self.dev();
        let info = BufferCreateInfo {
            s_type: ST_BUFFER_CREATE_INFO,
            p_next: none,
            flags: 0,
            size: bytes,
            usage: BUFFER_USAGE_TRANSFER_SRC,
            sharing_mode: 0,
            queue_family_index_count: 0,
            p_queue_family_indices: std::ptr::null(),
        };
        check((self.f.create_buffer)(dev, &info, none, &mut self.slots[i].buffer), "vkCreateBuffer")?;
        let buffer = self.slots[i].buffer;
        let mut need = MemoryRequirements::default();
        (self.f.buffer_requirements)(dev, buffer, &mut need);
        let memory_type_index = (0..self.memory.memory_type_count.min(32))
            .find(|&t| {
                need.memory_type_bits >> t & 1 != 0
                    && self.memory.memory_types[t as usize][0] & MEMORY_VISIBLE_COHERENT == MEMORY_VISIBLE_COHERENT
            })
            .ok_or("no host-visible memory for the menu")?;
        let info =
            MemoryAllocateInfo { s_type: ST_MEMORY_ALLOCATE_INFO, p_next: none, allocation_size: need.size, memory_type_index };
        check((self.f.allocate_memory)(dev, &info, none, &mut self.slots[i].memory), "vkAllocateMemory")?;
        let memory = self.slots[i].memory;
        check((self.f.bind_buffer_memory)(dev, buffer, memory, 0), "vkBindBufferMemory")?;
        let mut at = std::ptr::null_mut();
        check((self.f.map_memory)(dev, memory, 0, !0, 0, &mut at), "vkMapMemory")?;
        self.slots[i].mapped = at as usize;
        self.slots[i].room = bytes;
        Ok(())
    }

    /// Submit the copy of `frame`; the semaphore the present is to wait on.
    fn draw(&mut self, queue: *mut c_void, p: &PresentInfo, t: &fc::Shown, frames: &[Arc<Frame>]) -> Result<Option<u64>, String> {
        let pack = packer(t.format).ok_or_else(|| format!("swapchain format {} is not one the menu can write", t.format))?;
        // The part of each panel that is on the picture, all in one buffer.
        let mut offset = 0;
        let mut regions = Vec::new();
        for frame in frames {
            let (w, h) = (frame.w.min(t.width.saturating_sub(frame.x)), frame.h.min(t.height.saturating_sub(frame.y)));
            if w > 0 && h > 0 {
                regions.push(BufferImageCopy {
                    buffer_offset: offset,
                    buffer_row_length: frame.w,
                    buffer_image_height: 0,
                    image_subresource: ImageSubresourceLayers { aspect_mask: 1, mip_level: 0, base_array_layer: 0, layer_count: 1 },
                    image_offset: [frame.x as i32, frame.y as i32, 0],
                    image_extent: [w, h, 1],
                });
            }
            offset += frame.pixels.len() as u64 * 4;
        }
        if regions.is_empty() {
            return Ok(None);
        }
        let i = self.slot(t.swapchain, t.index)?;
        let none = std::ptr::null();
        let (dev, fence) = (self.dev(), self.slots[i].fence);
        if (self.f.wait_fences)(dev, 1, &fence, 1, WAIT_NS) != 0 {
            return Ok(None);
        }
        self.reserve(i, offset)?;
        let s = &mut self.slots[i];
        if !s.versions.iter().eq(frames.iter().map(|f| &f.version)) {
            // SAFETY: mapped for `room` bytes, at least the frames', and the
            // fence says the GPU has finished reading it.
            let out = unsafe { std::slice::from_raw_parts_mut(s.mapped as *mut u32, offset as usize / 4) };
            for (o, &px) in out.iter_mut().zip(frames.iter().flat_map(|f| &f.pixels)) {
                *o = pack(px);
            }
            s.versions = frames.iter().map(|f| f.version).collect();
        }
        let (cmd, buffer, semaphore) = (s.cmd as *mut c_void, s.buffer, s.semaphore);
        let begin = CommandBufferBeginInfo {
            s_type: ST_COMMAND_BUFFER_BEGIN_INFO,
            p_next: none,
            flags: ONE_TIME_SUBMIT,
            p_inheritance_info: none,
        };
        check((self.f.begin)(cmd, &begin), "vkBeginCommandBuffer")?;
        let waits = if p.p_wait_semaphores.is_null() { 0 } else { p.wait_semaphore_count };
        let (src_stage, src_access) =
            if waits > 0 { (STAGE_TRANSFER, 0) } else { (STAGE_ALL_COMMANDS, ACCESS_MEMORY_WRITE) };
        let turn = |old, new, src, dst| ImageMemoryBarrier {
            s_type: ST_IMAGE_MEMORY_BARRIER,
            p_next: none,
            src_access_mask: src,
            dst_access_mask: dst,
            old_layout: old,
            new_layout: new,
            src_queue_family_index: IGNORED,
            dst_queue_family_index: IGNORED,
            image: t.image,
            subresource_range: ImageSubresourceRange {
                aspect_mask: 1,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            },
        };
        let to = turn(LAYOUT_PRESENT_SRC, LAYOUT_TRANSFER_DST, src_access, ACCESS_TRANSFER_WRITE);
        (self.f.barrier)(cmd, src_stage, STAGE_TRANSFER, 0, 0, none.cast(), 0, none, 1, &to);
        (self.f.copy)(cmd, buffer, t.image, LAYOUT_TRANSFER_DST, regions.len() as u32, regions.as_ptr());
        let back = turn(LAYOUT_TRANSFER_DST, LAYOUT_PRESENT_SRC, ACCESS_TRANSFER_WRITE, 0);
        (self.f.barrier)(cmd, STAGE_TRANSFER, STAGE_BOTTOM_OF_PIPE, 0, 0, none.cast(), 0, none, 1, &back);
        check((self.f.end)(cmd), "vkEndCommandBuffer")?;
        let stages = vec![STAGE_TRANSFER; waits as usize];
        let submit = SubmitInfo {
            s_type: ST_SUBMIT_INFO,
            p_next: none,
            wait_semaphore_count: waits,
            p_wait_semaphores: p.p_wait_semaphores,
            p_wait_dst_stage_mask: stages.as_ptr(),
            command_buffer_count: 1,
            p_command_buffers: &cmd,
            signal_semaphore_count: 1,
            p_signal_semaphores: &semaphore,
        };
        check((self.f.reset_fences)(dev, 1, &fence), "vkResetFences")?;
        // Inside the engine's own present, which owns the queue here.
        check((self.f.submit)(queue, 1, &submit, fence), "vkQueueSubmit")?;
        Ok(Some(semaphore))
    }

    fn drop_slots(&mut self, which: impl Fn(&Slot) -> bool) {
        let mut i = 0;
        while i < self.slots.len() {
            if !which(&self.slots[i]) {
                i += 1;
                continue;
            }
            let fence = self.slots[i].fence;
            if fence != 0 {
                (self.f.wait_fences)(self.dev(), 1, &fence, 1, 1_000_000_000);
                (self.f.destroy_fence)(self.dev(), fence, std::ptr::null());
            }
            self.free_buffer(i);
            // Its command buffer goes with the pool.
            let s = self.slots.swap_remove(i);
            if s.semaphore != 0 {
                self.retired.push(s.semaphore);
            }
        }
    }
}

/// `vkQueuePresentKHR` while the menu is open.
pub(crate) fn present(queue: *mut c_void, info: *const c_void, forward: impl FnOnce(*const c_void) -> i32) -> i32 {
    use std::sync::atomic::Ordering::Relaxed;
    let frames = super::frames();
    if frames.is_empty() || info.is_null() || BROKEN.load(Relaxed) {
        return forward(info);
    }
    // SAFETY: the engine's own `VkPresentInfoKHR`; its structure is not written.
    let mut copy: PresentInfo = unsafe { std::ptr::read_unaligned(info as *const PresentInfo) };
    let (Some(shown), Some(family)) = (fc::shown(&copy), fc::queue_family(queue as usize)) else {
        return forward(info);
    };
    let drawn = (|| {
        let mut slot = gpu();
        if slot.is_none() {
            *slot = Some(Gpu::new(family)?);
        }
        let g = slot.as_mut().expect("made above");
        if g.family != family {
            return Err(format!("the present moved from queue family {} to {family}", g.family));
        }
        g.draw(queue, &copy, &shown, &frames)
    })();
    match drawn {
        Ok(Some(semaphore)) => {
            copy.wait_semaphore_count = 1;
            copy.p_wait_semaphores = &semaphore;
            forward(&copy as *const PresentInfo as *const c_void)
        }
        Ok(None) => forward(info),
        Err(why) => {
            BROKEN.store(true, Relaxed);
            println!("[android] menu: cannot be drawn: {why}");
            super::close();
            forward(info)
        }
    }
}

pub(crate) fn swapchain_destroying(swapchain: u64) {
    if let Some(g) = gpu().as_mut() {
        g.drop_slots(|s| s.swapchain == swapchain);
    }
}

pub(crate) fn device_destroying(device: *mut c_void) {
    let mut slot = gpu();
    if slot.as_ref().is_some_and(|g| g.device == device as usize) {
        let mut g = slot.take().expect("checked");
        g.drop_slots(|_| true);
        for s in std::mem::take(&mut g.retired) {
            (g.f.destroy_semaphore)(g.dev(), s, std::ptr::null());
        }
        (g.f.destroy_command_pool)(g.dev(), g.pool, std::ptr::null());
        BROKEN.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}
