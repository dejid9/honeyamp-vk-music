//! Resilient parser and section builders for VK Music catalog responses
//! (`catalog.getAudio`, `catalog.getSection`, `catalog.getBlockItems`),
//! curated genres, verified mood mixes, and grouped Explore/Home fallbacks.

use crate::locale::{CURATED_GENRE_IDS, CURATED_MOODS, action_labels, genre_name};
use crate::mapping::{
    Caps, HostAllowlist, artist_item, artist_names, clean, extract_artwork, mix_station_item, playlist_item,
    valid_catalog_id,
};
use crate::{MyLibrary, PlaybackMode, membership, track_item_mode};
use honeyamp_plugin_sdk::source::{Layout, Page};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

pub const MAX_PAGE_SECTIONS: usize = 12;
pub const MAX_PAGE_ITEMS: usize = 100;
pub const MAX_PAGE_LINKS: usize = 8;

#[derive(Clone, Serialize, Deserialize)]
pub struct ParsedSection {
    pub title: String,
    pub layout: String,
    pub items: Vec<Value>,
    pub link: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct CatalogSummary {
    pub sections: usize,
    pub blocks: usize,
    pub parsed: usize,
    pub has_algo: bool,
    pub has_editorial: bool,
    pub has_genres: bool,
    pub has_moods: bool,
    pub has_friends: bool,
    pub has_artist_mix: bool,
    pub has_similar: bool,
    pub has_my_playlists: bool,
    pub has_recent_tracks: bool,
    pub data_types: Vec<String>,
    pub unparsed_shapes: Vec<String>,
}

impl CatalogSummary {
    pub fn to_diag_string(&self, tag: &str) -> String {
        let mut flags = Vec::new();
        if self.has_algo {
            flags.push("alg");
        }
        if self.has_editorial {
            flags.push("ed");
        }
        if self.has_genres {
            flags.push("gn");
        }
        if self.has_moods {
            flags.push("md");
        }
        if self.has_friends {
            flags.push("fr");
        }
        if self.has_artist_mix {
            flags.push("am");
        }
        if self.has_similar {
            flags.push("sim");
        }
        let types = self.data_types.join(",");
        let flags_s = flags.join(",");
        let mut out = format!("{tag}=ok:s={},b={},p={}", self.sections, self.blocks, self.parsed);
        if !flags_s.is_empty() {
            out.push_str(&format!(",f={flags_s}"));
        }
        if !types.is_empty() {
            out.push_str(&format!(",t={types}"));
        }
        if !self.unparsed_shapes.is_empty() {
            out.push_str(&format!(",u={}", self.unparsed_shapes.join(";")));
        }
        out.chars().take(240).collect()
    }
}

struct Entities<'a> {
    audios: HashMap<String, &'a Value>,
    playlists: HashMap<String, &'a Value>,
    artists: HashMap<String, &'a Value>,
    mixes: HashMap<String, &'a Value>,
    owners: HashMap<i64, String>,
    recommended_playlists: &'a [Value],
}

impl<'a> Entities<'a> {
    fn from_response(resp: &'a Value) -> Self {
        let mut audios = HashMap::new();
        if let Some(arr) = resp["audios"].as_array() {
            for a in arr {
                if let (Some(o), Some(i)) = (a["owner_id"].as_i64(), a["id"].as_u64()) {
                    audios.insert(format!("{o}_{i}"), a);
                }
            }
        }
        let mut playlists = HashMap::new();
        if let Some(arr) = resp["playlists"].as_array() {
            for p in arr {
                if let (Some(o), Some(i)) = (p["owner_id"].as_i64(), p["id"].as_i64()) {
                    playlists.insert(format!("{o}_{i}"), p);
                }
            }
        }
        let mut artists = HashMap::new();
        if let Some(arr) = resp["artists"].as_array() {
            for a in arr {
                if let Some(id) = a["id"].as_str() {
                    artists.insert(id.to_owned(), a);
                }
            }
        }
        let mut mixes = HashMap::new();
        for key in ["audio_stream_mixes", "stream_mixes", "mixes", "audio_stream_mix"] {
            if let Some(arr) = resp[key].as_array() {
                for m in arr {
                    let id_opt = m["id"]
                        .as_str()
                        .or_else(|| m["mix_id"].as_str())
                        .map(str::to_owned)
                        .or_else(|| m["id"].as_i64().map(|n| n.to_string()));
                    if let Some(id) = id_opt {
                        mixes.insert(id, m);
                    }
                }
            }
        }
        let mut owners = HashMap::new();
        if let Some(arr) = resp["profiles"].as_array() {
            for p in arr {
                if let Some(id) = p["id"].as_i64() {
                    let name = format!(
                        "{} {}",
                        p["first_name"].as_str().unwrap_or_default().trim(),
                        p["last_name"].as_str().unwrap_or_default().trim()
                    );
                    let cleaned = clean(&name);
                    if !cleaned.is_empty() {
                        owners.insert(id, cleaned);
                    }
                }
            }
        }
        if let Some(arr) = resp["groups"].as_array() {
            for g in arr {
                if let Some(id) = g["id"].as_i64() {
                    let cleaned = clean(g["name"].as_str().unwrap_or_default());
                    if !cleaned.is_empty() {
                        owners.insert(-id.abs(), cleaned);
                    }
                }
            }
        }
        let recommended_playlists = resp["recommended_playlists"].as_array().map(Vec::as_slice).unwrap_or_default();
        Self { audios, playlists, artists, mixes, owners, recommended_playlists }
    }
}

