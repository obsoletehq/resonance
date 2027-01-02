use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::LazyLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, bail, ensure};
use futures::stream::{self, StreamExt as _};
use regex::Regex;
use serde::{Deserialize, Serialize};
use url::form_urlencoded;

use crate::{state::font_store::write_atomic, storage, util::sha256::Sha256};

const CATALOG_URL: &str = "https://fonts.google.com/metadata/fonts";
const CSS2_URL: &str = "https://fonts.googleapis.com/css2";
const TTF_USER_AGENT: &str = "Mozilla/5.0";
const XSSI_PREFIX: &str = ")]}'";
const CATALOG_TTL_SECS: u64 = 24 * 60 * 60;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CATALOG_BYTES: usize = 16 * 1024 * 1024;
const MAX_CSS_BYTES: usize = 512 * 1024;
const MAX_FONT_FILE_BYTES: usize = 16 * 1024 * 1024;
const MAX_SPECIMEN_BYTES: usize = 2 * 1024 * 1024;
const DOWNLOAD_CONCURRENCY: usize = 4;
const PREFERRED_WEIGHTS: [u16; 6] = [300, 400, 500, 600, 700, 800];
const PREVIEW_PREFIX: &str = "__rf_preview_";
const ALLOWED_FONT_HOST: &str = "fonts.gstatic.com";
const ALLOWED_REDIRECT_HOSTS: [&str; 3] = [
    "fonts.google.com",
    "fonts.googleapis.com",
    ALLOWED_FONT_HOST,
];
const MAX_REDIRECTS: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogFont {
    pub family: String,
    pub category: String,
    pub weights: Vec<u16>,
    pub popularity: u32,
}

#[derive(Serialize, Deserialize)]
struct CachedCatalog {
    fetched_at_secs: u64,
    fonts: Vec<CatalogFont>,
}

#[derive(Deserialize)]
struct RawCatalog {
    #[serde(rename = "familyMetadataList")]
    family_metadata_list: Vec<RawFamily>,
}

#[derive(Deserialize)]
struct RawFamily {
    family: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    fonts: HashMap<String, serde::de::IgnoredAny>,
    #[serde(default)]
    popularity: u32,
}

fn is_allowed_redirect_url(url: &url::Url) -> bool {
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| ALLOWED_REDIRECT_HOSTS.contains(&host))
}

static CLIENT: LazyLock<std::result::Result<reqwest::Client, String>> = LazyLock::new(|| {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            attempt.error("too many redirects")
        } else if is_allowed_redirect_url(attempt.url()) {
            attempt.follow()
        } else {
            attempt.error("disallowed redirect host or scheme")
        }
    });
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .user_agent(TTF_USER_AGENT)
        .redirect(policy)
        .build()
        .map_err(|error| error.to_string())
});

fn client() -> Result<&'static reqwest::Client> {
    CLIENT
        .as_ref()
        .map_err(|error| anyhow::anyhow!("google fonts http client unavailable: {error}"))
}

