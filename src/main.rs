mod catalog;
mod covers;
mod locale;
mod mapping;
mod offline;
mod vk;

use covers::{
    COVER_CACHE_KEY, CoverLookupMode, TrackQuery, cache_key as cover_cache_key, cover_cache_lookup,
    cover_cache_upsert, deezer_search_call, itunes_search_call, pick_deezer_cover, pick_itunes_cover,
    pick_vk_album_cover, search_query,
};
use catalog::{
    MAX_PAGE_ITEMS, MAX_PAGE_SECTIONS, ParsedSection, apply_page_components, assemble_page_tagged,
    build_artist_mix_tiles, build_explore_fallback, build_genre_tiles, build_mood_tiles, find_explore_section_id,
    parse_block_items_page, parse_catalog_sections, vk_mix_hero,
};
use honeyamp_plugin_sdk::search_actions::{Action as SearchAction, Kind as SearchKind, Overrides, Rule as SearchRule};
use honeyamp_plugin_sdk::source::{Layout, Navigation, Page, track_radio};
use honeyamp_plugin_sdk::{Request, Value, export};
use locale::Lang;
use mapping::{
    AlbumOverride, Caps, HostAllowlist, LinkTarget, VkPlaylistId, VkTrackId, artist_item, clean, is_playable_track,
    like_actions, parse_link_or_id, playlist_item, resolve_audio_url, stream_metadata, strip_stream_details,
    track_full_fp_u64, track_item_inner, track_norm_fp_u64, track_plain_fp_u64, url_host, valid_artist_id,
    valid_catalog_cursor, valid_catalog_id, valid_mix_id,
};
use serde_json::json;
use std::collections::HashSet;
use vk::{
    SESSION_COOKIE_KEYS, VkError, api_spec, exchange_token_call, probe_audio_call, replay_api_spec,
    secrets_remove_access_call, secrets_set_call, secrets_status_call, unwrap_exchange_reply, unwrap_http_reply,
    vk_rows,
};

const PAGE_SIZE: u32 = 40;
const MY_TRACKS_FETCH_SIZE: u32 = 100;
const MY_TRACKS_MAX_PAGES: u32 = 1;
const MAX_PLAYLIST_ITEMS: u32 = 100;
const RADIO_FETCH_COUNT: u32 = 18;
const RADIO_MAX_EMIT: usize = 20;
const UID_CACHE_KEY: &str = "vk_uid";
const MY_TRACKS_CACHE_KEY: &str = "my_tracks_v3";
const PL_META_CACHE_KEY: &str = "pl_meta_cache";
const PL_META_CACHE_MAX: usize = 32;
const RESOLVE_DIAG_KEY: &str = "last_resolve_diag";
const CATALOG_DIAG_KEY: &str = "last_catalog_diag";
const EXPLORE_SEC_CACHE_KEY: &str = "explore_sec_id";

type Reply = Result<Value, String>;

#[derive(Default)]
struct MyLibrary {
    keys: HashSet<(i64, u64)>,
    fps: HashSet<u64>,
}

impl MyLibrary {
    /// Parse compact `v3` format (`{"k":"o:i,...","f":"hex,..."}`) using just 2 JSON nodes
    /// to stay well inside honeyamp's byte-scaled Wasm fuel budget.
    fn from_cache_value(value: &Value) -> Option<Self> {
        let keys_str = value["k"].as_str()?;
        let fps_str = value["f"].as_str().unwrap_or_default();
        let mut keys = HashSet::new();
        if !keys_str.is_empty() {
            for pair in keys_str.split(',') {
                if let Some((o, i)) = pair.split_once(':')
                    && let (Ok(owner), Ok(id)) = (o.parse::<i64>(), i.parse::<u64>())
                {
                    keys.insert((owner, id));
                }
            }
        }
        let mut fps = HashSet::new();
        if !fps_str.is_empty() {
            for hex in fps_str.split(',') {
                if let Ok(h) = u64::from_str_radix(hex, 16) {
                    fps.insert(h);
                }
            }
        }
        Some(Self { keys, fps })
    }

    fn to_cache_value(&self) -> Value {
        use std::fmt::Write;
        let mut k = String::with_capacity(self.keys.len() * 18);
        for (idx, (o, i)) in self.keys.iter().enumerate() {
            if idx > 0 {
                k.push(',');
            }
            let _ = write!(&mut k, "{o}:{i}");
        }
        let mut f = String::with_capacity(self.fps.len() * 17);
        for (idx, h) in self.fps.iter().enumerate() {
            if idx > 0 {
                f.push(',');
            }
            let _ = write!(&mut f, "{h:x}");
        }
        json!({"k": k, "f": f})
    }

    fn insert_raw_fields(&mut self, artist: &str, title: &str, duration: u64) {
        if let Some(h) = track_plain_fp_u64(artist, title, duration) {
            self.fps.insert(h);
        }
        if let Some((h, _)) = track_norm_fp_u64(artist, title, duration) {
            self.fps.insert(h);
        }
    }

    fn insert_fingerprints(&mut self, raw: &Value) {
        if let Some(dur) = raw["duration"].as_u64().filter(|n| *n > 0) {
            let artist = raw["artist"].as_str().unwrap_or_default();
            let title = raw["title"].as_str().unwrap_or_default();
            self.insert_raw_fields(artist, title, dur);
        }
        if let Some(h) = track_full_fp_u64(raw) {
            self.fps.insert(h);
        }
    }

    fn extend_from_rows(&mut self, rows: &[Value]) {
        for raw in rows {
            if let (Some(o), Some(i)) = (raw["owner_id"].as_i64(), raw["id"].as_u64()) {
                self.keys.insert((o, i));
            }
            self.insert_fingerprints(raw);
        }
    }

    fn extend_from_owned_rows(&mut self, rows: &[Value], uid: i64) {
        if uid <= 0 {
            return;
        }
        for raw in rows {
            if raw["owner_id"].as_i64() == Some(uid)
                && let Some(i) = raw["id"].as_u64()
            {
                self.keys.insert((uid, i));
                self.insert_fingerprints(raw);
            }
        }
    }

    fn extend_from_compact_exec(&mut self, resp: &Value) -> bool {
        let (Some(owners), Some(ids)) = (resp["o"].as_array(), resp["i"].as_array()) else {
            return false;
        };
        if owners.len() != ids.len() {
            return false;
        }
        let artists = resp["a"].as_array().filter(|a| a.len() == owners.len());
        let titles = resp["t"].as_array().filter(|a| a.len() == owners.len());
        let durs = resp["d"].as_array().filter(|a| a.len() == owners.len());
        self.keys.reserve(owners.len());
        self.fps.reserve(owners.len() * 2);
        for idx in 0..owners.len() {
            if let (Some(o), Some(i)) = (owners[idx].as_i64(), ids[idx].as_u64()) {
                self.keys.insert((o, i));
            }
            if let (Some(a_arr), Some(t_arr), Some(d_arr)) = (artists, titles, durs)
                && let (Some(artist), Some(title), Some(dur)) =
                    (a_arr[idx].as_str(), t_arr[idx].as_str(), d_arr[idx].as_u64())
            {
                self.insert_raw_fields(artist, title, dur);
            }
        }
        true
    }

    fn contains_track(&self, raw: &Value) -> bool {
        if let (Some(o), Some(i)) = (raw["owner_id"].as_i64(), raw["id"].as_u64())
            && self.keys.contains(&(o, i))
        {
            return true;
        }
        if let Some(h) = track_full_fp_u64(raw)
            && self.fps.contains(&h)
        {
            return true;
        }
        let Some(dur) = raw["duration"].as_u64().filter(|n| *n > 0) else {
            return false;
        };
        let artist = raw["artist"].as_str().unwrap_or_default();
        let title = raw["title"].as_str().unwrap_or_default();
        if let Some(h) = track_plain_fp_u64(artist, title, dur)
            && self.fps.contains(&h)
        {
            return true;
        }
        // Probe exact duration first, then ±1s for UGC copies when artist & title are >= 3 chars.
        if let Some((h, allow_fuzz)) = track_norm_fp_u64(artist, title, dur) {
            if self.fps.contains(&h) {
                return true;
            }
            if allow_fuzz {
                for alt in [dur.saturating_sub(1), dur.saturating_add(1)] {
                    if alt > 0
                        && let Some((ah, _)) = track_norm_fp_u64(artist, title, alt)
                        && self.fps.contains(&ah)
                    {
                        return true;
                    }
                }
            }
        }
        false
    }
}

fn handle(request: Request) -> Reply {
    match request.method.as_str() {
        "action.run" => action_run(&request.params),
        "interface.call" => interface_call(&request.params),
        "resume" => resume(&request.params),
        _ => Err("Unsupported VK Music request.".into()),
    }
}

fn default_lang() -> Lang {
    Lang::Ru
}

fn lang_code(lang: Lang) -> &'static str {
    if lang.is_ru() { "ru" } else { "en" }
}

fn lang_from_state(state: &Value) -> Lang {
    Lang::from_locale(state["lang"].as_str())
}

fn action_run(params: &Value) -> Reply {
    let action = params["action"].as_str().ok_or("Missing action.")?;
    let lang = default_lang();
    let kind = match action {
        "check" => "action_check",
        "like" => "action_like",
        "unlike" => "action_unlike",
        _ => return Err("Unknown action.".into()),
    };
    let next = json!({
        "op": "after_status",
        "source_op": kind,
        "selection": params["context"]["selection"],
        "lang": lang_code(lang),
        "sequential": true,
        "grid_tracks": false
    });
    Ok(secrets_status_call(next))
}

fn interface_call(v: &Value) -> Reply {
    let iface = v["interface"].as_str().unwrap_or_default();
    let method = v["method"].as_str().ok_or("Missing method.")?;
    let params = &v["params"];
    if !params.is_object() {
        return Err("Expected params object.".into());
    }
    if (iface, method) == ("honeyamp.offline", "access") {
        let next = json!({
            "op": "after_status",
            "source_op": "offline_access",
            "params": params,
            "sequential": true,
            "grid_tracks": false,
            "lang": lang_code(default_lang())
        });
        return Ok(secrets_status_call(next));
    }
    let op = match (iface, method) {
        ("honeyamp.music-source", "describe") => "describe",
        ("honeyamp.music-source", "browse") => "browse",
        ("honeyamp.music-source", "detail") => "detail",
        ("honeyamp.music-source", "search") => "search",
        ("honeyamp.music-source", "playlist_choices") => "playlist_choices",
        ("honeyamp.music-source", "playlist_edit") => "playlist_edit",
        ("honeyamp.playback", "resolve") => "resolve",
        ("honeyamp.playback", "metadata") => "metadata",
        ("honeyamp.radio", "start") => "radio_start",
        ("honeyamp.radio", "next") => "radio",
        _ => return Err("Unknown interface or method.".into()),
    };
    Ok(json!({
        "$call": {
            "method": "settings.get",
            "params": {},
            "state": {"op": "after_settings", "source_op": op, "params": params}
        }
    }))
}

fn call_vk_with_retry(spec: Value, next_op: &str, mut state: Value, lang: Lang) -> Reply {
    state["op"] = json!(next_op);
    state["lang"] = json!(lang_code(lang));
    state["replay"] = spec.clone();
    state["refreshed"] = json!(false);
    replay_api_spec(&spec, lang, state)
}

/// On `AuthExpired` (HTTP 401 or VK error 5), remove the expired `access` token,
/// re-exchange using saved `cookie_keys` once, store the new token, and replay the request.
fn maybe_refresh(err: VkError, state: &Value, lang: Lang) -> Reply {
    if err == VkError::AuthExpired && state["refreshed"] != true && state["replay"].is_object() {
        let mut after_save = state.clone();
        after_save["refreshed"] = json!(true);
        let remove_state = json!({
            "op": "after_remove_access",
            "next": after_save,
            "cookie_keys": state["cookie_keys"],
            "lang": lang_code(lang)
        });
        return Ok(secrets_remove_access_call(remove_state));
    }
    Err(err.message(lang))
}

fn extract_cookie_keys(keys_val: &Value) -> Vec<String> {
    keys_val
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|k| SESSION_COOKIE_KEYS.contains(k))
        .map(str::to_owned)
        .collect()
}

