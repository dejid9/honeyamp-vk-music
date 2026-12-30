//! Mapping between VK Music JSON objects and honeyamp source/playback protocol objects.

use crate::locale::{Lang, genre_name, tracks_count};
use serde_json::{Value, json};

/// Zero-allocation host allowlist mirroring `plugin.json`'s exact `network` rules.
/// Avoids parsing the 23 KiB manifest inside every Wasm invocation (which exhausted wasmi's 10M base fuel).
#[derive(Clone, Copy, Debug, Default)]
pub struct HostAllowlist;

fn parse_range_u8(s: &str, min: u8, max: u8) -> bool {
    if s.is_empty() || s.len() > 2 || s.starts_with('0') || !s.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    s.parse::<u8>().is_ok_and(|n| (min..=max).contains(&n))
}

fn strip_suffix_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let len = s.len().checked_sub(suffix.len())?;
    let (head, tail) = s.split_at_checked(len)?;
    tail.eq_ignore_ascii_case(suffix).then_some(head)
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let (head, tail) = s.split_at_checked(prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then_some(tail)
}

fn is_allowed_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("login.vk.ru")
        || host.eq_ignore_ascii_case("web.api.vk.ru")
        || host.eq_ignore_ascii_case("raw.githubusercontent.com")
        || host.eq_ignore_ascii_case("itunes.apple.com")
        || host.eq_ignore_ascii_case("api.deezer.com")
        || host.eq_ignore_ascii_case("is1-ssl.mzstatic.com")
        || host.eq_ignore_ascii_case("is2-ssl.mzstatic.com")
        || host.eq_ignore_ascii_case("is3-ssl.mzstatic.com")
        || host.eq_ignore_ascii_case("is4-ssl.mzstatic.com")
        || host.eq_ignore_ascii_case("is5-ssl.mzstatic.com")
        || host.eq_ignore_ascii_case("e-cdns-images.dzcdn.net")
        || host.eq_ignore_ascii_case("cdn-images.dzcdn.net")
        || host.eq_ignore_ascii_case("e-cdn-images.dzcdn.net")
        || host.eq_ignore_ascii_case("psv4.vkuseraudio.ru")
        || host.eq_ignore_ascii_case("psv4.vkuseraudio.net")
        || host.eq_ignore_ascii_case("pp.vkuserphoto.ru")
        || host.eq_ignore_ascii_case("pp.userapi.com")
    {
        return true;
    }
    if let Some(mid) = strip_suffix_ci(host, "v4.vkuseraudio.ru")
        .or_else(|| strip_suffix_ci(host, "v4.vkuseraudio.net"))
    {
        if let Some(num) = strip_prefix_ci(mid, "cs1-") {
            return parse_range_u8(num, 1, 90);
        }
        if let Some(num) = strip_prefix_ci(mid, "cs9-") {
            return parse_range_u8(num, 1, 24);
        }
        return false;
    }
    let img_prefix = strip_suffix_ci(host, ".vkuserphoto.ru").or_else(|| strip_suffix_ci(host, ".userapi.com"));
    if let Some(sub) = img_prefix {
        if let Some(num) = strip_prefix_ci(sub, "sun1-") {
            return parse_range_u8(num, 1, 99);
        }
        if let Some(num) = strip_prefix_ci(sub, "sun6-") {
            return parse_range_u8(num, 20, 23);
        }
        if let Some(num) = strip_prefix_ci(sub, "sun9-") {
            return parse_range_u8(num, 1, 99);
        }
    }
    false
}

