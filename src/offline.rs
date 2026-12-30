//! Offline playback grant checks for `honeyamp.offline` v1.
//! Verifies the signed-in VK account and current server Unix time via `execute`
//! (`users.get` + `utils.getServerTime`), automatically falling back to separate
//! plain `users.get` and `utils.getServerTime` calls if `execute` fails or omits
//! either field. Records non-secret status in `last_offline_diag`.

use crate::locale::Lang;
use crate::vk::{VkError, api_spec, unwrap_http_reply};
use crate::{Reply, call_vk_with_retry, diag_err_code, lang_code, maybe_refresh};
use honeyamp_plugin_sdk::offline::Access;
use serde_json::{Value, json};

pub const OFFLINE_DIAG_KEY: &str = "last_offline_diag";

/// Grant TTL relative to VK server time (`utils.getServerTime`).
/// honeyamp also shortens each recording's deadline from HTTP `Cache-Control` / `Expires`.
const GRANT_TTL_SECS: u64 = 7 * 24 * 3600;

pub fn signed_out() -> Value {
    json!(Access {
        account: "signed-out".into(),
        expires: 0,
        cache: false,
        pin: false,
        retain_on_logout: false,
    })
}

fn grant(uid: i64, now: u64) -> Value {
    json!(Access {
        account: uid.to_string(),
        expires: now.saturating_add(GRANT_TTL_SECS),
        cache: true,
        pin: true,
        retain_on_logout: false,
    })
}

fn parse_ts(val: &Value) -> Option<u64> {
    val.as_u64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        .filter(|t| *t > 0 && *t <= (i64::MAX as u64).saturating_sub(GRANT_TTL_SECS))
}

fn save_diag_then(diag: String, op: &str, payload: Value, lang: Lang) -> Value {
    let mut state = json!({"op": op, "lang": lang_code(lang)});
    if op == "emit_reply" {
        state["reply"] = payload;
    } else {
        state["error"] = payload;
    }
    json!({
        "$call": {
            "method": "storage.set",
            "on_error": true,
            "params": {"area": "cache", "key": OFFLINE_DIAG_KEY, "value": diag},
            "state": state
        }
    })
}

pub fn save_diag_and_reply(diag: String, reply: Value, lang: Lang) -> Value {
    save_diag_then(diag, "emit_reply", reply, lang)
}

pub fn save_diag_and_err(diag: String, error: String, lang: Lang) -> Value {
    save_diag_then(diag, "emit_err", json!(error), lang)
}

pub fn is_offline_state(state: &Value) -> bool {
    state["source_op"] == "offline_access"
        || matches!(
            state["op"].as_str(),
            Some("offline_access_done" | "offline_access_user" | "offline_access_time")
        )
        || state["next"]["source_op"] == "offline_access"
        || matches!(
            state["next"]["op"].as_str(),
            Some("offline_access_done" | "offline_access_user" | "offline_access_time")
        )
}

pub fn request(params: &Value, cookie_keys: Value, lang: Lang) -> Reply {
    if !params.as_object().is_some_and(|p| p.is_empty()) {
        return Err("Invalid offline access request.".into());
    }
    let code = "return {\"u\":API.users.get(),\"t\":API.utils.getServerTime()};";
    let st = json!({
        "source_op": "offline_access",
        "cookie_keys": cookie_keys
    });
    call_vk_with_retry(api_spec("execute", vec![("code".into(), code.into())]), "offline_access_done", st, lang)
}

fn fallback_users_get(exec_tag: String, state: &Value, lang: Lang) -> Reply {
    let st = json!({
        "source_op": "offline_access",
        "exec_tag": exec_tag,
        "cookie_keys": state["cookie_keys"]
    });
    call_vk_with_retry(api_spec("users.get", vec![]), "offline_access_user", st, lang)
}

