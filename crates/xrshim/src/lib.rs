//! An OpenXR runtime for the guest. The app's own OpenXR loader finds it through
//! `XR_RUNTIME_JSON` (which `droidc supervise` sets when the host offers a headset), and it hands
//! the session to the host app over the socket named by `DROIDC_XR_SOCKET`: the host decides
//! whether and when the app is shown, sends the head's and the eyes' poses for every frame, and
//! gets the frames back as pixels.
//!
//! What an app can use: OpenXR 1.0, one stereo session, head tracking, `VIEW` and `LOCAL` spaces,
//! and swapchains of OpenGL (`XR_KHR_opengl_enable`, `XR_MNDX_egl_enable`) or Vulkan
//! (`XR_KHR_vulkan_enable`, `XR_KHR_vulkan_enable2`) whose images are read back when the app
//! releases them, or no drawing at all (`XR_MND_headless`). Actions exist but are never active: no
//! controller or hand reaches the guest yet.

pub mod conn;
pub mod ffi;
pub mod frame;
pub mod gl;
pub mod graphics;
pub mod life;
pub mod proto;
pub mod vk;