impl HostAllowlist {
    pub const fn global() -> &'static Self {
        &HostAllowlist
    }

    pub fn allows_network(&self, host: &str) -> bool {
        is_allowed_host(host)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Caps {
    pub lang: Lang,
    pub links: bool,
    pub categories: bool,
    pub subject: bool,
    pub explicit: bool,
    pub action_labels: bool,
    pub item_actions: bool,
    pub liked_collection: bool,
    pub liked_sections: bool,
    pub stream_details: bool,
    pub queue_metadata: bool,
    pub release_metadata: bool,
    pub download_metadata: bool,
    pub known_liked: bool,
    pub track_columns: bool,
    pub buffered_audio: bool,
    pub queue_ids: bool,
    pub collection_tracks: bool,
    pub roles: bool,
    pub playlist_edits: bool,
    pub playlist_add_for_queue_ids: bool,
    pub playlist_add_for_recent: bool,
    pub components: bool,
    pub track_radio: bool,
}

impl Caps {
    pub fn from_params(params: &Value) -> Self {
        let lang = Lang::from_locale(params["locale"].as_str());
        let links = params["links"] == true;
        Self {
            lang,
            links,
            categories: params["categories"] == true && !links,
            subject: params["subject"] == true,
            explicit: params["explicit"] == true,
            action_labels: params["action_labels"] == true,
            item_actions: params["item_actions"] == true,
            liked_collection: params["liked_collection"] == true,
            liked_sections: params["liked_sections"] == true,
            stream_details: params["stream_details"] == true,
            queue_metadata: params["queue_metadata"] == true,
            release_metadata: params["release_metadata"] == true,
            download_metadata: params["download_metadata"] == true,
            known_liked: params["known_liked"] == true,
            track_columns: params["track_columns"] == true,
            buffered_audio: params["buffered_audio"] == true,
            queue_ids: params["queue_ids"] == true,
            collection_tracks: params["collection_tracks"] == true,
            roles: params["roles"] == true,
            playlist_edits: params["playlist_edits"] == true,
            playlist_add_for_queue_ids: params["playlist_add_for_queue_ids"] == true,
            playlist_add_for_recent: params["playlist_add_for_recent"] == true,
            components: params["components"] == true,
            track_radio: params["track_radio"] == true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VkTrackId {
    pub owner_id: i64,
    pub id: u64,
    pub access_key: Option<String>,
}

impl VkTrackId {
    pub fn to_item_id(&self) -> String {
        match &self.access_key {
            Some(key) if !key.is_empty() => format!("track:{}:{}:{key}", self.owner_id, self.id),
            _ => format!("track:{}:{}", self.owner_id, self.id),
        }
    }

    pub fn to_vk_param(&self) -> String {
        match &self.access_key {
            Some(key) if !key.is_empty() => format!("{}_{}_{key}", self.owner_id, self.id),
            _ => format!("{}_{}", self.owner_id, self.id),
        }
    }

    pub fn parse_item_id(raw: &str) -> Option<Self> {
        Self::parse_item_id_with_mode(raw).map(|(id, _)| id)
    }

    /// Parse a canonical track ID and optional radio mode suffix (`.s` sequential, `.r` seekable).
    pub fn parse_item_id_with_mode(raw: &str) -> Option<(Self, Option<bool>)> {
        let (base, sequential) = if let Some(b) = raw.strip_suffix(".s") {
            (b, Some(true))
        } else if let Some(b) = raw.strip_suffix(".r") {
            (b, Some(false))
        } else {
            (raw, None)
        };
        let rest = base.strip_prefix("track:")?;
        let mut parts = rest.split(':');
        let owner_id = parts.next()?.parse::<i64>().ok()?;
        let id = parts.next()?.parse::<u64>().ok().filter(|n| *n > 0)?;
        let access_key = match parts.next() {
            Some(k) if valid_key(k) => Some(k.to_owned()),
            Some(_) => return None,
            None => None,
        };
        if parts.next().is_some() {
            return None;
        }
        Some((Self { owner_id, id, access_key }, sequential))
    }

    pub fn to_radio_item_id(&self, sequential: bool) -> String {
        let suffix = if sequential { ".s" } else { ".r" };
        format!("{}{suffix}", self.to_item_id())
    }

    pub fn parse_vk_pair(raw: &str) -> Option<Self> {
        let mut parts = raw.split('_');
        let owner_id = parts.next()?.parse::<i64>().ok()?;
        let id = parts.next()?.parse::<u64>().ok().filter(|n| *n > 0)?;
        let access_key = match parts.next() {
            Some(k) if valid_key(k) => Some(k.to_owned()),
            Some(_) => return None,
            None => None,
        };
        if parts.next().is_some() {
            return None;
        }
        Some(Self { owner_id, id, access_key })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VkPlaylistId {
    pub owner_id: i64,
    pub id: i64,
    pub access_key: Option<String>,
    pub is_album: bool,
}

impl VkPlaylistId {
    pub fn to_item_id(&self) -> String {
        let prefix = if self.is_album { "album" } else { "playlist" };
        match &self.access_key {
            Some(key) if !key.is_empty() => format!("{prefix}:{}:{}:{key}", self.owner_id, self.id),
            _ => format!("{prefix}:{}:{}", self.owner_id, self.id),
        }
    }

    pub fn parse_item_id(raw: &str) -> Option<Self> {
        let (is_album, rest) = raw
            .strip_prefix("album:")
            .map(|r| (true, r))
            .or_else(|| raw.strip_prefix("playlist:").map(|r| (false, r)))?;
        let mut parts = rest.split(':');
        let owner_id = parts.next()?.parse::<i64>().ok()?;
        let id = parts.next()?.parse::<i64>().ok().filter(|n| *n != 0)?;
        let access_key = match parts.next() {
            Some(k) if valid_key(k) => Some(k.to_owned()),
            Some(_) => return None,
            None => None,
        };
        if parts.next().is_some() {
            return None;
        }
        Some(Self { owner_id, id, access_key, is_album })
    }
}

pub fn valid_key(s: &str) -> bool {
    (1..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn valid_artist_id(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn valid_catalog_id(s: &str) -> bool {
    (1..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':'))
}

pub fn valid_catalog_cursor(s: &str) -> bool {
    (1..=512).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic())
}

pub fn valid_mix_id(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':'))
}

/// Target parsed from a pasted VK Music URL or canonical plugin ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkTarget {
    Track(VkTrackId),
    Playlist(VkPlaylistId),
    Artist(String),
    OwnerLibrary(i64),
}

pub fn parse_link_or_id(raw: &str) -> Option<LinkTarget> {
    let trimmed = raw.trim();
    if let Some(t) = VkTrackId::parse_item_id(trimmed) {
        return Some(LinkTarget::Track(t));
    }
    if let Some(p) = VkPlaylistId::parse_item_id(trimmed) {
        return Some(LinkTarget::Playlist(p));
    }
    if let Some(a) = trimmed.strip_prefix("artist:").filter(|s| valid_artist_id(s)) {
        return Some(LinkTarget::Artist(a.to_owned()));
    }
    let after_scheme = trimmed.strip_prefix("https://").or_else(|| trimmed.strip_prefix("http://"))?;
    let (host, rest) = after_scheme.split_once('/')?;
    let host_lc = host.to_ascii_lowercase();
    if !matches!(host_lc.as_str(), "vk.ru" | "m.vk.ru" | "vk.com" | "m.vk.com") {
        return None;
    }
    let (path, query) = match rest.split_once('?') {
        Some((p, q)) => (p.split('#').next().unwrap_or(p), q.split('#').next().unwrap_or(q)),
        None => (rest.split('#').next().unwrap_or(rest), ""),
    };
    let path = path.trim_end_matches('/');

    // Check modal `?z=audio_playlist...` or `?z=audio...` first.
    for pair in query.split('&') {
        if let Some(val) = pair.strip_prefix("z=") {
            if let Some(pl) = val.strip_prefix("audio_playlist")
                && let Some(parsed) = parse_playlist_pair(pl, false)
            {
                return Some(LinkTarget::Playlist(parsed));
            }
            if let Some(tr) = val.strip_prefix("audio")
                && let Some(parsed) = VkTrackId::parse_vk_pair(tr)
            {
                return Some(LinkTarget::Track(parsed));
            }
        }
    }

    if let Some(pl) = path.strip_prefix("music/album/") {
        return parse_playlist_pair(pl, true).map(LinkTarget::Playlist);
    }
    if let Some(pl) = path.strip_prefix("music/playlist/") {
        return parse_playlist_pair(pl, false).map(LinkTarget::Playlist);
    }
    if let Some(artist) = path.strip_prefix("artist/") {
        let id = artist.split('/').next().unwrap_or_default();
        if valid_artist_id(id) {
            return Some(LinkTarget::Artist(id.to_owned()));
        }
        return None;
    }
    if let Some(owner) = path.strip_prefix("audios") {
        return owner.parse::<i64>().ok().map(LinkTarget::OwnerLibrary);
    }
    if let Some(tr) = path.strip_prefix("audio") {
        return VkTrackId::parse_vk_pair(tr).map(LinkTarget::Track);
    }
    None
}

fn parse_playlist_pair(raw: &str, force_album: bool) -> Option<VkPlaylistId> {
    let mut parts = raw.split('_');
    let owner_id = parts.next()?.parse::<i64>().ok()?;
    let id = parts.next()?.parse::<i64>().ok().filter(|n| *n != 0)?;
    let access_key = match parts.next() {
        Some(k) if valid_key(k) => Some(k.to_owned()),
        Some(_) => return None,
        None => None,
    };
    if parts.next().is_some() {
        return None;
    }
    Some(VkPlaylistId { owner_id, id, access_key, is_album: force_album && id > 0 })
}

pub fn clean(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}'))
        .take(512)
        .collect()
}

pub fn url_host(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://")?;
    let (host, path) = rest.split_once('/')?;
    (!host.is_empty() && !path.is_empty() && !host.contains([':', '@'])).then_some(host)
}

pub fn valid_https_url(url: &str) -> bool {
    url.starts_with("https://")
        && url.len() <= 8192
        && url.bytes().all(|b| b.is_ascii_graphic() && !matches!(b, b'#' | b'\\'))
        && url_host(url).is_some()
}

pub fn is_placeholder_artwork(url: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "audio_placeholder",
        "music_placeholder",
        "playlist_placeholder",
        "audio_thumb_default",
        "no_cover",
        "/images/audio",
        "camera_",
        "deactivated_",
        // All 6 confirmed VK colored musical-note fallback cover tokens (without /images/ in URL).
        "iem7osvecsmidhbcpixy_ksgedwbqqy_coojkw", // blue
        "5_xwm6godeutrnuglkgf4rlmhu8o6xlqzlxfbw", // green
        "hehctie1-frkpws7s78wznrtkxgv1gtiossmaq", // purple
        "a14tnqjbgw5og43dn7ktccqjlkle1maovnxopg", // teal/cyan
        "zr6n3rnefx2_rkui85fmkefyqkdsa4t-sung0g", // pink
        "xw2xgg3x0sd0adjpzx_aoizgmqxbjdojpnyamg", // peach/orange
    ];
    // Fold each URL once instead of comparing every window for each marker in Wasm.
    let lower = url.to_ascii_lowercase();
    NEEDLES.iter().any(|needle| lower.contains(needle))
}

fn is_placeholder_photo_object(obj: &Value) -> bool {
    // VK serves generated colored musical-note fallback covers as 375x375 JPEGs with `main_color`,
    // whereas real playlist/album covers are typically 300x300, 600x600, 1200x1200, etc.
    obj["width"].as_u64() == Some(375)
        && obj["height"].as_u64() == Some(375)
        && obj.get("main_color").is_some()
}

pub(crate) fn allowed_artwork_url(raw: &str, allow: &HostAllowlist) -> Option<String> {
    if !valid_https_url(raw) || is_placeholder_artwork(raw) {
        return None;
    }
    let host = url_host(raw)?;
    allow.allows_network(host).then(|| raw.to_owned())
}

fn pick_photo_object(obj: &Value, allow: &HostAllowlist) -> Option<String> {
    if is_placeholder_photo_object(obj) {
        return None;
    }
    for key in ["photo_300", "photo_270", "photo_600", "photo_1200", "photo_135", "photo_68"] {
        if let Some(url) = obj[key].as_str().and_then(|u| allowed_artwork_url(u, allow)) {
            return Some(url);
        }
    }
    None
}

pub fn extract_artwork(v: &Value, allow: &HostAllowlist) -> Option<String> {
    artwork_on(v, allow).or_else(|| artwork_on(&v["album"], allow))
}

fn artwork_on(v: &Value, allow: &HostAllowlist) -> Option<String> {
    for field in ["thumb", "photo"] {
        let node = &v[field];
        if node.is_object()
            && let Some(url) = pick_photo_object(node, allow)
        {
            return Some(url);
        }
        if let Some(arr) = node.as_array() {
            // Artist photos are often an array of `{url, width, height}`. Pick closest >= 300px.
            let mut candidates: Vec<(u64, &str)> = arr
                .iter()
                .filter(|entry| !is_placeholder_photo_object(entry))
                .filter_map(|entry| {
                    let url = entry["url"].as_str()?;
                    let w = entry["width"].as_u64().unwrap_or(0);
                    Some((w, url))
                })
                .filter(|(_, url)| allowed_artwork_url(url, allow).is_some())
                .collect();
            candidates.sort_by_key(|(w, _)| if *w >= 300 { *w - 300 } else { 10_000 - *w });
            if let Some((_, url)) = candidates.first() {
                return Some((*url).to_owned());
            }
        }
    }
    if let Some(thumbs) = v["thumbs"].as_array()
        && let Some(url) = thumbs.iter().find_map(|entry| pick_photo_object(entry, allow))
    {
        return Some(url);
    }
    None
}

pub fn is_likely_seekable_track(raw: &Value) -> bool {
    // Classic `cs1-*`/`cs9-*` nodes without `audio_streams` pass honeyamp's Range/ETag probe,
    // whereas `psv4` (`/s/v1/amp2/` + `audio_streams`) fails `http.probe_audio`.
    if raw["audio_streams"].as_array().is_some_and(|a| !a.is_empty()) {
        return false;
    }
    let Some((url, _)) = resolve_audio_url(raw) else {
        return false;
    };
    let Some(host) = url_host(&url) else {
        return false;
    };
    let host_lc = host.to_ascii_lowercase();
    (host_lc.starts_with("cs1-") || host_lc.starts_with("cs9-"))
        && (host_lc.ends_with(".vkuseraudio.ru") || host_lc.ends_with(".vkuseraudio.net"))
}

/// Resolve a direct playable MP3 HTTPS URL from a VK track object.
/// Always stays deterministic on `"mp3"` so `metadata` and `resolve` never trigger
/// honeyamp's `"stream format changed"` check.
pub fn resolve_audio_url(track: &Value) -> Option<(String, &'static str)> {
    let allowed = |url: &str| url_host(url).is_some_and(|host| HostAllowlist::global().allows_network(host));
    let raw = track["url"].as_str().unwrap_or_default();
    let primary = normalize_audio_url(raw).filter(|(_, ext)| *ext == "mp3");
    if let Some((url, _)) = &primary
        && url == raw
        && allowed(url)
    {
        return primary;
    }
    // A direct MP3 on a permitted host takes priority over a derived link.
    // Keep an unlisted candidate for the existing missing-permission diagnostic.
    let mut fallback = primary;
    if let Some(streams) = track["audio_streams"].as_array() {
        for stream in streams {
            if stream["type"].as_str() == Some("mp3")
                && let Some(url) = stream["url"].as_str().filter(|u| valid_https_url(u))
                && !url.contains("audio_api_unavailable")
                && extension_from_url(url) == Some("mp3")
            {
                if allowed(url) {
                    return Some((url.to_owned(), "mp3"));
                }
                fallback.get_or_insert_with(|| (url.to_owned(), "mp3"));
            }
        }
    }
    fallback
}

pub fn extension_from_url(url: &str) -> Option<&'static str> {
    let path = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    if path.ends_with(".mp3") {
        Some("mp3")
    } else if path.ends_with(".m4a") {
        Some("m4a")
    } else if path.ends_with(".aac") {
        Some("aac")
    } else if path.ends_with(".flac") {
        Some("flac")
    } else if path.ends_with(".ogg") {
        Some("ogg")
    } else if path.ends_with(".opus") {
        Some("opus")
    } else {
        None
    }
}

pub fn normalize_audio_url(raw: &str) -> Option<(String, &'static str)> {
    if !valid_https_url(raw) || raw.contains("audio_api_unavailable") {
        return None;
    }
    if let Some(ext) = extension_from_url(raw) {
        return Some((raw.to_owned(), ext));
    }
    let (base, tail) = match raw.split_once('?') {
        Some((b, q)) => (b, format!("?{q}")),
        None => (raw, String::new()),
    };
    let host = url_host(raw)?.to_ascii_lowercase();
    if (host.ends_with(".vkuseraudio.ru") || host.ends_with(".vkuseraudio.net"))
        && let Some(prefix) = base.strip_suffix("/index.m3u8")
        && !prefix.contains("/seg/")
    {
        return Some((format!("{prefix}.mp3{tail}"), "mp3"));
    }
    None
}

pub fn artist_names(track: &Value) -> String {
    let mut names = Vec::new();
    if let Some(main) = track["main_artists"].as_array() {
        for a in main {
            if let Some(n) = a["name"].as_str().map(clean).filter(|s| !s.is_empty()) {
                names.push(n);
            }
        }
    }
    if let Some(feat) = track["featured_artists"].as_array()
        && !names.is_empty()
    {
        for a in feat {
            if let Some(n) = a["name"].as_str().map(clean).filter(|s| !s.is_empty())
                && !names.contains(&n)
            {
                names.push(n);
            }
        }
    }
    if !names.is_empty() {
        return names.join(", ").chars().take(512).collect();
    }
    clean(track["artist"].as_str().unwrap_or_default())
}

pub fn track_title(track: &Value) -> String {
    let title = clean(track["title"].as_str().unwrap_or_default());
    let sub = clean(track["subtitle"].as_str().unwrap_or_default());
    if sub.is_empty() { title } else { format!("{title} ({sub})").chars().take(512).collect() }
}

pub fn first_artist_id(track: &Value) -> Option<String> {
    let id = track["main_artists"].as_array()?.first()?["id"].as_str()?;
    valid_artist_id(id).then(|| format!("artist:{id}"))
}

pub fn album_id_from_track(track: &Value) -> Option<String> {
    let album = track["album"].as_object()?;
    let owner_id = album.get("owner_id")?.as_i64()?;
    let id = album.get("id")?.as_i64().filter(|n| *n != 0)?;
    let access_key = album.get("access_key").and_then(Value::as_str).filter(|k| valid_key(k)).map(str::to_owned);
    Some(VkPlaylistId { owner_id, id, access_key, is_album: id > 0 }.to_item_id())
}

pub fn like_actions(liked: bool) -> Value {
    if liked { json!(["unlike"]) } else { json!(["like"]) }
}

pub fn track_id_from_value(v: &Value) -> Option<VkTrackId> {
    let owner_id = v["owner_id"].as_i64()?;
    let id = v["id"].as_u64().filter(|n| *n > 0)?;
    let access_key = v["access_key"].as_str().filter(|k| valid_key(k)).map(str::to_owned);
    Some(VkTrackId { owner_id, id, access_key })
}

pub fn stream_metadata(
    track: &Value,
    caps: Caps,
    allow: &HostAllowlist,
    liked: Option<bool>,
    sequential: bool,
) -> Option<Value> {
    let title = track_title(track);
    if title.is_empty() {
        return None;
    }
    let duration_s = track["duration"].as_u64().filter(|n| *n > 0)?;
    let duration_ms = duration_s.saturating_mul(1000).min(u64::from(u32::MAX));
    let mut artist = artist_names(track);
    if artist.is_empty() {
        artist = caps.lang.text("Неизвестный исполнитель", "Unknown artist").into();
    }
    let album_title = clean(track["album"]["title"].as_str().unwrap_or_default());
    let album = if album_title.is_empty() { title.clone() } else { album_title };
    let mut meta = json!({
        "title": title,
        "artist": artist,
        "album": album,
        "duration_ms": duration_ms,
        "extension": "mp3"
    });
    if sequential {
        if caps.buffered_audio {
            meta["buffered"] = json!(true);
        } else {
            meta["sequential"] = json!(true);
        }
    }
    if caps.stream_details {
        if let Some(url) = extract_artwork(track, allow) {
            meta["artwork"] = json!(url);
        }
        if let Some(id) = first_artist_id(track) {
            meta["artist_id"] = json!(id);
        }
        if let Some(id) = album_id_from_track(track) {
            meta["album_id"] = json!(id);
        }
    }
    if caps.download_metadata
        && let Some(genre_id) = track["genre_id"].as_u64()
        && let Some(g) = genre_name(genre_id, caps.lang)
    {
        meta["genre"] = json!(g);
    }
    if caps.item_actions {
        if let Some(is_liked) = liked {
            meta["liked"] = json!(is_liked);
            meta["actions"] = like_actions(is_liked);
        } else {
            meta["actions"] = json!(["like"]);
        }
    }
    Some(meta)
}

pub fn is_playable_track(track: &Value) -> bool {
    let restricted = track["content_restricted"].as_u64().is_some_and(|c| c > 0);
    if restricted {
        return false;
    }
    track["is_licensed"].as_bool() == Some(true) || resolve_audio_url(track).is_some()
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;

#[inline]
fn fnv_byte(hash: &mut u64, b: u8) {
    *hash ^= u64::from(b);
    *hash = hash.wrapping_mul(FNV_PRIME);
}

#[inline]
fn fnv_u64(hash: &mut u64, mut n: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    for &b in &buf[i..] {
        fnv_byte(hash, b);
    }
}

fn fnv_lower_trimmed(hash: &mut u64, s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return false;
    }
    let mut wrote = false;
    let mut prev_space = false;
    let mut buf = [0u8; 4];
    for ch in trimmed.chars().flat_map(char::to_lowercase) {
        if ch.is_whitespace() {
            if wrote && !prev_space {
                prev_space = true;
            }
        } else {
            if prev_space {
                fnv_byte(hash, b' ');
                prev_space = false;
            }
            for &b in ch.encode_utf8(&mut buf).as_bytes() {
                fnv_byte(hash, b);
            }
            wrote = true;
        }
    }
    wrote
}

fn is_version_word(seg: &str) -> bool {
    let mut low = String::with_capacity(seg.len());
    for ch in seg.chars().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() {
            low.push(ch);
        } else if !low.ends_with(' ') && !low.is_empty() {
            low.push(' ');
        }
    }
    let t = low.trim();
    ["remix", "rmx", "live", "acoustic", "instrumental", "slowed", "sped up", "nightcore", "cover", "demo", "vip", "edit", "reverb", "ремикс", "лайв", "акустика", "инструментал", "кавер", "демо"]
        .iter()
        .any(|w| t.contains(w))
}

