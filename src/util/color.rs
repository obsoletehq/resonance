//! Color maths of `src/shared/lib`: `color.ts`, `hsvColor.ts`, `imageTone.ts`, and the colors of a cover.

use std::{f32::consts::TAU, sync::LazyLock};

use gpui::{Hsla, Rgba};
use image::{DynamicImage, RgbaImage, imageops::FilterType};
use parking_lot::Mutex;

use super::blur::{Lru, blocking, load_image};

/// `rgb()` with an alpha, as a GPUI color.
pub fn rgb_alpha(rgb: [u8; 3], alpha: f32) -> Hsla {
    Rgba {
        r: f32::from(rgb[0]) / 255.,
        g: f32::from(rgb[1]) / 255.,
        b: f32::from(rgb[2]) / 255.,
        a: alpha,
    }
    .into()
}

/// Hue, saturation and lightness, all 0..1.
pub fn rgb_to_hsl(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let (r, g, b) = (
        f32::from(r) / 255.,
        f32::from(g) / 255.,
        f32::from(b) / 255.,
    );
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.;
    if max == min {
        return (0., 0., l);
    }
    let d = max - min;
    let s = if l > 0.5 {
        d / (2. - max - min)
    } else {
        d / (max + min)
    };
    let h = if max == r {
        (g - b) / d + if g < b { 6. } else { 0. }
    } else if max == g {
        (b - r) / d + 2.
    } else {
        (r - g) / d + 4.
    };
    (h / 6., s, l)
}

/// The inverse of [`rgb_to_hsl`].
pub fn hsl_to_rgb(h: f32, s: f32, l: f32) -> [u8; 3] {
    let byte = |v: f32| (v * 255.).round().clamp(0., 255.) as u8;
    if s == 0. {
        return [byte(l); 3];
    }
    let q = if l < 0.5 { l * (1. + s) } else { l + s - l * s };
    let p = 2. * l - q;
    let channel = |mut t: f32| {
        if t < 0. {
            t += 1.;
        }
        if t > 1. {
            t -= 1.;
        }
        if t < 1. / 6. {
            p + (q - p) * 6. * t
        } else if t < 0.5 {
            q
        } else if t < 2. / 3. {
            p + (q - p) * (2. / 3. - t) * 6.
        } else {
            p
        }
    };
    [
        byte(channel(h + 1. / 3.)),
        byte(channel(h)),
        byte(channel(h - 1. / 3.)),
    ]
}

/// Hue in degrees, saturation and value 0..1.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Hsv {
    pub h: f32,
    pub s: f32,
    pub v: f32,
}

/// `#rrggbb` as bytes.
pub fn parse_hex(hex: &str) -> Option<[u8; 3]> {
    let digits = hex.strip_prefix('#')?;
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let value = u32::from_str_radix(digits, 16).ok()?;
    Some([(value >> 16) as u8, (value >> 8) as u8, value as u8])
}

/// `#RRGGBB`.
pub fn hsv_to_hex(Hsv { h, s, v }: Hsv) -> String {
    let hue = h.rem_euclid(360.);
    let channel = |n: f32| {
        let k = (n + hue / 60.) % 6.;
        let value = v - v * s * k.min(4. - k).clamp(0., 1.);
        (value * 255.).round() as u8
    };
    format!("#{:02X}{:02X}{:02X}", channel(5.), channel(3.), channel(1.))
}

/// HSV of `#rrggbb`; black for anything else.
pub fn hex_to_hsv(hex: &str) -> Hsv {
    let [r, g, b] = parse_hex(hex)
        .unwrap_or_default()
        .map(|c| f32::from(c) / 255.);
    let max = r.max(g).max(b);
    let delta = max - r.min(g).min(b);
    let mut h = 0.;
    if delta > 0. {
        h = if max == r {
            ((g - b) / delta) % 6.
        } else if max == g {
            (b - r) / delta + 2.
        } else {
            (r - g) / delta + 4.
        };
        h = (h * 60. + 360.) % 360.;
    }
    Hsv {
        h,
        s: if max == 0. { 0. } else { delta / max },
        v: max,
    }
}