fn cookie_keys_from_state(state: &Value) -> Vec<String> {
    extract_cookie_keys(&state["cookie_keys"])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlaybackMode {
    Sequential,
    Auto,
    Seekable,
}

impl PlaybackMode {
    fn from_setting(val: &Value) -> Self {
        match val.as_str() {
            Some("auto") => Self::Auto,
            Some("seekable") => Self::Seekable,
            _ => Self::Sequential,
        }
    }

    fn from_state(state: &Value) -> Self {
        match &state["sequential"] {
            Value::String(s) if s == "auto" => Self::Auto,
            Value::Bool(false) => Self::Seekable,
            _ => Self::Sequential,
        }
    }

    fn to_state_value(self) -> Value {
        match self {
            Self::Sequential => json!(true),
            Self::Auto => json!("auto"),
            Self::Seekable => json!(false),
        }
    }

    fn is_track_sequential(self, raw: &Value) -> bool {
        match self {
            Self::Sequential => true,
            Self::Seekable => false,
            Self::Auto => !mapping::is_likely_seekable_track(raw),
        }
    }
}

fn playback_mode(state: &Value) -> PlaybackMode {
    PlaybackMode::from_state(state)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrackLayout {
    Rows,
    Columns,
    Grid,
}

impl TrackLayout {
    fn from_setting(val: &Value) -> Self {
        match val.as_str() {
            Some("grid") => Self::Grid,
            Some("columns") => Self::Columns,
            _ => Self::Rows,
        }
    }

    fn from_value(val: &Value) -> Self {
        match val {
            Value::Bool(true) => Self::Grid,
            Value::String(s) if s == "columns" => Self::Columns,
            _ => Self::Rows,
        }
    }

    fn to_state_value(self) -> Value {
        match self {
            Self::Rows => json!(false),
            Self::Columns => json!("columns"),
            Self::Grid => json!(true),
        }
    }
}

fn apply_track_layout(reply: &mut Value, layout: TrackLayout, caps: Caps, allow_columns: bool) {
    match layout {
        TrackLayout::Grid => reply["layout"] = json!("grid"),
        TrackLayout::Columns if allow_columns && caps.track_columns => {
            reply["track_columns"] = json!(true);
        }
        _ => (),
    }
}

fn grid_tracks(state: &Value) -> TrackLayout {
    TrackLayout::from_value(&state["grid_tracks"])
}

fn track_item_mode(
    track: &Value,
    caps: Caps,
    allow: &HostAllowlist,
    liked: Option<bool>,
    position: Option<u16>,
    album_override: Option<AlbumOverride<'_>>,
    mode: PlaybackMode,
) -> Option<Value> {
    // With `honeyamp.playback: "1.2.0"`, always include `queue_metadata` so clicking a track
    // in a playlist or My Music queues immediately without resolving all 40 tracks up front.
    let sequential = mode.is_track_sequential(track);
    let mut item = track_item_inner(track, caps, allow, liked, position, album_override, sequential, true)?;
    if mode == PlaybackMode::Auto
        && item["play"] == true
        && let Some(tid) = mapping::track_id_from_value(track)
    {
        item["id"] = json!(tid.to_radio_item_id(sequential));
    }
    Some(item)
}

fn resume(v: &Value) -> Reply {
    let state = &v["state"];
    let op = state["op"].as_str().unwrap_or_default();
    let lang = lang_from_state(state);

    // Handle host-level errors on calls that don't parse them via `unwrap_*_reply`.
    if let Some(err) = v.get("error").filter(|e| e.is_object())
        && matches!(op, "after_status" | "after_remove_access" | "after_set_access")
    {
        let vk_err = VkError::from_host_error(err);
        if offline::is_offline_state(state)
            && matches!(vk_err, VkError::NotSignedIn | VkError::AuthExpired | VkError::AccessDenied)
        {
            return Ok(offline::save_diag_and_reply(
                format!("deny:host:{}", diag_err_code(&vk_err)),
                offline::signed_out(),
                lang,
            ));
        }
        return Err(vk_err.message(lang));
    }

    match op {
        "emit_reply" => Ok(state["reply"].clone()),
        "emit_err" => Err(state["error"].as_str().unwrap_or("Error.").to_owned()),
        "after_resolve_diag" => {
            let spec = &state["replay_spec"];
            let mut next = state["next"].clone();
            next["op"] = json!("resolve_done");
            next["lang"] = json!(lang_code(lang));
            next["replay"] = spec.clone();
            next["refreshed"] = json!(false);
            replay_api_spec(spec, lang, next)
        }
        "check_diag" => {
            let base = state["message"].as_str().unwrap_or_default();
            let extra = state["extra"].as_str().unwrap_or_default();
            let diag = if v["error"].is_null() { v["result"]["value"].as_str() } else { None };
            // Put [diag: ...] right after the short account header so it never gets
            // clipped by honeyamp's 180-character action toast limit.
            let msg = match diag.filter(|s| !s.is_empty()) {
                Some(d) if extra.is_empty() => format!("{base} [diag: {d}]"),
                Some(d) => format!("{base} [diag: {d}] {extra}"),
                None if extra.is_empty() => base.to_owned(),
                None => format!("{base} {extra}"),
            };
            Ok(json!({
                "$call": {
                    "method": "storage.get",
                    "on_error": true,
                    "params": {"area": "cache", "key": CATALOG_DIAG_KEY},
                    "state": {"op": "check_cat_diag", "message": msg, "lang": lang_code(lang)}
                }
            }))
        }
        "check_cat_diag" => {
            let base = state["message"].as_str().unwrap_or_default();
            let cat = if v["error"].is_null() { v["result"]["value"].as_str() } else { None };
            let msg = match cat.filter(|s| !s.is_empty()) {
                Some(c) => format!("{base}\n[cat: {c}]"),
                None => base.to_owned(),
            };
            Ok(json!({
                "$call": {
                    "method": "storage.get",
                    "on_error": true,
                    "params": {"area": "cache", "key": offline::OFFLINE_DIAG_KEY},
                    "state": {"op": "check_off_diag", "message": msg, "lang": lang_code(lang)}
                }
            }))
        }
        "check_off_diag" => {
            let base = state["message"].as_str().unwrap_or_default();
            let off = if v["error"].is_null() { v["result"]["value"].as_str() } else { None };
            let msg = match off.filter(|s| !s.is_empty()) {
                Some(o) => format!("{base}\n[off: {o}]"),
                None => base.to_owned(),
            };
            Ok(json!({"message": msg}))
        }
        "after_settings" => after_settings(&state["source_op"], &state["params"], &v["result"]),
        "after_status" => after_status(state, v, lang),
        "after_remove_access" => {
            let cookies = cookie_keys_from_state(state);
            if cookies.is_empty() {
                return Err(VkError::NotSignedIn.message(lang));
            }
            let ex_state = json!({
                "op": "after_exchange",
                "next": state["next"],
                "cookie_keys": cookies,
                "lang": lang_code(lang)
            });
            Ok(exchange_token_call(&cookies, ex_state))
        }
        "after_exchange" => {
            let (token, uid) = match unwrap_exchange_reply(v) {
                Ok(pair) => pair,
                Err(e) => {
                    if offline::is_offline_state(state)
                        && matches!(
                            e,
                            VkError::NotSignedIn
                                | VkError::AuthExpired
                                | VkError::AccessDenied
                                | VkError::NetworkStatus(401 | 403 | 404 | 410)
                        )
                    {
                        return Ok(offline::save_diag_and_reply(
                            format!("deny:exch:{}", diag_err_code(&e)),
                            offline::signed_out(),
                            lang,
                        ));
                    }
                    return Err(e.message(lang));
                }
            };
            let mut next = state["next"].clone();
            if let Some(u) = uid {
                next["uid"] = json!(u);
            }
            let set_state = json!({
                "op": "after_set_access",
                "next": next,
                "is_replay": next["replay"].is_object(),
                "lang": lang_code(lang)
            });
            Ok(secrets_set_call(&token, set_state))
        }
        "after_set_access" => {
            let next = state["next"].clone();
            let is_replay = state["is_replay"] == true;
            if !is_replay && let Some(uid) = next["uid"].as_i64() {
                return Ok(json!({
                    "$call": {
                        "method": "storage.set",
                        "on_error": true,
                        "params": {"area": "cache", "key": UID_CACHE_KEY, "value": uid},
                        "state": {"op": "after_auth_ready", "next": next, "lang": lang_code(lang)}
                    }
                }));
            }
            if is_replay {
                replay_api_spec(&next["replay"], lang, next.clone())
            } else {
                after_auth_ready(&next, lang)
            }
        }
        "after_auth_ready" => after_auth_ready(&state["next"], lang),
        "after_uid" => after_uid(state, v),
        "after_uid_user" => {
            let resp = match unwrap_http_reply(v) {
                Ok(data) => data,
                Err(e) => return maybe_refresh(e, state, lang),
            };
            let uid = resp
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(|u| u["id"].as_i64())
                .filter(|n| *n > 0)
                .ok_or_else(|| VkError::InvalidResponse.message(lang))?;
            let mut next = state.clone();
            next["uid"] = json!(uid);
            Ok(json!({
                "$call": {
                    "method": "storage.set",
                    "on_error": true,
                    "params": {"area": "cache", "key": UID_CACHE_KEY, "value": uid},
                    "state": {"op": "after_uid_saved", "next": next, "lang": lang_code(lang)}
                }
            }))
        }
        "after_uid_saved" => dispatch_with_uid(&state["next"]),
        "after_my_tracks_cache" => after_my_tracks_cache(state, v, lang),
        "after_my_tracks_exec" => after_my_tracks_exec(state, v, lang),
        "after_my_tracks_page" => after_my_tracks_page(state, v, lang),
        "after_my_tracks_saved" => dispatch_after_cache(&state["next"]),
        "check_user" => {
            let resp = match unwrap_http_reply(v) {
                Ok(data) => data,
                Err(e) => return maybe_refresh(e, state, lang),
            };
            let user = resp
                .as_array()
                .and_then(|arr| arr.first())
                .ok_or_else(|| VkError::InvalidResponse.message(lang))?;
            let uid = user["id"].as_i64().filter(|n| *n > 0).ok_or_else(|| VkError::InvalidResponse.message(lang))?;
            let name = format!(
                "{} {}",
                user["first_name"].as_str().unwrap_or_default().trim(),
                user["last_name"].as_str().unwrap_or_default().trim()
            )
            .trim()
            .to_owned();
            let sub_state = json!({
                "op": "check_sub", "uid": uid, "name": name,
                "cookie_keys": state["cookie_keys"], "lang": lang_code(lang)
            });
            call_vk_with_retry(api_spec("combo.getLastMusicSubscription", vec![]), "check_sub", sub_state, lang)
        }
        "check_sub" => {
            let uid = state["uid"].as_i64().unwrap_or(0);
            let name = state["name"].as_str().unwrap_or_default();
            let sub = unwrap_http_reply(v).ok().and_then(|r| {
                r["is_active"]
                    .as_bool()
                    .or_else(|| r["active"].as_bool())
                    .or_else(|| r["status"].as_str().map(|s| s == "active" || s == "trial"))
            });
            let sub_text = match sub {
                Some(true) => lang.text("подписка", "sub ok"),
                Some(false) => lang.text("без подп.", "no sub"),
                None => lang.text("подп. ?", "sub ?"),
            };
            let msg = if lang.is_ru() {
                format!("ВК: {name} ({uid}), {sub_text}.")
            } else {
                format!("VK: {name} ({uid}), {sub_text}.")
            };
            Ok(json!({
                "$call": {
                    "method": "storage.set",
                    "on_error": true,
                    "params": {"area": "cache", "key": UID_CACHE_KEY, "value": uid},
                    "state": {
                        "op": "check_sub_saved",
                        "message": msg,
                        "uid": uid,
                        "cookie_keys": state["cookie_keys"],
                        "lang": lang_code(lang)
                    }
                }
            }))
        }
        "check_sub_saved" => {
            let uid = state["uid"].as_i64().unwrap_or(0);
            let spec = if uid > 0 {
                let code = format!(
                    "return {{\"c\":API.catalog.getAudio({{\"owner_id\":{uid},\"need_blocks\":1,\"extended\":1}}),\"p\":API.audio.getPlaylists({{\"owner_id\":{uid},\"count\":1}}).count}};"
                );
                api_spec("execute", vec![("code".into(), code)])
            } else {
                api_spec("execute", vec![("code".into(), "return {\"p\":0};".into())])
            };
            let next = json!({
                "message": state["message"],
                "uid": uid,
                "cookie_keys": state["cookie_keys"]
            });
            call_vk_with_retry(spec, "check_cat_probe", next, lang)
        }
        "check_cat_probe" => {
            let (exec_tag, probe) = match unwrap_http_reply(v) {
                Ok(resp) => {
                    let pl_cnt = resp["p"]
                        .as_u64()
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "?".to_owned());
                    let probe = if resp["c"].is_object() {
                        let caps = Caps::from_params(&json!({"locale": lang_code(lang), "links": true}));
                        let (_, summary) = parse_catalog_sections(
                            &resp["c"],
                            false,
                            caps,
                            HostAllowlist::global(),
                            state["uid"].as_i64().unwrap_or(0),
                            None,
                            PlaybackMode::Sequential,
                        );
                        summary.to_diag_string("probe")
                    } else {
                        "probe=skip".to_owned()
                    };
                    (format!("ok:p={pl_cnt}"), probe)
                }
                Err(e) => (format!("err:{}", diag_err_code(&e)), "probe=skip".to_owned()),
            };
            let base = state["message"].as_str().unwrap_or_default();
            let extra = format!("[exec: {exec_tag}] [probe: {probe}]");
            Ok(json!({
                "$call": {
                    "method": "storage.get",
                    "on_error": true,
                    "params": {"area": "cache", "key": RESOLVE_DIAG_KEY},
                    "state": {"op": "check_diag", "message": base, "extra": extra, "lang": lang_code(lang)}
                }
            }))
        }
        "like_pl_uid" => {
            let add = state["add"] == true;
            let owner_id = state["owner_id"].as_i64().unwrap_or(0);
            let my_uid = if v["error"].is_null() { v["result"]["value"].as_i64() } else { None };
            if my_uid == Some(owner_id) {
                let msg = if add {
                    lang.text("Этот плейлист уже принадлежит вам.", "This playlist already belongs to you.")
                } else {
                    lang.text(
                        "Нельзя убрать собственный плейлист этой кнопкой — это удалит его в ВК.",
                        "Cannot remove your own playlist with this button — that would delete it on VK.",
                    )
                };
                return Err(msg.into());
            }
            let pid = state["playlist_id"].as_i64().unwrap_or(0);
            if pid < 0 {
                return Err(lang
                    .text(
                        "Этот алгоритмический плейлист нельзя добавить или удалить вручную.",
                        "This algorithmic playlist cannot be added or removed manually.",
                    )
                    .into());
            }
            let mut params = vec![("owner_id".into(), owner_id.to_string()), ("playlist_id".into(), pid.to_string())];
            if let Some(key) = state["access_key"].as_str() {
                params.push(("access_key".into(), key.to_owned()));
            }
            let method = if add { "audio.followPlaylist" } else { "audio.deletePlaylist" };
            let next_state = json!({
                "add": add,
                "update": state["update"] == true,
                "invalidate_tracks": false,
                "cookie_keys": state["cookie_keys"]
            });
            call_vk_with_retry(api_spec(method, params), "like_done", next_state, lang)
        }
        "like_done" => {
            if let Err(e) = unwrap_http_reply(v) {
                return maybe_refresh(e, state, lang);
            }
            let add = state["add"] == true;
            let message = if add {
                lang.text("Добавлено в мою музыку.", "Added to My Music.")
            } else {
                lang.text("Удалено из моей музыки.", "Removed from My Music.")
            };
            let mut reply = json!({"message": message});
            if state["update"] == true {
                reply["item_state"] = json!({"liked": add, "actions": like_actions(add)});
            }
            if state["invalidate_tracks"] == true {
                return Ok(json!({
                    "$call": {
                        "method": "storage.remove",
                        "on_error": true,
                        "params": {"area": "cache", "key": MY_TRACKS_CACHE_KEY},
                        "state": {"op": "emit_reply", "reply": reply}
                    }
                }));
            }
            Ok(reply)
        }
        "home_catalog" => resume_home_catalog(state, v, lang),
        "home_catalog_playlists" => resume_home_catalog_playlists(state, v, lang),
        "home_playlists" => resume_home_playlists(state, v, lang),
        "home_albums" => resume_home_albums(state, v, lang),
        "home_tracks" => resume_home_tracks(state, v, lang),
        "home_similar" => resume_home_similar(state, v, lang),
        "explore_sec_cache" => resume_explore_sec_cache(state, v, lang),
        "explore_sec_discover" => resume_explore_sec_discover(state, v, lang),
        "explore_catalog" => resume_explore_catalog(state, v, lang),
        "explore_fallback" => resume_explore_fallback(state, v, lang),
        "catalog_block" => resume_catalog_block(state, v, lang),
        "mood_tracks_done" => resume_mood_tracks(state, v, lang),
        "mood_tracks_fallback" => resume_mood_tracks_fallback(state, v, lang),
        "library_tracks_exec" => resume_library_tracks_exec(state, v, lang),
        "tracks_page" => resume_tracks_page(state, v, lang),
        "playlists_page" => resume_playlists_page(state, v, lang),
        "recs_page" => resume_recs_page(state, v, lang),
        "pl_tracks" => resume_pl_tracks(state, v, lang),
        "pl_meta" => resume_pl_meta(state, v, lang),
        "pl_meta_cache_read" => resume_pl_meta_cache_read(state, v, lang),
        "pl_meta_save_read" => resume_pl_meta_save_read(state, v, lang),
        "pl_meta_save_done" => Ok(state["reply"].clone()),
        "artist_exec_done" => resume_artist_exec(state, v, lang),
        "artist_info" => resume_artist_info(state, v, lang),
        "artist_top_tracks" => resume_artist_top_tracks(state, v, lang),
        "artist_top_albums" => resume_artist_top_albums(state, v, lang),
        "track_info" => resume_track_info(state, v, lang),
        "track_similar" => resume_track_similar(state, v, lang),
        "coll_shelf_done" => resume_coll_shelf(state, v, lang),
        "playlist_choices_done" => resume_playlist_choices(state, v, lang),
        "playlist_edit_verify" => resume_playlist_edit_verify(state, v, lang),
        "playlist_edit_done" => resume_playlist_edit_done(state, v, lang),
        "mixed_exec_done" => resume_mixed_exec(state, v, lang),
        "mixed_tracks" => resume_mixed_step(state, v, lang, "track"),
        "mixed_albums" => resume_mixed_step(state, v, lang, "album"),
        "mixed_artists" => resume_mixed_step(state, v, lang, "artist"),
        "mixed_playlists" => resume_mixed_step(state, v, lang, "playlist"),
        "search_kind_exec_done" => resume_search_kind_exec(state, v, lang),
        "search_kind_done" => resume_search_kind(state, v, lang),
        "metadata_done" => resume_metadata(state, v, lang),
        "resolve_cover_cache" => resume_resolve_cover_cache(state, v, lang),
        "resolve_cover_vk" => resume_resolve_cover_vk(state, v, lang),
        "resolve_cover_itunes" => resume_resolve_cover_itunes(state, v, lang),
        "resolve_cover_deezer" => resume_resolve_cover_deezer(state, v, lang),
        "resolve_cover_save_read" => resume_resolve_cover_save_read(state, v, lang),
        "resolve_cover_save_done" => finish_resolve_with_cover(state, lang),
        "resolve_done" => resume_resolve(state, v, lang),
        "resolve_probed" => resume_resolve_probed(state, v, lang),
        "radio_done" => resume_radio(state, v, lang),
        "radio_start_done" => resume_radio_start(state, v, lang),
        "radio_mix_done" => resume_radio_mix(state, v, lang),
        "radio_mix_fallback" => resume_radio_mix_fallback(state, v, lang),
        "radio_fallback_nouid" => resume_radio_nouid(state, v, lang),
        "radio_fallback_mine" => resume_radio_mine(state, v, lang),
        "radio_fallback_seed" => resume_radio_seed(state, v, lang),
        "offline_access_done" => offline::resume(state, v, lang),
        "offline_access_user" => offline::resume_user(state, v, lang),
        "offline_access_time" => offline::resume_time(state, v, lang),
        "after_cat_diag_reply" => Ok(state["reply"].clone()),
        "after_cat_diag_home_fallback" => start_home_classic_fallback(state, lang),
        "after_cat_diag_explore_fallback" => start_explore_classic_fallback(state, lang),
        _ => Err("Unknown continuation.".into()),
    }
}

fn after_settings(source_op: &Value, params: &Value, settings: &Value) -> Reply {
    let caps = Caps::from_params(params);
    let op = source_op.as_str().unwrap_or_default();
    if op == "describe" {
        return Ok(describe(params, settings));
    }
    let mode = PlaybackMode::from_setting(&settings["playback-mode"]);
    let grid = TrackLayout::from_setting(&settings["playlist-layout"]);
    let cover_lookup = CoverLookupMode::from_setting(&settings["cover-lookup"]);
    let next = json!({
        "op": "after_status",
        "source_op": op,
        "params": params,
        "sequential": mode.to_state_value(),
        "grid_tracks": grid.to_state_value(),
        "cover_lookup": cover_lookup.as_str(),
        "lang": lang_code(caps.lang)
    });
    Ok(secrets_status_call(next))
}

fn after_status(state: &Value, v: &Value, lang: Lang) -> Reply {
    let result = &v["result"];
    if result["signed_in"] != true {
        if offline::is_offline_state(state) {
            return Ok(offline::save_diag_and_reply("deny:unsigned".into(), offline::signed_out(), lang));
        }
        return Err(VkError::NotSignedIn.message(lang));
    }
    let keys = &result["keys"];
    let cookie_keys = extract_cookie_keys(keys);
    let mut next = state.clone();
    next["cookie_keys"] = json!(cookie_keys);
    let has_access = keys.as_array().is_some_and(|arr| arr.iter().any(|k| k == "access"));
    if has_access {
        return after_auth_ready(&next, lang);
    }
    if cookie_keys.is_empty() {
        if offline::is_offline_state(state) {
            return Ok(offline::save_diag_and_reply("deny:no_cookies".into(), offline::signed_out(), lang));
        }
        return Err(VkError::NotSignedIn.message(lang));
    }
    let ex_state = json!({
        "op": "after_exchange",
        "next": next,
        "cookie_keys": cookie_keys,
        "lang": lang_code(lang)
    });
    Ok(exchange_token_call(&cookie_keys, ex_state))
}

fn after_auth_ready(state: &Value, lang: Lang) -> Reply {
    let op = state["source_op"].as_str().unwrap_or_default();
    let cookie_keys = state["cookie_keys"].clone();
    match op {
        "action_check" => call_vk_with_retry(
            api_spec("users.get", vec![]),
            "check_user",
            json!({"cookie_keys": cookie_keys}),
            lang,
        ),
        "action_like" | "action_unlike" => {
            start_like(&state["selection"], op == "action_like", cookie_keys, lang)
        }
        "metadata" => start_metadata(&state["params"], playback_mode(state), cookie_keys),
        "resolve" => start_resolve_with_cover(
            &state["params"],
            playback_mode(state),
            cookie_keys,
            CoverLookupMode::from_state(&state["cover_lookup"]),
        ),
        "radio" => start_radio(&state["params"], playback_mode(state), cookie_keys),
        "radio_start" => start_radio_track(&state["params"], playback_mode(state), cookie_keys),
        "offline_access" => offline::request(&state["params"], cookie_keys, lang),
        "browse" | "detail" | "search" | "playlist_choices" | "playlist_edit" => {
            if let Some(uid) = state["uid"].as_i64().filter(|n| *n > 0) {
                let mut next = state.clone();
                next["uid"] = json!(uid);
                return dispatch_with_uid(&next);
            }
            let mut next = state.clone();
            next["op"] = json!("after_uid");
            Ok(json!({
                "$call": {
                    "method": "storage.get",
                    "on_error": true,
                    "params": {"area": "cache", "key": UID_CACHE_KEY},
                    "state": next
                }
            }))
        }
        _ => Err("Unknown operation.".into()),
    }
}

fn start_like(selection: &Value, add: bool, cookie_keys: Value, lang: Lang) -> Reply {
    let id_str = selection["id"].as_str().ok_or("Invalid selection.")?;
    let update = selection["actions"].is_array();
    if let Some(track) = VkTrackId::parse_item_id(id_str) {
        let mut params = vec![
            ("owner_id".into(), track.owner_id.to_string()),
            ("audio_id".into(), track.id.to_string()),
        ];
        if let Some(key) = track.access_key {
            params.push(("access_key".into(), key));
        }
        let method = if add { "audio.add" } else { "audio.delete" };
        let state = json!({
            "add": add,
            "update": update,
            "invalidate_tracks": true,
            "cookie_keys": cookie_keys
        });
        return call_vk_with_retry(api_spec(method, params), "like_done", state, lang);
    }
    if let Some(pl) = VkPlaylistId::parse_item_id(id_str) {
        let state = json!({
            "op": "like_pl_uid",
            "lang": lang_code(lang),
            "add": add,
            "update": update,
            "owner_id": pl.owner_id,
            "playlist_id": pl.id,
            "access_key": pl.access_key,
            "cookie_keys": cookie_keys
        });
        return Ok(json!({
            "$call": {
                "method": "storage.get",
                "on_error": true,
                "params": {"area": "cache", "key": UID_CACHE_KEY},
                "state": state
            }
        }));
    }
    Err(lang
        .text(
            "Это действие доступно только для треков, альбомов и плейлистов.",
            "This action supports tracks, albums, and playlists only.",
        )
        .into())
}

fn after_uid(state: &Value, v: &Value) -> Reply {
    let lang = lang_from_state(state);
    if v["error"].is_null()
        && let Some(uid) = v["result"]["value"].as_i64().filter(|n| *n > 0)
    {
        let mut next = state.clone();
        next["uid"] = json!(uid);
        return dispatch_with_uid(&next);
    }
    let next = state.clone();
    call_vk_with_retry(api_spec("users.get", vec![]), "after_uid_user", next, lang)
}

fn dispatch_with_uid(state: &Value) -> Reply {
    let source_op = state["source_op"].as_str().unwrap_or_default();
    let params = &state["params"];
    let id = params["id"].as_str().unwrap_or_default();
    let skip_cache = (source_op == "detail"
        && (matches!(id, "list:genres" | "list:moods") || id.starts_with("genre:")))
        || (source_op == "detail" && id.starts_with("records:"));
    let needs_cache = !skip_cache
        && (matches!(source_op, "detail" | "search")
            || (source_op == "browse" && matches!(params["tab"].as_str(), Some("explore" | "home"))));
    if needs_cache {
        let mut next = state.clone();
        next["op"] = json!("after_my_tracks_cache");
        return Ok(json!({
            "$call": {
                "method": "storage.get",
                "on_error": true,
                "params": {"area": "cache", "key": MY_TRACKS_CACHE_KEY},
                "state": next
            }
        }));
    }
    dispatch_after_cache(state)
}

fn after_my_tracks_cache(state: &Value, v: &Value, lang: Lang) -> Reply {
    if v["error"].is_null() && v["result"]["value"]["k"].is_string() {
        let mut next = state.clone();
        next["my_lib"] = v["result"]["value"].clone();
        return dispatch_after_cache(&next);
    }
    // Cache miss: fetch up to 1500 slim tracks in ONE `execute` call using VKScript `@.` slice projection
    // (no loops, ~90 KiB payload, zero URLs/tokens) so hearts light up on the very first load of Home,
    // Explore, Friend picks, Moods, Artist mixes, Similar, and Recs. Falls back to `audio.get(count=100)`.
    let uid = state["uid"].as_i64().unwrap_or(0);
    if uid <= 0 {
        return dispatch_after_cache(state);
    }
    let code = format!(
        "var r=API.audio.get({{\"owner_id\":{uid},\"offset\":0,\"count\":500}});var x=r.items;var o=x@.owner_id;var i=x@.id;var a=x@.artist;var t=x@.title;var d=x@.duration;if(r.count>500){{var r2=API.audio.get({{\"owner_id\":{uid},\"offset\":500,\"count\":500}});var y=r2.items;o=o+y@.owner_id;i=i+y@.id;a=a+y@.artist;t=t+y@.title;d=d+y@.duration;}}if(r.count>1000){{var r3=API.audio.get({{\"owner_id\":{uid},\"offset\":1000,\"count\":500}});var z=r3.items;o=o+z@.owner_id;i=i+z@.id;a=a+z@.artist;t=t+z@.title;d=d+z@.duration;}}return {{\"c\":r.count,\"o\":o,\"i\":i,\"a\":a,\"t\":t,\"d\":d}};"
    );
    let fetch_state = json!({
        "next": state,
        "uid": uid,
        "cookie_keys": state["cookie_keys"]
    });
    call_vk_with_retry(api_spec("execute", vec![("code".into(), code)]), "after_my_tracks_exec", fetch_state, lang)
}

fn after_my_tracks_exec(state: &Value, v: &Value, lang: Lang) -> Reply {
    let mut next = state["next"].clone();
    if let Ok(resp) = unwrap_http_reply(v) {
        let mut lib = MyLibrary::default();
        if lib.extend_from_compact_exec(&resp) {
            let val = lib.to_cache_value();
            next["my_lib"] = val.clone();
            return Ok(json!({
                "$call": {
                    "method": "storage.set",
                    "on_error": true,
                    "params": {"area": "cache", "key": MY_TRACKS_CACHE_KEY, "value": val},
                    "state": {"op": "after_my_tracks_saved", "next": next, "lang": lang_code(lang)}
                }
            }));
        }
    }
    let uid = state["uid"].as_i64().unwrap_or(0);
    if uid <= 0 {
        return dispatch_after_cache(&next);
    }
    let spec = api_spec(
        "audio.get",
        vec![
            ("owner_id".into(), uid.to_string()),
            ("offset".into(), "0".into()),
            ("count".into(), MY_TRACKS_FETCH_SIZE.to_string()),
        ],
    );
    let fetch_state = json!({
        "next": next,
        "uid": uid,
        "fetch_page": 0,
        "max_pages": MY_TRACKS_MAX_PAGES,
        "acc": {"k": "", "f": ""},
        "cookie_keys": state["cookie_keys"]
    });
    call_vk_with_retry(spec, "after_my_tracks_page", fetch_state, lang)
}

fn after_my_tracks_page(state: &Value, v: &Value, lang: Lang) -> Reply {
    let mut next = state["next"].clone();
    let Ok(resp) = unwrap_http_reply(v) else {
        // Never fail playlist loading if the optional liked-membership lookup errors.
        return dispatch_after_cache(&next);
    };
    let mut lib = MyLibrary::from_cache_value(&state["acc"]).unwrap_or_default();
    let rows = vk_rows(&resp);
    lib.extend_from_rows(rows);
    let total = resp["count"].as_u64().unwrap_or(0);
    let page = state["fetch_page"].as_u64().unwrap_or(0) as u32;
    let max_pages = state["max_pages"].as_u64().unwrap_or(1) as u32;
    let fetched = page.saturating_add(1).saturating_mul(MY_TRACKS_FETCH_SIZE);
    if !rows.is_empty() && u64::from(fetched) < total && page + 1 < max_pages {
        let uid = state["uid"].as_i64().unwrap_or(0);
        let spec = api_spec(
            "audio.get",
            vec![
                ("owner_id".into(), uid.to_string()),
                ("offset".into(), fetched.to_string()),
                ("count".into(), MY_TRACKS_FETCH_SIZE.to_string()),
            ],
        );
        let next_fetch = json!({
            "next": next,
            "uid": uid,
            "fetch_page": page + 1,
            "max_pages": max_pages,
            "acc": lib.to_cache_value(),
            "cookie_keys": state["cookie_keys"]
        });
        return call_vk_with_retry(spec, "after_my_tracks_page", next_fetch, lang);
    }
    let val = lib.to_cache_value();
    next["my_lib"] = val.clone();
    Ok(json!({
        "$call": {
            "method": "storage.set",
            "on_error": true,
            "params": {"area": "cache", "key": MY_TRACKS_CACHE_KEY, "value": val},
            "state": {"op": "after_my_tracks_saved", "next": next, "lang": lang_code(lang)}
        }
    }))
}

fn parse_cursor(cursor: &Value) -> Result<u32, String> {
    match cursor {
        Value::Null => Ok(0),
        Value::String(s) if !s.is_empty() && s.len() <= 9 && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse::<u32>().map_err(|_| "Invalid cursor.".into())
        }
        _ => Err("Invalid cursor.".into()),
    }
}

