//! HTTP client for VK Web (`web.api.vk.ru` + `login.vk.ru`) and direct token (`api.vk.ru`) APIs.
//! Shares a single keep-alive `ureq::Agent` and supports fast parallel fan-out so calls complete
//! well inside honeyamp's 5-second native plugin timeout.

use crate::credentials::{self, Auth, Session};
use crate::locale::Lang;
use serde_json::Value;
use std::collections::HashSet;
use std::io::Read;
use std::time::Duration;
use ureq::Agent;
use ureq::config::Config;

const WEB_APP_ID: &str = "6287487";
const WEB_API_VERSION: &str = "5.293";
const DIRECT_API_VERSION: &str = "5.199";
const MAX_BODY: usize = 2 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_millis(3200);
const OPTIONAL_TIMEOUT: Duration = Duration::from_millis(1900);
const MY_TRACKS_CACHE_LIMIT: u64 = 1000;

#[derive(Debug, PartialEq, Eq)]
pub enum VkError {
    NotSignedIn,
    AuthExpired,
    RateLimited,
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
                .text("Войдите в ВК Музыку командой :vk-login.", "Sign in to VK Music using :vk-login.")
                .into(),
            Self::AuthExpired => lang
                .text(
                    "Сессия ВК истекла или куки недействительны. Выполните :vk-login заново.",
                    "VK session expired or cookies are invalid. Run :vk-login again.",
                )
                .into(),
            Self::RateLimited => lang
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

pub fn make_agent(timeout: Duration) -> Agent {
    Config::builder()
        .timeout_global(Some(timeout))
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .new_agent()
}

fn read_limited(mut reader: impl Read, limit: usize) -> Result<String, VkError> {
    let mut bytes = Vec::new();
    reader.by_ref().take((limit + 1) as u64).read_to_end(&mut bytes).map_err(|_| VkError::Network)?;
    if bytes.len() > limit {
        return Err(VkError::InvalidResponse);
    }
    String::from_utf8(bytes).map_err(|_| VkError::InvalidResponse)
}

/// Pure parser for `https://login.vk.ru/?act=web_token` JSON response.
pub fn parse_web_token_response(text: &str, now: u64) -> Result<(String, u64, Option<i64>), VkError> {
    let body: Value = serde_json::from_str(text).map_err(|_| VkError::InvalidResponse)?;
    if body["type"].as_str() != Some("okay") {
        return Err(VkError::AuthExpired);
    }
    let data = &body["data"];
    let token = data["access_token"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 8192 && s.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or(VkError::AuthExpired)?;
    let expires_at = if let Some(abs) = data["expires"].as_u64().filter(|n| *n > now) {
        abs
    } else {
        let ttl = data["expires_in"].as_u64().unwrap_or(900).clamp(60, 86_400);
        now.saturating_add(ttl)
    };
    let user_id = data["user_id"].as_i64().filter(|n| *n > 0);
    Ok((token.to_owned(), expires_at, user_id))
}

/// Pure parser for VK `method/*` JSON envelopes.
pub fn parse_vk_envelope(text: &str) -> Result<Value, VkError> {
    let mut body: Value = serde_json::from_str(text).map_err(|_| VkError::InvalidResponse)?;
    if let Some(err) = body.get("error").filter(|v| !v.is_null()) {
        let code = err["error_code"].as_i64().unwrap_or(-1);
        return Err(match code {
            5 | 1116 | 1117 => VkError::AuthExpired,
            6 | 29 => VkError::RateLimited,
            14 => VkError::Captcha,
            15 | 201 | 203 | 204 => VkError::AccessDenied,
            100 | 113 => VkError::NotFound,
            other => VkError::Api(other),
        });
    }
    body.get_mut("response").map(Value::take).ok_or(VkError::InvalidResponse)
}

/// Perform a single VK API call using an already-resolved token and reusable agent.
/// Safe to invoke concurrently across threads inside `std::thread::scope`.
pub fn call_with_token(
    agent: &Agent,
    session: &Session,
    token: &str,
    lang: Lang,
    method: &str,
    params: &[(&str, &str)],
) -> Result<Value, VkError> {
    if !method.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_') {
        return Err(VkError::InvalidResponse);
    }
    let is_web = session.is_web();
    let lang_code = if lang.is_ru() { "ru" } else { "en" };
    let url = if is_web {
        format!("https://web.api.vk.ru/method/{method}?v={WEB_API_VERSION}&client_id={WEB_APP_ID}&vk_platform=web2")
    } else {
        format!("https://api.vk.ru/method/{method}")
    };
    let mut form = form_urlencoded::Serializer::new(String::new());
    for (k, v) in params {
        form.append_pair(k, v);
    }
    form.append_pair("lang", lang_code);
    if is_web {
        form.append_pair("access_token", token);
    } else {
        form.append_pair("v", DIRECT_API_VERSION);
    }
    let body = form.finish();
    let mut req = agent
        .post(&url)
        .header("User-Agent", session.user_agent())
        .header("Content-Type", "application/x-www-form-urlencoded");
    if is_web {
        req = req.header("Origin", "https://vk.ru").header("Referer", "https://vk.ru/");
        if let Some(cookie) = session.cookie_header() {
            req = req.header("Cookie", &cookie);
        }
    } else {
        req = req.header("Authorization", &format!("Bearer {token}"));
    }
    let response = req.send(body.as_bytes()).map_err(|_| VkError::Network)?;
    let status = response.status().as_u16();
    if status == 429 {
        return Err(VkError::RateLimited);
    }
    if !(200..300).contains(&status) {
        return Err(VkError::Network);
    }
    let text = read_limited(response.into_body().into_reader(), MAX_BODY)?;
    parse_vk_envelope(&text)
}

pub fn fetch_my_track_keys(
    session: &Session,
    token: &str,
    lang: Lang,
    uid: i64,
) -> Option<HashSet<(i64, u64)>> {
    let agent = make_agent(OPTIONAL_TIMEOUT);
    let uid_s = uid.to_string();
    let limit_s = MY_TRACKS_CACHE_LIMIT.to_string();
    let resp = call_with_token(
        &agent,
        session,
        token,
        lang,
        "audio.get",
        &[("owner_id", &uid_s), ("count", &limit_s), ("offset", "0")],
    )
    .ok()?;
    let total = resp["count"].as_u64().unwrap_or(0);
    if total > MY_TRACKS_CACHE_LIMIT {
        return None;
    }
    let items = resp["items"].as_array()?;
    let mut keys = HashSet::with_capacity(items.len());
    for item in items {
        if let (Some(owner_id), Some(id)) = (item["owner_id"].as_i64(), item["id"].as_u64()) {
            keys.insert((owner_id, id));
        }
    }
    Some(keys)
}

pub struct VkClient {
    pub session: Session,
    pub lang: Lang,
    pub agent: Agent,
}

impl VkClient {
    pub fn from_session(session: Session, lang: Lang) -> Self {
        Self { session, lang, agent: make_agent(REQUEST_TIMEOUT) }
    }

