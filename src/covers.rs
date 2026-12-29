//! Lazy per-track cover art lookup (VK albums/singles -> iTunes -> Deezer)
//! invoked only when resolving/playing a track that has no real VK artwork.
//! Uses Picard-inspired weighted scoring (title, artist, album, duration, and
//! version tags) so ambiguous or mismatched results are left blank rather than
//! showing a wrong cover. No secrets, cookies, or tokens are ever sent to
//! third-party services, and signed audio URLs never enter `state` or cache.

use crate::mapping::{HostAllowlist, allowed_artwork_url, clean, extract_artwork};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub const COVER_CACHE_KEY: &str = "cover_cache";
pub const COVER_CACHE_MAX: usize = 128;
pub const COVER_CACHE_PREFIX: &str = "v2:";

// Picard-inspired weights & thresholds:
// - `title`: 22, `artist`: 12, `duration` (30s linear decay): 14, `album` bonus: 8
// - Reject candidates differing in duration by > 15s (when both durations are known).
// - Require high confidence so wrong covers are never chosen.
const WEIGHT_TITLE: f64 = 22.0;
const WEIGHT_ARTIST: f64 = 12.0;
const WEIGHT_DURATION: f64 = 14.0;
const WEIGHT_ALBUM: f64 = 8.0;
const LENGTH_SCORE_THRESHOLD_S: f64 = 30.0;
const MAX_DURATION_DIFF_S: u64 = 15;
const MIN_TITLE_SIM: f64 = 0.72;
const MIN_ARTIST_SIM: f64 = 0.70;
const MIN_TRACK_SCORE: f64 = 0.80;
const MIN_ALBUM_SCORE: f64 = 0.82;

const ARTIST_STOPWORDS: &[&str] = &[
    "the", "a", "an", "lil", "big", "new", "dj", "mc", "feat", "ft", "featuring", "and", "of", "in", "on", "to",
    "van", "der", "los", "las", "el", "la", "de", "x", "vs", "и", "в", "на", "с",
];

// Version tags that change the identity of a recording / release.
const VERSION_TAGS: &[(&str, &[&str])] = &[
    ("remix", &["remix", "rmx", "ремикс"]),
    ("live", &["live", "лайв", "концерт"]),
    ("acoustic", &["acoustic", "акустика", "акустическая"]),
    ("instrumental", &["instrumental", "инструментал", "минус"]),
    ("slowed", &["slowed", "slow", "слоу"]),
    ("sped_up", &["sped up", "speed up", "nightcore", "спидап"]),
    ("cover", &["cover", "кавер"]),
    ("demo", &["demo", "демо"]),
    ("karaoke", &["karaoke", "караоке"]),
    ("tribute", &["tribute", "трибьют"]),
    ("ringtone", &["ringtone", "рингтон"]),
    ("reverb", &["reverb", "реверб"]),
    ("vip", &["vip"]),
    ("edit", &["radio edit", "extended edit", "club edit"]),
    ("dub", &["dub mix", "dub version"]),
    ("piano", &["piano version", "piano cover"]),
    ("lullaby", &["lullaby", "music box"]),
    ("8bit", &["8 bit", "8bit", "chiptune"]),
];

// Harmless noise suffixes safe to strip from base title matching.
const NOISE_PHRASES: &[&str] = &[
    "official audio",
    "official video",
    "official music video",
    "lyric video",
    "lyrics video",
    "music video",
    "official visualizer",
    "visualizer",
    "audio",
    "lyrics",
    "remastered",
    "remaster",
    "hq",
    "hd",
];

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

#[derive(Clone, Debug, Default)]
pub struct TrackQuery<'a> {
    pub artist: &'a str,
    pub title: &'a str,
    pub album: Option<&'a str>,
    pub duration_s: Option<u64>,
}