fn lib_from_state(state: &Value) -> Option<MyLibrary> {
    MyLibrary::from_cache_value(&state["my_lib"])
}

fn membership(raw: &Value, my_lib: Option<&MyLibrary>) -> Option<bool> {
    Some(my_lib?.contains_track(raw))
}

fn dispatch_after_cache(state: &Value) -> Reply {
    let source_op = state["source_op"].as_str().unwrap_or_default();
    let params = &state["params"];
    let caps = Caps::from_params(params);
    let uid = state["uid"].as_i64().ok_or("Missing user ID.")?;
    let mode = playback_mode(state);
    let grid = grid_tracks(state);
    let my_lib = state["my_lib"].clone();
    let cookies = state["cookie_keys"].clone();

    if source_op == "detail" {
        let id = params["id"].as_str().ok_or("Missing item ID.")?;
        if let Some(block_id) = id.strip_prefix("cat:") {
            let cursor = match &params["cursor"] {
                Value::Null => None,
                Value::String(s) if valid_catalog_cursor(s) => Some(s.as_str()),
                _ => return Err("Invalid cursor.".into()),
            };
            return start_catalog_block(block_id, cursor, uid, caps, mode, grid, my_lib, cookies);
        }
        let page = parse_cursor(&params["cursor"])?;
        return start_detail(id, uid, page, caps, mode, grid, my_lib, cookies);
    }
    let page = parse_cursor(&params["cursor"])?;
    match source_op {
        "browse" => start_browse(params["tab"].as_str().unwrap_or("home"), uid, page, caps, mode, grid, my_lib, cookies),
        "search" => start_search(params["query"].as_str().unwrap_or_default().trim(), uid, page, caps, mode, grid, my_lib, cookies),
        "playlist_choices" => start_playlist_choices(params, uid, caps.lang, cookies),
        "playlist_edit" => start_playlist_edit(params, uid, caps.lang, cookies),
        _ => Err("Unknown music-source method.".into()),
    }
}

pub fn describe(params: &Value, settings: &Value) -> Value {
    let caps = Caps::from_params(params);
    let mut tabs = vec![
        json!({"id": "home", "title": locale::tab_title("home", caps.lang)}),
        json!({"id": "library-tracks", "title": locale::tab_title("library-tracks", caps.lang)}),
        json!({"id": "library-playlists", "title": locale::tab_title("library-playlists", caps.lang)}),
        json!({"id": "library-albums", "title": locale::tab_title("library-albums", caps.lang)}),
        json!({"id": "explore", "title": locale::tab_title("explore", caps.lang)}),
    ];
    if settings["start"] == "library-tracks" {
        tabs.swap(0, 1);
    }
    let mut descriptor = json!({
        "name": caps.lang.text("ВК Музыка", "VK Music"),
        "icon": "cloud",
        "search": true,
        "tabs": tabs
    });
    Navigation {
        home: Some("home"),
        favorites: Some("library-tracks"),
        playlists: Some("library-playlists"),
        albums: Some("library-albums"),
        discover: Some("explore"),
        collection_query: caps.links.then_some("collection:"),
        release_separator: Some(":"),
        ..Default::default()
    }
    .apply(params, &mut descriptor);
    // Match Yandex Music 0.6.0-beta.26: when the host supports `collection_tracks` + `roles`,
    // split tracks into their own disk-cached index while `collection:shelves` paginates all
    // playlists and saved albums for instant Ctrl+Alt+Space search & cover reuse.
    if caps.collection_tracks && caps.roles && descriptor["collection_query"].is_string() {
        descriptor["roles"]["collection_tracks"] = json!("library-tracks");
        descriptor["collection_query"] = json!("collection:shelves");
    }
    if caps.playlist_add_for_recent {
        descriptor["playlist_add_for_recent"] = json!(true);
    }
    track_radio(params, &mut descriptor);
    let search_rules = Overrides(vec![SearchRule {
        kind: SearchKind::Artist,
        primary: Some(SearchAction::Open),
        secondary: Some(SearchAction::Play),
    }]);
    let _ = search_rules.apply(params, &mut descriptor);
    descriptor
}

pub fn build_home_page(caps: Caps, playlists: Vec<Value>, albums: Vec<Value>, recent_tracks: Vec<Value>) -> Value {
    build_home_fallback_page(caps, playlists, albums, recent_tracks, Vec::new(), None, None)
}

pub fn build_home_fallback_page(
    caps: Caps,
    playlists: Vec<Value>,
    albums: Vec<Value>,
    recent_tracks: Vec<Value>,
    similar_tracks: Vec<Value>,
    similar_title: Option<String>,
    similar_link: Option<String>,
) -> Value {
    let mut sections = vec![ParsedSection {
        title: caps.lang.text("VK Микс", "VK Mix").to_owned(),
        layout: "rows".to_owned(),
        items: vec![vk_mix_hero(caps)],
        link: None,
    }];
    if !playlists.is_empty() {
        sections.push(ParsedSection {
            title: caps.lang.text("Мои плейлисты", "My playlists").to_owned(),
            layout: "grid".to_owned(),
            items: playlists,
            link: Some("tab:library-playlists".to_owned()),
        });
    }
    if !similar_tracks.is_empty() {
        sections.push(ParsedSection {
            title: similar_title.unwrap_or_else(|| caps.lang.text("Похожие треки", "Similar tracks").to_owned()),
            layout: "rows".to_owned(),
            items: similar_tracks,
            link: similar_link,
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
    if !albums.is_empty() {
        sections.push(ParsedSection {
            title: caps.lang.text("Сохранённые альбомы", "Saved albums").to_owned(),
            layout: "grid".to_owned(),
            items: albums,
            link: Some("tab:library-albums".to_owned()),
        });
    }
    if !recent_tracks.is_empty() {
        sections.push(ParsedSection {
            title: caps.lang.text("Недавно добавленные треки", "Recently added tracks").to_owned(),
            layout: "rows".to_owned(),
            items: recent_tracks,
            link: Some("tab:library-tracks".to_owned()),
        });
    }
    assemble_page_tagged(sections, caps, MAX_PAGE_SECTIONS, MAX_PAGE_ITEMS, "home")
}

fn save_cat_diag_then(diag: String, next_op: &str, mut state: Value, lang: Lang) -> Reply {
    state["op"] = json!(next_op);
    state["lang"] = json!(lang_code(lang));
    Ok(json!({
        "$call": {
            "method": "storage.set",
            "on_error": true,
            "params": {"area": "cache", "key": CATALOG_DIAG_KEY, "value": diag},
            "state": state
        }
    }))
}

fn diag_err_code(err: &VkError) -> String {
    match err {
        VkError::NetworkCode(c) => c.clone(),
        VkError::NetworkStatus(s) => format!("http_{s}"),
        VkError::Api(c) => format!("api_{c}"),
        VkError::AuthExpired => "auth".into(),
        VkError::AccessDenied => "denied".into(),
        VkError::RateLimited(_) => "rate".into(),
        VkError::Captcha => "captcha".into(),
        VkError::InvalidResponse => "bad_json".into(),
        VkError::NotFound => "not_found".into(),
        _ => "err".into(),
    }
}

fn apply_detail_chrome(reply: &mut Value, state: &Value, caps: Caps, page: u32) {
    if page != 0 || !caps.links {
        return;
    }
    if let Some(title) = state["detail_heading"].as_str().filter(|s| !s.is_empty()) {
        let mut h = json!({"title": title});
        if let Some(sub) = state["detail_subtitle"].as_str().filter(|s| !s.is_empty()) {
            h["subtitle"] = json!(sub);
        }
        reply["heading"] = h;
    }
}

#[allow(clippy::too_many_arguments)]
fn start_browse(tab: &str, uid: i64, page: u32, caps: Caps, mode: PlaybackMode, grid: TrackLayout, my_lib: Value, cookie_keys: Value) -> Reply {
    let sequential = mode.to_state_value();
    let grid = grid.to_state_value();
    match tab {
        "home" => {
            if page != 0 {
                return Err("Invalid cursor.".into());
            }
            // Probe proved `catalog.getAudio(owner_id, need_blocks=1, extended=1)` returns `s=5,b=25,alg,ed,fr,sim`
            // cleanly under 512 KiB. Inject `VK Микс`, `Мои плейлисты`, and fall back seamlessly on error.
            let spec = api_spec(
                "catalog.getAudio",
                vec![
                    ("owner_id".into(), uid.to_string()),
                    ("need_blocks".into(), "1".into()),
                    ("extended".into(), "1".into()),
                ],
            );
            let st = json!({
                "uid": uid, "caps": caps_json(caps), "sequential": sequential,
                "grid_tracks": grid, "my_lib": my_lib, "cookie_keys": cookie_keys
            });
            call_vk_with_retry(spec, "home_catalog", st, caps.lang)
        }
        "library-tracks" => {
            if page == 0 && caps.queue_ids && mode != PlaybackMode::Auto {
                let code = format!(
                    "var first=API.audio.get({{\"owner_id\":{uid},\"offset\":0,\"count\":{PAGE_SIZE}}});var r=API.audio.get({{\"owner_id\":{uid},\"offset\":0,\"count\":500}});var x=r.items;var o=x@.owner_id;var i=x@.id;var a=x@.artist;var t=x@.title;var d=x@.duration;if(r.count>500){{var r2=API.audio.get({{\"owner_id\":{uid},\"offset\":500,\"count\":500}});var y=r2.items;o=o+y@.owner_id;i=i+y@.id;a=a+y@.artist;t=t+y@.title;d=d+y@.duration;}}if(r.count>1000){{var r3=API.audio.get({{\"owner_id\":{uid},\"offset\":1000,\"count\":500}});var z=r3.items;o=o+z@.owner_id;i=i+z@.id;a=a+z@.artist;t=t+z@.title;d=d+z@.duration;}}return {{\"first\":first,\"c\":r.count,\"o\":o,\"i\":i,\"a\":a,\"t\":t,\"d\":d}};"
                );
                let st = json!({
                    "uid": uid, "page": page, "all_liked": true, "caps": caps_json(caps),
                    "sequential": sequential, "grid_tracks": grid, "cookie_keys": cookie_keys
                });
                return call_vk_with_retry(
                    api_spec("execute", vec![("code".into(), code)]),
                    "library_tracks_exec",
                    st,
                    caps.lang,
                );
            }
            let spec = api_spec(
                "audio.get",
                vec![
                    ("owner_id".into(), uid.to_string()),
                    ("offset".into(), page.saturating_mul(PAGE_SIZE).to_string()),
                    ("count".into(), PAGE_SIZE.to_string()),
                ],
            );
            let st = json!({
                "uid": uid, "page": page, "all_liked": true, "caps": caps_json(caps),
                "sequential": sequential, "grid_tracks": grid, "cookie_keys": cookie_keys
            });
            call_vk_with_retry(spec, "tracks_page", st, caps.lang)
        }
        "library-playlists" | "library-albums" => {
            let is_album = tab == "library-albums";
            let filters = if is_album { "albums" } else { "owned,followed" };
            let spec = api_spec(
                "audio.getPlaylists",
                vec![
                    ("owner_id".into(), uid.to_string()),
                    ("filters".into(), filters.into()),
                    ("offset".into(), page.saturating_mul(PAGE_SIZE).to_string()),
                    ("count".into(), PAGE_SIZE.to_string()),
                ],
            );
            let st = json!({"uid": uid, "page": page, "force_album": is_album, "caps": caps_json(caps), "cookie_keys": cookie_keys});
            call_vk_with_retry(spec, "playlists_page", st, caps.lang)
        }
        "explore" => {
            if page == 0 {
                // Check cached `explore` section ID first, otherwise discover it via `catalog.getAudio`
                // and load `catalog.getSection(section_id=...)` (never passing `url=` which threw host_error).
                let st = json!({
                    "op": "explore_sec_cache",
                    "uid": uid, "caps": caps_json(caps), "sequential": sequential,
                    "grid_tracks": grid, "my_lib": my_lib, "cookie_keys": cookie_keys,
                    "lang": lang_code(caps.lang)
                });
                return Ok(json!({
                    "$call": {
                        "method": "storage.get",
                        "on_error": true,
                        "params": {"area": "cache", "key": EXPLORE_SEC_CACHE_KEY},
                        "state": st
                    }
                }));
            }
            let spec = api_spec(
                "audio.getRecommendations",
                vec![
                    ("user_id".into(), uid.to_string()),
                    ("offset".into(), page.saturating_mul(PAGE_SIZE).to_string()),
                    ("count".into(), PAGE_SIZE.to_string()),
                ],
            );
            let st = json!({
                "uid": uid, "page": page, "caps": caps_json(caps), "sequential": sequential,
                "grid_tracks": grid, "my_lib": my_lib, "cookie_keys": cookie_keys
            });
            call_vk_with_retry(spec, "recs_page", st, caps.lang)
        }
        _ => Err("Unknown tab.".into()),
    }
}

fn resume_home_catalog(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(VkError::AuthExpired) if state["refreshed"] != true => {
            return maybe_refresh(VkError::AuthExpired, state, lang);
        }
        Err(e) => {
            let diag = format!("home=err:{}", diag_err_code(&e));
            return save_cat_diag_then(diag, "after_cat_diag_home_fallback", state.clone(), lang);
        }
    };
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let uid = state["uid"].as_i64().unwrap_or(0);
    let mode = playback_mode(state);
    let lib = lib_from_state(state);
    let (parsed, summary) = parse_catalog_sections(&resp, false, caps, allow, uid, lib.as_ref(), mode);
    let diag = summary.to_diag_string("home");
    let explore_sec = find_explore_section_id(&resp);
    if parsed.len() < 2 {
        return save_cat_diag_then(diag, "after_cat_diag_home_fallback", state.clone(), lang);
    }
    let mut sections = vec![ParsedSection {
        title: caps.lang.text("VK Микс", "VK Mix").to_owned(),
        layout: "rows".to_owned(),
        items: vec![vk_mix_hero(caps)],
        link: None,
    }];
    sections.extend(parsed);
    if !summary.has_genres {
        sections.push(ParsedSection {
            title: caps.lang.text("Жанры", "Genres").to_owned(),
            layout: "rows".to_owned(),
            items: build_genre_tiles(caps, 6),
            link: Some("list:genres".to_owned()),
        });
    }
    if !summary.has_moods {
        sections.push(ParsedSection {
            title: caps.lang.text("Настроения и занятия", "Moods & activities").to_owned(),
            layout: "grid".to_owned(),
            items: build_mood_tiles(caps, 5, false),
            link: Some("list:moods".to_owned()),
        });
    }
    if !summary.has_artist_mix {
        let artist_mixes = build_artist_mix_tiles(&resp, caps, allow, 6);
        if !artist_mixes.is_empty() {
            sections.push(ParsedSection {
                title: caps.lang.text("Микс по артистам", "Artist mix").to_owned(),
                layout: "grid".to_owned(),
                items: artist_mixes,
                link: None,
            });
        }
    }
    if !summary.has_my_playlists {
        let spec = api_spec(
            "audio.getPlaylists",
            vec![
                ("owner_id".into(), uid.to_string()),
                ("filters".into(), "owned,followed".into()),
                ("count".into(), "8".into()),
                ("offset".into(), "0".into()),
            ],
        );
        let next = json!({
            "uid": uid, "caps": state["caps"], "cookie_keys": state["cookie_keys"],
            "sections": sections, "diag": diag, "explore_sec": explore_sec
        });
        return call_vk_with_retry(spec, "home_catalog_playlists", next, lang);
    }
    let reply = assemble_page_tagged(sections, caps, MAX_PAGE_SECTIONS, MAX_PAGE_ITEMS, "home");
    if let Some(sec_id) = explore_sec {
        return Ok(json!({
            "$call": {
                "method": "storage.set",
                "on_error": true,
                "params": {"area": "cache", "key": EXPLORE_SEC_CACHE_KEY, "value": sec_id},
                "state": {"op": "after_cat_diag_reply", "reply": reply, "lang": lang_code(lang)}
            }
        }));
    }
    save_cat_diag_then(diag, "after_cat_diag_reply", json!({"reply": reply}), lang)
}

fn resume_home_catalog_playlists(state: &Value, v: &Value, lang: Lang) -> Reply {
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let uid = state["uid"].as_i64().unwrap_or(0);
    let diag = state["diag"].as_str().unwrap_or("home=ok").to_owned();
    let mut sections: Vec<ParsedSection> =
        serde_json::from_value(state["sections"].clone()).unwrap_or_default();
    let playlists: Vec<Value> = unwrap_http_reply(v)
        .ok()
        .map(|resp| {
            vk_rows(&resp)
                .iter()
                .filter_map(|x| playlist_item(x, caps, allow, Some(false), Some(uid)))
                .collect()
        })
        .unwrap_or_default();
    if !playlists.is_empty() {
        let my_pl = ParsedSection {
            title: caps.lang.text("Мои плейлисты", "My playlists").to_owned(),
            layout: "grid".to_owned(),
            items: playlists,
            link: Some("tab:library-playlists".to_owned()),
        };
        let insert_at = usize::from(!sections.is_empty());
        sections.insert(insert_at, my_pl);
    }
    let reply = assemble_page_tagged(sections, caps, MAX_PAGE_SECTIONS, MAX_PAGE_ITEMS, "home");
    if let Some(sec_id) = state["explore_sec"].as_str() {
        return Ok(json!({
            "$call": {
                "method": "storage.set",
                "on_error": true,
                "params": {"area": "cache", "key": EXPLORE_SEC_CACHE_KEY, "value": sec_id},
                "state": {"op": "after_cat_diag_reply", "reply": reply, "lang": lang_code(lang)}
            }
        }));
    }
    save_cat_diag_then(diag, "after_cat_diag_reply", json!({"reply": reply}), lang)
}

fn resume_explore_sec_cache(state: &Value, v: &Value, lang: Lang) -> Reply {
    if v["error"].is_null()
        && let Some(sec_id) = v["result"]["value"].as_str().filter(|s| valid_catalog_id(s))
    {
        let spec = api_spec(
            "catalog.getSection",
            vec![("section_id".into(), sec_id.to_owned()), ("need_blocks".into(), "1".into())],
        );
        return call_vk_with_retry(spec, "explore_catalog", state.clone(), lang);
    }
    let uid = state["uid"].as_i64().unwrap_or(0);
    let spec = api_spec(
        "catalog.getAudio",
        vec![
            ("owner_id".into(), uid.to_string()),
            ("need_blocks".into(), "1".into()),
            ("extended".into(), "1".into()),
        ],
    );
    call_vk_with_retry(spec, "explore_sec_discover", state.clone(), lang)
}

fn resume_explore_sec_discover(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(VkError::AuthExpired) if state["refreshed"] != true => {
            return maybe_refresh(VkError::AuthExpired, state, lang);
        }
        Err(e) => {
            let diag = format!("explore_disc=err:{}", diag_err_code(&e));
            return save_cat_diag_then(diag, "after_cat_diag_explore_fallback", state.clone(), lang);
        }
    };
    if let Some(sec_id) = find_explore_section_id(&resp) {
        let mut next = state.clone();
        next["discovered_explore_sec"] = json!(sec_id);
        let spec = api_spec(
            "catalog.getSection",
            vec![("section_id".into(), sec_id), ("need_blocks".into(), "1".into())],
        );
        return call_vk_with_retry(spec, "explore_catalog", next, lang);
    }
    resume_explore_catalog(state, v, lang)
}

fn start_home_classic_fallback(state: &Value, lang: Lang) -> Reply {
    let uid = state["uid"].as_i64().unwrap_or(0);
    let spec = api_spec(
        "audio.getPlaylists",
        vec![
            ("owner_id".into(), uid.to_string()),
            ("filters".into(), "owned,followed".into()),
            ("count".into(), "8".into()),
            ("offset".into(), "0".into()),
        ],
    );
    call_vk_with_retry(spec, "home_playlists", state.clone(), lang)
}

fn resume_explore_catalog(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(VkError::AuthExpired) if state["refreshed"] != true => {
            return maybe_refresh(VkError::AuthExpired, state, lang);
        }
        Err(e) => {
            let diag = format!("explore=err:{}", diag_err_code(&e));
            return save_cat_diag_then(diag, "after_cat_diag_explore_fallback", state.clone(), lang);
        }
    };
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let uid = state["uid"].as_i64().unwrap_or(0);
    let mode = playback_mode(state);
    let lib = lib_from_state(state);
    let (parsed, summary) = parse_catalog_sections(&resp, true, caps, allow, uid, lib.as_ref(), mode);
    let diag = summary.to_diag_string("explore");
    if parsed.len() < 2 {
        return save_cat_diag_then(diag, "after_cat_diag_explore_fallback", state.clone(), lang);
    }
    let mut sections = parsed;
    if !summary.has_genres {
        sections.push(ParsedSection {
            title: caps.lang.text("Жанры", "Genres").to_owned(),
            layout: "rows".to_owned(),
            items: build_genre_tiles(caps, 6),
            link: Some("list:genres".to_owned()),
        });
    }
    if !summary.has_moods {
        sections.push(ParsedSection {
            title: caps.lang.text("Настроения и занятия", "Moods & activities").to_owned(),
            layout: "grid".to_owned(),
            items: build_mood_tiles(caps, 5, false),
            link: Some("list:moods".to_owned()),
        });
    }
    let reply = assemble_page_tagged(sections, caps, MAX_PAGE_SECTIONS, MAX_PAGE_ITEMS, "explore");
    if let Some(sec_id) = state["discovered_explore_sec"].as_str().filter(|s| valid_catalog_id(s)) {
        return Ok(json!({
            "$call": {
                "method": "storage.set",
                "on_error": true,
                "params": {"area": "cache", "key": EXPLORE_SEC_CACHE_KEY, "value": sec_id},
                "state": {"op": "after_cat_diag_reply", "reply": reply, "lang": lang_code(lang)}
            }
        }));
    }
    save_cat_diag_then(diag, "after_cat_diag_reply", json!({"reply": reply}), lang)
}

