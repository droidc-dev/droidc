//! The OpenXR functions, as the loader calls them.
#![allow(clippy::missing_safety_doc)]

use crate::conn::Conn;
use crate::frame::{self, EyeImage};
use crate::gl;
use crate::graphics::{Graphics, Spec};
use crate::life::{Life, State};
use crate::proto::{self, Msg, Pose, Target};
use crate::vk;
use openxr_sys as xr;
use std::collections::{HashMap, VecDeque};
use std::ffi::{c_char, CStr};
use std::sync::Mutex;
use std::time::Duration;
use xr::Result as R;

const RUNTIME_NAME: &str = "droidc xrshim";
const SYSTEM_ID: u64 = 1;
/// How many images a swapchain has.
const IMAGES: usize = 3;
/// How long the host has to describe the headset, and to answer a frame.
const SYSTEM_WAIT: Duration = Duration::from_secs(5);
const FRAME_WAIT: Duration = Duration::from_secs(2);

const EXTENSIONS: [(&str, u32); 5] = [
    ("XR_KHR_opengl_enable", 10),
    ("XR_KHR_vulkan_enable", 8),
    ("XR_KHR_vulkan_enable2", 2),
    ("XR_MND_headless", 2),
    ("XR_MNDX_egl_enable", 2),
];

enum SpaceKind {
    /// A reference space and where its origin sits in it.
    Reference(xr::ReferenceSpaceType, Pose),
    /// An action's space. Nothing tracks it.
    Action,
}

struct Chain {
    spec: Spec,
    images: Vec<u64>,
    next: usize,
    /// Acquired and not yet released, oldest first.
    held: VecDeque<usize>,
    /// The last released image's pixels, layer after layer, once there is one.
    pixels: Vec<u8>,
    drawn: bool,
}

struct Session {
    handle: u64,
    life: Life,
    graphics: Option<Box<dyn Graphics>>,
    spaces: HashMap<u64, SpaceKind>,
    chains: HashMap<u64, Chain>,
    frame: Option<proto::Frame>,
    /// `xrWaitFrame` returned and `xrBeginFrame` hasn't been called for it; then the same for begin and end.
    waited: bool,
    begun: bool,
    attached: bool,
}

struct Runtime {
    instance: u64,
    conn: Conn,
    hello: proto::Hello,
    system: Option<proto::System>,
    paths: Vec<String>,
    events: VecDeque<(u64, State)>,
    session: Option<Session>,
    next: u64,
    action_sets: Vec<u64>,
    actions: HashMap<u64, xr::ActionType>,
    profiles: Vec<String>,
    /// How the app said it reaches Vulkan, and the instance it made through here.
    vulkan: Option<(vk::Loader, xr::platform::VkInstance)>,
}

// The Vulkan instance is the app's, and only ever handed back to its own Vulkan.
unsafe impl Send for Runtime {}

static RUNTIME: Mutex<Option<Runtime>> = Mutex::new(None);

/// What a test puts in place of OpenGL: the next session draws with it.
pub static TEST_GL: Mutex<Option<Box<dyn Graphics>>> = Mutex::new(None);

fn lock() -> std::sync::MutexGuard<'static, Option<Runtime>> {
    RUNTIME.lock().unwrap_or_else(|e| e.into_inner())
}

fn now() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    // 32 bits each on 32-bit ARM.
    #[allow(clippy::unnecessary_cast)]
    let (sec, nsec) = (ts.tv_sec as i64, ts.tv_nsec as i64);
    sec * 1_000_000_000 + nsec
}

fn copy_str<const N: usize>(into: &mut [c_char; N], s: &str) {
    let bytes = &s.as_bytes()[..s.len().min(N - 1)];
    for (i, b) in bytes.iter().enumerate() {
        into[i] = *b as c_char;
    }
    into[bytes.len()] = 0;
}

