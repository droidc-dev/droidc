//! The little of Vulkan the runtime needs, on the app's own instance, device and queue: images for
//! the app to draw into, copied to memory the CPU reads when the app releases them. It asks for no
//! extension and shares nothing with another process, so any driver will do, Mesa's Venus over a
//! socket and its software one included.
//!
//! OpenXR lets a runtime use the app's queue while the app acquires and releases images, which is
//! when this does, and has the app hand images over and back in the colour-attachment layout.

use crate::graphics::{Graphics, Spec};
use ash::vk::{self, Handle};
use openxr_sys as xr;
use std::collections::HashMap;
use std::ffi::c_char;
use std::sync::Mutex;

/// `vkGetInstanceProcAddr`, as OpenXR passes it.
pub type Loader = xr::platform::VkGetInstanceProcAddr;

/// The formats a swapchain can have, the one to prefer first.
const FORMATS: [i64; 4] = [
    vk::Format::R8G8B8A8_SRGB.as_raw() as i64,
    vk::Format::B8G8R8A8_SRGB.as_raw() as i64,
    vk::Format::R8G8B8A8_UNORM.as_raw() as i64,
    vk::Format::B8G8R8A8_UNORM.as_raw() as i64,
];

/// How long the GPU has to finish what the app drew.
const READ_WAIT_NS: u64 = 2_000_000_000;

/// The system's own Vulkan loader, for an app that didn't say which it uses.
pub fn system_loader() -> Option<Loader> {
    unsafe {
        let lib = libc::dlopen(
            c"libvulkan.so.1".as_ptr(),
            libc::RTLD_NOW | libc::RTLD_LOCAL,
        );
        if lib.is_null() {
            return None;
        }
        let found = libc::dlsym(lib, c"vkGetInstanceProcAddr".as_ptr());
        // A function pointer and a data pointer are the same size on every target this is built for.
        (!found.is_null()).then(|| std::mem::transmute::<*mut libc::c_void, Loader>(found))
    }
}

fn statics(loader: Loader) -> ash::StaticFn {
    // The same function: OpenXR's binding calls the instance a pointer and ash a number of that size.
    let get_instance_proc_addr = unsafe {
        std::mem::transmute::<
            Loader,
            unsafe extern "system" fn(vk::Instance, *const c_char) -> vk::PFN_vkVoidFunction,
        >(loader)
    };
    ash::StaticFn {
        get_instance_proc_addr,
    }
}

unsafe fn instance_of(loader: Loader, instance: xr::platform::VkInstance) -> ash::Instance {
    ash::Instance::load(
        &statics(loader),
        vk::Instance::from_raw(instance as usize as u64),
    )
}

/// `vkCreateInstance` with the app's own request: the runtime needs nothing added to it.
///
/// # Safety
/// The pointers are the app's, as `xrCreateVulkanInstanceKHR` has them.
pub unsafe fn create_instance(
    loader: Loader,
    info: *const xr::platform::VkInstanceCreateInfo,
    allocator: *const xr::platform::VkAllocationCallbacks,
    out: *mut xr::platform::VkInstance,
) -> Option<i32> {
    let create = loader(std::ptr::null(), c"vkCreateInstance".as_ptr())?;
    let create =
        std::mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkCreateInstance>(create);
    Some(create(info.cast(), allocator.cast(), out.cast::<vk::Instance>()).as_raw())
}

/// `vkCreateDevice` with the app's own request.
///
/// # Safety
/// The pointers are the app's, as `xrCreateVulkanDeviceKHR` has them, and `instance` made `physical`.
pub unsafe fn create_device(
    loader: Loader,
    instance: xr::platform::VkInstance,
    physical: xr::platform::VkPhysicalDevice,
    info: *const xr::platform::VkDeviceCreateInfo,
    allocator: *const xr::platform::VkAllocationCallbacks,
    out: *mut xr::platform::VkDevice,
) -> Option<i32> {
    let create = loader(instance, c"vkCreateDevice".as_ptr())?;
    let create = std::mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkCreateDevice>(create);
    Some(
        create(
            vk::PhysicalDevice::from_raw(physical as usize as u64),
            info.cast(),
            allocator.cast(),
            out.cast::<vk::Device>(),
        )
        .as_raw(),
    )
}

