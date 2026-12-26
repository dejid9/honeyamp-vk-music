use super::*;
use crate::api::{parse_vk_envelope, parse_web_token_response};
use crate::credentials::{Auth, Session};
use crate::login::{Outcome, handle_request, parse_auth_form};
use crate::mapping::{
    HostAllowlist, LinkTarget, VkPlaylistId, VkTrackId, artist_names, extract_artwork, normalize_audio_url,
    parse_link_or_id, redact_url, resolve_audio_url,
};
use honeyamp_plugins::Manifest;

#[test]
fn manifest_validates_against_honeyamp() {
    let raw = include_bytes!("../plugin.json");
    let manifest = Manifest::parse(raw).expect("plugin.json must pass honeyamp Manifest::parse");
    assert_eq!(manifest.id, "dejid9.vk-music");
    assert_eq!(manifest.version.to_string(), "0.2.2");
    assert_eq!(manifest.runtime, honeyamp_plugins::manifest::Runtime::Native);
    assert!(manifest.provides.contains_key("honeyamp.music-source"));
    assert!(manifest.provides.contains_key("honeyamp.playback"));
    assert!(manifest.provides.contains_key("honeyamp.radio"));
    assert!(manifest.actions.contains_key("login"));
    assert!(manifest.actions.contains_key("login-manual"));
    assert!(manifest.settings.contains_key("seekable-streams"));
    assert!(manifest.permissions.contains(&honeyamp_plugins::Permission::NativeCode));
    assert!(manifest.permissions.contains(&honeyamp_plugins::Permission::Network("web.api.vk.ru".into())));
    assert!(manifest.permissions.contains(&honeyamp_plugins::Permission::Network("psv4.vkuseraudio.ru".into())));
    assert!(manifest.permissions.contains(&honeyamp_plugins::Permission::Network("sun9-51.vkuserphoto.ru".into())));
    assert!(manifest.permissions.contains(&honeyamp_plugins::Permission::Network("sun1-88.vkuserphoto.ru".into())));
    assert!(manifest.permissions.contains(&honeyamp_plugins::Permission::Network("sun9-68.vkuserphoto.ru".into())));
    assert!(manifest.permissions.contains(&honeyamp_plugins::Permission::Network("pp.userapi.com".into())));
    assert!(manifest.permissions.contains(&honeyamp_plugins::Permission::AudioRedirect("vkuseraudio.ru".into())));
    assert!(manifest.translations.contains_key("ru"));
    assert!(manifest.translations.contains_key("en"));
}

#[test]
fn describe_respects_locale_start_setting_and_flags() {
    let ru = describe(
        &json!({"locale": "ru", "roles": true, "links": true, "collection_query": true, "release_separator": true}),
        &json!({"start": "library-tracks"}),
    );
    assert_eq!(ru["name"], "ВК Музыка");
    assert_eq!(ru["tabs"][0]["id"], "library-tracks");
    assert_eq!(ru["tabs"][1]["id"], "home");
    assert_eq!(ru["roles"]["favorites"], "library-tracks");
    assert_eq!(ru["collection_query"], "collection:");
    assert_eq!(ru["release_separator"], ":");

    let en = describe(&json!({"locale": "en"}), &json!({"start": "home"}));
    assert_eq!(en["name"], "VK Music");
    assert_eq!(en["tabs"][0]["id"], "home");
    assert!(en.get("roles").is_none());
    assert!(en.get("collection_query").is_none());
}

#[test]
fn home_links_match_section_titles_to_avoid_duplicate_subtabs() {
    let caps = Caps::from_params(&json!({"locale": "ru", "links": true, "liked_sections": true, "action_labels": true}));
    let allow = HostAllowlist::global();
    let sample_pl = playlist_item(
        &json!({"owner_id": 334765553, "id": 10, "title": "My list", "count": 5, "is_following": false}),
        caps,
        allow,
        Some(false),
        Some(334765553),
    )
    .unwrap();
    // User's own playlist must NOT expose like/unlike actions (unlike would delete it).
    assert!(sample_pl.get("liked").is_none());
    let sample_alb = playlist_item(
        &json!({"owner_id": -2000123, "id": 77, "title": "Album", "count": 10, "is_following": true}),
        caps,
        allow,
        Some(true),
        Some(334765553),
    )
    .unwrap();
    assert_eq!(sample_alb["liked"], true);
    let sample_tr = track_item(
        &json!({"owner_id": 334765553, "id": 1, "title": "Song", "artist": "Art", "duration": 180, "is_licensed": true}),
        caps,
        allow,
        Some(true),
        None,
        None,
        true,
    )
    .unwrap();
    let page = build_home_page(caps, vec![sample_pl], vec![sample_alb], vec![sample_tr]);
    let section_titles: Vec<&str> = page["sections"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["title"].as_str())
        .collect();
    for link in page["links"].as_array().unwrap() {
        let title = link["title"].as_str().unwrap();
        assert!(
            section_titles.contains(&title),
            "link '{title}' must match a section title so honeyamp doesn't render a duplicate subtab"
        );
    }
}