fn read_str(chars: &[c_char]) -> String {
    let bytes: Vec<u8> = chars
        .iter()
        .take_while(|c| **c != 0)
        .map(|c| *c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn posef(p: &Pose) -> xr::Posef {
    xr::Posef {
        orientation: xr::Quaternionf {
            x: p.rot[0],
            y: p.rot[1],
            z: p.rot[2],
            w: p.rot[3],
        },
        position: xr::Vector3f {
            x: p.pos[0],
            y: p.pos[1],
            z: p.pos[2],
        },
    }
}

fn pose(p: &xr::Posef) -> Pose {
    Pose {
        pos: [p.position.x, p.position.y, p.position.z],
        rot: [
            p.orientation.x,
            p.orientation.y,
            p.orientation.z,
            p.orientation.w,
        ],
    }
}

/// OpenXR's way of returning a list: the count always, the items when there is room for them.
unsafe fn list<T>(
    capacity: u32,
    count: *mut u32,
    out: *mut T,
    n: usize,
    mut write: impl FnMut(usize, *mut T),
) -> R {
    if count.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    *count = n as u32;
    if capacity == 0 {
        return R::SUCCESS;
    }
    if (capacity as usize) < n {
        return R::ERROR_SIZE_INSUFFICIENT;
    }
    if out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    for i in 0..n {
        write(i, out.add(i));
    }
    R::SUCCESS
}

impl Runtime {
    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// Takes what the host has said since the last call and moves the session along.
    fn pump(&mut self) {
        let (targets, closed) = {
            let mut inbox = self.conn.inbox.0.lock().unwrap_or_else(|e| e.into_inner());
            (std::mem::take(&mut inbox.targets), inbox.closed)
        };
        let Some(s) = self.session.as_mut() else {
            return;
        };
        for (t, _) in targets {
            s.life.target = Some(t);
        }
        // A host that went away can show nothing: the session ends.
        if closed {
            s.life.target = Some(Target::Exit);
        }
        for state in s.life.step() {
            self.events.push_back((s.handle, state));
        }
    }

    fn session(&mut self, handle: xr::Session) -> Result<&mut Session, R> {
        match self.session.as_mut() {
            Some(s) if s.handle == handle.into_raw() => Ok(s),
            _ => Err(R::ERROR_HANDLE_INVALID),
        }
    }

    fn path(&mut self, s: &str) -> xr::Path {
        let i = self.paths.iter().position(|p| p == s).unwrap_or_else(|| {
            self.paths.push(s.to_string());
            self.paths.len() - 1
        });
        xr::Path::from_raw(i as u64 + 1)
    }

    fn path_str(&self, p: xr::Path) -> Option<&str> {
        self.paths
            .get((p.into_raw() as usize).checked_sub(1)?)
            .map(String::as_str)
    }
}

impl Session {
    /// Where `space`'s origin is in the host's tracking space, and whether that is tracked.
    fn world_from(&self, space: xr::Space) -> Result<Option<(Pose, bool)>, R> {
        let head = self
            .frame
            .as_ref()
            .map(|f| (f.head, f.tracked))
            .unwrap_or((Pose::IDENTITY, false));
        match self
            .spaces
            .get(&space.into_raw())
            .ok_or(R::ERROR_HANDLE_INVALID)?
        {
            SpaceKind::Reference(xr::ReferenceSpaceType::VIEW, offset) => {
                Ok(Some((head.0.then(offset), head.1)))
            }
            SpaceKind::Reference(_, offset) => Ok(Some((*offset, head.1))),
            SpaceKind::Action => Ok(None),
        }
    }
}

macro_rules! runtime {
    ($guard:ident, $instance:expr) => {
        match $guard.as_mut() {
            Some(rt) if rt.instance == $instance.into_raw() => rt,
            _ => return R::ERROR_HANDLE_INVALID,
        }
    };
}

/// The runtime behind any of its handles: there is one instance, so the handle's own kind is checked by the caller.
macro_rules! any {
    ($guard:ident) => {
        match $guard.as_mut() {
            Some(rt) => rt,
            None => return R::ERROR_HANDLE_INVALID,
        }
    };
}

macro_rules! session {
    ($rt:ident, $handle:expr) => {
        match $rt.session($handle) {
            Ok(s) => s,
            Err(e) => return e,
        }
    };
}

unsafe extern "system" fn enumerate_instance_extension_properties(
    layer: *const c_char,
    capacity: u32,
    count: *mut u32,
    out: *mut xr::ExtensionProperties,
) -> R {
    if !layer.is_null() {
        return R::ERROR_API_LAYER_NOT_PRESENT;
    }
    list(capacity, count, out, EXTENSIONS.len(), |i, p| {
        copy_str(&mut (*p).extension_name, EXTENSIONS[i].0);
        (*p).extension_version = EXTENSIONS[i].1;
    })
}

unsafe extern "system" fn create_instance(
    info: *const xr::InstanceCreateInfo,
    out: *mut xr::Instance,
) -> R {
    if info.is_null() || out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    let info = &*info;
    let api = info.application_info.api_version;
    if api.major() != 1 || api.minor() != 0 {
        return R::ERROR_API_VERSION_UNSUPPORTED;
    }
    let mut extensions = Vec::new();
    for i in 0..info.enabled_extension_count as usize {
        let name = CStr::from_ptr(*info.enabled_extension_names.add(i))
            .to_string_lossy()
            .into_owned();
        if !EXTENSIONS.iter().any(|(e, _)| *e == name) {
            return R::ERROR_EXTENSION_NOT_PRESENT;
        }
        extensions.push(name);
    }
    let mut guard = lock();
    if guard.is_some() {
        return R::ERROR_LIMIT_REACHED;
    }
    let Some(mut conn) = Conn::open() else {
        return R::ERROR_RUNTIME_UNAVAILABLE;
    };
    let mut flags = 0;
    if extensions.iter().any(|e| e == "XR_MND_headless") {
        flags |= proto::HEADLESS;
    }
    if extensions
        .iter()
        .any(|e| e.contains("opengl") || e.contains("egl"))
    {
        flags |= proto::OPENGL;
    }
    if extensions.iter().any(|e| e.contains("vulkan")) {
        flags |= proto::VULKAN;
    }
    let hello = proto::Hello {
        version: proto::VERSION,
        app: read_str(&info.application_info.application_name),
        engine: read_str(&info.application_info.engine_name),
        flags,
        extensions,
    };
    if !conn.send(&Msg::Hello(hello.clone())) {
        return R::ERROR_RUNTIME_UNAVAILABLE;
    }
    // Handles count up from a number no path or system id has, so a mixed-up handle is caught.
    *guard = Some(Runtime {
        instance: 0x1000,
        conn,
        hello,
        system: None,
        paths: Vec::new(),
        events: VecDeque::new(),
        session: None,
        next: 0x1000,
        action_sets: Vec::new(),
        actions: HashMap::new(),
        profiles: Vec::new(),
        vulkan: None,
    });
    *out = xr::Instance::from_raw(0x1000);
    R::SUCCESS
}

unsafe extern "system" fn destroy_instance(instance: xr::Instance) -> R {
    let mut guard = lock();
    let rt = runtime!(guard, instance);
    rt.conn.send(&Msg::Bye);
    *guard = None;
    R::SUCCESS
}

unsafe extern "system" fn get_instance_properties(
    instance: xr::Instance,
    out: *mut xr::InstanceProperties,
) -> R {
    let mut guard = lock();
    let _ = runtime!(guard, instance);
    if out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    (*out).runtime_version = xr::Version::new(0, 1, 0);
    copy_str(&mut (*out).runtime_name, RUNTIME_NAME);
    R::SUCCESS
}

fn openxr_state(s: State) -> xr::SessionState {
    match s {
        State::Idle => xr::SessionState::IDLE,
        State::Ready => xr::SessionState::READY,
        State::Synchronized => xr::SessionState::SYNCHRONIZED,
        State::Visible => xr::SessionState::VISIBLE,
        State::Focused => xr::SessionState::FOCUSED,
        State::Stopping => xr::SessionState::STOPPING,
        State::LossPending => xr::SessionState::LOSS_PENDING,
        State::Exiting => xr::SessionState::EXITING,
    }
}

unsafe extern "system" fn poll_event(instance: xr::Instance, out: *mut xr::EventDataBuffer) -> R {
    let mut guard = lock();
    let rt = runtime!(guard, instance);
    if out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    rt.pump();
    let Some((session, state)) = rt.events.pop_front() else {
        return R::EVENT_UNAVAILABLE;
    };
    let event = out.cast::<xr::EventDataSessionStateChanged>();
    (*event).ty = xr::StructureType::EVENT_DATA_SESSION_STATE_CHANGED;
    (*event).next = std::ptr::null();
    (*event).session = xr::Session::from_raw(session);
    (*event).state = openxr_state(state);
    (*event).time = xr::Time::from_nanos(now());
    R::SUCCESS
}

unsafe extern "system" fn result_to_string(_: xr::Instance, value: R, out: *mut c_char) -> R {
    if out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    let mut buf = [0 as c_char; xr::MAX_RESULT_STRING_SIZE];
    copy_str(&mut buf, &format!("{value:?}"));
    std::ptr::copy_nonoverlapping(buf.as_ptr(), out, buf.len());
    R::SUCCESS
}

unsafe extern "system" fn structure_type_to_string(
    _: xr::Instance,
    value: xr::StructureType,
    out: *mut c_char,
) -> R {
    if out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    let mut buf = [0 as c_char; xr::MAX_STRUCTURE_NAME_SIZE];
    copy_str(&mut buf, &format!("{value:?}"));
    std::ptr::copy_nonoverlapping(buf.as_ptr(), out, buf.len());
    R::SUCCESS
}

unsafe extern "system" fn get_system(
    instance: xr::Instance,
    info: *const xr::SystemGetInfo,
    out: *mut xr::SystemId,
) -> R {
    let inbox = {
        let mut guard = lock();
        let rt = runtime!(guard, instance);
        if info.is_null() || out.is_null() {
            return R::ERROR_VALIDATION_FAILURE;
        }
        if (*info).form_factor != xr::FormFactor::HEAD_MOUNTED_DISPLAY {
            return R::ERROR_FORM_FACTOR_UNSUPPORTED;
        }
        if rt.system.is_some() {
            None
        } else {
            Some(rt.conn.inbox.clone())
        }
    };
    // Outside the lock: the host may take a moment, and other threads may call in meanwhile.
    let answer = inbox.and_then(|inbox| Conn::wait(&inbox, SYSTEM_WAIT, |i| i.system.take()));
    let mut guard = lock();
    let rt = runtime!(guard, instance);
    if let Some(answer) = answer {
        rt.system = Some(answer);
    }
    match &rt.system {
        Some(s)
            if s.ok
                && s.width > 0
                && s.height > 0
                && s.width <= frame::MAX_EYE
                && s.height <= frame::MAX_EYE =>
        {
            *out = xr::SystemId::from_raw(SYSTEM_ID);
            R::SUCCESS
        }
        _ => R::ERROR_FORM_FACTOR_UNAVAILABLE,
    }
}

macro_rules! system {
    ($rt:ident, $id:expr) => {
        match &$rt.system {
            Some(s) if $id.into_raw() == SYSTEM_ID => s.clone(),
            _ => return R::ERROR_SYSTEM_INVALID,
        }
    };
}

unsafe extern "system" fn get_system_properties(
    instance: xr::Instance,
    id: xr::SystemId,
    out: *mut xr::SystemProperties,
) -> R {
    let mut guard = lock();
    let rt = runtime!(guard, instance);
    let _ = system!(rt, id);
    if out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    let out = &mut *out;
    out.system_id = id;
    out.vendor_id = 0;
    copy_str(&mut out.system_name, "Selkie headset");
    out.graphics_properties = xr::SystemGraphicsProperties {
        max_swapchain_image_height: frame::MAX_EYE,
        max_swapchain_image_width: frame::MAX_EYE,
        max_layer_count: 1,
    };
    out.tracking_properties = xr::SystemTrackingProperties {
        orientation_tracking: xr::TRUE,
        position_tracking: xr::TRUE,
    };
    R::SUCCESS
}

unsafe extern "system" fn enumerate_view_configurations(
    instance: xr::Instance,
    id: xr::SystemId,
    capacity: u32,
    count: *mut u32,
    out: *mut xr::ViewConfigurationType,
) -> R {
    let mut guard = lock();
    let rt = runtime!(guard, instance);
    let _ = system!(rt, id);
    list(capacity, count, out, 1, |_, p| {
        *p = xr::ViewConfigurationType::PRIMARY_STEREO
    })
}

unsafe extern "system" fn get_view_configuration_properties(
    instance: xr::Instance,
    id: xr::SystemId,
    ty: xr::ViewConfigurationType,
    out: *mut xr::ViewConfigurationProperties,
) -> R {
    let mut guard = lock();
    let rt = runtime!(guard, instance);
    let _ = system!(rt, id);
    if ty != xr::ViewConfigurationType::PRIMARY_STEREO {
        return R::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED;
    }
    if out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    (*out).view_configuration_type = ty;
    (*out).fov_mutable = xr::FALSE;
    R::SUCCESS
}

unsafe extern "system" fn enumerate_view_configuration_views(
    instance: xr::Instance,
    id: xr::SystemId,
    ty: xr::ViewConfigurationType,
    capacity: u32,
    count: *mut u32,
    out: *mut xr::ViewConfigurationView,
) -> R {
    let mut guard = lock();
    let rt = runtime!(guard, instance);
    let system = system!(rt, id);
    if ty != xr::ViewConfigurationType::PRIMARY_STEREO {
        return R::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED;
    }
    list(capacity, count, out, 2, |_, p| {
        (*p).recommended_image_rect_width = system.width;
        (*p).max_image_rect_width = frame::MAX_EYE;
        (*p).recommended_image_rect_height = system.height;
        (*p).max_image_rect_height = frame::MAX_EYE;
        (*p).recommended_swapchain_sample_count = 1;
        (*p).max_swapchain_sample_count = 1;
    })
}

unsafe extern "system" fn enumerate_environment_blend_modes(
    instance: xr::Instance,
    id: xr::SystemId,
    ty: xr::ViewConfigurationType,
    capacity: u32,
    count: *mut u32,
    out: *mut xr::EnvironmentBlendMode,
) -> R {
    let mut guard = lock();
    let rt = runtime!(guard, instance);
    let _ = system!(rt, id);
    if ty != xr::ViewConfigurationType::PRIMARY_STEREO {
        return R::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED;
    }
    list(capacity, count, out, 1, |_, p| {
        *p = xr::EnvironmentBlendMode::OPAQUE
    })
}

unsafe extern "system" fn string_to_path(
    instance: xr::Instance,
    s: *const c_char,
    out: *mut xr::Path,
) -> R {
    let mut guard = lock();
    let rt = runtime!(guard, instance);
    if s.is_null() || out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    let Ok(s) = CStr::from_ptr(s).to_str() else {
        return R::ERROR_PATH_FORMAT_INVALID;
    };
    let fine = s.starts_with('/')
        && s.len() < xr::MAX_PATH_LENGTH
        && !s.ends_with('/')
        && !s.contains("//")
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_./".contains(&b));
    if !fine {
        return R::ERROR_PATH_FORMAT_INVALID;
    }
    *out = rt.path(s);
    R::SUCCESS
}

unsafe extern "system" fn path_to_string(
    instance: xr::Instance,
    path: xr::Path,
    capacity: u32,
    count: *mut u32,
    out: *mut c_char,
) -> R {
    let mut guard = lock();
    let rt = runtime!(guard, instance);
    let Some(s) = rt.path_str(path) else {
        return R::ERROR_PATH_INVALID;
    };
    let bytes: Vec<u8> = s.bytes().chain([0]).collect();
    list(capacity, count, out, bytes.len(), |i, p| {
        *p = bytes[i] as c_char
    })
}

unsafe extern "system" fn get_opengl_graphics_requirements(
    instance: xr::Instance,
    id: xr::SystemId,
    out: *mut xr::GraphicsRequirementsOpenGLKHR,
) -> R {
    let mut guard = lock();
    let rt = runtime!(guard, instance);
    let _ = system!(rt, id);
    if out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    // Framebuffer objects are all it needs, core since 3.0.
    (*out).min_api_version_supported = xr::Version::new(3, 0, 0);
    (*out).max_api_version_supported = xr::Version::new(4, 6, 0);
    R::SUCCESS
}

/// The Vulkan extensions the runtime needs of the app's instance or device, as a list with spaces: none.
unsafe extern "system" fn get_vulkan_extensions(
    instance: xr::Instance,
    id: xr::SystemId,
    capacity: u32,
    count: *mut u32,
    out: *mut c_char,
) -> R {
    let mut guard = lock();
    let rt = runtime!(guard, instance);
    let _ = system!(rt, id);
    list(capacity, count, out, 1, |_, p| *p = 0)
}

unsafe extern "system" fn get_vulkan_graphics_requirements(
    instance: xr::Instance,
    id: xr::SystemId,
    out: *mut xr::GraphicsRequirementsVulkanKHR,
) -> R {
    let mut guard = lock();
    let rt = runtime!(guard, instance);
    let _ = system!(rt, id);
    if out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    (*out).min_api_version_supported = xr::Version::new(1, 0, 0);
    (*out).max_api_version_supported = xr::Version::new(1, 4, 0);
    R::SUCCESS
}

unsafe extern "system" fn get_vulkan_graphics_device(
    instance: xr::Instance,
    id: xr::SystemId,
    vulkan: xr::platform::VkInstance,
    out: *mut xr::platform::VkPhysicalDevice,
) -> R {
    let mut guard = lock();
    let rt = runtime!(guard, instance);
    let _ = system!(rt, id);
    if vulkan.is_null() || out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    let loader = rt.vulkan.map(|(l, _)| l).or_else(vk::system_loader);
    match loader.and_then(|l| vk::graphics_device(l, vulkan)) {
        Some(device) => {
            *out = device;
            R::SUCCESS
        }
        None => R::ERROR_RUNTIME_FAILURE,
    }
}

unsafe extern "system" fn get_vulkan_graphics_device2(
    instance: xr::Instance,
    info: *const xr::VulkanGraphicsDeviceGetInfoKHR,
    out: *mut xr::platform::VkPhysicalDevice,
) -> R {
    if info.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    get_vulkan_graphics_device(instance, (*info).system_id, (*info).vulkan_instance, out)
}

unsafe extern "system" fn create_vulkan_instance(
    instance: xr::Instance,
    info: *const xr::VulkanInstanceCreateInfoKHR,
    out: *mut xr::platform::VkInstance,
    result: *mut xr::platform::VkResult,
) -> R {
    let mut guard = lock();
    let rt = runtime!(guard, instance);
    if info.is_null() || out.is_null() || result.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    let info = &*info;
    let _ = system!(rt, info.system_id);
    let Some(loader) = info.pfn_get_instance_proc_addr else {
        return R::ERROR_VALIDATION_FAILURE;
    };
    if info.vulkan_create_info.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    match vk::create_instance(loader, info.vulkan_create_info, info.vulkan_allocator, out) {
        Some(r) => {
            *result = r;
            if r == 0 {
                rt.vulkan = Some((loader, *out));
            }
            // What Vulkan said is in `result`; OpenXR's own answer is that it was asked.
            R::SUCCESS
        }
        None => R::ERROR_RUNTIME_FAILURE,
    }
}

unsafe extern "system" fn create_vulkan_device(
    instance: xr::Instance,
    info: *const xr::VulkanDeviceCreateInfoKHR,
    out: *mut xr::platform::VkDevice,
    result: *mut xr::platform::VkResult,
) -> R {
    let mut guard = lock();
    let rt = runtime!(guard, instance);
    if info.is_null() || out.is_null() || result.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    let info = &*info;
    let _ = system!(rt, info.system_id);
    if info.vulkan_physical_device.is_null() || info.vulkan_create_info.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    // The physical device came from the instance made through here.
    let (Some(loader), Some((_, vulkan))) = (info.pfn_get_instance_proc_addr, rt.vulkan) else {
        return R::ERROR_VALIDATION_FAILURE;
    };
    let made = vk::create_device(
        loader,
        vulkan,
        info.vulkan_physical_device,
        info.vulkan_create_info,
        info.vulkan_allocator,
        out,
    );
    match made {
        Some(r) => {
            *result = r;
            R::SUCCESS
        }
        None => R::ERROR_RUNTIME_FAILURE,
    }
}

unsafe extern "system" fn create_session(
    instance: xr::Instance,
    info: *const xr::SessionCreateInfo,
    out: *mut xr::Session,
) -> R {
    let mut guard = lock();
    let rt = runtime!(guard, instance);
    if info.is_null() || out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    let _ = system!(rt, (*info).system_id);
    if rt.session.is_some() {
        return R::ERROR_LIMIT_REACHED;
    }
    // Which window system the app's context belongs to doesn't matter here: the runtime only ever
    // uses the context that is current on the app's own thread.
    let mut opengl = false;
    let mut vulkan = None;
    let mut next = (*info).next.cast::<xr::BaseInStructure>();
    while !next.is_null() {
        let ty = (*next).ty;
        opengl |= ty == xr::StructureType::GRAPHICS_BINDING_OPENGL_XLIB_KHR
            || ty == xr::StructureType::GRAPHICS_BINDING_OPENGL_XCB_KHR
            || ty == xr::StructureType::GRAPHICS_BINDING_OPENGL_WAYLAND_KHR
            || ty == xr::StructureType::GRAPHICS_BINDING_EGL_MNDX;
        if ty == xr::StructureType::GRAPHICS_BINDING_VULKAN_KHR {
            vulkan = Some(&*next.cast::<xr::GraphicsBindingVulkanKHR>());
        }
        next = (*next).next;
    }
    let graphics: Option<Box<dyn Graphics>> = if let Some(binding) = vulkan {
        let loader = rt.vulkan.map(|(l, _)| l).or_else(vk::system_loader);
        match loader.and_then(|l| vk::Vulkan::new(l, binding)) {
            Some(v) => Some(Box::new(v)),
            None => return R::ERROR_GRAPHICS_DEVICE_INVALID,
        }
    } else if opengl {
        let test = TEST_GL.lock().unwrap_or_else(|e| e.into_inner()).take();
        match test.or_else(|| gl::RealGl::load().map(|g| Box::new(g) as Box<dyn Graphics>)) {
            Some(g) => Some(g),
            None => return R::ERROR_GRAPHICS_DEVICE_INVALID,
        }
    } else if rt.hello.flags & proto::HEADLESS != 0 {
        None
    } else {
        return R::ERROR_GRAPHICS_DEVICE_INVALID;
    };
    let handle = rt.id();
    rt.session = Some(Session {
        handle,
        life: Life::default(),
        graphics,
        spaces: HashMap::new(),
        chains: HashMap::new(),
        frame: None,
        waited: false,
        begun: false,
        attached: false,
    });
    rt.events.push_back((handle, State::Idle));
    // The host asks the user now; its answer arrives as a state.
    let profiles = rt.profiles.clone();
    rt.conn.send(&Msg::Session(profiles));
    *out = xr::Session::from_raw(handle);
    R::SUCCESS
}

unsafe extern "system" fn destroy_session(session: xr::Session) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    let s = session!(rt, session);
    if let Some(g) = &s.graphics {
        for chain in s.chains.values() {
            for i in &chain.images {
                g.delete(*i);
            }
        }
    }
    rt.session = None;
    rt.events.retain(|(h, _)| *h != session.into_raw());
    rt.conn.send(&Msg::Ended);
    R::SUCCESS
}

unsafe extern "system" fn begin_session(
    session: xr::Session,
    info: *const xr::SessionBeginInfo,
) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    rt.pump();
    let s = session!(rt, session);
    if info.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    if (*info).primary_view_configuration_type != xr::ViewConfigurationType::PRIMARY_STEREO {
        return R::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED;
    }
    if s.life.running {
        return R::ERROR_SESSION_RUNNING;
    }
    if s.life.state != State::Ready {
        return R::ERROR_SESSION_NOT_READY;
    }
    s.life.running = true;
    rt.pump();
    R::SUCCESS
}