    pub fn from_store(lang: Lang) -> Result<Self, VkError> {
        let session = credentials::load().map_err(|_| VkError::NotSignedIn)?.ok_or(VkError::NotSignedIn)?;
        Ok(Self::from_session(session, lang))
    }

    pub fn exchange_web_token(&mut self) -> Result<String, VkError> {
        self.exchange_web_token_diag().map_err(|(e, _)| e)
    }

    /// Returns `(VkError, short_non_secret_diagnostic)` on failure.
    pub fn exchange_web_token_diag(&mut self) -> Result<String, (VkError, String)> {
        let cookie = self
            .session
            .cookie_header()
            .ok_or_else(|| (VkError::AuthExpired, "no cookies".into()))?;
        let names = self.session.cookie_names().join(",");
        let body = format!("version=1&app_id={WEB_APP_ID}");
        let response = self
            .agent
            .post("https://login.vk.ru/?act=web_token")
            .header("User-Agent", self.session.user_agent())
            .header("Cookie", &cookie)
            .header("Origin", "https://vk.ru")
            .header("Referer", "https://vk.ru/")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .send(body.as_bytes())
            .map_err(|_| (VkError::Network, format!("network error (cookies: {names})")))?;
        let status = response.status().as_u16();
        if status == 429 {
            return Err((VkError::RateLimited, "HTTP 429".into()));
        }
        if !(200..300).contains(&status) {
            return Err((VkError::AuthExpired, format!("HTTP {status} (cookies: {names})")));
        }
        let text = read_limited(response.into_body().into_reader(), 64 * 1024)
            .map_err(|e| (e, "invalid body".into()))?;
        let now = credentials::unix_now();
        let (token, expires_at, user_id) = parse_web_token_response(&text, now).map_err(|e| {
            let kind = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["type"].as_str().map(str::to_owned))
                .unwrap_or_else(|| "unknown".into());
            (e, format!("type={kind} (cookies: {names})"))
        })?;
        self.session.web_token = Some(token.clone());
        self.session.token_expires_at = Some(expires_at);
        if user_id.is_some() {
            self.session.user_id = user_id;
        }
        let _ = credentials::save(&self.session);
        Ok(token)
    }

    pub fn ensure_token(&mut self, force_refresh: bool) -> Result<String, VkError> {
        let now = credentials::unix_now();
        if !force_refresh
            && let Some(tok) = self.session.active_token(now)
        {
            return Ok(tok.to_owned());
        }
        match &self.session.auth {
            Auth::WebCookies { .. } => self.exchange_web_token(),
            Auth::Token { access_token, .. } => Ok(access_token.clone()),
        }
    }

    pub fn call(&mut self, method: &str, params: &[(&str, &str)]) -> Result<Value, VkError> {
        let mut retried = false;
        loop {
            let token = self.ensure_token(retried)?;
            match call_with_token(&self.agent, &self.session, &token, self.lang, method, params) {
                Err(VkError::AuthExpired) if self.session.is_web() && !retried => {
                    retried = true;
                    continue;
                }
                other => return other,
            }
        }
    }

    pub fn current_user(&mut self) -> Result<(i64, String), VkError> {
        let resp = self.call("users.get", &[])?;
        let user = resp.as_array().and_then(|arr| arr.first()).ok_or(VkError::InvalidResponse)?;
        let id = user["id"].as_i64().filter(|n| *n > 0).ok_or(VkError::InvalidResponse)?;
        let first = user["first_name"].as_str().unwrap_or_default().trim();
        let last = user["last_name"].as_str().unwrap_or_default().trim();
        let name = format!("{first} {last}").trim().to_owned();
        if self.session.user_id != Some(id) {
            self.session.user_id = Some(id);
            let _ = credentials::save(&self.session);
        }
        Ok((id, name))
    }

    pub fn ensure_user_id(&mut self) -> Result<i64, VkError> {
        if let Some(uid) = self.session.user_id.filter(|n| *n > 0) {
            return Ok(uid);
        }
        Ok(self.current_user()?.0)
    }

    pub fn subscription_active(&mut self) -> Option<bool> {
        let resp = self.call("combo.getLastMusicSubscription", &[]).ok()?;
        resp["is_active"]
            .as_bool()
            .or_else(|| resp["active"].as_bool())
            .or_else(|| resp["status"].as_str().map(|s| s == "active" || s == "trial"))
    }
}