fn fnv_push_alnum_char(h: &mut u64, ch: char, chars_hashed: &mut usize, prev_space: &mut bool) {
    let mut buf = [0u8; 4];
    for lc in ch.to_lowercase() {
        if *chars_hashed > 0 && *prev_space {
            fnv_byte(h, b' ');
        }
        for &b in lc.encode_utf8(&mut buf).as_bytes() {
            fnv_byte(h, b);
        }
        *chars_hashed += 1;
        *prev_space = false;
    }
}

/// Stream a normalized title (dropping `(feat. ...)` / `[official audio]` noise
/// while preserving version markers like `(Remix)` / `(Live)`) directly into FNV-1a.
/// Returns the number of alphanumeric characters hashed.
fn fnv_norm_title(hash: &mut u64, raw: &str) -> usize {
    let mut chars_hashed = 0usize;
    let mut prev_space = true;
    let mut depth = 0usize;
    let mut seg = String::new();
    for ch in raw.chars() {
        match ch {
            '(' | '[' => {
                if depth == 0 {
                    seg.clear();
                }
                depth += 1;
            }
            ')' | ']' if depth > 0 => {
                depth -= 1;
                if depth == 0 && is_version_word(&seg) {
                    for sc in seg.chars() {
                        if sc.is_alphanumeric() {
                            fnv_push_alnum_char(hash, sc, &mut chars_hashed, &mut prev_space);
                        } else if !prev_space && chars_hashed > 0 {
                            prev_space = true;
                        }
                    }
                }
            }
            _ if depth > 0 => seg.push(ch),
            _ if ch.is_alphanumeric() => fnv_push_alnum_char(hash, ch, &mut chars_hashed, &mut prev_space),
            _ if !prev_space && chars_hashed > 0 => prev_space = true,
            _ => {}
        }
    }
    chars_hashed
}