unsafe extern "system" fn end_session(session: xr::Session) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    rt.pump();
    let s = session!(rt, session);
    if !s.life.running {
        return R::ERROR_SESSION_NOT_RUNNING;
    }
    if s.life.state != State::Stopping {
        return R::ERROR_SESSION_NOT_STOPPING;
    }
    s.life.running = false;
    s.waited = false;
    s.begun = false;
    rt.pump();
    R::SUCCESS
}

unsafe extern "system" fn request_exit_session(session: xr::Session) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    let s = session!(rt, session);
    if !s.life.running {
        return R::ERROR_SESSION_NOT_RUNNING;
    }
    s.life.target = Some(Target::Exit);
    rt.pump();
    R::SUCCESS
}

unsafe extern "system" fn enumerate_reference_spaces(
    session: xr::Session,
    capacity: u32,
    count: *mut u32,
    out: *mut xr::ReferenceSpaceType,
) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    let _ = session!(rt, session);
    let kinds = [xr::ReferenceSpaceType::VIEW, xr::ReferenceSpaceType::LOCAL];
    list(capacity, count, out, kinds.len(), |i, p| *p = kinds[i])
}

unsafe extern "system" fn create_reference_space(
    session: xr::Session,
    info: *const xr::ReferenceSpaceCreateInfo,
    out: *mut xr::Space,
) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    if info.is_null() || out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    let kind = (*info).reference_space_type;
    if kind != xr::ReferenceSpaceType::VIEW && kind != xr::ReferenceSpaceType::LOCAL {
        return R::ERROR_REFERENCE_SPACE_UNSUPPORTED;
    }
    let offset = pose(&(*info).pose_in_reference_space);
    if !offset.valid() {
        return R::ERROR_POSE_INVALID;
    }
    let id = rt.id();
    let s = session!(rt, session);
    s.spaces.insert(id, SpaceKind::Reference(kind, offset));
    *out = xr::Space::from_raw(id);
    R::SUCCESS
}

