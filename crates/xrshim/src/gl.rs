//! The little of OpenGL the runtime needs: textures for the app to draw into, and their pixels back.
//! Everything runs on the app's thread with the app's context current, and leaves the bindings it
//! touches as it found them.

use std::ffi::{c_void, CStr};

pub const RGBA8: i64 = 0x8058;
pub const SRGB8_ALPHA8: i64 = 0x8C43;
/// The formats a swapchain can have, the one to prefer first.
pub const FORMATS: [i64; 2] = [SRGB8_ALPHA8, RGBA8];

pub trait Gl: Send {
    /// A new 2D texture of `format`, or 0.
    fn create(&self, format: i64, width: u32, height: u32) -> u32;
    fn delete(&self, texture: u32);
    /// The texture's pixels as RGBA, bottom row first. False when OpenGL refused.
    fn read(&self, texture: u32, width: u32, height: u32, into: &mut [u8]) -> bool;
}

type F0 = unsafe extern "C" fn() -> u32;
type FGenDel = unsafe extern "C" fn(i32, *mut u32);
type FBind = unsafe extern "C" fn(u32, u32);
type FGetInt = unsafe extern "C" fn(u32, *mut i32);
type FParam = unsafe extern "C" fn(u32, u32, i32);
type FPixelStore = unsafe extern "C" fn(u32, i32);
type FTexImage = unsafe extern "C" fn(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void);
type FFbTex = unsafe extern "C" fn(u32, u32, u32, u32, i32);
type FStatus = unsafe extern "C" fn(u32) -> u32;
type FRead = unsafe extern "C" fn(i32, i32, i32, i32, u32, u32, *mut c_void);

/// OpenGL as the app's process has it loaded.
pub struct RealGl {
    gen_textures: FGenDel,
    delete_textures: FGenDel,
    bind_texture: FBind,
    tex_image: FTexImage,
    tex_parameteri: FParam,
    gen_framebuffers: FGenDel,
    delete_framebuffers: FGenDel,
    bind_framebuffer: FBind,
    framebuffer_texture: FFbTex,
    check_status: FStatus,
    read_pixels: FRead,
    get_integerv: FGetInt,
    pixel_storei: FPixelStore,
    bind_buffer: FBind,
    get_error: F0,
}

