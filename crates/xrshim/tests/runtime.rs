//! The runtime as an app's OpenXR loader would drive it, against a host played by the test.

use openxr_sys as xr;
use std::ffi::{c_char, c_void, CString};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use xr::Result as R;
use xrshim::gl::Gl;
use xrshim::proto::{self, Eye, Frame, Msg, Pose, System, Target};

/// A listener on an abstract name, as the host app has.
fn listen(name: &str) -> UnixListener {
    unsafe {
        let fd = OwnedFd::from_raw_fd(libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
            0,
        ));
        let mut addr: libc::sockaddr_un = std::mem::zeroed();
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        for (i, b) in name.bytes().enumerate() {
            addr.sun_path[i + 1] = b as c_char;
        }
        let len = (std::mem::size_of::<libc::sa_family_t>() + 1 + name.len()) as libc::socklen_t;
        assert_eq!(
            libc::bind(
                fd.as_raw_fd(),
                (&addr as *const libc::sockaddr_un).cast(),
                len
            ),
            0
        );
        assert_eq!(libc::listen(fd.as_raw_fd(), 1), 0);
        UnixListener::from(fd)
    }
}

struct Host(UnixStream);
impl Host {
    fn send(&mut self, m: Msg) {
        self.0.write_all(&m.encode()).unwrap();
    }
    fn recv(&mut self) -> Msg {
        proto::read(&mut self.0)
            .unwrap()
            .expect("a message the host knows")
    }
}

/// OpenGL for the test: texture `n` reads back as pixels whose first byte is `n` and second is the row.
struct FakeGl(std::sync::Arc<std::sync::Mutex<Vec<u32>>>);
impl Gl for FakeGl {
    fn create(&self, _: i64, _: u32, _: u32) -> u32 {
        let mut made = self.0.lock().unwrap();
        let next = made.len() as u32 + 10;
        made.push(next);
        *made.last().unwrap()
    }
    fn delete(&self, texture: u32) {
        self.0.lock().unwrap().retain(|t| *t != texture);
    }
    fn read(&self, texture: u32, width: u32, height: u32, into: &mut [u8]) -> bool {
        for y in 0..height as usize {
            for x in 0..width as usize {
                let at = (y * width as usize + x) * 4;
                into[at..at + 4].copy_from_slice(&[texture as u8, y as u8, x as u8, 255]);
            }
        }
        true
    }
}

struct Api(xr::pfn::GetInstanceProcAddr);
impl Api {
    unsafe fn get<T: Copy>(&self, name: &str) -> T {
        let mut out = None;
        let name = CString::new(name).unwrap();
        assert_eq!(
            (self.0)(xr::Instance::NULL, name.as_ptr(), &mut out),
            R::SUCCESS,
            "{name:?}"
        );
        std::mem::transmute_copy(&out.unwrap())
    }
}

fn eye(x: f32) -> Eye {
    Eye {
        pose: Pose {
            pos: [x, 1.5, 0.0],
            rot: [0.0, 0.0, 0.0, 1.0],
        },
        fov: [-0.8, 0.8, 0.7, -0.7],
    }
}

/// The next `want` session states the app is told of, and that no more follow them.
unsafe fn states<const N: usize>(api: &Api, instance: xr::Instance, want: [xr::SessionState; N]) {
    let poll: xr::pfn::PollEvent = api.get("xrPollEvent");
    let mut seen = Vec::new();
    let next = || {
        let mut buf: xr::EventDataBuffer = std::mem::zeroed();
        buf.ty = xr::StructureType::EVENT_DATA_BUFFER;
        match poll(instance, &mut buf) {
            R::SUCCESS => Some(
                (*(&buf as *const xr::EventDataBuffer).cast::<xr::EventDataSessionStateChanged>())
                    .state,
            ),
            R::EVENT_UNAVAILABLE => None,
            other => panic!("{other:?}"),
        }
    };
    // The host's word travels through a thread: give it a moment.
    for _ in 0..400 {
        if seen.len() >= N {
            break;
        }
        match next() {
            Some(s) => seen.push(s),
            None => std::thread::sleep(std::time::Duration::from_millis(5)),
        }
    }
    seen.extend(next());
    assert_eq!(seen, want);
}