async fn read_capped_bytes(mut response: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>> {
    if let Some(len) = response.content_length() {
        ensure!(len as usize <= max_bytes, "response exceeded size limit");
    }
    let mut out = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("failed to read response body")?
    {
        ensure!(
            out.len().saturating_add(chunk.len()) <= max_bytes,
            "response exceeded size limit"
        );
        out.extend_from_slice(&chunk);
    }
    ensure!(!out.is_empty(), "response body was empty");
    Ok(out)
}

async fn read_capped_text(response: reqwest::Response, max_bytes: usize) -> Result<String> {
    let bytes = read_capped_bytes(response, max_bytes).await?;
    String::from_utf8(bytes).context("response body was not valid UTF-8")
}

static FACE_BLOCK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)@font-face\s*\{([^}]*)\}").expect("valid regex"));
static WEIGHT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"font-weight\s*:\s*(\d+)").expect("valid regex"));
static SRC_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"url\(\s*['"]?([^'")\s]+)['"]?\s*\)"#).expect("valid regex"));

pub fn preview_family_name(family: &str) -> String {
    format!("{PREVIEW_PREFIX}{family}")
}

fn catalog_cache_path() -> PathBuf {
    storage::data_dir().join("fonts").join("catalog-cache.json")
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn strip_xssi_prefix(raw: &str) -> &str {
    let trimmed = raw.trim_start_matches('\u{feff}');
    if let Some(rest) = trimmed.strip_prefix(XSSI_PREFIX) {
        rest.strip_prefix('\n')
            .or_else(|| rest.strip_prefix("\r\n"))
            .unwrap_or(rest)
    } else {
        trimmed
    }
}

pub fn parse_catalog(raw: &str) -> Result<Vec<CatalogFont>> {
    let json = strip_xssi_prefix(raw);
    let parsed: RawCatalog =
        serde_json::from_str(json).context("invalid Google Fonts catalog JSON")?;
    let mut fonts: Vec<CatalogFont> = parsed
        .family_metadata_list
        .into_iter()
        .filter_map(|entry| {
            let family = entry.family.trim().to_owned();
            if family.is_empty() {
                return None;
            }
            let mut weights: Vec<u16> = entry
                .fonts
                .keys()
                .filter_map(|key| key.parse::<u16>().ok())
                .filter(|w| (100..=1000).contains(w))
                .collect();
            weights.sort_unstable();
            weights.dedup();
            if weights.is_empty() {
                return None;
            }
            let popularity = if entry.popularity == 0 {
                u32::MAX
            } else {
                entry.popularity
            };
            Some(CatalogFont {
                family,
                category: entry.category,
                weights,
                popularity,
            })
        })
        .collect();
    fonts.sort_by(|a, b| {
        a.popularity
            .cmp(&b.popularity)
            .then_with(|| a.family.cmp(&b.family))
    });
    Ok(fonts)
}

fn read_cached_catalog(now: u64) -> Option<Vec<CatalogFont>> {
    let bytes = fs::read(catalog_cache_path()).ok()?;
    let cached: CachedCatalog = serde_json::from_slice(&bytes).ok()?;
    if cached.fonts.is_empty() || now.saturating_sub(cached.fetched_at_secs) >= CATALOG_TTL_SECS {
        return None;
    }
    Some(cached.fonts)
}

fn write_cached_catalog(fonts: &[CatalogFont], now: u64) {
    let path = catalog_cache_path();
    let payload = CachedCatalog {
        fetched_at_secs: now,
        fonts: fonts.to_vec(),
    };
    let Ok(bytes) = serde_json::to_vec(&payload) else {
        return;
    };
    if let Err(error) = write_atomic(&path, &bytes) {
        log::debug!("google fonts cache write: {error}");
    }
}

pub async fn fetch_catalog(force_refresh: bool) -> Result<Vec<CatalogFont>> {
    let now = now_secs();
    if !force_refresh
        && let Ok(Some(cached)) =
            tokio::task::spawn_blocking(move || read_cached_catalog(now)).await
    {
        return Ok(cached);
    }
    let response = client()?
        .get(CATALOG_URL)
        .send()
        .await
        .context("failed to fetch Google Fonts catalog")?
        .error_for_status()
        .context("Google Fonts catalog returned error status")?;
    let body = read_capped_text(response, MAX_CATALOG_BYTES)
        .await
        .context("failed to read Google Fonts catalog")?;
    let fonts = parse_catalog(&body)?;
    ensure!(!fonts.is_empty(), "Google Fonts catalog was empty");
    let to_cache = fonts.clone();
    let _ = tokio::task::spawn_blocking(move || write_cached_catalog(&to_cache, now)).await;
    Ok(fonts)
}

pub fn search_catalog(catalog: &[CatalogFont], query: &str, limit: usize) -> Vec<CatalogFont> {
    if limit == 0 {
        return Vec::new();
    }
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return catalog.iter().take(limit).cloned().collect();
    }
    let mut scored: Vec<(u8, usize, &CatalogFont)> = catalog
        .iter()
        .enumerate()
        .filter_map(|(ix, font)| {
            let hay = font.family.to_lowercase();
            let tier = if hay == needle {
                0
            } else if hay.starts_with(&needle) {
                1
            } else if hay
                .split(|c: char| !c.is_alphanumeric())
                .any(|word| word.starts_with(&needle))
            {
                2
            } else if hay.contains(&needle) {
                3
            } else {
                return None;
            };
            Some((tier, ix, font))
        })
        .collect();
    scored.sort_by_key(|(tier, ix, _)| (*tier, *ix));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, _, font)| font.clone())
        .collect()
}

