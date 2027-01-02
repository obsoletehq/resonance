//! The stand-in for `KawarpWrapper.tsx`: a small frame is composed from three turning, drifting
//! and warped samples of the blurred cover and stretched over the window. It is composed only
//! while drawn, so a hidden player costs nothing.

use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    Bounds, Context, Corners, Hsla, IntoElement, Pixels, Point, RenderImage, Rgba, Size,
    Styled as _, Task, Window, canvas, point, size,
};
use image::{Frame, RgbaImage};

use crate::util::{blur, cover, ease};

const WIDTH: u32 = 96;
const STEP: Duration = Duration::from_millis(50);
const SCALE: f32 = 1.18;
const WARP: f32 = 0.11;
const SATURATION: f32 = 1.3;
const SWITCH: Duration = Duration::from_millis(1_600);
const FADE_IN: Duration = Duration::from_millis(500);

/// The pixels of a blurred cover, in the BGRA order of `RenderImage`.
struct Source<'a> {
    bytes: &'a [u8],
    width: usize,
    height: usize,
}

impl<'a> Source<'a> {
    fn of(image: &'a RenderImage) -> Option<Self> {
        let size = image.size(0);
        let (width, height) = (size.width.0.max(0) as usize, size.height.0.max(0) as usize);
        let bytes = image.as_bytes(0)?;
        (width > 0 && height > 0 && bytes.len() >= width * height * 4).then_some(Self {
            bytes,
            width,
            height,
        })
    }

    /// Bilinear sample at `(u, v)`, mirrored outside 0..1.
    fn sample(&self, u: f32, v: f32) -> [f32; 3] {
        let mirror = |t: f32| 1. - (t.rem_euclid(2.) - 1.).abs();
        let x = mirror(u) * (self.width - 1) as f32;
        let y = mirror(v) * (self.height - 1) as f32;
        let (x0, y0) = (x as usize, y as usize);
        let (x1, y1) = ((x0 + 1).min(self.width - 1), (y0 + 1).min(self.height - 1));
        let (fx, fy) = (x - x0 as f32, y - y0 as f32);
        let at = |x: usize, y: usize, c: usize| f32::from(self.bytes[(y * self.width + x) * 4 + c]);
        std::array::from_fn(|c| {
            let top = at(x0, y0, c) * (1. - fx) + at(x1, y0, c) * fx;
            let bottom = at(x0, y1, c) * (1. - fx) + at(x1, y1, c) * fx;
            top * (1. - fy) + bottom * fy
        })
    }
}

/// One turning and drifting copy of the source.
struct Layer {
    sin: f32,
    cos: f32,
    zoom: f32,
    drift_u: f32,
    drift_v: f32,
    share: f32,
}

/// The layers at `t` seconds; their trigonometry is the same for every pixel of a frame.
fn layers(t: f32) -> [Layer; 3] {
    // (turn per second, zoom, drift, share)
    [
        (0.045_f32, 1.0_f32, 0.0_f32, 0.5_f32),
        (-0.07, 0.72, 0.23, 0.3),
        (0.11, 1.45, -0.31, 0.2),
    ]
    .map(|(turn, zoom, drift, share)| {
        let (sin, cos) = (t * turn + drift * 9.).sin_cos();
        Layer {
            sin,
            cos,
            zoom,
            drift_u: drift * (t * 0.11).sin(),
            drift_v: drift * (t * 0.13).cos(),
            share,
        }
    })
}

/// The color of the frame at `(x, y)` in -0.5..0.5 after `t` seconds.
fn warped(source: &Source, x: f32, y: f32, t: f32, layers: &[Layer; 3]) -> [f32; 3] {
    let (x, y) = (x / SCALE, y / SCALE);
    let x = x + WARP * ((y * 5.1 + t * 0.37).sin() + 0.5 * (y * 9.3 - t * 0.23).sin());
    let y = y + WARP * ((x * 4.3 - t * 0.29).cos() + 0.5 * (x * 8.1 + t * 0.19).cos());
    let mut color = [0.; 3];
    for layer in layers {
        let u = (x * layer.cos - y * layer.sin) * layer.zoom + 0.5 + layer.drift_u;
        let v = (x * layer.sin + y * layer.cos) * layer.zoom + 0.5 + layer.drift_v;
        for (into, value) in color.iter_mut().zip(source.sample(u, v)) {
            *into += value * layer.share;
        }
    }
    color
}