unsafe fn instance(api: &Api, extensions: &[&str]) -> Result<xr::Instance, R> {
    let create: xr::pfn::CreateInstance = api.get("xrCreateInstance");
    let names: Vec<CString> = extensions
        .iter()
        .map(|e| CString::new(*e).unwrap())
        .collect();
    let ptrs: Vec<*const c_char> = names.iter().map(|n| n.as_ptr()).collect();
    let mut info: xr::InstanceCreateInfo = std::mem::zeroed();
    info.ty = xr::StructureType::INSTANCE_CREATE_INFO;
    for (i, b) in b"cube".iter().enumerate() {
        info.application_info.application_name[i] = *b as c_char;
    }
    info.application_info.api_version = xr::Version::new(1, 0, 0);
    info.enabled_extension_count = ptrs.len() as u32;
    info.enabled_extension_names = ptrs.as_ptr();
    let mut out = xr::Instance::NULL;
    match create(&info, &mut out) {
        R::SUCCESS => Ok(out),
        e => Err(e),
    }
}

#[test]
fn an_app_runs_a_session_through_the_host() {
    unsafe {
        let mut loader: xr::NegotiateLoaderInfo = std::mem::zeroed();
        loader.struct_type = xr::LoaderInterfaceStructs::OADER_INFO;
        loader.struct_version = 1;
        loader.struct_size = std::mem::size_of::<xr::NegotiateLoaderInfo>();
        loader.min_interface_version = 1;
        loader.max_interface_version = 1;
        loader.min_api_version = xr::Version::new(1, 0, 0);
        loader.max_api_version = xr::Version::new(1, 0x3ff, 0xfff);
        let mut request: xr::NegotiateRuntimeRequest = std::mem::zeroed();
        request.struct_type = xr::LoaderInterfaceStructs::UNTIME_REQUEST;
        request.struct_version = 1;
        request.struct_size = std::mem::size_of::<xr::NegotiateRuntimeRequest>();
        assert_eq!(
            xrshim::ffi::xrNegotiateLoaderRuntimeInterface(&loader, &mut request),
            R::SUCCESS
        );
        assert_eq!(request.runtime_api_version.major(), 1);
        // A loader that only speaks a later interface is turned away.
        loader.min_interface_version = 2;
        loader.max_interface_version = 2;
        assert_eq!(
            xrshim::ffi::xrNegotiateLoaderRuntimeInterface(&loader, &mut request),
            R::ERROR_INITIALIZATION_FAILED
        );
        let api = Api(request.get_instance_proc_addr.unwrap());
        let mut none = None;
        assert_eq!(
            (api.0)(
                xr::Instance::NULL,
                c"xrCreateVulkanInstanceKHR".as_ptr(),
                &mut none
            ),
            R::ERROR_FUNCTION_UNSUPPORTED
        );

        // No host to talk to: there is no runtime.
        std::env::remove_var("DROIDC_XR_SOCKET");
        assert_eq!(
            instance(&api, &[]).unwrap_err(),
            R::ERROR_RUNTIME_UNAVAILABLE
        );
        let name = format!("xrshim-test-{}", std::process::id());
        let listener = listen(&name);
        std::env::set_var("DROIDC_XR_SOCKET", &name);
        // A listener that isn't the user the host said it runs as is not trusted with the frames.
        std::env::set_var("DROIDC_XR_UID", (libc::getuid() + 1).to_string());
        assert_eq!(
            instance(&api, &[]).unwrap_err(),
            R::ERROR_RUNTIME_UNAVAILABLE
        );
        drop(listener.accept().unwrap());
        std::env::set_var("DROIDC_XR_UID", libc::getuid().to_string());
        assert_eq!(
            instance(&api, &["XR_KHR_vulkan_enable"]).unwrap_err(),
            R::ERROR_EXTENSION_NOT_PRESENT
        );

        // --- A headset the host won't lend.
        let inst = instance(&api, &["XR_MND_headless"]).unwrap();
        let mut host = Host(listener.accept().unwrap().0);
        let Msg::Hello(hello) = host.recv() else {
            panic!()
        };
        assert_eq!(
            (hello.version, hello.app.as_str(), hello.flags),
            (proto::VERSION, "cube", proto::HEADLESS)
        );
        assert_eq!(instance(&api, &[]).unwrap_err(), R::ERROR_LIMIT_REACHED);
        host.send(Msg::System(System {
            ok: false,
            reason: "This device is not a headset.".into(),
            ..System::default()
        }));
        let get_system: xr::pfn::GetSystem = api.get("xrGetSystem");
        let mut sys_info: xr::SystemGetInfo = std::mem::zeroed();
        sys_info.ty = xr::StructureType::SYSTEM_GET_INFO;
        sys_info.form_factor = xr::FormFactor::HANDHELD_DISPLAY;
        let mut system = xr::SystemId::NULL;
        assert_eq!(
            get_system(inst, &sys_info, &mut system),
            R::ERROR_FORM_FACTOR_UNSUPPORTED
        );
        sys_info.form_factor = xr::FormFactor::HEAD_MOUNTED_DISPLAY;
        assert_eq!(
            get_system(inst, &sys_info, &mut system),
            R::ERROR_FORM_FACTOR_UNAVAILABLE
        );
        let destroy_instance: xr::pfn::DestroyInstance = api.get("xrDestroyInstance");
        assert_eq!(destroy_instance(inst), R::SUCCESS);
        assert_eq!(host.recv(), Msg::Bye);
        assert_eq!(destroy_instance(inst), R::ERROR_HANDLE_INVALID);

        // --- A session with OpenGL, from the user's Start to their Stop.
        let inst = instance(&api, &["XR_MNDX_egl_enable"]).unwrap();
        let mut host = Host(listener.accept().unwrap().0);
        let Msg::Hello(hello) = host.recv() else {
            panic!()
        };
        assert_eq!(hello.flags, proto::OPENGL);
        host.send(Msg::System(System {
            ok: true,
            reason: String::new(),
            width: 4,
            height: 2,
        }));
        assert_eq!(get_system(inst, &sys_info, &mut system), R::SUCCESS);

        let views: xr::pfn::EnumerateViewConfigurationViews =
            api.get("xrEnumerateViewConfigurationViews");
        let mut n = 0;
        assert_eq!(
            views(
                inst,
                system,
                xr::ViewConfigurationType::PRIMARY_STEREO,
                0,
                &mut n,
                std::ptr::null_mut()
            ),
            R::SUCCESS
        );
        assert_eq!(n, 2);
        let mut sizes: [xr::ViewConfigurationView; 2] = std::mem::zeroed();
        assert_eq!(
            views(
                inst,
                system,
                xr::ViewConfigurationType::PRIMARY_STEREO,
                1,
                &mut n,
                sizes.as_mut_ptr()
            ),
            R::ERROR_SIZE_INSUFFICIENT
        );
        assert_eq!(
            views(
                inst,
                system,
                xr::ViewConfigurationType::PRIMARY_STEREO,
                2,
                &mut n,
                sizes.as_mut_ptr()
            ),
            R::SUCCESS
        );
        assert_eq!(
            (
                sizes[1].recommended_image_rect_width,
                sizes[1].recommended_image_rect_height
            ),
            (4, 2)
        );

        // The app says which controllers it knows before the session exists.
        let string_to_path: xr::pfn::StringToPath = api.get("xrStringToPath");
        let mut profile = xr::Path::NULL;
        assert_eq!(
            string_to_path(
                inst,
                c"/interaction_profiles/khr/simple_controller".as_ptr(),
                &mut profile
            ),
            R::SUCCESS
        );
        assert_eq!(
            string_to_path(inst, c"Not A Path".as_ptr(), &mut profile.clone()),
            R::ERROR_PATH_FORMAT_INVALID
        );
        let suggest: xr::pfn::SuggestInteractionProfileBindings =
            api.get("xrSuggestInteractionProfileBindings");
        let mut binding: xr::InteractionProfileSuggestedBinding = std::mem::zeroed();
        binding.interaction_profile = profile;
        assert_eq!(suggest(inst, &binding), R::SUCCESS);

        let made = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        *xrshim::ffi::TEST_GL.lock().unwrap() = Some(Box::new(FakeGl(made.clone())));
        let create_session: xr::pfn::CreateSession = api.get("xrCreateSession");
        let mut egl: xr::BaseInStructure = std::mem::zeroed();
        egl.ty = xr::StructureType::GRAPHICS_BINDING_EGL_MNDX;
        let mut s_info: xr::SessionCreateInfo = std::mem::zeroed();
        s_info.ty = xr::StructureType::SESSION_CREATE_INFO;
        s_info.system_id = system;
        let mut session = xr::Session::NULL;
        // Without a graphics binding, and without having asked to run headless, there is no session.
        assert_eq!(
            create_session(inst, &s_info, &mut session),
            R::ERROR_GRAPHICS_DEVICE_INVALID
        );
        s_info.next = (&egl as *const xr::BaseInStructure).cast::<c_void>();
        assert_eq!(create_session(inst, &s_info, &mut session), R::SUCCESS);
        assert_eq!(
            host.recv(),
            Msg::Session(vec!["/interaction_profiles/khr/simple_controller".into()])
        );
        // Until the user answers, the session only exists.
        states(&api, inst, [xr::SessionState::IDLE]);
        let begin: xr::pfn::BeginSession = api.get("xrBeginSession");
        let mut b_info: xr::SessionBeginInfo = std::mem::zeroed();
        b_info.primary_view_configuration_type = xr::ViewConfigurationType::PRIMARY_STEREO;
        assert_eq!(begin(session, &b_info), R::ERROR_SESSION_NOT_READY);
        let wait: xr::pfn::WaitFrame = api.get("xrWaitFrame");
        let mut frame_state: xr::FrameState = std::mem::zeroed();
        assert_eq!(
            wait(session, std::ptr::null(), &mut frame_state),
            R::ERROR_SESSION_NOT_RUNNING
        );

        // Start.
        host.send(Msg::State(Target::Focused, String::new()));
        states(&api, inst, [xr::SessionState::READY]);
        assert_eq!(begin(session, &b_info), R::SUCCESS);
        states(
            &api,
            inst,
            [
                xr::SessionState::SYNCHRONIZED,
                xr::SessionState::VISIBLE,
                xr::SessionState::FOCUSED,
            ],
        );

        // Spaces: the head's own, and the room's.
        let create_space: xr::pfn::CreateReferenceSpace = api.get("xrCreateReferenceSpace");
        let mut sp: xr::ReferenceSpaceCreateInfo = std::mem::zeroed();
        sp.pose_in_reference_space.orientation.w = 1.0;
        sp.reference_space_type = xr::ReferenceSpaceType::STAGE;
        let (mut local, mut view) = (xr::Space::NULL, xr::Space::NULL);
        assert_eq!(
            create_space(session, &sp, &mut local),
            R::ERROR_REFERENCE_SPACE_UNSUPPORTED
        );
        sp.reference_space_type = xr::ReferenceSpaceType::LOCAL;
        assert_eq!(create_space(session, &sp, &mut local), R::SUCCESS);
        sp.reference_space_type = xr::ReferenceSpaceType::VIEW;
        assert_eq!(create_space(session, &sp, &mut view), R::SUCCESS);

        // A frame: the host answers the wait with where the head is.
        let waiter = std::thread::spawn(move || {
            assert_eq!(host.recv(), Msg::Wait);
            host.send(Msg::Frame(Frame {
                time: 5_000_000_000,
                period: 11_111_111,
                render: true,
                tracked: true,
                head: Pose {
                    pos: [0.0, 1.5, 0.0],
                    rot: [0.0, 0.0, 0.0, 1.0],
                },
                eyes: [eye(-0.03), eye(0.03)],
            }));
            host
        });
        assert_eq!(
            wait(session, std::ptr::null(), &mut frame_state),
            R::SUCCESS
        );
        let mut host = waiter.join().unwrap();
        assert_eq!(frame_state.predicted_display_time.as_nanos(), 5_000_000_000);
        assert_eq!(frame_state.should_render, xr::TRUE);
        let begin_frame: xr::pfn::BeginFrame = api.get("xrBeginFrame");
        assert_eq!(begin_frame(session, std::ptr::null()), R::SUCCESS);
        assert_eq!(
            begin_frame(session, std::ptr::null()),
            R::ERROR_CALL_ORDER_INVALID
        );

        let locate_views: xr::pfn::LocateViews = api.get("xrLocateViews");
        let mut l_info: xr::ViewLocateInfo = std::mem::zeroed();
        l_info.view_configuration_type = xr::ViewConfigurationType::PRIMARY_STEREO;
        l_info.space = local;
        let mut view_state: xr::ViewState = std::mem::zeroed();
        let mut located: [xr::View; 2] = std::mem::zeroed();
        assert_eq!(
            locate_views(
                session,
                &l_info,
                &mut view_state,
                2,
                &mut n,
                located.as_mut_ptr()
            ),
            R::SUCCESS
        );
        assert!(view_state
            .view_state_flags
            .contains(xr::ViewStateFlags::POSITION_TRACKED));
        assert_eq!(
            (located[0].pose.position.x, located[0].pose.position.y),
            (-0.03, 1.5)
        );
        assert_eq!(located[1].fov.angle_right, 0.8);
        // Seen from the head itself, the eyes are only apart.
        l_info.space = view;
        assert_eq!(
            locate_views(
                session,
                &l_info,
                &mut view_state,
                2,
                &mut n,
                located.as_mut_ptr()
            ),
            R::SUCCESS
        );
        assert_eq!(
            (located[1].pose.position.x, located[1].pose.position.y),
            (0.03, 0.0)
        );
        let locate_space: xr::pfn::LocateSpace = api.get("xrLocateSpace");
        let mut where_: xr::SpaceLocation = std::mem::zeroed();
        assert_eq!(
            locate_space(
                view,
                local,
                xr::Time::from_nanos(5_000_000_000),
                &mut where_
            ),
            R::SUCCESS
        );
        assert_eq!(where_.pose.position.y, 1.5);
        assert!(where_
            .location_flags
            .contains(xr::SpaceLocationFlags::ORIENTATION_TRACKED));

        // One swapchain for both eyes, 8 by 2: the left half and the right half.
        let formats: xr::pfn::EnumerateSwapchainFormats = api.get("xrEnumerateSwapchainFormats");
        let mut fmt = [0i64; 2];
        assert_eq!(formats(session, 2, &mut n, fmt.as_mut_ptr()), R::SUCCESS);
        let create_chain: xr::pfn::CreateSwapchain = api.get("xrCreateSwapchain");
        let mut c_info: xr::SwapchainCreateInfo = std::mem::zeroed();
        (
            c_info.format,
            c_info.sample_count,
            c_info.width,
            c_info.height,
        ) = (0x1907, 1, 8, 2);
        (c_info.face_count, c_info.array_size, c_info.mip_count) = (1, 1, 1);
        let mut chain = xr::Swapchain::NULL;
        assert_eq!(
            create_chain(session, &c_info, &mut chain),
            R::ERROR_SWAPCHAIN_FORMAT_UNSUPPORTED
        );
        c_info.format = fmt[0];
        assert_eq!(create_chain(session, &c_info, &mut chain), R::SUCCESS);
        let images: xr::pfn::EnumerateSwapchainImages = api.get("xrEnumerateSwapchainImages");
        assert_eq!(images(chain, 0, &mut n, std::ptr::null_mut()), R::SUCCESS);
        let mut textures: Vec<xr::SwapchainImageOpenGLKHR> = vec![std::mem::zeroed(); n as usize];
        assert_eq!(
            images(chain, n, &mut n, textures.as_mut_ptr().cast()),
            R::SUCCESS
        );
        assert_eq!(
            textures.iter().map(|t| t.image).collect::<Vec<_>>(),
            *made.lock().unwrap()
        );
        let acquire: xr::pfn::AcquireSwapchainImage = api.get("xrAcquireSwapchainImage");
        let wait_image: xr::pfn::WaitSwapchainImage = api.get("xrWaitSwapchainImage");
        let release: xr::pfn::ReleaseSwapchainImage = api.get("xrReleaseSwapchainImage");
        assert_eq!(
            release(chain, std::ptr::null()),
            R::ERROR_CALL_ORDER_INVALID
        );
        let mut index = 9;
        assert_eq!(acquire(chain, std::ptr::null(), &mut index), R::SUCCESS);
        assert_eq!(wait_image(chain, std::ptr::null()), R::SUCCESS);
        assert_eq!(release(chain, std::ptr::null()), R::SUCCESS);
        let drawn = textures[index as usize].image as u8;

        let end_frame: xr::pfn::EndFrame = api.get("xrEndFrame");
        let mut layer_views: [xr::CompositionLayerProjectionView; 2] = std::mem::zeroed();
        for (i, v) in layer_views.iter_mut().enumerate() {
            v.sub_image.swapchain = chain;
            v.sub_image.image_rect = xr::Rect2Di {
                offset: xr::Offset2Di {
                    x: i as i32 * 4,
                    y: 0,
                },
                extent: xr::Extent2Di {
                    width: 4,
                    height: 2,
                },
            };
        }
        let mut layer: xr::CompositionLayerProjection = std::mem::zeroed();
        layer.ty = xr::StructureType::COMPOSITION_LAYER_PROJECTION;
        layer.space = local;
        layer.view_count = 2;
        layer.views = layer_views.as_ptr();
        let layers = [(&layer as *const xr::CompositionLayerProjection)
            .cast::<xr::CompositionLayerBaseHeader>()];
        let mut e_info: xr::FrameEndInfo = std::mem::zeroed();
        e_info.display_time = frame_state.predicted_display_time;
        e_info.environment_blend_mode = xr::EnvironmentBlendMode::ADDITIVE;
        e_info.layer_count = 1;
        e_info.layers = layers.as_ptr();
        assert_eq!(
            end_frame(session, &e_info),
            R::ERROR_ENVIRONMENT_BLEND_MODE_UNSUPPORTED
        );
        e_info.environment_blend_mode = xr::EnvironmentBlendMode::OPAQUE;
        assert_eq!(end_frame(session, &e_info), R::SUCCESS);
        assert_eq!(end_frame(session, &e_info), R::ERROR_CALL_ORDER_INVALID);
        let Msg::Submit {
            width,
            height,
            time,
            pixels,
        } = host.recv()
        else {
            panic!()
        };
        assert_eq!((width, height, time), (4, 2, 5_000_000_000));
        // Top row first (the fake's row 1), left eye's columns 0..4 then the right eye's 4..8.
        let row = |r: usize| {
            pixels[r * 32..(r + 1) * 32]
                .chunks(4)
                .map(|p| (p[0], p[1], p[2]))
                .collect::<Vec<_>>()
        };
        assert_eq!(row(0), (0..8).map(|x| (drawn, 1, x)).collect::<Vec<_>>());
        assert_eq!(row(1), (0..8).map(|x| (drawn, 0, x)).collect::<Vec<_>>());

        // Input: described, attached, and absent.
        let create_set: xr::pfn::CreateActionSet = api.get("xrCreateActionSet");
        let create_action: xr::pfn::CreateAction = api.get("xrCreateAction");
        let attach: xr::pfn::AttachSessionActionSets = api.get("xrAttachSessionActionSets");
        let get_bool: xr::pfn::GetActionStateBoolean = api.get("xrGetActionStateBoolean");
        let sync: xr::pfn::SyncActions = api.get("xrSyncActions");
        let mut set = xr::ActionSet::NULL;
        assert_eq!(create_set(inst, &std::mem::zeroed(), &mut set), R::SUCCESS);
        let mut a_info: xr::ActionCreateInfo = std::mem::zeroed();
        a_info.action_type = xr::ActionType::BOOLEAN_INPUT;
        let mut action = xr::Action::NULL;
        assert_eq!(create_action(set, &a_info, &mut action), R::SUCCESS);
        let mut g_info: xr::ActionStateGetInfo = std::mem::zeroed();
        g_info.action = action;
        let mut pressed: xr::ActionStateBoolean = std::mem::zeroed();
        pressed.is_active = xr::TRUE;
        assert_eq!(
            get_bool(session, &g_info, &mut pressed),
            R::ERROR_ACTIONSET_NOT_ATTACHED
        );
        assert_eq!(attach(session, &std::mem::zeroed()), R::SUCCESS);
        assert_eq!(sync(session, &std::mem::zeroed()), R::SUCCESS);
        assert_eq!(get_bool(session, &g_info, &mut pressed), R::SUCCESS);
        assert_eq!(pressed.is_active, xr::FALSE);

        // Selkie's controls come up, then Back to panels: drawn without focus, then not drawn.
        host.send(Msg::State(Target::Visible, String::new()));
        states(&api, inst, [xr::SessionState::VISIBLE]);
        assert_eq!(sync(session, &std::mem::zeroed()), R::SESSION_NOT_FOCUSED);
        host.send(Msg::State(Target::Hidden, String::new()));
        states(&api, inst, [xr::SessionState::SYNCHRONIZED]);
        let waiter = std::thread::spawn(move || {
            assert_eq!(host.recv(), Msg::Wait);
            host.send(Msg::Frame(Frame {
                time: 6_000_000_000,
                period: 11_111_111,
                render: true,
                tracked: true,
                head: Pose::IDENTITY,
                eyes: [eye(-0.03), eye(0.03)],
            }));
            host
        });
        assert_eq!(
            wait(session, std::ptr::null(), &mut frame_state),
            R::SUCCESS
        );
        let mut host = waiter.join().unwrap();
        assert_eq!(frame_state.should_render, xr::FALSE);
        assert_eq!(begin_frame(session, std::ptr::null()), R::SUCCESS);
        e_info.display_time = frame_state.predicted_display_time;
        assert_eq!(end_frame(session, &e_info), R::SUCCESS);
        // Nothing of a hidden app reaches the display, whatever it submits.
        assert_eq!(
            host.recv(),
            Msg::Submit {
                width: 0,
                height: 0,
                time: 6_000_000_000,
                pixels: vec![]
            }
        );

        // Stop.
        let end_session: xr::pfn::EndSession = api.get("xrEndSession");
        assert_eq!(end_session(session), R::ERROR_SESSION_NOT_STOPPING);
        host.send(Msg::State(Target::Exit, "Stopped from Selkie".into()));
        states(&api, inst, [xr::SessionState::STOPPING]);
        assert_eq!(end_session(session), R::SUCCESS);
        states(
            &api,
            inst,
            [xr::SessionState::IDLE, xr::SessionState::EXITING],
        );
        let destroy_session: xr::pfn::DestroySession = api.get("xrDestroySession");
        assert_eq!(destroy_session(session), R::SUCCESS);
        assert_eq!(host.recv(), Msg::Ended);
        // The swapchain's textures went with the session.
        assert!(made.lock().unwrap().is_empty());
        assert_eq!(destroy_session(session), R::ERROR_HANDLE_INVALID);

        // --- A second session on the same instance, refused by the user; then the host goes away.
        *xrshim::ffi::TEST_GL.lock().unwrap() = Some(Box::new(FakeGl(made.clone())));
        assert_eq!(create_session(inst, &s_info, &mut session), R::SUCCESS);
        assert!(matches!(host.recv(), Msg::Session(_)));
        host.send(Msg::State(Target::Exit, "Not now".into()));
        states(
            &api,
            inst,
            [xr::SessionState::IDLE, xr::SessionState::EXITING],
        );
        assert_eq!(destroy_session(session), R::SUCCESS);
        assert_eq!(host.recv(), Msg::Ended);
        *xrshim::ffi::TEST_GL.lock().unwrap() = Some(Box::new(FakeGl(made.clone())));
        assert_eq!(create_session(inst, &s_info, &mut session), R::SUCCESS);
        assert!(matches!(host.recv(), Msg::Session(_)));
        host.send(Msg::State(Target::Focused, String::new()));
        states(
            &api,
            inst,
            [xr::SessionState::IDLE, xr::SessionState::READY],
        );
        assert_eq!(begin(session, &b_info), R::SUCCESS);
        states(
            &api,
            inst,
            [
                xr::SessionState::SYNCHRONIZED,
                xr::SessionState::VISIBLE,
                xr::SessionState::FOCUSED,
            ],
        );
        drop(host);
        states(
            &api,
            inst,
            [
                xr::SessionState::VISIBLE,
                xr::SessionState::SYNCHRONIZED,
                xr::SessionState::STOPPING,
            ],
        );
        // Its frame loop doesn't hang on a host that is gone.
        assert_eq!(
            wait(session, std::ptr::null(), &mut frame_state),
            R::SUCCESS
        );
        assert_eq!(frame_state.should_render, xr::FALSE);
        assert_eq!(end_session(session), R::SUCCESS);
        assert_eq!(destroy_session(session), R::SUCCESS);
        assert_eq!(destroy_instance(inst), R::SUCCESS);
    }
}
