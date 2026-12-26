//! Mapping between VK Music JSON objects and honeyamp source/playback protocol objects.

use crate::locale::{Lang, genre_name, tracks_count};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::OnceLock;

const MANIFEST_JSON: &str = include_str!("../plugin.json");

#[derive(Clone, Debug)]
pub struct HostAllowlist {
    pub network: BTreeSet<String>,
    pub audio_redirect: BTreeSet<String>,
}

impl HostAllowlist {
    pub fn global() -> &'static Self {
        static ALLOW: OnceLock<HostAllowlist> = OnceLock::new();
        ALLOW.get_or_init(|| Self::from_manifest_json(MANIFEST_JSON))
    }

    pub fn from_manifest_json(text: &str) -> Self {
        let mut network = BTreeSet::new();
        let mut audio_redirect = BTreeSet::new();
        if let Ok(value) = serde_json::from_str::<Value>(text)
            && let Some(perms) = value["permissions"].as_array()
        {
            for perm in perms {
                if let Some(host) = perm["network"].as_str() {
                    network.insert(host.to_ascii_lowercase());
                }
                if let Some(parent) = perm["audio_redirect"].as_str() {
                    audio_redirect.insert(parent.to_ascii_lowercase());
                }
            }
        }
        Self { network, audio_redirect }
    }

    pub fn allows_network(&self, host: &str) -> bool {
        self.network.contains(&host.to_ascii_lowercase())
    }

    pub fn allows_audio_redirect(&self, host: &str) -> bool {
        let lower = host.to_ascii_lowercase();
        if self.network.contains(&lower) {
            return true;
        }
        lower.split_once('.').is_some_and(|(_, parent)| self.audio_redirect.contains(parent))
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Caps {
    pub lang: Lang,
    pub links: bool,
    pub roles: bool,
    pub collection_query: bool,
    pub collection_tracks: bool,
    pub release_separator: bool,
    pub categories: bool,
    pub subject: bool,
    pub explicit: bool,
    pub action_labels: bool,
    pub item_actions: bool,
    pub liked_collection: bool,
    pub liked_sections: bool,
    pub stream_details: bool,
    pub queue_metadata: bool,
    pub queue_ids: bool,
    pub release_metadata: bool,
    pub download_metadata: bool,
    pub known_liked: bool,
}

impl Caps {
    pub fn from_params(params: &Value) -> Self {
        let lang = Lang::from_locale(params["locale"].as_str());
        let links = params["links"] == true;
        Self {
            lang,
            links,
            roles: params["roles"] == true,
            collection_query: params["collection_query"] == true,
            collection_tracks: params["collection_tracks"] == true,
            release_separator: params["release_separator"] == true,
            categories: params["categories"] == true && !links,
            subject: params["subject"] == true,
            explicit: params["explicit"] == true,
            action_labels: params["action_labels"] == true,
            item_actions: params["item_actions"] == true,
            liked_collection: params["liked_collection"] == true,
            liked_sections: params["liked_sections"] == true,
            stream_details: params["stream_details"] == true,
            queue_metadata: params["queue_metadata"] == true,
            queue_ids: params["queue_ids"] == true,
            release_metadata: params["release_metadata"] == true,
            download_metadata: params["download_metadata"] == true,
            known_liked: params["known_liked"] == true,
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
        let rest = raw.strip_prefix("track:")?;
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
        Some(Self { owner_id, id, access_key })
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
    pub id: u64,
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
        let (is_album, rest) = if let Some(r) = raw.strip_prefix("album:") {
            (true, r)
        } else if let Some(r) = raw.strip_prefix("playlist:") {
            (false, r)
        } else {
            return None;
        };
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
        Some(Self { owner_id, id, access_key, is_album })
    }
}

pub fn valid_key(s: &str) -> bool {
    (1..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn valid_artist_id(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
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
    let id = parts.next()?.parse::<u64>().ok().filter(|n| *n > 0)?;
    let access_key = match parts.next() {
        Some(k) if valid_key(k) => Some(k.to_owned()),
        Some(_) => return None,
        None => None,
    };
    if parts.next().is_some() {
        return None;
    }
    Some(VkPlaylistId { owner_id, id, access_key, is_album: force_album })
}

pub fn clean(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").chars().filter(|c| !c.is_control()).take(512).collect()
}

pub fn url_host(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://")?;
    let host = rest.split('/').next()?;
    let host = host.split(':').next()?;
    (!host.is_empty()).then_some(host)
}

pub fn valid_https_url(url: &str) -> bool {
    url.starts_with("https://")
        && url.len() <= 8192
        && !url.contains(['#', '\\'])
        && !url.contains(char::is_whitespace)
        && !url.contains(char::is_control)
        && url_host(url).is_some()
}

pub fn redact_url(url: &str) -> String {
    let base = url.split(['?', '#']).next().unwrap_or(url);
    clean(base)
}

fn allowed_artwork_url(raw: &str, allow: &HostAllowlist) -> Option<String> {
    if !valid_https_url(raw) {
        return None;
    }
    let host = url_host(raw)?;
    allow.allows_network(host).then(|| raw.to_owned())
}

fn pick_photo_object(obj: &Value, allow: &HostAllowlist) -> Option<String> {
    for key in ["photo_300", "photo_270", "photo_600", "photo_1200", "photo_135", "photo_68"] {
        if let Some(url) = obj[key].as_str().and_then(|u| allowed_artwork_url(u, allow)) {
            return Some(url);
        }
    }
    None
}

pub fn extract_artwork(v: &Value, allow: &HostAllowlist) -> Option<String> {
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
    if v["album"]["thumb"].is_object()
        && let Some(url) = pick_photo_object(&v["album"]["thumb"], allow)
    {
        return Some(url);
    }
    if let Some(thumbs) = v["thumbs"].as_array()
        && let Some(first) = thumbs.first()
        && let Some(url) = pick_photo_object(first, allow)
    {
        return Some(url);
    }
    None
}

/// Convert VK `url` (direct `.mp3` or standard HLS `index.m3u8`) into a direct playable HTTPS URL.
pub fn resolve_audio_url(track: &Value) -> Option<(String, &'static str)> {
    if let Some(raw) = track["url"].as_str().filter(|s| !s.is_empty())
        && let Some(normalized) = normalize_audio_url(raw)
    {
        return Some(normalized);
    }
    if let Some(streams) = track["audio_streams"].as_array() {
        for pref in ["mp3", "aac", "aac_low"] {
            for stream in streams {
                if stream["type"].as_str() == Some(pref)
                    && let Some(url) = stream["url"].as_str().filter(|u| valid_https_url(u))
                    && let Some(ext) = extension_from_url(url)
                {
                    return Some((url.to_owned(), ext));
                }
            }
        }
    }
    None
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
    let id = album.get("id")?.as_u64().filter(|n| *n > 0)?;
    let access_key = album.get("access_key").and_then(Value::as_str).filter(|k| valid_key(k)).map(str::to_owned);
    Some(VkPlaylistId { owner_id, id, access_key, is_album: true }.to_item_id())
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

pub fn stream_metadata(track: &Value, caps: Caps, allow: &HostAllowlist, liked: Option<bool>) -> Option<Value> {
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
    let ext = resolve_audio_url(track).map_or("mp3", |(_, e)| e);
    let mut meta = json!({
        "title": title,
        "artist": artist,
        "album": album,
        "duration_ms": duration_ms,
        "extension": ext
    });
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

pub fn track_item(
    track: &Value,
    caps: Caps,
    allow: &HostAllowlist,
    liked: Option<bool>,
    position: Option<u16>,
    album_override: Option<(&str, &str, Option<&str>, Option<u16>, Option<&str>)>,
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
    let playable = track["url"].as_str().is_some_and(|u| normalize_audio_url(u).is_some())
        || resolve_audio_url(track).is_some()
        || track["is_licensed"].as_bool() == Some(true);
    let restricted = track["content_restricted"].as_u64().is_some_and(|c| c > 0);
    let can_play = playable && !restricted;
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
    if let Some(url) = album_override.and_then(|(_, _, art, _, _)| art).map(str::to_owned).or_else(|| extract_artwork(track, allow)) {
        item["artwork"] = json!(url);
    }
    if let Some(aid) = first_artist_id(track) {
        item["artist_id"] = json!(aid);
    }
    if let Some((alb_id, _, _, _, _)) = album_override {
        item["album_id"] = json!(alb_id);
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
    if caps.queue_metadata
        && can_play
        && let Some(mut meta) = stream_metadata(track, caps, allow, liked)
    {
        if let Some((alb_id, alb_title, alb_art, alb_year, alb_artist)) = album_override {
            meta["album_id"] = json!(alb_id);
            if !alb_title.is_empty() {
                meta["album"] = json!(alb_title);
            }
            if caps.stream_details && let Some(url) = alb_art {
                meta["artwork"] = json!(url);
            }
            if caps.release_metadata {
                if let Some(y) = alb_year.filter(|n| (1..=9999).contains(n)) {
                    meta["year"] = json!(y);
                }
                if let Some(n) = position.filter(|n| *n > 0) {
                    meta["number"] = json!(n);
                }
            }
            if caps.download_metadata && let Some(aa) = alb_artist.filter(|s| !s.is_empty()) {
                meta["album_artist"] = json!(aa);
            }
        }
        item["queue_metadata"] = meta;
    }
    Some(item)
}

pub fn playlist_item(pl: &Value, caps: Caps, allow: &HostAllowlist, force_album: Option<bool>) -> Option<Value> {
    let owner_id = pl["owner_id"].as_i64()?;
    let id = pl["id"].as_u64().filter(|n| *n > 0)?;
    let title = clean(pl["title"].as_str().unwrap_or_default());
    if title.is_empty() {
        return None;
    }
    let access_key = pl["access_key"].as_str().filter(|k| valid_key(k)).map(str::to_owned);
    let is_album = force_album.unwrap_or_else(|| pl["type"].as_u64() == Some(1) || pl["type"].as_str() == Some("album"));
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
    let liked = pl["is_following"].as_bool();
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
        item["actions"] = like_actions(liked == Some(true));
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