/// Stream only the primary artist (stopping before `,`, `;`, `&`, `feat`, `ft`, `featuring`, `prod`)
/// directly into FNV-1a without allocating. Returns alphanumeric characters hashed.
fn fnv_norm_primary_artist(hash: &mut u64, raw: &str) -> usize {
    let mut chars_hashed = 0usize;
    let mut prev_space = true;
    let mut word = String::with_capacity(24);
    let mut buf = [0u8; 4];
    let flush = |w: &mut String, h: &mut u64, hashed: &mut usize, psp: &mut bool| -> bool {
        if w.is_empty() {
            return false;
        }
        if *hashed > 0 && matches!(w.as_str(), "feat" | "ft" | "featuring" | "prod" | "vs") {
            w.clear();
            return true;
        }
        if *hashed > 0 && *psp {
            fnv_byte(h, b' ');
        }
        for &b in w.as_bytes() {
            fnv_byte(h, b);
        }
        *hashed += w.chars().count();
        *psp = false;
        w.clear();
        false
    };
    for ch in raw.chars() {
        if matches!(ch, ',' | ';' | '&') && (chars_hashed > 0 || !word.is_empty()) {
            flush(&mut word, hash, &mut chars_hashed, &mut prev_space);
            break;
        }
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                let s = lc.encode_utf8(&mut buf);
                word.push_str(s);
            }
        } else if !word.is_empty() {
            if flush(&mut word, hash, &mut chars_hashed, &mut prev_space) {
                break;
            }
            prev_space = true;
        }
    }
    let _ = flush(&mut word, hash, &mut chars_hashed, &mut prev_space);
    chars_hashed
}