fn start_explore_classic_fallback(state: &Value, lang: Lang) -> Reply {
    let uid = state["uid"].as_i64().unwrap_or(0);
    let spec = api_spec(
        "audio.getRecommendations",
        vec![("user_id".into(), uid.to_string()), ("offset".into(), "0".into()), ("count".into(), PAGE_SIZE.to_string())],
    );
    call_vk_with_retry(spec, "explore_fallback", state.clone(), lang)
}

fn resume_mood_tracks(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(VkError::AuthExpired) if state["refreshed"] != true => {
            return maybe_refresh(VkError::AuthExpired, state, lang);
        }
        Err(e) => {
            let mut next = state.clone();
            next["mix_diag"] = json!(format!("mood_page=err:{}", diag_err_code(&e)));
            let spec = api_spec(
                "audio.getRecommendations",
                vec![("offset".into(), "0".into()), ("count".into(), "20".into())],
            );
            return call_vk_with_retry(spec, "mood_tracks_fallback", next, lang);
        }
    };
    let rows = vk_rows(&resp);
    if rows.is_empty() {
        let mut next = state.clone();
        next["mix_diag"] = json!("mood_page=empty");
        let spec = api_spec(
            "audio.getRecommendations",
            vec![("offset".into(), "0".into()), ("count".into(), "20".into())],
        );
        return call_vk_with_retry(spec, "mood_tracks_fallback", next, lang);
    }
    Ok(format_mood_tracks_reply(state, rows))
}

fn resume_mood_tracks_fallback(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(e) => return Err(e.message(lang)),
    };
    let reply = format_mood_tracks_reply(state, vk_rows(&resp));
    if let Some(diag) = state["mix_diag"].as_str() {
        return save_cat_diag_then(diag.to_owned(), "after_cat_diag_reply", json!({"reply": reply}), lang);
    }
    Ok(reply)
}

fn format_mood_tracks_reply(state: &Value, rows: &[Value]) -> Value {
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let mode = playback_mode(state);
    let lib = lib_from_state(state);
    let items: Vec<Value> = rows
        .iter()
        .filter_map(|x| track_item_mode(x, caps, allow, membership(x, lib.as_ref()), None, None, mode))
        .collect();
    let mut reply = json!({"items": items, "next_cursor": null});
    apply_track_layout(&mut reply, grid_tracks(state), caps, true);
    apply_detail_chrome(&mut reply, state, caps, 0);
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    reply
}

fn resume_explore_fallback(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(e) => return maybe_refresh(e, state, lang),
    };
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let mode = playback_mode(state);
    let lib = lib_from_state(state);
    let recs: Vec<Value> = vk_rows(&resp)
        .iter()
        .filter_map(|x| track_item_mode(x, caps, allow, membership(x, lib.as_ref()), None, None, mode))
        .collect();
    Ok(build_explore_fallback(caps, recs))
}

#[allow(clippy::too_many_arguments)]
fn start_catalog_block(
    block_id: &str,
    cursor: Option<&str>,
    uid: i64,
    caps: Caps,
    mode: PlaybackMode,
    grid: TrackLayout,
    my_lib: Value,
    cookie_keys: Value,
) -> Reply {
    if !valid_catalog_id(block_id) {
        return Err("Invalid catalog block ID.".into());
    }
    let mut params = vec![("block_id".into(), block_id.to_owned()), ("count".into(), PAGE_SIZE.to_string())];
    if let Some(c) = cursor {
        params.push(("start_from".into(), c.to_owned()));
    }
    let st = json!({
        "uid": uid, "block_id": block_id, "caps": caps_json(caps),
        "sequential": mode.to_state_value(), "grid_tracks": grid.to_state_value(),
        "my_lib": my_lib, "cookie_keys": cookie_keys
    });
    call_vk_with_retry(api_spec("catalog.getBlockItems", params), "catalog_block", st, caps.lang)
}

fn resume_catalog_block(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(e) => return maybe_refresh(e, state, lang),
    };
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let uid = state["uid"].as_i64().unwrap_or(0);
    let mode = playback_mode(state);
    let lib = lib_from_state(state);
    let (mut reply, all_tracks) = parse_block_items_page(
        &resp,
        caps.lang.text("Подборка", "Collection"),
        caps,
        allow,
        uid,
        lib.as_ref(),
        mode,
    );
    if all_tracks {
        apply_track_layout(&mut reply, grid_tracks(state), caps, true);
    }
    Ok(reply)
}

fn caps_json(caps: Caps) -> Value {
    json!({
        "locale": lang_code(caps.lang),
        "links": caps.links,
        "categories": caps.categories,
        "subject": caps.subject,
        "explicit": caps.explicit,
        "action_labels": caps.action_labels,
        "item_actions": caps.item_actions,
        "liked_collection": caps.liked_collection,
        "liked_sections": caps.liked_sections,
        "stream_details": caps.stream_details,
        "queue_metadata": caps.queue_metadata,
        "release_metadata": caps.release_metadata,
        "download_metadata": caps.download_metadata,
        "known_liked": caps.known_liked,
        "track_columns": caps.track_columns,
        "buffered_audio": caps.buffered_audio,
        "queue_ids": caps.queue_ids,
        "collection_tracks": caps.collection_tracks,
        "roles": caps.roles,
        "playlist_edits": caps.playlist_edits,
        "playlist_add_for_queue_ids": caps.playlist_add_for_queue_ids,
        "playlist_add_for_recent": caps.playlist_add_for_recent,
        "components": caps.components,
        "track_radio": caps.track_radio
    })
}

fn resume_home_playlists(state: &Value, v: &Value, lang: Lang) -> Reply {
    let caps = Caps::from_params(&state["caps"]);
    let uid = state["uid"].as_i64().unwrap_or(0);
    let allow = HostAllowlist::global();
    let (playlists, pl_err) = match unwrap_http_reply(v) {
        Ok(resp) => (
            vk_rows(&resp)
                .iter()
                .filter_map(|x| playlist_item(x, caps, allow, Some(false), Some(uid)))
                .collect::<Vec<_>>(),
            Value::Null,
        ),
        Err(VkError::AuthExpired) if state["refreshed"] != true => {
            return maybe_refresh(VkError::AuthExpired, state, lang);
        }
        Err(e) => (Vec::new(), json!(diag_err_code(&e))),
    };
    let spec = api_spec(
        "audio.getPlaylists",
        vec![
            ("owner_id".into(), uid.to_string()),
            ("filters".into(), "albums".into()),
            ("count".into(), "8".into()),
            ("offset".into(), "0".into()),
        ],
    );
    let next = json!({
        "uid": uid, "caps": state["caps"], "sequential": state["sequential"],
        "grid_tracks": state["grid_tracks"], "my_lib": state["my_lib"],
        "playlists": playlists, "pl_err": pl_err, "cookie_keys": state["cookie_keys"]
    });
    call_vk_with_retry(spec, "home_albums", next, lang)
}

fn resume_home_albums(state: &Value, v: &Value, lang: Lang) -> Reply {
    let caps = Caps::from_params(&state["caps"]);
    let uid = state["uid"].as_i64().unwrap_or(0);
    let allow = HostAllowlist::global();
    let (albums, alb_err) = match unwrap_http_reply(v) {
        Ok(resp) => (
            vk_rows(&resp)
                .iter()
                .filter_map(|x| playlist_item(x, caps, allow, Some(true), Some(uid)))
                .collect::<Vec<_>>(),
            Value::Null,
        ),
        Err(e) => (Vec::new(), json!(diag_err_code(&e))),
    };
    let spec = api_spec(
        "audio.get",
        vec![("owner_id".into(), uid.to_string()), ("count".into(), "12".into()), ("offset".into(), "0".into())],
    );
    let next = json!({
        "uid": uid, "caps": state["caps"], "sequential": state["sequential"],
        "my_lib": state["my_lib"], "playlists": state["playlists"], "albums": albums,
        "pl_err": state["pl_err"], "alb_err": alb_err, "cookie_keys": state["cookie_keys"]
    });
    call_vk_with_retry(spec, "home_tracks", next, lang)
}

fn resume_home_tracks(state: &Value, v: &Value, lang: Lang) -> Reply {
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let mode = playback_mode(state);
    let (raw_rows, trk_err) = match unwrap_http_reply(v) {
        Ok(resp) => (vk_rows(&resp).to_vec(), None),
        Err(e) => (Vec::new(), Some(e)),
    };
    let tracks: Vec<Value> = raw_rows
        .iter()
        .filter_map(|x| track_item_mode(x, caps, allow, Some(true), None, None, mode))
        .collect();
    let playlists = state["playlists"].as_array().cloned().unwrap_or_default();
    let albums = state["albums"].as_array().cloned().unwrap_or_default();
    if playlists.is_empty() && albums.is_empty() && tracks.is_empty()
        && let Some(err) = trk_err
        && state["pl_err"].is_string()
        && state["alb_err"].is_string()
    {
        return Err(err.message(lang));
    }
    if let Some(seed_raw) = raw_rows.first()
        && let Some(tid) = mapping::track_id_from_value(seed_raw)
    {
        let pair = format!("{}_{}", tid.owner_id, tid.id);
        let seed_title = mapping::track_title(seed_raw);
        let title = if caps.lang.is_ru() {
            format!("Похоже на {seed_title}")
        } else {
            format!("Similar to {seed_title}")
        };
        let next = json!({
            "uid": state["uid"], "caps": state["caps"], "sequential": state["sequential"],
            "my_lib": state["my_lib"], "playlists": playlists, "albums": albums,
            "tracks": tracks, "similar_title": title.chars().take(64).collect::<String>(),
            "similar_link": format!("similar:{pair}"), "cookie_keys": state["cookie_keys"]
        });
        let spec = api_spec(
            "audio.getRecommendations",
            vec![("target_audio".into(), pair), ("offset".into(), "0".into()), ("count".into(), "8".into())],
        );
        return call_vk_with_retry(spec, "home_similar", next, lang);
    }
    Ok(build_home_fallback_page(caps, playlists, albums, tracks, Vec::new(), None, None))
}

fn resume_home_similar(state: &Value, v: &Value, _lang: Lang) -> Reply {
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let mode = playback_mode(state);
    let lib = lib_from_state(state);
    let similar: Vec<Value> = unwrap_http_reply(v)
        .ok()
        .map(|resp| {
            vk_rows(&resp)
                .iter()
                .filter_map(|x| track_item_mode(x, caps, allow, membership(x, lib.as_ref()), None, None, mode))
                .collect()
        })
        .unwrap_or_default();
    let playlists = state["playlists"].as_array().cloned().unwrap_or_default();
    let albums = state["albums"].as_array().cloned().unwrap_or_default();
    let tracks = state["tracks"].as_array().cloned().unwrap_or_default();
    let sim_title = state["similar_title"].as_str().map(str::to_owned);
    let sim_link = state["similar_link"].as_str().map(str::to_owned);
    Ok(build_home_fallback_page(caps, playlists, albums, tracks, similar, sim_title, sim_link))
}

fn resume_library_tracks_exec(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) if r.is_object() && r["first"].is_object() => r,
        Err(VkError::AuthExpired) if state["refreshed"] != true => {
            return maybe_refresh(VkError::AuthExpired, state, lang);
        }
        _ => {
            let uid = state["uid"].as_i64().unwrap_or(0);
            let spec = api_spec(
                "audio.get",
                vec![
                    ("owner_id".into(), uid.to_string()),
                    ("offset".into(), "0".into()),
                    ("count".into(), PAGE_SIZE.to_string()),
                ],
            );
            return call_vk_with_retry(spec, "tracks_page", state.clone(), lang);
        }
    };
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let mode = playback_mode(state);
    let first = &resp["first"];
    let total = first["count"].as_u64().unwrap_or(0);
    let rows = vk_rows(first);
    let items: Vec<Value> = rows
        .iter()
        .filter_map(|x| track_item_mode(x, caps, allow, Some(true), None, None, mode))
        .collect();
    let more = !rows.is_empty() && u64::from(PAGE_SIZE) < total;
    let mut reply = json!({"items": items, "next_cursor": more.then(|| "1".to_owned())});
    apply_track_layout(&mut reply, grid_tracks(state), caps, true);
    apply_detail_chrome(&mut reply, state, caps, 0);
    if caps.liked_collection {
        reply["liked_collection"] = json!(true);
    }
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    let mut cache_lib = MyLibrary::default();
    let compact_ok = cache_lib.extend_from_compact_exec(&resp);
    if compact_ok
        && caps.queue_ids
        && mode != PlaybackMode::Auto
        && total > items.len() as u64
        && total <= 1000
        && let (Some(owners), Some(ids)) = (resp["o"].as_array(), resp["i"].as_array())
        && owners.len() == ids.len()
        && owners.len() == total as usize
    {
        let mut qids = Vec::with_capacity(owners.len());
        let mut valid = true;
        for idx in 0..owners.len() {
            if let (Some(o), Some(i)) = (owners[idx].as_i64(), ids[idx].as_u64()) {
                qids.push(json!(format!("track:{o}:{i}")));
            } else {
                valid = false;
                break;
            }
        }
        // Only emit `queue_ids` when the prefix matches page 0 items verbatim (live.rs:180).
        if valid && items.iter().zip(&qids).all(|(item, qid)| item["id"] == *qid) {
            reply["queue_ids"] = Value::Array(qids);
            if caps.playlist_edits && caps.playlist_add_for_queue_ids && reply["liked_collection"] == true {
                reply["playlist_add_for_queue_ids"] = json!(true);
            }
        }
    }
    if compact_ok && (!cache_lib.keys.is_empty() || !cache_lib.fps.is_empty()) {
        return Ok(json!({
            "$call": {
                "method": "storage.set",
                "on_error": true,
                "params": {"area": "cache", "key": MY_TRACKS_CACHE_KEY, "value": cache_lib.to_cache_value()},
                "state": {"op": "emit_reply", "reply": reply}
            }
        }));
    }
    Ok(reply)
}

fn resume_tracks_page(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(e) => return maybe_refresh(e, state, lang),
    };
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let page = state["page"].as_u64().unwrap_or(0) as u32;
    let all_liked = state["all_liked"] == true;
    let mode = playback_mode(state);
    let lib = lib_from_state(state);
    let total = resp["count"].as_u64().unwrap_or(0);
    let rows = vk_rows(&resp);
    let items: Vec<Value> = rows
        .iter()
        .filter_map(|x| {
            let liked = if all_liked { Some(true) } else { membership(x, lib.as_ref()) };
            track_item_mode(x, caps, allow, liked, None, None, mode)
        })
        .collect();
    let more = !rows.is_empty() && u64::from(page.saturating_add(1).saturating_mul(PAGE_SIZE)) < total;
    let mut reply = json!({"items": items, "next_cursor": more.then(|| (page + 1).to_string())});
    apply_track_layout(&mut reply, grid_tracks(state), caps, true);
    apply_detail_chrome(&mut reply, state, caps, page);
    if all_liked && caps.liked_collection {
        reply["liked_collection"] = json!(true);
    }
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    if all_liked && page == 0 && total == rows.len() as u64 && total <= 1000 {
        let mut cache_lib = MyLibrary::default();
        cache_lib.extend_from_rows(rows);
        return Ok(json!({
            "$call": {
                "method": "storage.set",
                "on_error": true,
                "params": {"area": "cache", "key": MY_TRACKS_CACHE_KEY, "value": cache_lib.to_cache_value()},
                "state": {"op": "emit_reply", "reply": reply}
            }
        }));
    }
    Ok(reply)
}

fn resume_playlists_page(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(e) => return maybe_refresh(e, state, lang),
    };
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let uid = state["uid"].as_i64().unwrap_or(0);
    let page = state["page"].as_u64().unwrap_or(0) as u32;
    let force_album = state["force_album"].as_bool();
    let total = resp["count"].as_u64().unwrap_or(0);
    let rows = vk_rows(&resp);
    let items: Vec<Value> = rows.iter().filter_map(|x| playlist_item(x, caps, allow, force_album, Some(uid))).collect();
    let more = !rows.is_empty() && u64::from(page.saturating_add(1).saturating_mul(PAGE_SIZE)) < total;
    let mut reply = json!({"items": items, "layout": "grid", "next_cursor": more.then(|| (page + 1).to_string())});
    apply_detail_chrome(&mut reply, state, caps, page);
    if force_album == Some(true) && caps.liked_collection {
        reply["liked_collection"] = json!(true);
    }
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    Ok(reply)
}

fn resume_recs_page(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(e) => return maybe_refresh(e, state, lang),
    };
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let page = state["page"].as_u64().unwrap_or(0) as u32;
    let mode = playback_mode(state);
    let lib = lib_from_state(state);
    let rows = vk_rows(&resp);
    let items: Vec<Value> = rows
        .iter()
        .filter_map(|x| track_item_mode(x, caps, allow, membership(x, lib.as_ref()), None, None, mode))
        .collect();
    let more = rows.len() >= PAGE_SIZE as usize;
    let mut reply = json!({"items": items, "next_cursor": more.then(|| (page + 1).to_string())});
    apply_track_layout(&mut reply, grid_tracks(state), caps, true);
    apply_detail_chrome(&mut reply, state, caps, page);
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    Ok(reply)
}