/// The GPU to draw with: the first real one, else whatever there is.
///
/// # Safety
/// `instance` is a live instance of `loader`'s.
pub unsafe fn graphics_device(
    loader: Loader,
    instance: xr::platform::VkInstance,
) -> Option<xr::platform::VkPhysicalDevice> {
    if instance.is_null() {
        return None;
    }
    let instance = instance_of(loader, instance);
    let all = instance.enumerate_physical_devices().ok()?;
    let real = |d: &&vk::PhysicalDevice| {
        instance.get_physical_device_properties(**d).device_type != vk::PhysicalDeviceType::CPU
    };
    let chosen = all.iter().find(real).or(all.first())?;
    Some(chosen.as_raw() as usize as xr::platform::VkPhysicalDevice)
}

/// Memory the CPU reads the pixels from, mapped for as long as it exists.
struct Staging {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    at: *const u8,
    size: u64,
    coherent: bool,
}

struct Image {
    memory: vk::DeviceMemory,
    /// The app has not had it yet, so it is in no layout.
    fresh: bool,
}

struct State {
    images: HashMap<u64, Image>,
    staging: Option<Staging>,
    /// The GPU didn't finish in time, or was lost: the command buffer can't be used again.
    dead: bool,
}

// The mapping belongs to this struct alone.
unsafe impl Send for State {}

pub struct Vulkan {
    instance: ash::Instance,
    physical: vk::PhysicalDevice,
    device: ash::Device,
    queue: vk::Queue,
    pool: vk::CommandPool,
    commands: vk::CommandBuffer,
    fence: vk::Fence,
    memory: vk::PhysicalDeviceMemoryProperties,
    state: Mutex<State>,
}

