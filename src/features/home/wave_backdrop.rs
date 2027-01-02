//! `MyWaveBackdrop`: the blurred, accent-tinted shape of `my-wave-backdrop.png` behind the hero,
//! baked into one picture because GPUI has neither masks nor blur.

use std::{collections::VecDeque, sync::Arc};

use gpui::{
    App, Asset, ContentMask, Corners, IntoElement, RenderImage, Styled as _, Window, canvas, px,
};
use image::{Frame, GrayImage, Luma, Rgba, RgbaImage, imageops};

use crate::{
    theme::ActiveTheme as _,
    util::{blur, image_cache},
};

const HEIGHT: f32 = 520.;
/// Logical pixels per baked one.
const SHRINK: f32 = 4.;
const ZOOM: f32 = 1.06;
/// Baked texels the picture reaches past its box: the atlas blends half a texel beyond the
/// picture's edge, so the box's borders must fall a texel inside it or a seam shows along them.
const RING: u32 = 1;
const RETIRED_RING: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct MaskKey {
    width: u32,
    dark: bool,
}

enum Mask {}

impl Asset for Mask {
    type Source = MaskKey;
    type Output = Option<Arc<GrayImage>>;

    // the trait needs a `Send + 'static` future; an `async fn` would capture `&mut App`
    #[allow(clippy::manual_async_fn)]
    fn load(key: MaskKey, _: &mut App) -> impl Future<Output = Self::Output> + Send + 'static {
        async move {
            let work = async {
                let shape = blur::load_image("images/my-wave-backdrop.png".into()).await?;
                blur::blocking(move || Arc::new(bake_mask(&shape.to_rgba8(), key))).await
            };
            work.await
                .inspect_err(|error: &anyhow::Error| log::warn!("wave backdrop: {error}"))
                .ok()
        }
    }
}

#[derive(Default)]
struct TintedState {
    key: Option<(MaskKey, [u8; 3])>,
    image: Option<Arc<RenderImage>>,
    retired: VecDeque<Arc<RenderImage>>,
}

/// The CSS mask of the whole block: `.95 0%, .68 38%, .2 70%, 0 100%`.
fn fade(at: f32) -> f32 {
    const STOPS: [(f32, f32); 4] = [(0., 0.95), (0.38, 0.68), (0.7, 0.2), (1., 0.)];
    for pair in STOPS.windows(2) {
        let ((from, a), (to, b)) = (pair[0], pair[1]);
        if at <= to {
            return a + (b - a) * ((at - from) / (to - from)).clamp(0., 1.);
        }
    }
    0.
}

/// The blurred, vertically faded alpha mask for a `key.width` x 520 box.
fn bake_mask(shape: &RgbaImage, key: MaskKey) -> GrayImage {
    let width = key.width as f32;
    let (w, h) = (
        (width / SHRINK) as u32 + 2 * RING,
        (HEIGHT / SHRINK) as u32 + 2 * RING,
    );
    let scale = (width / shape.width() as f32).max(HEIGHT / shape.height() as f32);
    let left = (width - shape.width() as f32 * scale) / 2.;
    let ring = RING as f32;
    let mask = GrayImage::from_fn(w, h, |x, y| {
        let x = (((x as f32 + 0.5) - ring) * SHRINK - width / 2.) / ZOOM + width / 2.;
        let y = (((y as f32 + 0.5) - ring) * SHRINK - HEIGHT / 2.) / ZOOM + HEIGHT / 2.;
        let (sx, sy) = ((x - left) / scale, y / scale);
        let inside =
            sx >= 0. && sy >= 0. && sx < shape.width() as f32 && sy < shape.height() as f32;
        Luma([if inside {
            shape.get_pixel(sx as u32, sy as u32)[3]
        } else {
            0
        }])
    });
    let (sigma, opacity) = if key.dark { (22., 0.5) } else { (18., 0.55) };
    let soft = imageops::blur(&mask, sigma / SHRINK);
    GrayImage::from_fn(w, h, |x, y| {
        let at = (((y as f32 + 0.5) - ring) * SHRINK / HEIGHT).clamp(0., 1.);
        let alpha = f32::from(soft.get_pixel(x, y)[0]) * opacity * fade(at);
        Luma([alpha.round() as u8])
    })
}