fn square(image: &DynamicImage, side: u32) -> RgbaImage {
    image
        .resize_exact(side, side, FilterType::Triangle)
        .to_rgba8()
}

const HUE_BUCKETS: usize = 24;

/// The hue that covers most of the image as a deep fill for a page header; `None` for a
/// fully transparent image (`extractBannerRgb`).
pub fn extract_banner_rgb(image: &DynamicImage) -> Option<[u8; 3]> {
    let pixels = square(image, 48);
    let mut weight = [0.0f32; HUE_BUCKETS];
    let mut sat = [0.0f32; HUE_BUCKETS];
    let mut hue_x = [0.0f32; HUE_BUCKETS];
    let mut hue_y = [0.0f32; HUE_BUCKETS];
    let (mut total, mut colored) = (0u32, 0u32);
    for pixel in pixels.pixels() {
        let [r, g, b, a] = pixel.0;
        if a < 128 {
            continue;
        }
        total += 1;
        let (h, s, l) = rgb_to_hsl(r, g, b);
        if s < 0.2 || !(0.1..=0.9).contains(&l) {
            continue;
        }
        colored += 1;
        let w = s * (1. - (l - 0.5).abs());
        let bucket = ((h * HUE_BUCKETS as f32) as usize).min(HUE_BUCKETS - 1);
        weight[bucket] += w;
        sat[bucket] += s * w;
        // hue is circular, so it is averaged as an angle
        hue_x[bucket] += (h * TAU).cos() * w;
        hue_y[bucket] += (h * TAU).sin() * w;
    }
    if total == 0 {
        return None;
    }
    if (colored as f32) / (total as f32) < 0.06 {
        return Some(hsl_to_rgb(0., 0., 0.22));
    }
    let mut best = 0;
    let mut best_score = -1.0f32;
    for b in 0..HUE_BUCKETS {
        let prev = weight[(b + HUE_BUCKETS - 1) % HUE_BUCKETS];
        let next = weight[(b + 1) % HUE_BUCKETS];
        let score = weight[b] + 0.5 * (prev + next);
        if score > best_score {
            best_score = score;
            best = b;
        }
    }
    let (mut x, mut y, mut w, mut s) = (0., 0., 0., 0.);
    for offset in [HUE_BUCKETS - 1, 0, 1] {
        let k = (best + offset) % HUE_BUCKETS;
        x += hue_x[k];
        y += hue_y[k];
        w += weight[k];
        s += sat[k];
    }
    let hue = (f32::atan2(y, x) / TAU).rem_euclid(1.);
    let average = if w > 0. { s / w } else { 0.5 };
    Some(hsl_to_rgb(hue, (average * 1.2).clamp(0.5, 0.8), 0.27))
}