pub fn resume(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(VkError::AuthExpired) if state["refreshed"] != true => {
            return maybe_refresh(VkError::AuthExpired, state, lang);
        }
        Err(e @ (VkError::NotSignedIn | VkError::AuthExpired | VkError::AccessDenied | VkError::NetworkStatus(401 | 403))) => {
            return Ok(save_diag_and_reply(format!("deny:exec:{}", diag_err_code(&e)), signed_out(), lang));
        }
        Err(e) => {
            return fallback_users_get(format!("exec={}", diag_err_code(&e)), state, lang);
        }
    };
    let uid = resp["u"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|u| u["id"].as_i64())
        .filter(|id| *id > 0);
    let now = parse_ts(&resp["t"]);
    if let (Some(uid), Some(now)) = (uid, now) {
        return Ok(save_diag_and_reply(format!("ok:exec:{uid}"), grant(uid, now), lang));
    }
    let tag = match (uid.is_some(), now.is_some()) {
        (false, false) => "exec=no_u_no_t",
        (false, true) => "exec=no_u",
        (true, false) => "exec=no_t",
        (true, true) => unreachable!(),
    };
    fallback_users_get(tag.into(), state, lang)
}

pub fn resume_user(state: &Value, v: &Value, lang: Lang) -> Reply {
    let exec_tag = state["exec_tag"].as_str().unwrap_or("exec=?");
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(VkError::AuthExpired) if state["refreshed"] != true => {
            return maybe_refresh(VkError::AuthExpired, state, lang);
        }
        Err(
            ref e @ (VkError::NotSignedIn
            | VkError::AuthExpired
            | VkError::AccessDenied
            | VkError::NotFound
            | VkError::NetworkStatus(401 | 403 | 404 | 410)),
        ) => {
            return Ok(save_diag_and_reply(
                format!("deny:user:{}|{exec_tag}", diag_err_code(e)),
                signed_out(),
                lang,
            ));
        }
        Err(e) => {
            return Ok(save_diag_and_err(
                format!("err:user:{}|{exec_tag}", diag_err_code(&e)),
                e.message(lang),
                lang,
            ));
        }
    };
    let Some(uid) = resp
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|u| u["id"].as_i64())
        .filter(|id| *id > 0)
    else {
        return Ok(save_diag_and_reply(format!("deny:no_uid|{exec_tag}"), signed_out(), lang));
    };
    let st = json!({
        "source_op": "offline_access",
        "uid": uid,
        "exec_tag": exec_tag,
        "cookie_keys": state["cookie_keys"]
    });
    call_vk_with_retry(api_spec("utils.getServerTime", vec![]), "offline_access_time", st, lang)
}

pub fn resume_time(state: &Value, v: &Value, lang: Lang) -> Reply {
    let exec_tag = state["exec_tag"].as_str().unwrap_or("exec=?");
    let uid = state["uid"].as_i64().unwrap_or(0);
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(VkError::AuthExpired) if state["refreshed"] != true => {
            return maybe_refresh(VkError::AuthExpired, state, lang);
        }
        Err(
            ref e @ (VkError::NotSignedIn
            | VkError::AuthExpired
            | VkError::AccessDenied
            | VkError::NetworkStatus(401 | 403)),
        ) => {
            return Ok(save_diag_and_reply(
                format!("deny:time:{}|{exec_tag}", diag_err_code(e)),
                signed_out(),
                lang,
            ));
        }
        Err(e) => {
            return Ok(save_diag_and_err(
                format!("err:time:{}|{exec_tag}", diag_err_code(&e)),
                e.message(lang),
                lang,
            ));
        }
    };
    let Some(now) = parse_ts(&resp) else {
        return Ok(save_diag_and_err(
            format!("err:bad_t|{exec_tag}"),
            VkError::InvalidResponse.message(lang),
            lang,
        ));
    };
    Ok(save_diag_and_reply(format!("ok:plain:{uid}|{exec_tag}"), grant(uid, now), lang))
}
