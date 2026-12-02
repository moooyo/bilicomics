//! Complete scene rendering for explicit framebuffer replacements.

use slint::platform::software_renderer::{
    PhysicalRegion, PremultipliedRgbaColor, RepaintBufferType, SoftwareRenderer, TargetPixel,
};

/// 8-bit grayscale target pixel matching Kindle's 8bpp framebuffer luma weights.
/// Rendering directly into 1-byte pixels avoids a 3x larger RGB8 buffer, lets
/// opaque fills lower to memset, blends anti-aliased glyphs in one channel, and
/// streams scanlines straight into the framebuffer without a second pass.
#[repr(transparent)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Gray8Pixel(pub(crate) u8);

impl Gray8Pixel {
    pub(crate) fn as_bytes(slice: &[Self]) -> &[u8] {
        // SAFETY: Gray8Pixel is #[repr(transparent)] over u8.
        unsafe { std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), slice.len()) }
    }
}

#[inline(always)]
fn div255(x: u32) -> u8 {
    // Exact floor(x / 255) for all x in 0..=65025 (255 * 255).
    ((x + 1 + ((x + 1) >> 8)) >> 8) as u8
}

impl TargetPixel for Gray8Pixel {
    #[inline(always)]
    fn blend(&mut self, color: PremultipliedRgbaColor) {
        match color.alpha {
            0 => {}
            u8::MAX => self.0 = Self::from_rgb(color.red, color.green, color.blue).0,
            alpha => {
                let a = (u8::MAX - alpha) as u32;
                let luma = Self::from_rgb(color.red, color.green, color.blue).0;
                self.0 = div255(self.0 as u32 * a).saturating_add(luma);
            }
        }
    }

    #[inline(always)]
    fn blend_slice(slice: &mut [Self], color: PremultipliedRgbaColor) {
        match color.alpha {
            0 => {}
            u8::MAX => slice.fill(Self::from_rgb(color.red, color.green, color.blue)),
            alpha => {
                let a = (u8::MAX - alpha) as u32;
                let luma = Self::from_rgb(color.red, color.green, color.blue).0;
                let mut chunks = slice.chunks_exact_mut(8);
                for chunk in &mut chunks {
                    for pixel in chunk {
                        pixel.0 = div255(pixel.0 as u32 * a).saturating_add(luma);
                    }
                }
                for pixel in chunks.into_remainder() {
                    pixel.0 = div255(pixel.0 as u32 * a).saturating_add(luma);
                }
            }
        }
    }

    #[inline(always)]
    fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        if r == g && g == b {
            Self(r)
        } else {
            Self(((77 * r as u32 + 150 * g as u32 + 29 * b as u32) >> 8) as u8)
        }
    }

    #[inline(always)]
    fn background() -> Self {
        Self(0)
    }
}