#[allow(clippy::too_many_arguments)]
fn start_detail(id: &str, uid: i64, page: u32, caps: Caps, mode: PlaybackMode, grid: TrackLayout, my_lib: Value, cookie_keys: Value) -> Reply {
    let sequential = mode.to_state_value();
    if let Some(tab) = id.strip_prefix("tab:") {
        return start_browse(tab, uid, page, caps, mode, grid, my_lib, cookie_keys);
    }
    if id == "list:genres" {
        let mut reply = json!({
            "items": build_genre_tiles(caps, 30),
            "layout": "rows",
            "next_cursor": null
        });
        if caps.links {
            reply["heading"] = json!({"title": caps.lang.text("Жанры", "Genres")});
        }
        if caps.action_labels {
            reply["action_labels"] = locale::action_labels(caps.lang);
        }
        return Ok(reply);
    }
    if id == "list:moods" {
        let mut reply = json!({
            "items": build_mood_tiles(caps, 20, true),
            "layout": "rows",
            "next_cursor": null
        });
        if caps.links {
            reply["heading"] = json!({"title": caps.lang.text("Настроения и занятия", "Moods & activities")});
        }
        if caps.action_labels {
            reply["action_labels"] = locale::action_labels(caps.lang);
        }
        return Ok(reply);
    }
    if let Some(mix_key) = id.strip_prefix("mood:") {
        let (group, opt, ru_title, en_title) = locale::mood_option(mix_key).ok_or("Unknown mood.")?;
        let title = caps.lang.text(ru_title, en_title);
        let spec = api_spec(
            "audio.getStreamMixAudios",
            vec![
                ("mix_id".into(), "general".into()),
                ("count".into(), "20".into()),
                ("options".into(), json!({ group: [opt] }).to_string()),
            ],
        );
        let st = json!({
            "uid": uid, "page": page, "caps": caps_json(caps),
            "sequential": sequential, "grid_tracks": grid.to_state_value(),
            "my_lib": my_lib, "cookie_keys": cookie_keys,
            "detail_heading": title,
            "detail_subtitle": caps.lang.text("Подборка по настроению", "Mood mix")
        });
        return call_vk_with_retry(spec, "mood_tracks_done", st, caps.lang);
    }
    if id == "recs:all" {
        let spec = api_spec(
            "audio.getRecommendations",
            vec![
                ("user_id".into(), uid.to_string()),
                ("offset".into(), page.saturating_mul(PAGE_SIZE).to_string()),
                ("count".into(), PAGE_SIZE.to_string()),
            ],
        );
        let st = json!({
            "uid": uid, "page": page, "caps": caps_json(caps), "sequential": sequential,
            "grid_tracks": grid.to_state_value(), "my_lib": my_lib, "cookie_keys": cookie_keys,
            "detail_heading": caps.lang.text("Рекомендованные треки", "Recommended tracks")
        });
        return call_vk_with_retry(spec, "recs_page", st, caps.lang);
    }
    if let Some(genre_str) = id.strip_prefix("genre:") {
        let gid = genre_str.parse::<u64>().ok().filter(|n| locale::genre_name(*n, caps.lang).is_some()).ok_or("Unknown genre.")?;
        let title = locale::genre_name(gid, caps.lang).unwrap_or_default();
        // `audio.getPopular` returns VK API error 3 ("Unknown method") on Web API v5.293.
        // Search curated genre playlists instead so listeners get real covers and playable lists.
        let spec = api_spec(
            "audio.searchPlaylists",
            vec![
                ("q".into(), title.to_owned()),
                ("offset".into(), page.saturating_mul(PAGE_SIZE).to_string()),
                ("count".into(), PAGE_SIZE.to_string()),
            ],
        );
        let st = json!({
            "uid": uid, "page": page, "force_album": false, "caps": caps_json(caps),
            "cookie_keys": cookie_keys,
            "detail_heading": title,
            "detail_subtitle": caps.lang.text("Плейлисты по жанру", "Genre playlists")
        });
        return call_vk_with_retry(spec, "playlists_page", st, caps.lang);
    }
    if let Some(seed_str) = id.strip_prefix("similar:") {
        let tid = VkTrackId::parse_vk_pair(seed_str).ok_or("Invalid similar track seed.")?;
        let pair = format!("{}_{}", tid.owner_id, tid.id);
        let spec = api_spec(
            "audio.getRecommendations",
            vec![
                ("target_audio".into(), pair),
                ("offset".into(), page.saturating_mul(PAGE_SIZE).to_string()),
                ("count".into(), PAGE_SIZE.to_string()),
            ],
        );
        let st = json!({
            "uid": uid, "page": page, "caps": caps_json(caps), "sequential": sequential,
            "grid_tracks": grid.to_state_value(), "my_lib": my_lib, "cookie_keys": cookie_keys,
            "detail_heading": caps.lang.text("Похожие треки", "Similar tracks")
        });
        return call_vk_with_retry(spec, "recs_page", st, caps.lang);
    }
    if let Some(rest) = id.strip_prefix("find:") {
        let (kind, term) = rest.split_once(':').ok_or("Invalid search link.")?;
        return start_search_kind(kind, term, uid, page, caps, mode, grid, my_lib, cookie_keys, true);
    }
    let grid = grid.to_state_value();
    if let Some(artist_id) = id.strip_prefix("artist_mix:").filter(|s| valid_artist_id(s)) {
        let spec = api_spec(
            "audio.getAudiosByArtist",
            vec![
                ("artist_id".into(), artist_id.to_owned()),
                ("offset".into(), page.saturating_mul(20).to_string()),
                ("count".into(), "20".into()),
            ],
        );
        let st = json!({
            "uid": uid, "page": page, "all_liked": false, "caps": caps_json(caps),
            "sequential": sequential, "grid_tracks": TrackLayout::Rows.to_state_value(),
            "my_lib": my_lib, "cookie_keys": cookie_keys,
            "detail_heading": caps.lang.text("Микс по артисту", "Artist mix")
        });
        return call_vk_with_retry(spec, "tracks_page", st, caps.lang);
    }
    if let Some(artist_id) = id.strip_prefix("songs:").filter(|s| valid_artist_id(s)) {
        let spec = api_spec(
            "audio.getAudiosByArtist",
            vec![
                ("artist_id".into(), artist_id.to_owned()),
                ("offset".into(), page.saturating_mul(PAGE_SIZE).to_string()),
                ("count".into(), PAGE_SIZE.to_string()),
            ],
        );
        let st = json!({
            "uid": uid, "page": page, "all_liked": false, "caps": caps_json(caps),
            "sequential": sequential, "grid_tracks": grid, "my_lib": my_lib, "cookie_keys": cookie_keys,
            "detail_heading": caps.lang.text("Треки исполнителя", "Artist tracks")
        });
        return call_vk_with_retry(spec, "tracks_page", st, caps.lang);
    }
    if let Some(artist_id) = id.strip_prefix("records:").filter(|s| valid_artist_id(s)) {
        let spec = api_spec(
            "audio.getAlbumsByArtist",
            vec![
                ("artist_id".into(), artist_id.to_owned()),
                ("offset".into(), page.saturating_mul(PAGE_SIZE).to_string()),
                ("count".into(), PAGE_SIZE.to_string()),
            ],
        );
        let st = json!({
            "uid": uid, "page": page, "force_album": true, "caps": caps_json(caps), "cookie_keys": cookie_keys,
            "detail_heading": caps.lang.text("Релизы исполнителя", "Artist releases")
        });
        return call_vk_with_retry(spec, "playlists_page", st, caps.lang);
    }
    if let Some(owner_str) = id.strip_prefix("owner:") {
        let owner_id = owner_str.parse::<i64>().map_err(|_| "Invalid owner ID.")?;
        let spec = api_spec(
            "audio.get",
            vec![
                ("owner_id".into(), owner_id.to_string()),
                ("offset".into(), page.saturating_mul(PAGE_SIZE).to_string()),
                ("count".into(), PAGE_SIZE.to_string()),
            ],
        );
        let heading = if owner_id == uid {
            caps.lang.text("Мои треки", "My tracks")
        } else {
            caps.lang.text("Треки пользователя", "User tracks")
        };
        let st = json!({
            "uid": uid, "page": page, "all_liked": owner_id == uid, "caps": caps_json(caps),
            "sequential": sequential, "grid_tracks": grid, "my_lib": my_lib, "cookie_keys": cookie_keys,
            "detail_heading": heading
        });
        return call_vk_with_retry(spec, "tracks_page", st, caps.lang);
    }
    if let Some(pl) = VkPlaylistId::parse_item_id(id) {
        let mut params = vec![
            ("owner_id".into(), pl.owner_id.to_string()),
            ("album_id".into(), pl.id.to_string()),
            ("offset".into(), page.saturating_mul(PAGE_SIZE).to_string()),
            ("count".into(), PAGE_SIZE.to_string()),
        ];
        if let Some(ref k) = pl.access_key {
            params.push(("access_key".into(), k.clone()));
        }
        let st = json!({
            "uid": uid, "page": page, "pl_id": pl.to_item_id(), "detail_id": id, "owner_id": pl.owner_id,
            "playlist_id": pl.id, "access_key": pl.access_key, "is_album": pl.is_album,
            "caps": caps_json(caps), "sequential": sequential, "grid_tracks": grid,
            "my_lib": my_lib, "cookie_keys": cookie_keys
        });
        return call_vk_with_retry(api_spec("audio.get", params), "pl_tracks", st, caps.lang);
    }
    if let Some(track) = VkTrackId::parse_item_id(id) {
        let spec = api_spec("audio.getById", vec![("audios".into(), track.to_vk_param())]);
        let st = json!({
            "uid": uid, "track_seed": format!("{}_{}", track.owner_id, track.id),
            "caps": caps_json(caps), "sequential": sequential, "my_lib": my_lib, "cookie_keys": cookie_keys
        });
        return call_vk_with_retry(spec, "track_info", st, caps.lang);
    }
    if let Some(artist_id) = id.strip_prefix("artist:").filter(|s| valid_artist_id(s)) {
        if page > 0 {
            let spec = api_spec(
                "audio.getAudiosByArtist",
                vec![
                    ("artist_id".into(), artist_id.to_owned()),
                    ("offset".into(), page.saturating_mul(PAGE_SIZE).to_string()),
                    ("count".into(), PAGE_SIZE.to_string()),
                ],
            );
            let st = json!({
                "uid": uid, "page": page, "all_liked": false, "caps": caps_json(caps),
                "sequential": sequential, "grid_tracks": grid, "my_lib": my_lib, "cookie_keys": cookie_keys
            });
            return call_vk_with_retry(spec, "tracks_page", st, caps.lang);
        }
        let aid_lit = serde_json::to_string(artist_id).unwrap_or_else(|_| "\"\"".into());
        let code = format!(
            "return {{\"info\":API.audio.getArtistById({{\"artist_id\":{aid_lit}}}),\"tracks\":API.audio.getAudiosByArtist({{\"artist_id\":{aid_lit},\"offset\":0,\"count\":10}}),\"albums\":API.audio.getAlbumsByArtist({{\"artist_id\":{aid_lit},\"offset\":0,\"count\":10}})}};"
        );
        let st = json!({
            "uid": uid, "artist_id": artist_id, "caps": caps_json(caps),
            "sequential": sequential, "my_lib": my_lib, "cookie_keys": cookie_keys
        });
        return call_vk_with_retry(api_spec("execute", vec![("code".into(), code)]), "artist_exec_done", st, caps.lang);
    }
    Err("Unknown item ID.".into())
}

fn pl_meta_cache_key(state: &Value) -> Option<String> {
    let owner = state["owner_id"].as_i64()?;
    let id = state["playlist_id"].as_i64()?;
    if owner == 0 || id == 0 {
        return None;
    }
    Some(format!("{owner}:{id}"))
}

fn pl_meta_cache_lookup(cache_val: &Value, key: &str) -> Option<Value> {
    let entries = cache_val.as_array()?;
    entries
        .iter()
        .rev()
        .find(|e| e["k"].as_str() == Some(key))
        .and_then(|e| e.get("m").filter(|m| m["title"].as_str().is_some_and(|t| !t.is_empty())).cloned())
}

fn pl_meta_cache_upsert(cache_val: &Value, key: &str, entry: Value) -> Value {
    let mut list: Vec<Value> = cache_val
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["k"].as_str().is_some_and(|k| k != key) && e["m"].is_object())
        .cloned()
        .collect();
    list.push(json!({"k": key, "m": entry}));
    if list.len() > PL_META_CACHE_MAX {
        let drop_n = list.len() - PL_META_CACHE_MAX;
        list.drain(0..drop_n);
    }
    Value::Array(list)
}

fn is_writable_vk_playlist_obj(pl_obj: &Value, uid: i64, is_album: bool) -> bool {
    uid > 0
        && !is_album
        && pl_obj["owner_id"].as_i64() == Some(uid)
        && pl_obj["id"].as_i64().is_some_and(|n| n > 0)
        && !pl_obj["original"].is_object()
        && pl_obj["is_generated"] != true
        && pl_obj["type"].as_str() != Some("generated")
}

fn sanitize_pl_meta_for_cache(meta: &Value, uid: i64, is_album: bool, allow: &HostAllowlist) -> Option<Value> {
    let pl_obj = if meta["playlist"].is_object() {
        &meta["playlist"]
    } else if meta["id"].is_number() {
        meta
    } else {
        return None;
    };
    let title = pl_obj["title"].as_str().map(clean).filter(|s| !s.is_empty())?;
    let mut out = json!({"title": title, "writable": is_writable_vk_playlist_obj(pl_obj, uid, is_album)});
    if let Some(art) = mapping::extract_artwork(pl_obj, allow) {
        out["artwork"] = json!(art);
    }
    if let Some(year) = pl_obj["year"].as_u64().and_then(|y| u16::try_from(y).ok()) {
        out["year"] = json!(year);
    }
    if let Some(artist) = pl_obj["main_artists"]
        .as_array()
        .map(|arr| arr.iter().filter_map(|a| a["name"].as_str().map(clean)).collect::<Vec<_>>().join(", "))
        .filter(|s| !s.is_empty())
    {
        out["artist"] = json!(artist);
    }
    Some(out)
}

fn fetch_pl_meta_call(state: &Value, tracks_resp: Value, lang: Lang) -> Reply {
    let mut params = vec![
        ("owner_id".into(), state["owner_id"].as_i64().unwrap_or(0).to_string()),
        ("playlist_id".into(), state["playlist_id"].as_i64().unwrap_or(0).to_string()),
    ];
    if let Some(k) = state["access_key"].as_str() {
        params.push(("access_key".into(), k.to_owned()));
    }
    let mut next = state.clone();
    next["tracks_resp"] = tracks_resp;
    call_vk_with_retry(api_spec("audio.getPlaylistById", params), "pl_meta", next, lang)
}

fn resume_pl_tracks(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(e) => return maybe_refresh(e, state, lang),
    };
    let page = state["page"].as_u64().unwrap_or(0);
    if page > 0 && pl_meta_cache_key(state).is_some() {
        let mut next = state.clone();
        next["op"] = json!("pl_meta_cache_read");
        next["tracks_resp"] = resp;
        next["lang"] = json!(lang_code(lang));
        return Ok(json!({
            "$call": {
                "method": "storage.get",
                "on_error": true,
                "params": {"area": "cache", "key": PL_META_CACHE_KEY},
                "state": next
            }
        }));
    }
    fetch_pl_meta_call(state, resp, lang)
}

fn resume_pl_meta_cache_read(state: &Value, v: &Value, lang: Lang) -> Reply {
    if v["error"].is_null()
        && let Some(key) = pl_meta_cache_key(state)
        && let Some(cached) = pl_meta_cache_lookup(&v["result"]["value"], &key)
    {
        return Ok(format_playlist_reply_with_cache(state, &state["tracks_resp"], None, Some(&cached)));
    }
    fetch_pl_meta_call(state, state["tracks_resp"].clone(), lang)
}

fn resume_pl_meta(state: &Value, v: &Value, lang: Lang) -> Reply {
    let meta = unwrap_http_reply(v).ok();
    let reply = format_playlist_reply(state, &state["tracks_resp"], meta.as_ref());
    if state["page"].as_u64().unwrap_or(0) == 0
        && reply["next_cursor"].is_string()
        && let Some(key) = pl_meta_cache_key(state)
        && let Some(raw_meta) = meta.as_ref()
        && let Some(entry) = sanitize_pl_meta_for_cache(
            raw_meta,
            state["uid"].as_i64().unwrap_or(0),
            state["is_album"] == true,
            HostAllowlist::global(),
        )
    {
        return Ok(json!({
            "$call": {
                "method": "storage.get",
                "on_error": true,
                "params": {"area": "cache", "key": PL_META_CACHE_KEY},
                "state": {
                    "op": "pl_meta_save_read",
                    "cache_key": key,
                    "entry": entry,
                    "reply": reply,
                    "lang": lang_code(lang)
                }
            }
        }));
    }
    Ok(reply)
}

fn resume_pl_meta_save_read(state: &Value, v: &Value, lang: Lang) -> Reply {
    let reply = state["reply"].clone();
    let Some(key) = state["cache_key"].as_str() else {
        return Ok(reply);
    };
    let existing = if v["error"].is_null() { &v["result"]["value"] } else { &Value::Null };
    let updated = pl_meta_cache_upsert(existing, key, state["entry"].clone());
    Ok(json!({
        "$call": {
            "method": "storage.set",
            "on_error": true,
            "params": {"area": "cache", "key": PL_META_CACHE_KEY, "value": updated},
            "state": {"op": "pl_meta_save_done", "reply": reply, "lang": lang_code(lang)}
        }
    }))
}

pub fn format_playlist_reply(state: &Value, tracks_resp: &Value, meta: Option<&Value>) -> Value {
    format_playlist_reply_with_cache(state, tracks_resp, meta, None)
}

fn format_playlist_reply_with_cache(
    state: &Value,
    tracks_resp: &Value,
    meta: Option<&Value>,
    cached_meta: Option<&Value>,
) -> Value {
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let uid = state["uid"].as_i64().unwrap_or(0);
    let page = state["page"].as_u64().unwrap_or(0) as u32;
    let mode = playback_mode(state);
    let is_album = state["is_album"] == true;
    let pl_id = state["pl_id"].as_str().unwrap_or_default();
    let lib = lib_from_state(state);

    let pl_obj = meta.and_then(|v| {
        if v["playlist"].is_object() {
            Some(&v["playlist"])
        } else if v["id"].is_number() {
            Some(v)
        } else {
            None
        }
    });
    let (title, artwork, year, album_artist, writable) = if let Some(obj) = pl_obj {
        (
            obj["title"].as_str().map(clean).unwrap_or_default(),
            mapping::extract_artwork(obj, allow),
            obj["year"].as_u64().and_then(|y| u16::try_from(y).ok()),
            obj["main_artists"]
                .as_array()
                .map(|arr| arr.iter().filter_map(|a| a["name"].as_str().map(clean)).collect::<Vec<_>>().join(", "))
                .filter(|s| !s.is_empty()),
            is_writable_vk_playlist_obj(obj, uid, is_album),
        )
    } else if let Some(c) = cached_meta {
        (
            c["title"].as_str().map(str::to_owned).unwrap_or_default(),
            c["artwork"].as_str().map(str::to_owned),
            c["year"].as_u64().and_then(|y| u16::try_from(y).ok()),
            c["artist"].as_str().map(str::to_owned),
            c["writable"] == true && !is_album,
        )
    } else {
        (String::new(), None, None, None, false)
    };
    let detail_id = state["detail_id"].as_str().filter(|s| !s.is_empty()).unwrap_or(pl_id);
    let safe_title: String = title.chars().take(512).collect();
    let override_info = (!title.is_empty()).then_some(AlbumOverride {
        id: pl_id,
        title: title.as_str(),
        artwork: artwork.as_deref(),
        year,
        artist: album_artist.as_deref(),
        is_album,
    });
    let total = tracks_resp["count"].as_u64().unwrap_or(0);
    let rows = vk_rows(tracks_resp);
    let base_idx = page.saturating_mul(PAGE_SIZE) as u16;
    let abs_base = u64::from(page).saturating_mul(u64::from(PAGE_SIZE));
    let items: Vec<Value> = rows
        .iter()
        .enumerate()
        .filter_map(|(i, x)| {
            let mut item = track_item_mode(
                x,
                caps,
                allow,
                membership(x, lib.as_ref()),
                Some(base_idx.saturating_add(i as u16 + 1)),
                override_info,
                mode,
            )?;
            if caps.playlist_edits
                && writable
                && !safe_title.is_empty()
                && !detail_id.is_empty()
                && item["kind"] == "track"
                && let Some(tid) = mapping::track_id_from_value(x)
            {
                let entry = format!("{}:{}:{}", tid.owner_id, tid.id, abs_base.saturating_add(i as u64));
                item["playlist_edit"]["remove"] = json!({
                    "playlist": detail_id,
                    "title": safe_title,
                    "entry": entry
                });
            }
            Some(item)
        })
        .collect();
    let more = !rows.is_empty() && u64::from(page.saturating_add(1).saturating_mul(PAGE_SIZE)) < total;
    let mut reply = json!({"items": items, "next_cursor": more.then(|| (page + 1).to_string())});
    apply_track_layout(&mut reply, grid_tracks(state), caps, !is_album);
    if page == 0 && caps.links {
        if let Some(obj) = pl_obj
            && let Some(item) = playlist_item(obj, caps, allow, Some(is_album), Some(uid))
        {
            let mut heading = json!({"title": item["title"]});
            if item["subtitle"].is_string() {
                heading["subtitle"] = item["subtitle"].clone();
            }
            if item["artwork"].is_string() {
                heading["artwork"] = item["artwork"].clone();
            }
            reply["heading"] = heading;
            if caps.subject {
                let mut subj = item;
                subj["open"] = json!(false);
                reply["subject"] = subj;
            }
        } else {
            let fallback = if is_album {
                caps.lang.text("Альбом", "Album")
            } else {
                caps.lang.text("Плейлист", "Playlist")
            };
            reply["heading"] = json!({"title": fallback});
        }
    }
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    reply
}

fn resume_artist_exec(state: &Value, v: &Value, lang: Lang) -> Reply {
    match unwrap_http_reply(v) {
        Ok(resp) if resp.is_object() => {
            let mut next = state.clone();
            next["artist_data"] = if resp["info"].is_object() { resp["info"].clone() } else { Value::Null };
            next["tracks_data"] = if resp["tracks"].is_object() || resp["tracks"].is_array() {
                resp["tracks"].clone()
            } else {
                Value::Null
            };
            let albums_val = if resp["albums"].is_object() || resp["albums"].is_array() {
                json!({"result": {"status": 200, "text": json!({"response": resp["albums"]}).to_string()}})
            } else {
                json!({"result": {"status": 200, "text": json!({"response": []}).to_string()}})
            };
            resume_artist_top_albums(&next, &albums_val, lang)
        }
        Err(VkError::AuthExpired) if state["refreshed"] != true => {
            maybe_refresh(VkError::AuthExpired, state, lang)
        }
        _ => {
            let artist_id = state["artist_id"].as_str().unwrap_or_default();
            let spec = api_spec("audio.getArtistById", vec![("artist_id".into(), artist_id.to_owned())]);
            call_vk_with_retry(spec, "artist_info", state.clone(), lang)
        }
    }
}

fn resume_artist_info(state: &Value, v: &Value, lang: Lang) -> Reply {
    let artist_data = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(VkError::AuthExpired) if state["refreshed"] != true => {
            return maybe_refresh(VkError::AuthExpired, state, lang);
        }
        Err(_) => Value::Null,
    };
    let artist_id = state["artist_id"].as_str().unwrap_or_default();
    let mut next = state.clone();
    next["artist_data"] = artist_data;
    let spec = api_spec(
        "audio.getAudiosByArtist",
        vec![("artist_id".into(), artist_id.to_owned()), ("offset".into(), "0".into()), ("count".into(), "10".into())],
    );
    call_vk_with_retry(spec, "artist_top_tracks", next, lang)
}

fn resume_artist_top_tracks(state: &Value, v: &Value, lang: Lang) -> Reply {
    let tracks_data = unwrap_http_reply(v).unwrap_or(Value::Null);
    let artist_id = state["artist_id"].as_str().unwrap_or_default();
    let mut next = state.clone();
    next["tracks_data"] = tracks_data;
    let spec = api_spec(
        "audio.getAlbumsByArtist",
        vec![("artist_id".into(), artist_id.to_owned()), ("offset".into(), "0".into()), ("count".into(), "10".into())],
    );
    call_vk_with_retry(spec, "artist_top_albums", next, lang)
}