pub fn target_weights(available: &[u16]) -> Vec<u16> {
    let mut selected: Vec<u16> = PREFERRED_WEIGHTS
        .into_iter()
        .filter(|w| available.contains(w))
        .collect();
    if selected.is_empty() {
        selected = available.to_vec();
        selected.sort_unstable();
        selected.dedup();
    }
    if selected.is_empty() {
        selected.push(400);
    }
    selected
}

fn closest_weight(available: &[u16], target: u16) -> u16 {
    available
        .iter()
        .copied()
        .min_by_key(|w| (w.abs_diff(target), *w))
        .unwrap_or(target)
}

fn encode_query_value(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn css2_url(family: &str, weights: &[u16], text: Option<&str>) -> String {
    let weights_str = weights
        .iter()
        .map(|w| w.to_string())
        .collect::<Vec<_>>()
        .join(";");
    let mut url = format!(
        "{CSS2_URL}?family={}:wght@{weights_str}",
        encode_query_value(family)
    );
    if let Some(text) = text {
        url.push_str("&text=");
        url.push_str(&encode_query_value(text));
    }
    url
}

fn is_allowed_font_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    parsed.scheme() == "https" && parsed.host_str() == Some(ALLOWED_FONT_HOST)
}

pub fn parse_css_faces(css: &str) -> Vec<(u16, String)> {
    let mut out = Vec::new();
    for caps in FACE_BLOCK_RE.captures_iter(css) {
        let block = &caps[1];
        let weight = WEIGHT_RE
            .captures(block)
            .and_then(|c| c[1].parse::<u16>().ok())
            .unwrap_or(400);
        let Some(url) = SRC_URL_RE.captures(block).map(|c| c[1].to_owned()) else {
            continue;
        };
        if is_allowed_font_url(&url) {
            out.push((weight, url));
        }
    }
    out
}

async fn download_bytes(url: &str, max_bytes: usize) -> Result<Vec<u8>> {
    ensure!(is_allowed_font_url(url), "disallowed font URL host");
    let response = client()?
        .get(url)
        .send()
        .await
        .context("failed to download font file")?
        .error_for_status()
        .context("font file returned error status")?;
    ensure!(
        is_allowed_font_url(response.url().as_str()),
        "disallowed final font URL host"
    );
    read_capped_bytes(response, max_bytes)
        .await
        .context("failed to read font bytes")
}

pub async fn download_family_files(
    family: &str,
    available_weights: &[u16],
) -> Result<Vec<(u16, Vec<u8>)>> {
    let weights = target_weights(available_weights);
    let url = css2_url(family, &weights, None);
    let response = client()?
        .get(&url)
        .send()
        .await
        .context("failed to fetch Google Fonts CSS")?
        .error_for_status()
        .context("Google Fonts CSS returned error status")?;
    let css = read_capped_text(response, MAX_CSS_BYTES)
        .await
        .context("failed to read Google Fonts CSS")?;
    let faces = parse_css_faces(&css);
    ensure!(
        !faces.is_empty(),
        "no downloadable TTF faces found for {family}"
    );
    let mut seen_weights = Vec::new();
    let unique_faces: Vec<(u16, String)> = faces
        .into_iter()
        .filter(|(w, _)| {
            if seen_weights.contains(w) {
                false
            } else {
                seen_weights.push(*w);
                true
            }
        })
        .collect();
    let results: Vec<Result<(u16, Vec<u8>)>> = stream::iter(unique_faces)
        .map(|(weight, face_url)| async move {
            let bytes = download_bytes(&face_url, MAX_FONT_FILE_BYTES).await?;
            Ok((weight, bytes))
        })
        .buffer_unordered(DOWNLOAD_CONCURRENCY)
        .collect()
        .await;
    let mut files = Vec::with_capacity(results.len());
    for result in results {
        files.push(result?);
    }
    files.sort_by_key(|(weight, _)| *weight);
    Ok(files)
}