/// A replacement keeps `NewBuffer` active through the actual render, so a
/// cached scene or an unchanged property tree still rebuilds every scene pixel.
/// Ordinary frames retain the renderer's existing dirty-region behavior.
pub(crate) fn render_scene<P: TargetPixel>(
    renderer: &SoftwareRenderer,
    buffer: &mut [P],
    pixel_stride: usize,
    full_repaint: bool,
) -> PhysicalRegion {
    if full_repaint {
        renderer.set_repaint_buffer_type(RepaintBufferType::NewBuffer);
    }
    let dirty = renderer.render(buffer, pixel_stride);
    if full_repaint {
        renderer.set_repaint_buffer_type(RepaintBufferType::ReusedBuffer);
    }
    dirty
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Rgb8Pixel;
    use slint::platform::software_renderer::MinimalSoftwareWindow;
    use slint::{Color, ComponentHandle, PhysicalPosition, PhysicalSize};
    use std::rc::Rc;

    const WIDTH: usize = 24;
    const HEIGHT: usize = 18;
    const STRIDE: usize = WIDTH + 3;
    const PAPER: u8 = 0xf1;
    const INITIAL_PATCH: u8 = 0x11;
    const SENTINEL: Rgb8Pixel = Rgb8Pixel { r: 0x12, g: 0x53, b: 0xa5 };

    slint::slint! {
        export component CompleteRepaintTestWindow inherits Window {
            width: 24px;
            height: 18px;
            background: #f1f1f1;
            in-out property <color> patch-color: #111111;
            Rectangle {
                x: 3px;
                y: 4px;
                width: 5px;
                height: 4px;
                background: root.patch-color;
            }
        }
    }

    struct HeadlessRenderPlatform(Rc<MinimalSoftwareWindow>);

    impl slint::platform::Platform for HeadlessRenderPlatform {
        fn create_window_adapter(
            &self,
        ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
            Ok(self.0.clone())
        }
    }

    fn scene() -> (Rc<MinimalSoftwareWindow>, CompleteRepaintTestWindow) {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
        slint::platform::set_platform(Box::new(HeadlessRenderPlatform(window.clone()))).unwrap();
        let component = CompleteRepaintTestWindow::new().unwrap();
        component.show().unwrap();
        window.set_size(PhysicalSize::new(WIDTH as u32, HEIGHT as u32));
        (window, component)
    }

    fn draw(
        window: &MinimalSoftwareWindow,
        pixels: &mut [Rgb8Pixel],
        full_repaint: bool,
    ) -> PhysicalRegion {
        window.request_redraw();
        let mut region = None;
        window.draw_if_needed(|renderer| {
            region = Some(render_scene(renderer, pixels, STRIDE, full_repaint));
            assert_eq!(renderer.repaint_buffer_type(), RepaintBufferType::ReusedBuffer);
        });
        region.expect("a requested frame must execute the real software renderer")
    }

    fn set_patch(component: &CompleteRepaintTestWindow, value: u8) {
        component.set_patch_color(Color::from_rgb_u8(value, value, value));
    }

    fn is_patch(x: usize, y: usize) -> bool {
        (3..8).contains(&x) && (4..8).contains(&y)
    }

    fn assert_scene(pixels: &[Rgb8Pixel], patch: u8) {
        for y in 0..HEIGHT {
            for x in 0..STRIDE {
                let expected = if x >= WIDTH {
                    SENTINEL
                } else {
                    let value = if is_patch(x, y) { patch } else { PAPER };
                    Rgb8Pixel { r: value, g: value, b: value }
                };
                let actual = pixels[y * STRIDE + x];
                assert_eq!((actual.r, actual.g, actual.b),
                    (expected.r, expected.g, expected.b), "pixel ({x}, {y})");
            }
        }
    }

    fn assert_complete(region: &PhysicalRegion) {
        assert_eq!(region.bounding_box_origin(), PhysicalPosition::new(0, 0));
        assert_eq!(region.bounding_box_size(), PhysicalSize::new(WIDTH as u32, HEIGHT as u32));
    }

    #[test]
    fn complete_repaint_rebuilds_every_pixel_after_a_small_scene_change() {
        let (window, component) = scene();
        let mut pixels = vec![SENTINEL; STRIDE * HEIGHT];
        assert_complete(&draw(&window, &mut pixels, false));
        assert_scene(&pixels, INITIAL_PATCH);

        set_patch(&component, 0x55);
        let partial = draw(&window, &mut pixels, false);
        let size = partial.bounding_box_size();
        assert!(size.width > 0 && size.width < WIDTH as u32);
        assert!(size.height > 0 && size.height < HEIGHT as u32);
        assert_scene(&pixels, 0x55);

        set_patch(&component, 0xbb);
        assert_complete(&draw(&window, &mut pixels, true));
        assert_scene(&pixels, 0xbb);
        component.hide().unwrap();
    }

    #[test]
    fn complete_repaint_rebuilds_an_unchanged_scene_over_a_replaced_buffer() {
        let (window, component) = scene();
        let mut pixels = vec![SENTINEL; STRIDE * HEIGHT];
        draw(&window, &mut pixels, false);
        assert_scene(&pixels, INITIAL_PATCH);

        // No UI property changed. A complete replacement must not reuse the
        // old dirty-region decision when the destination pixels are new.
        pixels.fill(SENTINEL);
        assert_complete(&draw(&window, &mut pixels, true));
        assert_scene(&pixels, INITIAL_PATCH);
        component.hide().unwrap();
    }

    #[test]
    fn ordinary_repaint_preserves_reused_buffer_dirty_tracking() {
        let (window, component) = scene();
        let mut pixels = vec![SENTINEL; STRIDE * HEIGHT];
        draw(&window, &mut pixels, false);
        pixels.fill(SENTINEL);

        set_patch(&component, 0x77);
        let region = draw(&window, &mut pixels, false);
        let origin = region.bounding_box_origin();
        let size = region.bounding_box_size();
        assert!(size.width > 0 && size.width < WIDTH as u32);
        assert!(size.height > 0 && size.height < HEIGHT as u32);
        assert!(origin.x > 0 && origin.y > 0);
        assert_eq!((pixels[0].r, pixels[0].g, pixels[0].b),
            (SENTINEL.r, SENTINEL.g, SENTINEL.b));
        let patch = pixels[5 * STRIDE + 4];
        assert_eq!((patch.r, patch.g, patch.b), (0x77, 0x77, 0x77));
        component.hide().unwrap();
    }

    #[test]
    fn gray8_target_pixel_matches_luma_formula_for_opaque_and_blended_pixels() {
        let white = Gray8Pixel::from_rgb(255, 255, 255);
        assert_eq!(white, Gray8Pixel(255));
        let red = Gray8Pixel::from_rgb(255, 0, 0);
        assert_eq!(red, Gray8Pixel(((77 * 255) >> 8) as u8));
        let mut blended = white;
        blended.blend(PremultipliedRgbaColor { red: 0, green: 0, blue: 0, alpha: 128 });
        assert_eq!(blended, Gray8Pixel(127));
        let mut solid = Gray8Pixel(12);
        solid.blend(PremultipliedRgbaColor { red: 0x80, green: 0x80, blue: 0x80, alpha: 255 });
        assert_eq!(solid, Gray8Pixel(0x80));
        let row = [Gray8Pixel(10), Gray8Pixel(200), Gray8Pixel(255)];
        assert_eq!(Gray8Pixel::as_bytes(&row), &[10, 200, 255]);
    }

    #[test]
    fn gray8_div255_blend_and_blend_slice_match_reference_bit_for_bit() {
        for dst in 0u32..=255 {
            for inv_a in 0u32..=255 {
                let prod = dst * inv_a;
                assert_eq!(div255(prod), (prod / 255) as u8, "div255 mismatch at {dst}*{inv_a}");
            }
        }
        let samples = [
            PremultipliedRgbaColor { alpha: 0, red: 0, green: 0, blue: 0 },
            PremultipliedRgbaColor { alpha: 255, red: 0, green: 0, blue: 0 },
            PremultipliedRgbaColor { alpha: 255, red: 245, green: 245, blue: 245 },
            PremultipliedRgbaColor { alpha: 255, red: 200, green: 100, blue: 50 },
            PremultipliedRgbaColor { alpha: 1, red: 1, green: 1, blue: 1 },
            PremultipliedRgbaColor { alpha: 128, red: 64, green: 64, blue: 64 },
            PremultipliedRgbaColor { alpha: 192, red: 150, green: 90, blue: 30 },
            PremultipliedRgbaColor { alpha: 254, red: 254, green: 254, blue: 254 },
        ];
        for color in samples {
            let ref_luma = ((77 * color.red as u32 + 150 * color.green as u32 + 29 * color.blue as u32) >> 8) as u8;
            let ref_a = (u8::MAX - color.alpha) as u32;
            let mut single = (0u8..=255).map(Gray8Pixel).collect::<Vec<_>>();
            let mut sliced = single.clone();
            for p in &mut single {
                let orig = p.0;
                p.blend(color);
                let expected = (((orig as u32 * ref_a) / 255) as u8).saturating_add(ref_luma);
                assert_eq!(p.0, expected, "blend mismatch for orig={orig} color={color:?}");
            }
            Gray8Pixel::blend_slice(&mut sliced[..253], color);
            Gray8Pixel::blend_slice(&mut sliced[253..], color);
            assert_eq!(sliced, single, "blend_slice mismatch for color={color:?}");
        }
    }
}
