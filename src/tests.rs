use super::*;
use crate::catalog::assemble_page;
use crate::mapping::{
    LinkTarget, VkPlaylistId, VkTrackId, artist_names, extract_artwork, is_placeholder_artwork, normalize_audio_url,
    parse_link_or_id, playlist_item, resolve_audio_url, track_fingerprint, track_item,
};
use crate::vk::{parse_vk_envelope, parse_web_token_response, unwrap_exchange_reply, unwrap_http_reply};
use honeyamp_plugins::Manifest;

#[test]
fn manifest_validates_against_honeyamp_050() {
    let raw = include_bytes!("../plugin.json");
    let manifest = Manifest::parse(raw).expect("plugin.json must validate against honeyamp dev 65d95af0");
    assert_eq!(manifest.id, "dejid9.vk-music");
    assert_eq!(manifest.version.to_string(), "0.7.1");
    assert!(
        manifest
            .description
            .as_deref()
            .is_some_and(|d| d.contains("https://github.com/dejid9/honeyamp-vk-music/releases"))
    );
    assert_eq!(manifest.runtime, honeyamp_plugins::manifest::Runtime::Wasm);
    assert!(manifest.account.is_none());
    assert_eq!(manifest.provides["honeyamp.playback"].to_string(), "1.2.0");
    assert_eq!(manifest.provides["honeyamp.radio"].to_string(), "1.1.0");
    assert_eq!(manifest.provides["honeyamp.offline"].to_string(), "1.0.0");
    assert!(manifest.provides_offline());
    assert!(manifest.permissions.contains(&honeyamp_plugins::Permission::WebRequest("login.vk.ru".into())));
    assert!(manifest.permissions.contains(&honeyamp_plugins::Permission::WebRequest("web.api.vk.ru".into())));
    assert!(manifest.permissions.contains(&honeyamp_plugins::Permission::Network("sun9-51.vkuserphoto.ru".into())));
    assert!(manifest.permissions.contains(&honeyamp_plugins::Permission::Network("sun1-88.vkuserphoto.ru".into())));
    assert!(manifest.permissions.contains(&honeyamp_plugins::Permission::Network("sun9-68.vkuserphoto.ru".into())));
    assert!(manifest.permissions.contains(&honeyamp_plugins::Permission::Network("pp.userapi.com".into())));
    assert!(!manifest.permissions.contains(&honeyamp_plugins::Permission::ReadSession));
    assert!(!manifest.permissions.contains(&honeyamp_plugins::Permission::NativeCode));
    assert!(manifest.session_fields().is_some());
    assert!(manifest.settings.contains_key("playlist-layout"));
    assert!(manifest.settings.contains_key("playback-mode"));
    assert!(manifest.translations.contains_key("ru"));
    assert!(manifest.translations.contains_key("en"));

    // Zero-allocation HostAllowlist must match every `network` entry in plugin.json identically.
    let allow = HostAllowlist::global();
    let net_hosts: Vec<String> = manifest
        .permissions
        .iter()
        .filter_map(|p| match p {
            honeyamp_plugins::Permission::Network(h) => Some(h.clone()),
            _ => None,
        })
        .collect();
    assert!(net_hosts.len() > 500);
    for host in &net_hosts {
        assert!(allow.allows_network(host), "missing host in zero-alloc allowlist: {host}");
        assert!(allow.allows_network(&host.to_ascii_uppercase()), "case-insensitive check failed: {host}");
    }
    for bad in ["evil.example", "sun1-0.vkuserphoto.ru", "sun1-100.vkuserphoto.ru", "sun2-1.vkuserphoto.ru", "cs1-91v4.vkuseraudio.ru", "cs9-25v4.vkuseraudio.ru", "sun6-19.userapi.com"] {
        assert!(!allow.allows_network(bad), "unexpected host allowed: {bad}");
    }
}