impl Vulkan {
    /// The app's Vulkan, from what it gave `xrCreateSession`.
    ///
    /// # Safety
    /// The binding's handles are live and were made through `loader`.
    pub unsafe fn new(loader: Loader, binding: &xr::GraphicsBindingVulkanKHR) -> Option<Vulkan> {
        if binding.instance.is_null()
            || binding.physical_device.is_null()
            || binding.device.is_null()
        {
            return None;
        }
        let instance = instance_of(loader, binding.instance);
        let physical = vk::PhysicalDevice::from_raw(binding.physical_device as usize as u64);
        let device = ash::Device::load(
            instance.fp_v1_0(),
            vk::Device::from_raw(binding.device as usize as u64),
        );
        let family = binding.queue_family_index;
        let families = instance.get_physical_device_queue_family_properties(physical);
        if family as usize >= families.len() {
            return None;
        }
        let queue = device.get_device_queue(family, binding.queue_index);
        let pool = device
            .create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
            .ok()?;
        let made = device
            .allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
            .and_then(|c| {
                Ok((
                    c[0],
                    device.create_fence(&vk::FenceCreateInfo::default(), None)?,
                ))
            });
        let Ok((commands, fence)) = made else {
            device.destroy_command_pool(pool, None);
            return None;
        };
        let memory = instance.get_physical_device_memory_properties(physical);
        Some(Vulkan {
            instance,
            physical,
            device,
            queue,
            pool,
            commands,
            fence,
            memory,
            state: Mutex::new(State {
                images: HashMap::new(),
                staging: None,
                dead: false,
            }),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The first kind of memory `allowed` has that is all of `want`.
    fn memory_type(&self, allowed: u32, want: vk::MemoryPropertyFlags) -> Option<u32> {
        (0..self.memory.memory_type_count).find(|i| {
            allowed & (1 << i) != 0
                && self.memory.memory_types[*i as usize]
                    .property_flags
                    .contains(want)
        })
    }

    /// Memory of the first of `wants` there is, for something that needs `needs`.
    unsafe fn allocate(
        &self,
        needs: vk::MemoryRequirements,
        wants: &[vk::MemoryPropertyFlags],
    ) -> Option<(vk::DeviceMemory, vk::MemoryPropertyFlags)> {
        let kind = wants
            .iter()
            .find_map(|w| self.memory_type(needs.memory_type_bits, *w))?;
        let info = vk::MemoryAllocateInfo::default()
            .allocation_size(needs.size)
            .memory_type_index(kind);
        let memory = self.device.allocate_memory(&info, None).ok()?;
        Some((
            memory,
            self.memory.memory_types[kind as usize].property_flags,
        ))
    }

    /// Runs what `record` writes on the app's queue, and waits for it.
    unsafe fn run(&self, state: &mut State, record: impl FnOnce(vk::CommandBuffer)) -> bool {
        if state.dead {
            return false;
        }
        let d = &self.device;
        let begin = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        if d.begin_command_buffer(self.commands, &begin).is_err() {
            return false;
        }
        record(self.commands);
        if d.end_command_buffer(self.commands).is_err() {
            return false;
        }
        let buffers = [self.commands];
        let submit = [vk::SubmitInfo::default().command_buffers(&buffers)];
        if d.queue_submit(self.queue, &submit, self.fence).is_err() {
            return false;
        }
        let done = d.wait_for_fences(&[self.fence], true, READ_WAIT_NS).is_ok()
            && d.reset_fences(&[self.fence]).is_ok();
        state.dead = !done;
        done
    }

    unsafe fn staging(&self, size: u64) -> Option<Staging> {
        let info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(vk::BufferUsageFlags::TRANSFER_DST);
        let buffer = self.device.create_buffer(&info, None).ok()?;
        let needs = self.device.get_buffer_memory_requirements(buffer);
        let visible = vk::MemoryPropertyFlags::HOST_VISIBLE;
        let (cached, coherent) = (
            vk::MemoryPropertyFlags::HOST_CACHED,
            vk::MemoryPropertyFlags::HOST_COHERENT,
        );
        // Reading uncached memory is many times slower, so cached comes first.
        let wants = [
            visible | cached | coherent,
            visible | cached,
            visible | coherent,
        ];
        let Some((memory, flags)) = self.allocate(needs, &wants) else {
            self.device.destroy_buffer(buffer, None);
            return None;
        };
        let at = self
            .device
            .bind_buffer_memory(buffer, memory, 0)
            .and_then(|()| {
                self.device
                    .map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
            });
        match at {
            Ok(at) => Some(Staging {
                buffer,
                memory,
                at: at.cast(),
                size,
                coherent: flags.contains(coherent),
            }),
            Err(_) => {
                self.device.destroy_buffer(buffer, None);
                self.device.free_memory(memory, None);
                None
            }
        }
    }

    unsafe fn drop_staging(&self, s: Staging) {
        self.device.destroy_buffer(s.buffer, None);
        // Freeing mapped memory unmaps it.
        self.device.free_memory(s.memory, None);
    }
}

/// Every layer of a colour image.
fn whole() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: vk::REMAINING_ARRAY_LAYERS,
    }
}

/// An image's move from one layout to another, on the queue it is already on.
fn moved(
    image: vk::Image,
    from: (vk::ImageLayout, vk::AccessFlags),
    to: (vk::ImageLayout, vk::AccessFlags),
) -> vk::ImageMemoryBarrier<'static> {
    vk::ImageMemoryBarrier::default()
        .image(image)
        .old_layout(from.0)
        .src_access_mask(from.1)
        .new_layout(to.0)
        .dst_access_mask(to.1)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .subresource_range(whole())
}

/// How the app has the image, before and after the runtime does.
const APPS: (vk::ImageLayout, vk::AccessFlags) = (
    vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
    vk::AccessFlags::from_raw(
        vk::AccessFlags::COLOR_ATTACHMENT_READ.as_raw()
            | vk::AccessFlags::COLOR_ATTACHMENT_WRITE.as_raw(),
    ),
);