pub async fn fetch_specimen_ttf(family: &str, available_weights: &[u16]) -> Result<Vec<u8>> {
    let weight = closest_weight(available_weights, 400);
    let url = css2_url(family, &[weight], Some(family));
    let response = client()?
        .get(&url)
        .send()
        .await
        .context("failed to fetch specimen CSS")?
        .error_for_status()
        .context("specimen CSS returned error status")?;
    let css = read_capped_text(response, MAX_CSS_BYTES)
        .await
        .context("failed to read specimen CSS")?;
    let Some((_, face_url)) = parse_css_faces(&css).into_iter().next() else {
        bail!("no specimen TTF found for {family}");
    };
    let raw = download_bytes(&face_url, MAX_SPECIMEN_BYTES).await?;
    rewrite_ttf_family_name(&raw, &preview_family_name(family))
}

fn read_u16_be(data: &[u8], offset: usize) -> Result<u16> {
    let end = offset.checked_add(2).context("u16 offset overflow")?;
    let slice = data.get(offset..end).context("truncated SFNT u16")?;
    Ok(u16::from_be_bytes([slice[0], slice[1]]))
}

fn read_u32_be(data: &[u8], offset: usize) -> Result<u32> {
    let end = offset.checked_add(4).context("u32 offset overflow")?;
    let slice = data.get(offset..end).context("truncated SFNT u32")?;
    Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn sfnt_checksum(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    let mut i = 0;
    while i < data.len() {
        let b0 = data[i];
        let b1 = data.get(i + 1).copied().unwrap_or(0);
        let b2 = data.get(i + 2).copied().unwrap_or(0);
        let b3 = data.get(i + 3).copied().unwrap_or(0);
        sum = sum.wrapping_add(u32::from_be_bytes([b0, b1, b2, b3]));
        i += 4;
    }
    sum
}

fn sanitize_postscript_name(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        let mapped = if ch == ' ' {
            '-'
        } else if ch.is_ascii_graphic() && !"[](){}<>/%".contains(ch) {
            ch
        } else {
            continue;
        };
        out.push(mapped);
    }
    if out.len() <= 63 && !out.is_empty() {
        return out;
    }
    let mut hasher = Sha256::new();
    hasher.update(name.as_bytes());
    let digest = hasher.finalize_hex();
    let suffix = &digest[..8];
    let prefix: String = out.chars().take(54).collect();
    format!("{prefix}-{suffix}")
}

fn encode_name_string(platform_id: u16, encoding_id: u16, value: &str) -> Vec<u8> {
    if platform_id == 0 || (platform_id == 3 && (encoding_id == 1 || encoding_id == 10)) {
        value.encode_utf16().flat_map(u16::to_be_bytes).collect()
    } else {
        value
            .chars()
            .map(|c| if c.is_ascii() { c as u8 } else { b'?' })
            .collect()
    }
}