#[test]
fn playlist_tracks_do_not_get_false_liked_marks() {
    let mut keys = HashSet::new();
    keys.insert((334765553, 1));
    assert_eq!(membership(&json!({"owner_id": 334765553, "id": 1}), Some(&keys)), Some(true));
    assert_eq!(membership(&json!({"owner_id": -2001485874, "id": 6485874}), Some(&keys)), Some(false));
    assert_eq!(membership(&json!({"owner_id": -2001485874, "id": 6485874}), None), None);
}

#[test]
fn parses_vk_track_and_playlist_ids() {
    let t = VkTrackId::parse_item_id("track:-2000123456:456239017:abc_123").unwrap();
    assert_eq!(t.owner_id, -2000123456);
    assert_eq!(t.id, 456239017);
    assert_eq!(t.access_key.as_deref(), Some("abc_123"));
    assert_eq!(t.to_vk_param(), "-2000123456_456239017_abc_123");
    assert_eq!(t.to_item_id(), "track:-2000123456:456239017:abc_123");

    let p = VkPlaylistId::parse_item_id("album:-2000111222:12345:k99").unwrap();
    assert!(p.is_album);
    assert_eq!(p.owner_id, -2000111222);
    assert_eq!(p.id, 12345);
    assert!(VkTrackId::parse_item_id("track:bad:0").is_none());
    assert!(VkTrackId::parse_item_id("track:1:2:bad!key").is_none());
}

#[test]
fn parses_vk_links() {
    assert_eq!(
        parse_link_or_id("https://vk.ru/music/album/-2000123_987_xyz"),
        Some(LinkTarget::Playlist(VkPlaylistId {
            owner_id: -2000123,
            id: 987,
            access_key: Some("xyz".into()),
            is_album: true
        }))
    );
    assert_eq!(
        parse_link_or_id("https://vk.ru/audios334765553?z=audio_playlist334765553_42"),
        Some(LinkTarget::Playlist(VkPlaylistId { owner_id: 334765553, id: 42, access_key: None, is_album: false }))
    );
    assert_eq!(
        parse_link_or_id("https://vk.com/artist/daftpunk"),
        Some(LinkTarget::Artist("daftpunk".into()))
    );
    assert_eq!(
        parse_link_or_id("https://vk.ru/audio-2001485874_6485874"),
        Some(LinkTarget::Track(VkTrackId { owner_id: -2001485874, id: 6485874, access_key: None }))
    );
    assert_eq!(parse_link_or_id("https://vk.ru/audios334765553"), Some(LinkTarget::OwnerLibrary(334765553)));
    assert!(parse_link_or_id("https://evil.example/music/album/-1_2").is_none());
}