/// An OpenGL function from the system's own library. Never by a search of the whole process: apps
/// that load OpenGL themselves (GLEW, glad, the OpenXR samples) have variables named like the
/// functions, and calling one of those is a crash.
fn symbol(name: &CStr) -> Option<*mut c_void> {
    for lib in [c"libOpenGL.so.0", c"libGL.so.1", c"libGLESv2.so.2"] {
        let handle = unsafe { libc::dlopen(lib.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            continue;
        }
        let found = unsafe { libc::dlsym(handle, name.as_ptr()) };
        if !found.is_null() {
            return Some(found);
        }
    }
    None
}

impl RealGl {
    pub fn load() -> Option<RealGl> {
        macro_rules! f {
            ($name:literal, $ty:ty) => {
                // A function pointer and a data pointer are the same size on every target this is built for.
                unsafe { std::mem::transmute::<*mut c_void, $ty>(symbol($name)?) }
            };
        }
        Some(RealGl {
            gen_textures: f!(c"glGenTextures", FGenDel),
            delete_textures: f!(c"glDeleteTextures", FGenDel),
            bind_texture: f!(c"glBindTexture", FBind),
            tex_image: f!(c"glTexImage2D", FTexImage),
            tex_parameteri: f!(c"glTexParameteri", FParam),
            gen_framebuffers: f!(c"glGenFramebuffers", FGenDel),
            delete_framebuffers: f!(c"glDeleteFramebuffers", FGenDel),
            bind_framebuffer: f!(c"glBindFramebuffer", FBind),
            framebuffer_texture: f!(c"glFramebufferTexture2D", FFbTex),
            check_status: f!(c"glCheckFramebufferStatus", FStatus),
            read_pixels: f!(c"glReadPixels", FRead),
            get_integerv: f!(c"glGetIntegerv", FGetInt),
            pixel_storei: f!(c"glPixelStorei", FPixelStore),
            bind_buffer: f!(c"glBindBuffer", FBind),
            get_error: f!(c"glGetError", F0),
        })
    }

    fn get(&self, what: u32) -> i32 {
        let mut v = 0;
        unsafe { (self.get_integerv)(what, &mut v) };
        v
    }

    fn clear_errors(&self) {
        for _ in 0..16 {
            if unsafe { (self.get_error)() } == 0 {
                break;
            }
        }
    }
}

const TEXTURE_2D: u32 = 0x0DE1;
const TEXTURE_BINDING_2D: u32 = 0x8069;
const RGBA: u32 = 0x1908;
const UNSIGNED_BYTE: u32 = 0x1401;
const READ_FRAMEBUFFER: u32 = 0x8CA8;
const READ_FRAMEBUFFER_BINDING: u32 = 0x8CAA;
const COLOR_ATTACHMENT0: u32 = 0x8CE0;
const FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
const PIXEL_PACK_BUFFER: u32 = 0x88EB;
const PIXEL_PACK_BUFFER_BINDING: u32 = 0x88ED;
const PACK_ALIGNMENT: u32 = 0x0D05;
const PACK_ROW_LENGTH: u32 = 0x0D02;

impl Gl for RealGl {
    fn create(&self, format: i64, width: u32, height: u32) -> u32 {
        let before = self.get(TEXTURE_BINDING_2D);
        self.clear_errors();
        let mut texture = 0;
        unsafe {
            (self.gen_textures)(1, &mut texture);
            (self.bind_texture)(TEXTURE_2D, texture);
            (self.tex_image)(
                TEXTURE_2D,
                0,
                format as i32,
                width as i32,
                height as i32,
                0,
                RGBA,
                UNSIGNED_BYTE,
                std::ptr::null(),
            );
            // MIN_FILTER, MAG_FILTER: LINEAR, so the texture is complete without mipmaps.
            (self.tex_parameteri)(TEXTURE_2D, 0x2801, 0x2601);
            (self.tex_parameteri)(TEXTURE_2D, 0x2800, 0x2601);
            let failed = (self.get_error)() != 0;
            (self.bind_texture)(TEXTURE_2D, before as u32);
            if failed {
                (self.delete_textures)(1, &mut texture);
                return 0;
            }
        }
        texture
    }

    fn delete(&self, mut texture: u32) {
        unsafe { (self.delete_textures)(1, &mut texture) }
    }

    fn read(&self, texture: u32, width: u32, height: u32, into: &mut [u8]) -> bool {
        if into.len() < width as usize * height as usize * 4 {
            return false;
        }
        let (fb, pack, align, row) = (
            self.get(READ_FRAMEBUFFER_BINDING),
            self.get(PIXEL_PACK_BUFFER_BINDING),
            self.get(PACK_ALIGNMENT),
            self.get(PACK_ROW_LENGTH),
        );
        self.clear_errors();
        let mut ours = 0;
        unsafe {
            (self.gen_framebuffers)(1, &mut ours);
            (self.bind_framebuffer)(READ_FRAMEBUFFER, ours);
            (self.framebuffer_texture)(READ_FRAMEBUFFER, COLOR_ATTACHMENT0, TEXTURE_2D, texture, 0);
            let complete = (self.check_status)(READ_FRAMEBUFFER) == FRAMEBUFFER_COMPLETE;
            if complete {
                (self.bind_buffer)(PIXEL_PACK_BUFFER, 0);
                (self.pixel_storei)(PACK_ALIGNMENT, 1);
                (self.pixel_storei)(PACK_ROW_LENGTH, 0);
                (self.read_pixels)(
                    0,
                    0,
                    width as i32,
                    height as i32,
                    RGBA,
                    UNSIGNED_BYTE,
                    into.as_mut_ptr().cast(),
                );
            }
            let ok = complete && (self.get_error)() == 0;
            (self.bind_buffer)(PIXEL_PACK_BUFFER, pack as u32);
            (self.pixel_storei)(PACK_ALIGNMENT, align);
            (self.pixel_storei)(PACK_ROW_LENGTH, row);
            (self.bind_framebuffer)(READ_FRAMEBUFFER, fb as u32);
            (self.delete_framebuffers)(1, &mut ours);
            ok
        }
    }
}