pub fn cache_key(tid_label: &str) -> String {
    format!("{COVER_CACHE_PREFIX}{tid_label}")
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

fn collapse_alnum(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars().flat_map(char::to_lowercase) {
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

fn strip_feat_tail(s: &str) -> String {
    let lower = s.to_ascii_lowercase();
    for marker in [" feat ", " ft ", " featuring ", " prod by ", " prod "] {
        if let Some(pos) = lower.find(marker) {
            // Map ASCII marker position safely via char count only when ASCII; fall back to full string.
            if s.is_ascii() {
                return s[..pos].trim().to_owned();
            }
        }
    }
    // Unicode-safe token walk for `feat.` / `ft.` / `featuring` / `prod.`
    let tokens: Vec<&str> = s.split(' ').collect();
    for (idx, tok) in tokens.iter().enumerate() {
        if idx > 0 && matches!(*tok, "feat" | "ft" | "featuring" | "prod") {
            return tokens[..idx].join(" ");
        }
    }
    s.to_owned()
}

fn is_feat_or_noise_segment(seg: &str) -> bool {
    let norm = collapse_alnum(seg);
    if norm.is_empty() {
        return true;
    }
    let first = norm.split(' ').next().unwrap_or_default();
    if matches!(first, "feat" | "ft" | "featuring" | "prod" | "with") {
        return true;
    }
    NOISE_PHRASES.iter().any(|p| norm == *p)
        || (norm.starts_with("remaster") && norm.split(' ').all(|t| t.starts_with("remaster") || t.chars().all(|c| c.is_ascii_digit())))
}

/// Normalize text by dropping `(feat. ...)` / `[official audio]` noise while preserving
/// meaningful version qualifiers outside and collecting canonical version tags separately.
pub fn normalize_title_and_versions(raw: &str) -> (String, BTreeSet<&'static str>) {
    let full_norm = collapse_alnum(raw);
    let mut versions = BTreeSet::new();
    for (canonical, needles) in VERSION_TAGS {
        if needles.iter().any(|n| contains_phrase(&full_norm, n)) {
            versions.insert(*canonical);
        }
    }

    let mut base = String::with_capacity(raw.len());
    let mut seg = String::new();
    let mut depth = 0usize;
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
                if depth == 0 {
                    let s = seg.trim();
                    if !is_feat_or_noise_segment(s) {
                        // Drop version markers from base title once captured in `versions`,
                        // so `Song (Remix)` and `Song - Remix` compare identically on base title
                        // while `versions` enforces that both are remixes.
                        let norm_s = collapse_alnum(s);
                        let is_pure_version = VERSION_TAGS
                            .iter()
                            .flat_map(|(_, needles)| needles.iter())
                            .any(|n| norm_s == *n);
                        if !is_pure_version {
                            base.push(' ');
                            base.push_str(s);
                        }
                    }
                    seg.clear();
                }
            }
            _ if depth > 0 => seg.push(ch),
            _ => base.push(ch),
        }
    }
    let mut cleaned = strip_feat_tail(&collapse_alnum(&base));
    for phrase in NOISE_PHRASES {
        if let Some(stripped) = cleaned.strip_suffix(phrase) {
            cleaned = stripped.trim().to_owned();
        }
    }
    (cleaned.trim().to_owned(), versions)
}

pub fn normalize_match_text(raw: &str) -> String {
    normalize_title_and_versions(raw).0
}

fn contains_phrase(haystack: &str, needle: &str) -> bool {
    if haystack == needle {
        return true;
    }
    let padded_h = format!(" {haystack} ");
    let padded_n = format!(" {needle} ");
    padded_h.contains(&padded_n)
}

/// Primary artist segment stripped of `feat.` / secondary collaborators for clean search & matching.
pub fn normalize_artist(raw: &str) -> String {
    let stripped = strip_feat_tail(&collapse_alnum(raw));
    stripped.trim().to_owned()
}

fn significant_tokens(norm: &str) -> Vec<&str> {
    norm.split(' ')
        .filter(|t| !t.is_empty() && !ARTIST_STOPWORDS.contains(t))
        .collect()
}

fn levenshtein_similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let max_len = ac.len().max(bc.len());
    if max_len == 0 {
        return 0.0;
    }
    let mut prev: Vec<usize> = (0..=bc.len()).collect();
    let mut curr = vec![0usize; bc.len() + 1];
    for (i, &ca) in ac.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in bc.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    1.0 - (prev[bc.len()] as f64 / max_len as f64)
}

fn artist_similarity(track_artist: &str, cand_artist: &str) -> f64 {
    let ta = normalize_artist(track_artist);
    let ca = normalize_artist(cand_artist);
    if ta.is_empty() || ca.is_empty() {
        return 0.0;
    }
    if ta == ca {
        return 1.0;
    }
    let t_sig = significant_tokens(&ta);
    let c_sig = significant_tokens(&ca);
    if t_sig.is_empty() || c_sig.is_empty() {
        return levenshtein_similarity(&ta, &ca);
    }
    let t_set: BTreeSet<&str> = t_sig.into_iter().collect();
    let c_set: BTreeSet<&str> = c_sig.into_iter().collect();
    let overlap = t_set.intersection(&c_set).count();
    if overlap == 0 {
        return levenshtein_similarity(&ta, &ca);
    }
    let all_covered = overlap == t_set.len() || overlap == c_set.len();
    if all_covered {
        // E.g. "Måneskin" vs "Måneskin, Tom Morello" -> strong match when one full
        // significant-token set is contained, unless the shared token is just a stopword
        // (already filtered out). Guard against single short token collisions (< 4 chars).
        let longest_shared = t_set
            .intersection(&c_set)
            .map(|t| t.chars().count())
            .max()
            .unwrap_or(0);
        if overlap >= 2 || longest_shared >= 4 || t_set.len() == c_set.len() {
            let jaccard = overlap as f64 / (t_set.len() + c_set.len() - overlap) as f64;
            return (0.78 + 0.22 * jaccard).min(0.98);
        }
    }
    let jaccard = overlap as f64 / (t_set.len() + c_set.len() - overlap) as f64;
    jaccard.max(levenshtein_similarity(&ta, &ca) * 0.85)
}

