//! Lazy per-track cover art lookup (VK albums/singles -> iTunes -> Deezer)
//! invoked only when resolving/playing a track that has no real VK artwork.
//! List views remain untouched. No secrets, cookies, or tokens are ever sent
//! to third-party services, and signed audio URLs never enter `state` or cache.

use crate::mapping::{HostAllowlist, allowed_artwork_url, clean, extract_artwork};
use serde_json::{Value, json};

pub const COVER_CACHE_KEY: &str = "cover_cache";
pub const COVER_CACHE_MAX: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverLookupMode {
    Off,
    Vk,
    VkAndWeb,
}

impl CoverLookupMode {
    pub fn from_setting(val: &Value) -> Self {
        match val.as_str() {
            Some("off") => Self::Off,
            Some("vk") => Self::Vk,
            _ => Self::VkAndWeb,
        }
    }

    pub fn from_state(val: &Value) -> Self {
        match val.as_str() {
            Some("vk") => Self::Vk,
            Some("vk-and-web") => Self::VkAndWeb,
            _ => Self::Off,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Vk => "vk",
            Self::VkAndWeb => "vk-and-web",
        }
    }
}

pub fn url_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Normalize text for conservative artist/title matching by dropping parenthetical
/// suffixes like `(feat. ...)` / `[remix]` and collapsing non-alphanumeric separators.
pub fn normalize_match_text(raw: &str) -> String {
    let mut stripped = String::with_capacity(raw.len());
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    for ch in raw.chars() {
        match ch {
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            '[' => bracket_depth += 1,
            ']' => bracket_depth = bracket_depth.saturating_sub(1),
            _ if paren_depth == 0 && bracket_depth == 0 => stripped.push(ch),
            _ => stripped.push(' '),
        }
    }
    let mut out = String::with_capacity(stripped.len());
    let mut prev_space = true;
    for ch in stripped.chars().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() {
            out.push(ch);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_owned()
}

pub fn cover_matches(track_artist: &str, track_title: &str, cand_artist: &str, cand_title: &str) -> bool {
    let ta = normalize_match_text(track_artist);
    let tt = normalize_match_text(track_title);
    let ca = normalize_match_text(cand_artist);
    let ct = normalize_match_text(cand_title);
    if tt.is_empty() || ct.is_empty() || ta.is_empty() || ca.is_empty() {
        return false;
    }
    let title_ok = tt == ct || (tt.len() >= 4 && ct.contains(&tt)) || (ct.len() >= 4 && tt.contains(&ct));
    if !title_ok {
        return false;
    }
    if ta == ca || ca.contains(&ta) || ta.contains(&ca) {
        return true;
    }
    // Accept when a primary artist token (>= 3 chars) matches identically.
    ta.split(' ')
        .filter(|tok| tok.chars().count() >= 3)
        .any(|tok| ca.split(' ').any(|ctok| ctok == tok))
}

pub fn search_query(artist: &str, title: &str) -> Option<String> {
    let a = clean(artist);
    let t = clean(title);
    let q = if a.is_empty() { t } else if t.is_empty() { a } else { format!("{a} {t}") };
    let trimmed = q.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(120).collect())
}

pub fn pick_vk_album_cover(resp: &Value, artist: &str, title: &str, allow: &HostAllowlist) -> Option<String> {
    let rows = resp["items"].as_array().or_else(|| resp.as_array())?;
    for alb in rows {
        let cand_title = alb["title"].as_str().unwrap_or_default();
        let cand_artist = alb["main_artists"]
            .as_array()
            .map(|arr| arr.iter().filter_map(|a| a["name"].as_str()).collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        if !cover_matches(artist, title, &cand_artist, cand_title) {
            continue;
        }
        if let Some(url) = extract_artwork(alb, allow) {
            return Some(url);
        }
    }
    None
}

pub fn pick_itunes_cover(resp: &Value, artist: &str, title: &str, allow: &HostAllowlist) -> Option<String> {
    let rows = resp["results"].as_array()?;
    for row in rows {
        let cand_artist = row["artistName"].as_str().unwrap_or_default();
        let cand_title = row["trackName"]
            .as_str()
            .or_else(|| row["collectionName"].as_str())
            .unwrap_or_default();
        if !cover_matches(artist, title, cand_artist, cand_title) {
            continue;
        }
        let raw_url = row["artworkUrl100"]
            .as_str()
            .or_else(|| row["artworkUrl60"].as_str())
            .unwrap_or_default();
        let upgraded = raw_url
            .replace("/100x100bb.", "/600x600bb.")
            .replace("/60x60bb.", "/600x600bb.");
        if let Some(valid) = allowed_artwork_url(&upgraded, allow) {
            return Some(valid);
        }
    }
    None
}

pub fn pick_deezer_cover(resp: &Value, artist: &str, title: &str, allow: &HostAllowlist) -> Option<String> {
    let rows = resp["data"].as_array()?;
    for row in rows {
        let cand_artist = row["artist"]["name"].as_str().unwrap_or_default();
        let cand_title = row["title"].as_str().unwrap_or_default();
        if !cover_matches(artist, title, cand_artist, cand_title) {
            continue;
        }
        for key in ["cover_big", "cover_xl", "cover_medium", "cover"] {
            if let Some(raw_url) = row["album"][key].as_str()
                && let Some(valid) = allowed_artwork_url(raw_url, allow)
            {
                return Some(valid);
            }
        }
    }
    None
}

pub fn itunes_search_call(query: &str, next_state: Value) -> Value {
    let encoded = url_encode_component(query);
    json!({
        "$call": {
            "method": "http.request",
            "on_error": true,
            "params": {
                "host": "itunes.apple.com",
                "path": format!("/search?term={encoded}&entity=song&limit=5&media=music"),
                "method": "GET",
                "headers": {"Accept": "application/json"}
            },
            "state": next_state
        }
    })
}

pub fn deezer_search_call(query: &str, next_state: Value) -> Value {
    let encoded = url_encode_component(query);
    json!({
        "$call": {
            "method": "http.request",
            "on_error": true,
            "params": {
                "host": "api.deezer.com",
                "path": format!("/search?q={encoded}&limit=5"),
                "method": "GET",
                "headers": {"Accept": "application/json"}
            },
            "state": next_state
        }
    })
}

/// Returns `Some(Some(url))` on positive cache hit, `Some(None)` on cached miss,
/// and `None` when not cached yet.
pub fn cover_cache_lookup(cache_val: &Value, key: &str) -> Option<Option<String>> {
    let arr = cache_val.as_array()?;
    let found = arr.iter().rev().find(|e| e["k"].as_str() == Some(key))?;
    match found.get("u") {
        Some(Value::String(s)) if !s.is_empty() => Some(Some(s.clone())),
        Some(Value::Null) => Some(None),
        _ => None,
    }
}

pub fn cover_cache_upsert(cache_val: &Value, key: &str, url: Option<&str>) -> Value {
    let mut list: Vec<Value> = cache_val
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["k"].as_str().is_some_and(|k| k != key))
        .cloned()
        .collect();
    list.push(json!({"k": key, "u": url}));
    if list.len() > COVER_CACHE_MAX {
        let drop_n = list.len() - COVER_CACHE_MAX;
        list.drain(0..drop_n);
    }
    Value::Array(list)
}
