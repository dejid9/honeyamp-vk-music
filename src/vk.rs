//! Pure request builders and response parsers for VK Music over honeyamp 0.5.0
//! Wasm `http.request`, `secrets.*`, and `http.probe_audio` host calls.
//! No secrets are ever placed into `state`, `storage`, settings, or error messages.

use crate::locale::Lang;
use serde_json::{Map, Value, json};

pub const WEB_APP_ID: &str = "6287487";
pub const WEB_API_VERSION: &str = "5.293";
pub const WEB_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";

#[derive(Debug, PartialEq, Eq)]
pub enum VkError {
    NotSignedIn,
    AuthExpired,
    RateLimited(Option<u64>),
    Captcha,
    AccessDenied,
    NotFound,
    Network,
    InvalidResponse,
    Api(i64),
}

impl VkError {
    pub fn message(self, lang: Lang) -> String {
        match self {
            Self::NotSignedIn => lang
                .text(
                    "Войдите в ВК Музыку: :plugin dejid9.vk-music login.",
                    "Sign in to VK Music: :plugin dejid9.vk-music login.",
                )
                .into(),
            Self::AuthExpired => lang
                .text(
                    "Сессия ВК истекла или куки недействительны. Выполните вход заново.",
                    "VK session expired or cookies are invalid. Sign in again.",
                )
                .into(),
            Self::RateLimited(Some(secs)) => {
                if lang.is_ru() {
                    format!("Слишком много запросов к ВК. Попробуйте через {secs} сек.")
                } else {
                    format!("Too many requests to VK. Try again in {secs}s.")
                }
            }
            Self::RateLimited(None) => lang
                .text(
                    "Слишком много запросов к ВК. Попробуйте через несколько секунд.",
                    "Too many requests to VK. Try again in a few seconds.",
                )
                .into(),
            Self::Captcha => lang
                .text(
                    "ВК запросил капчу. Откройте vk.ru в браузере, подтвердите вход и попробуйте снова.",
                    "VK requested a CAPTCHA. Open vk.ru in your browser, complete the check, and try again.",
                )
                .into(),
            Self::AccessDenied => lang
                .text("ВК ограничил доступ к этому разделу или треку.", "VK denied access to this item or section.")
                .into(),
            Self::NotFound => lang.text("Страница или запись не найдена в ВК.", "Item not found on VK.").into(),
            Self::Network => lang
                .text("Не удалось связаться с ВК. Проверьте сеть.", "Cannot reach VK. Check your network connection.")
                .into(),
            Self::InvalidResponse => lang
                .text("Неожиданный ответ от API ВК.", "Unexpected response from VK API.")
                .into(),
            Self::Api(code) => {
                if lang.is_ru() {
                    format!("Ошибка API ВК (код {code}).")
                } else {
                    format!("VK API error (code {code}).")
                }
            }
        }
    }
}

/// Build the `http.request` call that exchanges saved VK cookies (`remixsid`, optional `p`/`l`/`remixnsid`)
/// at `login.vk.ru/?act=web_token` without reading any secret values into Wasm (`read_session` is NOT needed).
pub fn exchange_token_call(next_state: Value) -> Value {
    json!({
        "$call": {
            "method": "http.request",
            "on_error": true,
            "params": {
                "host": "login.vk.ru",
                "path": "/?act=web_token",
                "method": "POST",
                "headers": {
                    "Origin": "https://vk.ru",
                    "Referer": "https://vk.ru/",
                    "User-Agent": WEB_USER_AGENT
                },
                "cookies": {
                    "remixsid": {"secret": "remixsid"},
                    "p": {"secret": "p"},
                    "l": {"secret": "l"},
                    "remixnsid": {"secret": "remixnsid"}
                },
                "form": {
                    "version": "1",
                    "app_id": WEB_APP_ID
                }
            },
            "state": next_state
        }
    })
}

pub fn secrets_set_call(token: &str, next_state: Value) -> Value {
    json!({
        "$call": {
            "method": "secrets.set",
            "on_error": true,
            "params": {
                "key": "access",
                "host": "web.api.vk.ru",
                "value": token
            },
            "state": next_state
        }
    })
}

pub fn secrets_remove_access_call(next_state: Value) -> Value {
    json!({
        "$call": {
            "method": "secrets.remove",
            "on_error": true,
            "params": {"key": "access"},
            "state": next_state
        }
    })
}

pub fn probe_audio_call(url: &str, next_state: Value) -> Value {
    json!({
        "$call": {
            "method": "http.probe_audio",
            "on_error": true,
            "params": {"url": url},
            "state": next_state
        }
    })
}