fn length_score(track_s: u64, cand_s: u64) -> f64 {
    let diff = track_s.abs_diff(cand_s) as f64;
    1.0 - diff.min(LENGTH_SCORE_THRESHOLD_S) / LENGTH_SCORE_THRESHOLD_S
}

fn versions_compatible(track_v: &BTreeSet<&'static str>, cand_v: &BTreeSet<&'static str>) -> bool {
    // Reject any recording-altering version tag present in candidate but absent in track
    // (or vice versa for major changes like remix/live/instrumental/slowed/sped_up/cover/karaoke).
    for tag in cand_v {
        if !track_v.contains(tag) {
            return false;
        }
    }
    for tag in ["remix", "live", "instrumental", "slowed", "sped_up", "cover", "karaoke", "acoustic"] {
        if track_v.contains(tag) && !cand_v.contains(tag) {
            return false;
        }
    }
    true
}

/// Score a track candidate (`0.0..=1.0`, or `None` if rejected).
pub fn score_track_candidate(
    query: &TrackQuery<'_>,
    cand_artist: &str,
    cand_title: &str,
    cand_album: Option<&str>,
    cand_duration_s: Option<u64>,
) -> Option<f64> {
    let (tt, tv) = normalize_title_and_versions(query.title);
    let (ct, cv) = normalize_title_and_versions(cand_title);
    if tt.is_empty() || ct.is_empty() || !versions_compatible(&tv, &cv) {
        return None;
    }
    if let (Some(ts), Some(cs)) = (query.duration_s, cand_duration_s)
        && ts > 0
        && cs > 0
        && ts.abs_diff(cs) > MAX_DURATION_DIFF_S
    {
        return None;
    }
    let title_sim = levenshtein_similarity(&tt, &ct);
    if title_sim < MIN_TITLE_SIM {
        return None;
    }
    let artist_sim = artist_similarity(query.artist, cand_artist);
    if artist_sim < MIN_ARTIST_SIM {
        return None;
    }
    let mut num = title_sim * WEIGHT_TITLE + artist_sim * WEIGHT_ARTIST;
    let mut den = WEIGHT_TITLE + WEIGHT_ARTIST;
    if let (Some(ts), Some(cs)) = (query.duration_s, cand_duration_s)
        && ts > 0
        && cs > 0
    {
        num += length_score(ts, cs) * WEIGHT_DURATION;
        den += WEIGHT_DURATION;
    }
    if let (Some(ta), Some(ca)) = (query.album, cand_album) {
        let ta_norm = normalize_title_and_versions(ta).0;
        let ca_norm = normalize_title_and_versions(ca).0;
        if !ta_norm.is_empty() && !ca_norm.is_empty() {
            num += levenshtein_similarity(&ta_norm, &ca_norm) * WEIGHT_ALBUM;
            den += WEIGHT_ALBUM;
        }
    }
    let score = num / den;
    (score >= MIN_TRACK_SCORE).then_some(score)
}

/// Score a VK album/single candidate against track title or track album title.
pub fn score_vk_album_candidate(query: &TrackQuery<'_>, cand_artist: &str, cand_title: &str) -> Option<f64> {
    let artist_sim = artist_similarity(query.artist, cand_artist);
    if artist_sim < MIN_ARTIST_SIM {
        return None;
    }
    let (_, tv) = normalize_title_and_versions(query.title);
    let (ct, cv) = normalize_title_and_versions(cand_title);
    if ct.is_empty() || !versions_compatible(&tv, &cv) {
        return None;
    }
    let mut best_title = levenshtein_similarity(&normalize_title_and_versions(query.title).0, &ct);
    if let Some(alb) = query.album {
        let (ta, _) = normalize_title_and_versions(alb);
        if !ta.is_empty() {
            best_title = best_title.max(levenshtein_similarity(&ta, &ct));
        }
    }
    if best_title < MIN_TITLE_SIM {
        return None;
    }
    let score = (best_title * WEIGHT_TITLE + artist_sim * WEIGHT_ARTIST) / (WEIGHT_TITLE + WEIGHT_ARTIST);
    (score >= MIN_ALBUM_SCORE).then_some(score)
}