fn saturate([b, g, r]: [f32; 3]) -> [u8; 4] {
    let grey = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let push = |c: f32| (grey + (c - grey) * SATURATION).clamp(0., 255.) as u8;
    [push(b), push(g), push(r), 255]
}

/// One frame, mixing from `previous` while a new cover arrives.
fn compose(
    source: &Source,
    previous: Option<(&Source, f32)>,
    height: u32,
    t: f32,
) -> Option<RgbaImage> {
    let layers = layers(t);
    let mut frame = RgbaImage::new(WIDTH, height);
    for (x, y, pixel) in frame.enumerate_pixels_mut() {
        let u = x as f32 / (WIDTH - 1) as f32 - 0.5;
        let v = (y as f32 / (height.max(2) - 1) as f32 - 0.5) * height as f32 / WIDTH as f32;
        let mut color = warped(source, u, v, t, &layers);
        if let Some((previous, left)) = previous {
            let old = warped(previous, u, v, t, &layers);
            for (into, old) in color.iter_mut().zip(old) {
                *into += (old - *into) * left;
            }
        }
        pixel.0 = saturate(color);
    }
    Some(frame)
}

/// Snapshot of the rendered backdrop frame and scrim, for sampling corner masks.
#[derive(Clone)]
pub(crate) struct BackdropSample {
    frame: Option<Arc<RenderImage>>,
    fade: f32,
    base: Hsla,
    scrim: Hsla,
}

impl BackdropSample {
    /// Returns the composited backdrop + scrim color at a window coordinate, matching the 2% bleed.
    pub(crate) fn sample_at(&self, at: Point<Pixels>, viewport: Size<Pixels>) -> Hsla {
        let base_rgb = self.base.to_rgb();
        let mut rgb = [base_rgb.r, base_rgb.g, base_rgb.b];
        if let Some(frame) = self.frame.as_deref()
            && self.fade > 0.
            && let Some(source) = Source::of(frame)
        {
            let vw = f32::from(viewport.width).max(1.);
            let vh = f32::from(viewport.height).max(1.);
            let u = (f32::from(at.x) / vw + 0.02) / 1.04;
            let v = (f32::from(at.y) / vh + 0.02) / 1.04;
            // `Source` stores BGRA bytes in 0..255.
            let [b, g, r] = source.sample(u, v);
            let sampled = [r / 255., g / 255., b / 255.];
            for (dst, src) in rgb.iter_mut().zip(sampled) {
                *dst = *dst * (1. - self.fade) + src * self.fade;
            }
        }
        let scrim_rgb = self.scrim.to_rgb();
        let scrim_a = scrim_rgb.a;
        let overlay = [scrim_rgb.r, scrim_rgb.g, scrim_rgb.b];
        for (dst, src) in rgb.iter_mut().zip(overlay) {
            *dst = *dst * (1. - scrim_a) + src * scrim_a;
        }
        Rgba {
            r: rgb[0],
            g: rgb[1],
            b: rgb[2],
            a: 1.,
        }
        .into()
    }
}

