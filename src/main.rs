#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]

mod api;
mod credentials;
mod locale;
mod login;
mod login_window;
mod mapping;

use api::{VkClient, VkError, call_with_token, fetch_my_track_keys};
use honeyamp_plugin_sdk::Request;
use honeyamp_plugin_sdk::source::{Layout, Navigation, Page};
use locale::Lang;
use mapping::{
    AlbumOverride, Caps, HostAllowlist, LinkTarget, VkPlaylistId, VkTrackId, artist_item, clean, like_actions,
    parse_link_or_id, playlist_item, resolve_audio_url, stream_metadata, strip_stream_details, track_item, url_host,
    valid_artist_id,
};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::PathBuf;
use std::process::{Child, Stdio};

const PAGE_SIZE: u32 = 24;
const MAX_PLAYLIST_ITEMS: u32 = 100;
const MY_TRACKS_CACHE_KEY: &str = "my_tracks";
const MY_TRACKS_TTL_SECS: u64 = 180;

type Reply = Result<Value, String>;

enum LoginState {
    Manual(login::Wizard),
    Window { child: Child, profile_dir: PathBuf },
}

impl LoginState {
    fn stop(&mut self) {
        if let Self::Window { child, profile_dir } = self {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_dir_all(profile_dir);
        }
    }
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if let Some(dir) = args.get(2).filter(|_| args.get(1).map(String::as_str) == Some("--vk-login-window")) {
        let lang = default_lang();
        match login_window::run(PathBuf::from(dir), lang) {
            Ok(msg) => {
                println!("{msg}");
                std::process::exit(0);
            }
            Err(err) => {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
    }
    let mut login_state: Option<LoginState> = None;
    let res = honeyamp_plugin_sdk::run_session(|req| handle(req, &mut login_state));
    if let Some(mut st) = login_state {
        st.stop();
    }
    res
}

fn default_lang() -> Lang {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(var)
            && !val.trim().is_empty()
        {
            return Lang::from_locale(Some(&val));
        }
    }
    Lang::Ru
}

fn handle(request: Request, login_state: &mut Option<LoginState>) -> Reply {
    match request.method.as_str() {
        "action.run" => action_run(&request.params, login_state),
        "action.tick" => action_tick(login_state),
        "action.cancel" => {
            if let Some(mut st) = login_state.take() {
                st.stop();
            }
            Ok(Value::Null)
        }
        "interface.call" => interface_call(&request.params),
        "resume" => resume(&request.params),
        _ => Err("Unsupported VK Music request.".into()),
    }
}

fn webview_profile_dir(context: &Value) -> PathBuf {
    let pid = std::process::id();
    if let Some(cache_dir) = context["cache_dir"].as_str().filter(|s| !s.is_empty()) {
        return PathBuf::from(cache_dir).join(format!("vk-webview-{pid}"));
    }
    if let Some(data_dir) = context["data_dir"].as_str().filter(|s| !s.is_empty()) {
        return PathBuf::from(data_dir).join(format!("vk-webview-{pid}"));
    }
    std::env::temp_dir().join(format!("honeyamp-vk-webview-{pid}"))
}

fn start_login_window(context: &Value, lang: Lang) -> Result<LoginState, String> {
    let exe = std::env::current_exe().map_err(|_| "Cannot locate plugin executable.")?;
    let profile_dir = webview_profile_dir(context);
    let _ = std::fs::create_dir_all(&profile_dir);
    let child = std::process::Command::new(exe)
        .arg("--vk-login-window")
        .arg(&profile_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| {
            lang.text(
                "Не удалось открыть окно входа. Попробуйте :vk-login-manual.",
                "Could not open sign-in window. Try :vk-login-manual.",
            )
            .to_owned()
        })?;
    Ok(LoginState::Window { child, profile_dir })
}

fn action_run(params: &Value, login_state: &mut Option<LoginState>) -> Reply {
    let action = params["action"].as_str().ok_or("Missing action.")?;
    let lang = default_lang();
    match action {
        "login" => {
            if cfg!(windows) {
                let st = start_login_window(&params["context"], lang)?;
                *login_state = Some(st);
                Ok(json!({
                    "progress": {
                        "done": 0,
                        "total": 1,
                        "message": lang.text("Войдите в ВК в открывшемся окне…", "Sign in to VK in the opened window…")
                    },
                    "next_ms": 250
                }))
            } else {
                let server = login::Wizard::start(lang)?;
                *login_state = Some(LoginState::Manual(server));
                Ok(json!({
                    "progress": {
                        "done": 0,
                        "total": 1,
                        "message": lang.text("Ожидаю вход в браузере…", "Waiting for sign-in in browser…")
                    },
                    "next_ms": 250
                }))
            }
        }
        "login-manual" => {
            let server = login::Wizard::start(lang)?;
            *login_state = Some(LoginState::Manual(server));
            Ok(json!({
                "progress": {
                    "done": 0,
                    "total": 1,
                    "message": lang.text("Ожидаю вход в браузере…", "Waiting for sign-in in browser…")
                },
                "next_ms": 250
            }))
        }
        "logout" => {
            credentials::delete()?;
            let reply = json!({
                "message": lang.text(
                    "Вы вышли из ВК Музыки. Учётные данные удалены.",
                    "Signed out of VK Music. Credentials removed."
                )
            });
            Ok(json!({
                "$call": {
                    "method": "storage.remove",
                    "on_error": true,
                    "params": {"area": "cache", "key": MY_TRACKS_CACHE_KEY},
                    "state": {"op": "emit_reply", "reply": reply}
                }
            }))
        }
        "check" => {
            let mut client = VkClient::from_store(lang).map_err(|e| e.message(lang))?;
            let (uid, name) = client.current_user().map_err(|e| e.message(lang))?;
            let sub = match client.subscription_active() {
                Some(true) => lang.text("подписка активна", "subscription active"),
                Some(false) => lang.text(
                    "без подписки (доступность треков зависит от ВК)",
                    "no active subscription (track availability depends on VK)",
                ),
                None => lang.text("статус подписки неизвестен", "subscription status unknown"),
            };
            let msg = if lang.is_ru() {
                format!("Аккаунт ВК распознан: {name} (ID {uid}), {sub}.")
            } else {
                format!("VK account recognized: {name} (ID {uid}), {sub}.")
            };
            Ok(json!({"message": msg}))
        }
        "like" | "unlike" => handle_like(&params["context"]["selection"], action == "like", lang),
        _ => Err("Unknown action.".into()),
    }
}

fn action_tick(login_state: &mut Option<LoginState>) -> Reply {
    let lang = default_lang();
    let Some(state) = login_state.as_mut() else {
        return Ok(json!({"message": lang.text("Окно входа закрыто.", "Sign-in session closed.")}));
    };
    match state {
        LoginState::Manual(server) => match server.poll() {
            Ok(Some(msg)) => {
                *login_state = None;
                Ok(json!({"message": msg}))
            }
            Ok(None) => Ok(json!({
                "progress": {
                    "done": 0,
                    "total": 1,
                    "message": lang.text("Ожидаю вход в браузере…", "Waiting for sign-in in browser…")
                },
                "next_ms": 250
            })),
            Err(err) => {
                *login_state = None;
                Err(err)
            }
        },
        LoginState::Window { child, profile_dir } => match child.try_wait() {
            Ok(Some(status)) => {
                let mut out = String::new();
                let mut err = String::new();
                if let Some(mut stdout) = child.stdout.take() {
                    let _ = std::io::Read::read_to_string(&mut stdout, &mut out);
                }
                if let Some(mut stderr) = child.stderr.take() {
                    let _ = std::io::Read::read_to_string(&mut stderr, &mut err);
                }
                let _ = std::fs::remove_dir_all(&*profile_dir);
                *login_state = None;
                if status.success() {
                    let msg = out.trim();
                    Ok(json!({"message": if msg.is_empty() { lang.text("Вход в ВК Музыку выполнен.", "Signed in to VK Music.") } else { msg }}))
                } else {
                    let msg = err.trim();
                    Err(if msg.is_empty() {
                        lang.text("Вход отменён.", "Sign-in cancelled.").into()
                    } else {
                        msg.to_owned()
                    })
                }
            }
            Ok(None) => Ok(json!({
                "progress": {
                    "done": 0,
                    "total": 1,
                    "message": lang.text("Войдите в ВК в открывшемся окне…", "Sign in to VK in the opened window…")
                },
                "next_ms": 250
            })),
            Err(_) => {
                state.stop();
                *login_state = None;
                Err(lang.text("Не удалось отследить окно входа.", "Lost track of sign-in window.").into())
            }
        },
    }
}

fn handle_like(selection: &Value, add: bool, lang: Lang) -> Reply {
    let id_str = selection["id"].as_str().ok_or("Invalid selection.")?;
    let update = selection["actions"].is_array();
    let mut client = VkClient::from_store(lang).map_err(|e| e.message(lang))?;
    let mut invalidate_cache = false;

    if let Some(track) = VkTrackId::parse_item_id(id_str) {
        let oid = track.owner_id.to_string();
        let aid = track.id.to_string();
        let mut params = vec![("owner_id", oid.as_str()), ("audio_id", aid.as_str())];
        if let Some(ref key) = track.access_key {
            params.push(("access_key", key.as_str()));
        }
        let method = if add { "audio.add" } else { "audio.delete" };
        client.call(method, &params).map_err(|e| e.message(lang))?;
        invalidate_cache = true;
    } else if let Some(pl) = VkPlaylistId::parse_item_id(id_str) {
        let uid = client.ensure_user_id().map_err(|e| e.message(lang))?;
        if !add && pl.owner_id == uid {
            return Err(lang
                .text(
                    "Нельзя убрать собственный плейлист этой кнопкой — это удалит его в ВК.",
                    "Cannot remove your own playlist with this button — that would delete it on VK.",
                )
                .into());
        }
        if add && pl.owner_id == uid {
            return Err(lang
                .text("Этот плейлист уже принадлежит вам.", "This playlist already belongs to you.")
                .into());
        }
        let oid = pl.owner_id.to_string();
        let pid = pl.id.to_string();
        let mut params = vec![("owner_id", oid.as_str()), ("playlist_id", pid.as_str())];
        if let Some(ref key) = pl.access_key {
            params.push(("access_key", key.as_str()));
        }
        let method = if add { "audio.followPlaylist" } else { "audio.deletePlaylist" };
        client.call(method, &params).map_err(|e| e.message(lang))?;
    } else {
        return Err(lang
            .text(
                "Это действие доступно только для треков, альбомов и плейлистов.",
                "This action supports tracks, albums, and playlists only.",
            )
            .into());
    }

    let message = if add {
        lang.text("Добавлено в мою музыку.", "Added to My Music.")
    } else {
        lang.text("Удалено из моей музыки.", "Removed from My Music.")
    };
    let mut reply = json!({"message": message});
    if update {
        reply["item_state"] = json!({"liked": add, "actions": like_actions(add)});
    }
    if invalidate_cache {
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
    Ok(json!({"$call": {"method": "settings.get", "params": {}, "state": {"op": op, "params": params}}}))
}

fn needs_my_tracks_cache(op: &str, params: &Value) -> bool {
    match op {
        "detail" | "search" => true,
        "browse" => params["tab"] == "explore",
        _ => false,
    }
}

fn parse_cached_my_tracks(value: &Value, now: u64) -> Option<HashSet<(i64, u64)>> {
    let ts = value["ts"].as_u64()?;
    if now.saturating_sub(ts) > MY_TRACKS_TTL_SECS {
        return None;
    }
    let arr = value["keys"].as_array()?;
    let mut keys = HashSet::with_capacity(arr.len());
    for pair in arr {
        let oid = pair[0].as_i64()?;
        let id = pair[1].as_u64()?;
        keys.insert((oid, id));
    }
    Some(keys)
}

fn cache_my_tracks_reply(reply: Value, keys: &HashSet<(i64, u64)>) -> Value {
    let pairs: Vec<Value> = keys.iter().map(|(o, i)| json!([o, i])).collect();
    let value = json!({"ts": credentials::unix_now(), "keys": pairs});
    json!({
        "$call": {
            "method": "storage.set",
            "on_error": true,
            "params": {"area": "cache", "key": MY_TRACKS_CACHE_KEY, "value": value},
            "state": {"op": "emit_reply", "reply": reply}
        }
    })
}

fn resume(v: &Value) -> Reply {
    let state = &v["state"];
    let op = state["op"].as_str().unwrap_or_default();
    if op == "emit_reply" {
        return Ok(state["reply"].clone());
    }
    if op == "exec_with_cache" {
        let params = &state["params"];
        let sequential = state["sequential"].as_bool().unwrap_or(true);
        let source_op = state["source_op"].as_str().unwrap_or_default();
        let cached = if v["error"].is_null() {
            parse_cached_my_tracks(&v["result"]["value"], credentials::unix_now())
        } else {
            None
        };
        return source_call(source_op, params, sequential, cached);
    }
    let settings = &v["result"];
    let params = &state["params"];
    let sequential = !settings["seekable-streams"].as_bool().unwrap_or(false);
    match op {
        "describe" => Ok(describe(params, settings)),
        "browse" | "detail" | "search" => {
            if needs_my_tracks_cache(op, params) {
                Ok(json!({
                    "$call": {
                        "method": "storage.get",
                        "on_error": true,
                        "params": {"area": "cache", "key": MY_TRACKS_CACHE_KEY},
                        "state": {
                            "op": "exec_with_cache",
                            "source_op": op,
                            "params": params,
                            "sequential": sequential
                        }
                    }
                }))
            } else {
                source_call(op, params, sequential, None)
            }
        }
        "resolve" => playback_resolve(params, sequential),
        "metadata" => playback_metadata(params, sequential),
        "radio" => radio_next(params, sequential),
        _ => Err("Unknown continuation.".into()),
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

fn parse_cursor(cursor: &Value) -> Result<u32, String> {
    match cursor {
        Value::Null => Ok(0),
        Value::String(s) if !s.is_empty() && s.len() <= 9 && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse::<u32>().map_err(|_| "Invalid cursor.".into())
        }
        _ => Err("Invalid cursor.".into()),
    }
}

fn membership(raw: &Value, my_keys: Option<&HashSet<(i64, u64)>>) -> Option<bool> {
    let keys = my_keys?;
    let oid = raw["owner_id"].as_i64()?;
    let id = raw["id"].as_u64()?;
    Some(keys.contains(&(oid, id)))
}

struct LookupCache {
    keys: Option<HashSet<(i64, u64)>>,
    dirty: bool,
}

impl LookupCache {
    fn from_cached(cached: Option<HashSet<(i64, u64)>>) -> Self {
        Self { keys: cached, dirty: false }
    }

    fn finish(self, reply: Value) -> Value {
        if self.dirty
            && let Some(ref keys) = self.keys
        {
            cache_my_tracks_reply(reply, keys)
        } else {
            reply
        }
    }
}

fn source_call(method: &str, params: &Value, sequential: bool, cached_keys: Option<HashSet<(i64, u64)>>) -> Reply {
    let caps = Caps::from_params(params);
    let page = parse_cursor(&params["cursor"])?;
    let allow = HostAllowlist::global();
    let mut client = VkClient::from_store(caps.lang).map_err(|e| e.message(caps.lang))?;
    let mut cache = LookupCache::from_cached(cached_keys);

    match method {
        "browse" => {
            let tab = params["tab"].as_str().unwrap_or("home");
            browse(&mut client, tab, page, caps, allow, sequential, &mut cache)
        }
        "detail" => {
            let id = params["id"].as_str().ok_or("Missing item ID.")?;
            detail(&mut client, id, page, caps, allow, sequential, &mut cache)
        }
        "search" => {
            let query = params["query"].as_str().unwrap_or_default().trim();
            search(&mut client, query, page, caps, allow, sequential, &mut cache)
        }
        _ => Err("Unknown music-source method.".into()),
    }
}

fn browse(
    client: &mut VkClient,
    tab: &str,
    page: u32,
    caps: Caps,
    allow: &HostAllowlist,
    sequential: bool,
    cache: &mut LookupCache,
) -> Reply {
    let uid = client.ensure_user_id().map_err(|e| e.message(caps.lang))?;
    match tab {
        "home" => {
            if page != 0 {
                return Err("Invalid cursor.".into());
            }
            browse_home(client, uid, caps, allow, sequential)
        }
        "library-tracks" => {
            browse_tracks(client, uid, None, None, page, caps, allow, TrackLikeMode::AllLiked, sequential, Some(cache))
        }
        "library-playlists" => browse_playlists(client, uid, "owned,followed", page, caps, allow, Some(false), uid),
        "library-albums" => browse_playlists(client, uid, "albums", page, caps, allow, Some(true), uid),
        "explore" => browse_recommendations(client, uid, None, page, caps, allow, sequential, cache),
        _ => Err("Unknown tab.".into()),
    }
}

/// Build the Home page cleanly. Every `page.link` title matches its `section.title`
/// exactly so honeyamp displays inline "Show All" buttons instead of redundant subtabs.
pub fn build_home_page(
    caps: Caps,
    playlists: Vec<Value>,
    albums: Vec<Value>,
    recent_tracks: Vec<Value>,
) -> Value {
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

fn browse_home(client: &mut VkClient, uid: i64, caps: Caps, allow: &HostAllowlist, sequential: bool) -> Reply {
    let token = client.ensure_token(false).map_err(|e| e.message(caps.lang))?;
    let uid_s = uid.to_string();
    let (pl_res, alb_res, tr_res) = std::thread::scope(|s| {
        let agent = &client.agent;
        let session = &client.session;
        let lang = caps.lang;
        let tok = token.as_str();
        let u = uid_s.as_str();
        let h_pl = s.spawn(move || {
            call_with_token(
                agent,
                session,
                tok,
                lang,
                "audio.getPlaylists",
                &[("owner_id", u), ("filters", "owned,followed"), ("count", "8"), ("offset", "0")],
            )
            .ok()
        });
        let h_alb = s.spawn(move || {
            call_with_token(
                agent,
                session,
                tok,
                lang,
                "audio.getPlaylists",
                &[("owner_id", u), ("filters", "albums"), ("count", "8"), ("offset", "0")],
            )
            .ok()
        });
        let h_tr = s.spawn(move || {
            call_with_token(agent, session, tok, lang, "audio.get", &[("owner_id", u), ("count", "12"), ("offset", "0")])
                .ok()
        });
        (h_pl.join().ok().flatten(), h_alb.join().ok().flatten(), h_tr.join().ok().flatten())
    });

    let playlists = pl_res
        .map(|resp| {
            resp["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| playlist_item(v, caps, allow, Some(false), Some(uid)))
                .collect()
        })
        .unwrap_or_default();

    let albums = alb_res
        .map(|resp| {
            resp["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| playlist_item(v, caps, allow, Some(true), Some(uid)))
                .collect()
        })
        .unwrap_or_default();

    let recent_tracks = tr_res
        .map(|resp| {
            resp["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| track_item(v, caps, allow, Some(true), None, None, sequential))
                .collect()
        })
        .unwrap_or_default();

    Ok(build_home_page(caps, playlists, albums, recent_tracks))
}

#[derive(Clone, Copy)]
enum TrackLikeMode<'a> {
    AllLiked,
    Check(Option<&'a HashSet<(i64, u64)>>),
}

struct AlbumHeading<'a> {
    title: &'a str,
    artwork: Option<&'a str>,
    year: Option<u16>,
    artist: Option<&'a str>,
}

#[allow(clippy::too_many_arguments)]
fn browse_tracks(
    client: &mut VkClient,
    owner_id: i64,
    album_id: Option<&VkPlaylistId>,
    heading_meta: Option<AlbumHeading<'_>>,
    page: u32,
    caps: Caps,
    allow: &HostAllowlist,
    like_mode: TrackLikeMode<'_>,
    sequential: bool,
    save_cache: Option<&mut LookupCache>,
) -> Reply {
    let oid = owner_id.to_string();
    let offset = page.saturating_mul(PAGE_SIZE).to_string();
    let count = PAGE_SIZE.to_string();
    let mut params = vec![("owner_id", oid.as_str()), ("offset", offset.as_str()), ("count", count.as_str())];
    let aid_s;
    let key_s;
    if let Some(pl) = album_id {
        aid_s = pl.id.to_string();
        params.push(("album_id", &aid_s));
        if let Some(k) = &pl.access_key {
            key_s = k.clone();
            params.push(("access_key", &key_s));
        }
    }
    let resp = client.call("audio.get", &params).map_err(|e| e.message(caps.lang))?;
    let reply = build_tracks_reply(&resp, album_id, heading_meta, page, caps, allow, like_mode, sequential);
    if matches!(like_mode, TrackLikeMode::AllLiked)
        && page == 0
        && save_cache.is_some()
        && let Some(rows) = resp["items"].as_array()
        && resp["count"].as_u64().is_some_and(|total| total == rows.len() as u64 && total <= 1000)
    {
        let mut keys = HashSet::with_capacity(rows.len());
        for item in rows {
            if let (Some(o), Some(i)) = (item["owner_id"].as_i64(), item["id"].as_u64()) {
                keys.insert((o, i));
            }
        }
        return Ok(cache_my_tracks_reply(reply, &keys));
    }
    Ok(reply)
}

#[allow(clippy::too_many_arguments)]
fn build_tracks_reply(
    resp: &Value,
    album_id: Option<&VkPlaylistId>,
    heading_meta: Option<AlbumHeading<'_>>,
    page: u32,
    caps: Caps,
    allow: &HostAllowlist,
    like_mode: TrackLikeMode<'_>,
    sequential: bool,
) -> Value {
    let total = resp["count"].as_u64().unwrap_or(0);
    let rows = resp["items"].as_array().map(Vec::as_slice).unwrap_or_default();
    let alb_id_str = album_id.map(VkPlaylistId::to_item_id);
    let base_idx = page.saturating_mul(PAGE_SIZE) as u16;
    let override_info = match (&alb_id_str, heading_meta) {
        (Some(id), Some(h)) => Some(AlbumOverride {
            id: id.as_str(),
            title: h.title,
            artwork: h.artwork,
            year: h.year,
            artist: h.artist,
        }),
        _ => None,
    };
    let items: Vec<Value> = rows
        .iter()
        .enumerate()
        .filter_map(|(i, v)| {
            let pos = album_id.map(|_| base_idx.saturating_add(i as u16 + 1));
            let liked = match like_mode {
                TrackLikeMode::AllLiked => Some(true),
                TrackLikeMode::Check(keys) => membership(v, keys),
            };
            track_item(v, caps, allow, liked, pos, override_info, sequential)
        })
        .collect();
    let more = !rows.is_empty() && u64::from(page.saturating_add(1).saturating_mul(PAGE_SIZE)) < total;
    let next = more.then(|| (page + 1).to_string());
    let mut reply = json!({"items": items, "next_cursor": next});
    if matches!(like_mode, TrackLikeMode::AllLiked) && caps.liked_collection {
        reply["liked_collection"] = json!(true);
    }
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    reply
}

#[allow(clippy::too_many_arguments)]
fn browse_playlists(
    client: &mut VkClient,
    owner_id: i64,
    filters: &str,
    page: u32,
    caps: Caps,
    allow: &HostAllowlist,
    force_album: Option<bool>,
    my_uid: i64,
) -> Reply {
    let oid = owner_id.to_string();
    let offset = page.saturating_mul(PAGE_SIZE).to_string();
    let count = PAGE_SIZE.to_string();
    let resp = client
        .call("audio.getPlaylists", &[("owner_id", &oid), ("filters", filters), ("offset", &offset), ("count", &count)])
        .map_err(|e| e.message(caps.lang))?;
    let total = resp["count"].as_u64().unwrap_or(0);
    let rows = resp["items"].as_array().map(Vec::as_slice).unwrap_or_default();
    let items: Vec<Value> = rows.iter().filter_map(|v| playlist_item(v, caps, allow, force_album, Some(my_uid))).collect();
    let more = !rows.is_empty() && u64::from(page.saturating_add(1).saturating_mul(PAGE_SIZE)) < total;
    let next = more.then(|| (page + 1).to_string());
    let mut reply = json!({"items": items, "layout": "grid", "next_cursor": next});
    if force_album == Some(true) && caps.liked_collection {
        reply["liked_collection"] = json!(true);
    }
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    Ok(reply)
}

#[allow(clippy::too_many_arguments)]
fn browse_recommendations(
    client: &mut VkClient,
    user_id: i64,
    target_audio: Option<&str>,
    page: u32,
    caps: Caps,
    allow: &HostAllowlist,
    sequential: bool,
    cache: &mut LookupCache,
) -> Reply {
    let token = client.ensure_token(false).map_err(|e| e.message(caps.lang))?;
    let offset = page.saturating_mul(PAGE_SIZE).to_string();
    let count = PAGE_SIZE.to_string();
    let uid_s = user_id.to_string();
    let need_keys = cache.keys.is_none();
    let (resp, fetched_keys) = std::thread::scope(|s| {
        let agent = &client.agent;
        let session = &client.session;
        let lang = caps.lang;
        let tok = token.as_str();
        let off = offset.as_str();
        let cnt = count.as_str();
        let u = uid_s.as_str();
        let h_rec = s.spawn(move || {
            let mut params = vec![("offset", off), ("count", cnt)];
            if let Some(target) = target_audio {
                params.push(("target_audio", target));
            } else {
                params.push(("user_id", u));
            }
            call_with_token(agent, session, tok, lang, "audio.getRecommendations", &params)
        });
        let h_keys = need_keys.then(|| s.spawn(move || fetch_my_track_keys(session, tok, lang, user_id)));
        (
            h_rec.join().unwrap_or(Err(VkError::Network)),
            h_keys.and_then(|h| h.join().ok().flatten()),
        )
    });
    if let Some(keys) = fetched_keys {
        cache.keys = Some(keys);
        cache.dirty = true;
    }
    let resp = resp.map_err(|e| e.message(caps.lang))?;
    let rows = resp["items"].as_array().or_else(|| resp.as_array()).map(Vec::as_slice).unwrap_or_default();
    let items: Vec<Value> = rows
        .iter()
        .filter_map(|v| track_item(v, caps, allow, membership(v, cache.keys.as_ref()), None, None, sequential))
        .collect();
    let more = rows.len() >= PAGE_SIZE as usize;
    let next = more.then(|| (page + 1).to_string());
    let mut reply = json!({"items": items, "next_cursor": next});
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    Ok(std::mem::replace(cache, LookupCache::from_cached(None)).finish(reply))
}

fn detail(
    client: &mut VkClient,
    id: &str,
    page: u32,
    caps: Caps,
    allow: &HostAllowlist,
    sequential: bool,
    cache: &mut LookupCache,
) -> Reply {
    if let Some(tab) = id.strip_prefix("tab:") {
        return browse(client, tab, page, caps, allow, sequential, cache);
    }
    if let Some(rest) = id.strip_prefix("find:") {
        let (kind, term) = rest.split_once(':').ok_or("Invalid search link.")?;
        return search_kind(client, kind, term, page, caps, allow, sequential, cache);
    }
    if let Some(artist_id) = id.strip_prefix("songs:").filter(|s| valid_artist_id(s)) {
        return artist_tracks(client, artist_id, page, caps, allow, sequential, cache);
    }
    if let Some(artist_id) = id.strip_prefix("records:").filter(|s| valid_artist_id(s)) {
        return artist_albums(client, artist_id, page, caps, allow);
    }
    if let Some(owner_str) = id.strip_prefix("owner:") {
        let owner_id = owner_str.parse::<i64>().map_err(|_| "Invalid owner ID.")?;
        let my_uid = client.ensure_user_id().ok();
        if my_uid == Some(owner_id) {
            return browse_tracks(client, owner_id, None, None, page, caps, allow, TrackLikeMode::AllLiked, sequential, Some(cache));
        }
        if cache.keys.is_none()
            && let Some(u) = my_uid
            && let Ok(tok) = client.ensure_token(false)
            && let Some(keys) = fetch_my_track_keys(&client.session, &tok, caps.lang, u)
        {
            cache.keys = Some(keys);
            cache.dirty = true;
        }
        let reply = browse_tracks(
            client,
            owner_id,
            None,
            None,
            page,
            caps,
            allow,
            TrackLikeMode::Check(cache.keys.as_ref()),
            sequential,
            None,
        )?;
        return Ok(std::mem::replace(cache, LookupCache::from_cached(None)).finish(reply));
    }
    if let Some(pl) = VkPlaylistId::parse_item_id(id) {
        return playlist_detail(client, &pl, page, caps, allow, sequential, cache);
    }
    if let Some(track) = VkTrackId::parse_item_id(id) {
        return track_detail(client, &track, caps, allow, sequential, cache);
    }
    if let Some(artist_id) = id.strip_prefix("artist:").filter(|s| valid_artist_id(s)) {
        return artist_detail(client, artist_id, page, caps, allow, sequential, cache);
    }
    Err("Unknown item ID.".into())
}

fn playlist_detail(
    client: &mut VkClient,
    pl: &VkPlaylistId,
    page: u32,
    caps: Caps,
    allow: &HostAllowlist,
    sequential: bool,
    cache: &mut LookupCache,
) -> Reply {
    let my_uid = client.ensure_user_id().map_err(|e| e.message(caps.lang))?;
    let token = client.ensure_token(false).map_err(|e| e.message(caps.lang))?;
    let oid = pl.owner_id.to_string();
    let pid = pl.id.to_string();
    let offset = page.saturating_mul(PAGE_SIZE).to_string();
    let count = PAGE_SIZE.to_string();
    let key_ref = pl.access_key.as_deref();
    let need_keys = cache.keys.is_none();
    let need_meta = page == 0;

    // Fan out all independent VK API calls simultaneously to stay far under honeyamp's 5s timeout.
    let (tracks_res, meta_res, fetched_keys) = std::thread::scope(|s| {
        let agent = &client.agent;
        let session = &client.session;
        let lang = caps.lang;
        let tok = token.as_str();
        let o = oid.as_str();
        let p = pid.as_str();
        let off = offset.as_str();
        let cnt = count.as_str();
        let h_tracks = s.spawn(move || {
            let mut params = vec![("owner_id", o), ("album_id", p), ("offset", off), ("count", cnt)];
            if let Some(k) = key_ref {
                params.push(("access_key", k));
            }
            call_with_token(agent, session, tok, lang, "audio.get", &params)
        });
        let h_meta = need_meta.then(|| {
            s.spawn(move || {
                let mut params = vec![("owner_id", o), ("playlist_id", p)];
                if let Some(k) = key_ref {
                    params.push(("access_key", k));
                }
                call_with_token(agent, session, tok, lang, "audio.getPlaylistById", &params).ok()
            })
        });
        let h_keys = need_keys.then(|| s.spawn(move || fetch_my_track_keys(session, tok, lang, my_uid)));
        (
            h_tracks.join().unwrap_or(Err(VkError::Network)),
            h_meta.and_then(|h| h.join().ok().flatten()),
            h_keys.and_then(|h| h.join().ok().flatten()),
        )
    });

    if let Some(keys) = fetched_keys {
        cache.keys = Some(keys);
        cache.dirty = true;
    }

    let tracks_resp = tracks_res.map_err(|e| e.message(caps.lang))?;
    let pl_obj = meta_res.as_ref().and_then(|v| {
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
    let override_meta = (!title.is_empty()).then_some(AlbumHeading {
        title: title.as_str(),
        artwork: artwork.as_deref(),
        year,
        artist: album_artist.as_deref(),
    });
    // NEVER mark tracks in a user's own playlist as `liked: true` blindly — check actual My Music membership.
    let mut reply = build_tracks_reply(
        &tracks_resp,
        Some(pl),
        override_meta,
        page,
        caps,
        allow,
        TrackLikeMode::Check(cache.keys.as_ref()),
        sequential,
    );
    if page == 0
        && caps.links
        && let Some(obj) = pl_obj
        && let Some(item) = playlist_item(obj, caps, allow, Some(pl.is_album), Some(my_uid))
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
    Ok(std::mem::replace(cache, LookupCache::from_cached(None)).finish(reply))
}

fn artist_detail(
    client: &mut VkClient,
    artist_id: &str,
    page: u32,
    caps: Caps,
    allow: &HostAllowlist,
    sequential: bool,
    cache: &mut LookupCache,
) -> Reply {
    if page > 0 {
        return artist_tracks(client, artist_id, page, caps, allow, sequential, cache);
    }
    let my_uid = client.ensure_user_id().map_err(|e| e.message(caps.lang))?;
    let token = client.ensure_token(false).map_err(|e| e.message(caps.lang))?;
    let need_keys = cache.keys.is_none();

    let (artist_resp, tracks_resp, albums_resp, fetched_keys) = std::thread::scope(|s| {
        let agent = &client.agent;
        let session = &client.session;
        let lang = caps.lang;
        let tok = token.as_str();
        let h_a = s.spawn(move || call_with_token(agent, session, tok, lang, "audio.getArtistById", &[("artist_id", artist_id)]).ok());
        let h_t = s.spawn(move || {
            call_with_token(
                agent,
                session,
                tok,
                lang,
                "audio.getAudiosByArtist",
                &[("artist_id", artist_id), ("offset", "0"), ("count", "10")],
            )
            .ok()
        });
        let h_alb = s.spawn(move || {
            call_with_token(
                agent,
                session,
                tok,
                lang,
                "audio.getAlbumsByArtist",
                &[("artist_id", artist_id), ("offset", "0"), ("count", "10")],
            )
            .ok()
        });
        let h_k = need_keys.then(|| s.spawn(move || fetch_my_track_keys(session, tok, lang, my_uid)));
        (
            h_a.join().ok().flatten(),
            h_t.join().ok().flatten(),
            h_alb.join().ok().flatten(),
            h_k.and_then(|h| h.join().ok().flatten()),
        )
    });

    if let Some(keys) = fetched_keys {
        cache.keys = Some(keys);
        cache.dirty = true;
    }

    let mut p = Page::default();
    if let Some(ref raw) = artist_resp {
        let a = if raw["artist"].is_object() { &raw["artist"] } else { raw };
        if let Some(mut item) = artist_item(a, allow)
            && caps.links
        {
            p.heading(
                item["title"].as_str().unwrap_or_default(),
                None,
                item["artwork"].as_str(),
            );
            if caps.subject {
                item["open"] = json!(false);
                p.subject(item);
            }
        }
    }
    if let Some(ref tr) = tracks_resp {
        let rows: Vec<Value> = tr["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| track_item(v, caps, allow, membership(v, cache.keys.as_ref()), None, None, sequential))
            .collect();
        if !rows.is_empty() {
            let label = caps.lang.text("Популярные треки", "Popular tracks");
            if caps.links {
                p.link(&format!("songs:{artist_id}"), label);
            }
            p.section(label, Layout::Rows, rows);
        }
    }
    if let Some(ref alb) = albums_resp {
        let rows: Vec<Value> = alb["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| playlist_item(v, caps, allow, Some(true), Some(my_uid)))
            .collect();
        if !rows.is_empty() {
            let label = caps.lang.text("Релизы", "Releases");
            if caps.links {
                p.link(&format!("records:{artist_id}"), label);
            }
            p.section(label, Layout::Grid, rows);
        }
    }
    let mut reply = p.finish(None);
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    Ok(std::mem::replace(cache, LookupCache::from_cached(None)).finish(reply))
}

fn artist_tracks(
    client: &mut VkClient,
    artist_id: &str,
    page: u32,
    caps: Caps,
    allow: &HostAllowlist,
    sequential: bool,
    cache: &mut LookupCache,
) -> Reply {
    let my_uid = client.ensure_user_id().ok();
    let token = client.ensure_token(false).map_err(|e| e.message(caps.lang))?;
    let offset = page.saturating_mul(PAGE_SIZE).to_string();
    let count = PAGE_SIZE.to_string();
    let need_keys = cache.keys.is_none() && my_uid.is_some();
    let (resp, fetched_keys) = std::thread::scope(|s| {
        let agent = &client.agent;
        let session = &client.session;
        let lang = caps.lang;
        let tok = token.as_str();
        let off = offset.as_str();
        let cnt = count.as_str();
        let h_tr = s.spawn(move || {
            call_with_token(agent, session, tok, lang, "audio.getAudiosByArtist", &[("artist_id", artist_id), ("offset", off), ("count", cnt)])
        });
        let h_k = need_keys.then(|| s.spawn(move || my_uid.and_then(|u| fetch_my_track_keys(session, tok, lang, u))));
        (h_tr.join().unwrap_or(Err(VkError::Network)), h_k.and_then(|h| h.join().ok().flatten()))
    });
    if let Some(keys) = fetched_keys {
        cache.keys = Some(keys);
        cache.dirty = true;
    }
    let resp = resp.map_err(|e| e.message(caps.lang))?;
    let total = resp["count"].as_u64().unwrap_or(0);
    let rows = resp["items"].as_array().map(Vec::as_slice).unwrap_or_default();
    let items: Vec<Value> = rows
        .iter()
        .filter_map(|v| track_item(v, caps, allow, membership(v, cache.keys.as_ref()), None, None, sequential))
        .collect();
    let more = !rows.is_empty() && u64::from(page.saturating_add(1).saturating_mul(PAGE_SIZE)) < total;
    let mut reply = json!({"items": items, "next_cursor": more.then(|| (page + 1).to_string())});
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    Ok(std::mem::replace(cache, LookupCache::from_cached(None)).finish(reply))
}

fn artist_albums(client: &mut VkClient, artist_id: &str, page: u32, caps: Caps, allow: &HostAllowlist) -> Reply {
    let my_uid = client.ensure_user_id().ok();
    let offset = page.saturating_mul(PAGE_SIZE).to_string();
    let count = PAGE_SIZE.to_string();
    let resp = client
        .call("audio.getAlbumsByArtist", &[("artist_id", artist_id), ("offset", &offset), ("count", &count)])
        .map_err(|e| e.message(caps.lang))?;
    let total = resp["count"].as_u64().unwrap_or(0);
    let rows = resp["items"].as_array().map(Vec::as_slice).unwrap_or_default();
    let items: Vec<Value> = rows.iter().filter_map(|v| playlist_item(v, caps, allow, Some(true), my_uid)).collect();
    let more = !rows.is_empty() && u64::from(page.saturating_add(1).saturating_mul(PAGE_SIZE)) < total;
    let mut reply = json!({"items": items, "layout": "grid", "next_cursor": more.then(|| (page + 1).to_string())});
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    Ok(reply)
}

fn track_detail(
    client: &mut VkClient,
    tid: &VkTrackId,
    caps: Caps,
    allow: &HostAllowlist,
    sequential: bool,
    cache: &mut LookupCache,
) -> Reply {
    let my_uid = client.ensure_user_id().ok();
    let token = client.ensure_token(false).map_err(|e| e.message(caps.lang))?;
    let pair = tid.to_vk_param();
    let seed = format!("{}_{}", tid.owner_id, tid.id);
    let need_keys = cache.keys.is_none() && my_uid.is_some();

    let (info_res, rec_res, fetched_keys) = std::thread::scope(|s| {
        let agent = &client.agent;
        let session = &client.session;
        let lang = caps.lang;
        let tok = token.as_str();
        let p = pair.as_str();
        let sd = seed.as_str();
        let h_info = s.spawn(move || call_with_token(agent, session, tok, lang, "audio.getById", &[("audios", p)]));
        let h_rec = s.spawn(move || {
            call_with_token(agent, session, tok, lang, "audio.getRecommendations", &[("target_audio", sd), ("offset", "0"), ("count", "10")]).ok()
        });
        let h_k = need_keys.then(|| s.spawn(move || my_uid.and_then(|u| fetch_my_track_keys(session, tok, lang, u))));
        (
            h_info.join().unwrap_or(Err(VkError::Network)),
            h_rec.join().ok().flatten(),
            h_k.and_then(|h| h.join().ok().flatten()),
        )
    });
    if let Some(keys) = fetched_keys {
        cache.keys = Some(keys);
        cache.dirty = true;
    }

    let resp = info_res.map_err(|e| e.message(caps.lang))?;
    let raw = resp.as_array().and_then(|arr| arr.first()).ok_or_else(|| VkError::NotFound.message(caps.lang))?;
    let mut item = track_item(raw, caps, allow, membership(raw, cache.keys.as_ref()), None, None, sequential)
        .ok_or_else(|| VkError::NotFound.message(caps.lang))?;
    item["open"] = json!(false);

    let mut p = Page::default();
    if caps.links {
        p.heading(
            item["title"].as_str().unwrap_or_default(),
            item["subtitle"].as_str(),
            item["artwork"].as_str(),
        );
        if let Some(alb_id) = item["album_id"].as_str() {
            p.link(alb_id, caps.lang.text("Открыть альбом", "Open album"));
        }
        if caps.subject {
            p.subject(item.clone());
        } else {
            p.section(caps.lang.text("Трек", "Track"), Layout::Rows, [item]);
        }
    } else {
        p.section(caps.lang.text("Трек", "Track"), Layout::Rows, [item]);
    }

    if let Some(rec) = rec_res {
        let rows: Vec<Value> = rec["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| track_item(v, caps, allow, membership(v, cache.keys.as_ref()), None, None, sequential))
            .collect();
        if !rows.is_empty() {
            p.section(caps.lang.text("Похожие треки", "Similar tracks"), Layout::Rows, rows);
        }
    }

    let mut reply = p.finish(None);
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    Ok(std::mem::replace(cache, LookupCache::from_cached(None)).finish(reply))
}

fn search(
    client: &mut VkClient,
    query: &str,
    page: u32,
    caps: Caps,
    allow: &HostAllowlist,
    sequential: bool,
    cache: &mut LookupCache,
) -> Reply {
    if query.is_empty() || query.chars().count() > 512 || query.chars().any(char::is_control) {
        return Ok(json!({"items": [], "next_cursor": null}));
    }
    if query == "collection:" && caps.links {
        return search_collection(client, page, caps, allow, sequential);
    }
    if let Some(target) = parse_link_or_id(query) {
        return match target {
            LinkTarget::Track(tid) => track_detail(client, &tid, caps, allow, sequential, cache),
            LinkTarget::Playlist(pl) => playlist_detail(client, &pl, page, caps, allow, sequential, cache),
            LinkTarget::Artist(aid) => artist_detail(client, &aid, page, caps, allow, sequential, cache),
            LinkTarget::OwnerLibrary(oid) => {
                let my_uid = client.ensure_user_id().ok();
                if my_uid == Some(oid) {
                    browse_tracks(client, oid, None, None, page, caps, allow, TrackLikeMode::AllLiked, sequential, Some(cache))
                } else {
                    if cache.keys.is_none()
                        && let Some(u) = my_uid
                        && let Ok(tok) = client.ensure_token(false)
                        && let Some(keys) = fetch_my_track_keys(&client.session, &tok, caps.lang, u)
                    {
                        cache.keys = Some(keys);
                        cache.dirty = true;
                    }
                    let reply = browse_tracks(
                        client,
                        oid,
                        None,
                        None,
                        page,
                        caps,
                        allow,
                        TrackLikeMode::Check(cache.keys.as_ref()),
                        sequential,
                        None,
                    )?;
                    Ok(std::mem::replace(cache, LookupCache::from_cached(None)).finish(reply))
                }
            }
        };
    }
    let prefixes = ["track:", "artist:", "album:", "playlist:", "lyrics:"];
    if let Some((prefix, rest)) = query.split_once(':')
        && prefixes.contains(&format!("{prefix}:").as_str())
    {
        return search_kind(client, prefix, rest.trim(), page, caps, allow, sequential, cache);
    }
    if caps.links && page == 0 {
        return search_mixed(client, query, caps, allow, sequential, cache);
    }
    search_kind(client, "track", query, page, caps, allow, sequential, cache)
}

fn search_collection(client: &mut VkClient, page: u32, caps: Caps, allow: &HostAllowlist, sequential: bool) -> Reply {
    let uid = client.ensure_user_id().map_err(|e| e.message(caps.lang))?;
    if page == 0 {
        let token = client.ensure_token(false).map_err(|e| e.message(caps.lang))?;
        let uid_s = uid.to_string();
        let (pl_res, tr_res) = std::thread::scope(|s| {
            let agent = &client.agent;
            let session = &client.session;
            let lang = caps.lang;
            let tok = token.as_str();
            let u = uid_s.as_str();
            let h_pl = s.spawn(move || {
                call_with_token(agent, session, tok, lang, "audio.getPlaylists", &[("owner_id", u), ("filters", "all"), ("count", "30"), ("offset", "0")]).ok()
            });
            let h_tr = s.spawn(move || {
                call_with_token(agent, session, tok, lang, "audio.get", &[("owner_id", u), ("count", "24"), ("offset", "0")]).ok()
            });
            (h_pl.join().ok().flatten(), h_tr.join().ok().flatten())
        });
        let mut p = Page::default();
        if let Some(resp) = pl_res {
            let mut albums = Vec::new();
            let mut playlists = Vec::new();
            for row in resp["items"].as_array().into_iter().flatten() {
                if let Some(item) = playlist_item(row, caps, allow, None, Some(uid)) {
                    if item["kind"] == "album" {
                        albums.push(item);
                    } else {
                        playlists.push(item);
                    }
                }
            }
            p.section(caps.lang.text("Альбомы", "Albums"), Layout::Grid, albums);
            p.section(caps.lang.text("Плейлисты", "Playlists"), Layout::Grid, playlists);
        }
        if let Some(resp) = tr_res {
            let tracks: Vec<Value> = resp["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| track_item(v, caps, allow, Some(true), None, None, sequential))
                .collect();
            p.section(caps.lang.text("Мои треки", "My tracks"), Layout::Rows, tracks);
        }
        let mut reply = p.finish(None);
        if caps.action_labels {
            reply["action_labels"] = locale::action_labels(caps.lang);
        }
        return Ok(reply);
    }
    Ok(json!({"items": [], "next_cursor": null}))
}

fn search_mixed(
    client: &mut VkClient,
    query: &str,
    caps: Caps,
    allow: &HostAllowlist,
    sequential: bool,
    cache: &mut LookupCache,
) -> Reply {
    let my_uid = client.ensure_user_id().ok();
    let token = client.ensure_token(false).map_err(|e| e.message(caps.lang))?;
    let need_keys = cache.keys.is_none() && my_uid.is_some();

    let (tr_res, alb_res, art_res, pl_res, fetched_keys) = std::thread::scope(|s| {
        let agent = &client.agent;
        let session = &client.session;
        let lang = caps.lang;
        let tok = token.as_str();
        let h_tr = s.spawn(move || {
            call_with_token(agent, session, tok, lang, "audio.search", &[("q", query), ("offset", "0"), ("count", "6"), ("auto_complete", "1")]).ok()
        });
        let h_alb = s.spawn(move || {
            call_with_token(agent, session, tok, lang, "audio.searchAlbums", &[("q", query), ("offset", "0"), ("count", "5")]).ok()
        });
        let h_art = s.spawn(move || {
            call_with_token(agent, session, tok, lang, "audio.searchArtists", &[("q", query), ("offset", "0"), ("count", "5")]).ok()
        });
        let h_pl = s.spawn(move || {
            call_with_token(agent, session, tok, lang, "audio.searchPlaylists", &[("q", query), ("offset", "0"), ("count", "5")]).ok()
        });
        let h_k = need_keys.then(|| s.spawn(move || my_uid.and_then(|u| fetch_my_track_keys(session, tok, lang, u))));
        (
            h_tr.join().ok().flatten(),
            h_alb.join().ok().flatten(),
            h_art.join().ok().flatten(),
            h_pl.join().ok().flatten(),
            h_k.and_then(|h| h.join().ok().flatten()),
        )
    });
    if let Some(keys) = fetched_keys {
        cache.keys = Some(keys);
        cache.dirty = true;
    }

    let mut p = Page::default();
    let short_link = |kind: &str| {
        let id = format!("find:{kind}:{query}");
        (id.chars().count() <= 256).then_some(id)
    };
    if let Some(resp) = tr_res {
        let items: Vec<Value> = resp["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| track_item(v, caps, allow, membership(v, cache.keys.as_ref()), None, None, sequential))
            .collect();
        if !items.is_empty() {
            let label = caps.lang.text("Треки", "Tracks");
            if let Some(id) = short_link("track") {
                p.link(&id, label);
            }
            p.section(label, Layout::Rows, items);
        }
    }
    if let Some(resp) = alb_res {
        let items: Vec<Value> = resp["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| playlist_item(v, caps, allow, Some(true), my_uid))
            .collect();
        if !items.is_empty() {
            let label = caps.lang.text("Альбомы", "Albums");
            if let Some(id) = short_link("album") {
                p.link(&id, label);
            }
            p.section(label, Layout::Grid, items);
        }
    }
    if let Some(resp) = art_res {
        let items: Vec<Value> = resp["items"].as_array().into_iter().flatten().filter_map(|v| artist_item(v, allow)).collect();
        if !items.is_empty() {
            let label = caps.lang.text("Исполнители", "Artists");
            if let Some(id) = short_link("artist") {
                p.link(&id, label);
            }
            p.section(label, Layout::Grid, items);
        }
    }
    if let Some(resp) = pl_res {
        let items: Vec<Value> = resp["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| playlist_item(v, caps, allow, Some(false), my_uid))
            .collect();
        if !items.is_empty() {
            let label = caps.lang.text("Плейлисты", "Playlists");
            if let Some(id) = short_link("playlist") {
                p.link(&id, label);
            }
            p.section(label, Layout::Grid, items);
        }
    }
    let mut reply = p.finish(None);
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    Ok(std::mem::replace(cache, LookupCache::from_cached(None)).finish(reply))
}

#[allow(clippy::too_many_arguments)]
fn search_kind(
    client: &mut VkClient,
    kind: &str,
    term: &str,
    page: u32,
    caps: Caps,
    allow: &HostAllowlist,
    sequential: bool,
    cache: &mut LookupCache,
) -> Reply {
    if term.is_empty() {
        let mut reply = json!({"items": [], "next_cursor": null});
        if caps.categories {
            reply["categories"] = locale::categories(caps.lang);
            reply["selected_category"] = json!(format!("{kind}:"));
        }
        return Ok(reply);
    }
    let my_uid = client.ensure_user_id().ok();
    let token = client.ensure_token(false).map_err(|e| e.message(caps.lang))?;
    let need_keys = matches!(kind, "track" | "lyrics") && cache.keys.is_none() && my_uid.is_some();
    let offset = page.saturating_mul(PAGE_SIZE).to_string();
    let count = PAGE_SIZE.to_string();
    let (method, grid): (&str, bool) = match kind {
        "track" | "lyrics" => ("audio.search", false),
        "album" => ("audio.searchAlbums", true),
        "artist" => ("audio.searchArtists", true),
        "playlist" => ("audio.searchPlaylists", true),
        _ => return Err("Unknown search category.".into()),
    };
    let (resp, fetched_keys) = std::thread::scope(|s| {
        let agent = &client.agent;
        let session = &client.session;
        let lang = caps.lang;
        let tok = token.as_str();
        let off = offset.as_str();
        let cnt = count.as_str();
        let h_sr = s.spawn(move || {
            let mut params = vec![("q", term), ("offset", off), ("count", cnt)];
            match kind {
                "track" => params.push(("auto_complete", "1")),
                "lyrics" => params.push(("lyrics", "1")),
                _ => (),
            }
            call_with_token(agent, session, tok, lang, method, &params)
        });
        let h_k = need_keys.then(|| s.spawn(move || my_uid.and_then(|u| fetch_my_track_keys(session, tok, lang, u))));
        (h_sr.join().unwrap_or(Err(VkError::Network)), h_k.and_then(|h| h.join().ok().flatten()))
    });
    if let Some(keys) = fetched_keys {
        cache.keys = Some(keys);
        cache.dirty = true;
    }
    let resp = resp.map_err(|e| e.message(caps.lang))?;
    let total = resp["count"].as_u64().unwrap_or(0);
    let rows = resp["items"].as_array().map(Vec::as_slice).unwrap_or_default();
    let items: Vec<Value> = rows
        .iter()
        .filter_map(|v| match kind {
            "album" => playlist_item(v, caps, allow, Some(true), my_uid),
            "playlist" => playlist_item(v, caps, allow, Some(false), my_uid),
            "artist" => artist_item(v, allow),
            _ => track_item(v, caps, allow, membership(v, cache.keys.as_ref()), None, None, sequential),
        })
        .collect();
    let more = !rows.is_empty() && u64::from(page.saturating_add(1).saturating_mul(PAGE_SIZE)) < total;
    let mut reply = json!({"items": items, "next_cursor": more.then(|| (page + 1).to_string())});
    if grid {
        reply["layout"] = json!("grid");
    }
    if caps.categories {
        reply["categories"] = locale::categories(caps.lang);
        reply["selected_category"] = json!(format!("{kind}:"));
    }
    if caps.action_labels {
        reply["action_labels"] = locale::action_labels(caps.lang);
    }
    Ok(std::mem::replace(cache, LookupCache::from_cached(None)).finish(reply))
}

fn playback_metadata(params: &Value, sequential: bool) -> Reply {
    let caps = Caps::from_params(params);
    let allow = HostAllowlist::global();
    let ids = params["ids"].as_array().ok_or("Missing track IDs.")?;
    if !(1..=MAX_PLAYLIST_ITEMS as usize).contains(&ids.len()) {
        return Err("Expected 1 to 100 tracks.".into());
    }
    let parsed: Vec<Option<VkTrackId>> = ids.iter().map(|v| v.as_str().and_then(VkTrackId::parse_item_id)).collect();
    let query_pairs: Vec<String> = parsed.iter().flatten().map(VkTrackId::to_vk_param).collect();
    if query_pairs.is_empty() {
        return Ok(Value::Array(vec![Value::Null; ids.len()]));
    }
    let mut client = VkClient::from_store(caps.lang).map_err(|e| e.message(caps.lang))?;
    let audios_arg = query_pairs.join(",");
    let resp = client.call("audio.getById", &[("audios", &audios_arg)]).map_err(|e| e.message(caps.lang))?;
    let rows = resp.as_array().map(Vec::as_slice).unwrap_or_default();
    let liked = caps.known_liked.then_some(true);
    let mut out = Vec::with_capacity(ids.len());
    for entry in parsed {
        let Some(tid) = entry else {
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

fn playback_resolve(params: &Value, sequential: bool) -> Reply {
    let caps = Caps::from_params(params);
    let allow = HostAllowlist::global();
    let id_str = params["id"].as_str().ok_or("Missing track ID.")?;
    let tid = VkTrackId::parse_item_id(id_str).ok_or("Invalid VK track ID.")?;
    let mut client = VkClient::from_store(caps.lang).map_err(|e| e.message(caps.lang))?;
    let pair = tid.to_vk_param();
    let resp = client.call("audio.getById", &[("audios", &pair)]).map_err(|e| e.message(caps.lang))?;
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
        let msg = if caps.lang.is_ru() {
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
    let mut reply = json!({"stream": meta});
    if !caps.stream_details {
        strip_stream_details(&mut reply);
    }
    Ok(reply)
}

fn vk_rows(resp: &Value) -> &[Value] {
    resp["items"].as_array().or_else(|| resp.as_array()).map(Vec::as_slice).unwrap_or_default()
}

pub(crate) fn collect_radio_items(
    rows: &[Value],
    caps: Caps,
    allow: &HostAllowlist,
    sequential: bool,
    emit_limit: usize,
) -> (Vec<Value>, u32) {
    let mut items = Vec::new();
    let mut consumed = 0u32;
    let mut fallback: Option<(u32, Value)> = None;
    for raw in rows {
        consumed += 1;
        if let Some(tid) = mapping::track_id_from_value(raw)
            && raw["content_restricted"].as_u64().is_none_or(|c| c == 0)
            && let Some(meta) = stream_metadata(raw, caps, allow, None, sequential)
        {
            let entry = json!({"id": tid.to_item_id(), "stream": meta});
            if mapping::is_playable_track(raw) {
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

fn radio_next(params: &Value, sequential: bool) -> Reply {
    let started = std::time::Instant::now();
    let caps = Caps::from_params(params);
    let allow = HostAllowlist::global();
    let cursor = params["cursor"].as_str().ok_or("Missing radio cursor.")?;
    let is_start = cursor.starts_with("start:");
    let (target_audio, offset, fetch_count, emit_limit, mut next_base): (Option<String>, u32, u32, usize, String) =
        if cursor == "start:recom" {
            (None, 0, 25, 1, "recom".into())
        } else if let Some(rest) = cursor.strip_prefix("recom:") {
            let off = rest.parse::<u32>().map_err(|_| "Invalid radio cursor.")?;
            (None, off, 25, 25, "recom".into())
        } else if let Some(seed) = cursor.strip_prefix("start:track:") {
            let tid = VkTrackId::parse_vk_pair(seed).ok_or("Invalid radio seed.")?;
            (Some(format!("{}_{}", tid.owner_id, tid.id)), 0, 25, 1, format!("seed:{}_{}", tid.owner_id, tid.id))
        } else if let Some(rest) = cursor.strip_prefix("seed:") {
            let (seed, off_s) = rest.rsplit_once(':').ok_or("Invalid radio cursor.")?;
            let tid = VkTrackId::parse_vk_pair(seed).ok_or("Invalid radio cursor.")?;
            let off = off_s.parse::<u32>().map_err(|_| "Invalid radio cursor.")?;
            (Some(format!("{}_{}", tid.owner_id, tid.id)), off, 25, 25, format!("seed:{}_{}", tid.owner_id, tid.id))
        } else {
            return Err("Invalid radio cursor.".into());
        };
    let mut client = VkClient::from_store(caps.lang).map_err(|e| e.message(caps.lang))?;
    let uid = if target_audio.is_none() {
        Some(client.ensure_user_id().map_err(|e| e.message(caps.lang))?)
    } else {
        None
    };
    let uid_s = uid.map(|u| u.to_string());
    let off_s = offset.to_string();
    let count_s = fetch_count.to_string();
    let mut req_params = vec![("offset", off_s.as_str()), ("count", count_s.as_str())];
    if let Some(ref seed) = target_audio {
        req_params.push(("target_audio", seed.as_str()));
    } else if let Some(ref u) = uid_s {
        req_params.push(("user_id", u.as_str()));
    }
    let resp = client.call("audio.getRecommendations", &req_params).map_err(|e| e.message(caps.lang))?;
    let mut rows_len = vk_rows(&resp).len();
    let (mut items, mut consumed) = collect_radio_items(vk_rows(&resp), caps, allow, sequential, emit_limit);

    // Fallback for `start:recom` when `user_id` yields no usable tracks.
    if items.is_empty()
        && cursor == "start:recom"
        && started.elapsed() < std::time::Duration::from_millis(2400)
        && let Ok(resp2) = client.call("audio.getRecommendations", &[("offset", "0"), ("count", "25")])
    {
        let r2 = vk_rows(&resp2);
        let (i2, c2) = collect_radio_items(r2, caps, allow, sequential, emit_limit);
        if !i2.is_empty() {
            rows_len = r2.len();
            items = i2;
            consumed = c2;
        }
    }
    if items.is_empty()
        && cursor == "start:recom"
        && let Some(ref u) = uid_s
        && started.elapsed() < std::time::Duration::from_millis(2600)
        && let Ok(mine) = client.call("audio.get", &[("owner_id", u.as_str()), ("offset", "0"), ("count", "5")])
        && let Some(seed_tid) = vk_rows(&mine).iter().find_map(mapping::track_id_from_value)
    {
        let seed_param = format!("{}_{}", seed_tid.owner_id, seed_tid.id);
        if let Ok(resp3) = client.call(
            "audio.getRecommendations",
            &[("target_audio", seed_param.as_str()), ("offset", "0"), ("count", "25")],
        ) {
            let r3 = vk_rows(&resp3);
            let (i3, c3) = collect_radio_items(r3, caps, allow, sequential, emit_limit);
            if !i3.is_empty() {
                rows_len = r3.len();
                items = i3;
                consumed = c3;
                next_base = format!("seed:{seed_param}");
            }
        }
    }
    if is_start && items.is_empty() {
        return Err(caps
            .lang
            .text(
                "ВК не вернул доступных треков для запуска рекомендаций.",
                "VK returned no playable tracks to start recommendations.",
            )
            .into());
    }
    let next_offset = offset.saturating_add(consumed);
    let has_more = !items.is_empty()
        && consumed > 0
        && ((consumed as usize) < rows_len || rows_len >= fetch_count as usize)
        && next_offset < 1000;
    let next_cursor = has_more.then(|| format!("{next_base}:{next_offset}"));
    let mut reply = json!({"items": items, "next_cursor": next_cursor});
    if !caps.stream_details {
        strip_stream_details(&mut reply);
    }
    Ok(reply)
}

#[cfg(test)]
mod tests;
