mod locale;
mod mapping;
mod vk;

use honeyamp_plugin_sdk::source::{Layout, Navigation, Page};
use honeyamp_plugin_sdk::{Request, Value, export};
use locale::Lang;
use mapping::{
    AlbumOverride, Caps, HostAllowlist, LinkTarget, VkPlaylistId, VkTrackId, artist_item, clean, like_actions,
    parse_link_or_id, playlist_item, resolve_audio_url, stream_metadata, strip_stream_details, track_item, url_host,
    valid_artist_id,
};
use serde_json::json;
use std::collections::HashSet;
use vk::{
    VkError, api_spec, exchange_token_call, probe_audio_call, replay_api_spec, secrets_remove_access_call,
    secrets_set_call, unwrap_exchange_reply, unwrap_http_reply,
};

const PAGE_SIZE: u32 = 24;
const MAX_PLAYLIST_ITEMS: u32 = 100;
const UID_CACHE_KEY: &str = "vk_uid";
const MY_TRACKS_CACHE_KEY: &str = "my_tracks";

type Reply = Result<Value, String>;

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

fn action_run(params: &Value) -> Reply {
    let action = params["action"].as_str().ok_or("Missing action.")?;
    let lang = default_lang();
    match action {
        "check" => call_vk_with_retry(api_spec("users.get", vec![]), "check_user", json!({}), lang),
        "like" | "unlike" => start_like(&params["context"]["selection"], action == "like", lang),
        _ => Err("Unknown action.".into()),
    }
}

fn lang_code(lang: Lang) -> &'static str {
    if lang.is_ru() { "ru" } else { "en" }
}

fn lang_from_state(state: &Value) -> Lang {
    Lang::from_locale(state["lang"].as_str())
}