fn clamp_title(title: &str) -> String {
    clean(title).chars().take(64).collect()
}

fn is_promo_badge(title_lc: &str) -> bool {
    title_lc.contains("только в vk музыке") || title_lc.contains("only in vk music")
}

fn is_header_block(block: &Value) -> bool {
    let dt = block["data_type"].as_str().unwrap_or_default();
    let ln = block["layout"]["name"].as_str().unwrap_or_default();
    matches!(ln, "header" | "header_extended" | "header_compact") || (dt == "none" && ln == "header_separator")
}

fn header_title(block: &Value) -> Option<String> {
    block["layout"]["title"]
        .as_str()
        .or_else(|| block["title"].as_str())
        .map(clamp_title)
        .filter(|s| !s.is_empty())
}

pub fn find_explore_section_id(resp: &Value) -> Option<String> {
    let sec_arr = resp["catalog"]["sections"].as_array()?;
    let found = sec_arr.iter().find(|s| {
        let url_lc = s["url"].as_str().unwrap_or_default().to_ascii_lowercase();
        let id_lc = s["id"].as_str().unwrap_or_default().to_ascii_lowercase();
        let title_lc = s["title"].as_str().unwrap_or_default().to_lowercase();
        url_lc.contains("explore")
            || id_lc.contains("explore")
            || title_lc == "обзор"
            || title_lc == "explore"
            || title_lc == "discover"
    })?;
    found["id"].as_str().filter(|id| valid_catalog_id(id)).map(str::to_owned)
}

fn pick_section_blocks(resp: &Value, want_explore: bool) -> (usize, &[Value]) {
    if let Some(blocks) = resp["section"]["blocks"].as_array() {
        return (1, blocks.as_slice());
    }
    if let Some(sec_arr) = resp["catalog"]["sections"].as_array() {
        let default_id = resp["catalog"]["default_section"].as_str();
        let picked = if want_explore {
            sec_arr.iter().find(|s| {
                let url_lc = s["url"].as_str().unwrap_or_default().to_ascii_lowercase();
                let id_lc = s["id"].as_str().unwrap_or_default().to_ascii_lowercase();
                let title_lc = s["title"].as_str().unwrap_or_default().to_lowercase();
                url_lc.contains("explore")
                    || id_lc.contains("explore")
                    || title_lc == "обзор"
                    || title_lc == "explore"
                    || title_lc == "discover"
            })
        } else {
            sec_arr.iter().find(|s| {
                let url_lc = s["url"].as_str().unwrap_or_default().to_ascii_lowercase();
                let id_lc = s["id"].as_str().unwrap_or_default().to_ascii_lowercase();
                let title_lc = s["title"].as_str().unwrap_or_default().to_lowercase();
                url_lc.contains("general")
                    || id_lc.contains("general")
                    || title_lc == "главная"
                    || title_lc == "general"
                    || title_lc == "home"
            })
        }
        .or_else(|| default_id.and_then(|d| sec_arr.iter().find(|s| s["id"].as_str() == Some(d))))
        .or_else(|| sec_arr.iter().find(|s| s["blocks"].as_array().is_some_and(|b| !b.is_empty())))
        .or_else(|| sec_arr.first());
        let blocks = picked.and_then(|s| s["blocks"].as_array()).map(Vec::as_slice).unwrap_or_default();
        return (sec_arr.len(), blocks);
    }
    if let Some(blocks) = resp["blocks"].as_array() {
        return (1, blocks.as_slice());
    }
    (0, &[])
}

