use super::*;
use crate::mapping::{LinkTarget, VkPlaylistId, VkTrackId, artist_names, normalize_audio_url, parse_link_or_id, resolve_audio_url};
use crate::vk::{parse_vk_envelope, parse_web_token_response, unwrap_exchange_reply, unwrap_http_reply};

#[test]
fn manifest_matches_plugin_web_requests_draft_spec() {
    let manifest: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
    assert_eq!(manifest["api"], 1);
    assert_eq!(manifest["id"], "dejid9.vk-music");
    assert_eq!(manifest["version"], "0.3.0");
    assert_eq!(manifest["runtime"], "wasm");
    assert!(manifest.get("account").is_none());

    let perms = manifest["permissions"].as_array().unwrap();
    assert!(!perms.iter().any(|p| p == "native_code"), "wasm plugin must not request native_code");
    assert!(!perms.iter().any(|p| p == "read_session"), "normal cookie injection needs no read_session");
    assert!(perms.iter().any(|p| p["network"] == "login.vk.ru"));
    assert!(perms.iter().any(|p| p["web_request"] == "login.vk.ru"));
    assert!(perms.iter().any(|p| p["network"] == "web.api.vk.ru"));
    assert!(perms.iter().any(|p| p["web_request"] == "web.api.vk.ru"));

    let session_fields = perms.iter().find_map(|p| p["session"].as_array()).expect("session permission required");
    assert!((1..=4).contains(&session_fields.len()));
    assert!(session_fields.iter().any(|f| f["key"] == "remixsid" && f["optional"] != true));
    assert!(session_fields.iter().all(|f| f["host"] == "login.vk.ru"));

    assert_eq!(manifest["actions"]["login"]["mode"], "login");
    assert_eq!(manifest["actions"]["logout"]["mode"], "logout");
    assert!(manifest["translations"]["ru"].is_object());
    assert!(manifest["translations"]["en"].is_object());
}

#[test]
fn exchange_and_api_calls_use_host_secret_injection_without_leaking_secrets() {
    let ex = exchange_token_call(json!({"op": "after_exchange"}));
    assert_eq!(ex["$call"]["method"], "http.request");
    assert_eq!(ex["$call"]["params"]["host"], "login.vk.ru");
    assert_eq!(ex["$call"]["params"]["path"], "/?act=web_token");
    assert_eq!(ex["$call"]["params"]["method"], "POST");
    assert_eq!(ex["$call"]["params"]["cookies"]["remixsid"], json!({"secret": "remixsid"}));
    assert_eq!(ex["$call"]["params"]["headers"]["Origin"], "https://vk.ru");
    assert!(ex["$call"]["params"]["headers"].get("Cookie").is_none());

    let api = replay_api_spec(&api_spec("audio.search", vec![("q".into(), "test".into())]), Lang::Ru, json!({"op": "x"})).unwrap();
    assert_eq!(api["$call"]["method"], "http.request");
    assert_eq!(api["$call"]["params"]["host"], "web.api.vk.ru");
    assert_eq!(api["$call"]["params"]["form"]["access_token"], json!({"secret": "access"}));
    assert_eq!(api["$call"]["params"]["form"]["q"], "test");

    let probe = probe_audio_call("https://psv4.vkuseraudio.ru/s/v1/amp2/a.mp3", json!({"op": "resolve_probed"}));
    assert_eq!(probe["$call"]["method"], "http.probe_audio");
}

#[test]
fn handles_token_exchange_and_refresh_flow() {
    let (tok, uid) = parse_web_token_response(r#"{"type":"okay","data":{"access_token":"vk1.a.demo","user_id":334765553}}"#).unwrap();
    assert_eq!(tok, "vk1.a.demo");
    assert_eq!(uid, Some(334765553));
    assert_eq!(unwrap_exchange_reply(&json!({"error": {"code": "sign_in_required"}})), Err(VkError::NotSignedIn));
    assert_eq!(unwrap_http_reply(&json!({"result": {"status": 429, "retry_after_seconds": 7}})), Err(VkError::RateLimited(Some(7))));
    assert_eq!(parse_vk_envelope(r#"{"error":{"error_code":5}}"#), Err(VkError::AuthExpired));
    assert_eq!(parse_vk_envelope(r#"{"error":{"error_code":14}}"#), Err(VkError::Captcha));

    // Expired access token triggers secrets.remove -> exchange -> secrets.set -> replay.
    let stale_state = json!({"op": "tracks_page", "lang": "ru", "refreshed": false, "replay": api_spec("audio.get", vec![])});
    let next = maybe_refresh(VkError::AuthExpired, &stale_state, Lang::Ru).unwrap();
    assert_eq!(next["$call"]["method"], "secrets.remove");
    assert_eq!(next["$call"]["params"]["key"], "access");
    assert_eq!(next["$call"]["state"]["next"]["refreshed"], true);
}

#[test]
fn describe_home_links_and_playlist_tracks_stay_clean() {
    let ru = describe(
        &json!({"locale": "ru", "roles": true, "links": true, "collection_query": true, "release_separator": true}),
        &json!({"start": "library-tracks"}),
    );
    assert_eq!(ru["name"], "ВК Музыка");
    assert_eq!(ru["tabs"][0]["id"], "library-tracks");
    assert_eq!(ru["collection_query"], "collection:");

    let caps = Caps::from_params(&json!({"locale": "ru", "links": true, "liked_sections": true, "action_labels": true, "item_actions": true}));
    let allow = HostAllowlist::global();
    let own_pl = playlist_item(&json!({"owner_id": 1, "id": 2, "title": "My", "count": 3}), caps, allow, Some(false), Some(1)).unwrap();
    assert!(own_pl.get("liked").is_none());
    assert_eq!(own_pl["actions"], json!([]));
    let page = build_home_page(caps, vec![own_pl], vec![], vec![]);
    let titles: Vec<&str> = page["sections"].as_array().unwrap().iter().filter_map(|s| s["title"].as_str()).collect();
    for link in page["links"].as_array().unwrap() {
        assert!(titles.contains(&link["title"].as_str().unwrap()));
    }
}

#[test]
fn parses_ids_links_and_mp3_deterministically() {
    let t = VkTrackId::parse_item_id("track:-2001485874:6485874").unwrap();
    assert_eq!(t.to_vk_param(), "-2001485874_6485874");
    assert_eq!(
        parse_link_or_id("https://vk.ru/music/album/-2000123_987_xyz"),
        Some(LinkTarget::Playlist(VkPlaylistId { owner_id: -2000123, id: 987, access_key: Some("xyz".into()), is_album: true }))
    );
    assert_eq!(
        normalize_audio_url("https://cs1-41v4.vkuseraudio.net/p1/audios/abcdef/index.m3u8?extra=xyz"),
        Some(("https://cs1-41v4.vkuseraudio.net/p1/audios/abcdef.mp3?extra=xyz".into(), "mp3"))
    );
    assert_eq!(resolve_audio_url(&json!({"url": "", "audio_streams": [{"type": "aac", "url": "https://vd1.okcdn.ru/x.m4a"}]})), None);
    let raw = json!({"main_artists": [{"name": "Porter Robinson"}], "featured_artists": [{"name": "Amy Millan"}]});
    assert_eq!(artist_names(&raw), "Porter Robinson, Amy Millan");
}
