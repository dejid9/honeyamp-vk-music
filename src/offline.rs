//! Offline playback grant checks for `honeyamp.offline` v1.
//! Verifies the signed-in VK account and current server Unix time in a single
//! `execute` call (Wasm has no system clock). Revokes immediately on sign-out or
//! auth failure; returns an error on transient network failures so honeyamp keeps
//! the previous grant until it expires.

use crate::locale::Lang;
use crate::vk::{VkError, api_spec, unwrap_http_reply};
use crate::{Reply, call_vk_with_retry, maybe_refresh};
use honeyamp_plugin_sdk::offline::Access;
use serde_json::{Value, json};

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

pub fn is_offline_state(state: &Value) -> bool {
    state["source_op"] == "offline_access"
        || state["op"] == "offline_access_done"
        || state["next"]["source_op"] == "offline_access"
        || state["next"]["op"] == "offline_access_done"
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

pub fn resume(state: &Value, v: &Value, lang: Lang) -> Reply {
    let resp = match unwrap_http_reply(v) {
        Ok(r) => r,
        Err(VkError::AuthExpired) if state["refreshed"] != true => {
            return maybe_refresh(VkError::AuthExpired, state, lang);
        }
        Err(
            VkError::NotSignedIn
            | VkError::AuthExpired
            | VkError::AccessDenied
            | VkError::NotFound
            | VkError::NetworkStatus(401 | 403 | 404 | 410),
        ) => {
            return Ok(signed_out());
        }
        Err(e) => return Err(e.message(lang)),
    };
    let Some(uid) = resp["u"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|u| u["id"].as_i64())
        .filter(|id| *id > 0)
    else {
        return Ok(signed_out());
    };
    let Some(now) = resp["t"]
        .as_u64()
        .filter(|t| *t > 0 && *t <= (i64::MAX as u64).saturating_sub(GRANT_TTL_SECS))
    else {
        return Err(VkError::InvalidResponse.message(lang));
    };
    Ok(json!(Access {
        account: uid.to_string(),
        expires: now.saturating_add(GRANT_TTL_SECS),
        cache: true,
        pin: true,
        retain_on_logout: false,
    }))
}