fn resolve_audio_id_key(entry: &Value) -> Option<String> {
    if let Some(s) = entry.as_str() {
        let mut parts = s.split('_');
        let o = parts.next()?;
        let i = parts.next()?;
        return Some(format!("{o}_{i}"));
    }
    if let (Some(o), Some(i)) = (entry["owner_id"].as_i64(), entry["id"].as_u64()) {
        return Some(format!("{o}_{i}"));
    }
    None
}

fn resolve_playlist_id_key(entry: &Value) -> Option<String> {
    if let Some(s) = entry.as_str() {
        let mut parts = s.split('_');
        let o = parts.next()?;
        let i = parts.next()?;
        return Some(format!("{o}_{i}"));
    }
    if let (Some(o), Some(i)) = (entry["owner_id"].as_i64(), entry["id"].as_i64()) {
        return Some(format!("{o}_{i}"));
    }
    None
}

fn block_link(block: &Value) -> Option<String> {
    block["id"]
        .as_str()
        .filter(|id| valid_catalog_id(id))
        .map(|id| format!("cat:{id}"))
}

fn classify_summary(summary: &mut CatalogSummary, title_lc: &str, data_type: &str) {
    if title_lc.contains("алгоритм") || title_lc.contains("made for you") {
        summary.has_algo = true;
    }
    if title_lc.contains("редакци") || title_lc.contains("editor") {
        summary.has_editorial = true;
    }
    if title_lc.contains("жанр") || title_lc.contains("genre") {
        summary.has_genres = true;
    }
    if title_lc.contains("настроен") || title_lc.contains("mood") {
        summary.has_moods = true;
    }
    if title_lc.contains("слушайте друг друга")
        || title_lc.contains("friend")
        || data_type.contains("recommended_playlist")
    {
        summary.has_friends = true;
    }
    if title_lc.contains("микс по артист") || title_lc.contains("artist mix") {
        summary.has_artist_mix = true;
    }
    if title_lc.contains("похоже на") || title_lc.contains("similar to") {
        summary.has_similar = true;
    }
    if title_lc.contains("мои плейлист") || title_lc.contains("my playlist") {
        summary.has_my_playlists = true;
    }
    if title_lc.contains("мои треки") || title_lc.contains("недавно добавлен") || title_lc.contains("my tracks") {
        summary.has_recent_tracks = true;
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_audio_block(
    block: &Value,
    entities: &Entities<'_>,
    caps: Caps,
    allow: &HostAllowlist,
    my_lib: Option<&MyLibrary>,
    mode: PlaybackMode,
    limit: usize,
) -> Vec<Value> {
    let mut out = Vec::new();
    let ids = block["audios_ids"].as_array().or_else(|| block["audio_ids"].as_array());
    if let Some(arr) = ids {
        for entry in arr {
            if out.len() >= limit {
                break;
            }
            if let Some(key) = resolve_audio_id_key(entry)
                && let Some(raw) = entities.audios.get(&key)
                && let Some(item) = track_item_mode(raw, caps, allow, membership(raw, my_lib), None, None, mode)
            {
                out.push(item);
            }
        }
        return out;
    }
    if let Some(arr) = block["audios"].as_array() {
        for raw in arr {
            if out.len() >= limit {
                break;
            }
            if let Some(item) = track_item_mode(raw, caps, allow, membership(raw, my_lib), None, None, mode) {
                out.push(item);
            }
        }
    }
    out
}

fn parse_playlist_block(
    block: &Value,
    entities: &Entities<'_>,
    caps: Caps,
    allow: &HostAllowlist,
    uid: i64,
    limit: usize,
) -> Vec<Value> {
    let mut out = Vec::new();
    let ids = block["playlists_ids"].as_array().or_else(|| block["playlist_ids"].as_array());
    if let Some(arr) = ids {
        for entry in arr {
            if out.len() >= limit {
                break;
            }
            if let Some(key) = resolve_playlist_id_key(entry)
                && let Some(raw) = entities.playlists.get(&key)
                && let Some(item) = playlist_item(raw, caps, allow, None, Some(uid))
            {
                out.push(item);
            }
        }
        return out;
    }
    if let Some(arr) = block["playlists"].as_array() {
        for raw in arr {
            if out.len() >= limit {
                break;
            }
            if let Some(item) = playlist_item(raw, caps, allow, None, Some(uid)) {
                out.push(item);
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn parse_friend_block(
    block: &Value,
    entities: &Entities<'_>,
    caps: Caps,
    allow: &HostAllowlist,
    uid: i64,
    my_lib: Option<&MyLibrary>,
    mode: PlaybackMode,
    limit: usize,
) -> (String, Vec<Value>) {
    let cards = block["recommended_playlists"]
        .as_array()
        .map(Vec::as_slice)
        .filter(|a| !a.is_empty())
        .unwrap_or(entities.recommended_playlists);

    let mut playlist_items = Vec::new();
    let mut track_items = Vec::new();
    for card in cards {
        let owner_id = card["owner_id"].as_i64().unwrap_or(0);
        let friend_name = entities.owners.get(&owner_id).map(String::as_str).unwrap_or_default();
        let pct = card["percentage"]
            .as_f64()
            .or_else(|| card["match"].as_f64())
            .map(|p| if p <= 1.0 && p > 0.0 { (p * 100.0).round() as u64 } else { p.round() as u64 })
            .filter(|p| *p > 0 && *p <= 100);
        let label = match (friend_name.is_empty(), pct) {
            (false, Some(p)) => format!("{friend_name} · {p}%"),
            (false, None) => friend_name.to_owned(),
            (true, Some(p)) => format!("{p}%"),
            (true, None) => String::new(),
        };

        if card["id"].as_i64().is_some_and(|n| n != 0)
            && playlist_items.len() < limit
            && let Some(mut item) = playlist_item(card, caps, allow, Some(false), Some(uid))
        {
            if !label.is_empty() {
                item["subtitle"] = json!(label);
            }
            playlist_items.push(item);
            continue;
        }
        if let Some(arr) = card["audios"].as_array() {
            let mut per_friend = 0usize;
            for entry in arr {
                if track_items.len() >= limit || per_friend >= 2 {
                    break;
                }
                let raw_opt = if entry.is_object() {
                    Some(entry)
                } else {
                    resolve_audio_id_key(entry).and_then(|k| entities.audios.get(&k).copied())
                };
                if let Some(raw) = raw_opt
                    && let Some(mut item) = track_item_mode(raw, caps, allow, membership(raw, my_lib), None, None, mode)
                {
                    let artist = artist_names(raw);
                    let sub = match (artist.is_empty(), label.is_empty()) {
                        (false, false) => format!("{artist} · {label}"),
                        (false, true) => artist,
                        (true, false) => label.clone(),
                        (true, true) => String::new(),
                    };
                    if !sub.is_empty() {
                        item["subtitle"] = json!(sub.chars().take(512).collect::<String>());
                    }
                    track_items.push(item);
                    per_friend += 1;
                }
            }
        }
    }
    if !playlist_items.is_empty() {
        ("grid".to_owned(), playlist_items)
    } else {
        ("rows".to_owned(), track_items)
    }
}

fn parse_mix_block(block: &Value, entities: &Entities<'_>, allow: &HostAllowlist, limit: usize) -> Vec<Value> {
    let mut out = Vec::new();
    let inline = block["audio_stream_mixes"]
        .as_array()
        .or_else(|| block["stream_mixes"].as_array())
        .or_else(|| block["mixes"].as_array());
    if let Some(arr) = inline {
        for m in arr {
            if out.len() >= limit {
                break;
            }
            let id_opt = m["id"]
                .as_str()
                .or_else(|| m["mix_id"].as_str())
                .map(str::to_owned)
                .or_else(|| m["id"].as_i64().map(|n| n.to_string()));
            if let Some(id) = id_opt
                && let Some(title) = m["title"].as_str().or_else(|| m["name"].as_str())
                && let Some(item) = mix_station_item(
                    &id,
                    title,
                    m["subtitle"].as_str(),
                    extract_artwork(m, allow),
                    allow,
                )
            {
                out.push(item);
            }
        }
        return out;
    }
    let ids = block["mix_ids"]
        .as_array()
        .or_else(|| block["audio_stream_mixes_ids"].as_array())
        .or_else(|| block["audio_stream_mix_ids"].as_array())
        .or_else(|| block["stream_mixes_ids"].as_array())
        .or_else(|| block["stream_mix_ids"].as_array());
    if let Some(arr) = ids {
        for entry in arr {
            if out.len() >= limit {
                break;
            }
            let id_opt = entry
                .as_str()
                .map(str::to_owned)
                .or_else(|| entry.as_i64().map(|n| n.to_string()));
            if let Some(id) = id_opt
                && let Some(m) = entities.mixes.get(&id)
                && let Some(title) = m["title"].as_str().or_else(|| m["name"].as_str())
                && let Some(item) = mix_station_item(
                    &id,
                    title,
                    m["subtitle"].as_str(),
                    extract_artwork(m, allow),
                    allow,
                )
            {
                out.push(item);
            }
        }
    }
    out
}

fn parse_artist_block(
    block: &Value,
    entities: &Entities<'_>,
    allow: &HostAllowlist,
    limit: usize,
) -> Vec<Value> {
    let mut out = Vec::new();
    let ids = block["artists_ids"].as_array().or_else(|| block["artist_ids"].as_array());
    let mut process = |raw: &Value| {
        if out.len() >= limit {
            return;
        }
        if let Some(mix_id) = raw["mix_id"].as_str()
            && let Some(name) = raw["name"].as_str()
            && let Some(item) = mix_station_item(mix_id, name, raw["subtitle"].as_str(), extract_artwork(raw, allow), allow)
        {
            out.push(item);
        } else if let Some(item) = artist_item(raw, allow) {
            out.push(item);
        }
    };
    if let Some(arr) = ids {
        for entry in arr {
            if let Some(id) = entry.as_str()
                && let Some(raw) = entities.artists.get(id)
            {
                process(raw);
            }
        }
    } else if let Some(arr) = block["artists"].as_array() {
        for raw in arr {
            process(raw);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn parse_catalog_sections(
    resp: &Value,
    is_explore: bool,
    caps: Caps,
    allow: &HostAllowlist,
    uid: i64,
    my_lib: Option<&MyLibrary>,
    mode: PlaybackMode,
) -> (Vec<ParsedSection>, CatalogSummary) {
    let entities = Entities::from_response(resp);
    let (sec_count, blocks) = pick_section_blocks(resp, is_explore);
    let mut summary = CatalogSummary { sections: sec_count, blocks: blocks.len(), ..Default::default() };
    let mut seen_types = HashSet::new();
    let mut sections = Vec::new();
    let mut pending_title: Option<String> = None;
    let default_limit = if is_explore { 6 } else { 8 };

    for block in blocks {
        let dt = block["data_type"].as_str().unwrap_or_default();
        if !dt.is_empty() && seen_types.len() < 8 && seen_types.insert(dt) {
            summary.data_types.push(dt.chars().take(24).collect());
        }
        if is_header_block(block) {
            if let Some(t) = header_title(block)
                && !is_promo_badge(&t.to_lowercase())
            {
                pending_title = Some(t);
            }
            continue;
        }
        if matches!(dt, "none" | "placeholders" | "radiostations" | "action" | "links" | "music_owners" | "music_banners") {
            continue;
        }
        let raw_title = block["layout"]["title"]
            .as_str()
            .or_else(|| block["title"].as_str())
            .map(clamp_title)
            .filter(|s| !s.is_empty())
            .or_else(|| pending_title.take());
        let title = match raw_title {
            Some(t) => t,
            None => match dt {
                "music_audios" | "audios" => caps.lang.text("Треки", "Tracks").to_owned(),
                "music_playlists" | "playlists" => caps.lang.text("Плейлисты", "Playlists").to_owned(),
                "music_recommended_playlists" | "recommended_playlists" => {
                    caps.lang.text("Слушайте друг друга", "Friend picks").to_owned()
                }
                "audio_stream_mixes" | "music_stream_mixes" | "mixes" | "stream_mixes" => {
                    caps.lang.text("Миксы", "Mixes").to_owned()
                }
                "artist" | "music_artists" => caps.lang.text("Исполнители", "Artists").to_owned(),
                _ => continue,
            },
        };
        let title_lc = title.to_lowercase();
        let (layout, items) = match dt {
            "music_audios" | "audios" => (
                "rows".to_owned(),
                parse_audio_block(block, &entities, caps, allow, my_lib, mode, default_limit),
            ),
            "music_playlists" | "playlists" => (
                "grid".to_owned(),
                parse_playlist_block(block, &entities, caps, allow, uid, default_limit),
            ),
            "music_recommended_playlists" | "recommended_playlists" => {
                parse_friend_block(block, &entities, caps, allow, uid, my_lib, mode, 6)
            }
            "audio_stream_mixes" | "music_stream_mixes" | "mixes" | "music_mixes" | "stream_mixes" => (
                "grid".to_owned(),
                parse_mix_block(block, &entities, allow, 8),
            ),
            "artist" | "music_artists" => (
                "grid".to_owned(),
                parse_artist_block(block, &entities, allow, 6),
            ),
            _ => continue,
        };
        if items.is_empty() {
            if summary.unparsed_shapes.len() < 4
                && let Some(obj) = block.as_object()
            {
                let keys: Vec<&str> = obj
                    .keys()
                    .map(String::as_str)
                    .filter(|k| !matches!(*k, "id" | "data_type" | "layout" | "actions" | "meta"))
                    .take(3)
                    .collect();
                summary.unparsed_shapes.push(format!("{dt}:[{}]", keys.join(",")));
            }
            continue;
        }
        classify_summary(&mut summary, &title_lc, dt);
        let link = block_link(block);
        sections.push(ParsedSection { title, layout, items, link });
    }
    summary.parsed = sections.len();
    (sections, summary)
}

#[allow(clippy::too_many_arguments)]
pub fn parse_block_items_page(
    resp: &Value,
    fallback_title: &str,
    caps: Caps,
    allow: &HostAllowlist,
    uid: i64,
    my_lib: Option<&MyLibrary>,
    mode: PlaybackMode,
) -> (Value, bool) {
    let entities = Entities::from_response(resp);
    let block = if resp["block"].is_object() { &resp["block"] } else { resp };
    let dt = block["data_type"].as_str().unwrap_or_default();
    let title = block["layout"]["title"]
        .as_str()
        .or_else(|| block["title"].as_str())
        .map(clamp_title)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| clamp_title(fallback_title));

    let tracks = parse_audio_block(block, &entities, caps, allow, my_lib, mode, 60);
    let playlists = parse_playlist_block(block, &entities, caps, allow, uid, 60);
    let mixes = parse_mix_block(block, &entities, allow, 60);
    let artists = parse_artist_block(block, &entities, allow, 60);

    let (items, is_grid, all_tracks) = if !tracks.is_empty() && (dt.contains("audio") || playlists.is_empty()) {
        (tracks, false, true)
    } else if !playlists.is_empty() {
        (playlists, true, false)
    } else if !mixes.is_empty() {
        (mixes, true, false)
    } else if !artists.is_empty() {
        (artists, true, false)
    } else {
        let (_, friends) = parse_friend_block(block, &entities, caps, allow, uid, my_lib, mode, 40);
        (friends, false, false)
    };
    let next_from = block["next_from"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 512 && s.bytes().all(|b| b.is_ascii_graphic()))
        .filter(|_| !items.is_empty());

    let mut reply = json!({
        "items": items,
        "next_cursor": next_from
    });
    if is_grid {
        reply["layout"] = json!("grid");
    }
    if caps.links {
        reply["heading"] = json!({"title": title});
    }
    if caps.action_labels {
        reply["action_labels"] = action_labels(caps.lang);
    }
    (reply, all_tracks)
}

pub fn build_genre_tiles(caps: Caps, limit: usize) -> Vec<Value> {
    CURATED_GENRE_IDS
        .iter()
        .take(limit)
        .filter_map(|&id| {
            let title = genre_name(id, caps.lang)?;
            Some(json!({
                "id": format!("genre:{id}"),
                "kind": "collection",
                "title": title,
                "subtitle": caps.lang.text("Плейлисты по жанру", "Genre playlists"),
                "open": true,
                "play": false
            }))
        })
        .collect()
}

pub fn build_mood_tiles(caps: Caps, limit: usize, as_station: bool) -> Vec<Value> {
    CURATED_MOODS
        .iter()
        .take(limit)
        .map(|(mix_key, _, _, ru, en, ru_sub, en_sub)| {
            let artwork = format!(
                "https://raw.githubusercontent.com/dejid9/honeyamp-vk-music/feat/wasm/assets/covers/{mix_key}.png"
            );
            if as_station {
                json!({
                    "id": format!("mix:{mix_key}"),
                    "kind": "station",
                    "title": caps.lang.text(ru, en),
                    "subtitle": caps.lang.text(ru_sub, en_sub),
                    "artwork": artwork,
                    "play": true,
                    "open": false,
                    "radio_cursor": format!("start:mix:{mix_key}")
                })
            } else {
                let mut item = json!({
                    "id": format!("mood:{mix_key}"),
                    "kind": "playlist",
                    "title": caps.lang.text(ru, en),
                    "subtitle": caps.lang.text(ru_sub, en_sub),
                    "artwork": artwork,
                    "open": true
                });
                if caps.item_actions {
                    item["actions"] = json!([]);
                }
                item
            }
        })
        .collect()
}

pub fn vk_mix_hero(caps: Caps) -> Value {
    json!({
        "id": "vk-recom",
        "kind": "station",
        "title": caps.lang.text("VK Микс", "VK Mix"),
        "subtitle": caps.lang.text("Музыкальные рекомендации для вас", "Personalized music mix"),
        "play": true,
        "open": false,
        "radio_cursor": "start:recom"
    })
}

pub fn assemble_page(
    sections: Vec<ParsedSection>,
    caps: Caps,
    max_sections: usize,
    max_items: usize,
) -> Value {
    let mut p = Page::default();
    let max_sec = max_sections.min(MAX_PAGE_SECTIONS);
    let max_it = max_items.min(MAX_PAGE_ITEMS);
    let mut used_items = 0usize;
    let mut used_sections = 0usize;
    let mut used_links = 0usize;
    let mut seen_link_ids = HashSet::new();

    for sec in sections {
        if used_sections >= max_sec || used_items >= max_it || sec.items.is_empty() {
            break;
        }
        let room = max_it - used_items;
        let slice: Vec<Value> = sec.items.into_iter().take(room).collect();
        if slice.is_empty() {
            break;
        }
        let title = clamp_title(&sec.title);
        if title.is_empty() {
            continue;
        }
        if caps.links
            && used_links < MAX_PAGE_LINKS
            && let Some(link_id) = sec.link
            && seen_link_ids.insert(link_id.clone())
        {
            p.link(&link_id, &title);
            used_links += 1;
        }
        used_items += slice.len();
        used_sections += 1;
        let lay = if sec.layout == "grid" { Layout::Grid } else { Layout::Rows };
        p.section(&title, lay, slice);
    }

    let mut reply = p.finish(None);
    if caps.action_labels {
        reply["action_labels"] = action_labels(caps.lang);
    }
    reply
}

pub fn build_explore_fallback(caps: Caps, recs: Vec<Value>) -> Value {
    let mut sections = Vec::new();
    let (top_picks, rest) = if recs.len() > 8 {
        (recs[..6].to_vec(), recs[6..].to_vec())
    } else {
        (recs, Vec::new())
    };
    let has_rest = !rest.is_empty();
    if !top_picks.is_empty() {
        sections.push(ParsedSection {
            title: caps.lang.text("Сегодня в плеере", "Recommended today").to_owned(),
            layout: "rows".to_owned(),
            items: top_picks,
            link: (!has_rest).then(|| "recs:all".to_owned()),
        });
    }
    sections.push(ParsedSection {
        title: caps.lang.text("Жанры", "Genres").to_owned(),
        layout: "rows".to_owned(),
        items: build_genre_tiles(caps, 6),
        link: Some("list:genres".to_owned()),
    });
    sections.push(ParsedSection {
        title: caps.lang.text("Настроения и занятия", "Moods & activities").to_owned(),
        layout: "grid".to_owned(),
        items: build_mood_tiles(caps, 5, false),
        link: Some("list:moods".to_owned()),
    });
    if has_rest {
        sections.push(ParsedSection {
            title: caps.lang.text("Рекомендуемые треки", "More recommendations").to_owned(),
            layout: "rows".to_owned(),
            items: rest.into_iter().take(12).collect(),
            link: Some("recs:all".to_owned()),
        });
    }
    assemble_page(sections, caps, MAX_PAGE_SECTIONS, MAX_PAGE_ITEMS)
}
