//! Embedded icons, images, fonts, and the http client behind `img("https://…")`.

use std::{borrow::Cow, sync::Arc};

use futures::{FutureExt, future::BoxFuture};
use gpui::{App, AssetSource, SharedString};
use http_client::{AsyncBody, HttpClient, Request, Response, Url, http::HeaderValue};
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "assets"]
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        Ok(Self::get(path).map(|file| file.data))
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        Ok(Self::iter()
            .filter(|name| name.starts_with(path))
            .map(|name| SharedString::from(name.to_string()))
            .collect())
    }
}

/// Decorative fonts only shown in the profile modal and its font picker.
const OPTIONAL_FONT_PREFIXES: [&str; 5] = [
    "fonts/ComicNeue",
    "fonts/LibreBarcode128Text",
    "fonts/PixelifySans",
    "fonts/Playfair",
    "fonts/RubikBrokenFax",
];

fn is_optional_font(name: &str) -> bool {
    OPTIONAL_FONT_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

pub fn load_fonts(cx: &App) -> anyhow::Result<()> {
    let fonts = Assets::iter()
        .filter(|name| name.starts_with("fonts/") && name.ends_with(".ttf") && !is_optional_font(name))
        .filter_map(|name| Assets::get(&name).map(|file| file.data))
        .collect();
    cx.text_system().add_fonts(fonts)
}

/// Loads profile-only decorative fonts on first use.
pub fn load_optional_fonts(cx: &App) {
    static LOADED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if LOADED.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    let fonts = Assets::iter()
        .filter(|name| name.starts_with("fonts/") && name.ends_with(".ttf") && is_optional_font(name))
        .filter_map(|name| Assets::get(&name).map(|file| file.data))
        .collect();
    match cx.text_system().add_fonts(fonts) {
        Ok(()) => LOADED.store(true, std::sync::atomic::Ordering::Release),
        Err(error) => log::error!("optional fonts: {error}"),
    }
}

/// Loads cover art for GPUI's `img()`.
pub struct ImageHttpClient;

impl ImageHttpClient {
    pub fn new() -> anyhow::Result<Arc<Self>> {
        Ok(Arc::new(Self))
    }
}

impl HttpClient for ImageHttpClient {
    fn user_agent(&self) -> Option<&HeaderValue> {
        None
    }

    fn proxy(&self) -> Option<&Url> {
        None
    }

    fn send(
        &self,
        request: Request<AsyncBody>,
    ) -> BoxFuture<'static, anyhow::Result<Response<AsyncBody>>> {
        let method = request.method().as_str().to_owned();
        let url = request.uri().to_string();
        async move {
            anyhow::ensure!(method == "GET", "only GET is supported for images");
            let (status, body) = crate::runtime::io(async move {
                let response = crate::innertube::http()
                    .get(url)
                    .timeout(std::time::Duration::from_secs(20))
                    .send()
                    .await?;
                let status = response.status().as_u16();
                anyhow::Ok((status, response.bytes().await?))
            })
            .await??;
            Ok(Response::builder()
                .status(status)
                .body(AsyncBody::from(body.to_vec()))?)
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_profile_decorative_fonts_are_deferred() {
        let optional: Vec<_> = Assets::iter()
            .filter(|name| name.starts_with("fonts/") && name.ends_with(".ttf") && is_optional_font(name))
            .collect();
        let core: Vec<_> = Assets::iter()
            .filter(|name| name.starts_with("fonts/") && name.ends_with(".ttf") && !is_optional_font(name))
            .collect();
        assert_eq!(optional.len(), 8);
        assert!(core.iter().any(|name| name.contains("ResonanceSans-Regular")));
        assert!(core.iter().any(|name| name.contains("ResonanceDisplay-Bold")));
        assert!(core.iter().any(|name| name.contains("GeistMono-Regular")));
    }
}