/// An app's `XrSwapchainUsageFlags` as Vulkan's, and what the runtime needs for itself.
fn usage(xr_usage: u64) -> vk::ImageUsageFlags {
    use vk::ImageUsageFlags as V;
    use xr::SwapchainUsageFlags as X;
    let map = [
        (X::COLOR_ATTACHMENT, V::COLOR_ATTACHMENT),
        (X::UNORDERED_ACCESS, V::STORAGE),
        (X::TRANSFER_DST, V::TRANSFER_DST),
        (X::SAMPLED, V::SAMPLED),
        (X::INPUT_ATTACHMENT, V::INPUT_ATTACHMENT),
    ];
    map.iter()
        .filter(|(x, _)| xr_usage & x.into_raw() != 0)
        // Images change hands as colour attachments, so each has to be able to be one.
        .fold(V::COLOR_ATTACHMENT | V::TRANSFER_SRC, |all, (_, v)| {
            all | *v
        })
}

/// Swaps red and blue in every pixel.
fn swap_red_and_blue(pixels: &mut [u8]) {
    for p in pixels.chunks_mut(4) {
        p.swap(0, 2);
    }
}

impl Graphics for Vulkan {
    fn formats(&self) -> &'static [i64] {
        &FORMATS
    }

    fn max_layers(&self) -> u32 {
        2
    }

    fn top_first(&self) -> bool {
        true
    }

    fn create(&self, spec: &Spec) -> u64 {
        let format = vk::Format::from_raw(spec.format as i32);
        let mutable = spec.usage & xr::SwapchainUsageFlags::MUTABLE_FORMAT.into_raw() != 0;
        let flags = if mutable {
            vk::ImageCreateFlags::MUTABLE_FORMAT
        } else {
            vk::ImageCreateFlags::empty()
        };
        let usage = usage(spec.usage);
        unsafe {
            // What the driver can't do has to be asked about: creating it anyway is no error it must report.
            let limits = self.instance.get_physical_device_image_format_properties(
                self.physical,
                format,
                vk::ImageType::TYPE_2D,
                vk::ImageTiling::OPTIMAL,
                usage,
                flags,
            );
            let fits = limits.is_ok_and(|l| {
                l.max_extent.width >= spec.width
                    && l.max_extent.height >= spec.height
                    && l.max_array_layers >= spec.layers
            });
            if !fits {
                return 0;
            }
            let info = vk::ImageCreateInfo::default()
                .flags(flags)
                .image_type(vk::ImageType::TYPE_2D)
                .format(format)
                .extent(vk::Extent3D {
                    width: spec.width,
                    height: spec.height,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(spec.layers)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(usage);
            let Ok(image) = self.device.create_image(&info, None) else {
                return 0;
            };
            let needs = self.device.get_image_memory_requirements(image);
            let wants = [
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
                vk::MemoryPropertyFlags::empty(),
            ];
            let Some((memory, _)) = self.allocate(needs, &wants) else {
                self.device.destroy_image(image, None);
                return 0;
            };
            if self.device.bind_image_memory(image, memory, 0).is_err() {
                self.device.destroy_image(image, None);
                self.device.free_memory(memory, None);
                return 0;
            }
            self.state().images.insert(
                image.as_raw(),
                Image {
                    memory,
                    fresh: true,
                },
            );
            image.as_raw()
        }
    }

    fn delete(&self, image: u64) {
        if let Some(i) = self.state().images.remove(&image) {
            unsafe {
                self.device.destroy_image(vk::Image::from_raw(image), None);
                self.device.free_memory(i.memory, None);
            }
        }
    }

    fn acquire(&self, image: u64) -> bool {
        let mut state = self.state();
        match state.images.get(&image) {
            None => return false,
            Some(i) if !i.fresh => return true,
            Some(_) => {}
        }
        let ready = unsafe {
            self.run(&mut state, |c| {
                let nothing = (vk::ImageLayout::UNDEFINED, vk::AccessFlags::empty());
                self.device.cmd_pipeline_barrier(
                    c,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[moved(vk::Image::from_raw(image), nothing, APPS)],
                );
            })
        };
        if let Some(i) = state.images.get_mut(&image) {
            i.fresh = !ready;
        }
        ready
    }

    fn read(&self, image: u64, spec: &Spec, into: &mut [u8]) -> bool {
        let size = spec.bytes();
        let mut state = self.state();
        if into.len() < size || state.images.get(&image).is_none_or(|i| i.fresh) {
            return false;
        }
        unsafe {
            if state.staging.as_ref().is_none_or(|s| s.size < size as u64) {
                // Nothing the GPU still has: every use of it was waited for, or this is `dead`.
                if state.dead {
                    return false;
                }
                if let Some(old) = state.staging.take() {
                    self.drop_staging(old);
                }
                state.staging = self.staging(size as u64);
            }
            let Some((buffer, memory, at, coherent)) = state
                .staging
                .as_ref()
                .map(|s| (s.buffer, s.memory, s.at, s.coherent))
            else {
                return false;
            };
            let image = vk::Image::from_raw(image);
            let copied = self.run(&mut state, |c| {
                let reading = (
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    vk::AccessFlags::TRANSFER_READ,
                );
                let none = vk::DependencyFlags::empty();
                // After everything the app submitted, whatever stage it drew in.
                let all = vk::PipelineStageFlags::ALL_COMMANDS;
                let from_app = (APPS.0, vk::AccessFlags::MEMORY_WRITE);
                self.device.cmd_pipeline_barrier(
                    c,
                    all,
                    vk::PipelineStageFlags::TRANSFER,
                    none,
                    &[],
                    &[],
                    &[moved(image, from_app, reading)],
                );
                let region = vk::BufferImageCopy {
                    image_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: spec.layers,
                    },
                    image_extent: vk::Extent3D {
                        width: spec.width,
                        height: spec.height,
                        depth: 1,
                    },
                    ..Default::default()
                };
                self.device
                    .cmd_copy_image_to_buffer(c, image, reading.0, buffer, &[region]);
                let written = vk::BufferMemoryBarrier::default()
                    .buffer(buffer)
                    .size(vk::WHOLE_SIZE)
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::HOST_READ)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED);
                self.device.cmd_pipeline_barrier(
                    c,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::HOST | vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    none,
                    &[],
                    &[written],
                    &[moved(image, reading, APPS)],
                );
            });
            if !copied {
                return false;
            }
            if !coherent {
                let range = vk::MappedMemoryRange::default()
                    .memory(memory)
                    .size(vk::WHOLE_SIZE);
                if self
                    .device
                    .invalidate_mapped_memory_ranges(&[range])
                    .is_err()
                {
                    return false;
                }
            }
            into[..size].copy_from_slice(std::slice::from_raw_parts(at, size));
        }
        let format = vk::Format::from_raw(spec.format as i32);
        if format == vk::Format::B8G8R8A8_SRGB || format == vk::Format::B8G8R8A8_UNORM {
            swap_red_and_blue(&mut into[..size]);
        }
        true
    }
}

