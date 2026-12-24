//! A Vulkan app under the runtime, on whatever Vulkan driver this machine has (Mesa's lavapipe
//! will do). Without one there is nothing to run it on and the test says so and passes, unless
//! `DROIDC_VULKAN_TESTS` is set, as in CI, where a driver is installed for it.

use ash::vk::{self, Handle};
use openxr_sys as xr;
use std::ffi::c_char;
use xr::Result as R;
use xrshim::proto::{self, Frame, Msg, Pose, System, Target};

mod common;
use common::*;

const W: u32 = 4;
const H: u32 = 2;

/// The pixel the app puts at `(x, y from the top)` for `eye`, red first.
fn pixel(eye: u32, x: u32, y: u32) -> [u8; 4] {
    [10 + eye as u8, 20 + x as u8, 30 + y as u8, 255]
}

/// The app's own Vulkan: enough to put known pixels into an image.
struct App {
    device: ash::Device,
    queue: vk::Queue,
    pool: vk::CommandPool,
    memory: vk::PhysicalDeviceMemoryProperties,
}

impl App {
    /// Draws into both layers of `image`, handed over and given back as a colour attachment. The
    /// app doesn't wait for the GPU: that is the runtime's business.
    unsafe fn draw(&self, image: vk::Image) -> (vk::Buffer, vk::DeviceMemory) {
        let d = &self.device;
        let bytes: Vec<u8> = (0..2)
            .flat_map(|eye| (0..H).flat_map(move |y| (0..W).map(move |x| pixel(eye, x, y))))
            // The image is blue first.
            .flat_map(|[r, g, b, a]| [b, g, r, a])
            .collect();
        let buffer = d
            .create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(bytes.len() as u64)
                    .usage(vk::BufferUsageFlags::TRANSFER_SRC),
                None,
            )
            .unwrap();
        let needs = d.get_buffer_memory_requirements(buffer);
        let want = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let kind = (0..self.memory.memory_type_count)
            .find(|i| {
                needs.memory_type_bits & (1 << i) != 0
                    && self.memory.memory_types[*i as usize]
                        .property_flags
                        .contains(want)
            })
            .unwrap();
        let memory = d
            .allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(needs.size)
                    .memory_type_index(kind),
                None,
            )
            .unwrap();
        d.bind_buffer_memory(buffer, memory, 0).unwrap();
        let at = d
            .map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
            .unwrap();
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), at.cast::<u8>(), bytes.len());
        let c = d
            .allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.pool)
                    .command_buffer_count(1),
            )
            .unwrap()[0];
        d.begin_command_buffer(c, &vk::CommandBufferBeginInfo::default())
            .unwrap();
        let to = |old, new, from, into| {
            let barrier = vk::ImageMemoryBarrier::default()
                .image(image)
                .old_layout(old)
                .new_layout(new)
                .src_access_mask(from)
                .dst_access_mask(into)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 2,
                });
            let all = vk::PipelineStageFlags::ALL_COMMANDS;
            let none = vk::DependencyFlags::empty();
            d.cmd_pipeline_barrier(c, all, all, none, &[], &[], &[barrier]);
        };
        let (attachment, writable) = (
            vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
        );
        let written = vk::AccessFlags::TRANSFER_WRITE;
        to(attachment, writable, vk::AccessFlags::empty(), written);
        let region = vk::BufferImageCopy {
            image_subresource: vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 2,
            },
            image_extent: vk::Extent3D {
                width: W,
                height: H,
                depth: 1,
            },
            ..Default::default()
        };
        d.cmd_copy_buffer_to_image(c, buffer, image, writable, &[region]);
        to(writable, attachment, written, vk::AccessFlags::empty());
        d.end_command_buffer(c).unwrap();
        let buffers = [c];
        let submit = [vk::SubmitInfo::default().command_buffers(&buffers)];
        d.queue_submit(self.queue, &submit, vk::Fence::null())
            .unwrap();
        (buffer, memory)
    }
}