unsafe extern "system" fn get_reference_space_bounds_rect(
    session: xr::Session,
    _: xr::ReferenceSpaceType,
    out: *mut xr::Extent2Df,
) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    let _ = session!(rt, session);
    if out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    *out = xr::Extent2Df {
        width: 0.0,
        height: 0.0,
    };
    R::SPACE_BOUNDS_UNAVAILABLE
}

unsafe extern "system" fn create_action_space(
    session: xr::Session,
    info: *const xr::ActionSpaceCreateInfo,
    out: *mut xr::Space,
) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    if info.is_null() || out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    if rt.actions.get(&(*info).action.into_raw()) != Some(&xr::ActionType::POSE_INPUT) {
        return R::ERROR_ACTION_TYPE_MISMATCH;
    }
    let id = rt.id();
    let s = session!(rt, session);
    s.spaces.insert(id, SpaceKind::Action);
    *out = xr::Space::from_raw(id);
    R::SUCCESS
}

unsafe extern "system" fn destroy_space(space: xr::Space) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    match rt
        .session
        .as_mut()
        .and_then(|s| s.spaces.remove(&space.into_raw()))
    {
        Some(_) => R::SUCCESS,
        None => R::ERROR_HANDLE_INVALID,
    }
}

unsafe extern "system" fn locate_space(
    space: xr::Space,
    base: xr::Space,
    _: xr::Time,
    out: *mut xr::SpaceLocation,
) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    let Some(s) = rt.session.as_ref() else {
        return R::ERROR_HANDLE_INVALID;
    };
    if out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    let (a, b) = match (s.world_from(space), s.world_from(base)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => return e,
    };
    (*out).location_flags = xr::SpaceLocationFlags::EMPTY;
    (*out).pose = posef(&Pose::IDENTITY);
    if let (Some((a, tracked_a)), Some((b, tracked_b))) = (a, b) {
        (*out).pose = posef(&b.inverse().then(&a));
        (*out).location_flags =
            xr::SpaceLocationFlags::ORIENTATION_VALID | xr::SpaceLocationFlags::POSITION_VALID;
        if tracked_a && tracked_b {
            (*out).location_flags |= xr::SpaceLocationFlags::ORIENTATION_TRACKED
                | xr::SpaceLocationFlags::POSITION_TRACKED;
        }
    }
    R::SUCCESS
}