/// Build a `POST https://web.api.vk.ru/method/<method>` call using the host-injected `access` secret.
pub fn api_call(method: &str, params: &[(&str, &str)], lang: Lang, next_state: Value) -> Value {
    let mut form = Map::new();
    form.insert("access_token".into(), json!({"secret": "access"}));
    form.insert("lang".into(), json!(if lang.is_ru() { "ru" } else { "en" }));
    for (k, v) in params {
        form.insert((*k).into(), json!(v));
    }
    json!({
        "$call": {
            "method": "http.request",
            "on_error": true,
            "params": {
                "host": "web.api.vk.ru",
                "path": format!("/method/{method}?v={WEB_API_VERSION}&client_id={WEB_APP_ID}&vk_platform=web2"),
                "method": "POST",
                "headers": {
                    "Origin": "https://vk.ru",
                    "Referer": "https://vk.ru/",
                    "User-Agent": WEB_USER_AGENT
                },
                "form": Value::Object(form)
            },
            "state": next_state
        }
    })
}

/// Build an owned representation of a VK API call so continuations can replay it after token refresh.
pub fn api_spec(method: &str, params: Vec<(String, String)>) -> Value {
    let map: Map<String, Value> = params.into_iter().map(|(k, v)| (k, Value::String(v))).collect();
    json!({"method": method, "params": Value::Object(map)})
}

pub fn replay_api_spec(spec: &Value, lang: Lang, next_state: Value) -> Result<Value, String> {
    let method = spec["method"].as_str().ok_or("Missing VK method.")?;
    if !method.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_') {
        return Err("Invalid VK method.".into());
    }
    let mut owned: Vec<(&str, &str)> = Vec::new();
    if let Some(obj) = spec["params"].as_object() {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                owned.push((k.as_str(), s));
            }
        }
    }
    Ok(api_call(method, &owned, lang, next_state))
}

/// Inspect a `resume` envelope from `http.request` and return either the parsed VK `response`
/// object or a structured `VkError`. Never echoes raw error bodies or tokens.
pub fn unwrap_http_reply(input: &Value) -> Result<Value, VkError> {
    if let Some(err) = input.get("error").filter(|v| v.is_object()) {
        return Err(match err["code"].as_str() {
            Some("sign_in_required") => VkError::NotSignedIn,
            _ => VkError::Network,
        });
    }
    let result = &input["result"];
    match result["status"].as_u64() {
        Some(401) => return Err(VkError::AuthExpired),
        Some(403) => return Err(VkError::AccessDenied),
        Some(404) => return Err(VkError::NotFound),
        Some(429) => return Err(VkError::RateLimited(result["retry_after_seconds"].as_u64())),
        Some(200..=299) => (),
        _ => return Err(VkError::Network),
    }
    let text = result["text"].as_str().ok_or(VkError::InvalidResponse)?;
    parse_vk_envelope(text)
}

pub fn unwrap_exchange_reply(input: &Value) -> Result<(String, Option<i64>), VkError> {
    if let Some(err) = input.get("error").filter(|v| v.is_object()) {
        return Err(match err["code"].as_str() {
            Some("sign_in_required") => VkError::NotSignedIn,
            _ => VkError::Network,
        });
    }
    let result = &input["result"];
    match result["status"].as_u64() {
        Some(429) => return Err(VkError::RateLimited(result["retry_after_seconds"].as_u64())),
        Some(200..=299) => (),
        _ => return Err(VkError::AuthExpired),
    }
    let text = result["text"].as_str().ok_or(VkError::InvalidResponse)?;
    parse_web_token_response(text)
}

pub fn parse_web_token_response(text: &str) -> Result<(String, Option<i64>), VkError> {
    let body: Value = serde_json::from_str(text).map_err(|_| VkError::InvalidResponse)?;
    if body["type"].as_str() != Some("okay") {
        return Err(VkError::AuthExpired);
    }
    let data = &body["data"];
    let token = data["access_token"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 8192 && s.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or(VkError::AuthExpired)?;
    let user_id = data["user_id"].as_i64().filter(|n| *n > 0);
    Ok((token.to_owned(), user_id))
}

pub fn parse_vk_envelope(text: &str) -> Result<Value, VkError> {
    let mut body: Value = serde_json::from_str(text).map_err(|_| VkError::InvalidResponse)?;
    if let Some(err) = body.get("error").filter(|v| !v.is_null()) {
        let code = err["error_code"].as_i64().unwrap_or(-1);
        return Err(match code {
            5 | 1116 | 1117 => VkError::AuthExpired,
            6 | 29 => VkError::RateLimited(None),
            14 => VkError::Captcha,
            15 | 201 | 203 | 204 => VkError::AccessDenied,
            100 | 113 => VkError::NotFound,
            other => VkError::Api(other),
        });
    }
    body.get_mut("response").map(Value::take).ok_or(VkError::InvalidResponse)
}