unsafe fn negotiate() -> Api {
    let mut loader: xr::NegotiateLoaderInfo = std::mem::zeroed();
    loader.struct_type = xr::LoaderInterfaceStructs::OADER_INFO;
    loader.struct_version = 1;
    loader.struct_size = std::mem::size_of::<xr::NegotiateLoaderInfo>();
    (loader.min_interface_version, loader.max_interface_version) = (1, 1);
    loader.min_api_version = xr::Version::new(1, 0, 0);
    loader.max_api_version = xr::Version::new(1, 0, 0xfff);
    let mut request: xr::NegotiateRuntimeRequest = std::mem::zeroed();
    request.struct_type = xr::LoaderInterfaceStructs::UNTIME_REQUEST;
    request.struct_version = 1;
    request.struct_size = std::mem::size_of::<xr::NegotiateRuntimeRequest>();
    assert_eq!(
        xrshim::ffi::xrNegotiateLoaderRuntimeInterface(&loader, &mut request),
        R::SUCCESS
    );
    Api(request.get_instance_proc_addr.unwrap())
}

/// Whether there is a driver to run this on.
unsafe fn a_driver() -> Option<xrshim::vk::Loader> {
    let loader = xrshim::vk::system_loader()?;
    let mut instance = std::ptr::null();
    let info = vk::InstanceCreateInfo::default();
    let made = xrshim::vk::create_instance(
        loader,
        (&info as *const vk::InstanceCreateInfo).cast(),
        std::ptr::null(),
        &mut instance,
    )?;
    let found = made == 0 && xrshim::vk::graphics_device(loader, instance).is_some();
    if made == 0 {
        let destroy = loader(instance, c"vkDestroyInstance".as_ptr())?;
        let destroy =
            std::mem::transmute::<unsafe extern "system" fn(), vk::PFN_vkDestroyInstance>(destroy);
        destroy(
            vk::Instance::from_raw(instance as usize as u64),
            std::ptr::null(),
        );
    }
    found.then_some(loader)
}

