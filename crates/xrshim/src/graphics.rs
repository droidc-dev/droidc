//! What the runtime needs of the app's graphics API: images for the app to draw into, and their
//! pixels back. Everything runs on the app's own thread.

/// The images of one swapchain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spec {
    /// The API's own number for the format, one of [`Graphics::formats`].
    pub format: i64,
    pub width: u32,
    pub height: u32,
    /// How many layers each image has: two where the app draws both eyes at once.
    pub layers: u32,
    /// The app's `XrSwapchainUsageFlags`.
    pub usage: u64,
}

impl Spec {
    /// The size of one layer's pixels as [`Graphics::read`] gives them.
    pub fn layer_bytes(&self) -> usize {
        self.width as usize * self.height as usize * 4
    }

    pub fn bytes(&self) -> usize {
        self.layer_bytes() * self.layers as usize
    }
}

pub trait Graphics: Send {
    /// The formats a swapchain can have, the one to prefer first.
    fn formats(&self) -> &'static [i64];
    /// The most layers an image can have.
    fn max_layers(&self) -> u32 {
        1
    }
    /// Whether the first row [`Graphics::read`] gives is the image's top one, which is also where
    /// the API counts a rectangle's `y` from. OpenGL's is the bottom one.
    fn top_first(&self) -> bool {
        false
    }
    /// A new image, or 0.
    fn create(&self, spec: &Spec) -> u64;
    fn delete(&self, image: u64);
    /// The app is about to draw into the image. False when it can't.
    fn acquire(&self, _image: u64) -> bool {
        true
    }
    /// The image's pixels as RGBA, layer after layer. False when the API refused.
    fn read(&self, image: u64, spec: &Spec, into: &mut [u8]) -> bool;
}