/// Rewrites OpenType family/full/PostScript/typographic-family name entries so a subsetted
/// specimen font never collides with the full font family in GPUI's TextSystem cache.
pub fn rewrite_ttf_family_name(data: &[u8], new_family: &str) -> Result<Vec<u8>> {
    ensure!(data.len() >= 12, "font data too short");
    let sfnt = &data[0..4];
    ensure!(
        sfnt == [0x00, 0x01, 0x00, 0x00] || sfnt == b"true" || sfnt == b"OTTO",
        "unsupported SFNT font header"
    );
    let num_tables = read_u16_be(data, 4)? as usize;
    let dir_end = 12usize
        .checked_add(num_tables.checked_mul(16).context("table count overflow")?)
        .context("table directory overflow")?;
    ensure!(data.len() >= dir_end, "truncated table directory");

    let mut name_entry: Option<(usize, usize, usize)> = None;
    let mut head_entry: Option<(usize, usize, usize)> = None;
    for i in 0..num_tables {
        let entry_off = 12 + i * 16;
        let tag = &data[entry_off..entry_off + 4];
        let offset = read_u32_be(data, entry_off + 8)? as usize;
        let length = read_u32_be(data, entry_off + 12)? as usize;
        let end = offset
            .checked_add(length)
            .context("table bounds overflow")?;
        ensure!(end <= data.len(), "table extends past end of file");
        if tag == b"name" {
            name_entry = Some((entry_off, offset, length));
        } else if tag == b"head" {
            head_entry = Some((entry_off, offset, length));
        }
    }
    let (name_dir_off, name_off, name_len) = name_entry.context("missing name table")?;
    let name_table = &data[name_off..name_off + name_len];
    ensure!(name_table.len() >= 6, "truncated name table");
    let format = read_u16_be(name_table, 0)?;
    ensure!(format == 0, "unsupported name table format {format}");
    let count = read_u16_be(name_table, 2)? as usize;
    let string_offset = read_u16_be(name_table, 4)? as usize;
    let records_end = 6usize
        .checked_add(count.checked_mul(12).context("name record overflow")?)
        .context("name records end overflow")?;
    ensure!(records_end <= name_table.len(), "truncated name records");
    ensure!(string_offset <= name_table.len(), "invalid stringOffset");

    let ps_name = sanitize_postscript_name(new_family);
    let mut new_records = Vec::with_capacity(count * 12);
    let mut new_strings = Vec::new();
    for i in 0..count {
        let rec_off = 6 + i * 12;
        let platform_id = read_u16_be(name_table, rec_off)?;
        let encoding_id = read_u16_be(name_table, rec_off + 2)?;
        let language_id = read_u16_be(name_table, rec_off + 4)?;
        let name_id = read_u16_be(name_table, rec_off + 6)?;
        let old_len = read_u16_be(name_table, rec_off + 8)? as usize;
        let old_off = read_u16_be(name_table, rec_off + 10)? as usize;

        let encoded = match name_id {
            1 | 4 | 16 => encode_name_string(platform_id, encoding_id, new_family),
            3 | 6 => encode_name_string(platform_id, encoding_id, &ps_name),
            _ => {
                let start = string_offset
                    .checked_add(old_off)
                    .context("name string start overflow")?;
                let end = start
                    .checked_add(old_len)
                    .context("name string end overflow")?;
                ensure!(end <= name_table.len(), "name string out of bounds");
                name_table[start..end].to_vec()
            }
        };
        let new_str_off = u16::try_from(new_strings.len()).context("name table overflow")?;
        let new_str_len = u16::try_from(encoded.len()).context("name string too long")?;
        new_strings.extend_from_slice(&encoded);

        new_records.extend_from_slice(&platform_id.to_be_bytes());
        new_records.extend_from_slice(&encoding_id.to_be_bytes());
        new_records.extend_from_slice(&language_id.to_be_bytes());
        new_records.extend_from_slice(&name_id.to_be_bytes());
        new_records.extend_from_slice(&new_str_len.to_be_bytes());
        new_records.extend_from_slice(&new_str_off.to_be_bytes());
    }

    let new_string_offset = u16::try_from(6 + new_records.len()).context("name header overflow")?;
    let mut new_name_table = Vec::with_capacity(6 + new_records.len() + new_strings.len());
    new_name_table.extend_from_slice(&0u16.to_be_bytes());
    new_name_table.extend_from_slice(&(count as u16).to_be_bytes());
    new_name_table.extend_from_slice(&new_string_offset.to_be_bytes());
    new_name_table.extend_from_slice(&new_records);
    new_name_table.extend_from_slice(&new_strings);

    let mut out = data.to_vec();
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
    let new_name_off = out.len();
    let new_name_len = new_name_table.len();
    let new_name_sum = sfnt_checksum(&new_name_table);
    out.extend_from_slice(&new_name_table);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }

    out[name_dir_off + 4..name_dir_off + 8].copy_from_slice(&new_name_sum.to_be_bytes());
    out[name_dir_off + 8..name_dir_off + 12].copy_from_slice(&(new_name_off as u32).to_be_bytes());
    out[name_dir_off + 12..name_dir_off + 16].copy_from_slice(&(new_name_len as u32).to_be_bytes());

    if let Some((head_dir_off, head_off, head_len)) = head_entry
        && head_len >= 12
    {
        out[head_off + 8..head_off + 12].copy_from_slice(&[0, 0, 0, 0]);
        let head_sum = sfnt_checksum(&out[head_off..head_off + head_len]);
        out[head_dir_off + 4..head_dir_off + 8].copy_from_slice(&head_sum.to_be_bytes());
        let total = sfnt_checksum(&out);
        let adjustment = 0xB1B0_AFBAu32.wrapping_sub(total);
        out[head_off + 8..head_off + 12].copy_from_slice(&adjustment.to_be_bytes());
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assets::Assets;

    #[test]
    fn parses_catalog_and_strips_xssi_prefix() {
        let raw = ")]}'\n{\"familyMetadataList\":[\
            {\"family\":\"Inter\",\"category\":\"Sans Serif\",\"popularity\":2,\"fonts\":{\"400\":{},\"400i\":{},\"700\":{}}},\
            {\"family\":\"Alpha\",\"category\":\"Serif\",\"popularity\":1,\"fonts\":{\"300\":{},\"500\":{}}},\
            {\"family\":\"ItalicOnly\",\"category\":\"Serif\",\"popularity\":1,\"fonts\":{\"400i\":{}}}\
        ]}";
        let fonts = parse_catalog(raw).expect("catalog parses");
        assert_eq!(fonts.len(), 2);
        assert_eq!(fonts[0].family, "Alpha");
        assert_eq!(fonts[1].family, "Inter");
        assert_eq!(fonts[1].weights, vec![400, 700]);
    }

    #[test]
    fn search_ranks_exact_prefix_word_and_substring() {
        let font = |family: &str, popularity: u32| CatalogFont {
            family: family.into(),
            category: "Sans Serif".into(),
            weights: vec![400],
            popularity,
        };
        let catalog = vec![
            font("MyInter", 1),
            font("Open Inter", 2),
            font("Inter Tight", 3),
            font("Inter", 4),
        ];
        let results: Vec<String> = search_catalog(&catalog, "inter", 10)
            .into_iter()
            .map(|f| f.family)
            .collect();
        assert_eq!(
            results,
            vec!["Inter", "Inter Tight", "Open Inter", "MyInter"]
        );
        assert_eq!(search_catalog(&catalog, "   ", 2).len(), 2);
    }

    #[test]
    fn parses_css_faces_and_rejects_untrusted_hosts() {
        let css = r#"
            @font-face {
              font-family: 'Inter';
              font-weight: 400;
              src: url(https://fonts.gstatic.com/s/inter/v1/regular.ttf) format('truetype');
            }
            @font-face {
              font-family: 'Inter';
              font-weight: 700;
              src: url(https://evil.example/bold.ttf) format('truetype');
            }
        "#;
        let faces = parse_css_faces(css);
        assert_eq!(
            faces,
            vec![(
                400,
                "https://fonts.gstatic.com/s/inter/v1/regular.ttf".into()
            )]
        );
        assert!(is_allowed_redirect_url(
            &url::Url::parse("https://fonts.gstatic.com/s/inter/v1/a.ttf").unwrap()
        ));
        assert!(!is_allowed_redirect_url(
            &url::Url::parse("http://fonts.gstatic.com/s/inter/v1/a.ttf").unwrap()
        ));
        assert!(!is_allowed_redirect_url(
            &url::Url::parse("https://evil.example/a.ttf").unwrap()
        ));
    }

    #[test]
    fn picks_preferred_weights_or_falls_back() {
        assert_eq!(
            target_weights(&[100, 300, 400, 700, 900]),
            vec![300, 400, 700]
        );
        assert_eq!(target_weights(&[200]), vec![200]);
        assert_eq!(target_weights(&[]), vec![400]);
        assert_eq!(closest_weight(&[500, 700], 400), 500);
    }

    #[test]
    fn rewritten_specimen_updates_name_table_and_checksums() {
        let source = Assets::get("fonts/ComicNeue.ttf").expect("bundled font exists");
        let preview = preview_family_name("Comic Neue");
        let rewritten = rewrite_ttf_family_name(&source.data, &preview).expect("rewrite succeeds");

        // Whole-file SFNT checksum adjustment invariant: sum of all BE u32 words == 0xB1B0AFBA.
        assert_eq!(sfnt_checksum(&rewritten), 0xB1B0_AFBA);

        let num_tables = read_u16_be(&rewritten, 4).unwrap() as usize;
        let mut name_slice = None;
        for i in 0..num_tables {
            let off = 12 + i * 16;
            if &rewritten[off..off + 4] == b"name" {
                let csum = read_u32_be(&rewritten, off + 4).unwrap();
                let toff = read_u32_be(&rewritten, off + 8).unwrap() as usize;
                let tlen = read_u32_be(&rewritten, off + 12).unwrap() as usize;
                let table = &rewritten[toff..toff + tlen];
                assert_eq!(sfnt_checksum(table), csum);
                name_slice = Some(table);
            }
        }
        let table = name_slice.expect("name table present");
        let count = read_u16_be(table, 2).unwrap() as usize;
        let str_off = read_u16_be(table, 4).unwrap() as usize;
        let ps_expected = sanitize_postscript_name(&preview);
        let mut saw_family = false;
        for i in 0..count {
            let r = 6 + i * 12;
            let pid = read_u16_be(table, r).unwrap();
            let nid = read_u16_be(table, r + 6).unwrap();
            let slen = read_u16_be(table, r + 8).unwrap() as usize;
            let soff = read_u16_be(table, r + 10).unwrap() as usize;
            let raw = &table[str_off + soff..str_off + soff + slen];
            let decoded = if pid == 0 || pid == 3 {
                let units: Vec<u16> = raw
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_be_bytes(*c))
                    .collect();
                String::from_utf16(&units).unwrap()
            } else {
                String::from_utf8(raw.to_vec()).unwrap()
            };
            match nid {
                1 | 4 | 16 => {
                    assert_eq!(decoded, preview);
                    if nid == 1 {
                        saw_family = true;
                    }
                }
                3 | 6 => assert_eq!(decoded, ps_expected),
                _ => {}
            }
        }
        assert!(saw_family);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn rewritten_specimen_registers_in_coretext_under_isolated_name() {
        use gpui::PlatformTextSystem as _;

        let source = Assets::get("fonts/ComicNeue.ttf").expect("bundled font exists");
        let preview = preview_family_name("Comic Neue");
        let rewritten = rewrite_ttf_family_name(&source.data, &preview).expect("rewrite succeeds");
        let system = gpui_platform_apple::AppleTextSystem::new();
        system
            .add_fonts(vec![std::borrow::Cow::Owned(rewritten)])
            .expect("CoreText loads rewritten specimen");
        let names = system.all_font_names();
        assert!(
            names.iter().any(|name| name == &preview),
            "expected {preview} in CoreText font names"
        );
    }
}
