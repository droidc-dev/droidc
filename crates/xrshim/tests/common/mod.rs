//! An app's OpenXR loader and the host app, as the tests play them.

use openxr_sys as xr;
use std::ffi::{c_char, CString};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use xr::Result as R;
use xrshim::proto::{self, Eye, Msg, Pose};

/// A listener on an abstract name, as the host app has.
pub fn listen(name: &str) -> UnixListener {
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

pub struct Host(pub UnixStream);
impl Host {
    pub fn send(&mut self, m: Msg) {
        self.0.write_all(&m.encode()).unwrap();
    }
    pub fn recv(&mut self) -> Msg {
        proto::read(&mut self.0)
            .unwrap()
            .expect("a message the host knows")
    }
}

pub struct Api(pub xr::pfn::GetInstanceProcAddr);
impl Api {
    pub unsafe fn get<T: Copy>(&self, name: &str) -> T {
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

pub fn eye(x: f32) -> Eye {
    Eye {
        pose: Pose {
            pos: [x, 1.5, 0.0],
            rot: [0.0, 0.0, 0.0, 1.0],
        },
        fov: [-0.8, 0.8, 0.7, -0.7],
    }
}

/// The next `want` session states the app is told of, and that no more follow them.
pub unsafe fn states<const N: usize>(
    api: &Api,
    instance: xr::Instance,
    want: [xr::SessionState; N],
) {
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

pub unsafe fn instance(api: &Api, extensions: &[&str]) -> Result<xr::Instance, R> {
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