unsafe extern "system" fn locate_views(
    session: xr::Session,
    info: *const xr::ViewLocateInfo,
    state: *mut xr::ViewState,
    capacity: u32,
    count: *mut u32,
    out: *mut xr::View,
) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    let s = session!(rt, session);
    if info.is_null() || state.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    if (*info).view_configuration_type != xr::ViewConfigurationType::PRIMARY_STEREO {
        return R::ERROR_VIEW_CONFIGURATION_TYPE_UNSUPPORTED;
    }
    let base = match s.world_from((*info).space) {
        Ok(b) => b,
        Err(e) => return e,
    };
    (*state).view_state_flags = xr::ViewStateFlags::EMPTY;
    let located = match (&s.frame, base) {
        (Some(f), Some((base, _))) => {
            (*state).view_state_flags =
                xr::ViewStateFlags::ORIENTATION_VALID | xr::ViewStateFlags::POSITION_VALID;
            if f.tracked {
                (*state).view_state_flags |=
                    xr::ViewStateFlags::ORIENTATION_TRACKED | xr::ViewStateFlags::POSITION_TRACKED;
            }
            let inv = base.inverse();
            Some([
                (inv.then(&f.eyes[0].pose), f.eyes[0].fov),
                (inv.then(&f.eyes[1].pose), f.eyes[1].fov),
            ])
        }
        _ => None,
    };
    list(capacity, count, out, 2, |i, p| {
        let (eye, fov) = located
            .map(|l| l[i])
            .unwrap_or((Pose::IDENTITY, [-0.7, 0.7, 0.7, -0.7]));
        (*p).pose = posef(&eye);
        (*p).fov = xr::Fovf {
            angle_left: fov[0],
            angle_right: fov[1],
            angle_up: fov[2],
            angle_down: fov[3],
        };
    })
}

unsafe extern "system" fn enumerate_swapchain_formats(
    session: xr::Session,
    capacity: u32,
    count: *mut u32,
    out: *mut i64,
) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    let s = session!(rt, session);
    let formats = s.graphics.as_ref().map_or(&[][..], |g| g.formats());
    list(capacity, count, out, formats.len(), |i, p| *p = formats[i])
}

unsafe extern "system" fn create_swapchain(
    session: xr::Session,
    info: *const xr::SwapchainCreateInfo,
    out: *mut xr::Swapchain,
) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    if info.is_null() || out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    let info = &*info;
    let id = rt.id();
    let s = session!(rt, session);
    let Some(g) = &s.graphics else {
        return R::ERROR_FEATURE_UNSUPPORTED;
    };
    if !g.formats().contains(&info.format) {
        return R::ERROR_SWAPCHAIN_FORMAT_UNSUPPORTED;
    }
    if info.face_count != 1
        || info.array_size == 0
        || info.array_size > g.max_layers()
        || info.sample_count != 1
    {
        return R::ERROR_FEATURE_UNSUPPORTED;
    }
    if info.width == 0
        || info.height == 0
        || info.width > frame::MAX_EYE * 2
        || info.height > frame::MAX_EYE
    {
        return R::ERROR_SWAPCHAIN_RECT_INVALID;
    }
    let spec = Spec {
        format: info.format,
        width: info.width,
        height: info.height,
        layers: info.array_size,
        usage: info.usage_flags.into_raw(),
    };
    let mut images = Vec::new();
    for _ in 0..IMAGES {
        match g.create(&spec) {
            0 => {
                images.iter().for_each(|i| g.delete(*i));
                return R::ERROR_RUNTIME_FAILURE;
            }
            i => images.push(i),
        }
    }
    s.chains.insert(
        id,
        Chain {
            spec,
            images,
            next: 0,
            held: VecDeque::new(),
            pixels: vec![0; spec.bytes()],
            drawn: false,
        },
    );
    *out = xr::Swapchain::from_raw(id);
    R::SUCCESS
}

macro_rules! chain {
    ($rt:ident, $handle:expr) => {
        match $rt
            .session
            .as_mut()
            .and_then(|s| Some((s.chains.get_mut(&$handle.into_raw())?, &s.graphics)))
        {
            Some(c) => c,
            None => return R::ERROR_HANDLE_INVALID,
        }
    };
}

unsafe extern "system" fn destroy_swapchain(chain: xr::Swapchain) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    let Some(s) = rt.session.as_mut() else {
        return R::ERROR_HANDLE_INVALID;
    };
    let Some(c) = s.chains.remove(&chain.into_raw()) else {
        return R::ERROR_HANDLE_INVALID;
    };
    if let Some(g) = &s.graphics {
        c.images.iter().for_each(|i| g.delete(*i));
    }
    R::SUCCESS
}