/// Bakes the currently visible mix of `current` and `previous` into one source image so a
/// mid-transition song switch meshes smoothly from the exact colors on screen instead of jumping.
fn blend_sources(current: &Source, previous: &Source, left: f32) -> Arc<RenderImage> {
    let mut pixels = RgbaImage::new(current.width as u32, current.height as u32);
    let max_x = (current.width.saturating_sub(1)).max(1) as f32;
    let max_y = (current.height.saturating_sub(1)).max(1) as f32;
    for (x, y, pixel) in pixels.enumerate_pixels_mut() {
        let u = x as f32 / max_x;
        let v = y as f32 / max_y;
        let cur = current.sample(u, v);
        let prev = previous.sample(u, v);
        let mix = |i: usize| (cur[i] + (prev[i] - cur[i]) * left).clamp(0., 255.) as u8;
        pixel.0 = [mix(0), mix(1), mix(2), 255];
    }
    Arc::new(RenderImage::new(vec![Frame::new(pixels)]))
}

const RETIRED_RING: usize = 4;

/// The animated background shared by the fullscreen player and the artwork palette shell.
pub(crate) struct Backdrop {
    url: String,
    source: Option<Arc<RenderImage>>,
    previous: Option<Arc<RenderImage>>,
    switched: Instant,
    shown: Option<Instant>,
    elapsed: f32,
    last_tick: Option<Instant>,
    composed: Option<(Instant, u32)>,
    frame: Option<Arc<RenderImage>>,
    /// Recent frames kept alive across several presents so GPU atlas tiles are never freed early.
    retired: VecDeque<Arc<RenderImage>>,
    load: Option<Task<()>>,
    tick: Option<Task<()>>,
}

impl Backdrop {
    pub(crate) fn new() -> Self {
        Self {
            url: String::new(),
            source: None,
            previous: None,
            switched: Instant::now(),
            shown: None,
            elapsed: 0.,
            last_tick: None,
            composed: None,
            frame: None,
            retired: VecDeque::with_capacity(RETIRED_RING + 1),
            load: None,
            tick: None,
        }
    }

    /// Stops the animation and frees the frames; the next `element` starts it again.
    pub(crate) fn stop(&mut self, window: &mut Window) {
        let had_load = self.load.take().is_some();
        self.tick = None;
        self.last_tick = None;
        self.previous = None;
        self.composed = None;
        self.shown = None;
        if had_load || self.source.is_none() {
            self.url.clear();
        }
        for image in self.frame.take().into_iter().chain(self.retired.drain(..)) {
            if let Err(error) = window.drop_image(image) {
                log::debug!("backdrop frame not freed: {error}");
            }
        }
    }

    fn advance_clock(&mut self, now: Instant, animate: bool) -> f32 {
        if animate {
            if let Some(last) = self.last_tick.replace(now) {
                self.elapsed += (now - last).as_secs_f32().min(0.25);
            }
        } else {
            self.last_tick = None;
        }
        self.elapsed
    }