fn resume_artist_top_albums(state: &Value, v: &Value, _lang: Lang) -> Reply {
    let albums_data = unwrap_http_reply(v).unwrap_or(Value::Null);
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let uid = state["uid"].as_i64().unwrap_or(0);
    let artist_id = state["artist_id"].as_str().unwrap_or_default();
    let mode = playback_mode(state);
    let lib = lib_from_state(state);
    let mut p = Page::default();
    let raw = &state["artist_data"];
    let a = if raw["artist"].is_object() { &raw["artist"] } else { raw };
    if let Some(mut item) = artist_item(a, allow)
        && caps.links
    {
        p.heading(item["title"].as_str().unwrap_or_default(), None, item["artwork"].as_str());
        if caps.subject {
            item["open"] = json!(false);
            p.subject(item);
        }
    }
    let tracks: Vec<Value> = vk_rows(&state["tracks_data"])
        .iter()
        .filter_map(|x| track_item_mode(x, caps, allow, membership(x, lib.as_ref()), None, None, mode))
        .collect();
    if !tracks.is_empty() {
        let label = caps.lang.text("Популярные треки", "Popular tracks");
        if caps.links {
            p.link(&format!("songs:{artist_id}"), label);
        }
        p.section(label, Layout::Rows, tracks);
    }
    let albums: Vec<Value> = vk_rows(&albums_data)
        .iter()
        .filter_map(|x| playlist_item(x, caps, allow, Some(true), Some(uid)))
        .collect();
    if !albums.is_empty() {
        let label = caps.lang.text("Релизы", "Releases");
        if caps.links {
            p.link(&format!("records:{artist_id}"), label);
        }
        p.section(label, Layout::Grid, albums);
    }
    let mut reply = p.finish(None);
    if caps.components && caps.links && caps.subject {
        apply_page_components(&mut reply, caps, "artist", true);
    }
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    Ok(reply)
}

fn resume_track_info(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(e) => return maybe_refresh(e, state, lang),
    };
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let mode = playback_mode(state);
    let lib = lib_from_state(state);
    let raw = resp.as_array().and_then(|arr| arr.first()).ok_or_else(|| VkError::NotFound.message(lang))?;
    let mut item = track_item_mode(raw, caps, allow, membership(raw, lib.as_ref()), None, None, mode)
        .ok_or_else(|| VkError::NotFound.message(lang))?;
    item["open"] = json!(false);
    let seed = state["track_seed"].as_str().unwrap_or_default().to_owned();
    let mut next = state.clone();
    next["subject_item"] = item;
    let spec = api_spec(
        "audio.getRecommendations",
        vec![("target_audio".into(), seed), ("offset".into(), "0".into()), ("count".into(), "10".into())],
    );
    call_vk_with_retry(spec, "track_similar", next, lang)
}

fn resume_track_similar(state: &Value, v: &Value, _lang: Lang) -> Reply {
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let mode = playback_mode(state);
    let lib = lib_from_state(state);
    let item = state["subject_item"].clone();
    let mut p = Page::default();
    if caps.links {
        p.heading(item["title"].as_str().unwrap_or_default(), item["subtitle"].as_str(), item["artwork"].as_str());
        if let Some(alb_id) = item["album_id"].as_str() {
            p.link(alb_id, caps.lang.text("Открыть альбом", "Open album"));
        }
        if caps.subject {
            p.subject(item);
        } else {
            p.section(caps.lang.text("Трек", "Track"), Layout::Rows, [item]);
        }
    } else {
        p.section(caps.lang.text("Трек", "Track"), Layout::Rows, [item]);
    }
    if let Ok(rec) = unwrap_http_reply(v) {
        let rows: Vec<Value> = vk_rows(&rec)
            .iter()
            .filter_map(|x| track_item_mode(x, caps, allow, membership(x, lib.as_ref()), None, None, mode))
            .collect();
        if !rows.is_empty() {
            p.section(caps.lang.text("Похожие треки", "Similar tracks"), Layout::Rows, rows);
        }
    }
    let mut reply = p.finish(None);
    if caps.components && caps.links && caps.subject {
        apply_page_components(&mut reply, caps, "artist", true);
    }
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    Ok(reply)
}

#[allow(clippy::too_many_arguments)]
fn start_search(query: &str, uid: i64, page: u32, caps: Caps, mode: PlaybackMode, grid: TrackLayout, my_lib: Value, cookie_keys: Value) -> Reply {
    let sequential = mode.to_state_value();
    if query.is_empty() || query.chars().count() > 512 || query.chars().any(char::is_control) {
        return Ok(json!({"items": [], "next_cursor": null}));
    }
    if matches!(query, "collection:" | "collection:shelves") && caps.links {
        return start_collection_shelf(page, query == "collection:shelves", uid, caps, mode, cookie_keys);
    }
    if let Some(target) = parse_link_or_id(query) {
        let id = match target {
            LinkTarget::Track(t) => t.to_item_id(),
            LinkTarget::Playlist(p) => p.to_item_id(),
            LinkTarget::Artist(a) => format!("artist:{a}"),
            LinkTarget::OwnerLibrary(o) => format!("owner:{o}"),
        };
        return start_detail(&id, uid, page, caps, mode, grid, my_lib, cookie_keys);
    }
    let prefixes = ["track:", "artist:", "album:", "playlist:", "lyrics:"];
    if let Some((prefix, rest)) = query.split_once(':')
        && prefixes.contains(&format!("{prefix}:").as_str())
    {
        return start_search_kind(prefix, rest.trim(), uid, page, caps, mode, grid, my_lib, cookie_keys, false);
    }
    if caps.links && page == 0 {
        let q_lit = serde_json::to_string(query).unwrap_or_else(|_| "\"\"".into());
        let code = format!(
            "return {{\"t\":API.audio.search({{\"q\":{q_lit},\"offset\":0,\"count\":6,\"auto_complete\":1}}),\"own\":API.audio.search({{\"q\":{q_lit},\"offset\":0,\"count\":30,\"search_own\":1}}),\"a\":API.audio.searchAlbums({{\"q\":{q_lit},\"offset\":0,\"count\":5}}),\"r\":API.audio.searchArtists({{\"q\":{q_lit},\"offset\":0,\"count\":5}}),\"p\":API.audio.searchPlaylists({{\"q\":{q_lit},\"offset\":0,\"count\":5}})}};"
        );
        let st = json!({
            "uid": uid, "query": query, "caps": caps_json(caps), "sequential": sequential,
            "my_lib": my_lib, "groups": {}, "cookie_keys": cookie_keys
        });
        return call_vk_with_retry(api_spec("execute", vec![("code".into(), code)]), "mixed_exec_done", st, caps.lang);
    }
    start_search_kind("track", query, uid, page, caps, mode, grid, my_lib, cookie_keys, false)
}

fn start_collection_shelf(cursor: u32, shelves: bool, uid: i64, caps: Caps, mode: PlaybackMode, cookie_keys: Value) -> Reply {
    let shelf_count: u32 = if shelves { 2 } else { 3 };
    let index = cursor % shelf_count;
    let shelf_page = cursor / shelf_count;
    let offset = shelf_page.saturating_mul(PAGE_SIZE);
    let (method, params) = match index {
        0 => (
            "audio.getPlaylists",
            vec![
                ("owner_id".into(), uid.to_string()),
                ("filters".into(), "owned,followed".into()),
                ("count".into(), PAGE_SIZE.to_string()),
                ("offset".into(), offset.to_string()),
            ],
        ),
        1 => (
            "audio.getPlaylists",
            vec![
                ("owner_id".into(), uid.to_string()),
                ("filters".into(), "albums".into()),
                ("count".into(), PAGE_SIZE.to_string()),
                ("offset".into(), offset.to_string()),
            ],
        ),
        _ => (
            "audio.get",
            vec![
                ("owner_id".into(), uid.to_string()),
                ("count".into(), PAGE_SIZE.to_string()),
                ("offset".into(), offset.to_string()),
            ],
        ),
    };
    let st = json!({
        "uid": uid,
        "coll_cursor": cursor,
        "coll_shelves": shelves,
        "coll_index": index,
        "coll_page": shelf_page,
        "caps": caps_json(caps),
        "sequential": mode.to_state_value(),
        "cookie_keys": cookie_keys
    });
    call_vk_with_retry(api_spec(method, params), "coll_shelf_done", st, caps.lang)
}

fn resume_coll_shelf(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(VkError::AuthExpired) if state["refreshed"] != true => {
            return maybe_refresh(VkError::AuthExpired, state, lang);
        }
        Err(e) => return Err(e.message(lang)),
    };
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let uid = state["uid"].as_i64().unwrap_or(0);
    let mode = playback_mode(state);
    let cursor = state["coll_cursor"].as_u64().unwrap_or(0) as u32;
    let shelves = state["coll_shelves"] == true;
    let index = state["coll_index"].as_u64().unwrap_or(0) as u32;
    let shelf_page = state["coll_page"].as_u64().unwrap_or(0) as u32;
    let shelf_count: u32 = if shelves { 2 } else { 3 };
    let rows = vk_rows(&resp);
    let total = resp["count"].as_u64().unwrap_or(0);
    let (title, layout, items): (&str, &str, Vec<Value>) = match index {
        0 => (
            caps.lang.text("Плейлисты", "Playlists"),
            "grid",
            rows.iter().filter_map(|x| playlist_item(x, caps, allow, Some(false), Some(uid))).collect(),
        ),
        1 => (
            caps.lang.text("Альбомы", "Albums"),
            "grid",
            rows.iter().filter_map(|x| playlist_item(x, caps, allow, Some(true), Some(uid))).collect(),
        ),
        _ => (
            caps.lang.text("Мои треки", "My tracks"),
            "rows",
            rows.iter().filter_map(|x| track_item_mode(x, caps, allow, Some(true), None, None, mode)).collect(),
        ),
    };
    let next_offset = u64::from(shelf_page.saturating_add(1).saturating_mul(PAGE_SIZE));
    let more = !rows.is_empty() && if total > 0 { next_offset < total } else { rows.len() as u64 == u64::from(PAGE_SIZE) };
    let next = if more {
        Some(cursor.saturating_add(shelf_count))
    } else if index + 1 < shelf_count {
        Some(index + 1)
    } else {
        None
    };
    if items.is_empty() {
        return match next {
            Some(n) => start_collection_shelf(n, shelves, uid, caps, mode, state["cookie_keys"].clone()),
            None => Ok(json!({"items": [], "next_cursor": null})),
        };
    }
    let mut reply = json!({
        "items": items,
        "sections": [{"start": 0, "layout": layout, "title": title}],
        "next_cursor": next.map(|n| n.to_string())
    });
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    Ok(reply)
}

const PLAYLIST_CHOICES_PAGE: u32 = 100;

fn start_playlist_choices(params: &Value, uid: i64, lang: Lang, cookie_keys: Value) -> Reply {
    let selection = &params["selection"];
    if selection["kind"] != "track" || VkTrackId::parse_item_id(selection["id"].as_str().unwrap_or_default()).is_none() {
        return Err("Invalid track.".into());
    }
    let offset = match &params["cursor"] {
        Value::Null => 0u32,
        Value::String(s) if !s.is_empty() && s.len() <= 6 && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse::<u32>().map_err(|_| "Invalid cursor.")?
        }
        _ => return Err("Invalid cursor.".into()),
    };
    let spec = api_spec(
        "audio.getPlaylists",
        vec![
            ("owner_id".into(), uid.to_string()),
            ("filters".into(), "owned".into()),
            ("count".into(), PLAYLIST_CHOICES_PAGE.to_string()),
            ("offset".into(), offset.to_string()),
        ],
    );
    let st = json!({
        "uid": uid,
        "offset": offset,
        "lang": lang_code(lang),
        "cookie_keys": cookie_keys
    });
    call_vk_with_retry(spec, "playlist_choices_done", st, lang)
}

fn resume_playlist_choices(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(e) => return maybe_refresh(e, state, lang),
    };
    let uid = state["uid"].as_i64().unwrap_or(0);
    let offset = state["offset"].as_u64().unwrap_or(0) as u32;
    let total = resp["count"].as_u64().unwrap_or(0);
    let rows = vk_rows(&resp);
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for pl in rows {
        if !is_writable_vk_playlist_obj(pl, uid, false) {
            continue;
        }
        let Some(pid_num) = pl["id"].as_i64().filter(|n| *n > 0) else {
            continue;
        };
        let title = clean(pl["title"].as_str().unwrap_or_default());
        if title.is_empty() {
            continue;
        }
        let pid = VkPlaylistId { owner_id: uid, id: pid_num, access_key: None, is_album: false };
        let id = pid.to_item_id();
        if !seen.insert(id.clone()) {
            continue;
        }
        let mut entry = json!({
            "id": id,
            "title": title.chars().take(512).collect::<String>()
        });
        if let Some(count) = pl["count"].as_u64() {
            entry["subtitle"] = json!(locale::tracks_count(count, lang).chars().take(128).collect::<String>());
        }
        items.push(entry);
        if items.len() >= PLAYLIST_CHOICES_PAGE as usize {
            break;
        }
    }
    let next_offset = u64::from(offset).saturating_add(rows.len() as u64);
    let more = !rows.is_empty()
        && if total > 0 {
            next_offset < total
        } else {
            rows.len() as u64 == u64::from(PLAYLIST_CHOICES_PAGE)
        };
    Ok(json!({
        "items": items,
        "next_cursor": more.then(|| next_offset.to_string())
    }))
}

fn parse_playlist_entry(raw: &str) -> Option<(i64, u64, u32)> {
    let mut parts = raw.split(':');
    let owner_id = parts.next()?.parse::<i64>().ok()?;
    let track_id = parts.next()?.parse::<u64>().ok().filter(|n| *n > 0)?;
    let abs_idx = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((owner_id, track_id, abs_idx))
}

fn playlist_edit_fail(code: &str) -> Value {
    json!({"ok": false, "error": code})
}

fn map_playlist_write_error(err: VkError) -> Value {
    match err {
        VkError::Api(7 | 15 | 200) => playlist_edit_fail("not_allowed"),
        VkError::Api(100 | 113 | 201) => playlist_edit_fail("unavailable"),
        VkError::RateLimited(_) => playlist_edit_fail("unavailable"),
        VkError::Network | VkError::NetworkCode(_) | VkError::InvalidResponse => playlist_edit_fail("uncertain"),
        VkError::NetworkStatus(s) if s >= 500 => playlist_edit_fail("uncertain"),
        _ => playlist_edit_fail("unavailable"),
    }
}

fn start_playlist_edit(params: &Value, uid: i64, lang: Lang, cookie_keys: Value) -> Reply {
    let selection = &params["selection"];
    if selection["kind"] != "track" {
        return Ok(playlist_edit_fail("not_allowed"));
    }
    let Some(tid) = selection["id"].as_str().and_then(VkTrackId::parse_item_id) else {
        return Ok(playlist_edit_fail("not_allowed"));
    };
    let Some(pl) = params["playlist"].as_str().and_then(VkPlaylistId::parse_item_id) else {
        return Ok(playlist_edit_fail("not_allowed"));
    };
    if uid <= 0 || pl.is_album || pl.owner_id != uid || pl.id <= 0 {
        return Ok(playlist_edit_fail("not_allowed"));
    }
    match params["op"].as_str() {
        Some("add") if params.get("entry").is_none() => {
            let spec = api_spec(
                "audio.addToPlaylist",
                vec![
                    ("owner_id".into(), uid.to_string()),
                    ("playlist_id".into(), pl.id.to_string()),
                    ("audio_ids".into(), format!("{}_{}", tid.owner_id, tid.id)),
                ],
            );
            let st = json!({
                "uid": uid,
                "playlist_id": pl.id,
                "track_owner": tid.owner_id,
                "track_id": tid.id,
                "cookie_keys": cookie_keys
            });
            call_vk_with_retry(spec, "playlist_edit_done", st, lang)
        }
        Some("remove") => {
            let Some((entry_owner, entry_id, abs_idx)) = params["entry"].as_str().and_then(parse_playlist_entry) else {
                return Ok(playlist_edit_fail("not_allowed"));
            };
            if entry_owner != tid.owner_id || entry_id != tid.id {
                return Ok(playlist_edit_fail("not_allowed"));
            }
            let spec = api_spec(
                "audio.get",
                vec![
                    ("owner_id".into(), uid.to_string()),
                    ("album_id".into(), pl.id.to_string()),
                    ("offset".into(), abs_idx.to_string()),
                    ("count".into(), "1".into()),
                ],
            );
            let st = json!({
                "uid": uid,
                "playlist_id": pl.id,
                "track_owner": tid.owner_id,
                "track_id": tid.id,
                "cookie_keys": cookie_keys
            });
            call_vk_with_retry(spec, "playlist_edit_verify", st, lang)
        }
        _ => Ok(playlist_edit_fail("not_allowed")),
    }
}

fn resume_playlist_edit_verify(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(VkError::AuthExpired) if state["refreshed"] != true => {
            return maybe_refresh(VkError::AuthExpired, state, lang);
        }
        Err(_) => return Ok(playlist_edit_fail("unavailable")),
    };
    let uid = state["uid"].as_i64().unwrap_or(0);
    let pid = state["playlist_id"].as_i64().unwrap_or(0);
    let track_owner = state["track_owner"].as_i64().unwrap_or(0);
    let track_id = state["track_id"].as_u64().unwrap_or(0);
    let Some(row) = vk_rows(&resp).first() else {
        return Ok(playlist_edit_fail("changed"));
    };
    if row["owner_id"].as_i64() != Some(track_owner) || row["id"].as_u64() != Some(track_id) {
        return Ok(playlist_edit_fail("changed"));
    }
    let spec = api_spec(
        "audio.removeFromPlaylist",
        vec![
            ("owner_id".into(), uid.to_string()),
            ("playlist_id".into(), pid.to_string()),
            ("audio_ids".into(), format!("{track_owner}_{track_id}")),
        ],
    );
    let next = json!({
        "uid": uid,
        "playlist_id": pid,
        "track_owner": track_owner,
        "track_id": track_id,
        "cookie_keys": state["cookie_keys"]
    });
    call_vk_with_retry(spec, "playlist_edit_done", next, lang)
}

fn resume_playlist_edit_done(state: &Value, v: &Value, lang: Lang) -> Reply {
    match unwrap_http_reply(v) {
        Ok(_) => Ok(json!({"ok": true})),
        Err(VkError::AuthExpired) if state["refreshed"] != true => maybe_refresh(VkError::AuthExpired, state, lang),
        Err(e) => Ok(map_playlist_write_error(e)),
    }
}

fn resume_mixed_exec(state: &Value, v: &Value, lang: Lang) -> Reply {
    let query = state["query"].as_str().unwrap_or_default().to_owned();
    let resp = match unwrap_http_reply(v) {
        Ok(r) if r.is_object() => r,
        Err(VkError::AuthExpired) if state["refreshed"] != true => {
            return maybe_refresh(VkError::AuthExpired, state, lang);
        }
        _ => {
            let spec = api_spec(
                "audio.search",
                vec![
                    ("q".into(), query),
                    ("offset".into(), "0".into()),
                    ("count".into(), "6".into()),
                    ("auto_complete".into(), "1".into()),
                ],
            );
            return call_vk_with_retry(spec, "mixed_tracks", state.clone(), lang);
        }
    };
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let uid = state["uid"].as_i64().unwrap_or(0);
    let mode = playback_mode(state);
    let mut lib = lib_from_state(state).unwrap_or_default();
    let own_ok = resp.get("own").is_some_and(|v| v.is_object() || v.is_array());
    if own_ok {
        lib.extend_from_owned_rows(vk_rows(&resp["own"]), uid);
    }
    let has_lib = own_ok || !lib.keys.is_empty() || !lib.fps.is_empty() || state["my_lib"].is_object();
    let lib_ref = has_lib.then_some(&lib);
    let mut groups = json!({});
    for (field, kind) in [("t", "track"), ("a", "album"), ("r", "artist"), ("p", "playlist")] {
        if resp.get(field).is_some_and(|v| v.is_object() || v.is_array()) {
            let items: Vec<Value> = vk_rows(&resp[field])
                .iter()
                .filter_map(|x| match kind {
                    "track" => track_item_mode(x, caps, allow, membership(x, lib_ref), None, None, mode),
                    "album" => playlist_item(x, caps, allow, Some(true), Some(uid)),
                    "artist" => artist_item(x, allow),
                    _ => playlist_item(x, caps, allow, Some(false), Some(uid)),
                })
                .collect();
            groups[kind] = Value::Array(items);
        }
    }
    Ok(finish_mixed(&groups, &query, caps))
}

fn resume_mixed_step(state: &Value, v: &Value, lang: Lang, kind: &str) -> Reply {
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let uid = state["uid"].as_i64().unwrap_or(0);
    let mode = playback_mode(state);
    let lib = lib_from_state(state);
    let mut groups = state["groups"].clone();
    match unwrap_http_reply(v) {
        Ok(resp) => {
            let items: Vec<Value> = vk_rows(&resp)
                .iter()
                .filter_map(|x| match kind {
                    "track" => track_item_mode(x, caps, allow, membership(x, lib.as_ref()), None, None, mode),
                    "album" => playlist_item(x, caps, allow, Some(true), Some(uid)),
                    "artist" => artist_item(x, allow),
                    _ => playlist_item(x, caps, allow, Some(false), Some(uid)),
                })
                .collect();
            groups[kind] = Value::Array(items);
        }
        Err(VkError::AuthExpired) if kind == "track" && state["refreshed"] != true => {
            return maybe_refresh(VkError::AuthExpired, state, lang);
        }
        Err(_) => (),
    }
    let query = state["query"].as_str().unwrap_or_default().to_owned();
    let (next_op, method) = match kind {
        "track" => ("mixed_albums", "audio.searchAlbums"),
        "album" => ("mixed_artists", "audio.searchArtists"),
        "artist" => ("mixed_playlists", "audio.searchPlaylists"),
        _ => return Ok(finish_mixed(&groups, &query, caps)),
    };
    let mut next = state.clone();
    next["groups"] = groups;
    let spec = api_spec(method, vec![("q".into(), query), ("offset".into(), "0".into()), ("count".into(), "5".into())]);
    call_vk_with_retry(spec, next_op, next, lang)
}