#[test]
fn a_vulkan_app_s_two_layers_reach_the_host_the_right_way_up() {
    unsafe {
        let Some(loader) = a_driver() else {
            assert!(
                std::env::var_os("DROIDC_VULKAN_TESTS").is_none(),
                "DROIDC_VULKAN_TESTS is set, and there is no Vulkan driver"
            );
            eprintln!("skipped: no Vulkan driver here");
            return;
        };
        let api = negotiate();
        let name = format!("xrshim-vulkan-{}", std::process::id());
        let listener = listen(&name);
        std::env::set_var("DROIDC_XR_SOCKET", &name);
        std::env::set_var("DROIDC_XR_UID", libc::getuid().to_string());

        let inst = instance(&api, &["XR_KHR_vulkan_enable", "XR_KHR_vulkan_enable2"]).unwrap();
        let mut host = Host(listener.accept().unwrap().0);
        let Msg::Hello(hello) = host.recv() else {
            panic!()
        };
        assert_eq!(hello.flags, proto::VULKAN);
        host.send(Msg::System(System {
            ok: true,
            reason: String::new(),
            width: W,
            height: H,
        }));
        let get_system: xr::pfn::GetSystem = api.get("xrGetSystem");
        let mut sys_info: xr::SystemGetInfo = std::mem::zeroed();
        sys_info.form_factor = xr::FormFactor::HEAD_MOUNTED_DISPLAY;
        let mut system = xr::SystemId::NULL;
        assert_eq!(get_system(inst, &sys_info, &mut system), R::SUCCESS);

        // The older extension's questions: no extension of Vulkan's is needed.
        for f in [
            "xrGetVulkanInstanceExtensionsKHR",
            "xrGetVulkanDeviceExtensionsKHR",
        ] {
            let ask: xr::pfn::GetVulkanInstanceExtensionsKHR = api.get(f);
            let (mut n, mut text) = (0, [1 as c_char; 4]);
            assert_eq!(ask(inst, system, 4, &mut n, text.as_mut_ptr()), R::SUCCESS);
            assert_eq!((n, text[0]), (1, 0));
        }
        let requirements: xr::pfn::GetVulkanGraphicsRequirementsKHR =
            api.get("xrGetVulkanGraphicsRequirements2KHR");
        let mut needs: xr::GraphicsRequirementsVulkanKHR = std::mem::zeroed();
        assert_eq!(requirements(inst, system, &mut needs), R::SUCCESS);
        assert_eq!(needs.min_api_version_supported, xr::Version::new(1, 0, 0));

        // The app makes its instance and device through the runtime.
        let create_vk: xr::pfn::CreateVulkanInstanceKHR = api.get("xrCreateVulkanInstanceKHR");
        let mut vi_info: xr::VulkanInstanceCreateInfoKHR = std::mem::zeroed();
        let (mut vk_instance, mut result) = (std::ptr::null(), -1);
        vi_info.system_id = system;
        assert_eq!(
            create_vk(inst, &vi_info, &mut vk_instance, &mut result),
            R::ERROR_VALIDATION_FAILURE
        );
        vi_info.pfn_get_instance_proc_addr = Some(loader);
        let info = vk::InstanceCreateInfo::default();
        vi_info.vulkan_create_info = (&info as *const vk::InstanceCreateInfo).cast();
        assert_eq!(
            create_vk(inst, &vi_info, &mut vk_instance, &mut result),
            R::SUCCESS
        );
        assert_eq!(result, 0);
        let pick: xr::pfn::GetVulkanGraphicsDevice2KHR = api.get("xrGetVulkanGraphicsDevice2KHR");
        let mut g_info: xr::VulkanGraphicsDeviceGetInfoKHR = std::mem::zeroed();
        g_info.system_id = system;
        let mut physical = std::ptr::null();
        assert_eq!(
            pick(inst, &g_info, &mut physical),
            R::ERROR_VALIDATION_FAILURE
        );
        g_info.vulkan_instance = vk_instance;
        assert_eq!(pick(inst, &g_info, &mut physical), R::SUCCESS);
        let create_device: xr::pfn::CreateVulkanDeviceKHR = api.get("xrCreateVulkanDeviceKHR");
        let priorities = [1.0];
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(0)
            .queue_priorities(&priorities)];
        let info = vk::DeviceCreateInfo::default().queue_create_infos(&queues);
        let mut vd_info: xr::VulkanDeviceCreateInfoKHR = std::mem::zeroed();
        vd_info.system_id = system;
        vd_info.pfn_get_instance_proc_addr = Some(loader);
        vd_info.vulkan_physical_device = physical;
        vd_info.vulkan_create_info = (&info as *const vk::DeviceCreateInfo).cast();
        let mut vk_device = std::ptr::null();
        assert_eq!(
            create_device(inst, &vd_info, &mut vk_device, &mut result),
            R::SUCCESS
        );
        assert_eq!(result, 0);

        let statics = ash::StaticFn {
            get_instance_proc_addr: std::mem::transmute::<
                xrshim::vk::Loader,
                vk::PFN_vkGetInstanceProcAddr,
            >(loader),
        };
        let vulkan = ash::Instance::load(
            &statics,
            vk::Instance::from_raw(vk_instance as usize as u64),
        );
        let device = ash::Device::load(
            vulkan.fp_v1_0(),
            vk::Device::from_raw(vk_device as usize as u64),
        );
        let app = App {
            queue: device.get_device_queue(0, 0),
            pool: device
                .create_command_pool(&vk::CommandPoolCreateInfo::default(), None)
                .unwrap(),
            memory: vulkan.get_physical_device_memory_properties(vk::PhysicalDevice::from_raw(
                physical as usize as u64,
            )),
            device,
        };

        // A binding without a device is no binding.
        let create_session: xr::pfn::CreateSession = api.get("xrCreateSession");
        let mut binding: xr::GraphicsBindingVulkanKHR = std::mem::zeroed();
        binding.ty = xr::GraphicsBindingVulkanKHR::TYPE;
        let mut s_info: xr::SessionCreateInfo = std::mem::zeroed();
        s_info.system_id = system;
        let mut session = xr::Session::NULL;
        s_info.next = (&binding as *const xr::GraphicsBindingVulkanKHR).cast();
        assert_eq!(
            create_session(inst, &s_info, &mut session),
            R::ERROR_GRAPHICS_DEVICE_INVALID
        );
        binding.instance = vk_instance;
        binding.physical_device = physical;
        binding.device = vk_device;
        s_info.next = (&binding as *const xr::GraphicsBindingVulkanKHR).cast();
        assert_eq!(create_session(inst, &s_info, &mut session), R::SUCCESS);
        assert!(matches!(host.recv(), Msg::Session(_)));
        host.send(Msg::State(Target::Focused, String::new()));
        states(
            &api,
            inst,
            [xr::SessionState::IDLE, xr::SessionState::READY],
        );
        let begin_session: xr::pfn::BeginSession = api.get("xrBeginSession");
        let mut b_info: xr::SessionBeginInfo = std::mem::zeroed();
        b_info.primary_view_configuration_type = xr::ViewConfigurationType::PRIMARY_STEREO;
        assert_eq!(begin_session(session, &b_info), R::SUCCESS);
        states(
            &api,
            inst,
            [
                xr::SessionState::SYNCHRONIZED,
                xr::SessionState::VISIBLE,
                xr::SessionState::FOCUSED,
            ],
        );

        // One swapchain, a layer for each eye.
        let formats: xr::pfn::EnumerateSwapchainFormats = api.get("xrEnumerateSwapchainFormats");
        let (mut n, mut fmt) = (0, [0i64; 8]);
        assert_eq!(formats(session, 8, &mut n, fmt.as_mut_ptr()), R::SUCCESS);
        assert_eq!(fmt[0], vk::Format::R8G8B8A8_SRGB.as_raw() as i64);
        let bgra = vk::Format::B8G8R8A8_UNORM.as_raw() as i64;
        assert!(fmt[..n as usize].contains(&bgra));
        let create_chain: xr::pfn::CreateSwapchain = api.get("xrCreateSwapchain");
        let mut c_info: xr::SwapchainCreateInfo = std::mem::zeroed();
        c_info.usage_flags =
            xr::SwapchainUsageFlags::COLOR_ATTACHMENT | xr::SwapchainUsageFlags::TRANSFER_DST;
        c_info.format = bgra;
        (c_info.width, c_info.height) = (W, H);
        (c_info.sample_count, c_info.face_count, c_info.mip_count) = (1, 1, 1);
        c_info.array_size = 3;
        let mut chain = xr::Swapchain::NULL;
        assert_eq!(
            create_chain(session, &c_info, &mut chain),
            R::ERROR_FEATURE_UNSUPPORTED
        );
        c_info.array_size = 2;
        assert_eq!(create_chain(session, &c_info, &mut chain), R::SUCCESS);
        let images: xr::pfn::EnumerateSwapchainImages = api.get("xrEnumerateSwapchainImages");
        assert_eq!(images(chain, 0, &mut n, std::ptr::null_mut()), R::SUCCESS);
        let mut all: Vec<xr::SwapchainImageVulkanKHR> = vec![std::mem::zeroed(); n as usize];
        assert_eq!(
            images(chain, n, &mut n, all.as_mut_ptr().cast()),
            R::SUCCESS
        );

        let acquire: xr::pfn::AcquireSwapchainImage = api.get("xrAcquireSwapchainImage");
        let wait_image: xr::pfn::WaitSwapchainImage = api.get("xrWaitSwapchainImage");
        let release: xr::pfn::ReleaseSwapchainImage = api.get("xrReleaseSwapchainImage");
        let wait: xr::pfn::WaitFrame = api.get("xrWaitFrame");
        let begin_frame: xr::pfn::BeginFrame = api.get("xrBeginFrame");
        let end_frame: xr::pfn::EndFrame = api.get("xrEndFrame");
        let mut used = Vec::new();
        let expected: Vec<u8> = (0..H)
            .flat_map(|y| (0..2).flat_map(move |eye| (0..W).flat_map(move |x| pixel(eye, x, y))))
            .collect();
        // More frames than images, so one comes round again.
        for frame in 0..all.len() + 1 {
            host.send(Msg::Frame(Frame {
                time: 1_000_000_000 + frame as i64,
                period: 11_111_111,
                render: true,
                tracked: true,
                head: Pose::IDENTITY,
                eyes: [eye(-0.03), eye(0.03)],
            }));
            let mut frame_state: xr::FrameState = std::mem::zeroed();
            assert_eq!(
                wait(session, std::ptr::null(), &mut frame_state),
                R::SUCCESS
            );
            assert_eq!(host.recv(), Msg::Wait);
            assert_eq!(begin_frame(session, std::ptr::null()), R::SUCCESS);
            let mut index = 9;
            assert_eq!(acquire(chain, std::ptr::null(), &mut index), R::SUCCESS);
            assert_eq!(wait_image(chain, std::ptr::null()), R::SUCCESS);
            used.push(app.draw(vk::Image::from_raw(all[index as usize].image)));
            assert_eq!(release(chain, std::ptr::null()), R::SUCCESS);

            let mut views: [xr::CompositionLayerProjectionView; 2] = std::mem::zeroed();
            for (i, v) in views.iter_mut().enumerate() {
                v.sub_image.swapchain = chain;
                v.sub_image.image_array_index = i as u32;
                v.sub_image.image_rect.extent = xr::Extent2Di {
                    width: W as i32,
                    height: H as i32,
                };
            }
            let mut layer: xr::CompositionLayerProjection = std::mem::zeroed();
            layer.ty = xr::StructureType::COMPOSITION_LAYER_PROJECTION;
            layer.view_count = 2;
            layer.views = views.as_ptr();
            let layers = [(&layer as *const xr::CompositionLayerProjection)
                .cast::<xr::CompositionLayerBaseHeader>()];
            let mut e_info: xr::FrameEndInfo = std::mem::zeroed();
            e_info.display_time = frame_state.predicted_display_time;
            e_info.environment_blend_mode = xr::EnvironmentBlendMode::OPAQUE;
            e_info.layer_count = 1;
            e_info.layers = layers.as_ptr();
            assert_eq!(end_frame(session, &e_info), R::SUCCESS);
            let Msg::Submit {
                width,
                height,
                pixels,
                ..
            } = host.recv()
            else {
                panic!()
            };
            assert_eq!((width, height), (W, H));
            assert_eq!(pixels, expected);
        }

        // The runtime lets go of what it made; the device is still the app's, and works.
        let destroy_session: xr::pfn::DestroySession = api.get("xrDestroySession");
        assert_eq!(destroy_session(session), R::SUCCESS);
        assert_eq!(host.recv(), Msg::Ended);
        app.device.device_wait_idle().unwrap();
        for (buffer, memory) in used {
            app.device.destroy_buffer(buffer, None);
            app.device.free_memory(memory, None);
        }
        app.device.destroy_command_pool(app.pool, None);
        app.device.destroy_device(None);
        vulkan.destroy_instance(None);
        let destroy_instance: xr::pfn::DestroyInstance = api.get("xrDestroyInstance");
        assert_eq!(destroy_instance(inst), R::SUCCESS);
    }
}