unsafe extern "system" fn enumerate_swapchain_images(
    chain: xr::Swapchain,
    capacity: u32,
    count: *mut u32,
    out: *mut xr::SwapchainImageBaseHeader,
) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    let (c, g) = chain!(rt, chain);
    let vulkan = g.as_ref().is_some_and(|g| g.top_first());
    list(capacity, count, out, c.images.len(), |i, _| match vulkan {
        true => (*out.cast::<xr::SwapchainImageVulkanKHR>().add(i)).image = c.images[i],
        false => (*out.cast::<xr::SwapchainImageOpenGLKHR>().add(i)).image = c.images[i] as u32,
    })
}

unsafe extern "system" fn acquire_swapchain_image(
    chain: xr::Swapchain,
    _: *const xr::SwapchainImageAcquireInfo,
    out: *mut u32,
) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    let (c, g) = chain!(rt, chain);
    if out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    if c.held.len() >= c.images.len() {
        return R::ERROR_CALL_ORDER_INVALID;
    }
    let i = c.next;
    if g.as_ref().is_some_and(|g| !g.acquire(c.images[i])) {
        return R::ERROR_RUNTIME_FAILURE;
    }
    c.next = (c.next + 1) % c.images.len();
    c.held.push_back(i);
    *out = i as u32;
    R::SUCCESS
}

unsafe extern "system" fn wait_swapchain_image(
    chain: xr::Swapchain,
    _: *const xr::SwapchainImageWaitInfo,
) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    let (c, _) = chain!(rt, chain);
    if c.held.is_empty() {
        R::ERROR_CALL_ORDER_INVALID
    } else {
        R::SUCCESS
    }
}

unsafe extern "system" fn release_swapchain_image(
    chain: xr::Swapchain,
    _: *const xr::SwapchainImageReleaseInfo,
) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    let (c, g) = chain!(rt, chain);
    let Some(i) = c.held.pop_front() else {
        return R::ERROR_CALL_ORDER_INVALID;
    };
    // The app has just drawn into it, and has its OpenGL context current or leaves its Vulkan queue
    // alone: the one moment the pixels can be had.
    if let Some(g) = g {
        c.drawn = g.read(c.images[i], &c.spec, &mut c.pixels);
    }
    R::SUCCESS
}

unsafe extern "system" fn wait_frame(
    session: xr::Session,
    _: *const xr::FrameWaitInfo,
    out: *mut xr::FrameState,
) -> R {
    let (inbox, last) = {
        let mut guard = lock();
        let rt = any!(guard);
        rt.pump();
        let s = session!(rt, session);
        if out.is_null() {
            return R::ERROR_VALIDATION_FAILURE;
        }
        if !s.life.running {
            return R::ERROR_SESSION_NOT_RUNNING;
        }
        let last = s.frame.clone();
        if !rt.conn.send(&Msg::Wait) {
            rt.pump();
        }
        (rt.conn.inbox.clone(), last)
    };
    // The host answers when the display is ready for the next frame; that wait is the app's pacing.
    let answer = Conn::wait(&inbox, FRAME_WAIT, |i| i.frame.take());
    let mut guard = lock();
    let rt = any!(guard);
    rt.pump();
    let s = session!(rt, session);
    // A host that is slow or gone: the app keeps its loop going and draws nothing.
    let frame = answer.unwrap_or_else(|| {
        let mut f = last.unwrap_or(proto::Frame {
            time: 0,
            period: 16_666_667,
            render: false,
            tracked: false,
            head: Pose::IDENTITY,
            eyes: [proto::Eye {
                pose: Pose::IDENTITY,
                fov: [-0.7, 0.7, 0.7, -0.7],
            }; 2],
        });
        f.time = now() + f.period;
        f.render = false;
        f
    });
    (*out).predicted_display_time = xr::Time::from_nanos(frame.time.max(1));
    (*out).predicted_display_period = xr::Duration::from_nanos(frame.period.max(1));
    (*out).should_render = (frame.render && s.life.shown()).into();
    let sane = frame.head.valid()
        && frame
            .eyes
            .iter()
            .all(|e| e.pose.valid() && e.fov.iter().all(|a| a.is_finite()));
    if sane {
        s.frame = Some(frame);
    }
    s.waited = true;
    R::SUCCESS
}

unsafe extern "system" fn begin_frame(session: xr::Session, _: *const xr::FrameBeginInfo) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    let s = session!(rt, session);
    if !s.life.running {
        return R::ERROR_SESSION_NOT_RUNNING;
    }
    if !s.waited {
        return R::ERROR_CALL_ORDER_INVALID;
    }
    s.waited = false;
    let discarded = std::mem::replace(&mut s.begun, true);
    if discarded {
        R::FRAME_DISCARDED
    } else {
        R::SUCCESS
    }
}

unsafe extern "system" fn end_frame(session: xr::Session, info: *const xr::FrameEndInfo) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    if info.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    let info = &*info;
    let s = session!(rt, session);
    if !s.life.running {
        return R::ERROR_SESSION_NOT_RUNNING;
    }
    if !s.begun {
        return R::ERROR_CALL_ORDER_INVALID;
    }
    if info.environment_blend_mode != xr::EnvironmentBlendMode::OPAQUE {
        return R::ERROR_ENVIRONMENT_BLEND_MODE_UNSUPPORTED;
    }
    s.begun = false;
    let top_first = s.graphics.as_ref().is_some_and(|g| g.top_first());
    let mut image = None;
    for i in 0..info.layer_count as usize {
        let layer = *info.layers.add(i);
        if layer.is_null() || (*layer).ty != xr::StructureType::COMPOSITION_LAYER_PROJECTION {
            continue;
        }
        let layer = &*layer.cast::<xr::CompositionLayerProjection>();
        if layer.view_count != 2 || layer.views.is_null() {
            return R::ERROR_VALIDATION_FAILURE;
        }
        let views = std::slice::from_raw_parts(layer.views, 2);
        let mut eyes = Vec::new();
        for v in views {
            let Some(c) = s.chains.get(&v.sub_image.swapchain.into_raw()) else {
                return R::ERROR_HANDLE_INVALID;
            };
            let layer = v.sub_image.image_array_index;
            if layer >= c.spec.layers {
                return R::ERROR_VALIDATION_FAILURE;
            }
            let r = v.sub_image.image_rect;
            if c.drawn {
                eyes.push(EyeImage {
                    pixels: &c.pixels[c.spec.layer_bytes() * layer as usize..],
                    width: c.spec.width,
                    height: c.spec.height,
                    top_first,
                    rect: (r.offset.x, r.offset.y, r.extent.width, r.extent.height),
                });
            }
        }
        if let Ok(eyes) = <[EyeImage; 2]>::try_from(eyes) {
            match frame::side_by_side(eyes) {
                Some(done) => image = Some(done),
                None => return R::ERROR_SWAPCHAIN_RECT_INVALID,
            }
        }
        break;
    }
    let shown = s.life.shown();
    let (width, height, pixels) = image.filter(|_| shown).unwrap_or((0, 0, Vec::new()));
    rt.conn.send(&Msg::Submit {
        width,
        height,
        time: info.display_time.as_nanos(),
        pixels,
    });
    R::SUCCESS
}

// Actions: an app can describe its input, and is told that none of it is there.

unsafe extern "system" fn create_action_set(
    instance: xr::Instance,
    info: *const xr::ActionSetCreateInfo,
    out: *mut xr::ActionSet,
) -> R {
    let mut guard = lock();
    let rt = runtime!(guard, instance);
    if info.is_null() || out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    let id = rt.id();
    rt.action_sets.push(id);
    *out = xr::ActionSet::from_raw(id);
    R::SUCCESS
}

