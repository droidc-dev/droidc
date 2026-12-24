//! Putting the two eyes' images side by side for the host.

/// The part of a swapchain image a layer shows: its RGBA pixels, the image's size, and the
/// rectangle within it, whose `y` counts from the first row there is.
pub struct EyeImage<'a> {
    pub pixels: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub rect: (i32, i32, i32, i32),
    /// Whether the first row is the top one (Vulkan) or the bottom one (OpenGL).
    pub top_first: bool,
}

/// The largest eye the host takes.
pub const MAX_EYE: u32 = 4096;

/// Both eyes side by side, left first, top row first, each `(width, height)` of the left eye's
/// rectangle; the right eye is sampled to that size if its own differs. `None` when a rectangle
/// lies outside its image or is empty or too large.
pub fn side_by_side(eyes: [EyeImage; 2]) -> Option<(u32, u32, Vec<u8>)> {
    for e in &eyes {
        let (x, y, w, h) = e.rect;
        let inside = x >= 0
            && y >= 0
            && w > 0
            && h > 0
            && (x as i64 + w as i64) <= e.width as i64
            && (y as i64 + h as i64) <= e.height as i64;
        if !inside || e.pixels.len() < e.width as usize * e.height as usize * 4 {
            return None;
        }
    }
    let (w, h) = (eyes[0].rect.2 as u32, eyes[0].rect.3 as u32);
    if w > MAX_EYE || h > MAX_EYE {
        return None;
    }
    let (w, h) = (w as usize, h as usize);
    let mut out = vec![0u8; w * 2 * h * 4];
    for (i, e) in eyes.iter().enumerate() {
        let (x, y, ew, eh) = (
            e.rect.0 as usize,
            e.rect.1 as usize,
            e.rect.2 as usize,
            e.rect.3 as usize,
        );
        let stride = e.width as usize * 4;
        for row in 0..h {
            let from_top = if eh == h { row } else { row * eh / h };
            let src_row = if e.top_first {
                y + from_top
            } else {
                y + eh - 1 - from_top
            };
            let dst = (row * w * 2 + i * w) * 4;
            if ew == w {
                let src = src_row * stride + x * 4;
                out[dst..dst + w * 4].copy_from_slice(&e.pixels[src..src + w * 4]);
            } else {
                for col in 0..w {
                    let src = src_row * stride + (x + col * ew / w) * 4;
                    out[dst + col * 4..dst + col * 4 + 4].copy_from_slice(&e.pixels[src..src + 4]);
                }
            }
        }
    }
    Some((w as u32, h as u32, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An image whose pixel at (x, y from the bottom) is `[x, y, tag, 255]`.
    fn image(w: u32, h: u32, tag: u8) -> Vec<u8> {
        (0..h)
            .flat_map(|y| (0..w).flat_map(move |x| [x as u8, y as u8, tag, 255]))
            .collect()
    }

    #[test]
    fn eyes_go_side_by_side_with_the_top_row_first() {
        let (l, r) = (image(2, 2, 1), image(2, 2, 2));
        let (w, h, out) = side_by_side([
            EyeImage {
                pixels: &l,
                width: 2,
                height: 2,
                rect: (0, 0, 2, 2),
                top_first: false,
            },
            EyeImage {
                pixels: &r,
                width: 2,
                height: 2,
                rect: (0, 0, 2, 2),
                top_first: false,
            },
        ])
        .unwrap();
        assert_eq!((w, h), (2, 2));
        // First output row: the top of each image (y = 1), left eye then right.
        assert_eq!(
            &out[..16],
            &[0, 1, 1, 255, 1, 1, 1, 255, 0, 1, 2, 255, 1, 1, 2, 255]
        );
        assert_eq!(
            &out[16..],
            &[0, 0, 1, 255, 1, 0, 1, 255, 0, 0, 2, 255, 1, 0, 2, 255]
        );
    }

    #[test]
    fn an_image_that_starts_at_the_top_is_not_turned_over() {
        // Four rows, of which the layer shows the middle two.
        let img = image(1, 4, 9);
        let eye = || EyeImage {
            pixels: &img,
            width: 1,
            height: 4,
            rect: (0, 1, 1, 2),
            top_first: true,
        };
        let (w, h, out) = side_by_side([eye(), eye()]).unwrap();
        assert_eq!((w, h), (1, 2));
        assert_eq!(
            out.chunks(4).map(|p| p[1]).collect::<Vec<_>>(),
            [1, 1, 2, 2]
        );
    }

    #[test]
    fn both_eyes_can_share_one_image() {
        // One 4 by 2 image: the left eye is its left half, the right eye its right half.
        let both = image(4, 2, 7);
        let (w, h, out) = side_by_side([
            EyeImage {
                pixels: &both,
                width: 4,
                height: 2,
                rect: (0, 0, 2, 2),
                top_first: false,
            },
            EyeImage {
                pixels: &both,
                width: 4,
                height: 2,
                rect: (2, 0, 2, 2),
                top_first: false,
            },
        ])
        .unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(
            out.chunks(4).map(|p| p[0]).collect::<Vec<_>>(),
            [0, 1, 2, 3, 0, 1, 2, 3]
        );
    }

    #[test]
    fn a_right_eye_of_another_size_is_sampled_to_the_left_eyes() {
        let (l, r) = (image(2, 2, 1), image(4, 4, 2));
        let (w, h, out) = side_by_side([
            EyeImage {
                pixels: &l,
                width: 2,
                height: 2,
                rect: (0, 0, 2, 2),
                top_first: false,
            },
            EyeImage {
                pixels: &r,
                width: 4,
                height: 4,
                rect: (0, 0, 4, 4),
                top_first: false,
            },
        ])
        .unwrap();
        assert_eq!((w, h), (2, 2));
        // Right eye, top row: columns 0 and 2 of its top row (y = 3).
        assert_eq!(&out[8..16], &[0, 3, 2, 255, 2, 3, 2, 255]);
    }

    #[test]
    fn rectangles_outside_the_image_are_refused() {
        let img = image(2, 2, 1);
        let eye = |rect| EyeImage {
            pixels: &img,
            width: 2,
            height: 2,
            rect,
            top_first: false,
        };
        for bad in [
            (0, 0, 3, 2),
            (1, 0, 2, 2),
            (-1, 0, 2, 2),
            (0, 0, 0, 2),
            (0, 1, 2, 2),
            (0, 0, i32::MAX, 2),
        ] {
            assert!(
                side_by_side([eye(bad), eye((0, 0, 2, 2))]).is_none(),
                "{bad:?}"
            );
            assert!(
                side_by_side([eye((0, 0, 2, 2)), eye(bad)]).is_none(),
                "{bad:?}"
            );
        }
        // Fewer pixels than the size says.
        assert!(side_by_side([
            EyeImage {
                pixels: &img[..8],
                width: 2,
                height: 2,
                rect: (0, 0, 2, 2),
                top_first: false,
            },
            eye((0, 0, 2, 2)),
        ])
        .is_none());
    }
}