fn start_like(selection: &Value, add: bool, lang: Lang) -> Reply {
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
        let spec = api_spec(method, params);
        let state = json!({
            "op": "like_done",
            "lang": lang_code(lang),
            "add": add,
            "update": update,
            "invalidate_tracks": true,
            "replay": spec,
            "refreshed": false
        });
        return replay_api_spec(&state["replay"], lang, state);
    }
    if let Some(pl) = VkPlaylistId::parse_item_id(id_str) {
        // First read cached UID so we never accidentally delete the user's own playlist.
        let state = json!({
            "op": "like_pl_uid",
            "lang": lang_code(lang),
            "add": add,
            "update": update,
            "owner_id": pl.owner_id,
            "playlist_id": pl.id,
            "access_key": pl.access_key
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

fn interface_call(v: &Value) -> Reply {
    let iface = v["interface"].as_str().unwrap_or_default();
    let method = v["method"].as_str().ok_or("Missing method.")?;
    let params = &v["params"];
    if !params.is_object() {
        return Err("Expected params object.".into());
    }
    let op = match (iface, method) {
        ("honeyamp.music-source", "describe") => "describe",
        ("honeyamp.music-source", "browse") => "browse",
        ("honeyamp.music-source", "detail") => "detail",
        ("honeyamp.music-source", "search") => "search",
        ("honeyamp.playback", "resolve") => "resolve",
        ("honeyamp.playback", "metadata") => "metadata",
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
    state["replay"] = spec;
    state["refreshed"] = json!(false);
    replay_api_spec(&state["replay"], lang, state)
}

/// Handle `sign_in_required` or VK error 5 by removing the stale `access` token,
/// exchanging saved cookies at `login.vk.ru/?act=web_token`, saving the new `access` token
/// via `secrets.set`, and replaying the original request once.
fn maybe_refresh(err: VkError, state: &Value, lang: Lang) -> Reply {
    if matches!(err, VkError::NotSignedIn | VkError::AuthExpired)
        && state["refreshed"] != true
        && state["replay"].is_object()
    {
        let mut after_save = state.clone();
        after_save["refreshed"] = json!(true);
        let remove_state = json!({"op": "after_remove_access", "next": after_save, "lang": lang_code(lang)});
        return Ok(secrets_remove_access_call(remove_state));
    }
    Err(err.message(lang))
}

fn resume(v: &Value) -> Reply {
    let state = &v["state"];
    let op = state["op"].as_str().unwrap_or_default();
    let lang = lang_from_state(state);

    match op {
        "emit_reply" => Ok(state["reply"].clone()),
        "after_remove_access" => {
            let ex_state = json!({"op": "after_exchange", "next": state["next"], "lang": lang_code(lang)});
            Ok(exchange_token_call(ex_state))
        }
        "after_exchange" => {
            let (token, uid) = unwrap_exchange_reply(v).map_err(|e| e.message(lang))?;
            let mut next = state["next"].clone();
            if let Some(u) = uid {
                next["uid"] = json!(u);
            }
            let set_state = json!({"op": "after_set_access", "next": next, "lang": lang_code(lang)});
            Ok(secrets_set_call(&token, set_state))
        }
        "after_set_access" => {
            let next = &state["next"];
            if let Some(uid) = next["uid"].as_i64() {
                // Save non-secret UID in cache before replaying the VK request.
                return Ok(json!({
                    "$call": {
                        "method": "storage.set",
                        "on_error": true,
                        "params": {"area": "cache", "key": UID_CACHE_KEY, "value": uid},
                        "state": {"op": "after_save_uid", "next": next, "lang": lang_code(lang)}
                    }
                }));
            }
            replay_api_spec(&next["replay"], lang, next.clone())
        }
        "after_save_uid" => {
            let next = &state["next"];
            replay_api_spec(&next["replay"], lang, next.clone())
        }
        "after_settings" => after_settings(&state["source_op"], &state["params"], &v["result"]),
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
        "after_my_tracks_cache" => {
            let cached = if v["error"].is_null() {
                parse_cached_my_tracks(&v["result"]["value"])
            } else {
                None
            };
            let mut next = state.clone();
            next["my_keys"] = cached.map_or(Value::Null, |keys| {
                Value::Array(keys.into_iter().map(|(o, i)| json!([o, i])).collect())
            });
            dispatch_after_cache(&next)
        }
        "check_user" => {
            let resp = match unwrap_http_reply(v) {
                Ok(data) => data,
                Err(e) => return maybe_refresh(e, state, lang),
            };
            let user = resp.as_array().and_then(|arr| arr.first()).ok_or_else(|| VkError::InvalidResponse.message(lang))?;
            let uid = user["id"].as_i64().filter(|n| *n > 0).ok_or_else(|| VkError::InvalidResponse.message(lang))?;
            let name = format!(
                "{} {}",
                user["first_name"].as_str().unwrap_or_default().trim(),
                user["last_name"].as_str().unwrap_or_default().trim()
            )
            .trim()
            .to_owned();
            let sub_state = json!({"op": "check_sub", "uid": uid, "name": name, "lang": lang_code(lang)});
            call_vk_with_retry(api_spec("combo.getLastMusicSubscription", vec![]), "check_sub", sub_state, lang)
        }
        "check_sub" => {
            let uid = state["uid"].as_i64().unwrap_or(0);
            let name = state["name"].as_str().unwrap_or_default();
            let sub = unwrap_http_reply(v)
                .ok()
                .and_then(|r| {
                    r["is_active"]
                        .as_bool()
                        .or_else(|| r["active"].as_bool())
                        .or_else(|| r["status"].as_str().map(|s| s == "active" || s == "trial"))
                });
            let sub_text = match sub {
                Some(true) => lang.text("подписка активна", "subscription active"),
                Some(false) => lang.text(
                    "без подписки (доступность треков зависит от ВК)",
                    "no active subscription (track availability depends on VK)",
                ),
                None => lang.text("статус подписки неизвестен", "subscription status unknown"),
            };
            let msg = if lang.is_ru() {
                format!("Аккаунт ВК распознан: {name} (ID {uid}), {sub_text}.")
            } else {
                format!("VK account recognized: {name} (ID {uid}), {sub_text}.")
            };
            Ok(json!({
                "$call": {
                    "method": "storage.set",
                    "on_error": true,
                    "params": {"area": "cache", "key": UID_CACHE_KEY, "value": uid},
                    "state": {"op": "emit_reply", "reply": {"message": msg}}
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
            let pid = state["playlist_id"].as_u64().unwrap_or(0);
            let mut params = vec![("owner_id".into(), owner_id.to_string()), ("playlist_id".into(), pid.to_string())];
            if let Some(key) = state["access_key"].as_str() {
                params.push(("access_key".into(), key.to_owned()));
            }
            let method = if add { "audio.followPlaylist" } else { "audio.deletePlaylist" };
            let next_state = json!({
                "op": "like_done",
                "lang": lang_code(lang),
                "add": add,
                "update": state["update"] == true,
                "invalidate_tracks": false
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
        "home_playlists" => resume_home_playlists(state, v, lang),
        "home_albums" => resume_home_albums(state, v, lang),
        "home_tracks" => resume_home_tracks(state, v, lang),
        "tracks_page" => resume_tracks_page(state, v, lang),
        "playlists_page" => resume_playlists_page(state, v, lang),
        "recs_page" => resume_recs_page(state, v, lang),
        "pl_tracks" => resume_pl_tracks(state, v, lang),
        "pl_meta" => resume_pl_meta(state, v, lang),
        "artist_info" => resume_artist_info(state, v, lang),
        "artist_top_tracks" => resume_artist_top_tracks(state, v, lang),
        "artist_top_albums" => resume_artist_top_albums(state, v, lang),
        "track_info" => resume_track_info(state, v, lang),
        "track_similar" => resume_track_similar(state, v, lang),
        "coll_playlists" => resume_coll_playlists(state, v, lang),
        "coll_tracks" => resume_coll_tracks(state, v, lang),
        "mixed_tracks" => resume_mixed_step(state, v, lang, "track"),
        "mixed_albums" => resume_mixed_step(state, v, lang, "album"),
        "mixed_artists" => resume_mixed_step(state, v, lang, "artist"),
        "mixed_playlists" => resume_mixed_step(state, v, lang, "playlist"),
        "search_kind_done" => resume_search_kind(state, v, lang),
        "metadata_done" => resume_metadata(state, v, lang),
        "resolve_done" => resume_resolve(state, v, lang),
        "resolve_probed" => resume_resolve_probed(state, v),
        "radio_done" => resume_radio(state, v, lang),
        _ => Err("Unknown continuation.".into()),
    }
}

fn after_settings(source_op: &Value, params: &Value, settings: &Value) -> Reply {
    let caps = Caps::from_params(params);
    let sequential = !settings["seekable-streams"].as_bool().unwrap_or(false);
    match source_op.as_str().unwrap_or_default() {
        "describe" => Ok(describe(params, settings)),
        "metadata" => start_metadata(params, caps, sequential),
        "resolve" => start_resolve(params, caps, sequential),
        "radio" => start_radio(params, caps, sequential),
        op @ ("browse" | "detail" | "search") => {
            let state = json!({
                "op": "after_uid",
                "source_op": op,
                "params": params,
                "sequential": sequential,
                "lang": lang_code(caps.lang)
            });
            Ok(json!({
                "$call": {
                    "method": "storage.get",
                    "on_error": true,
                    "params": {"area": "cache", "key": UID_CACHE_KEY},
                    "state": state
                }
            }))
        }
        _ => Err("Unknown operation.".into()),
    }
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
    let mut next = state.clone();
    call_vk_with_retry(api_spec("users.get", vec![]), "after_uid_user", std::mem::take(&mut next), lang)
}

fn dispatch_with_uid(state: &Value) -> Reply {
    let source_op = state["source_op"].as_str().unwrap_or_default();
    let params = &state["params"];
    let needs_cache = matches!(source_op, "detail" | "search") || (source_op == "browse" && params["tab"] == "explore");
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

fn parse_cursor(cursor: &Value) -> Result<u32, String> {
    match cursor {
        Value::Null => Ok(0),
        Value::String(s) if !s.is_empty() && s.len() <= 9 && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse::<u32>().map_err(|_| "Invalid cursor.".into())
        }
        _ => Err("Invalid cursor.".into()),
    }
}

fn parse_cached_my_tracks(value: &Value) -> Option<HashSet<(i64, u64)>> {
    let arr = value["keys"].as_array()?;
    let mut keys = HashSet::with_capacity(arr.len());
    for pair in arr {
        let oid = pair[0].as_i64()?;
        let id = pair[1].as_u64()?;
        keys.insert((oid, id));
    }
    Some(keys)
}

fn keys_from_state(state: &Value) -> Option<HashSet<(i64, u64)>> {
    let arr = state["my_keys"].as_array()?;
    let mut keys = HashSet::with_capacity(arr.len());
    for pair in arr {
        let oid = pair[0].as_i64()?;
        let id = pair[1].as_u64()?;
        keys.insert((oid, id));
    }
    Some(keys)
}

fn membership(raw: &Value, my_keys: Option<&HashSet<(i64, u64)>>) -> Option<bool> {
    let keys = my_keys?;
    Some(keys.contains(&(raw["owner_id"].as_i64()?, raw["id"].as_u64()?)))
}

fn dispatch_after_cache(state: &Value) -> Reply {
    let source_op = state["source_op"].as_str().unwrap_or_default();
    let params = &state["params"];
    let caps = Caps::from_params(params);
    let uid = state["uid"].as_i64().ok_or("Missing user ID.")?;
    let page = parse_cursor(&params["cursor"])?;
    let sequential = state["sequential"].as_bool().unwrap_or(true);
    let my_keys = state["my_keys"].clone();

    match source_op {
        "browse" => start_browse(params["tab"].as_str().unwrap_or("home"), uid, page, caps, sequential, my_keys),
        "detail" => start_detail(params["id"].as_str().ok_or("Missing item ID.")?, uid, page, caps, sequential, my_keys),
        "search" => start_search(params["query"].as_str().unwrap_or_default().trim(), uid, page, caps, sequential, my_keys),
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
    descriptor
}

pub fn build_home_page(caps: Caps, playlists: Vec<Value>, albums: Vec<Value>, recent_tracks: Vec<Value>) -> Value {
    let mut p = Page::default();
    p.section(
        caps.lang.text("Радио", "Radio"),
        Layout::Rows,
        [json!({
            "id": "vk-recom",
            "kind": "station",
            "title": caps.lang.text("Рекомендации ВК (VK Микс)", "VK Recommendations (VK Mix)"),
            "play": true,
            "open": false,
            "radio_cursor": "start:recom"
        })],
    );
    if !playlists.is_empty() {
        let title = caps.lang.text("Мои плейлисты", "My playlists");
        if caps.links {
            p.link("tab:library-playlists", title);
        }
        p.section(title, Layout::Grid, playlists);
    }
    if !albums.is_empty() {
        let title = caps.lang.text("Сохранённые альбомы", "Saved albums");
        if caps.links {
            p.link("tab:library-albums", title);
        }
        if caps.liked_sections {
            p.liked_section(title, Layout::Grid, albums);
        } else {
            p.section(title, Layout::Grid, albums);
        }
    }
    if !recent_tracks.is_empty() {
        let title = caps.lang.text("Недавно добавленные треки", "Recently added tracks");
        if caps.links {
            p.link("tab:library-tracks", title);
        }
        if caps.liked_sections {
            p.liked_section(title, Layout::Rows, recent_tracks);
        } else {
            p.section(title, Layout::Rows, recent_tracks);
        }
    }
    let mut reply = p.finish(None);
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    reply
}

fn start_browse(tab: &str, uid: i64, page: u32, caps: Caps, sequential: bool, my_keys: Value) -> Reply {
    match tab {
        "home" => {
            if page != 0 {
                return Err("Invalid cursor.".into());
            }
            let spec = api_spec(
                "audio.getPlaylists",
                vec![
                    ("owner_id".into(), uid.to_string()),
                    ("filters".into(), "owned,followed".into()),
                    ("count".into(), "8".into()),
                    ("offset".into(), "0".into()),
                ],
            );
            let st = json!({"uid": uid, "caps": caps_json(caps), "sequential": sequential});
            call_vk_with_retry(spec, "home_playlists", st, caps.lang)
        }
        "library-tracks" => {
            let spec = api_spec(
                "audio.get",
                vec![
                    ("owner_id".into(), uid.to_string()),
                    ("offset".into(), page.saturating_mul(PAGE_SIZE).to_string()),
                    ("count".into(), PAGE_SIZE.to_string()),
                ],
            );
            let st = json!({
                "uid": uid, "page": page, "all_liked": true, "caps": caps_json(caps), "sequential": sequential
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
            let st = json!({"uid": uid, "page": page, "force_album": is_album, "caps": caps_json(caps)});
            call_vk_with_retry(spec, "playlists_page", st, caps.lang)
        }
        "explore" => {
            let spec = api_spec(
                "audio.getRecommendations",
                vec![
                    ("user_id".into(), uid.to_string()),
                    ("offset".into(), page.saturating_mul(PAGE_SIZE).to_string()),
                    ("count".into(), PAGE_SIZE.to_string()),
                ],
            );
            let st = json!({"uid": uid, "page": page, "caps": caps_json(caps), "sequential": sequential, "my_keys": my_keys});
            call_vk_with_retry(spec, "recs_page", st, caps.lang)
        }
        _ => Err("Unknown tab.".into()),
    }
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
        "known_liked": caps.known_liked
    })
}

fn resume_home_playlists(state: &Value, v: &Value, lang: Lang) -> Reply {
    let caps = Caps::from_params(&state["caps"]);
    let uid = state["uid"].as_i64().unwrap_or(0);
    let allow = HostAllowlist::global();
    let playlists = match unwrap_http_reply(v) {
        Ok(resp) => resp["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| playlist_item(x, caps, allow, Some(false), Some(uid)))
            .collect::<Vec<_>>(),
        Err(VkError::NotSignedIn | VkError::AuthExpired) if state["refreshed"] != true => {
            return maybe_refresh(VkError::AuthExpired, state, lang);
        }
        Err(_) => Vec::new(),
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
    let next = json!({"uid": uid, "caps": state["caps"], "sequential": state["sequential"], "playlists": playlists});
    call_vk_with_retry(spec, "home_albums", next, lang)
}

fn resume_home_albums(state: &Value, v: &Value, lang: Lang) -> Reply {
    let caps = Caps::from_params(&state["caps"]);
    let uid = state["uid"].as_i64().unwrap_or(0);
    let allow = HostAllowlist::global();
    let albums = unwrap_http_reply(v)
        .ok()
        .map(|resp| {
            resp["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| playlist_item(x, caps, allow, Some(true), Some(uid)))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let spec = api_spec(
        "audio.get",
        vec![("owner_id".into(), uid.to_string()), ("count".into(), "12".into()), ("offset".into(), "0".into())],
    );
    let next = json!({
        "uid": uid, "caps": state["caps"], "sequential": state["sequential"],
        "playlists": state["playlists"], "albums": albums
    });
    call_vk_with_retry(spec, "home_tracks", next, lang)
}

fn resume_home_tracks(state: &Value, v: &Value, _lang: Lang) -> Reply {
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let sequential = state["sequential"].as_bool().unwrap_or(true);
    let tracks = unwrap_http_reply(v)
        .ok()
        .map(|resp| {
            resp["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| track_item(x, caps, allow, Some(true), None, None, sequential))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let playlists = state["playlists"].as_array().cloned().unwrap_or_default();
    let albums = state["albums"].as_array().cloned().unwrap_or_default();
    Ok(build_home_page(caps, playlists, albums, tracks))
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
    let sequential = state["sequential"].as_bool().unwrap_or(true);
    let keys = keys_from_state(state);
    let total = resp["count"].as_u64().unwrap_or(0);
    let rows = resp["items"].as_array().map(Vec::as_slice).unwrap_or_default();
    let items: Vec<Value> = rows
        .iter()
        .filter_map(|x| {
            let liked = if all_liked { Some(true) } else { membership(x, keys.as_ref()) };
            track_item(x, caps, allow, liked, None, None, sequential)
        })
        .collect();
    let more = !rows.is_empty() && u64::from(page.saturating_add(1).saturating_mul(PAGE_SIZE)) < total;
    let mut reply = json!({"items": items, "next_cursor": more.then(|| (page + 1).to_string())});
    if all_liked && caps.liked_collection {
        reply["liked_collection"] = json!(true);
    }
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    // Cache full library IDs when small enough so playlists/search show accurate hearts without extra calls.
    if all_liked && page == 0 && total == rows.len() as u64 && total <= 1000 {
        let pairs: Vec<Value> = rows
            .iter()
            .filter_map(|r| Some(json!([r["owner_id"].as_i64()?, r["id"].as_u64()?])))
            .collect();
        return Ok(json!({
            "$call": {
                "method": "storage.set",
                "on_error": true,
                "params": {"area": "cache", "key": MY_TRACKS_CACHE_KEY, "value": {"keys": pairs}},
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
    let rows = resp["items"].as_array().map(Vec::as_slice).unwrap_or_default();
    let items: Vec<Value> = rows.iter().filter_map(|x| playlist_item(x, caps, allow, force_album, Some(uid))).collect();
    let more = !rows.is_empty() && u64::from(page.saturating_add(1).saturating_mul(PAGE_SIZE)) < total;
    let mut reply = json!({"items": items, "layout": "grid", "next_cursor": more.then(|| (page + 1).to_string())});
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
    let sequential = state["sequential"].as_bool().unwrap_or(true);
    let keys = keys_from_state(state);
    let rows = resp["items"].as_array().map(Vec::as_slice).unwrap_or_default();
    let items: Vec<Value> = rows
        .iter()
        .filter_map(|x| track_item(x, caps, allow, membership(x, keys.as_ref()), None, None, sequential))
        .collect();
    let more = rows.len() >= PAGE_SIZE as usize;
    let mut reply = json!({"items": items, "next_cursor": more.then(|| (page + 1).to_string())});
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    Ok(reply)
}

fn start_detail(id: &str, uid: i64, page: u32, caps: Caps, sequential: bool, my_keys: Value) -> Reply {
    if let Some(tab) = id.strip_prefix("tab:") {
        return start_browse(tab, uid, page, caps, sequential, my_keys);
    }
    if let Some(rest) = id.strip_prefix("find:") {
        let (kind, term) = rest.split_once(':').ok_or("Invalid search link.")?;
        return start_search_kind(kind, term, uid, page, caps, sequential, my_keys);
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
        let st = json!({"uid": uid, "page": page, "all_liked": false, "caps": caps_json(caps), "sequential": sequential, "my_keys": my_keys});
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
        let st = json!({"uid": uid, "page": page, "force_album": true, "caps": caps_json(caps)});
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
        let st = json!({
            "uid": uid, "page": page, "all_liked": owner_id == uid, "caps": caps_json(caps),
            "sequential": sequential, "my_keys": my_keys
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
            "uid": uid, "page": page, "pl_id": pl.to_item_id(), "owner_id": pl.owner_id,
            "playlist_id": pl.id, "access_key": pl.access_key, "is_album": pl.is_album,
            "caps": caps_json(caps), "sequential": sequential, "my_keys": my_keys
        });
        return call_vk_with_retry(api_spec("audio.get", params), "pl_tracks", st, caps.lang);
    }
    if let Some(track) = VkTrackId::parse_item_id(id) {
        let spec = api_spec("audio.getById", vec![("audios".into(), track.to_vk_param())]);
        let st = json!({
            "uid": uid, "track_seed": format!("{}_{}", track.owner_id, track.id),
            "caps": caps_json(caps), "sequential": sequential, "my_keys": my_keys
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
            let st = json!({"uid": uid, "page": page, "all_liked": false, "caps": caps_json(caps), "sequential": sequential, "my_keys": my_keys});
            return call_vk_with_retry(spec, "tracks_page", st, caps.lang);
        }
        let spec = api_spec("audio.getArtistById", vec![("artist_id".into(), artist_id.to_owned())]);
        let st = json!({"uid": uid, "artist_id": artist_id, "caps": caps_json(caps), "sequential": sequential, "my_keys": my_keys});
        return call_vk_with_retry(spec, "artist_info", st, caps.lang);
    }
    Err("Unknown item ID.".into())
}

fn resume_pl_tracks(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(e) => return maybe_refresh(e, state, lang),
    };
    let page = state["page"].as_u64().unwrap_or(0) as u32;
    if page == 0 {
        let mut params = vec![
            ("owner_id".into(), state["owner_id"].as_i64().unwrap_or(0).to_string()),
            ("playlist_id".into(), state["playlist_id"].as_u64().unwrap_or(0).to_string()),
        ];
        if let Some(k) = state["access_key"].as_str() {
            params.push(("access_key".into(), k.to_owned()));
        }
        let mut next = state.clone();
        next["tracks_resp"] = resp;
        return call_vk_with_retry(api_spec("audio.getPlaylistById", params), "pl_meta", next, lang);
    }
    Ok(format_playlist_reply(state, &resp, None))
}

fn resume_pl_meta(state: &Value, v: &Value, _lang: Lang) -> Reply {
    let meta = unwrap_http_reply(v).ok();
    Ok(format_playlist_reply(state, &state["tracks_resp"], meta.as_ref()))
}

fn format_playlist_reply(state: &Value, tracks_resp: &Value, meta: Option<&Value>) -> Value {
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let uid = state["uid"].as_i64().unwrap_or(0);
    let page = state["page"].as_u64().unwrap_or(0) as u32;
    let sequential = state["sequential"].as_bool().unwrap_or(true);
    let is_album = state["is_album"] == true;
    let pl_id = state["pl_id"].as_str().unwrap_or_default();
    let keys = keys_from_state(state);

    let pl_obj = meta.and_then(|v| {
        if v["playlist"].is_object() {
            Some(&v["playlist"])
        } else if v["id"].is_number() {
            Some(v)
        } else {
            None
        }
    });
    let title = pl_obj.and_then(|v| v["title"].as_str()).map(clean).unwrap_or_default();
    let artwork = pl_obj.and_then(|v| mapping::extract_artwork(v, allow));
    let year = pl_obj.and_then(|v| v["year"].as_u64()).and_then(|y| u16::try_from(y).ok());
    let album_artist = pl_obj.and_then(|v| {
        v["main_artists"]
            .as_array()
            .map(|arr| arr.iter().filter_map(|a| a["name"].as_str().map(clean)).collect::<Vec<_>>().join(", "))
            .filter(|s| !s.is_empty())
    });
    let override_info = (!title.is_empty()).then_some(AlbumOverride {
        id: pl_id,
        title: title.as_str(),
        artwork: artwork.as_deref(),
        year,
        artist: album_artist.as_deref(),
    });
    let total = tracks_resp["count"].as_u64().unwrap_or(0);
    let rows = tracks_resp["items"].as_array().map(Vec::as_slice).unwrap_or_default();
    let base_idx = page.saturating_mul(PAGE_SIZE) as u16;
    let items: Vec<Value> = rows
        .iter()
        .enumerate()
        .filter_map(|(i, x)| {
            track_item(x, caps, allow, membership(x, keys.as_ref()), Some(base_idx.saturating_add(i as u16 + 1)), override_info, sequential)
        })
        .collect();
    let more = !rows.is_empty() && u64::from(page.saturating_add(1).saturating_mul(PAGE_SIZE)) < total;
    let mut reply = json!({"items": items, "next_cursor": more.then(|| (page + 1).to_string())});
    if page == 0
        && caps.links
        && let Some(obj) = pl_obj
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
    }
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    reply
}

fn resume_artist_info(state: &Value, v: &Value, lang: Lang) -> Reply {
    let artist_data = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(VkError::NotSignedIn | VkError::AuthExpired) if state["refreshed"] != true => {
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
    let sequential = state["sequential"].as_bool().unwrap_or(true);
    let keys = keys_from_state(state);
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
    let tracks: Vec<Value> = state["tracks_data"]["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| track_item(x, caps, allow, membership(x, keys.as_ref()), None, None, sequential))
        .collect();
    if !tracks.is_empty() {
        let label = caps.lang.text("Популярные треки", "Popular tracks");
        if caps.links {
            p.link(&format!("songs:{artist_id}"), label);
        }
        p.section(label, Layout::Rows, tracks);
    }
    let albums: Vec<Value> = albums_data["items"]
        .as_array()
        .into_iter()
        .flatten()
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
    let sequential = state["sequential"].as_bool().unwrap_or(true);
    let keys = keys_from_state(state);
    let raw = resp.as_array().and_then(|arr| arr.first()).ok_or_else(|| VkError::NotFound.message(lang))?;
    let mut item = track_item(raw, caps, allow, membership(raw, keys.as_ref()), None, None, sequential)
        .ok_or_else(|| VkError::NotFound.message(lang))?;
    item["open"] = json!(false);
    let seed = state["track_seed"].as_str().unwrap_or_default().to_owned();
    let mut next = state.clone();
    next["subject_item"] = item;
    let spec = api_spec("audio.getRecommendations", vec![("target_audio".into(), seed), ("offset".into(), "0".into()), ("count".into(), "10".into())]);
    call_vk_with_retry(spec, "track_similar", next, lang)
}

fn resume_track_similar(state: &Value, v: &Value, _lang: Lang) -> Reply {
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let sequential = state["sequential"].as_bool().unwrap_or(true);
    let keys = keys_from_state(state);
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
        let rows: Vec<Value> = rec["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| track_item(x, caps, allow, membership(x, keys.as_ref()), None, None, sequential))
            .collect();
        if !rows.is_empty() {
            p.section(caps.lang.text("Похожие треки", "Similar tracks"), Layout::Rows, rows);
        }
    }
    let mut reply = p.finish(None);
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    Ok(reply)
}

fn start_search(query: &str, uid: i64, page: u32, caps: Caps, sequential: bool, my_keys: Value) -> Reply {
    if query.is_empty() || query.chars().count() > 512 || query.chars().any(char::is_control) {
        return Ok(json!({"items": [], "next_cursor": null}));
    }
    if query == "collection:" && caps.links {
        if page != 0 {
            return Ok(json!({"items": [], "next_cursor": null}));
        }
        let spec = api_spec(
            "audio.getPlaylists",
            vec![
                ("owner_id".into(), uid.to_string()),
                ("filters".into(), "all".into()),
                ("count".into(), "30".into()),
                ("offset".into(), "0".into()),
            ],
        );
        let st = json!({"uid": uid, "caps": caps_json(caps), "sequential": sequential});
        return call_vk_with_retry(spec, "coll_playlists", st, caps.lang);
    }
    if let Some(target) = parse_link_or_id(query) {
        let id = match target {
            LinkTarget::Track(t) => t.to_item_id(),
            LinkTarget::Playlist(p) => p.to_item_id(),
            LinkTarget::Artist(a) => format!("artist:{a}"),
            LinkTarget::OwnerLibrary(o) => format!("owner:{o}"),
        };
        return start_detail(&id, uid, page, caps, sequential, my_keys);
    }
    let prefixes = ["track:", "artist:", "album:", "playlist:", "lyrics:"];
    if let Some((prefix, rest)) = query.split_once(':')
        && prefixes.contains(&format!("{prefix}:").as_str())
    {
        return start_search_kind(prefix, rest.trim(), uid, page, caps, sequential, my_keys);
    }
    if caps.links && page == 0 {
        let spec = api_spec(
            "audio.search",
            vec![("q".into(), query.to_owned()), ("offset".into(), "0".into()), ("count".into(), "6".into()), ("auto_complete".into(), "1".into())],
        );
        let st = json!({
            "uid": uid, "query": query, "caps": caps_json(caps), "sequential": sequential,
            "my_keys": my_keys, "groups": {}
        });
        return call_vk_with_retry(spec, "mixed_tracks", st, caps.lang);
    }
    start_search_kind("track", query, uid, page, caps, sequential, my_keys)
}

fn resume_coll_playlists(state: &Value, v: &Value, lang: Lang) -> Reply {
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let uid = state["uid"].as_i64().unwrap_or(0);
    let mut albums = Vec::new();
    let mut playlists = Vec::new();
    match unwrap_http_reply(v) {
        Ok(resp) => {
            for row in resp["items"].as_array().into_iter().flatten() {
                if let Some(item) = playlist_item(row, caps, allow, None, Some(uid)) {
                    if item["kind"] == "album" {
                        albums.push(item);
                    } else {
                        playlists.push(item);
                    }
                }
            }
        }
        Err(VkError::NotSignedIn | VkError::AuthExpired) if state["refreshed"] != true => {
            return maybe_refresh(VkError::AuthExpired, state, lang);
        }
        Err(_) => (),
    }
    let spec = api_spec("audio.get", vec![("owner_id".into(), uid.to_string()), ("count".into(), "24".into()), ("offset".into(), "0".into())]);
    let next = json!({"uid": uid, "caps": state["caps"], "sequential": state["sequential"], "albums": albums, "playlists": playlists});
    call_vk_with_retry(spec, "coll_tracks", next, lang)
}

fn resume_coll_tracks(state: &Value, v: &Value, _lang: Lang) -> Reply {
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let sequential = state["sequential"].as_bool().unwrap_or(true);
    let mut p = Page::default();
    p.section(caps.lang.text("Альбомы", "Albums"), Layout::Grid, state["albums"].as_array().cloned().unwrap_or_default());
    p.section(caps.lang.text("Плейлисты", "Playlists"), Layout::Grid, state["playlists"].as_array().cloned().unwrap_or_default());
    if let Ok(resp) = unwrap_http_reply(v) {
        let tracks: Vec<Value> = resp["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| track_item(x, caps, allow, Some(true), None, None, sequential))
            .collect();
        p.section(caps.lang.text("Мои треки", "My tracks"), Layout::Rows, tracks);
    }
    let mut reply = p.finish(None);
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    Ok(reply)
}

fn resume_mixed_step(state: &Value, v: &Value, lang: Lang, kind: &str) -> Reply {
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let uid = state["uid"].as_i64().unwrap_or(0);
    let sequential = state["sequential"].as_bool().unwrap_or(true);
    let keys = keys_from_state(state);
    let mut groups = state["groups"].clone();
    match unwrap_http_reply(v) {
        Ok(resp) => {
            let items: Vec<Value> = resp["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| match kind {
                    "track" => track_item(x, caps, allow, membership(x, keys.as_ref()), None, None, sequential),
                    "album" => playlist_item(x, caps, allow, Some(true), Some(uid)),
                    "artist" => artist_item(x, allow),
                    _ => playlist_item(x, caps, allow, Some(false), Some(uid)),
                })
                .collect();
            groups[kind] = Value::Array(items);
        }
        Err(VkError::NotSignedIn | VkError::AuthExpired) if kind == "track" && state["refreshed"] != true => {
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

fn start_search_kind(kind: &str, term: &str, uid: i64, page: u32, caps: Caps, sequential: bool, my_keys: Value) -> Reply {
    if term.is_empty() {
        let mut reply = json!({"items": [], "next_cursor": null});
        if caps.categories {
            reply["categories"] = locale::categories(caps.lang);
            reply["selected_category"] = json!(format!("{kind}:"));
        }
        return Ok(reply);
    }
    let (method, grid) = match kind {
        "track" | "lyrics" => ("audio.search", false),
        "album" => ("audio.searchAlbums", true),
        "artist" => ("audio.searchArtists", true),
        "playlist" => ("audio.searchPlaylists", true),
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
    let st = json!({
        "uid": uid, "kind": kind, "grid": grid, "page": page,
        "caps": caps_json(caps), "sequential": sequential, "my_keys": my_keys
    });
    call_vk_with_retry(api_spec(method, params), "search_kind_done", st, caps.lang)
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
    let sequential = state["sequential"].as_bool().unwrap_or(true);
    let keys = keys_from_state(state);
    let total = resp["count"].as_u64().unwrap_or(0);
    let rows = resp["items"].as_array().map(Vec::as_slice).unwrap_or_default();
    let items: Vec<Value> = rows
        .iter()
        .filter_map(|x| match kind {
            "album" => playlist_item(x, caps, allow, Some(true), Some(uid)),
            "playlist" => playlist_item(x, caps, allow, Some(false), Some(uid)),
            "artist" => artist_item(x, allow),
            _ => track_item(x, caps, allow, membership(x, keys.as_ref()), None, None, sequential),
        })
        .collect();
    let more = !rows.is_empty() && u64::from(page.saturating_add(1).saturating_mul(PAGE_SIZE)) < total;
    let mut reply = json!({"items": items, "next_cursor": more.then(|| (page + 1).to_string())});
    if state["grid"] == true {
        reply["layout"] = json!("grid");
    }
    if caps.categories {
        reply["categories"] = locale::categories(caps.lang);
        reply["selected_category"] = json!(format!("{kind}:"));
    }
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    Ok(reply)
}

fn start_metadata(params: &Value, caps: Caps, sequential: bool) -> Reply {
    let ids = params["ids"].as_array().ok_or("Missing track IDs.")?;
    if !(1..=MAX_PLAYLIST_ITEMS as usize).contains(&ids.len()) {
        return Err("Expected 1 to 100 tracks.".into());
    }
    let parsed: Vec<Option<VkTrackId>> = ids.iter().map(|v| v.as_str().and_then(VkTrackId::parse_item_id)).collect();
    let pairs: Vec<String> = parsed.iter().flatten().map(VkTrackId::to_vk_param).collect();
    if pairs.is_empty() {
        return Ok(Value::Array(vec![Value::Null; ids.len()]));
    }
    let st = json!({"ids": ids, "caps": caps_json(caps), "sequential": sequential});
    call_vk_with_retry(api_spec("audio.getById", vec![("audios".into(), pairs.join(","))]), "metadata_done", st, caps.lang)
}

fn resume_metadata(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(e) => return maybe_refresh(e, state, lang),
    };
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let sequential = state["sequential"].as_bool().unwrap_or(true);
    let rows = resp.as_array().map(Vec::as_slice).unwrap_or_default();
    let liked = caps.known_liked.then_some(true);
    let ids = state["ids"].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut out = Vec::with_capacity(ids.len());
    for id_val in ids {
        let Some(tid) = id_val.as_str().and_then(VkTrackId::parse_item_id) else {
            out.push(Value::Null);
            continue;
        };
        let found = rows.iter().find(|r| r["owner_id"].as_i64() == Some(tid.owner_id) && r["id"].as_u64() == Some(tid.id));
        if let Some(raw) = found
            && let Some(meta) = stream_metadata(raw, caps, allow, liked, sequential)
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

fn start_resolve(params: &Value, caps: Caps, sequential: bool) -> Reply {
    let id_str = params["id"].as_str().ok_or("Missing track ID.")?;
    let tid = VkTrackId::parse_item_id(id_str).ok_or("Invalid VK track ID.")?;
    let st = json!({"caps": caps_json(caps), "sequential": sequential});
    call_vk_with_retry(api_spec("audio.getById", vec![("audios".into(), tid.to_vk_param())]), "resolve_done", st, caps.lang)
}

fn resume_resolve(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(e) => return maybe_refresh(e, state, lang),
    };
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let sequential = state["sequential"].as_bool().unwrap_or(true);
    let Some(raw) = resp.as_array().and_then(|arr| arr.first()) else {
        return Ok(json!({"unavailable": true}));
    };
    if raw["content_restricted"].as_u64().is_some_and(|c| c > 0) {
        return Ok(json!({"unavailable": true}));
    }
    let Some((url, ext)) = resolve_audio_url(raw) else {
        return Ok(json!({"unavailable": true}));
    };
    let Some(host) = url_host(&url) else {
        return Ok(json!({"unavailable": true}));
    };
    if !allow.allows_network(host) {
        let msg = if lang.is_ru() {
            format!("ВК вернул аудио с хоста {host}, которого нет в списке разрешений plugin.json.")
        } else {
            format!("VK returned audio from unlisted host {host}; add it to plugin.json permissions.")
        };
        return Err(msg);
    }
    let Some(mut meta) = stream_metadata(raw, caps, allow, None, sequential) else {
        return Ok(json!({"unavailable": true}));
    };
    meta["url"] = json!(url);
    meta["extension"] = json!(ext);
    if !sequential {
        // Verify with honeyamp 0.5.0 `http.probe_audio` before promising Range seeking.
        let next = json!({"op": "resolve_probed", "meta": meta, "stream_details": caps.stream_details, "lang": lang_code(lang)});
        return Ok(probe_audio_call(&url, next));
    }
    let mut reply = json!({"stream": meta});
    if !caps.stream_details {
        strip_stream_details(&mut reply);
    }
    Ok(reply)
}

fn resume_resolve_probed(state: &Value, v: &Value) -> Reply {
    let mut meta = state["meta"].clone();
    let seekable = v["error"].is_null() && v["result"]["seekable"] == true;
    if !seekable {
        return Err("VK CDN node does not support HTTP Range seeking. Turn off 'Enable HTTP Range seeking' in VK Music settings.".into());
    }
    if let Some(m) = meta.as_object_mut() {
        m.remove("sequential");
    }
    let mut reply = json!({"stream": meta});
    if state["stream_details"] != true {
        strip_stream_details(&mut reply);
    }
    Ok(reply)
}

fn start_radio(params: &Value, caps: Caps, sequential: bool) -> Reply {
    let cursor = params["cursor"].as_str().ok_or("Missing radio cursor.")?;
    let (seed, offset, fetch_count, emit_limit, next_base): (Option<String>, u32, u32, usize, String) =
        if cursor == "start:recom" {
            (None, 0, 5, 1, "recom".into())
        } else if let Some(rest) = cursor.strip_prefix("recom:") {
            (None, rest.parse::<u32>().map_err(|_| "Invalid radio cursor.")?, 20, 20, "recom".into())
        } else if let Some(s) = cursor.strip_prefix("start:track:") {
            let tid = VkTrackId::parse_vk_pair(s).ok_or("Invalid radio seed.")?;
            (Some(format!("{}_{}", tid.owner_id, tid.id)), 0, 5, 1, format!("seed:{}_{}", tid.owner_id, tid.id))
        } else if let Some(rest) = cursor.strip_prefix("seed:") {
            let (s, off_s) = rest.rsplit_once(':').ok_or("Invalid radio cursor.")?;
            let tid = VkTrackId::parse_vk_pair(s).ok_or("Invalid radio cursor.")?;
            (Some(format!("{}_{}", tid.owner_id, tid.id)), off_s.parse::<u32>().map_err(|_| "Invalid radio cursor.")?, 20, 20, format!("seed:{}_{}", tid.owner_id, tid.id))
        } else {
            return Err("Invalid radio cursor.".into());
        };
    let mut vk_params = vec![("offset".into(), offset.to_string()), ("count".into(), fetch_count.to_string())];
    if let Some(s) = seed {
        vk_params.push(("target_audio".into(), s));
    }
    let st = json!({
        "offset": offset, "fetch_count": fetch_count, "emit_limit": emit_limit, "next_base": next_base,
        "caps": caps_json(caps), "sequential": sequential
    });
    call_vk_with_retry(api_spec("audio.getRecommendations", vk_params), "radio_done", st, caps.lang)
}

fn resume_radio(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(e) => return maybe_refresh(e, state, lang),
    };
    let caps = Caps::from_params(&state["caps"]);
    let allow = HostAllowlist::global();
    let sequential = state["sequential"].as_bool().unwrap_or(true);
    let offset = state["offset"].as_u64().unwrap_or(0) as u32;
    let fetch_count = state["fetch_count"].as_u64().unwrap_or(20) as u32;
    let emit_limit = state["emit_limit"].as_u64().unwrap_or(20) as usize;
    let next_base = state["next_base"].as_str().unwrap_or("recom");
    let rows = resp["items"].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut items = Vec::new();
    let mut consumed = 0u32;
    for raw in rows {
        consumed += 1;
        if let Some(tid) = mapping::track_id_from_value(raw)
            && raw["content_restricted"].as_u64().is_none_or(|c| c == 0)
            && let Some(meta) = stream_metadata(raw, caps, allow, None, sequential)
        {
            items.push(json!({"id": tid.to_item_id(), "stream": meta}));
            if items.len() >= emit_limit {
                break;
            }
        }
    }
    let next_offset = offset.saturating_add(consumed);
    let has_more = !items.is_empty() && consumed > 0 && rows.len() >= fetch_count as usize && next_offset < 1000;
    let mut reply = json!({"items": items, "next_cursor": has_more.then(|| format!("{next_base}:{next_offset}"))});
    if !caps.stream_details {
        strip_stream_details(&mut reply);
    }
    Ok(reply)
}

export!(handle);

#[cfg(test)]
mod tests;