fn finish_mixed(groups: &Value, query: &str, caps: Caps) -> Value {
    let mut p = Page::default();
    let sections = [
        ("track", "Треки", "Tracks", Layout::Rows),
        ("album", "Альбомы", "Albums", Layout::Grid),
        ("artist", "Исполнители", "Artists", Layout::Grid),
        ("playlist", "Плейлисты", "Playlists", Layout::Grid),
    ];
    for (kind, ru, en, layout) in sections {
        let items = groups[kind].as_array().cloned().unwrap_or_default();
        if !items.is_empty() {
            let label = caps.lang.text(ru, en);
            let link_id = format!("find:{kind}:{query}");
            if link_id.chars().count() <= 256 {
                p.link(&link_id, label);
            }
            p.section(label, layout, items);
        }
    }
    let mut reply = p.finish(None);
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    reply
}

#[allow(clippy::too_many_arguments)]
fn start_search_kind(kind: &str, term: &str, uid: i64, page: u32, caps: Caps, mode: PlaybackMode, grid: TrackLayout, my_lib: Value, cookie_keys: Value, is_detail: bool) -> Reply {
    let sequential = mode.to_state_value();
    if term.is_empty() {
        let mut reply = json!({"items": [], "next_cursor": null});
        if caps.categories && !is_detail {
            reply["categories"] = locale::categories(caps.lang);
            reply["selected_category"] = json!(format!("{kind}:"));
        }
        return Ok(reply);
    }
    let (method, is_grid) = match kind {
        "track" | "lyrics" => ("audio.search", grid.to_state_value()),
        "album" => ("audio.searchAlbums", json!(true)),
        "artist" => ("audio.searchArtists", json!(true)),
        "playlist" => ("audio.searchPlaylists", json!(true)),
        _ => return Err("Unknown search category.".into()),
    };
    let mut params = vec![
        ("q".into(), term.to_owned()),
        ("offset".into(), page.saturating_mul(PAGE_SIZE).to_string()),
        ("count".into(), PAGE_SIZE.to_string()),
    ];
    match kind {
        "track" => params.push(("auto_complete".into(), "1".into())),
        "lyrics" => params.push(("lyrics".into(), "1".into())),
        _ => (),
    }
    let mut st = json!({
        "uid": uid, "kind": kind, "grid": is_grid, "page": page, "is_detail": is_detail,
        "caps": caps_json(caps), "sequential": sequential, "my_lib": my_lib, "cookie_keys": cookie_keys
    });
    if is_detail {
        let title: String = format!("{}: {term}", locale::search_category_label(kind, caps.lang))
            .chars()
            .take(64)
            .collect();
        st["detail_heading"] = json!(title);
    }
    if matches!(kind, "track" | "lyrics") && page == 0 {
        let q_lit = serde_json::to_string(term).unwrap_or_else(|_| "\"\"".into());
        let extra = if kind == "lyrics" { ",\"lyrics\":1" } else { ",\"auto_complete\":1" };
        let code = format!(
            "return {{\"main\":API.audio.search({{\"q\":{q_lit},\"offset\":0,\"count\":{PAGE_SIZE}{extra}}}),\"own\":API.audio.search({{\"q\":{q_lit},\"offset\":0,\"count\":40,\"search_own\":1}})}};"
        );
        st["fallback_spec"] = api_spec(method, params);
        return call_vk_with_retry(api_spec("execute", vec![("code".into(), code)]), "search_kind_exec_done", st, caps.lang);
    }
    call_vk_with_retry(api_spec(method, params), "search_kind_done", st, caps.lang)
}

fn resume_search_kind_exec(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) if r.is_object() && (r["main"].is_object() || r["main"].is_array()) => r,
        Err(VkError::AuthExpired) if state["refreshed"] != true => {
            return maybe_refresh(VkError::AuthExpired, state, lang);
        }
        _ => {
            if let Some(spec) = state.get("fallback_spec").filter(|s| s.is_object()) {
                return call_vk_with_retry(spec.clone(), "search_kind_done", state.clone(), lang);
            }
            return Err(VkError::InvalidResponse.message(lang));
        }
    };
    let uid = state["uid"].as_i64().unwrap_or(0);
    let mut lib = lib_from_state(state).unwrap_or_default();
    if resp.get("own").is_some_and(|o| o.is_object() || o.is_array()) {
        lib.extend_from_owned_rows(vk_rows(&resp["own"]), uid);
    }
    let mut next = state.clone();
    if !lib.keys.is_empty() || !lib.fps.is_empty() {
        next["my_lib"] = lib.to_cache_value();
    }
    let main_reply = json!({"result": {"status": 200, "text": json!({"response": resp["main"]}).to_string()}});
    resume_search_kind(&next, &main_reply, lang)
}

fn resume_search_kind(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(e) => return maybe_refresh(e, state, lang),
    };
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let uid = state["uid"].as_i64().unwrap_or(0);
    let kind = state["kind"].as_str().unwrap_or("track");
    let page = state["page"].as_u64().unwrap_or(0) as u32;
    let is_detail = state["is_detail"] == true;
    let mode = playback_mode(state);
    let lib = lib_from_state(state);
    let total = resp["count"].as_u64().unwrap_or(0);
    let rows = vk_rows(&resp);
    let items: Vec<Value> = rows
        .iter()
        .filter_map(|x| match kind {
            "album" => playlist_item(x, caps, allow, Some(true), Some(uid)),
            "playlist" => playlist_item(x, caps, allow, Some(false), Some(uid)),
            "artist" => artist_item(x, allow),
            _ => track_item_mode(x, caps, allow, membership(x, lib.as_ref()), None, None, mode),
        })
        .collect();
    let more = !rows.is_empty() && u64::from(page.saturating_add(1).saturating_mul(PAGE_SIZE)) < total;
    let mut reply = json!({"items": items, "next_cursor": more.then(|| (page + 1).to_string())});
    apply_track_layout(&mut reply, TrackLayout::from_value(&state["grid"]), caps, matches!(kind, "track" | "lyrics"));
    if is_detail {
        apply_detail_chrome(&mut reply, state, caps, page);
    } else if caps.categories {
        reply["categories"] = locale::categories(caps.lang);
        reply["selected_category"] = json!(format!("{kind}:"));
    }
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    Ok(reply)
}

fn start_metadata(params: &Value, mode: PlaybackMode, cookie_keys: Value) -> Reply {
    let sequential = mode.to_state_value();
    let caps = Caps::from_params(params);
    let ids = params["ids"].as_array().ok_or("Missing track IDs.")?;
    if !(1..=MAX_PLAYLIST_ITEMS as usize).contains(&ids.len()) {
        return Err("Expected 1 to 100 tracks.".into());
    }
    let parsed: Vec<Option<VkTrackId>> = ids.iter().map(|v| v.as_str().and_then(VkTrackId::parse_item_id)).collect();
    let pairs: Vec<String> = parsed.iter().flatten().map(VkTrackId::to_vk_param).collect();
    if pairs.is_empty() {
        return Ok(Value::Array(vec![Value::Null; ids.len()]));
    }
    let st = json!({"ids": ids, "caps": caps_json(caps), "sequential": sequential, "cookie_keys": cookie_keys});
    call_vk_with_retry(api_spec("audio.getById", vec![("audios".into(), pairs.join(","))]), "metadata_done", st, caps.lang)
}

fn resume_metadata(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(e) => return maybe_refresh(e, state, lang),
    };
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let mode = playback_mode(state);
    let rows = vk_rows(&resp);
    let liked = caps.known_liked.then_some(true);
    let ids = state["ids"].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut out = Vec::with_capacity(ids.len());
    for id_val in ids {
        let Some((tid, forced_seq)) = id_val.as_str().and_then(VkTrackId::parse_item_id_with_mode) else {
            out.push(Value::Null);
            continue;
        };
        let found = rows.iter().find(|r| r["owner_id"].as_i64() == Some(tid.owner_id) && r["id"].as_u64() == Some(tid.id));
        if let Some(raw) = found
            && let Some(meta) = stream_metadata(raw, caps, allow, liked, forced_seq.unwrap_or_else(|| mode.is_track_sequential(raw)))
        {
            let mut row = json!({"stream": meta});
            if !caps.stream_details {
                strip_stream_details(&mut row);
            }
            out.push(row);
        } else {
            out.push(Value::Null);
        }
    }
    Ok(Value::Array(out))
}

fn save_diag_and_err(diag: String, err: String, lang: Lang) -> Reply {
    Ok(json!({
        "$call": {
            "method": "storage.set",
            "on_error": true,
            "params": {"area": "cache", "key": RESOLVE_DIAG_KEY, "value": diag},
            "state": {"op": "emit_err", "error": err, "lang": lang_code(lang)}
        }
    }))
}

fn validate_stream_reply(meta: &Value, url: &str) -> Option<&'static str> {
    if url.len() > 8192 {
        return Some("url_len");
    }
    let Some((host, path)) = url.strip_prefix("https://").and_then(|s| s.split_once('/')) else {
        return Some("url_scheme");
    };
    if host.is_empty() || path.is_empty() || !path.bytes().all(|c| c.is_ascii_graphic() && !matches!(c, b'\\' | b'#')) {
        return Some("url_chars");
    }
    let valid_line = |s: &str, max: usize| {
        !s.trim().is_empty()
            && s.chars().count() <= max
            && !s.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    };
    for (k, lim) in [("title", 512), ("artist", 512), ("album", 512)] {
        if !meta[k].as_str().is_some_and(|s| valid_line(s, lim)) {
            return Some(match k {
                "title" => "title",
                "artist" => "artist",
                _ => "album",
            });
        }
    }
    for k in ["album_artist", "genre"] {
        if let Some(s) = meta[k].as_str()
            && !valid_line(s, 512)
        {
            return Some("extra_text");
        }
    }
    for k in ["artist_id", "album_id"] {
        if let Some(s) = meta[k].as_str()
            && (!valid_line(s, 256) || s.contains("://"))
        {
            return Some("entity_id");
        }
    }
    if !meta["duration_ms"].as_u64().is_some_and(|d| (1..=u64::from(u32::MAX)).contains(&d)) {
        return Some("duration_ms");
    }
    if !matches!(meta["extension"].as_str(), Some("mp3" | "flac" | "ogg" | "opus" | "wav" | "m4a" | "aac")) {
        return Some("extension");
    }
    None
}

#[cfg(test)]
fn start_resolve(params: &Value, mode: PlaybackMode, cookie_keys: Value) -> Reply {
    start_resolve_with_cover(params, mode, cookie_keys, CoverLookupMode::Off)
}

fn start_resolve_with_cover(
    params: &Value,
    mode: PlaybackMode,
    cookie_keys: Value,
    cover_mode: CoverLookupMode,
) -> Reply {
    let caps = Caps::from_params(params);
    let id_str = params["id"].as_str().ok_or("Missing track ID.")?;
    let (tid, forced_seq) = VkTrackId::parse_item_id_with_mode(id_str).ok_or("Invalid VK track ID.")?;
    let tid_label = format!("{}:{}", tid.owner_id, tid.id);
    let vk_param = tid.to_vk_param();
    let spec = api_spec("audio.getById", vec![("audios".into(), vk_param.clone())]);
    let st = json!({
        "caps": caps_json(caps),
        "sequential": mode.to_state_value(),
        "forced_seq": forced_seq,
        "tid_label": tid_label,
        "vk_param": vk_param,
        "cover_lookup": cover_mode.as_str(),
        "cookie_keys": cookie_keys
    });
    if cover_mode != CoverLookupMode::Off {
        return Ok(json!({
            "$call": {
                "method": "storage.get",
                "on_error": true,
                "params": {"area": "cache", "key": COVER_CACHE_KEY},
                "state": {"op": "resolve_cover_cache", "replay_spec": spec, "next": st, "lang": lang_code(caps.lang)}
            }
        }));
    }
    emit_resolve_diag_then_fetch(spec, st, tid_label, forced_seq, mode, caps.lang)
}

fn emit_resolve_diag_then_fetch(
    spec: Value,
    st: Value,
    tid_label: String,
    forced_seq: Option<bool>,
    mode: PlaybackMode,
    lang: Lang,
) -> Reply {
    // Record only non-secret attempt info (no URL, token, cookie, or access_key).
    let diag = format!("try={tid_label} seq={forced_seq:?} mode={mode:?}");
    Ok(json!({
        "$call": {
            "method": "storage.set",
            "on_error": true,
            "params": {"area": "cache", "key": RESOLVE_DIAG_KEY, "value": diag},
            "state": {"op": "after_resolve_diag", "replay_spec": spec, "next": st, "lang": lang_code(lang)}
        }
    }))
}

fn resume_resolve_cover_cache(state: &Value, v: &Value, lang: Lang) -> Reply {
    let mut next = state["next"].clone();
    let spec = state["replay_spec"].clone();
    let tid_label = next["tid_label"].as_str().unwrap_or("?").to_owned();
    let forced_seq = next["forced_seq"].as_bool();
    let mode = playback_mode(&next);
    if v["error"].is_null()
        && let Some(hit) = cover_cache_lookup(&v["result"]["value"], &cover_cache_key(&tid_label))
    {
        if let Some(url) = hit {
            next["cached_cover"] = json!(url);
        }
        next["cover_lookup"] = json!("off");
        next["cover_searched"] = json!(true);
    }
    emit_resolve_diag_then_fetch(spec, next, tid_label, forced_seq, mode, lang)
}

fn is_timeout_or_denied(v: &Value) -> bool {
    v.get("error").is_some_and(|e| {
        e["message"].as_str() == Some("network access denied")
            || e["code"].as_str() == Some("network_disabled")
    })
}

fn finish_resolve_with_cover(state: &Value, lang: Lang) -> Reply {
    let mut next = state["next_resolve"].clone();
    next["cover_searched"] = json!(true);
    if let Some(url) = state["found_cover"].as_str().filter(|s| !s.is_empty()) {
        next["cached_cover"] = json!(url);
    }
    let vk_param = next["vk_param"].as_str().unwrap_or_default().to_owned();
    let spec = api_spec("audio.getById", vec![("audios".into(), vk_param)]);
    call_vk_with_retry(spec, "resolve_done", next, lang)
}

fn save_cover_and_finish(state: &Value, found: Option<String>, lang: Lang) -> Reply {
    let mut next = state.clone();
    next["found_cover"] = found.as_ref().map(|u| json!(u)).unwrap_or(Value::Null);
    Ok(json!({
        "$call": {
            "method": "storage.get",
            "on_error": true,
            "params": {"area": "cache", "key": COVER_CACHE_KEY},
            "state": {
                "op": "resolve_cover_save_read",
                "cover_key": state["cover_key"],
                "found_cover": next["found_cover"],
                "next_resolve": state["next_resolve"],
                "lang": lang_code(lang)
            }
        }
    }))
}

fn resume_resolve_cover_save_read(state: &Value, v: &Value, lang: Lang) -> Reply {
    let key = state["cover_key"].as_str().unwrap_or_default();
    let found = state["found_cover"].as_str();
    let existing = if v["error"].is_null() { &v["result"]["value"] } else { &Value::Null };
    let updated = cover_cache_upsert(existing, key, found);
    Ok(json!({
        "$call": {
            "method": "storage.set",
            "on_error": true,
            "params": {"area": "cache", "key": COVER_CACHE_KEY, "value": updated},
            "state": {
                "op": "resolve_cover_save_done",
                "found_cover": state["found_cover"],
                "next_resolve": state["next_resolve"],
                "lang": lang_code(lang)
            }
        }
    }))
}

fn cover_query_from_state(state: &Value) -> TrackQuery<'_> {
    TrackQuery {
        artist: state["artist"].as_str().unwrap_or_default(),
        title: state["title"].as_str().unwrap_or_default(),
        album: state["album"].as_str().filter(|s| !s.is_empty()),
        duration_s: state["duration_s"].as_u64().filter(|s| *s > 0),
    }
}

fn resume_resolve_cover_vk(state: &Value, v: &Value, lang: Lang) -> Reply {
    if is_timeout_or_denied(v) {
        return finish_resolve_with_cover(state, lang);
    }
    let query = cover_query_from_state(state);
    if let Ok(resp) = unwrap_http_reply(v)
        && let Some(url) = pick_vk_album_cover(&resp, &query, HostAllowlist::global())
    {
        return save_cover_and_finish(state, Some(url), lang);
    }
    if CoverLookupMode::from_state(&state["cover_mode"]) == CoverLookupMode::VkAndWeb
        && let Some(q) = state["query"].as_str()
    {
        let mut next = state.clone();
        next["op"] = json!("resolve_cover_itunes");
        next["lang"] = json!(lang_code(lang));
        return Ok(itunes_search_call(q, next));
    }
    save_cover_and_finish(state, None, lang)
}

fn resume_resolve_cover_itunes(state: &Value, v: &Value, lang: Lang) -> Reply {
    if is_timeout_or_denied(v) {
        return finish_resolve_with_cover(state, lang);
    }
    let query = cover_query_from_state(state);
    if v["error"].is_null()
        && v["result"]["status"].as_u64() == Some(200)
        && let Some(text) = v["result"]["text"].as_str()
        && let Ok(parsed) = serde_json::from_str::<Value>(text)
        && let Some(url) = pick_itunes_cover(&parsed, &query, HostAllowlist::global())
    {
        return save_cover_and_finish(state, Some(url), lang);
    }
    if let Some(q) = state["query"].as_str() {
        let mut next = state.clone();
        next["op"] = json!("resolve_cover_deezer");
        next["lang"] = json!(lang_code(lang));
        return Ok(deezer_search_call(q, next));
    }
    save_cover_and_finish(state, None, lang)
}

fn resume_resolve_cover_deezer(state: &Value, v: &Value, lang: Lang) -> Reply {
    if is_timeout_or_denied(v) {
        return finish_resolve_with_cover(state, lang);
    }
    let query = cover_query_from_state(state);
    let found = if v["error"].is_null() && v["result"]["status"].as_u64() == Some(200) {
        v["result"]["text"]
            .as_str()
            .and_then(|t| serde_json::from_str::<Value>(t).ok())
            .and_then(|parsed| pick_deezer_cover(&parsed, &query, HostAllowlist::global()))
    } else {
        None
    };
    save_cover_and_finish(state, found, lang)
}

fn save_diag_and_unavailable(diag: String) -> Reply {
    Ok(json!({
        "$call": {
            "method": "storage.set",
            "on_error": true,
            "params": {"area": "cache", "key": RESOLVE_DIAG_KEY, "value": diag},
            "state": {"op": "emit_reply", "reply": {"unavailable": true}}
        }
    }))
}

fn resume_resolve(state: &Value, v: &Value, lang: Lang) -> Reply {
    let tid_label = state["tid_label"].as_str().unwrap_or("?");
    let mode = playback_mode(state);
    let forced_seq = state["forced_seq"].as_bool();
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(e) => {
            if e == VkError::AuthExpired && state["refreshed"] != true && state["replay"].is_object() {
                return maybe_refresh(e, state, lang);
            }
            let diag = format!("err_vk={e:?} track={tid_label} mode={mode:?}");
            return save_diag_and_err(diag, e.message(lang), lang);
        }
    };
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let Some(raw) = vk_rows(&resp).first() else {
        return save_diag_and_unavailable(format!("unavailable=empty_rows track={tid_label} mode={mode:?}"));
    };
    let sequential = forced_seq.unwrap_or_else(|| mode.is_track_sequential(raw));
    if let Some(c) = raw["content_restricted"].as_u64().filter(|c| *c > 0) {
        return save_diag_and_unavailable(format!("unavailable=restricted:{c} track={tid_label} seq={sequential}"));
    }
    let Some((url, ext)) = resolve_audio_url(raw) else {
        let url_len = raw["url"].as_str().map_or(0, str::len);
        let url_ext = raw["url"].as_str().and_then(mapping::extension_from_url).unwrap_or("none");
        let streams = raw["audio_streams"].as_array().map_or(0, Vec::len);
        return save_diag_and_unavailable(format!(
            "unavailable=no_mp3 track={tid_label} seq={sequential} url_len={url_len} ext={url_ext} streams={streams}"
        ));
    };
    let Some(host) = url_host(&url) else {
        return save_diag_and_unavailable(format!("unavailable=no_host track={tid_label} seq={sequential}"));
    };
    if !allow.allows_network(host) {
        let diag = format!("err_host={host} track={tid_label} seq={sequential}");
        let msg = if lang.is_ru() {
            format!("ВК вернул аудио с хоста {host}, которого нет в списке разрешений plugin.json.")
        } else {
            format!("VK returned audio from unlisted host {host}; add it to plugin.json permissions.")
        };
        return save_diag_and_err(diag, msg, lang);
    }
    let Some(mut meta) = stream_metadata(raw, caps, allow, None, sequential) else {
        return save_diag_and_unavailable(format!("unavailable=no_meta track={tid_label} seq={sequential}"));
    };
    // Omit raw VK `artwork` from `resolve` so honeyamp (`playback.rs:216`) keeps the cover
    // already displayed in the playlist/library row instead of overwriting it with VK's placeholder.
    // Only attach a looked-up cover when the track itself has no real VK artwork.
    if let Some(m) = meta.as_object_mut() {
        m.remove("artwork");
    }
    let has_vk_art = mapping::extract_artwork(raw, allow).is_some();
    if !has_vk_art {
        if let Some(cached) = state["cached_cover"].as_str().and_then(|u| mapping::allowed_artwork_url(u, allow)) {
            meta["artwork"] = json!(cached);
        } else {
            let cover_mode = CoverLookupMode::from_state(&state["cover_lookup"]);
            if cover_mode != CoverLookupMode::Off
                && state["cover_searched"] != true
                && state["vk_param"].as_str().is_some_and(|s| !s.is_empty())
            {
                let artist = mapping::artist_names(raw);
                let title = mapping::track_title(raw);
                let album = raw["album"]["title"].as_str().map(clean).filter(|s| !s.is_empty());
                let duration_s = raw["duration"].as_u64().filter(|s| *s > 0);
                if let Some(q) = search_query(&artist, &title) {
                    let mut next_resolve = state.clone();
                    if let Some(obj) = next_resolve.as_object_mut() {
                        obj.remove("replay");
                    }
                    let lookup_state = json!({
                        "cover_key": cover_cache_key(tid_label),
                        "cover_mode": cover_mode.as_str(),
                        "artist": artist,
                        "title": title,
                        "album": album,
                        "duration_s": duration_s,
                        "query": q,
                        "next_resolve": next_resolve,
                        "cookie_keys": state["cookie_keys"]
                    });
                    // Signed audio URL is intentionally NOT placed in state; after lookup finishes,
                    // `audio.getById` runs again to retrieve a fresh URL.
                    let spec = api_spec("audio.searchAlbums", vec![("q".into(), q), ("count".into(), "8".into())]);
                    return call_vk_with_retry(spec, "resolve_cover_vk", lookup_state, lang);
                }
            }
        }
    }
    meta["extension"] = json!(ext);
    if let Some(bad_field) = validate_stream_reply(&meta, &url) {
        let diag = format!("err_valid={bad_field} track={tid_label} host={host} seq={sequential}");
        return save_diag_and_err(diag, format!("Invalid stream field: {bad_field}."), lang);
    }
    if !sequential {
        // In Range/ETag mode, verify the CDN node via `http.probe_audio` before promising seeking.
        // Leave the temporary signed URL out of `state`; honeyamp echoes it back in `result.url`.
        let next = json!({
            "op": "resolve_probed",
            "meta": meta,
            "tid_label": tid_label,
            "host": host,
            "stream_details": caps.stream_details,
            "lang": lang_code(lang)
        });
        return Ok(probe_audio_call(&url, next));
    }
    meta["url"] = json!(url);
    let mut reply = json!({"stream": meta});
    if !caps.stream_details {
        strip_stream_details(&mut reply);
    }
    Ok(reply)
}