/// Extracts the hue of the largest, brightest colorful region as `#RRGGBB` for dark-mode accents;
/// returns `None` for transparent or nearly monochrome images.
pub fn extract_artwork_accent_hex(image: &DynamicImage) -> Option<String> {
    let pixels = square(image, 48);
    let mut weight = [0.0f32; HUE_BUCKETS];
    let mut sat = [0.0f32; HUE_BUCKETS];
    let mut lum = [0.0f32; HUE_BUCKETS];
    let mut hue_x = [0.0f32; HUE_BUCKETS];
    let mut hue_y = [0.0f32; HUE_BUCKETS];
    let (mut total, mut colored) = (0u32, 0u32);
    for pixel in pixels.pixels() {
        let [r, g, b, a] = pixel.0;
        if a < 128 {
            continue;
        }
        total += 1;
        let (h, s, l) = rgb_to_hsl(r, g, b);
        if s < 0.18 || !(0.15..=0.94).contains(&l) {
            continue;
        }
        colored += 1;
        let brightness = l.min(0.85) / 0.85;
        let w = (0.25 + 0.75 * s) * (0.05 + 0.95 * brightness * brightness);
        let bucket = ((h * HUE_BUCKETS as f32) as usize).min(HUE_BUCKETS - 1);
        weight[bucket] += w;
        sat[bucket] += s * w;
        lum[bucket] += l * w;
        hue_x[bucket] += (h * TAU).cos() * w;
        hue_y[bucket] += (h * TAU).sin() * w;
    }
    if total == 0 || (colored as f32) / (total as f32) < 0.05 {
        return None;
    }
    let mut best = 0;
    let mut best_score = -1.0f32;
    for b in 0..HUE_BUCKETS {
        let prev = weight[(b + HUE_BUCKETS - 1) % HUE_BUCKETS];
        let next = weight[(b + 1) % HUE_BUCKETS];
        let score = weight[b] + 0.5 * (prev + next);
        if score > best_score {
            best_score = score;
            best = b;
        }
    }
    let (mut x, mut y, mut w, mut s, mut l) = (0., 0., 0., 0., 0.);
    for offset in [HUE_BUCKETS - 1, 0, 1] {
        let k = (best + offset) % HUE_BUCKETS;
        x += hue_x[k];
        y += hue_y[k];
        w += weight[k];
        s += sat[k];
        l += lum[k];
    }
    if w <= 0. {
        return None;
    }
    let hue = (f32::atan2(y, x) / TAU).rem_euclid(1.);
    let accent_s = (s / w * 1.15).clamp(0.45, 0.95);
    let accent_l = (l / w).clamp(0.62, 0.78);
    let [r, g, b] = hsl_to_rgb(hue, accent_s, accent_l);
    Some(format!("#{r:02X}{g:02X}{b:02X}"))
}

/// The same hue as a pale tint for the light theme.
pub fn light_banner_rgb(deep: [u8; 3]) -> [u8; 3] {
    let (h, s, _) = rgb_to_hsl(deep[0], deep[1], deep[2]);
    hsl_to_rgb(h, s.min(0.6) * 0.85, 0.84)
}

/// Brightness and colorfulness of a picture (`ImageTone`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ImageTone {
    pub luminance: f32,
    pub colorfulness: f32,
    pub hue: Option<f32>,
}

/// `toneFromPixels` over RGBA bytes.
pub fn tone_from_pixels(data: &[u8]) -> ImageTone {
    let (mut luma, mut sat, mut hue_x, mut hue_y) = (0., 0., 0.0f32, 0.0f32);
    let (mut pixels, mut saturated) = (0u32, 0u32);
    for &[r, g, b, a] in data.as_chunks::<4>().0 {
        if a < 128 {
            continue;
        }
        pixels += 1;
        luma += (0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b)) / 255.;
        let (h, s, l) = rgb_to_hsl(r, g, b);
        if l > 0.1 && l < 0.9 {
            sat += s;
            saturated += 1;
            hue_x += (h * TAU).cos() * s;
            hue_y += (h * TAU).sin() * s;
        }
    }
    if pixels == 0 {
        return ImageTone::default();
    }
    ImageTone {
        luminance: luma / pixels as f32,
        colorfulness: if saturated > 0 {
            sat / saturated as f32 * (saturated as f32 / pixels as f32)
        } else {
            0.
        },
        hue: (hue_x.abs() + hue_y.abs() > 1e-6).then(|| (f32::atan2(hue_y, hue_x) / TAU + 1.) % 1.),
    }
}

/// A header fill in both themes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BannerColors {
    pub dark: [u8; 3],
    pub light: [u8; 3],
}

static BANNER: LazyLock<Mutex<Lru<String, BannerColors>>> =
    LazyLock::new(|| Mutex::new(Lru::new(64)));
static ARTWORK_ACCENT: LazyLock<Mutex<Lru<String, Option<String>>>> =
    LazyLock::new(|| Mutex::new(Lru::new(64)));

/// Banner colors already read for `url`.
pub fn cached_banner(url: &str) -> Option<BannerColors> {
    BANNER.lock().get(&url.to_owned())
}