impl Drop for Vulkan {
    /// Only what this made: the device and the instance are the app's, and still there, as OpenXR has it.
    fn drop(&mut self) {
        let mut state = std::mem::replace(
            &mut *self.state(),
            State {
                images: HashMap::new(),
                staging: None,
                dead: true,
            },
        );
        unsafe {
            if state.dead {
                // Something may still run that uses all of this.
                let _ = self.device.device_wait_idle();
            }
            if let Some(s) = state.staging.take() {
                self.drop_staging(s);
            }
            for (image, i) in state.images {
                self.device.destroy_image(vk::Image::from_raw(image), None);
                self.device.free_memory(i.memory, None);
            }
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.pool, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_image_can_always_be_drawn_to_and_copied_from() {
        use vk::ImageUsageFlags as V;
        assert!(usage(0) == V::COLOR_ATTACHMENT | V::TRANSFER_SRC);
        let asked = xr::SwapchainUsageFlags::SAMPLED | xr::SwapchainUsageFlags::TRANSFER_DST;
        assert!(
            usage(asked.into_raw())
                == V::COLOR_ATTACHMENT | V::TRANSFER_SRC | V::SAMPLED | V::TRANSFER_DST
        );
    }

    #[test]
    fn blue_first_pixels_become_red_first() {
        let mut p = [1, 2, 3, 4, 5, 6, 7, 8];
        swap_red_and_blue(&mut p);
        assert_eq!(p, [3, 2, 1, 4, 7, 6, 5, 8]);
    }
}