#[test]
fn normalizes_audio_deterministically_for_mp3_and_artwork() {
    let allow = HostAllowlist::global();
    assert_eq!(
        normalize_audio_url("https://psv4.vkuseraudio.ru/s/v1/amp2/abc.mp3?extra=123"),
        Some(("https://psv4.vkuseraudio.ru/s/v1/amp2/abc.mp3?extra=123".into(), "mp3"))
    );
    assert_eq!(
        normalize_audio_url("https://cs1-41v4.vkuseraudio.net/p1/audios/abcdef/index.m3u8?extra=xyz"),
        Some(("https://cs1-41v4.vkuseraudio.net/p1/audios/abcdef.mp3?extra=xyz".into(), "mp3"))
    );
    assert!(normalize_audio_url("https://vk.com/mp3/audio_api_unavailable.mp3").is_none());
    assert!(normalize_audio_url("http://psv4.vkuseraudio.ru/a.mp3").is_none());
    assert_eq!(redact_url("https://psv4.vkuseraudio.ru/s/v1/amp2/abc.mp3?extra=secret"), "https://psv4.vkuseraudio.ru/s/v1/amp2/abc.mp3");

    // Non-mp3 fallback streams must not silently flip extension from mp3 to m4a.
    let only_m4a = json!({
        "url": "",
        "audio_streams": [
            {"type": "dash", "url": "https://vd123.okcdn.ru/manifest.mpd"},
            {"type": "aac", "url": "https://vd123.okcdn.ru/track.m4a"}
        ]
    });
    assert_eq!(resolve_audio_url(&only_m4a), None);

    let track_with_art = json!({
        "thumb": {
            "photo_68": "https://sun9-47.vkuserphoto.ru/small.jpg",
            "photo_300": "https://sun9-47.vkuserphoto.ru/med.jpg",
            "photo_600": "https://unknown.evil.example/big.jpg"
        }
    });
    assert_eq!(extract_artwork(&track_with_art, allow).as_deref(), Some("https://sun9-47.vkuserphoto.ru/med.jpg"));
}

#[test]
fn maps_ugc_and_licensed_tracks_with_consistent_sequential_flag() {
    let allow = HostAllowlist::global();
    let caps = Caps::from_params(&json!({
        "locale": "ru",
        "explicit": true,
        "item_actions": true,
        "stream_details": true,
        "queue_metadata": true,
        "download_metadata": true
    }));
    let raw = json!({
        "id": 456239017,
        "owner_id": -2000123456,
        "artist": "Fallback Artist",
        "main_artists": [{"id": "12345", "name": "Porter Robinson"}],
        "featured_artists": [{"id": "999", "name": "Madeon"}],
        "title": "Shelter",
        "duration": 219,
        "genre_id": 22,
        "is_explicit": true,
        "is_licensed": true,
        "url": "https://cs1-81v4.vkuseraudio.ru/s/v1/acmp/sample.mp3?extra=tok",
        "thumb": {"photo_300": "https://sun9-47.vkuserphoto.ru/cover.jpg"},
        "album": {"owner_id": -2000111, "id": 77, "title": "Shelter (Single)"}
    });
    assert_eq!(artist_names(&raw), "Porter Robinson, Madeon");
    let item = track_item(&raw, caps, allow, Some(false), None, None, true).unwrap();
    assert_eq!(item["id"], "track:-2000123456:456239017");
    assert_eq!(item["duration_ms"], 219_000);
    assert_eq!(item["play"], true);
    assert_eq!(item["explicit"], true);
    assert_eq!(item["actions"], json!(["like"]));
    assert_eq!(item["artwork"], "https://sun9-47.vkuserphoto.ru/cover.jpg");
    assert_eq!(item["artist_id"], "artist:12345");
    assert_eq!(item["album_id"], "album:-2000111:77");
    assert_eq!(item["queue_metadata"]["genre"], "Электропоп и диско");
    assert_eq!(item["queue_metadata"]["extension"], "mp3");
    assert_eq!(item["queue_metadata"]["sequential"], true);
    assert!(item["queue_metadata"].get("url").is_none());

    let meta_seekable = stream_metadata(&raw, caps, allow, Some(false), false).unwrap();
    assert_eq!(meta_seekable["extension"], "mp3");
    assert!(meta_seekable.get("sequential").is_none());
}