/// The banner colors of the image at `url`, cached (`useBannerColor`).
pub async fn banner(url: String) -> anyhow::Result<BannerColors> {
    if let Some(found) = cached_banner(&url) {
        return Ok(found);
    }
    let image = load_image(url.clone()).await?;
    let deep = blocking(move || extract_banner_rgb(&image))
        .await?
        .ok_or_else(|| anyhow::anyhow!("the image is transparent"))?;
    let colors = BannerColors {
        dark: deep,
        light: light_banner_rgb(deep),
    };
    BANNER.lock().insert(url, colors);
    Ok(colors)
}

/// Bright dominant artwork accent hex for `url`, cached (`None` for monochrome/transparent art).
pub async fn artwork_accent(url: String) -> anyhow::Result<Option<String>> {
    if let Some(found) = ARTWORK_ACCENT.lock().get(&url) {
        return Ok(found);
    }
    let image = load_image(url.clone()).await?;
    let accent = blocking(move || extract_artwork_accent_hex(&image)).await?;
    ARTWORK_ACCENT.lock().insert(url, accent.clone());
    Ok(accent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(rgb: [u8; 3]) -> DynamicImage {
        DynamicImage::ImageRgba8(RgbaImage::from_pixel(
            8,
            8,
            image::Rgba([rgb[0], rgb[1], rgb[2], 255]),
        ))
    }

    #[test]
    fn hsl_round_trip() {
        for rgb in [[255, 0, 0], [12, 200, 90], [83, 77, 255], [128, 128, 128]] {
            let (h, s, l) = rgb_to_hsl(rgb[0], rgb[1], rgb[2]);
            assert_eq!(hsl_to_rgb(h, s, l), rgb);
        }
    }

    #[test]
    fn hsv_round_trip() {
        for hex in ["#FF0000", "#DCF4CA", "#000000", "#4D71FF"] {
            assert_eq!(hsv_to_hex(hex_to_hsv(hex)), hex);
        }
    }

    #[test]
    fn colorless_banner_is_neutral() {
        assert_eq!(extract_banner_rgb(&solid([90, 90, 90])), Some([56, 56, 56]));
    }

    #[test]
    fn artwork_accent_is_none_for_monochrome_cover() {
        assert_eq!(extract_artwork_accent_hex(&solid([90, 90, 90])), None);
        assert_eq!(extract_artwork_accent_hex(&solid([240, 240, 240])), None);
    }

    #[test]
    fn artwork_accent_prefers_large_bright_region_over_dark_background() {
        let image = RgbaImage::from_fn(48, 48, |x, y| {
            if x >= 12 && x < 36 && y >= 12 && y < 36 {
                image::Rgba([255, 140, 20, 255])
            } else {
                image::Rgba([20, 35, 95, 255])
            }
        });
        let hex = extract_artwork_accent_hex(&DynamicImage::ImageRgba8(image)).unwrap();
        let [r, g, b] = parse_hex(&hex).unwrap();
        let (h, s, l) = rgb_to_hsl(r, g, b);
        assert!(h < 0.16 || h > 0.94, "expected warm orange hue, got {h}");
        assert!(s >= 0.45 && (0.615..=0.785).contains(&l), "got s={s}, l={l}");
    }

    #[test]
    fn artwork_accent_ignores_small_dot_and_clamps_lightness() {
        let image = RgbaImage::from_fn(48, 48, |x, y| {
            if x < 6 && y < 6 {
                image::Rgba([255, 0, 0, 255])
            } else {
                image::Rgba([40, 180, 255, 255])
            }
        });
        let hex = extract_artwork_accent_hex(&DynamicImage::ImageRgba8(image)).unwrap();
        let [r, g, b] = parse_hex(&hex).unwrap();
        let (h, _, l) = rgb_to_hsl(r, g, b);
        assert!((0.48..=0.62).contains(&h), "expected cyan/blue hue, got {h}");
        assert!(
            (0.615..=0.785).contains(&l),
            "expected readable lightness, got {l}"
        );
    }
}