/// Stable 64-bit FNV-1a hash of raw `(artist, title, duration_s)` without
/// `main_artists`, `featured_artists`, or `subtitle`. Matches VKScript `@.` verbatim.
pub fn track_plain_fp_u64(artist: &str, title: &str, duration: u64) -> Option<u64> {
    if duration == 0 {
        return None;
    }
    let mut h = FNV_OFFSET;
    if !fnv_lower_trimmed(&mut h, artist) {
        return None;
    }
    fnv_byte(&mut h, 0x1f);
    if !fnv_lower_trimmed(&mut h, title) {
        return None;
    }
    fnv_byte(&mut h, 0x1f);
    fnv_u64(&mut h, duration);
    Some(h)
}

/// Normalized 64-bit FNV-1a hash using primary artist (before `,`/`&`/`feat.`)
/// and normalized title (keeping version markers like Remix/Live) with `duration`.
/// Distinguishes domain by mixing a separate tag byte so it never collides with plain hashes.
pub fn track_norm_fp_u64(artist: &str, title: &str, duration: u64) -> Option<(u64, bool)> {
    if duration == 0 {
        return None;
    }
    let mut h = FNV_OFFSET;
    fnv_byte(&mut h, 0x02);
    let a_len = fnv_norm_primary_artist(&mut h, artist);
    if a_len == 0 {
        return None;
    }
    fnv_byte(&mut h, 0x1f);
    let t_len = fnv_norm_title(&mut h, title);
    if t_len == 0 {
        return None;
    }
    fnv_byte(&mut h, 0x1f);
    fnv_u64(&mut h, duration);
    Some((h, a_len >= 3 && t_len >= 3))
}