unsafe extern "system" fn destroy_action_set(set: xr::ActionSet) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    let before = rt.action_sets.len();
    rt.action_sets.retain(|s| *s != set.into_raw());
    if rt.action_sets.len() == before {
        R::ERROR_HANDLE_INVALID
    } else {
        R::SUCCESS
    }
}

unsafe extern "system" fn create_action(
    set: xr::ActionSet,
    info: *const xr::ActionCreateInfo,
    out: *mut xr::Action,
) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    if info.is_null() || out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    if !rt.action_sets.contains(&set.into_raw()) {
        return R::ERROR_HANDLE_INVALID;
    }
    if rt.session.as_ref().is_some_and(|s| s.attached) {
        return R::ERROR_ACTIONSETS_ALREADY_ATTACHED;
    }
    let id = rt.id();
    rt.actions.insert(id, (*info).action_type);
    *out = xr::Action::from_raw(id);
    R::SUCCESS
}

unsafe extern "system" fn destroy_action(action: xr::Action) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    match rt.actions.remove(&action.into_raw()) {
        Some(_) => R::SUCCESS,
        None => R::ERROR_HANDLE_INVALID,
    }
}

unsafe extern "system" fn suggest_interaction_profile_bindings(
    instance: xr::Instance,
    info: *const xr::InteractionProfileSuggestedBinding,
) -> R {
    let mut guard = lock();
    let rt = runtime!(guard, instance);
    if info.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    let Some(profile) = rt.path_str((*info).interaction_profile).map(str::to_string) else {
        return R::ERROR_PATH_INVALID;
    };
    if !profile.starts_with("/interaction_profiles/") {
        return R::ERROR_PATH_UNSUPPORTED;
    }
    if !rt.profiles.contains(&profile) {
        rt.profiles.push(profile);
    }
    R::SUCCESS
}

unsafe extern "system" fn attach_session_action_sets(
    session: xr::Session,
    info: *const xr::SessionActionSetsAttachInfo,
) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    let s = session!(rt, session);
    if info.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    if std::mem::replace(&mut s.attached, true) {
        return R::ERROR_ACTIONSETS_ALREADY_ATTACHED;
    }
    R::SUCCESS
}

unsafe extern "system" fn get_current_interaction_profile(
    session: xr::Session,
    _: xr::Path,
    out: *mut xr::InteractionProfileState,
) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    let s = session!(rt, session);
    if out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    if !s.attached {
        return R::ERROR_ACTIONSET_NOT_ATTACHED;
    }
    (*out).interaction_profile = xr::Path::NULL;
    R::SUCCESS
}

macro_rules! action_state {
    ($name:ident, $state:ty, $kind:expr, |$out:ident| $clear:block) => {
        unsafe extern "system" fn $name(session: xr::Session, info: *const xr::ActionStateGetInfo, $out: *mut $state) -> R {
            let mut guard = lock();
            let rt = any!(guard);
            if info.is_null() || $out.is_null() {
                return R::ERROR_VALIDATION_FAILURE;
            }
            match rt.actions.get(&(*info).action.into_raw()) {
                None => return R::ERROR_HANDLE_INVALID,
                Some(kind) if *kind != $kind => return R::ERROR_ACTION_TYPE_MISMATCH,
                Some(_) => {}
            }
            let s = session!(rt, session);
            if !s.attached {
                return R::ERROR_ACTIONSET_NOT_ATTACHED;
            }
            $clear
            R::SUCCESS
        }
    };
}

action_state!(
    get_action_state_boolean,
    xr::ActionStateBoolean,
    xr::ActionType::BOOLEAN_INPUT,
    |out| {
        (*out).current_state = xr::FALSE;
        (*out).changed_since_last_sync = xr::FALSE;
        (*out).last_change_time = xr::Time::from_nanos(0);
        (*out).is_active = xr::FALSE;
    }
);
action_state!(
    get_action_state_float,
    xr::ActionStateFloat,
    xr::ActionType::FLOAT_INPUT,
    |out| {
        (*out).current_state = 0.0;
        (*out).changed_since_last_sync = xr::FALSE;
        (*out).last_change_time = xr::Time::from_nanos(0);
        (*out).is_active = xr::FALSE;
    }
);
action_state!(
    get_action_state_vector2f,
    xr::ActionStateVector2f,
    xr::ActionType::VECTOR2F_INPUT,
    |out| {
        (*out).current_state = xr::Vector2f { x: 0.0, y: 0.0 };
        (*out).changed_since_last_sync = xr::FALSE;
        (*out).last_change_time = xr::Time::from_nanos(0);
        (*out).is_active = xr::FALSE;
    }
);
action_state!(
    get_action_state_pose,
    xr::ActionStatePose,
    xr::ActionType::POSE_INPUT,
    |out| {
        (*out).is_active = xr::FALSE;
    }
);

unsafe extern "system" fn sync_actions(
    session: xr::Session,
    info: *const xr::ActionsSyncInfo,
) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    let s = session!(rt, session);
    if info.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    if !s.attached {
        return R::ERROR_ACTIONSET_NOT_ATTACHED;
    }
    if s.life.state == State::Focused {
        R::SUCCESS
    } else {
        R::SESSION_NOT_FOCUSED
    }
}

unsafe extern "system" fn enumerate_bound_sources_for_action(
    session: xr::Session,
    info: *const xr::BoundSourcesForActionEnumerateInfo,
    capacity: u32,
    count: *mut u32,
    out: *mut xr::Path,
) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    let s = session!(rt, session);
    if info.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    if !s.attached {
        return R::ERROR_ACTIONSET_NOT_ATTACHED;
    }
    list(capacity, count, out, 0, |_, _| {})
}

unsafe extern "system" fn get_input_source_localized_name(
    session: xr::Session,
    info: *const xr::InputSourceLocalizedNameGetInfo,
    capacity: u32,
    count: *mut u32,
    out: *mut c_char,
) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    let _ = session!(rt, session);
    if info.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    // Nothing is ever bound, so there is no source to name.
    list(capacity, count, out, 1, |_, p| *p = 0)
}

unsafe extern "system" fn apply_haptic_feedback(
    session: xr::Session,
    info: *const xr::HapticActionInfo,
    _: *const xr::HapticBaseHeader,
) -> R {
    stop_haptic_feedback(session, info)
}

unsafe extern "system" fn stop_haptic_feedback(
    session: xr::Session,
    info: *const xr::HapticActionInfo,
) -> R {
    let mut guard = lock();
    let rt = any!(guard);
    if info.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    if rt.actions.get(&(*info).action.into_raw()) != Some(&xr::ActionType::VIBRATION_OUTPUT) {
        return R::ERROR_ACTION_TYPE_MISMATCH;
    }
    let s = session!(rt, session);
    if !s.attached {
        return R::ERROR_ACTIONSET_NOT_ATTACHED;
    }
    R::SESSION_NOT_FOCUSED
}