#[test]
fn secrets_status_drives_dynamic_optional_cookies_and_refresh() {
    let start = handle(Request {
        method: "interface.call".into(),
        params: json!({"interface": "honeyamp.music-source", "method": "browse", "params": {"tab": "home"}}),
    })
    .unwrap();
    assert_eq!(start["$call"]["method"], "settings.get");

    let status = handle(Request {
        method: "resume".into(),
        params: json!({"state": start["$call"]["state"], "result": {"playback-mode": "auto", "playlist-layout": "grid"}}),
    })
    .unwrap();
    assert_eq!(status["$call"]["method"], "secrets.status");

    // Signed-out status immediately asks the user to sign in.
    let err = handle(Request {
        method: "resume".into(),
        params: json!({"state": status["$call"]["state"], "result": {"signed_in": false, "keys": []}}),
    })
    .unwrap_err();
    assert_eq!(err, "Sign in to this music service.");
    assert_eq!(VkError::AuthExpired.message(Lang::Ru), "Sign in to this music service.");

    // Only cookies reported by `secrets.status` are sent on exchange (no missing optional `p`/`l`/`remixnsid`).
    let ex = handle(Request {
        method: "resume".into(),
        params: json!({"state": status["$call"]["state"], "result": {"signed_in": true, "keys": ["remixsid", "p"]}}),
    })
    .unwrap();
    let cookies = ex["$call"]["params"]["cookies"].as_object().unwrap();
    assert_eq!(cookies.len(), 2);
    assert_eq!(cookies["remixsid"], json!({"secret": "remixsid"}));
    assert_eq!(cookies["p"], json!({"secret": "p"}));
    assert!(!cookies.contains_key("l"));
    assert!(!cookies.contains_key("remixnsid"));

    // Host errors return explicit localized guidance.
    let net_err = handle(Request {
        method: "resume".into(),
        params: json!({"state": status["$call"]["state"], "error": {"code": "network_disabled"}}),
    })
    .unwrap_err();
    assert!(net_err.contains("сеть") || net_err.contains("network"));

    let (tok, uid) = parse_web_token_response(r#"{"type":"okay","data":{"access_token":"vk1.a.demo","user_id":334765553}}"#).unwrap();
    assert_eq!(tok, "vk1.a.demo");
    assert_eq!(uid, Some(334765553));
    assert_eq!(unwrap_exchange_reply(&json!({"error": {"code": "sign_in_required"}})), Err(VkError::NotSignedIn));
    assert_eq!(unwrap_http_reply(&json!({"result": {"status": 429, "retry_after_seconds": 7}})), Err(VkError::RateLimited(Some(7))));
    assert_eq!(parse_vk_envelope(r#"{"error":{"error_code":5}}"#), Err(VkError::AuthExpired));
    assert_eq!(parse_vk_envelope(r#"{"error":{"error_code":14}}"#), Err(VkError::Captcha));
}

#[test]
fn resolve_probes_audio_and_reads_url_from_probe_result() {
    let url = "https://psv4.vkuseraudio.ru/s/v1/amp2/sample.mp3";
    let state = json!({"op": "resolve_done", "caps": {"locale": "ru", "stream_details": true}, "sequential": false, "cookie_keys": ["remixsid"]});
    let track_resp = json!([{"owner_id": 1, "id": 2, "title": "Test", "duration": 180, "url": url, "thumb": {"photo_300": "https://sun9-51.vkuserphoto.ru/placeholder.jpg"}}]);
    let probe = handle(Request {
        method: "resume".into(),
        params: json!({"state": state, "result": {"status": 200, "text": json!({"response": track_resp}).to_string()}}),
    })
    .unwrap();
    assert_eq!(probe["$call"]["method"], "http.probe_audio");
    assert!(probe["$call"]["state"]["meta"].get("artwork").is_none(), "resolve must omit artwork to preserve playlist cover");
    assert!(!probe["$call"]["state"].to_string().contains(url), "signed URL must stay out of state");

    let seekable = handle(Request {
        method: "resume".into(),
        params: json!({"state": probe["$call"]["state"], "result": {"url": url, "seekable": true}}),
    })
    .unwrap();
    assert_eq!(seekable["stream"]["url"], url);
    assert!(seekable["stream"].get("sequential").is_none());

    let non_seekable = handle(Request {
        method: "resume".into(),
        params: json!({"state": probe["$call"]["state"], "result": {"url": url, "seekable": false}}),
    })
    .unwrap();
    assert_eq!(non_seekable["$call"]["method"], "storage.set");
    assert_eq!(non_seekable["$call"]["params"]["key"], RESOLVE_DIAG_KEY);
    assert!(
        handle(Request {
            method: "resume".into(),
            params: json!({"state": non_seekable["$call"]["state"], "result": null}),
        })
        .is_err()
    );

    let seq_state = json!({"op": "resolve_done", "caps": {"locale": "ru", "stream_details": true}, "sequential": true, "cookie_keys": ["remixsid"]});
    let seq_out = handle(Request {
        method: "resume".into(),
        params: json!({"state": seq_state, "result": {"status": 200, "text": json!({"response": track_resp}).to_string()}}),
    })
    .unwrap();
    assert_eq!(seq_out["stream"]["url"], url);
    assert_eq!(seq_out["stream"]["sequential"], true);
}

#[test]
fn matches_cloned_my_music_tracks_via_fingerprint_and_supports_grid_layout() {
    let lib_track = json!({"owner_id": 334765553, "id": 999999, "title": "Divinity", "artist": "Porter Robinson", "duration": 368, "is_licensed": true});
    let pl_track = json!({"owner_id": -2001485874, "id": 6485874, "title": "Divinity", "artist": "Porter Robinson", "duration": 368, "is_licensed": true});
    let mut lib = MyLibrary::default();
    lib.extend_from_rows(&[lib_track]);
    assert!(track_fingerprint(&pl_track).is_some());
    assert!(lib.contains_track(&pl_track), "cloned library track must match playlist copy");

    let state = json!({
        "uid": 334765553, "page": 0, "pl_id": "playlist:334765553:1", "is_album": false,
        "caps": {"locale": "ru", "links": true, "item_actions": true, "queue_metadata": true},
        "sequential": true, "grid_tracks": true, "my_lib": lib.to_cache_value()
    });
    let tracks_resp = json!({"count": 1, "items": [pl_track]});
    let meta_resp = json!({"playlist": {"owner_id": 334765553, "id": 1, "title": "Favorites", "photo": {"photo_300": "https://sun9-51.vkuserphoto.ru/pl.jpg"}}});
    let reply = format_playlist_reply(&state, &tracks_resp, Some(&meta_resp));
    assert_eq!(reply["layout"], "grid");
    assert_eq!(reply["items"][0]["liked"], true);
    assert_eq!(reply["items"][0]["queue_metadata"]["sequential"], true);
}

#[test]
fn artwork_prefers_real_track_cover_in_playlist_and_rejects_placeholders() {
    let allow = HostAllowlist::global();
    let caps = Caps::from_params(&json!({"locale": "ru", "stream_details": true, "queue_metadata": true}));
    assert!(is_placeholder_artwork("https://sun9-51.vkuserphoto.ru/images/audio_placeholder.png"));
    assert!(is_placeholder_artwork("https://sun1-56.vkuserphoto.ru/impg/HehctiE1-frKpws7s78wznrtkXgv1gTioSSmAQ/aEqrkJepsII.jpg"));
    assert!(is_placeholder_artwork("https://sun1-24.vkuserphoto.ru/impg/a14tnqjbgW5oG43dn7ktccQJLKLE1MAovnxOPg/PrmC_td_vtk.jpg"));
    assert!(is_placeholder_artwork("https://sun1-47.vkuserphoto.ru/impg/Zr6N3RneFx2_RkuI85fMKeFYqKDSA4t-suNG0g/Fz2TOaKX57U.jpg"));
    assert!(is_placeholder_artwork("https://sun1-22.vkuserphoto.ru/impg/XW2XGG3X0sd0adJPZx_aoIzgMqXBJdOJpNyamg/VfbwZrqkM1I.jpg"));
    assert_eq!(
        extract_artwork(&json!({"thumbs": [{"photo_300": "https://sun9-51.vkuserphoto.ru/images/audio_placeholder.png"}, {"photo_300": "https://sun9-51.vkuserphoto.ru/real.jpg"}]}), allow).as_deref(),
        Some("https://sun9-51.vkuserphoto.ru/real.jpg")
    );
    // Any 375x375 thumb carrying `main_color` is VK's colored musical-note placeholder and must fall back to the playlist cover.
    let note_track = json!({
        "owner_id": -173135991, "id": 456240538, "title": "BONNIE", "artist": "Vylet", "duration": 262, "is_licensed": true,
        "thumb": {
            "width": 375,
            "height": 375,
            "main_color": "#918BFF",
            "photo_300": "https://sun1-56.vkuserphoto.ru/impg/other_color_token/abc.jpg"
        }
    });
    assert_eq!(extract_artwork(&note_track, allow), None);
    let pl_ov = AlbumOverride {
        id: "playlist:-173135991:66:key",
        title: "CUTIEMARKS",
        artwork: Some("https://sun1-56.vkuserphoto.ru/impg/6ES1xbg6ro1m7NV2LcXxcro7CXMuMVpP7Of5Cg/REZHcv9HCSI.jpg"),
        year: None,
        artist: None,
        is_album: false,
    };
    let note_item = track_item(&note_track, caps, allow, None, Some(3), Some(pl_ov), true).unwrap();
    assert_eq!(note_item["artwork"], pl_ov.artwork.unwrap());
    assert_eq!(note_item["queue_metadata"]["artwork"], pl_ov.artwork.unwrap());

    // Real 300x300 playlist covers (even with `main_color`) must be kept.
    let real_pl = json!({
        "photo": {
            "width": 300,
            "height": 300,
            "main_color": "#AA2244",
            "photo_300": "https://sun1-56.vkuserphoto.ru/impg/6ES1xbg6ro1m7NV2LcXxcro7CXMuMVpP7Of5Cg/REZHcv9HCSI.jpg"
        }
    });
    assert_eq!(extract_artwork(&real_pl, allow).as_deref(), pl_ov.artwork);

    // Real track covers inside a playlist still take precedence over the playlist cover.
    let track = json!({
        "owner_id": -200, "id": 5, "title": "Own", "artist": "Art", "duration": 100, "is_licensed": true,
        "thumb": {"width": 600, "height": 600, "photo_300": "https://sun1-88.vkuserphoto.ru/track.jpg"}
    });
    let item = track_item(&track, caps, allow, None, None, Some(pl_ov), true).unwrap();
    assert_eq!(item["artwork"], "https://sun1-88.vkuserphoto.ru/track.jpg");

    // Page > 0 checks pl_meta_cache first and falls back to playlist metadata fetch on a miss so rows 41+ inherit the cover.
    let p2_state = json!({
        "op": "pl_tracks", "page": 1, "owner_id": -173135991, "playlist_id": 66, "access_key": "key",
        "pl_id": "playlist:-173135991:66:key", "is_album": false, "caps": {"locale": "ru"}, "cookie_keys": ["remixsid"]
    });
    let p2_cache = handle(Request {
        method: "resume".into(),
        params: json!({"state": p2_state, "result": {"status": 200, "text": json!({"response": {"count": 50, "items": [note_track]}}).to_string()}}),
    })
    .unwrap();
    assert_eq!(p2_cache["$call"]["state"]["op"], "pl_meta_cache_read");
    let p2_reply = handle(Request {
        method: "resume".into(),
        params: json!({"state": p2_cache["$call"]["state"], "result": {"value": null}}),
    })
    .unwrap();
    assert_eq!(p2_reply["$call"]["state"]["op"], "pl_meta");
}

#[test]
fn resolve_uses_an_allowed_direct_mp3_before_a_guess_or_an_unlisted_host() {
    let primary = "https://psv4.vkuseraudio.ru/primary.mp3";
    let backup = "https://cs1-7v4.vkuseraudio.net/backup.mp3?item=2";
    let mut track = json!({
        "url": primary,
        "audio_streams": [
            {"type": "mp3", "url": "https://outside.example/other.mp3"},
            {"type": "mp3", "url": backup}
        ]
    });
    assert_eq!(resolve_audio_url(&track).unwrap().0, primary);
    for url in [
        "https://outside.example/primary.mp3",
        "https://psv4.vkuseraudio.ru:81/a.mp3",
        "https://psv4.vkuseraudio.ru/v1/test/index.m3u8",
        "https://psv4.vkuseraudio.ru/invalid track.mp3",
    ] {
        track["url"] = json!(url);
        assert_eq!(resolve_audio_url(&track).unwrap().0, backup, "{url}");
    }
    track["url"] = json!("https://outside.example/primary.mp3");
    track["audio_streams"] = json!([]);
    let state = json!({"op":"resolve_done","caps":{},"sequential":true,"tid_label":"1:1"});
    let reply = json!({"response":[track]}).to_string();
    let diag_call = resume_resolve(
        &state,
        &json!({"result":{"status":200,"text":reply}}),
        Lang::En,
    )
    .unwrap();
    assert_eq!(diag_call["$call"]["method"], "storage.set");
    assert_eq!(diag_call["$call"]["params"]["key"], RESOLVE_DIAG_KEY);
    assert!(
        handle(Request {
            method: "resume".into(),
            params: json!({"state": diag_call["$call"]["state"], "result": null}),
        })
        .is_err()
    );
}

#[test]
fn nested_album_photos_fill_missing_art_without_replacing_a_real_track_cover() {
    let allow = HostAllowlist::global();
    let cover = "https://sun9-51.userapi.com/record.jpg";
    for album in [
        json!({"photo":{"photo_300":cover}}),
        json!({"thumb":[{"width":600,"url":cover}]}),
        json!({"thumbs":[{"photo_300":"https://outside.example/other.jpg"},{"photo_300":cover}]}),
    ] {
        let mut row = json!({
            "thumb":{"width":375,"height":375,"main_color":"#abcdef","photo_300":"https://sun9-51.userapi.com/note.jpg"},
            "album":album
        });
        assert_eq!(extract_artwork(&row, allow).as_deref(), Some(cover));
        let own = "https://sun9-51.userapi.com/track.jpg";
        row["photo"] = json!({"photo_300":own});
        assert_eq!(extract_artwork(&row, allow).as_deref(), Some(own));
    }
}

#[test]
fn metadata_accepts_both_get_by_id_shapes_and_preserves_input_order_and_holes() {
    let state = json!({"ids":["track:42:2","track:42:9","track:42:1","track:42:2"],"caps":{"stream_details":true}});
    let rows = json!([
        {"owner_id":42,"id":1,"title":"First","duration":12},
        {"owner_id":42,"id":2,"title":"Second","duration":23}
    ]);
    for response in [rows.clone(), json!({"items":rows})] {
        let result = json!({"status":200,"text":json!({"response":response}).to_string()});
        let items = resume_metadata(&state, &json!({"result":result}), Lang::En).unwrap();
        assert_eq!(items[0]["stream"]["title"], "Second");
        assert!(items[1].is_null());
        assert_eq!(items[2]["stream"]["title"], "First");
        assert_eq!(items[0], items[3]);
    }
}

#[test]
fn radio_resolution_keeps_the_mode_already_in_the_queue() {
    for (id, sequential) in [("track:42:1.s", true), ("track:42:1.r", false)] {
        let mode = if sequential { PlaybackMode::Seekable } else { PlaybackMode::Sequential };
        let call = start_resolve(&json!({"id":id}), mode, json!([])).unwrap();
        let after = handle(Request {
            method: "resume".into(),
            params: json!({"state": call["$call"]["state"], "result": null}),
        })
        .unwrap();
        let state = &after["$call"]["state"];
        let row = json!({"id":1,"owner_id":42,"title":"First","duration":13,"url":"https://psv4.vkuseraudio.ru/a.mp3"});
        let result = json!({"status":200,"text":json!({"response":[row]}).to_string()});
        let playback = resume_resolve(state, &json!({"result":result}), Lang::En).unwrap();
        if sequential {
            assert_eq!(playback["stream"]["sequential"], true);
        } else {
            assert_eq!(playback["$call"]["method"], "http.probe_audio");
        }
    }
}

#[test]
fn playlist_context_keeps_the_recording_album_for_queue_restores_and_supports_track_columns() {
    let caps = Caps::from_params(&json!({
        "queue_metadata":true, "item_actions":true, "stream_details":true, "release_metadata":true, "track_columns":true
    }));
    let track = json!({
        "owner_id":42, "id":12, "title":"First", "duration":90, "is_licensed":true,
        "album":{"id":1, "owner_id":42, "title":"Record"}
    });
    let playlist = AlbumOverride {
        id: "playlist:42:2",
        title: "Mixed list",
        artwork: Some("https://sun9-51.userapi.com/mix.jpg"),
        year: Some(2026),
        artist: None,
        is_album: false,
    };
    let row = track_item(&track, caps, HostAllowlist::global(), None, None, Some(playlist), true).unwrap();
    assert_eq!(row["album_id"], "album:42:1");
    assert_eq!(row["queue_metadata"]["album_id"], row["album_id"]);
    assert_eq!(row["queue_metadata"]["album"], "Record");
    assert!(row["queue_metadata"]["year"].is_null());
    assert_eq!(row["artwork"], playlist.artwork.unwrap());
    let release = AlbumOverride {
        id: "album:42:2",
        title: "Deluxe",
        is_album: true,
        ..playlist
    };
    let row = track_item(&track, caps, HostAllowlist::global(), None, None, Some(release), true).unwrap();
    assert_eq!(row["album_id"], "album:42:2");
    assert_eq!(row["queue_metadata"]["album_id"], row["album_id"]);
    assert_eq!(row["queue_metadata"]["album"], "Deluxe");
    assert_eq!(row["queue_metadata"]["year"], 2026);

    let pl_state = json!({
        "uid": 42, "page": 0, "pl_id": "playlist:42:2", "is_album": false,
        "caps": {"locale": "ru", "track_columns": true}, "sequential": true, "grid_tracks": "columns"
    });
    let pl_reply = format_playlist_reply(&pl_state, &json!({"count": 1, "items": [track]}), None);
    assert_eq!(pl_reply["track_columns"], true);

    let alb_state = json!({
        "uid": 42, "page": 0, "pl_id": "album:42:2", "is_album": true,
        "caps": {"locale": "ru", "track_columns": true}, "sequential": true, "grid_tracks": "columns"
    });
    let alb_reply = format_playlist_reply(&alb_state, &json!({"count": 1, "items": [track]}), None);
    assert!(alb_reply.get("track_columns").is_none());

    let old_host_state = json!({
        "uid": 42, "page": 0, "pl_id": "playlist:42:2", "is_album": false,
        "caps": {"locale": "ru"}, "sequential": true, "grid_tracks": "columns"
    });
    let old_reply = format_playlist_reply(&old_host_state, &json!({"count": 1, "items": [track]}), None);
    assert!(old_reply.get("track_columns").is_none());
}

#[test]
fn radio_skips_restricted_prefers_playable_and_tags_mode() {
    let allow = HostAllowlist::global();
    let caps = Caps::from_params(&json!({"locale": "ru"}));
    let rows = vec![
        json!({"owner_id": 1, "id": 1, "title": "Restricted", "duration": 120, "content_restricted": 1, "is_licensed": true}),
        json!({"owner_id": 1, "id": 2, "title": "NoUrl", "duration": 120, "url": ""}),
        json!({"owner_id": 1, "id": 3, "title": "Playable", "duration": 180, "is_licensed": true}),
    ];
    let (items, consumed) = collect_radio_items(&rows, caps, allow, false, 1, true);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], "track:1:3.r");
    assert_eq!(consumed, 3);
    // honeyamp radio_reply rejects pages with more than 20 items.
    let many: Vec<Value> = (1..=25)
        .map(|i| json!({"owner_id": 1, "id": i, "title": format!("T{i}"), "duration": 120, "is_licensed": true}))
        .collect();
    let (capped, capped_consumed) = collect_radio_items(&many, caps, allow, false, RADIO_MAX_EMIT, true);
    assert_eq!(capped.len(), 20);
    assert_eq!(capped_consumed, 20);
    assert_eq!(
        VkTrackId::parse_item_id_with_mode("track:1:3.r"),
        Some((VkTrackId { owner_id: 1, id: 3, access_key: None }, Some(false)))
    );
    assert_eq!(VkTrackId::parse_item_id("track:1:3.s").unwrap().to_vk_param(), "1_3");

    let own_pl = playlist_item(&json!({"owner_id": 1, "id": 2, "title": "My", "count": 3}), Caps::from_params(&json!({"locale": "ru", "item_actions": true})), allow, Some(false), Some(1)).unwrap();
    assert!(own_pl.get("liked").is_none());
    assert_eq!(own_pl["actions"], json!([]));
    assert_eq!(
        parse_link_or_id("https://vk.ru/music/album/-2000123_987_xyz"),
        Some(LinkTarget::Playlist(VkPlaylistId { owner_id: -2000123, id: 987, access_key: Some("xyz".into()), is_album: true }))
    );
    assert_eq!(
        normalize_audio_url("https://cs1-41v4.vkuseraudio.net/p1/audios/abcdef/index.m3u8?extra=xyz"),
        Some(("https://cs1-41v4.vkuseraudio.net/p1/audios/abcdef.mp3?extra=xyz".into(), "mp3"))
    );
    assert_eq!(resolve_audio_url(&json!({"url": "", "audio_streams": [{"type": "aac", "url": "https://vd1.okcdn.ru/x.m4a"}]})), None);
    assert_eq!(artist_names(&json!({"main_artists": [{"name": "Porter Robinson"}], "featured_artists": [{"name": "Amy Millan"}]})), "Porter Robinson, Amy Millan");
}

#[test]
fn auto_mode_uses_range_for_cs_nodes_and_sequential_for_psv4() {
    let allow = HostAllowlist::global();
    let caps = Caps::from_params(&json!({"locale": "ru", "queue_metadata": true, "stream_details": true}));
    let cs_track = json!({
        "owner_id": -173135991, "id": 456240538, "title": "BONNIE", "artist": "Vylet", "duration": 262,
        "url": "https://cs9-4v4.vkuseraudio.ru/s/v1/acmp/sample.mp3"
    });
    let psv4_track = json!({
        "owner_id": -173135991, "id": 456240540, "title": "BIND", "artist": "Vylet", "duration": 185,
        "url": "https://psv4.vkuseraudio.ru/s/v1/amp2/sample.mp3",
        "audio_streams": [{"type": "aac", "url": "https://vd479.okcdn.ru/x.m4a"}]
    });
    assert!(mapping::is_likely_seekable_track(&cs_track));
    assert!(!mapping::is_likely_seekable_track(&psv4_track));

    let cs_item = track_item_mode(&cs_track, caps, allow, None, None, None, PlaybackMode::Auto).unwrap();
    assert_eq!(cs_item["id"], "track:-173135991:456240538.r");
    assert!(cs_item["queue_metadata"].get("sequential").is_none());

    let psv4_item = track_item_mode(&psv4_track, caps, allow, None, None, None, PlaybackMode::Auto).unwrap();
    assert_eq!(psv4_item["id"], "track:-173135991:456240540.s");
    assert_eq!(psv4_item["queue_metadata"]["sequential"], true);

    // `resume_resolve` honors `.s` / `.r` suffix from Auto mode.
    let resolve_s = handle(Request {
        method: "resume".into(),
        params: json!({
            "state": {
                "op": "resolve_done", "caps": {"locale": "ru"}, "sequential": "auto",
                "forced_seq": true, "tid_label": "-173135991:456240540", "cookie_keys": ["remixsid"]
            },
            "result": {"status": 200, "text": json!({"response": [cs_track]}).to_string()}
        }),
    })
    .unwrap();
    assert_eq!(resolve_s["stream"]["sequential"], true);

    let resolve_r = handle(Request {
        method: "resume".into(),
        params: json!({
            "state": {
                "op": "resolve_done", "caps": {"locale": "ru"}, "sequential": "auto",
                "forced_seq": false, "tid_label": "-173135991:456240538", "cookie_keys": ["remixsid"]
            },
            "result": {"status": 200, "text": json!({"response": [cs_track]}).to_string()}
        }),
    })
    .unwrap();
    assert_eq!(resolve_r["$call"]["method"], "http.probe_audio");

    // Radio in Auto mode tags each track individually.
    let (radio_items, _) = collect_radio_items_mode(&[cs_track, psv4_track], caps, allow, PlaybackMode::Auto, 20, true);
    assert_eq!(radio_items[0]["id"], "track:-173135991:456240538.r");
    assert!(radio_items[0]["stream"].get("sequential").is_none());
    assert_eq!(radio_items[1]["id"], "track:-173135991:456240540.s");
    assert_eq!(radio_items[1]["stream"]["sequential"], true);
}

#[test]
fn algorithmic_playlists_accept_negative_ids_and_block_manual_delete() {
    let parsed = VkPlaylistId::parse_item_id("playlist:334765553:-21:abc123def456").unwrap();
    assert_eq!(parsed.owner_id, 334765553);
    assert_eq!(parsed.id, -21);
    assert!(!parsed.is_album);
    assert_eq!(parsed.to_item_id(), "playlist:334765553:-21:abc123def456");

    assert_eq!(
        parse_link_or_id("https://vk.ru/audios334765553?z=audio_playlist334765553_-21_abc123"),
        Some(LinkTarget::Playlist(VkPlaylistId {
            owner_id: 334765553,
            id: -21,
            access_key: Some("abc123".into()),
            is_album: false
        }))
    );

    let caps = Caps::from_params(&json!({"locale": "ru", "links": true, "item_actions": true}));
    let generated = playlist_item(
        &json!({
            "owner_id": 334765553,
            "id": -21,
            "access_key": "abc123",
            "type": "generated",
            "title": "Для вас",
            "count": 100,
            "photo": {"width": 300, "height": 300, "photo_300": "https://sun9-51.vkuserphoto.ru/algo.jpg"}
        }),
        caps,
        HostAllowlist::global(),
        None,
        Some(334765553),
    )
    .unwrap();
    assert_eq!(generated["id"], "playlist:334765553:-21:abc123");
    assert_eq!(generated["kind"], "playlist");
    assert_eq!(generated["actions"], json!([]));
    assert!(generated.get("liked").is_none());

    // Manual like/delete must reject generated negative playlist IDs.
    let err = handle(Request {
        method: "resume".into(),
        params: json!({
            "state": {
                "op": "like_pl_uid", "lang": "ru", "add": false,
                "owner_id": 111, "playlist_id": -21, "cookie_keys": ["remixsid"]
            },
            "result": {"value": 334765553}
        }),
    })
    .unwrap_err();
    assert!(err.contains("алгоритмический"));

    // Playlist reply without metadata still gets a fallback heading + in-page back link.
    let pl_state = json!({
        "uid": 334765553, "page": 0, "pl_id": "playlist:334765553:-21:abc",
        "is_album": false, "caps": {"locale": "ru", "links": true}, "sequential": true
    });
    let reply = format_playlist_reply(&pl_state, &json!({"count": 0, "items": []}), None);
    assert_eq!(reply["heading"]["title"], "Плейлист");
    assert!(reply.get("links").is_none());
    honeyamp_plugins::source::Request::Detail { id: "playlist:334765553:-21:abc".into(), cursor: None }
        .reply(reply)
        .expect("fallback playlist page must pass honeyamp schema validation");
}

#[test]
fn catalog_parser_handles_headers_friends_mixes_and_schema_limits() {
    let caps = Caps::from_params(&json!({"locale": "ru", "links": true, "item_actions": true, "queue_metadata": true, "stream_details": true}));
    let resp = json!({
        "catalog": {
            "default_section": "general",
            "sections": [{
                "id": "general",
                "blocks": [
                    {"id": "h0", "data_type": "none", "layout": {"name": "header", "title": "Собрано алгоритмами"}},
                    {"id": "b_algo", "data_type": "music_playlists", "playlists_ids": ["334765553_-21"]},
                    {"id": "h1", "data_type": "none", "layout": {"name": "header", "title": "ТОЛЬКО В VK МУЗЫКЕ"}},
                    {"id": "h2", "data_type": "none", "layout": {"name": "header", "title": "Слушайте друг друга"}},
                    {"id": "b_friends", "data_type": "music_recommended_playlists", "recommended_playlists": [
                        {"owner_id": 77, "percentage": 97, "audios": ["77_100"]}
                    ]},
                    {"id": "h3", "data_type": "none", "layout": {"name": "header", "title": "Похоже на papaoutai"}},
                    {"id": "b_sim", "data_type": "music_audios", "audios_ids": ["77_100"]},
                    {"id": "h4", "data_type": "none", "layout": {"name": "header", "title": "Миксы"}},
                    {"id": "b_mix", "data_type": "audio_stream_mixes", "mix_ids": ["mix_rock"]},
                    {"id": "b_radio", "data_type": "radiostations", "radio_stations_ids": ["1"]}
                ]
            }]
        },
        "playlists": [
            {"owner_id": 334765553, "id": -21, "access_key": "k1", "type": "generated", "title": "Для вас", "count": 100}
        ],
        "audios": [
            {"owner_id": 77, "id": 100, "title": "Collide", "artist": "Justine Skye", "duration": 260, "is_licensed": true}
        ],
        "profiles": [
            {"id": 77, "first_name": "Анастасия", "last_name": "Плотникова"}
        ],
        "audio_stream_mixes": [
            {"id": "mix_rock", "title": "Рок", "subtitle": "Микс по жанру"}
        ]
    });

    let (sections, summary) = parse_catalog_sections(&resp, false, caps, HostAllowlist::global(), 334765553, None, PlaybackMode::Sequential);
    assert_eq!(sections.len(), 4);
    assert!(summary.has_algo && summary.has_friends && summary.has_similar);
    assert_eq!(sections[0].title, "Собрано алгоритмами");
    assert_eq!(sections[0].items[0]["id"], "playlist:334765553:-21:k1");
    assert_eq!(sections[1].title, "Слушайте друг друга");
    assert!(sections[1].items[0]["subtitle"].as_str().unwrap().contains("97%"));
    assert_eq!(sections[2].title, "Похоже на papaoutai");
    assert_eq!(sections[3].items[0]["kind"], "station");
    assert_eq!(sections[3].items[0]["radio_cursor"], "start:mix:mix_rock");

    let page = assemble_page(sections, caps, MAX_PAGE_SECTIONS, MAX_PAGE_ITEMS);
    honeyamp_plugins::source::Request::Browse { tab: "home".into(), cursor: None }
        .reply(page)
        .expect("catalog home page must pass honeyamp schema validation");
}

#[test]
fn explore_and_home_fallbacks_are_grouped_and_schema_valid() {
    let caps = Caps::from_params(&json!({"locale": "ru", "links": true, "item_actions": true, "queue_metadata": true}));
    let allow = HostAllowlist::global();
    let sample_tracks: Vec<Value> = (1..=14)
        .filter_map(|i| {
            track_item_mode(
                &json!({"owner_id": 1, "id": i, "title": format!("Song {i}"), "artist": "Art", "duration": 180, "is_licensed": true}),
                caps,
                allow,
                None,
                None,
                None,
                PlaybackMode::Sequential,
            )
        })
        .collect();

    let explore = build_explore_fallback(caps, sample_tracks.clone());
    assert!(explore["sections"].as_array().unwrap().len() >= 4);
    honeyamp_plugins::source::Request::Browse { tab: "explore".into(), cursor: None }
        .reply(explore)
        .expect("explore fallback must pass honeyamp schema validation");

    let home = build_home_fallback_page(
        caps,
        vec![json!({"id": "playlist:1:2", "kind": "playlist", "title": "My List", "open": true})],
        Vec::new(),
        sample_tracks[..4].to_vec(),
        sample_tracks[4..8].to_vec(),
        Some("Похоже на Song 1".into()),
        Some("similar:1_1".into()),
    );
    assert!(home["sections"].as_array().unwrap().len() >= 5);
    assert_eq!(home["items"][0]["id"], "vk-recom");
    let mood_sec_idx = home["sections"].as_array().unwrap().iter().position(|s| s["title"] == "Настроения и занятия").unwrap();
    assert_eq!(home["sections"][mood_sec_idx]["layout"], "grid");
    let mood_start = home["sections"][mood_sec_idx]["start"].as_u64().unwrap() as usize;
    assert_eq!(home["items"][mood_start]["kind"], "playlist");
    assert_eq!(home["items"][mood_start]["open"], true);
    assert_eq!(home["items"][mood_start]["actions"], json!([]));
    assert!(home["items"][mood_start]["artwork"].as_str().unwrap().starts_with("https://raw.githubusercontent.com/dejid9/honeyamp-vk-music/feat/wasm/assets/covers/"));
    honeyamp_plugins::source::Request::Browse { tab: "home".into(), cursor: None }
        .reply(home)
        .expect("home fallback must pass honeyamp schema validation");

    // Genres, moods, and find detail pages all return headings + back links and no categories.
    let genres = start_detail("list:genres", 334765553, 0, caps, PlaybackMode::Sequential, TrackLayout::Rows, Value::Null, json!([])).unwrap();
    assert_eq!(genres["heading"]["title"], "Жанры");
    assert_eq!(genres["layout"], "rows");
    assert!(genres.get("links").is_none());
    honeyamp_plugins::source::Request::Detail { id: "list:genres".into(), cursor: None }
        .reply(genres)
        .expect("genres detail page must pass schema validation");

    let genre_open = start_detail("genre:1", 334765553, 0, caps, PlaybackMode::Sequential, TrackLayout::Rows, Value::Null, json!([])).unwrap();
    assert!(genre_open["$call"]["params"]["path"].as_str().unwrap().contains("audio.searchPlaylists"));
    assert_eq!(genre_open["$call"]["params"]["form"]["q"], "Рок");
    assert_eq!(genre_open["$call"]["state"]["detail_heading"], "Рок");

    let moods = start_detail("list:moods", 334765553, 0, caps, PlaybackMode::Sequential, TrackLayout::Rows, Value::Null, json!([])).unwrap();
    assert_eq!(moods["heading"]["title"], "Настроения и занятия");
    assert_eq!(moods["layout"], "rows");
    assert_eq!(moods["items"][0]["kind"], "station");
    assert!(moods.get("links").is_none());
    honeyamp_plugins::source::Request::Detail { id: "list:moods".into(), cursor: None }
        .reply(moods)
        .expect("moods detail page must pass schema validation");

    let mood_open = start_detail("mood:vibe-happy", 334765553, 0, caps, PlaybackMode::Sequential, TrackLayout::Rows, Value::Null, json!([])).unwrap();
    assert!(mood_open["$call"]["params"]["path"].as_str().unwrap().contains("audio.getStreamMixAudios"));
    let mood_page = resume_mood_tracks(
        &mood_open["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"response": [{"owner_id": 1, "id": 5, "title": "Sunny", "duration": 180, "is_licensed": true}]}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert_eq!(mood_page["heading"]["title"], "Радостно");
    assert_eq!(mood_page["items"][0]["id"], "track:1:5");
    honeyamp_plugins::source::Request::Detail { id: "mood:vibe-happy".into(), cursor: None }
        .reply(mood_page)
        .expect("mood tracks detail page must pass schema validation");

    let find_call = start_detail("find:track:hello", 334765553, 0, caps, PlaybackMode::Sequential, TrackLayout::Rows, Value::Null, json!([])).unwrap();
    let find_page = resume_search_kind(
        &find_call["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"response": {"count": 1, "items": [{"owner_id": 1, "id": 9, "title": "Hello", "duration": 120, "is_licensed": true}]}}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert_eq!(find_page["heading"]["title"], "Треки: hello");
    assert!(find_page.get("categories").is_none());
    honeyamp_plugins::source::Request::Detail { id: "find:track:hello".into(), cursor: None }
        .reply(find_page)
        .expect("find detail page must pass schema validation");
}

#[test]
fn mood_mix_calls_stream_mix_audios_and_falls_back_cleanly() {
    let call = start_radio(&json!({"cursor": "start:mix:vibe-happy", "locale": "ru"}), PlaybackMode::Sequential, json!(["remixsid"])).unwrap();
    assert!(call["$call"]["params"]["path"].as_str().unwrap().contains("audio.getStreamMixAudios"));
    assert_eq!(call["$call"]["params"]["form"]["mix_id"], "general");
    assert_eq!(call["$call"]["params"]["form"]["options"], r#"{"vibes":["happy"]}"#);

    let fallback = resume_radio_mix(
        &call["$call"]["state"],
        &json!({"result": {"status": 200, "text": r#"{"error":{"error_code":100}}"#}}),
        Lang::Ru,
    )
    .unwrap();
    assert!(fallback["$call"]["params"]["path"].as_str().unwrap().contains("audio.getRecommendations"));
    assert_eq!(fallback["$call"]["state"]["mix_diag"], "mix=err:not_found");

    let saved = resume_radio_mix_fallback(
        &fallback["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"response": {"items": [{"owner_id": 1, "id": 3, "title": "Joy", "duration": 180, "is_licensed": true}]}}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert_eq!(saved["$call"]["method"], "storage.set");
    assert_eq!(saved["$call"]["params"]["key"], CATALOG_DIAG_KEY);
    let reply = handle(Request {
        method: "resume".into(),
        params: json!({"state": saved["$call"]["state"], "result": null}),
    })
    .unwrap();
    assert_eq!(reply["items"][0]["id"], "track:1:3");
}

#[test]
fn catalog_home_response_too_large_triggers_fallback_and_saves_diag() {
    let call = start_browse("home", 334765553, 0, Caps::from_params(&json!({"locale": "ru", "links": true})), PlaybackMode::Sequential, TrackLayout::Rows, Value::Null, json!(["remixsid"])).unwrap();
    assert!(call["$call"]["params"]["path"].as_str().unwrap().contains("catalog.getAudio"));
    let diag_step = resume_home_catalog(
        &call["$call"]["state"],
        &json!({"error": {"code": "response_too_large"}}),
        Lang::Ru,
    )
    .unwrap();
    assert_eq!(diag_step["$call"]["method"], "storage.set");
    assert_eq!(diag_step["$call"]["params"]["value"], "home=err:response_too_large");
    let fb = handle(Request {
        method: "resume".into(),
        params: json!({"state": diag_step["$call"]["state"], "result": null}),
    })
    .unwrap();
    assert!(fb["$call"]["params"]["path"].as_str().unwrap().contains("audio.getPlaylists"));

    // Safe `host_error` classification keeps static reason without leaking raw messages.
    let host_err = VkError::from_host_error(&json!({"code": "host_error", "message": "failed to read HTTPS response"}));
    assert_eq!(host_err, VkError::NetworkCode("host_error:read_fail".into()));
    let https_err = VkError::from_host_error(&json!({"code": "host_error", "message": "HTTPS request failed"}));
    assert_eq!(https_err, VkError::NetworkCode("host_error:https_fail".into()));
    let denied_err = VkError::from_host_error(&json!({"code": "host_error", "message": "network access denied"}));
    assert_eq!(denied_err, VkError::NetworkCode("host_error:timeout_or_denied".into()));
    let unknown_err = VkError::from_host_error(&json!({"code": "host_error", "message": "secret_value_should_not_leak"}));
    assert_eq!(unknown_err, VkError::NetworkCode("host_error".into()));
}

#[test]
fn catalog_home_fetches_my_playlists_when_absent_and_places_them_first() {
    let caps = Caps::from_params(&json!({"locale": "ru", "links": true}));
    let call = start_browse("home", 334765553, 0, caps, PlaybackMode::Sequential, TrackLayout::Rows, Value::Null, json!(["remixsid"])).unwrap();
    let cat_resp = json!({
        "catalog": {
            "default_section": "general",
            "sections": [{
                "id": "general",
                "blocks": [
                    {"id": "h0", "data_type": "none", "layout": {"name": "header", "title": "Собрано алгоритмами"}},
                    {"id": "b0", "data_type": "music_playlists", "playlists_ids": ["334765553_-21"]},
                    {"id": "h1", "data_type": "none", "layout": {"name": "header", "title": "Собрано редакцией"}},
                    {"id": "b1", "data_type": "music_playlists", "playlists_ids": ["-1_5"]}
                ]
            }]
        },
        "playlists": [
            {"owner_id": 334765553, "id": -21, "access_key": "k1", "type": "generated", "title": "Для вас", "count": 100},
            {"owner_id": -1, "id": 5, "title": "Хиты", "count": 30}
        ]
    });
    let fetch_pl = resume_home_catalog(
        &call["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"response": cat_resp}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert!(fetch_pl["$call"]["params"]["path"].as_str().unwrap().contains("audio.getPlaylists"));

    let save_diag = resume_home_catalog_playlists(
        &fetch_pl["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"response": {"count": 1, "items": [{"owner_id": 334765553, "id": 99, "title": "Мой лист", "count": 12}]}}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    let page = handle(Request {
        method: "resume".into(),
        params: json!({"state": save_diag["$call"]["state"], "result": null}),
    })
    .unwrap();
    assert_eq!(page["sections"][0]["title"], "VK Микс");
    assert_eq!(page["sections"][1]["title"], "Мои плейлисты");
    assert_eq!(page["sections"][2]["title"], "Собрано алгоритмами");
    honeyamp_plugins::source::Request::Browse { tab: "home".into(), cursor: None }
        .reply(page)
        .expect("home catalog page with injected My playlists must pass schema validation");
}

#[test]
fn explore_discovers_section_id_without_url_param_and_calls_get_section() {
    let caps = Caps::from_params(&json!({"locale": "ru", "links": true}));
    let step1 = start_browse("explore", 334765553, 0, caps, PlaybackMode::Sequential, TrackLayout::Rows, Value::Null, json!(["remixsid"])).unwrap();
    assert_eq!(step1["$call"]["method"], "storage.get");
    assert_eq!(step1["$call"]["params"]["key"], EXPLORE_SEC_CACHE_KEY);

    let step2 = handle(Request {
        method: "resume".into(),
        params: json!({"state": step1["$call"]["state"], "result": null}),
    })
    .unwrap();
    assert!(step2["$call"]["params"]["path"].as_str().unwrap().contains("catalog.getAudio"));
    assert!(step2["$call"]["params"]["form"].get("url").is_none());

    let cat = json!({
        "catalog": {
            "sections": [
                {"id": "sec_gen", "title": "Главная", "url": "https://vk.ru/audios334765553?section=general"},
                {"id": "sec_exp", "title": "Обзор", "url": "https://vk.ru/audios334765553?section=explore"}
            ]
        }
    });
    let step3 = resume_explore_sec_discover(
        &step2["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"response": cat}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert!(step3["$call"]["params"]["path"].as_str().unwrap().contains("catalog.getSection"));
    assert_eq!(step3["$call"]["params"]["form"]["section_id"], "sec_exp");
    assert_eq!(step3["$call"]["state"]["discovered_explore_sec"], "sec_exp");
}

#[test]
fn pl_meta_cache_skips_extra_http_call_on_page_2_and_strips_access_key() {
    let raw_meta = json!({
        "owner_id": 100,
        "id": 200,
        "access_key": "SECRET_KEY_NEVER_STORE",
        "title": "Big Playlist",
        "year": 2025,
        "main_artists": [{"name": "Test Artist"}],
        "photo": {"photo_300": "https://sun9-51.vkuserphoto.ru/cover.jpg"}
    });
    let sanitized = sanitize_pl_meta_for_cache(&raw_meta, 334765553, false, HostAllowlist::global()).unwrap();
    assert!(!sanitized.to_string().contains("SECRET_KEY_NEVER_STORE"));
    assert_eq!(sanitized["title"], "Big Playlist");
    assert_eq!(sanitized["artist"], "Test Artist");
    assert_eq!(sanitized["year"], 2025);

    // Cache cap enforces PL_META_CACHE_MAX.
    let mut cache = Value::Null;
    for i in 0..(PL_META_CACHE_MAX + 5) {
        cache = pl_meta_cache_upsert(&cache, &format!("1:{i}"), json!({"title": format!("P{i}")}));
    }
    assert_eq!(cache.as_array().unwrap().len(), PL_META_CACHE_MAX);
    assert!(pl_meta_cache_lookup(&cache, "1:0").is_none());
    assert!(pl_meta_cache_lookup(&cache, &format!("1:{}", PL_META_CACHE_MAX + 4)).is_some());

    // Page 0 of a paginated playlist reads pl_meta_cache to save metadata (no secret).
    let st0 = json!({
        "uid": 100, "page": 0, "pl_id": "pl:100:200", "owner_id": 100, "playlist_id": 200,
        "is_album": false, "caps": {"locale": "ru", "links": true}, "sequential": true,
        "tracks_resp": {"count": 100, "items": [{"owner_id": 100, "id": 1, "title": "T1", "duration": 120}]},
        "cookie_keys": ["remixsid"]
    });
    let save_read = resume_pl_meta(
        &st0,
        &json!({"result": {"status": 200, "text": json!({"response": raw_meta}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert_eq!(save_read["$call"]["method"], "storage.get");
    assert_eq!(save_read["$call"]["params"]["key"], PL_META_CACHE_KEY);
    assert!(!save_read["$call"]["state"]["entry"].to_string().contains("SECRET_KEY_NEVER_STORE"));

    let save_write = resume_pl_meta_save_read(&save_read["$call"]["state"], &json!({"result": {"value": null}}), Lang::Ru).unwrap();
    assert_eq!(save_write["$call"]["method"], "storage.set");
    let saved_cache = save_write["$call"]["params"]["value"].clone();

    // Page 1 checks cache first, hits, and returns tracks WITHOUT calling audio.getPlaylistById.
    let st1 = json!({
        "uid": 100, "page": 1, "pl_id": "pl:100:200", "owner_id": 100, "playlist_id": 200,
        "is_album": false, "caps": {"locale": "ru", "links": true}, "sequential": true,
        "cookie_keys": ["remixsid"]
    });
    let read_call = resume_pl_tracks(
        &st1,
        &json!({"result": {"status": 200, "text": json!({"response": {"count": 100, "items": [{"owner_id": 100, "id": 2, "title": "T2", "duration": 150}]}}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert_eq!(read_call["$call"]["method"], "storage.get");
    assert_eq!(read_call["$call"]["params"]["key"], PL_META_CACHE_KEY);

    let hit_reply = resume_pl_meta_cache_read(&read_call["$call"]["state"], &json!({"result": {"value": saved_cache}}), Lang::Ru).unwrap();
    assert!(hit_reply.get("$call").is_none(), "cache hit on page 2 must skip audio.getPlaylistById");
    assert_eq!(hit_reply["items"][0]["artwork"], "https://sun9-51.vkuserphoto.ru/cover.jpg");

    // Cache miss cleanly falls back to audio.getPlaylistById.
    let miss_call = resume_pl_meta_cache_read(&read_call["$call"]["state"], &json!({"result": {"value": null}}), Lang::Ru).unwrap();
    assert!(miss_call["$call"]["params"]["path"].as_str().unwrap().contains("audio.getPlaylistById"));
}

#[test]
fn my_tracks_cold_fetch_uses_execute_projection_with_100_track_fallback() {
    let st = json!({
        "source_op": "search",
        "params": {"query": "test"},
        "uid": 334765553,
        "cookie_keys": ["remixsid"],
        "lang": "ru"
    });
    let req = after_my_tracks_cache(&st, &json!({"result": {"value": null}}), Lang::Ru).unwrap();
    assert!(req["$call"]["params"]["path"].as_str().unwrap().contains("/method/execute?"));
    assert_eq!(req["$call"]["state"]["op"], "after_my_tracks_exec");
    let code = req["$call"]["params"]["form"]["code"].as_str().unwrap();
    assert!(code.contains("x@.owner_id") && !code.contains("x@.subtitle"), "must avoid misaligned optional field projection");

    // Compact execute response caches both keys and fingerprints.
    let exec_resp = json!({
        "c": 1,
        "o": [334765553],
        "i": [777],
        "a": ["Vylet"],
        "t": ["BONNIE"],
        "d": [262]
    });
    let saved = after_my_tracks_exec(
        &req["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"response": exec_resp}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert_eq!(saved["$call"]["method"], "storage.set");
    assert_eq!(saved["$call"]["params"]["key"], MY_TRACKS_CACHE_KEY);
    let lib = MyLibrary::from_cache_value(&saved["$call"]["params"]["value"]).unwrap();
    assert!(lib.contains_track(&json!({"owner_id": -173135991, "id": 999, "artist": "Vylet", "title": "BONNIE", "duration": 262})));

    // Execute failure falls back cleanly to single 100-track audio.get call.
    let fb = after_my_tracks_exec(
        &req["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"error": {"error_code": 15}}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert!(fb["$call"]["params"]["path"].as_str().unwrap().contains("audio.get"));
    assert_eq!(fb["$call"]["params"]["form"]["count"], "100");
    assert_eq!(fb["$call"]["state"]["max_pages"], 1);
}

#[test]
fn search_exec_merges_search_own_for_accurate_hearts_and_falls_back() {
    let caps = Caps::from_params(&json!({"locale": "ru", "links": true, "item_actions": true, "queue_metadata": true}));
    let req = start_search("BONNIE", 334765553, 0, caps, PlaybackMode::Auto, TrackLayout::Rows, Value::Null, json!(["remixsid"])).unwrap();
    assert!(req["$call"]["params"]["path"].as_str().unwrap().contains("/method/execute?"));
    assert_eq!(req["$call"]["state"]["op"], "mixed_exec_done");

    let catalog_hit = json!({"owner_id": -173135991, "id": 456240539, "artist": "Vylet", "title": "BONNIE", "duration": 262, "is_licensed": true});
    let catalog_miss = json!({"owner_id": -173135991, "id": 456240540, "artist": "Other", "title": "NOT SAVED", "duration": 180, "is_licensed": true});
    let owned_clone = json!({"owner_id": 334765553, "id": 888, "artist": "Vylet", "title": "BONNIE", "duration": 262, "is_licensed": true});
    let bogus_non_owned = json!({"owner_id": 999999, "id": 777, "artist": "Other", "title": "NOT SAVED", "duration": 180, "is_licensed": true});
    let exec_resp = json!({
        "t": {"count": 2, "items": [catalog_hit.clone(), catalog_miss.clone()]},
        "own": {"count": 2, "items": [owned_clone.clone(), bogus_non_owned]},
        "a": {"count": 0, "items": []},
        "r": {"count": 0, "items": []},
        "p": {"count": 0, "items": []}
    });
    let page = resume_mixed_exec(
        &req["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"response": exec_resp}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert_eq!(page["items"][0]["liked"], true, "owned clone via search_own must light up heart on catalog copy");
    assert_eq!(page["items"][1]["liked"], false, "non-owned row in search_own must NOT falsely light up heart");

    // Fallback to sequential mixed_tracks if execute errors.
    let fb = resume_mixed_exec(
        &req["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"error": {"error_code": 15}}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert_eq!(fb["$call"]["state"]["op"], "mixed_tracks");

    // Track category search also batches search_own on page 0.
    let kreq = start_search_kind("track", "BONNIE", 334765553, 0, caps, PlaybackMode::Auto, TrackLayout::Rows, Value::Null, json!(["remixsid"]), false).unwrap();
    assert_eq!(kreq["$call"]["state"]["op"], "search_kind_exec_done");
    let kpage = resume_search_kind_exec(
        &kreq["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"response": {"main": {"count": 2, "items": [catalog_hit, catalog_miss]}, "own": {"count": 1, "items": [owned_clone]}}}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert_eq!(kpage["items"][0]["liked"], true);
    assert_eq!(kpage["items"][1]["liked"], false);

    // Artist page batches info + tracks + albums in one execute call.
    let areq = start_detail("artist:777", 334765553, 0, caps, PlaybackMode::Auto, TrackLayout::Rows, Value::Null, json!(["remixsid"])).unwrap();
    assert_eq!(areq["$call"]["state"]["op"], "artist_exec_done");
    assert!(areq["$call"]["params"]["path"].as_str().unwrap().contains("/method/execute?"));
}

#[test]
fn lazy_cover_lookup_checks_vk_then_itunes_then_deezer_without_leaking_secrets_or_urls() {
    use crate::covers::{
        COVER_CACHE_MAX, cover_cache_lookup, cover_cache_upsert, cover_matches, pick_deezer_cover,
        pick_itunes_cover, pick_vk_album_cover,
    };
    let allow = HostAllowlist::global();
    assert!(cover_matches("Vylet", "BONNIE", "Vylet Pony", "BONNIE (Remaster)"));
    assert!(!cover_matches("Vylet", "BONNIE", "Other Band", "Completely Different"));
    // Strict Picard-inspired scoring rejects stopword/single-token, substring, version, and duration mismatches.
    assert!(!cover_matches("The Weeknd", "Blinding Lights", "The Beatles", "Blinding Lights"));
    assert!(!cover_matches("Lil Nas X", "Industry Baby", "Lil Wayne", "Industry Baby"));
    assert!(!cover_matches("Artist", "Love", "Artist", "Love Story"));
    assert!(!cover_matches("Artist", "Song", "Artist", "Song (Remix)"));
    assert!(!cover_matches("Artist", "Song (Live)", "Artist", "Song"));
    assert!(cover_matches("Artist feat. Guest", "Song (Official Audio)", "Artist", "Song"));
    let strict_q = TrackQuery { artist: "Vylet", title: "BONNIE", album: Some("Cutiemarks"), duration_s: Some(262) };
    assert!(covers::score_track_candidate(&strict_q, "Vylet Pony", "BONNIE", Some("Cutiemarks"), Some(263)).is_some());
    assert!(covers::score_track_candidate(&strict_q, "Vylet Pony", "BONNIE", Some("Cutiemarks"), Some(290)).is_none());

    // Cache enforces max cap and preserves negative hits.
    let mut cache = Value::Null;
    for i in 0..(COVER_CACHE_MAX + 5) {
        cache = cover_cache_upsert(&cache, &format!("1:{i}"), (i % 2 == 0).then_some("https://is1-ssl.mzstatic.com/a.jpg"));
    }
    assert_eq!(cache.as_array().unwrap().len(), COVER_CACHE_MAX);
    assert!(cover_cache_lookup(&cache, "1:0").is_none());
    assert_eq!(cover_cache_lookup(&cache, &format!("1:{}", COVER_CACHE_MAX + 4)), Some(Some("https://is1-ssl.mzstatic.com/a.jpg".into())));

    // Parsers validate host allowlist and upgrade iTunes size to 600x600.
    let vk_alb = json!({"items": [{"title": "BONNIE", "main_artists": [{"name": "Vylet"}], "photo": {"photo_300": "https://sun9-51.vkuserphoto.ru/alb.jpg"}}]});
    let bq = TrackQuery { artist: "Vylet", title: "BONNIE", album: None, duration_s: Some(262) };
    assert_eq!(pick_vk_album_cover(&vk_alb, &bq, allow).as_deref(), Some("https://sun9-51.vkuserphoto.ru/alb.jpg"));
    let itunes = json!({"results": [{"artistName": "Vylet", "trackName": "BONNIE", "trackTimeMillis": 262000, "artworkUrl100": "https://is1-ssl.mzstatic.com/image/thumb/x/100x100bb.jpg"}]});
    assert_eq!(pick_itunes_cover(&itunes, &bq, allow).as_deref(), Some("https://is1-ssl.mzstatic.com/image/thumb/x/600x600bb.jpg"));
    let deezer = json!({"data": [{"artist": {"name": "Vylet"}, "title": "BONNIE", "duration": 262, "album": {"cover_big": "https://cdn-images.dzcdn.net/images/cover/abc/500x500-000000-80-0-0.jpg"}}]});
    assert_eq!(pick_deezer_cover(&deezer, &bq, allow).as_deref(), Some("https://cdn-images.dzcdn.net/images/cover/abc/500x500-000000-80-0-0.jpg"));

    // Full lazy resolve flow: track without VK artwork -> VK miss -> iTunes miss -> Deezer hit -> cache -> audio.getById -> stream with artwork.
    let signed_url = "https://psv4.vkuseraudio.ru/s/v1/amp2/secret.mp3?extra=1";
    let bare_track = json!({"owner_id": -173135991, "id": 55, "artist": "Vylet", "title": "BONNIE", "duration": 262, "url": signed_url});
    let start = start_resolve_with_cover(
        &json!({"id": "track:-173135991:55", "stream_details": true, "buffered_audio": true}),
        PlaybackMode::Auto,
        json!(["remixsid"]),
        CoverLookupMode::VkAndWeb,
    )
    .unwrap();
    assert_eq!(start["$call"]["method"], "storage.get");
    assert_eq!(start["$call"]["params"]["key"], COVER_CACHE_KEY);

    let diag_step = resume_resolve_cover_cache(&start["$call"]["state"], &json!({"result": {"value": null}}), Lang::Ru).unwrap();
    let fetch1 = handle(Request { method: "resume".into(), params: json!({"state": diag_step["$call"]["state"], "result": null}) }).unwrap();
    let vk_search = resume_resolve(
        &fetch1["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"response": [bare_track.clone()]}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert_eq!(vk_search["$call"]["state"]["op"], "resolve_cover_vk");
    assert!(!vk_search["$call"]["state"].to_string().contains(signed_url), "signed audio URL must stay out of state");

    let itunes_req = resume_resolve_cover_vk(
        &vk_search["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"response": {"items": []}}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert_eq!(itunes_req["$call"]["params"]["host"], "itunes.apple.com");
    assert!(itunes_req["$call"]["params"].get("cookies").is_none());

    let deezer_req = resume_resolve_cover_itunes(
        &itunes_req["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"results": []}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert_eq!(deezer_req["$call"]["params"]["host"], "api.deezer.com");
    assert!(deezer_req["$call"]["params"].get("cookies").is_none());

    let save_read = resume_resolve_cover_deezer(
        &deezer_req["$call"]["state"],
        &json!({"result": {"status": 200, "text": deezer.to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    let save_set = resume_resolve_cover_save_read(&save_read["$call"]["state"], &json!({"result": {"value": null}}), Lang::Ru).unwrap();
    assert_eq!(save_set["$call"]["params"]["key"], COVER_CACHE_KEY);
    assert_eq!(save_set["$call"]["params"]["value"][0]["k"], "v2:-173135991:55");
    let refetch = finish_resolve_with_cover(&save_set["$call"]["state"], Lang::Ru).unwrap();
    let final_stream = resume_resolve(
        &refetch["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"response": [bare_track]}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert_eq!(final_stream["stream"]["artwork"], "https://cdn-images.dzcdn.net/images/cover/abc/500x500-000000-80-0-0.jpg");
    assert_eq!(final_stream["stream"]["url"], signed_url);
}

#[test]
fn collection_shelves_and_library_queue_ids_match_yandex_and_honeyamp_cache_rules() {
    let params = json!({
        "locale": "ru",
        "links": true,
        "collection_query": true,
        "collection_tracks": true,
        "roles": true,
        "queue_ids": true,
        "liked_collection": true,
        "buffered_audio": true
    });
    let desc = describe(&params, &json!({"start": "home"}));
    assert_eq!(desc["roles"]["collection_tracks"], "library-tracks");
    assert_eq!(desc["collection_query"], "collection:shelves");
    honeyamp_plugins::source::Request::Describe
        .reply(desc)
        .expect("describe with collection_tracks must pass honeyamp schema validation");

    // Older host without collection_tracks keeps collection:.
    let old_desc = describe(&json!({"locale": "ru", "links": true, "collection_query": true, "roles": true}), &json!({"start": "home"}));
    assert_eq!(old_desc["collection_query"], "collection:");
    assert!(old_desc["roles"].get("collection_tracks").is_none());

    // Albums tagged only by album_type become kind: "album" (Enter plays immediately in popup).
    let alb = playlist_item(
        &json!({"owner_id": -100, "id": 55, "title": "Single 2026", "album_type": "single", "count": 1}),
        Caps::from_params(&params),
        HostAllowlist::global(),
        None,
        Some(334765553),
    )
    .unwrap();
    assert_eq!(alb["kind"], "album");

    // collection:shelves alternates playlists (0, 2, ...) and albums (1, 3, ...).
    let caps = Caps::from_params(&params);
    let step0 = start_collection_shelf(0, true, 334765553, caps, PlaybackMode::Sequential, json!(["remixsid"])).unwrap();
    assert_eq!(step0["$call"]["params"]["form"]["filters"], "owned,followed");
    let full_page: Vec<Value> = (1..=40)
        .map(|i| json!({"owner_id": 334765553, "id": i, "title": format!("PL {i}"), "count": 5}))
        .collect();
    let reply0 = resume_coll_shelf(
        &step0["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"response": {"count": 45, "items": full_page}}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert_eq!(reply0["next_cursor"], "2");
    assert_eq!(reply0["sections"][0]["title"], "Плейлисты");

    // library-tracks page 0 returns queue_ids matching page 0 prefix verbatim + saves my_tracks cache.
    let browse0 = start_browse("library-tracks", 334765553, 0, caps, PlaybackMode::Sequential, TrackLayout::Rows, Value::Null, json!(["remixsid"])).unwrap();
    assert_eq!(browse0["$call"]["state"]["op"], "library_tracks_exec");
    let first_items: Vec<Value> = (1..=40)
        .map(|i| json!({"owner_id": 334765553, "id": i, "artist": "A", "title": format!("T{i}"), "duration": 180, "is_licensed": true}))
        .collect();
    let exec_resp = json!({
        "first": {"count": 45, "items": first_items},
        "c": 45,
        "o": vec![334765553i64; 45],
        "i": (1..=45u64).collect::<Vec<_>>(),
        "a": vec!["A"; 45],
        "t": (1..=45).map(|i| format!("T{i}")).collect::<Vec<_>>(),
        "d": vec![180u64; 45]
    });
    let cache_call = resume_library_tracks_exec(
        &browse0["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"response": exec_resp}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert_eq!(cache_call["$call"]["method"], "storage.set");
    let page0 = &cache_call["$call"]["state"]["reply"];
    assert_eq!(page0["liked_collection"], true);
    assert_eq!(page0["queue_ids"].as_array().unwrap().len(), 45);
    assert_eq!(page0["items"][0]["id"], page0["queue_ids"][0]);
    assert_eq!(page0["items"][39]["id"], page0["queue_ids"][39]);
}

#[test]
fn service_playlist_edits_add_remove_and_choices_validate_against_honeyamp_050() {
    let params = json!({
        "locale": "ru",
        "links": true,
        "collection_query": true,
        "collection_tracks": true,
        "roles": true,
        "queue_ids": true,
        "liked_collection": true,
        "playlist_edits": true,
        "playlist_add_for_queue_ids": true,
        "playlist_add_for_recent": true,
        "buffered_audio": true
    });
    let desc = describe(&params, &json!({"start": "home"}));
    assert_eq!(desc["playlist_add_for_recent"], true);
    honeyamp_plugins::source::Request::Describe
        .reply(desc)
        .expect("describe with playlist_add_for_recent must pass honeyamp 0.5.0 schema");

    // Owned playlist detail offers add on playable tracks and remove on both playable & unavailable entries.
    let detail_state = json!({
        "uid": 334765553,
        "page": 0,
        "pl_id": "playlist:334765553:7",
        "detail_id": "playlist:334765553:7",
        "owner_id": 334765553,
        "playlist_id": 7,
        "is_album": false,
        "caps": params,
        "sequential": true,
        "grid_tracks": "rows",
        "my_lib": {"k": "", "f": ""}
    });
    let tracks_resp = json!({
        "count": 2,
        "items": [
            {"owner_id": -10, "id": 100, "artist": "A", "title": "Playable", "duration": 180, "is_licensed": true},
            {"owner_id": -10, "id": 200, "artist": "B", "title": "Dead", "duration": 180, "content_restricted": 1}
        ]
    });
    let owned_meta = json!({"playlist": {"owner_id": 334765553, "id": 7, "title": "My Mix"}});
    let reply = format_playlist_reply(&detail_state, &tracks_resp, Some(&owned_meta));
    assert_eq!(reply["items"][0]["playlist_edit"]["add"], true);
    assert_eq!(
        reply["items"][0]["playlist_edit"]["remove"],
        json!({"playlist": "playlist:334765553:7", "title": "My Mix", "entry": "-10:100:0"})
    );
    assert!(reply["items"][1]["playlist_edit"].get("add").is_none());
    assert_eq!(reply["items"][1]["playlist_edit"]["remove"]["entry"], "-10:200:1");
    honeyamp_plugins::source::Request::Detail { id: "playlist:334765553:7".into(), cursor: None }
        .reply(reply)
        .expect("owned playlist detail with edits must pass honeyamp 0.5.0 schema");

    // Followed copy (`original` object) must NOT offer removal.
    let followed_meta = json!({"playlist": {"owner_id": 334765553, "id": 7, "title": "Copy", "original": {"owner_id": -55, "playlist_id": 9}}});
    let followed_reply = format_playlist_reply(&detail_state, &tracks_resp, Some(&followed_meta));
    assert!(followed_reply["items"][0]["playlist_edit"].get("remove").is_none());

    // playlist_choices filters to writable owned playlists only and deduplicates.
    let choices_req = start_playlist_choices(
        &json!({"selection": {"kind": "track", "id": "track:-10:100"}, "cursor": null}),
        334765553,
        Lang::Ru,
        json!(["remixsid"]),
    )
    .unwrap();
    let choices_reply = resume_playlist_choices(
        &choices_req["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"response": {"count": 3, "items": [
            {"owner_id": 334765553, "id": 7, "title": "My Mix", "count": 2},
            {"owner_id": 334765553, "id": 7, "title": "My Mix Dup", "count": 2},
            {"owner_id": 334765553, "id": 8, "title": "Followed", "count": 5, "original": {"owner_id": -1, "playlist_id": 2}},
            {"owner_id": -99, "id": 9, "title": "Foreign", "count": 4}
        ]}}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert_eq!(choices_reply["items"].as_array().unwrap().len(), 1);
    assert_eq!(choices_reply["items"][0]["id"], "playlist:334765553:7");

    // playlist_edit rejects foreign playlist and detects shifted entry before deleting.
    let denied = start_playlist_edit(
        &json!({"selection": {"kind": "track", "id": "track:-10:100"}, "op": "add", "playlist": "playlist:-99:9"}),
        334765553,
        Lang::Ru,
        json!(["remixsid"]),
    )
    .unwrap();
    assert_eq!(denied, json!({"ok": false, "error": "not_allowed"}));

    let rm_start = start_playlist_edit(
        &json!({"selection": {"kind": "track", "id": "track:-10:100"}, "op": "remove", "playlist": "playlist:334765553:7", "entry": "-10:100:0"}),
        334765553,
        Lang::Ru,
        json!(["remixsid"]),
    )
    .unwrap();
    assert_eq!(rm_start["$call"]["state"]["op"], "playlist_edit_verify");
    let changed = resume_playlist_edit_verify(
        &rm_start["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"response": {"count": 1, "items": [{"owner_id": -10, "id": 999}]}}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert_eq!(changed, json!({"ok": false, "error": "changed"}));
    let rm_call = resume_playlist_edit_verify(
        &rm_start["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"response": {"count": 1, "items": [{"owner_id": -10, "id": 100}]}}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert!(rm_call["$call"]["params"]["path"].as_str().unwrap().contains("audio.removeFromPlaylist"));
    let rm_ok = resume_playlist_edit_done(
        &rm_call["$call"]["state"],
        &json!({"result": {"status": 200, "text": json!({"response": {"id": 7}}).to_string()}}),
        Lang::Ru,
    )
    .unwrap();
    assert_eq!(rm_ok, json!({"ok": true}));
}

#[test]
fn check_probe_uses_execute_and_handles_both_ok_and_error() {
    let st = json!({"op": "check_sub_saved", "message": "Аккаунт ок.", "uid": 334765553, "cookie_keys": ["remixsid"], "lang": "ru"});
    let exec_call = handle(Request { method: "resume".into(), params: json!({"state": st, "result": null}) }).unwrap();
    assert!(exec_call["$call"]["params"]["path"].as_str().unwrap().contains("/method/execute?"));

    let ok_resp = json!({
        "p": 7,
        "c": {"catalog": {"sections": [{"id": "s1", "blocks": []}]}}
    });
    let ok_next = handle(Request {
        method: "resume".into(),
        params: json!({"state": exec_call["$call"]["state"], "result": {"status": 200, "text": json!({"response": ok_resp}).to_string()}}),
    })
    .unwrap();
    let msg_ok = ok_next["$call"]["state"]["extra"].as_str().unwrap();
    assert!(msg_ok.contains("[exec: ok:p=7]"), "unexpected extra: {msg_ok}");
    assert!(msg_ok.contains("[probe: probe=ok:"), "unexpected extra: {msg_ok}");

    let err_next = handle(Request {
        method: "resume".into(),
        params: json!({"state": exec_call["$call"]["state"], "result": {"status": 200, "text": json!({"error": {"error_code": 15}}).to_string()}}),
    })
    .unwrap();
    let msg_err = err_next["$call"]["state"]["extra"].as_str().unwrap();
    assert!(msg_err.contains("[exec: err:denied]"), "unexpected extra: {msg_err}");

    // Detailed probe codes from honeyamp 5b058b84 must pass through verbatim and lead check's toast.
    assert_eq!(
        VkError::from_host_error(&json!({"code": "audio_range_invalid", "message": "Could not check audio seeking."})),
        VkError::NetworkCode("audio_range_invalid".into())
    );
    assert_eq!(
        VkError::from_host_error(&json!({"code": "audio_http_403", "message": "Could not check audio seeking."})),
        VkError::NetworkCode("audio_http_403".into())
    );
    let diag_next = handle(Request {
        method: "resume".into(),
        params: json!({
            "state": {
                "op": "check_diag",
                "message": "ВК: Денис Вафин (334765553), без подп.",
                "extra": "[exec: ok:p=8] [probe: probe=ok:s=5]",
                "lang": "ru"
            },
            "result": {"value": "err_probe_call=NetworkCode(\"audio_range_invalid\") track=-173135991:456240537 host=psv4.vkuseraudio.ru"}
        }),
    })
    .unwrap();
    let cat_done = handle(Request {
        method: "resume".into(),
        params: json!({"state": diag_next["$call"]["state"], "result": {"value": "explore=ok"}}),
    })
    .unwrap();
    let off_done = handle(Request {
        method: "resume".into(),
        params: json!({"state": cat_done["$call"]["state"], "result": {"value": "ok:exec:334765553"}}),
    })
    .unwrap();
    let final_msg = off_done["message"].as_str().unwrap();
    assert!(final_msg.contains("[off: ok:exec:334765553]"));
    let shown: String = final_msg.chars().filter(|c| !c.is_control()).take(180).collect();
    assert!(
        shown.contains("err_probe_call=NetworkCode(\"audio_range_invalid\") track=-173135991:456240537 host=psv4.vkuseraudio.ru"),
        "full probe diag must fit inside 180-char toast: {shown}"
    );
}

#[test]
fn probe_not_seekable_records_reason_from_honeyamp_5b058b84() {
    let st = json!({
        "op": "resolve_probed",
        "tid_label": "-1:2",
        "host": "psv4.vkuseraudio.ru",
        "meta": {"extension": "mp3"},
        "stream_details": true,
        "lang": "ru"
    });
    let res = handle(Request {
        method: "resume".into(),
        params: json!({"state": st, "result": {"url": "https://psv4.vkuseraudio.ru/a.mp3", "seekable": false, "reason": "no_strong_etag"}}),
    })
    .unwrap();
    assert_eq!(res["$call"]["method"], "storage.set");
    assert_eq!(res["$call"]["params"]["key"], RESOLVE_DIAG_KEY);
    assert!(
        res["$call"]["params"]["value"].as_str().unwrap().contains("reason=no_strong_etag"),
        "expected reason in diag: {}",
        res["$call"]["params"]["value"]
    );
}

#[test]
fn buffered_audio_emits_buffered_when_supported_and_sequential_otherwise() {
    let psv4_track = json!({
        "owner_id": -173135991,
        "id": 456240537,
        "title": "THE THINGS THAT BIND US",
        "artist": "Vylet",
        "duration": 185,
        "url": "https://psv4.vkuseraudio.ru/s/v1/amp2/sample.mp3",
        "audio_streams": [{"type": "aac", "url": "https://vd479.okcdn.ru/"}]
    });
    let cs_track = json!({
        "owner_id": -173135991,
        "id": 456240539,
        "title": "BONNIE",
        "artist": "Vylet",
        "duration": 262,
        "url": "https://cs9-4v4.vkuseraudio.ru/s/v1/acmp/sample.mp3"
    });
    let allow = HostAllowlist::global();

    // New host with buffered_audio: true -> buffered: true (no sequential) for single-GET tracks.
    let new_caps = Caps::from_params(&json!({"locale": "ru", "queue_metadata": true, "stream_details": true, "buffered_audio": true}));
    let psv4_item = track_item_mode(&psv4_track, new_caps, allow, None, None, None, PlaybackMode::Auto).unwrap();
    assert_eq!(psv4_item["queue_metadata"]["buffered"], true);
    assert!(psv4_item["queue_metadata"].get("sequential").is_none());

    let cs_item = track_item_mode(&cs_track, new_caps, allow, None, None, None, PlaybackMode::Auto).unwrap();
    assert!(cs_item["queue_metadata"].get("buffered").is_none());
    assert!(cs_item["queue_metadata"].get("sequential").is_none());

    let buf_item = track_item_mode(&cs_track, new_caps, allow, None, None, None, PlaybackMode::Sequential).unwrap();
    assert_eq!(buf_item["queue_metadata"]["buffered"], true);
    assert!(buf_item["queue_metadata"].get("sequential").is_none());

    // Resolve carries buffered_audio through caps_json and matches queue_metadata.
    let resolve_start = start_resolve(
        &json!({"id": psv4_item["id"], "stream_details": true, "buffered_audio": true}),
        PlaybackMode::Auto,
        json!(["remixsid"]),
    )
    .unwrap();
    let resolve_req = handle(Request {
        method: "resume".into(),
        params: json!({"state": resolve_start["$call"]["state"], "result": null}),
    })
    .unwrap();
    assert_eq!(resolve_req["$call"]["state"]["caps"]["buffered_audio"], true);
    let resolve_out = handle(Request {
        method: "resume".into(),
        params: json!({
            "state": resolve_req["$call"]["state"],
            "result": {"status": 200, "text": json!({"response": [psv4_track]}).to_string()}
        }),
    })
    .unwrap();
    assert_eq!(resolve_out["stream"]["buffered"], true);
    assert!(resolve_out["stream"].get("sequential").is_none());
    honeyamp_plugins::source::Request::Resolve { id: psv4_item["id"].as_str().unwrap().into() }
        .reply(resolve_out)
        .expect("buffered resolve reply must pass honeyamp schema validation");

    // Radio emits buffered: true for psv4 and neither flag for cs* in Auto mode.
    let (radio_items, _) = collect_radio_items_mode(&[psv4_track.clone(), cs_track.clone()], new_caps, allow, PlaybackMode::Auto, 10, true);
    assert_eq!(radio_items.len(), 2);
    assert_eq!(radio_items[0]["stream"]["buffered"], true);
    assert!(radio_items[0]["stream"].get("sequential").is_none());
    assert!(radio_items[1]["stream"].get("buffered").is_none());
    assert!(radio_items[1]["stream"].get("sequential").is_none());

    // Older host omitting buffered_audio -> falls back cleanly to sequential: true (no buffered).
    let old_caps = Caps::from_params(&json!({"locale": "ru", "queue_metadata": true, "stream_details": true}));
    let old_item = track_item_mode(&psv4_track, old_caps, allow, None, None, None, PlaybackMode::Auto).unwrap();
    assert_eq!(old_item["queue_metadata"]["sequential"], true);
    assert!(old_item["queue_metadata"].get("buffered").is_none());
    let old_resolve = start_resolve(
        &json!({"id": old_item["id"], "stream_details": true}),
        PlaybackMode::Auto,
        json!(["remixsid"]),
    )
    .unwrap();
    let old_req = handle(Request {
        method: "resume".into(),
        params: json!({"state": old_resolve["$call"]["state"], "result": null}),
    })
    .unwrap();
    let old_out = handle(Request {
        method: "resume".into(),
        params: json!({
            "state": old_req["$call"]["state"],
            "result": {"status": 200, "text": json!({"response": [psv4_track]}).to_string()}
        }),
    })
    .unwrap();
    assert_eq!(old_out["stream"]["sequential"], true);
    assert!(old_out["stream"].get("buffered").is_none());
}

#[test]
fn catalog_adds_artist_mix_owners_albums_banners_and_folds_overflow() {
    assert!(valid_mix_id("artist:12345"));
    assert!(!valid_mix_id("artist/12345"));
    let caps = Caps::from_params(&json!({"locale": "ru", "links": true, "item_actions": true, "queue_metadata": true, "stream_details": true}));
    let allow = HostAllowlist::global();

    let resp = json!({
        "catalog": {
            "sections": [{
                "id": "explore",
                "blocks": [
                    {"id": "b_ban", "data_type": "catalog_banners", "catalog_banner_ids": ["bn1"]},
                    {"id": "h_own", "data_type": "none", "layout": {"name": "header", "title": "Музыка друзей"}},
                    {"id": "b_own", "data_type": "music_owners", "music_owners_ids": [42]},
                    {"id": "h_alb", "data_type": "none", "layout": {"name": "header", "title": "Новые альбомы"}},
                    {"id": "b_alb", "data_type": "music_albums", "albums_ids": ["-1_77"]},
                    {"id": "h_am", "data_type": "none", "layout": {"name": "header", "title": "Микс по артистам"}},
                    {"id": "b_am", "data_type": "audio_stream_mixes", "audio_stream_mix_items": [
                        {"artist_id": "123456", "name": "CG5", "photo": {"photo_300": "https://sun9-51.vkuserphoto.ru/cg5.jpg"}}
                    ]}
                ]
            }]
        },
        "catalog_banners": [
            {"id": "bn1", "title": "Подборка недели", "url": "https://vk.ru/music/playlist/-1_99", "photo": {"photo_300": "https://sun9-51.vkuserphoto.ru/bn.jpg"}}
        ],
        "profiles": [{"id": 42, "first_name": "Иван", "last_name": "Петров"}],
        "albums": [{"owner_id": -1, "id": 77, "title": "Альбом 2026", "count": 10}],
        "artists": [{"id": "777", "name": "Vylet", "photo": {"photo_300": "https://sun9-51.vkuserphoto.ru/vylet.jpg"}}]
    });
    let (sections, summary) = parse_catalog_sections(&resp, true, caps, allow, 334765553, None, PlaybackMode::Auto);
    assert_eq!(sections.len(), 4);
    assert!(summary.has_artist_mix);
    assert_eq!(sections[0].items[0]["id"], "playlist:-1:99");
    assert_eq!(sections[1].items[0]["id"], "owner:42");
    assert_eq!(sections[2].items[0]["kind"], "album");
    assert_eq!(sections[3].items[0]["id"], "artist_mix:123456");
    assert_eq!(sections[3].items[0]["kind"], "playlist");

    // Fallback artist mix tiles come straight from catalog artists/audios.
    let tiles = build_artist_mix_tiles(&resp, caps, allow, 6);
    assert_eq!(tiles.len(), 1);
    assert_eq!(tiles[0]["id"], "artist_mix:777");
    assert_eq!(tiles[0]["kind"], "playlist");

    // Detail handler for artist_mix:<id> calls audio.getAudiosByArtist.
    let detail_req = start_detail("artist_mix:777", 334765553, 0, caps, PlaybackMode::Auto, TrackLayout::Rows, Value::Null, json!(["remixsid"])).unwrap();
    assert!(detail_req["$call"]["params"]["path"].as_str().unwrap().contains("audio.getAudiosByArtist"));
    assert_eq!(detail_req["$call"]["params"]["form"]["artist_id"], "777");

    // Overflow past MAX_PAGE_SECTIONS (12) folds into section #12 "Ещё разделы" with valid links.
    let many: Vec<ParsedSection> = (0..15)
        .map(|i| ParsedSection {
            title: format!("Секция {i}"),
            layout: "rows".to_owned(),
            items: vec![json!({
                "id": format!("collection:{i}"),
                "kind": "collection",
                "title": format!("Пункт {i}"),
                "open": true,
                "play": false
            })],
            link: Some(format!("cat:blk_{i}")),
        })
        .collect();
    let page = assemble_page(many, caps, MAX_PAGE_SECTIONS, MAX_PAGE_ITEMS);
    assert_eq!(page["sections"].as_array().unwrap().len(), MAX_PAGE_SECTIONS);
    assert_eq!(page["sections"][11]["title"], "Ещё разделы");
    assert_eq!(page["items"].as_array().unwrap().len(), 15);
    assert_eq!(page["items"][11]["id"], "cat:blk_11");
    assert_eq!(page["items"][14]["id"], "cat:blk_14");
    honeyamp_plugins::source::Request::Browse { tab: "explore".into(), cursor: None }
        .reply(page)
        .expect("explore page with overflow section must pass honeyamp schema validation");
}

#[test]
fn cold_home_and_friend_picks_match_liked_hearts_across_artist_and_subtitle_variants() {
    // 1. Cold Home browse must warm `my_tracks_v2` via `execute` instead of skipping it.
    let home_st = json!({
        "source_op": "browse",
        "params": {"tab": "home"},
        "uid": 334765553,
        "cookie_keys": ["remixsid"],
        "lang": "ru"
    });
    let warm_req = after_my_tracks_cache(&home_st, &json!({"result": {"value": null}}), Lang::Ru).unwrap();
    assert_eq!(warm_req["$call"]["state"]["op"], "after_my_tracks_exec");
    assert_eq!(MY_TRACKS_CACHE_KEY, "my_tracks_v3");
    let code = warm_req["$call"]["params"]["form"]["code"].as_str().unwrap();
    assert!(code.contains("if(r.count>1000)"));

    // 2. Compact `v3` cache uses just 2 flat strings (`k`, `f`) and matches friend UGC copies
    // even when co-artists are dropped and duration differs by ±1s (real Sunroof case on vk.ru),
    // while keeping `(Remix)` distinct from the original.
    let mut lib = MyLibrary::default();
    lib.extend_from_compact_exec(&json!({
        "c": 3,
        "o": [334765553, 334765553, 334765553],
        "i": [101, 102, 103],
        "a": ["Ironmouse", "Artist A feat. Guest", "Nicky Youre, dazy"],
        "t": ["Sour Taste", "Night Drive (Remastered 2020)", "Sunroof"],
        "d": [207, 195, 162]
    }));
    let cache_val = lib.to_cache_value();
    assert!(cache_val["k"].is_string() && cache_val["f"].is_string());
    let roundtrip = MyLibrary::from_cache_value(&cache_val).unwrap();
    assert!(roundtrip.contains_track(&json!({
        "owner_id": 587064453,
        "id": 456239933,
        "artist": "Nicky Youre",
        "title": "Sunroof",
        "duration": 163,
        "is_licensed": true
    })));
    assert!(!roundtrip.contains_track(&json!({
        "owner_id": 587064453,
        "id": 456239934,
        "artist": "Nicky Youre",
        "title": "Sunroof (Remix)",
        "duration": 163,
        "is_licensed": true
    })));
    let friend_catalog = json!({
        "catalog": {
            "sections": [{
                "id": "home",
                "blocks": [
                    {
                        "id": "b_my",
                        "data_type": "music_audios",
                        "layout": {"title": "Моя музыка"},
                        "audios_ids": ["334765553_101"]
                    },
                    {
                        "id": "b_fr",
                        "data_type": "music_recommended_playlists",
                        "layout": {"title": "Слушайте друг друга"},
                        "recommended_playlists": [{
                            "owner_id": 777,
                            "audios": [
                                {
                                    "owner_id": 777,
                                    "id": 9001,
                                    "artist": "Ironmouse",
                                    "main_artists": [{"name": "Ironmouse"}],
                                    "featured_artists": [{"name": "Extra Guest"}],
                                    "title": "Sour Taste",
                                    "subtitle": "Single Edit",
                                    "duration": 207,
                                    "is_licensed": true
                                },
                                {
                                    "owner_id": 777,
                                    "id": 9002,
                                    "artist": "Artist A",
                                    "title": "Night Drive",
                                    "duration": 195,
                                    "is_licensed": true
                                }
                            ]
                        }]
                    }
                ]
            }]
        },
        "audios": [{
            "owner_id": 334765553,
            "id": 101,
            "artist": "Ironmouse",
            "title": "Sour Taste",
            "duration": 207,
            "is_licensed": true
        }],
        "profiles": [{"id": 777, "first_name": "Друг", "last_name": ""}]
    });
    let caps = Caps::from_params(&json!({"locale": "ru", "links": true, "item_actions": true}));
    let allow = HostAllowlist::global();
    let (sections, _) = parse_catalog_sections(&friend_catalog, false, caps, allow, 334765553, Some(&lib), PlaybackMode::Sequential);
    assert_eq!(sections.len(), 2);
    assert_eq!(sections[0].items[0]["liked"], true);
    assert_eq!(sections[1].items[0]["liked"], true);
    assert_eq!(sections[1].items[1]["liked"], true);

    // 3. Even if cold cache failed (`None`), owned tracks in "Моя музыка" stay liked.
    let (fallback_sections, _) = parse_catalog_sections(&friend_catalog, false, caps, allow, 334765553, None, PlaybackMode::Sequential);
    assert_eq!(fallback_sections[0].items[0]["liked"], true);
}

#[test]
fn offline_access_grants_revokes_and_preserves_on_transient_errors() {
    use honeyamp_plugin_sdk::offline::Access;

    // 1. Routing `honeyamp.offline.access` skips settings.get and calls secrets.status directly.
    let req = interface_call(&json!({"interface": "honeyamp.offline", "method": "access", "params": {}}))
        .expect("route offline access");
    assert_eq!(req["$call"]["method"], "secrets.status");
    assert_eq!(req["$call"]["state"]["source_op"], "offline_access");

    // 2. Signed-out status saves non-secret diag and emits explicit denial instead of an error.
    let deny = after_status(
        &json!({"source_op": "offline_access"}),
        &json!({"result": {"signed_in": false, "keys": []}}),
        Lang::Ru,
    )
    .expect("unsigned offline access denies cleanly");
    assert_eq!(deny["$call"]["method"], "storage.set");
    assert_eq!(deny["$call"]["params"]["key"], offline::OFFLINE_DIAG_KEY);
    assert_eq!(deny["$call"]["params"]["value"], "deny:unsigned");
    let parsed_deny = Access::parse(deny["$call"]["state"]["reply"].clone()).expect("signed-out reply parses");
    assert_eq!(parsed_deny.account, "signed-out");
    assert!(!parsed_deny.cache && !parsed_deny.pin && !parsed_deny.retain_on_logout);
    assert_eq!(parsed_deny.expires, 0);

    // 3. Request issues one `execute` call combining `users.get` and `utils.getServerTime`.
    let call = offline::request(&json!({}), json!(["remixsid"]), Lang::Ru).expect("offline request");
    assert_eq!(call["$call"]["params"]["method"], "POST");
    assert!(call["$call"]["params"]["path"].as_str().unwrap_or_default().contains("/method/execute?"));

    // 4. Valid response saves ok diag and grants cache + pin without retain_on_logout for 7 days.
    let now = 1_798_647_000u64;
    let body = json!({"response": {"u": [{"id": 334765553}], "t": now}}).to_string();
    let ok_reply = offline::resume(
        &json!({"source_op": "offline_access", "cookie_keys": ["remixsid"], "refreshed": false}),
        &json!({"result": {"status": 200, "text": body}}),
        Lang::Ru,
    )
    .expect("grant reply");
    assert_eq!(ok_reply["$call"]["params"]["value"], "ok:exec:334765553");
    let parsed = Access::parse(ok_reply["$call"]["state"]["reply"].clone()).expect("grant parses");
    assert_eq!(parsed.account, "334765553");
    assert_eq!(parsed.expires, now + 7 * 24 * 3600);
    assert!(parsed.cache && parsed.pin && !parsed.retain_on_logout);

    // 5. AuthExpired triggers one refresh, then revokes if still expired.
    let auth_body = json!({"error": {"error_code": 5, "error_msg": "Auth failed"}}).to_string();
    let retry = offline::resume(
        &json!({
            "source_op": "offline_access",
            "op": "offline_access_done",
            "cookie_keys": ["remixsid"],
            "replay": {"method": "execute", "params": {"code": "return 1;"}},
            "refreshed": false
        }),
        &json!({"result": {"status": 200, "text": auth_body}}),
        Lang::Ru,
    )
    .expect("refresh on first AuthExpired");
    assert_eq!(retry["$call"]["method"], "secrets.remove");
    assert!(offline::is_offline_state(&retry["$call"]["state"]));

    let revoked = offline::resume(
        &json!({"source_op": "offline_access", "cookie_keys": ["remixsid"], "refreshed": true}),
        &json!({"result": {"status": 200, "text": auth_body}}),
        Lang::Ru,
    )
    .expect("revoke after failed refresh");
    assert_eq!(Access::parse(revoked["$call"]["state"]["reply"].clone()).unwrap().expires, 0);

    // 6. If `execute` omits `t` or fails transiently, fall back to plain `users.get` + `utils.getServerTime`.
    let no_t_body = json!({"response": {"u": [{"id": 334765553}], "t": null}}).to_string();
    let fb_user = offline::resume(
        &json!({"source_op": "offline_access", "cookie_keys": ["remixsid"], "refreshed": false}),
        &json!({"result": {"status": 200, "text": no_t_body}}),
        Lang::Ru,
    )
    .expect("fallback to users.get");
    assert_eq!(fb_user["$call"]["state"]["op"], "offline_access_user");
    assert_eq!(fb_user["$call"]["state"]["exec_tag"], "exec=no_t");

    let fb_time = offline::resume_user(
        &json!({"source_op": "offline_access", "exec_tag": "exec=no_t", "cookie_keys": ["remixsid"]}),
        &json!({"result": {"status": 200, "text": json!({"response": [{"id": 334765553}]}).to_string()}}),
        Lang::Ru,
    )
    .expect("fallback to utils.getServerTime");
    assert_eq!(fb_time["$call"]["state"]["op"], "offline_access_time");

    let fb_ok = offline::resume_time(
        &json!({"source_op": "offline_access", "uid": 334765553, "exec_tag": "exec=no_t", "cookie_keys": ["remixsid"]}),
        &json!({"result": {"status": 200, "text": json!({"response": now.to_string()}).to_string()}}),
        Lang::Ru,
    )
    .expect("plain grant reply");
    assert_eq!(fb_ok["$call"]["params"]["value"], "ok:plain:334765553|exec=no_t");
    assert_eq!(Access::parse(fb_ok["$call"]["state"]["reply"].clone()).unwrap().expires, now + 7 * 24 * 3600);

    // 7. Transient HTTP 503 on fallback emits error so honeyamp keeps any previous grant until expiry.
    let err = offline::resume_user(
        &json!({"source_op": "offline_access", "exec_tag": "exec=http_503", "cookie_keys": ["remixsid"]}),
        &json!({"result": {"status": 503, "text": ""}}),
        Lang::Ru,
    )
    .expect("emit_err call");
    assert_eq!(err["$call"]["state"]["op"], "emit_err");
    assert_eq!(err["$call"]["params"]["value"], "err:user:http_503|exec=http_503");

    // 8. Reject unknown params.
    assert!(offline::request(&json!({"extra": 1}), json!(["remixsid"]), Lang::Ru).is_err());
}

#[test]
fn describe_gates_track_radio_and_search_actions_on_host_flags() {
    let old = describe(&json!({"locale": "ru", "links": true}), &json!({"start": "home"}));
    assert!(old.get("track_radio").is_none());
    assert!(old.get("search_actions").is_none());

    let dev = describe(
        &json!({"locale": "ru", "links": true, "track_radio": true, "search_actions": true}),
        &json!({"start": "home"}),
    );
    assert_eq!(dev["track_radio"], true);
    assert_eq!(
        dev["search_actions"],
        json!([{"kind": "artist", "primary": "open", "secondary": "play"}])
    );

    let mut ext_desc = json!({"name": "VK Music", "search": true, "external_service": "desk"});
    track_radio(&json!({"track_radio": true}), &mut ext_desc);
    assert!(ext_desc.get("track_radio").is_none());
}

#[test]
fn page_components_apply_to_home_explore_and_artist_with_sdk_validation() {
    let caps_on = Caps::from_params(&json!({"locale": "ru", "links": true, "subject": true, "components": true}));
    let caps_off = Caps::from_params(&json!({"locale": "ru", "links": true, "subject": true}));

    let pl = json!({"kind": "playlist", "id": "pl:1:2", "title": "My List", "open": true});
    let tr = json!({"kind": "track", "id": "track:1:10", "title": "Song", "play": true});

    let home_off = build_home_page(caps_off, vec![pl.clone()], vec![], vec![tr.clone()]);
    assert!(home_off.get("components").is_none());

    let home_on = build_home_page(caps_on, vec![pl], vec![], vec![tr.clone()]);
    let comps = home_on["components"].as_array().expect("home components present");
    assert_eq!(comps[0]["type"], "rows");
    assert_eq!(comps[0]["id"], "home-s0");
    assert_eq!(comps[0]["style"]["size"], "large");
    assert_eq!(comps[1]["type"], "grid");
    assert_eq!(comps[1]["columns"], 6);

    let parsed: honeyamp_plugin_sdk::page::Composition =
        serde_json::from_value(home_on["components"].clone()).expect("composition parses");
    assert!(parsed.section(0).is_some());

    let explore_on = build_explore_fallback(caps_on, vec![tr]);
    assert!(explore_on["components"].is_array());

    // Artist profile with heading + tracks + albums.
    let artist_state = json!({
        "uid": 1,
        "artist_id": "12345",
        "caps": caps_json(caps_on),
        "sequential": true,
        "artist_data": {"id": "12345", "name": "Test Artist"},
        "tracks_data": {"items": [{"owner_id": 1, "id": 10, "artist": "Test Artist", "title": "Song", "duration": 180, "is_licensed": true}]}
    });
    let artist_reply = resume_artist_top_albums(
        &artist_state,
        &json!({"result": {"status": 200, "text": json!({"response": {"items": [{"owner_id": -1, "id": 5, "title": "Album", "count": 3, "is_following": false}]}}).to_string()}}),
        Lang::Ru,
    )
    .expect("artist reply");
    let artist_comps = artist_reply["components"].as_array().expect("artist components");
    assert_eq!(artist_comps[0]["type"], "heading");
    assert_eq!(artist_comps[0]["id"], "artist-head");
    assert_eq!(artist_comps[1]["type"], "rows");
    assert_eq!(artist_comps[2]["type"], "grid");
    assert_eq!(artist_comps[2]["columns"], 5);

    // Empty artist still emits valid Heading + Notice(empty).
    let empty_state = json!({
        "uid": 1,
        "artist_id": "12345",
        "caps": caps_json(caps_on),
        "sequential": true,
        "artist_data": {"id": "12345", "name": "Empty Artist"},
        "tracks_data": {"items": []}
    });
    let empty_reply = resume_artist_top_albums(
        &empty_state,
        &json!({"result": {"status": 200, "text": json!({"response": {"items": []}}).to_string()}}),
        Lang::Ru,
    )
    .expect("empty artist reply");
    let empty_comps = empty_reply["components"].as_array().expect("empty artist components");
    assert_eq!(empty_comps[0]["type"], "heading");
    assert_eq!(empty_comps[1]["type"], "notice");
    assert_eq!(empty_comps[1]["state"], "empty");
}

#[test]
fn radio_start_skips_seed_retries_once_and_sets_seed_cursor() {
    let caps = Caps::from_params(&json!({"locale": "ru", "stream_details": true}));
    let req = start_radio_track(
        &json!({"track_id": "track:100:1.s", "skip_seed": true, "locale": "ru", "stream_details": true}),
        PlaybackMode::Sequential,
        json!(["remixsid"]),
    )
    .expect("start radio track");
    assert_eq!(req["$call"]["state"]["op"], "radio_start_done");
    assert_eq!(req["$call"]["state"]["seed_pair"], "100_1");
    assert_eq!(req["$call"]["state"]["skip_seed"], true);

    let seed_row = json!({"owner_id": 100, "id": 1, "artist": "A", "title": "Seed", "duration": 180, "is_licensed": true, "url": "https://cs1-1v4.vkuseraudio.ru/a.mp3"});
    let next_row = json!({"owner_id": 200, "id": 2, "artist": "B", "title": "Next", "duration": 200, "is_licensed": true, "url": "https://cs1-1v4.vkuseraudio.ru/b.mp3"});
    let third_row = json!({"owner_id": 300, "id": 3, "artist": "C", "title": "Third", "duration": 210, "is_licensed": true, "url": "https://cs1-1v4.vkuseraudio.ru/c.mp3"});
    let st = json!({
        "seed_owner": 100, "seed_id": 1, "seed_pair": "100_1", "skip_seed": true,
        "offset": 0, "page_attempt": 0, "caps": caps_json(caps), "sequential": true, "cookie_keys": ["remixsid"]
    });
    let reply = resume_radio_start(
        &st,
        &json!({"result": {"status": 200, "text": json!({"response": {"items": [seed_row, next_row, third_row]}}).to_string()}}),
        Lang::Ru,
    )
    .expect("radio start reply");
    assert_eq!(reply["items"].as_array().unwrap().len(), 1);
    assert_eq!(reply["items"][0]["id"], "track:200:2");
    assert_eq!(reply["next_cursor"], "seed:100_1:2");

    // Exhausted short batch sets `next_cursor` to null.
    let reply_end = resume_radio_start(
        &st,
        &json!({"result": {"status": 200, "text": json!({"response": {"items": [seed_row, next_row]}}).to_string()}}),
        Lang::Ru,
    )
    .expect("radio start end reply");
    assert_eq!(reply_end["items"][0]["id"], "track:200:2");
    assert!(reply_end["next_cursor"].is_null());

    // `skip_seed: false` keeps the seed track first.
    let mut st_keep = st.clone();
    st_keep["skip_seed"] = json!(false);
    let reply_keep = resume_radio_start(
        &st_keep,
        &json!({"result": {"status": 200, "text": json!({"response": {"items": [seed_row, next_row]}}).to_string()}}),
        Lang::Ru,
    )
    .expect("radio start keep seed");
    assert_eq!(reply_keep["items"][0]["id"], "track:100:1");
    assert_eq!(reply_keep["next_cursor"], "seed:100_1:1");

    // All 18 rows matching seed triggers exactly one follow-up fetch at offset 18.
    let all_seed: Vec<Value> = vec![seed_row; RADIO_FETCH_COUNT as usize];
    let follow_up = resume_radio_start(
        &st,
        &json!({"result": {"status": 200, "text": json!({"response": {"items": all_seed}}).to_string()}}),
        Lang::Ru,
    )
    .expect("retry page");
    assert_eq!(follow_up["$call"]["state"]["page_attempt"], 1);
    assert_eq!(follow_up["$call"]["state"]["offset"], RADIO_FETCH_COUNT);

    // Exhausted retry returns Err leaving the previous queue intact.
    let mut st_retry = st;
    st_retry["page_attempt"] = json!(1);
    let exhausted = resume_radio_start(
        &st_retry,
        &json!({"result": {"status": 200, "text": json!({"response": {"items": all_seed}}).to_string()}}),
        Lang::Ru,
    );
    assert!(exhausted.is_err());
}