#[cfg(test)]
pub fn cover_matches(track_artist: &str, track_title: &str, cand_artist: &str, cand_title: &str) -> bool {
    let q = TrackQuery { artist: track_artist, title: track_title, album: None, duration_s: None };
    score_track_candidate(&q, cand_artist, cand_title, None, None).is_some()
}

pub fn search_query(artist: &str, title: &str) -> Option<String> {
    let primary_artist = clean(artist)
        .split([',', ';'])
        .next()
        .map(normalize_artist)
        .unwrap_or_default();
    let cleaned_title = normalize_title_and_versions(&clean(title)).0;
    let a = if primary_artist.is_empty() { normalize_artist(&clean(artist)) } else { primary_artist };
    let t = if cleaned_title.is_empty() { clean(title) } else { cleaned_title };
    let q = if a.is_empty() { t } else if t.is_empty() { a } else { format!("{a} {t}") };
    let trimmed = q.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(120).collect())
}

pub fn pick_vk_album_cover(resp: &Value, query: &TrackQuery<'_>, allow: &HostAllowlist) -> Option<String> {
    let rows = resp["items"].as_array().or_else(|| resp.as_array())?;
    let mut best: Option<(f64, String)> = None;
    for alb in rows {
        let cand_title = alb["title"].as_str().unwrap_or_default();
        let cand_artist = alb["main_artists"]
            .as_array()
            .map(|arr| arr.iter().filter_map(|a| a["name"].as_str()).collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        let Some(score) = score_vk_album_candidate(query, &cand_artist, cand_title) else {
            continue;
        };
        if let Some(url) = extract_artwork(alb, allow)
            && best.as_ref().is_none_or(|(s, _)| score > *s)
        {
            best = Some((score, url));
        }
    }
    best.map(|(_, url)| url)
}

pub fn pick_itunes_cover(resp: &Value, query: &TrackQuery<'_>, allow: &HostAllowlist) -> Option<String> {
    let rows = resp["results"].as_array()?;
    let mut best: Option<(f64, String)> = None;
    for row in rows {
        let cand_artist = row["artistName"].as_str().unwrap_or_default();
        let cand_title = row["trackName"]
            .as_str()
            .or_else(|| row["collectionName"].as_str())
            .unwrap_or_default();
        let cand_album = row["collectionName"].as_str();
        let cand_dur_s = row["trackTimeMillis"].as_u64().filter(|ms| *ms > 0).map(|ms| (ms + 500) / 1000);
        let Some(score) = score_track_candidate(query, cand_artist, cand_title, cand_album, cand_dur_s) else {
            continue;
        };
        let raw_url = row["artworkUrl100"]
            .as_str()
            .or_else(|| row["artworkUrl60"].as_str())
            .unwrap_or_default();
        let upgraded = raw_url
            .replace("/100x100bb.", "/600x600bb.")
            .replace("/60x60bb.", "/600x600bb.");
        if let Some(valid) = allowed_artwork_url(&upgraded, allow)
            && best.as_ref().is_none_or(|(s, _)| score > *s)
        {
            best = Some((score, valid));
        }
    }
    best.map(|(_, url)| url)
}

pub fn pick_deezer_cover(resp: &Value, query: &TrackQuery<'_>, allow: &HostAllowlist) -> Option<String> {
    let rows = resp["data"].as_array()?;
    let mut best: Option<(f64, String)> = None;
    for row in rows {
        let cand_artist = row["artist"]["name"].as_str().unwrap_or_default();
        let cand_title = row["title"].as_str().unwrap_or_default();
        let cand_album = row["album"]["title"].as_str();
        let cand_dur_s = row["duration"].as_u64().filter(|s| *s > 0);
        let Some(score) = score_track_candidate(query, cand_artist, cand_title, cand_album, cand_dur_s) else {
            continue;
        };
        let url = ["cover_big", "cover_xl", "cover_medium", "cover"]
            .iter()
            .find_map(|key| row["album"][*key].as_str().and_then(|u| allowed_artwork_url(u, allow)));
        if let Some(valid) = url
            && best.as_ref().is_none_or(|(s, _)| score > *s)
        {
            best = Some((score, valid));
        }
    }
    best.map(|(_, url)| url)
}

pub fn itunes_search_call(query: &str, next_state: Value) -> Value {
    let encoded = url_encode_component(query);
    json!({
        "$call": {
            "method": "http.request",
            "on_error": true,
            "params": {
                "host": "itunes.apple.com",
                "path": format!("/search?term={encoded}&entity=song&limit=8&media=music"),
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
                "path": format!("/search?q={encoded}&limit=8"),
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