unsafe extern "system" fn get_instance_proc_addr(
    instance: xr::Instance,
    name: *const c_char,
    out: *mut Option<xr::pfn::VoidFunction>,
) -> R {
    if name.is_null() || out.is_null() {
        return R::ERROR_VALIDATION_FAILURE;
    }
    *out = None;
    let name = CStr::from_ptr(name).to_bytes();
    macro_rules! table {
        ($($xr:literal => $f:ident: $ty:ident,)*) => {
            match name {
                $($xr => Some(std::mem::transmute::<xr::pfn::$ty, xr::pfn::VoidFunction>($f)),)*
                _ => None,
            }
        };
    }
    let found = table! {
        b"xrGetInstanceProcAddr" => get_instance_proc_addr: GetInstanceProcAddr,
        b"xrEnumerateInstanceExtensionProperties" => enumerate_instance_extension_properties: EnumerateInstanceExtensionProperties,
        b"xrCreateInstance" => create_instance: CreateInstance,
        b"xrDestroyInstance" => destroy_instance: DestroyInstance,
        b"xrGetInstanceProperties" => get_instance_properties: GetInstanceProperties,
        b"xrPollEvent" => poll_event: PollEvent,
        b"xrResultToString" => result_to_string: ResultToString,
        b"xrStructureTypeToString" => structure_type_to_string: StructureTypeToString,
        b"xrGetSystem" => get_system: GetSystem,
        b"xrGetSystemProperties" => get_system_properties: GetSystemProperties,
        b"xrEnumerateEnvironmentBlendModes" => enumerate_environment_blend_modes: EnumerateEnvironmentBlendModes,
        b"xrCreateSession" => create_session: CreateSession,
        b"xrDestroySession" => destroy_session: DestroySession,
        b"xrEnumerateReferenceSpaces" => enumerate_reference_spaces: EnumerateReferenceSpaces,
        b"xrCreateReferenceSpace" => create_reference_space: CreateReferenceSpace,
        b"xrGetReferenceSpaceBoundsRect" => get_reference_space_bounds_rect: GetReferenceSpaceBoundsRect,
        b"xrCreateActionSpace" => create_action_space: CreateActionSpace,
        b"xrLocateSpace" => locate_space: LocateSpace,
        b"xrDestroySpace" => destroy_space: DestroySpace,
        b"xrEnumerateViewConfigurations" => enumerate_view_configurations: EnumerateViewConfigurations,
        b"xrGetViewConfigurationProperties" => get_view_configuration_properties: GetViewConfigurationProperties,
        b"xrEnumerateViewConfigurationViews" => enumerate_view_configuration_views: EnumerateViewConfigurationViews,
        b"xrEnumerateSwapchainFormats" => enumerate_swapchain_formats: EnumerateSwapchainFormats,
        b"xrCreateSwapchain" => create_swapchain: CreateSwapchain,
        b"xrDestroySwapchain" => destroy_swapchain: DestroySwapchain,
        b"xrEnumerateSwapchainImages" => enumerate_swapchain_images: EnumerateSwapchainImages,
        b"xrAcquireSwapchainImage" => acquire_swapchain_image: AcquireSwapchainImage,
        b"xrWaitSwapchainImage" => wait_swapchain_image: WaitSwapchainImage,
        b"xrReleaseSwapchainImage" => release_swapchain_image: ReleaseSwapchainImage,
        b"xrBeginSession" => begin_session: BeginSession,
        b"xrEndSession" => end_session: EndSession,
        b"xrRequestExitSession" => request_exit_session: RequestExitSession,
        b"xrWaitFrame" => wait_frame: WaitFrame,
        b"xrBeginFrame" => begin_frame: BeginFrame,
        b"xrEndFrame" => end_frame: EndFrame,
        b"xrLocateViews" => locate_views: LocateViews,
        b"xrStringToPath" => string_to_path: StringToPath,
        b"xrPathToString" => path_to_string: PathToString,
        b"xrCreateActionSet" => create_action_set: CreateActionSet,
        b"xrDestroyActionSet" => destroy_action_set: DestroyActionSet,
        b"xrCreateAction" => create_action: CreateAction,
        b"xrDestroyAction" => destroy_action: DestroyAction,
        b"xrSuggestInteractionProfileBindings" => suggest_interaction_profile_bindings: SuggestInteractionProfileBindings,
        b"xrAttachSessionActionSets" => attach_session_action_sets: AttachSessionActionSets,
        b"xrGetCurrentInteractionProfile" => get_current_interaction_profile: GetCurrentInteractionProfile,
        b"xrGetActionStateBoolean" => get_action_state_boolean: GetActionStateBoolean,
        b"xrGetActionStateFloat" => get_action_state_float: GetActionStateFloat,
        b"xrGetActionStateVector2f" => get_action_state_vector2f: GetActionStateVector2f,
        b"xrGetActionStatePose" => get_action_state_pose: GetActionStatePose,
        b"xrSyncActions" => sync_actions: SyncActions,
        b"xrEnumerateBoundSourcesForAction" => enumerate_bound_sources_for_action: EnumerateBoundSourcesForAction,
        b"xrGetInputSourceLocalizedName" => get_input_source_localized_name: GetInputSourceLocalizedName,
        b"xrApplyHapticFeedback" => apply_haptic_feedback: ApplyHapticFeedback,
        b"xrStopHapticFeedback" => stop_haptic_feedback: StopHapticFeedback,
        b"xrGetVulkanInstanceExtensionsKHR" => get_vulkan_extensions: GetVulkanInstanceExtensionsKHR,
        b"xrGetVulkanDeviceExtensionsKHR" => get_vulkan_extensions: GetVulkanDeviceExtensionsKHR,
        b"xrGetVulkanGraphicsDeviceKHR" => get_vulkan_graphics_device: GetVulkanGraphicsDeviceKHR,
        b"xrGetVulkanGraphicsRequirementsKHR" => get_vulkan_graphics_requirements: GetVulkanGraphicsRequirementsKHR,
        b"xrGetVulkanGraphicsRequirements2KHR" => get_vulkan_graphics_requirements: GetVulkanGraphicsRequirementsKHR,
        b"xrCreateVulkanInstanceKHR" => create_vulkan_instance: CreateVulkanInstanceKHR,
        b"xrCreateVulkanDeviceKHR" => create_vulkan_device: CreateVulkanDeviceKHR,
        b"xrGetVulkanGraphicsDevice2KHR" => get_vulkan_graphics_device2: GetVulkanGraphicsDevice2KHR,
        b"xrGetOpenGLGraphicsRequirementsKHR" => get_opengl_graphics_requirements: GetOpenGLGraphicsRequirementsKHR,
    };
    let _ = instance;
    match found {
        Some(f) => {
            *out = Some(f);
            R::SUCCESS
        }
        None => R::ERROR_FUNCTION_UNSUPPORTED,
    }
}

/// What the OpenXR loader calls first, having found this library through the runtime manifest.
#[no_mangle]
pub unsafe extern "system" fn xrNegotiateLoaderRuntimeInterface(
    info: *const xr::NegotiateLoaderInfo,
    request: *mut xr::NegotiateRuntimeRequest,
) -> R {
    if info.is_null() || request.is_null() {
        return R::ERROR_INITIALIZATION_FAILED;
    }
    let (info, request) = (&*info, &mut *request);
    let shaped = info.struct_type == xr::LoaderInterfaceStructs::OADER_INFO
        && info.struct_size == std::mem::size_of::<xr::NegotiateLoaderInfo>()
        && request.struct_type == xr::LoaderInterfaceStructs::UNTIME_REQUEST
        && request.struct_size == std::mem::size_of::<xr::NegotiateRuntimeRequest>();
    let ours = xr::Version::new(1, 0, 0);
    let speaks = info.min_interface_version <= 1
        && info.max_interface_version >= 1
        && info.min_api_version.into_raw() <= xr::Version::new(1, 0, 0xfff).into_raw()
        && info.max_api_version.into_raw() >= ours.into_raw();
    if !shaped || !speaks {
        return R::ERROR_INITIALIZATION_FAILED;
    }
    request.runtime_interface_version = 1;
    request.runtime_api_version = ours;
    request.get_instance_proc_addr = Some(get_instance_proc_addr);
    R::SUCCESS
}