#[cfg(test)]
pub fn track_fingerprint(track: &Value) -> Option<String> {
    let title = track_title(track);
    let artist = artist_names(track);
    let duration = track["duration"].as_u64().filter(|n| *n > 0)?;
    track_plain_fp_u64(&artist, &title, duration).map(|h| format!("{h:016x}"))
}

pub fn track_full_fp_u64(track: &Value) -> Option<u64> {
    let duration = track["duration"].as_u64().filter(|n| *n > 0)?;
    let has_extra = track["main_artists"].as_array().is_some_and(|a| !a.is_empty())
        || track["featured_artists"].as_array().is_some_and(|a| !a.is_empty())
        || track["subtitle"].as_str().is_some_and(|s| !s.trim().is_empty());
    if !has_extra {
        return None;
    }
    track_plain_fp_u64(&artist_names(track), &track_title(track), duration)
}

#[derive(Clone, Copy, Debug)]
pub struct AlbumOverride<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub artwork: Option<&'a str>,
    pub year: Option<u16>,
    pub artist: Option<&'a str>,
    pub is_album: bool,
}

#[cfg(test)]
pub fn track_item(
    track: &Value,
    caps: Caps,
    allow: &HostAllowlist,
    liked: Option<bool>,
    position: Option<u16>,
    album_override: Option<AlbumOverride<'_>>,
    sequential: bool,
) -> Option<Value> {
    track_item_inner(track, caps, allow, liked, position, album_override, sequential, true)
}