#[test]
fn parses_web_token_and_vk_envelopes() {
    let (tok, exp, uid) = parse_web_token_response(
        r#"{"type":"okay","data":{"access_token":"vk1.a.test_tok","expires_in":1200,"user_id":334765553}}"#,
        1000,
    )
    .unwrap();
    assert_eq!(tok, "vk1.a.test_tok");
    assert_eq!(exp, 2200);
    assert_eq!(uid, Some(334765553));

    assert_eq!(parse_web_token_response(r#"{"type":"error"}"#, 1000), Err(VkError::AuthExpired));
    assert_eq!(parse_vk_envelope(r#"{"error":{"error_code":5}}"#), Err(VkError::AuthExpired));
    assert_eq!(parse_vk_envelope(r#"{"error":{"error_code":14}}"#), Err(VkError::Captcha));
    assert_eq!(parse_vk_envelope(r#"{"error":{"error_code":6}}"#), Err(VkError::RateLimited));
    assert_eq!(parse_vk_envelope(r#"{"response":[1,2]}"#).unwrap(), json!([1, 2]));
}

#[test]
fn redacts_secrets_and_validates_loopback_form() {
    let session = Session {
        auth: Auth::WebCookies {
            remixsid: "secret_sid_123".into(),
            p: Some("secret_p_456".into()),
            l: Some("secret_l_111".into()),
            remixnsid: Some("secret_nsid_222".into()),
            remixsuid: None,
            user_agent: None,
        },
        user_id: Some(1),
        web_token: Some("secret_tok_789".into()),
        token_expires_at: Some(9999),
    };
    let leaked = session.redact("bad secret_sid_123 and secret_p_456 and secret_tok_789 and secret_l_111");
    assert!(!leaked.contains("secret_"));
    assert_eq!(
        session.cookie_header().as_deref(),
        Some("remixsid=secret_sid_123; p=secret_p_456; l=secret_l_111; remixnsid=secret_nsid_222")
    );
    assert!(session.serialize_bounded(2560).unwrap().len() <= 2560);

    let cached = parse_cached_my_tracks(&json!({"ts": 1000, "keys": [[334765553, 1], [-200, 2]]}), 1100).unwrap();
    assert!(cached.contains(&(334765553, 1)));
    assert!(cached.contains(&(-200, 2)));
    assert!(parse_cached_my_tracks(&json!({"ts": 1000, "keys": []}), 1500).is_none());

    assert!(parse_auth_form("csrf=wrong&remixsid=abc", "good", Lang::En).is_err());
    assert!(parse_auth_form("csrf=good&remixsid=bad;inj", "good", Lang::En).is_err());
    assert_eq!(
        parse_auth_form("csrf=good&remixsid=valid_sid&p=valid_p", "good", Lang::Ru).unwrap(),
        Auth::WebCookies {
            remixsid: "valid_sid".into(),
            p: Some("valid_p".into()),
            l: None,
            remixnsid: None,
            remixsuid: None,
            user_agent: None,
        }
    );
    assert_eq!(
        parse_auth_form("csrf=good&access_token=vk1.a.tok&user_agent=KateMobileAndroid", "good", Lang::En).unwrap(),
        Auth::Token { access_token: "vk1.a.tok".into(), user_agent: Some("KateMobileAndroid".into()) }
    );

    assert!(matches!(
        handle_request("GET /nonce HTTP/1.1\r\nHost: evil.example\r\n\r\n", "127.0.0.1:9999", "/nonce", "c", Lang::Ru),
        Outcome::Ignore
    ));
    assert!(matches!(
        handle_request("GET /nonce HTTP/1.1\r\nHost: 127.0.0.1:9999\r\n\r\n", "127.0.0.1:9999", "/nonce", "c", Lang::Ru),
        Outcome::Form { status: "200 OK", .. }
    ));
}

#[test]
fn collect_radio_items_skips_restricted_and_prefers_playable() {
    let allow = HostAllowlist::global();
    let caps = Caps::from_params(&json!({"locale": "ru"}));
    let rows = vec![
        json!({"owner_id": 1, "id": 1, "title": "Restricted", "duration": 120, "content_restricted": 1, "is_licensed": true}),
        json!({"owner_id": 1, "id": 2, "title": "NoUrl", "duration": 120, "url": ""}),
        json!({"owner_id": 1, "id": 3, "title": "Playable", "duration": 180, "is_licensed": true}),
    ];
    let (items, consumed) = collect_radio_items(&rows, caps, allow, true, 1);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], "track:1:3");
    assert_eq!(consumed, 3);

    // Falls back to non-restricted item if none explicitly marked playable.
    let (fb, fb_consumed) = collect_radio_items(&rows[..2], caps, allow, true, 1);
    assert_eq!(fb.len(), 1);
    assert_eq!(fb[0]["id"], "track:1:2");
    assert_eq!(fb_consumed, 2);

    // Playlist cover from sun9-51 and thumbs fallback.
    let pl_art = json!({"thumbs": [{"photo_300": "https://sun9-51.vkuserphoto.ru/cover.jpg"}]});
    assert_eq!(extract_artwork(&pl_art, allow).as_deref(), Some("https://sun9-51.vkuserphoto.ru/cover.jpg"));
}