fn resume_resolve_probed(state: &Value, v: &Value, lang: Lang) -> Reply {
    let tid_label = state["tid_label"].as_str().unwrap_or("?");
    let host = state["host"].as_str().unwrap_or("?");
    if let Some(err) = v.get("error").filter(|e| e.is_object()) {
        let vk_err = VkError::from_host_error(err);
        let diag = format!("err_probe_call={vk_err:?} track={tid_label} host={host}");
        return save_diag_and_err(diag, vk_err.message(lang), lang);
    }
    let result = &v["result"];
    let url = result["url"].as_str().ok_or_else(|| VkError::InvalidResponse.message(lang))?;
    let seekable = result["seekable"].as_bool().unwrap_or(false);
    if !seekable {
        let reason = result["reason"].as_str().unwrap_or("unknown");
        let diag = format!("err_probe_not_seekable reason={reason} track={tid_label} host={host}");
        let msg = lang
            .text(
                "Узел CDN ВК не поддерживает перемотку Range/ETag. Переключите «Режим перемотки» на «Буферизованный» или «Авто».",
                "VK CDN node does not support Range/ETag seeking. Switch playback mode to Buffered or Auto.",
            )
            .to_owned();
        return save_diag_and_err(diag, msg, lang);
    }
    let mut meta = state["meta"].clone();
    meta["url"] = json!(url);
    if let Some(m) = meta.as_object_mut() {
        m.remove("sequential");
    }
    let mut reply = json!({"stream": meta});
    if state["stream_details"] != true {
        strip_stream_details(&mut reply);
    }
    Ok(reply)
}

#[cfg(test)]
pub(crate) fn collect_radio_items(
    rows: &[Value],
    caps: Caps,
    allow: &HostAllowlist,
    sequential: bool,
    emit_limit: usize,
    tag_mode: bool,
) -> (Vec<Value>, u32) {
    let mode = if sequential { PlaybackMode::Sequential } else { PlaybackMode::Seekable };
    collect_radio_items_mode(rows, caps, allow, mode, emit_limit, tag_mode)
}

pub(crate) fn collect_radio_items_mode(
    rows: &[Value],
    caps: Caps,
    allow: &HostAllowlist,
    mode: PlaybackMode,
    emit_limit: usize,
    tag_mode: bool,
) -> (Vec<Value>, u32) {
    let mut items = Vec::new();
    let mut consumed = 0u32;
    let mut fallback: Option<(u32, Value)> = None;
    for raw in rows {
        consumed += 1;
        let sequential = mode.is_track_sequential(raw);
        if let Some(tid) = mapping::track_id_from_value(raw)
            && raw["content_restricted"].as_u64().is_none_or(|c| c == 0)
            && let Some(meta) = stream_metadata(raw, caps, allow, None, sequential)
        {
            let id = if tag_mode { tid.to_radio_item_id(sequential) } else { tid.to_item_id() };
            let entry = json!({"id": id, "stream": meta});
            if is_playable_track(raw) {
                items.push(entry);
                if items.len() >= emit_limit {
                    break;
                }
            } else if fallback.is_none() {
                fallback = Some((consumed, entry));
            }
        }
    }
    if items.is_empty()
        && let Some((idx, entry)) = fallback
    {
        return (vec![entry], idx);
    }
    (items, consumed)
}

enum RadioKind {
    Recom { seed: Option<String> },
    Mix { mix_id: String },
}

struct RadioCursor {
    kind: RadioKind,
    offset: u32,
    fetch_count: u32,
    emit_limit: usize,
    next_base: String,
    mode: Option<bool>,
}

fn parse_radio_cursor(cursor: &str) -> Result<RadioCursor, String> {
    if let Some(mix_id) = cursor.strip_prefix("start:mix:") {
        if !valid_mix_id(mix_id) {
            return Err("Invalid mix ID.".into());
        }
        return Ok(RadioCursor {
            kind: RadioKind::Mix { mix_id: mix_id.to_owned() },
            offset: 0,
            fetch_count: RADIO_FETCH_COUNT,
            emit_limit: 1,
            next_base: format!("mix:{mix_id}"),
            mode: None,
        });
    }
    if let Some(rest) = cursor.strip_prefix("mix:") {
        let (body, mode) = match rest.rsplit_once(':') {
            Some((b, "r")) => (b, Some(false)),
            Some((b, "s")) => (b, Some(true)),
            _ => (rest, None),
        };
        let (mix_id, off_s) = body.rsplit_once(':').ok_or("Invalid mix cursor.")?;
        if !valid_mix_id(mix_id) {
            return Err("Invalid mix ID.".into());
        }
        let offset = off_s.parse::<u32>().map_err(|_| "Invalid mix cursor.")?;
        return Ok(RadioCursor {
            kind: RadioKind::Mix { mix_id: mix_id.to_owned() },
            offset,
            fetch_count: RADIO_FETCH_COUNT,
            emit_limit: RADIO_MAX_EMIT,
            next_base: format!("mix:{mix_id}"),
            mode,
        });
    }
    if cursor == "start:recom" {
        return Ok(RadioCursor {
            kind: RadioKind::Recom { seed: None },
            offset: 0,
            fetch_count: RADIO_FETCH_COUNT,
            emit_limit: 1,
            next_base: "recom".into(),
            mode: None,
        });
    }
    if let Some(rest) = cursor.strip_prefix("recom:") {
        let (off_s, mode) = match rest.rsplit_once(':') {
            Some((o, "r")) => (o, Some(false)),
            Some((o, "s")) => (o, Some(true)),
            _ => (rest, None),
        };
        let offset = off_s.parse::<u32>().map_err(|_| "Invalid radio cursor.")?;
        return Ok(RadioCursor {
            kind: RadioKind::Recom { seed: None },
            offset,
            fetch_count: RADIO_FETCH_COUNT,
            emit_limit: RADIO_MAX_EMIT,
            next_base: "recom".into(),
            mode,
        });
    }
    if let Some(s) = cursor.strip_prefix("start:track:") {
        let (tid, _) = VkTrackId::parse_item_id_with_mode(&format!("track:{s}"))
            .or_else(|| VkTrackId::parse_vk_pair(s).map(|t| (t, None)))
            .ok_or("Invalid radio seed.")?;
        let pair = format!("{}_{}", tid.owner_id, tid.id);
        return Ok(RadioCursor {
            kind: RadioKind::Recom { seed: Some(pair.clone()) },
            offset: 0,
            fetch_count: RADIO_FETCH_COUNT,
            emit_limit: 1,
            next_base: format!("seed:{pair}"),
            mode: None,
        });
    }
    if let Some(rest) = cursor.strip_prefix("seed:") {
        let (body, mode) = match rest.rsplit_once(':') {
            Some((b, "r")) => (b, Some(false)),
            Some((b, "s")) => (b, Some(true)),
            _ => (rest, None),
        };
        let (s, off_s) = body.rsplit_once(':').ok_or("Invalid radio cursor.")?;
        let tid = VkTrackId::parse_vk_pair(s).ok_or("Invalid radio cursor.")?;
        let offset = off_s.parse::<u32>().map_err(|_| "Invalid radio cursor.")?;
        let pair = format!("{}_{}", tid.owner_id, tid.id);
        return Ok(RadioCursor {
            kind: RadioKind::Recom { seed: Some(pair.clone()) },
            offset,
            fetch_count: RADIO_FETCH_COUNT,
            emit_limit: RADIO_MAX_EMIT,
            next_base: format!("seed:{pair}"),
            mode,
        });
    }
    Err("Invalid radio cursor.".into())
}

fn start_radio(params: &Value, mode: PlaybackMode, cookie_keys: Value) -> Reply {
    let sequential = mode.to_state_value();
    let caps = Caps::from_params(params);
    let cursor = params["cursor"].as_str().ok_or("Missing radio cursor.")?;
    let RadioCursor { kind, offset, fetch_count, emit_limit, next_base, mode: cursor_mode } = parse_radio_cursor(cursor)?;
    let st = json!({
        "is_start": cursor.starts_with("start:"),
        "is_recom_start": cursor == "start:recom",
        "offset": offset, "fetch_count": fetch_count, "emit_limit": emit_limit, "next_base": next_base,
        "cursor_mode": cursor_mode, "caps": caps_json(caps), "sequential": sequential, "cookie_keys": cookie_keys
    });
    match kind {
        RadioKind::Recom { seed } => {
            let mut vk_params = vec![("offset".into(), offset.to_string()), ("count".into(), fetch_count.to_string())];
            if let Some(s) = seed {
                vk_params.push(("target_audio".into(), s));
            }
            call_vk_with_retry(api_spec("audio.getRecommendations", vk_params), "radio_done", st, caps.lang)
        }
        RadioKind::Mix { mix_id } => {
            let mut vk_params = vec![("count".into(), fetch_count.to_string())];
            if let Some((group, opt, _, _)) = locale::mood_option(&mix_id) {
                vk_params.push(("mix_id".into(), "general".into()));
                vk_params.push(("options".into(), json!({ group: [opt] }).to_string()));
            } else {
                vk_params.push(("mix_id".into(), mix_id));
            }
            call_vk_with_retry(api_spec("audio.getStreamMixAudios", vk_params), "radio_mix_done", st, caps.lang)
        }
    }
}

fn resume_radio_mix(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(VkError::AuthExpired) if state["refreshed"] != true => {
            return maybe_refresh(VkError::AuthExpired, state, lang);
        }
        Err(e) => {
            let offset = state["offset"].as_u64().unwrap_or(0);
            let fetch_count = state["fetch_count"].as_u64().unwrap_or(RADIO_FETCH_COUNT as u64);
            let diag = format!("mix=err:{}", diag_err_code(&e));
            let mut next = state.clone();
            next["mix_diag"] = json!(diag);
            let spec = api_spec(
                "audio.getRecommendations",
                vec![("offset".into(), offset.to_string()), ("count".into(), fetch_count.to_string())],
            );
            return call_vk_with_retry(spec, "radio_mix_fallback", next, lang);
        }
    };
    let caps = Caps::from_params(&state["caps"]);
    let rows = vk_rows(&resp);
    if rows.is_empty() && state["is_start"] == true {
        let spec = api_spec(
            "audio.getRecommendations",
            vec![("offset".into(), "0".into()), ("count".into(), RADIO_FETCH_COUNT.to_string())],
        );
        let mut next = state.clone();
        next["mix_diag"] = json!("mix=empty");
        return call_vk_with_retry(spec, "radio_mix_fallback", next, lang);
    }
    let next_base = state["next_base"].as_str().unwrap_or("recom");
    finish_radio_reply(state, rows, caps, lang, next_base, state["cursor_mode"].as_bool())
}

fn resume_radio_mix_fallback(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(e) => return Err(e.message(lang)),
    };
    let caps = Caps::from_params(&state["caps"]);
    let rows = vk_rows(&resp);
    let reply = finish_radio_reply(state, rows, caps, lang, "recom", None)?;
    if let Some(diag) = state["mix_diag"].as_str() {
        return save_cat_diag_then(diag.to_owned(), "after_cat_diag_reply", json!({"reply": reply}), lang);
    }
    Ok(reply)
}

fn finish_radio_reply(
    state: &Value,
    rows: &[Value],
    caps: Caps,
    lang: Lang,
    next_base: &str,
    _cursor_mode: Option<bool>,
) -> Reply {
    let allow = HostAllowlist::global();
    let mode = playback_mode(state);
    let is_start = state["is_start"] == true;
    let emit_limit = state["emit_limit"]
        .as_u64()
        .unwrap_or(RADIO_MAX_EMIT as u64)
        .min(RADIO_MAX_EMIT as u64) as usize;
    let offset = state["offset"].as_u64().unwrap_or(0) as u32;
    let fetch_count = state["fetch_count"].as_u64().unwrap_or(RADIO_FETCH_COUNT as u64) as u32;

    let (items, consumed) = collect_radio_items_mode(rows, caps, allow, mode, emit_limit, mode == PlaybackMode::Auto);
    if is_start && items.is_empty() {
        return Err(lang
            .text(
                "ВК не вернул доступных треков для запуска рекомендаций.",
                "VK returned no playable tracks to start recommendations.",
            )
            .into());
    }
    let next_offset = offset.saturating_add(consumed);
    let has_more = !items.is_empty()
        && consumed > 0
        && ((consumed as usize) < rows.len() || rows.len() >= fetch_count as usize)
        && next_offset < 1000;
    let mut reply = json!({"items": items, "next_cursor": has_more.then(|| format!("{next_base}:{next_offset}"))});
    if !caps.stream_details {
        strip_stream_details(&mut reply);
    }
    Ok(reply)
}

fn resume_radio(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(e) => return maybe_refresh(e, state, lang),
    };
    let caps = Caps::from_params(&state["caps"]);
    let rows = vk_rows(&resp);
    if rows.is_empty() && state["is_recom_start"] == true {
        // Fallback 1: retry with cached `user_id` if available, else seed from user's own tracks.
        return Ok(json!({
            "$call": {
                "method": "storage.get",
                "on_error": true,
                "params": {"area": "cache", "key": UID_CACHE_KEY},
                "state": {
                    "op": "radio_fallback_nouid",
                    "orig": state,
                    "lang": lang_code(lang)
                }
            }
        }));
    }
    let next_base = state["next_base"].as_str().unwrap_or("recom");
    finish_radio_reply(state, rows, caps, lang, next_base, state["cursor_mode"].as_bool())
}

fn resume_radio_nouid(state: &Value, v: &Value, lang: Lang) -> Reply {
    let orig = state["orig"].clone();
    let Some(uid) = (if v["error"].is_null() { v["result"]["value"].as_i64() } else { None }) else {
        let caps = Caps::from_params(&orig["caps"]);
        return finish_radio_reply(&orig, &[], caps, lang, "recom", None);
    };
    let spec = api_spec(
        "audio.get",
        vec![("owner_id".into(), uid.to_string()), ("offset".into(), "0".into()), ("count".into(), "5".into())],
    );
    call_vk_with_retry(spec, "radio_fallback_mine", json!({"orig": orig, "cookie_keys": orig["cookie_keys"]}), lang)
}

fn resume_radio_mine(state: &Value, v: &Value, lang: Lang) -> Reply {
    let orig = state["orig"].clone();
    let caps = Caps::from_params(&orig["caps"]);
    let Ok(resp) = unwrap_http_reply(v) else {
        return finish_radio_reply(&orig, &[], caps, lang, "recom", None);
    };
    let Some(seed_tid) = vk_rows(&resp).iter().find_map(mapping::track_id_from_value) else {
        return finish_radio_reply(&orig, &[], caps, lang, "recom", None);
    };
    let seed_pair = format!("{}_{}", seed_tid.owner_id, seed_tid.id);
    let spec = api_spec(
        "audio.getRecommendations",
        vec![
            ("target_audio".into(), seed_pair.clone()),
            ("offset".into(), "0".into()),
            ("count".into(), RADIO_FETCH_COUNT.to_string()),
        ],
    );
    let next = json!({"orig": orig, "seed_pair": seed_pair, "cookie_keys": orig["cookie_keys"]});
    call_vk_with_retry(spec, "radio_fallback_seed", next, lang)
}

fn start_radio_track(params: &Value, mode: PlaybackMode, cookie_keys: Value) -> Reply {
    let caps = Caps::from_params(params);
    let raw_id = params["track_id"].as_str().ok_or("Missing track ID.")?;
    let (tid, _) = VkTrackId::parse_item_id_with_mode(raw_id)
        .or_else(|| VkTrackId::parse_vk_pair(raw_id).map(|t| (t, None)))
        .ok_or("Invalid track ID.")?;
    let pair = format!("{}_{}", tid.owner_id, tid.id);
    let skip_seed = params["skip_seed"] == true;
    let st = json!({
        "seed_owner": tid.owner_id,
        "seed_id": tid.id,
        "seed_pair": pair,
        "skip_seed": skip_seed,
        "offset": 0,
        "page_attempt": 0,
        "caps": caps_json(caps),
        "sequential": mode.to_state_value(),
        "cookie_keys": cookie_keys
    });
    let vk_params = vec![
        ("target_audio".into(), pair),
        ("offset".into(), "0".into()),
        ("count".into(), RADIO_FETCH_COUNT.to_string()),
    ];
    call_vk_with_retry(api_spec("audio.getRecommendations", vk_params), "radio_start_done", st, caps.lang)
}

fn resume_radio_start(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(e) => return maybe_refresh(e, state, lang),
    };
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let mode = playback_mode(state);
    let rows = vk_rows(&resp);
    let skip_seed = state["skip_seed"] == true;
    let seed_owner = state["seed_owner"].as_i64().unwrap_or(0);
    let seed_id = state["seed_id"].as_u64().unwrap_or(0);
    let offset = state["offset"].as_u64().unwrap_or(0) as u32;
    let page_attempt = state["page_attempt"].as_u64().unwrap_or(0) as u32;
    let seed_pair = state["seed_pair"].as_str().unwrap_or_default();

    let leading_skipped = if skip_seed {
        rows.iter()
            .take_while(|row| {
                row["owner_id"].as_i64() == Some(seed_owner) && row["id"].as_u64() == Some(seed_id)
            })
            .count()
    } else {
        0
    };
    let (items, consumed) = collect_radio_items_mode(
        &rows[leading_skipped..],
        caps,
        allow,
        mode,
        1,
        mode == PlaybackMode::Auto,
    );
    if items.is_empty() {
        if skip_seed && page_attempt == 0 && rows.len() >= RADIO_FETCH_COUNT as usize {
            let next_offset = offset.saturating_add(rows.len() as u32);
            let mut next = state.clone();
            next["offset"] = json!(next_offset);
            next["page_attempt"] = json!(1);
            let vk_params = vec![
                ("target_audio".into(), seed_pair.to_owned()),
                ("offset".into(), next_offset.to_string()),
                ("count".into(), RADIO_FETCH_COUNT.to_string()),
            ];
            return call_vk_with_retry(api_spec("audio.getRecommendations", vk_params), "radio_start_done", next, lang);
        }
        return Err(lang
            .text(
                "Не удалось подобрать рекомендации для этого трека.",
                "No recommendations found for this track.",
            )
            .into());
    }
    let consumed_total = offset.saturating_add(leading_skipped as u32).saturating_add(consumed);
    let remaining_in_batch = (leading_skipped + consumed as usize) < rows.len();
    let has_more = (remaining_in_batch || rows.len() >= RADIO_FETCH_COUNT as usize) && consumed_total < 1000;
    let mut reply = json!({
        "items": items,
        "next_cursor": has_more.then(|| format!("seed:{seed_pair}:{consumed_total}"))
    });
    if !caps.stream_details {
        strip_stream_details(&mut reply);
    }
    Ok(reply)
}

fn resume_radio_seed(state: &Value, v: &Value, lang: Lang) -> Reply {
    let orig = &state["orig"];
    let caps = Caps::from_params(&orig["caps"]);
    let rows_val = unwrap_http_reply(v).unwrap_or(Value::Null);
    let rows = vk_rows(&rows_val);
    let seed_pair = state["seed_pair"].as_str().unwrap_or_default();
    let next_base = format!("seed:{seed_pair}");
    finish_radio_reply(orig, rows, caps, lang, &next_base, None)
}

export!(handle);

#[cfg(test)]
mod tests;