#[allow(clippy::too_many_arguments)]
pub fn track_item_inner(
    track: &Value,
    caps: Caps,
    allow: &HostAllowlist,
    liked: Option<bool>,
    position: Option<u16>,
    album_override: Option<AlbumOverride<'_>>,
    sequential: bool,
    include_queue_metadata: bool,
) -> Option<Value> {
    let tid = track_id_from_value(track)?;
    let title = track_title(track);
    if title.is_empty() {
        return None;
    }
    let duration_ms = track["duration"].as_u64().filter(|n| *n > 0).map(|s| s.saturating_mul(1000));
    let mut sub_parts = Vec::new();
    let artist = artist_names(track);
    if !artist.is_empty() {
        sub_parts.push(artist);
    }
    let can_play = is_playable_track(track);
    if !can_play {
        sub_parts.insert(0, caps.lang.text("Недоступно", "Unavailable").into());
    }
    let subtitle = sub_parts.join(" · ").chars().take(512).collect::<String>();
    let mut item = json!({
        "id": tid.to_item_id(),
        "kind": "track",
        "title": title,
        "subtitle": (!subtitle.is_empty()).then_some(subtitle),
        "open": true,
        "play": can_play
    });
    if let Some(ms) = duration_ms {
        item["duration_ms"] = json!(ms);
    }
    let own_art = extract_artwork(track, allow);
    let override_art = album_override.and_then(|o| o.artwork).map(str::to_owned);
    let chosen_art = if album_override.is_some_and(|o| o.is_album) {
        override_art.or(own_art)
    } else {
        own_art.or(override_art)
    };
    if let Some(url) = chosen_art {
        item["artwork"] = json!(url);
    }
    if let Some(aid) = first_artist_id(track) {
        item["artist_id"] = json!(aid);
    }
    // Opening a playlist must not turn it into the track's release. The host
    // uses this ID to match artwork when it restores the queue by track ID.
    let release = album_override.filter(|album| album.is_album);
    if let Some(alb) = release {
        item["album_id"] = json!(alb.id);
    } else if let Some(alb_id) = album_id_from_track(track) {
        item["album_id"] = json!(alb_id);
    }
    if let Some(num) = position.filter(|n| *n > 0) {
        item["number"] = json!(num);
    }
    if caps.explicit && track["is_explicit"] == true {
        item["explicit"] = json!(true);
    }
    if let Some(is_liked) = liked {
        item["liked"] = json!(is_liked);
    }
    if caps.item_actions && can_play {
        item["actions"] = like_actions(liked == Some(true));
    }
    if caps.playlist_edits && can_play {
        item["playlist_edit"] = json!({"add": true});
    }
    if include_queue_metadata
        && caps.queue_metadata
        && can_play
        && let Some(mut meta) = stream_metadata(track, caps, allow, liked, sequential)
    {
        if caps.stream_details && item["artwork"].is_string() {
            meta["artwork"] = item["artwork"].clone();
        }
        if let Some(alb) = release {
            meta["album_id"] = json!(alb.id);
            if !alb.title.is_empty() {
                meta["album"] = json!(alb.title);
            }
            if caps.release_metadata {
                if let Some(y) = alb.year.filter(|n| (1..=9999).contains(n)) {
                    meta["year"] = json!(y);
                }
                if let Some(n) = position.filter(|n| *n > 0) {
                    meta["number"] = json!(n);
                }
            }
            if caps.download_metadata && let Some(aa) = alb.artist.filter(|s| !s.is_empty()) {
                meta["album_artist"] = json!(aa);
            }
        }
        item["queue_metadata"] = meta;
    }
    Some(item)
}