/// Applies `[r, g, b]` to a pre-blurred alpha mask in GPUI's BGRA byte order.
fn tint_mask(mask: &GrayImage, [r, g, b]: [u8; 3]) -> Arc<RenderImage> {
    let (w, h) = mask.dimensions();
    let pixels = RgbaImage::from_fn(w, h, |x, y| Rgba([b, g, r, mask.get_pixel(x, y)[0]]));
    Arc::new(RenderImage::new(vec![Frame::new(pixels)]))
}

/// The 520px high backdrop; size its width and position like a `div`.
pub fn wave_backdrop(cx: &App) -> impl IntoElement {
    let colors = cx.colors();
    let dark = cx.theme().is_dark;
    let accent = gpui::Rgba::from(if dark {
        colors.accent_brand
    } else {
        colors.accent_brand_text
    });
    let color = [accent.r, accent.g, accent.b].map(|c| (c * 255.).round() as u8);
    canvas(
        move |bounds, window: &mut Window, cx: &mut App| {
            // steps of 32px keep a resize from baking a picture per frame
            let width = (f32::from(bounds.size.width) / 32.).ceil() as u32 * 32;
            let mask_key = MaskKey { width, dark };
            let state =
                window.use_keyed_state("wave-backdrop-tint", cx, |_, _| TintedState::default());
            if let Some(mask) = window.use_asset::<Mask>(&mask_key, cx).flatten() {
                let asset_id = image_cache::asset_id::<Mask>(&mask_key);
                let bytes = mask.len();
                image_cache::track(
                    asset_id,
                    bytes,
                    move || {
                        Box::new(move |cx| {
                            cx.remove_asset::<Mask>(&mask_key);
                        })
                    },
                    cx,
                );
                let target = Some((mask_key, color));
                let needs_tint = state.read(cx).key != target;
                if needs_tint {
                    let next = tint_mask(&mask, color);
                    state.update(cx, |state, _| {
                        state.key = target;
                        if let Some(prev) = state.image.replace(next) {
                            state.retired.push_back(prev);
                            while state.retired.len() > RETIRED_RING {
                                if let Some(old) = state.retired.pop_front()
                                    && let Err(error) = window.drop_image(old)
                                {
                                    log::debug!("wave backdrop frame not freed: {error}");
                                }
                            }
                        }
                    });
                }
            }
            state.read(cx).image.clone()
        },
        |bounds, picture, window, _| {
            if let Some(picture) = picture {
                // The margin hangs outside `bounds`; clip to `bounds` so the sprite atlas edge
                // blend at the bottom (mid-page, unlike top/left/right) never shows as a seam.
                let run = bounds.dilate(px(RING as f32 * SHRINK));
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    if let Err(error) =
                        window.paint_image(run, run, Corners::default(), picture, 0, false)
                    {
                        log::warn!("wave backdrop: {error}");
                    }
                });
            }
        },
    )
    .h(px(HEIGHT))
    .w_full()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_picture_covers_a_texel_past_the_box() {
        let shape = RgbaImage::from_pixel(64, 32, Rgba([255, 255, 255, 255]));
        let mask = bake_mask(
            &shape,
            MaskKey {
                width: 128,
                dark: true,
            },
        );
        assert_eq!(
            mask.dimensions(),
            (
                (128. / SHRINK) as u32 + 2 * RING,
                (HEIGHT / SHRINK) as u32 + 2 * RING,
            )
        );
        // the margin carries the shape's edge, so the box's borders fall inside the picture
        let (w, h) = mask.dimensions();
        let middle = mask.get_pixel(w / 2, h / 2)[0];
        assert!(middle > 0);
        assert_eq!(mask.get_pixel(RING, h / 2)[0], middle);
        assert_eq!(mask.get_pixel(w - 1 - RING, h / 2)[0], middle);

        let tinted = tint_mask(&mask, [10, 20, 30]);
        let bytes = tinted.as_bytes(0).unwrap();
        let center_offset = ((h / 2) * w + (w / 2)) as usize * 4;
        assert_eq!(&bytes[center_offset..center_offset + 4], &[30, 20, 10, middle]);
    }
}