    fn set_cover<V: 'static>(
        &mut self,
        url: &str,
        get: fn(&mut V) -> &mut Self,
        cx: &mut Context<V>,
    ) {
        if self.url == url
            || (!self.url.is_empty()
                && !url.is_empty()
                && cover::canonical_cache_url(&self.url) == cover::canonical_cache_url(url))
        {
            return;
        }
        self.url = url.to_owned();
        if url.is_empty() {
            self.load = None;
            self.source = None;
            self.previous = None;
            return;
        }
        let request = blur::blurred(cover::sized(url, 226), 5.);
        self.load = Some(cx.spawn(async move |this, cx| {
            let answer = request.await;
            this.update(cx, |this, cx| {
                let backdrop = get(this);
                match answer {
                    Ok(image) => {
                        let old = backdrop.source.replace(image);
                        let raw = (backdrop.switched.elapsed().as_secs_f32()
                            / SWITCH.as_secs_f32())
                        .min(1.);
                        let left = 1. - ease::cubic_bezier(0.42, 0., 0.58, 1.)(raw);
                        backdrop.previous = match (old, backdrop.previous.take()) {
                            (Some(cur), Some(prev)) if raw < 1. => {
                                match (Source::of(&cur), Source::of(&prev)) {
                                    (Some(c), Some(p)) => Some(blend_sources(&c, &p, left)),
                                    _ => Some(cur),
                                }
                            }
                            (Some(cur), _) => Some(cur),
                            (None, prev) => prev,
                        };
                        backdrop.switched = Instant::now();
                        backdrop.composed = None;
                        cx.notify();
                    }
                    Err(error) => log::debug!("backdrop cover: {error}"),
                }
            })
            .ok();
        }));
    }

    fn advance(&mut self, height: u32, animate: bool, window: &mut Window) {
        let now = Instant::now();
        let switching = self.previous.is_some();
        if self.composed.is_some_and(|(at, rows)| {
            rows == height && ((!animate && !switching) || now - at < STEP)
        }) {
            if !animate {
                self.last_tick = None;
            }
            return;
        }
        if self.source.is_none() {
            return;
        }
        let raw = (self.switched.elapsed().as_secs_f32() / SWITCH.as_secs_f32()).min(1.);
        let left = 1. - ease::cubic_bezier(0.42, 0., 0.58, 1.)(raw);
        if raw >= 1. {
            self.previous = None;
        }
        let t = self.advance_clock(now, animate);
        let Some(source) = self.source.as_deref().and_then(Source::of) else {
            return;
        };
        let previous = self.previous.as_deref().and_then(Source::of);
        let Some(pixels) = compose(&source, previous.as_ref().map(|p| (p, left)), height, t) else {
            return;
        };
        let next = Arc::new(RenderImage::new(vec![Frame::new(pixels)]));
        if let Some(prev_frame) = self.frame.replace(next) {
            self.retired.push_back(prev_frame);
            while self.retired.len() > RETIRED_RING {
                if let Some(old) = self.retired.pop_front()
                    && let Err(error) = window.drop_image(old)
                {
                    log::debug!("backdrop frame not freed: {error}");
                }
            }
        }
        self.composed = Some((now, height));
        self.shown.get_or_insert(now);
    }

    fn fade(&self) -> f32 {
        let raw = self.shown.map_or(0., |at| {
            (at.elapsed().as_secs_f32() / FADE_IN.as_secs_f32()).min(1.)
        });
        ease::cubic_bezier(0.42, 0., 0.58, 1.)(raw)
    }

    pub(crate) fn sample(&self, base: Hsla, scrim: Hsla) -> BackdropSample {
        BackdropSample {
            frame: self.frame.clone(),
            fade: self.fade(),
            base,
            scrim,
        }
    }

    /// The layer filling its parent; asks for the next frame of `V` while animating or fading.
    pub(crate) fn element<V: 'static>(
        &mut self,
        url: &str,
        animate: bool,
        corners: Pixels,
        get: fn(&mut V) -> &mut Self,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> impl IntoElement + use<V> {
        self.set_cover(url, get, cx);
        let viewport = window.viewport_size();
        let ratio = f32::from(viewport.height) / f32::from(viewport.width).max(1.);
        let height = ((WIDTH as f32 * ratio).round() as u32).clamp(24, 160);
        self.advance(height, animate, window);
        let fade = self.fade();
        if self.source.is_some() && fade < 1. {
            window.request_animation_frame();
        }
        let active = self.source.is_some() && (animate || self.previous.is_some());
        if active {
            if self.tick.is_none() {
                self.tick = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(STEP).await;
                    this.update(cx, |this, cx| {
                        get(this).tick = None;
                        cx.notify();
                    })
                    .ok();
                }));
            }
        } else {
            self.tick = None;
        }
        let frame = self.frame.clone();
        canvas(
            |_, _, _| (),
            move |bounds: Bounds<Pixels>, (), window, _| {
                let Some(frame) = frame else {
                    return;
                };
                // bleed past the edges so the stretched border never samples outside the frame
                let (dx, dy) = (bounds.size.width * 0.02, bounds.size.height * 0.02);
                let stretched = Bounds::new(
                    bounds.origin - point(dx, dy),
                    size(bounds.size.width + dx * 2., bounds.size.height + dy * 2.),
                );
                window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
                    if let Err(error) = window.paint_image(
                        bounds,
                        stretched,
                        Corners::all(corners),
                        frame,
                        0,
                        false,
                    ) {
                        log::debug!("backdrop not painted: {error}");
                    }
                });
            },
        )
        .size_full()
        .opacity(fade)
    }
}