pub fn playlist_item(
    pl: &Value,
    caps: Caps,
    allow: &HostAllowlist,
    force_album: Option<bool>,
    my_uid: Option<i64>,
) -> Option<Value> {
    let owner_id = pl["owner_id"].as_i64()?;
    let id = pl["id"].as_i64().filter(|n| *n != 0)?;
    let title = clean(pl["title"].as_str().unwrap_or_default());
    if title.is_empty() {
        return None;
    }
    let access_key = pl["access_key"].as_str().filter(|k| valid_key(k)).map(str::to_owned);
    let generated = id < 0 || pl["type"].as_str() == Some("generated");
    let is_album = if generated {
        false
    } else {
        force_album.unwrap_or_else(|| {
            pl["type"].as_u64() == Some(1)
                || pl["type"].as_str() == Some("album")
                || matches!(pl["album_type"].as_str(), Some("album" | "single" | "ep"))
        })
    };
    let pid = VkPlaylistId { owner_id, id, access_key, is_album };
    let mut parts = Vec::new();
    if let Some(sub) = pl["subtitle"].as_str().map(clean).filter(|s| !s.is_empty()) {
        parts.push(sub);
    } else if let Some(artists) = pl["main_artists"].as_array() {
        let names: Vec<String> = artists.iter().filter_map(|a| a["name"].as_str().map(clean)).filter(|s| !s.is_empty()).collect();
        if !names.is_empty() {
            parts.push(names.join(", "));
        }
    }
    if let Some(year) = pl["year"].as_u64().filter(|y| (1..=9999).contains(y)) {
        parts.push(year.to_string());
    }
    if let Some(count) = pl["count"].as_u64() {
        parts.push(tracks_count(count, caps.lang));
    }
    let subtitle = parts.join(" · ").chars().take(512).collect::<String>();
    let owned_by_me = my_uid.is_some_and(|u| u == owner_id) || generated;
    let liked = if owned_by_me { None } else { pl["is_following"].as_bool() };
    let mut item = json!({
        "id": pid.to_item_id(),
        "kind": if is_album { "album" } else { "playlist" },
        "title": title,
        "subtitle": (!subtitle.is_empty()).then_some(subtitle),
        "open": true
    });
    if let Some(url) = extract_artwork(pl, allow) {
        item["artwork"] = json!(url);
    }
    if let Some(is_liked) = liked {
        item["liked"] = json!(is_liked);
    }
    if caps.item_actions {
        if owned_by_me {
            item["actions"] = json!([]);
        } else {
            item["actions"] = like_actions(liked == Some(true));
        }
    }
    Some(item)
}

pub fn mix_station_item(
    mix_id: &str,
    title: &str,
    subtitle: Option<&str>,
    artwork: Option<String>,
    allow: &HostAllowlist,
) -> Option<Value> {
    if !valid_mix_id(mix_id) {
        return None;
    }
    let title = clean(title);
    if title.is_empty() {
        return None;
    }
    let mut item = json!({
        "id": format!("mix:{mix_id}"),
        "kind": "station",
        "title": title,
        "play": true,
        "open": false,
        "radio_cursor": format!("start:mix:{mix_id}")
    });
    if let Some(sub) = subtitle.map(clean).filter(|s| !s.is_empty()) {
        item["subtitle"] = json!(sub);
    }
    if let Some(url) = artwork.filter(|u| allowed_artwork_url(u, allow).is_some()) {
        item["artwork"] = json!(url);
    }
    Some(item)
}

pub fn artist_item(artist: &Value, allow: &HostAllowlist) -> Option<Value> {
    let raw_id = artist["id"].as_str().filter(|s| valid_artist_id(s))?;
    let name = clean(artist["name"].as_str().unwrap_or_default());
    if name.is_empty() {
        return None;
    }
    let mut item = json!({
        "id": format!("artist:{raw_id}"),
        "kind": "artist",
        "title": name,
        "open": true
    });
    if let Some(url) = extract_artwork(artist, allow) {
        item["artwork"] = json!(url);
    }
    Some(item)
}

pub fn strip_stream_details(reply: &mut Value) {
    fn strip(item: &mut Value) {
        if let Some(stream) = item.get_mut("stream").and_then(Value::as_object_mut) {
            for key in ["artwork", "artist_id", "album_id", "bitrate_kbps"] {
                stream.remove(key);
            }
        }
    }
    strip(reply);
    let rows = if reply.is_array() { reply.as_array_mut() } else { reply.get_mut("items").and_then(Value::as_array_mut) };
    for item in rows.into_iter().flatten() {
        strip(item);
    }
}