#[cfg(test)]
mod tests {
    use gpui::px;

    use super::*;

    #[test]
    fn a_flat_cover_stays_flat_and_frames_move() {
        let flat = [40u8, 40, 40, 255].repeat(16);
        let source = Source {
            bytes: &flat,
            width: 4,
            height: 4,
        };
        let frame = compose(&source, None, 40, 3.).unwrap();
        assert!(
            frame
                .pixels()
                .all(|p| p.0[0].abs_diff(40) <= 1 && p.0[3] == 255)
        );

        let ramp: Vec<u8> = (0..16u8)
            .flat_map(|i| [i * 16, 0, 255 - i * 16, 255])
            .collect();
        let source = Source {
            bytes: &ramp,
            width: 4,
            height: 4,
        };
        assert_ne!(
            compose(&source, None, 40, 0.).unwrap().as_raw(),
            compose(&source, None, 40, 8.).unwrap().as_raw()
        );
    }

    #[test]
    fn pausing_freezes_elapsed_time_without_jumping_on_resume() {
        let mut backdrop = Backdrop::new();
        let start = Instant::now();
        assert_eq!(backdrop.advance_clock(start, true), 0.);
        let t1 = backdrop.advance_clock(start + Duration::from_millis(100), true);
        assert!((t1 - 0.1).abs() < 1e-4);

        let paused = backdrop.advance_clock(start + Duration::from_secs(5), false);
        assert!((paused - t1).abs() < 1e-4);

        let resumed = backdrop.advance_clock(start + Duration::from_secs(6), true);
        assert!((resumed - t1).abs() < 1e-4);

        let next = backdrop.advance_clock(start + Duration::from_millis(6050), true);
        assert!((next - (t1 + 0.05)).abs() < 1e-4);
    }

    #[test]
    fn sample_composites_fade_and_scrim_over_base() {
        let pixels = RgbaImage::from_pixel(4, 4, image::Rgba([0, 200, 100, 255]));
        let frame = Arc::new(RenderImage::new(vec![Frame::new(pixels)]));
        let sample = BackdropSample {
            frame: Some(frame),
            fade: 1.,
            base: Rgba {
                r: 0.,
                g: 0.,
                b: 0.,
                a: 1.,
            }
            .into(),
            scrim: Rgba {
                r: 0.,
                g: 0.,
                b: 0.,
                a: 0.70,
            }
            .into(),
        };
        let color = sample
            .sample_at(point(px(10.), px(10.)), size(px(100.), px(100.)))
            .to_rgb();
        // `RenderImage` is BGRA, so R=100, G=200, B=0 scaled by (1 - 0.70) = 0.30.
        assert!((color.r - (100. / 255. * 0.30)).abs() < 0.01);
        assert!((color.g - (200. / 255. * 0.30)).abs() < 0.01);
        assert!(color.b.abs() < 0.01);
        assert_eq!(color.a, 1.);
    }

    #[test]
    fn blend_sources_preserves_exact_mid_transition_colors() {
        let cur_bytes = [0u8, 0, 200, 255].repeat(4);
        let prev_bytes = [200u8, 100, 0, 255].repeat(4);
        let cur = Source {
            bytes: &cur_bytes,
            width: 2,
            height: 2,
        };
        let prev = Source {
            bytes: &prev_bytes,
            width: 2,
            height: 2,
        };
        let mixed = blend_sources(&cur, &prev, 0.25);
        let bytes = mixed.as_bytes(0).unwrap();
        // 75% cur [0, 0, 200] + 25% prev [200, 100, 0] = [50, 25, 150].
        assert_eq!(&bytes[..4], &[50, 25, 150, 255]);
    }
}
