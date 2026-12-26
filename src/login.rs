//! Local loopback setup page so the user can save VK cookies (`remixsid`, `p`)
//! or a direct API token directly into the OS credential store without touching plain-text settings.

use crate::api::VkClient;
use crate::credentials::{self, Auth, Session, validate_secret_value};
use crate::locale::Lang;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

const MAX_REQUEST: usize = 32 * 1024;
const TIMEOUT: Duration = Duration::from_secs(300);

pub struct Wizard {
    listener: TcpListener,
    host: String,
    path: String,
    csrf: String,
    lang: Lang,
    started: Instant,
}

fn random_token() -> Result<String, String> {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).map_err(|_| "Secure randomness unavailable.")?;
    Ok(B64.encode(bytes))
}

fn open_browser(url: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("/usr/bin/open");
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        let mut c = std::process::Command::new(format!("{root}\\System32\\rundll32.exe"));
        c.arg("url.dll,FileProtocolHandler");
        c
    };
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let mut cmd = std::process::Command::new("xdg-open");
    cmd.arg(url).spawn().map(|_| ()).map_err(|_| "Could not open the browser.".into())
}

impl Wizard {
    pub fn start(lang: Lang) -> Result<Self, String> {
        let listener =
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_| "Cannot open local sign-in port.")?;
        listener.set_nonblocking(true).map_err(|_| "Cannot configure local sign-in port.")?;
        let port = listener.local_addr().map_err(|_| "Cannot read local sign-in port.")?.port();
        let host = format!("127.0.0.1:{port}");
        let path = format!("/{}", random_token()?);
        let csrf = random_token()?;
        let url = format!("http://{host}{path}");
        open_browser(&url)?;
        Ok(Self { listener, host, path, csrf, lang, started: Instant::now() })
    }

    pub fn poll(&mut self) -> Result<Option<String>, String> {
        if self.started.elapsed() >= TIMEOUT {
            return Err(self.lang.text(
                "Время ожидания входа истекло. Запустите :vk-login снова.",
                "VK sign-in timed out. Run :vk-login again.",
            )
            .into());
        }
        let mut stream = match self.listener.accept() {
            Ok((s, _)) => s,
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(None),
            Err(_) => return Err("Local sign-in listener failed.".into()),
        };
        let Some(raw) = read_http_request(&mut stream) else {
            return Ok(None);
        };
        match handle_request(&raw, &self.host, &self.path, &self.csrf, self.lang) {
            Outcome::Form { html, status } => {
                send_html(&mut stream, status, &html);
                Ok(None)
            }
            Outcome::Ignore => {
                send_html(&mut stream, "400 Bad Request", "Invalid request.");
                Ok(None)
            }
            Outcome::Save(auth) => {
                let mut session = Session { auth, user_id: None, web_token: None, token_expires_at: None };
                let verify = {
                    let mut client = VkClient::from_session(session.clone(), self.lang);
                    let res = client.current_user();
                    session = client.session;
                    res
                };
                match verify {
                    Ok((uid, name)) => {
                        if let Err(err) = credentials::save(&session) {
                            let page = render_form(self.lang, &self.path, &self.csrf, Some(&err));
                            send_html(&mut stream, "500 Internal Server Error", &page);
                            return Ok(None);
                        }
                        let msg = if self.lang.is_ru() {
                            format!("Вы вошли в ВК Музыку как {name} (ID {uid}).")
                        } else {
                            format!("Signed in to VK Music as {name} (ID {uid}).")
                        };
                        let page = render_done(self.lang, &msg);
                        send_html(&mut stream, "200 OK", &page);
                        Ok(Some(msg))
                    }
                    Err(err) => {
                        let msg = session.redact(&err.message(self.lang));
                        let page = render_form(self.lang, &self.path, &self.csrf, Some(&msg));
                        send_html(&mut stream, "400 Bad Request", &page);
                        Ok(None)
                    }
                }
            }
        }
    }
}

pub enum Outcome {
    Form { html: String, status: &'static str },
    Save(Auth),
    Ignore,
}

fn read_http_request(stream: &mut TcpStream) -> Option<String> {
    stream.set_nonblocking(false).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    let mut content_length: Option<usize> = None;
    let mut header_end: Option<usize> = None;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(3) && buf.len() < MAX_REQUEST {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let end = pos + 4;
                    header_end = Some(end);
                    let headers = std::str::from_utf8(&buf[..pos]).ok()?;
                    for line in headers.lines().skip(1) {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_length = v.trim().parse::<usize>().ok();
                        }
                    }
                }
                if let Some(end) = header_end {
                    let needed = content_length.unwrap_or(0);
                    if needed > MAX_REQUEST.saturating_sub(end) {
                        return None;
                    }
                    if buf.len() >= end + needed {
                        break;
                    }
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            Err(_) => return None,
        }
    }
    String::from_utf8(buf).ok()
}

pub fn handle_request(raw: &str, expected_host: &str, expected_path: &str, csrf: &str, lang: Lang) -> Outcome {
    let Some((head, body)) = raw.split_once("\r\n\r\n") else { return Outcome::Ignore };
    let mut lines = head.split("\r\n");
    let Some(req_line) = lines.next() else { return Outcome::Ignore };
    let mut parts = req_line.split(' ');
    let (Some(method), Some(path), Some(version), None) = (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Outcome::Ignore;
    };
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Outcome::Ignore;
    }
    if path != expected_path {
        return Outcome::Ignore;
    }
    let mut host_ok = false;
    for line in lines {
        let Some((k, v)) = line.split_once(':') else { return Outcome::Ignore };
        if k.trim().eq_ignore_ascii_case("host") {
            if host_ok || v.trim() != expected_host {
                return Outcome::Ignore;
            }
            host_ok = true;
        }
    }
    if !host_ok {
        return Outcome::Ignore;
    }
    match method {
        "GET" => Outcome::Form { html: render_form(lang, expected_path, csrf, None), status: "200 OK" },
        "POST" => match parse_auth_form(body, csrf, lang) {
            Ok(auth) => Outcome::Save(auth),
            Err(msg) => Outcome::Form { html: render_form(lang, expected_path, csrf, Some(&msg)), status: "400 Bad Request" },
        },
        _ => Outcome::Ignore,
    }
}

pub fn parse_auth_form(body: &str, expected_csrf: &str, lang: Lang) -> Result<Auth, String> {
    let mut csrf = None;
    let mut remixsid = String::new();
    let mut p = String::new();
    let mut access_token = String::new();
    let mut user_agent = String::new();
    for (k, v) in form_urlencoded::parse(body.as_bytes()) {
        match k.as_ref() {
            "csrf" => csrf = Some(v.into_owned()),
            "remixsid" => remixsid = v.trim().to_owned(),
            "p" => p = v.trim().to_owned(),
            "access_token" => access_token = v.trim().to_owned(),
            "user_agent" => user_agent = v.trim().to_owned(),
            _ => (),
        }
    }
    if csrf.as_deref() != Some(expected_csrf) {
        return Err(lang.text("Неверный токен формы. Обновите страницу.", "Invalid form token. Reload the page.").into());
    }
    let ua = (!user_agent.is_empty() && user_agent.len() <= 512 && !user_agent.chars().any(char::is_control))
        .then_some(user_agent);
    if !remixsid.is_empty() {
        if !validate_secret_value(&remixsid, 512) {
            return Err(lang.text("Некорректное значение remixsid.", "Invalid remixsid value.").into());
        }
        let p_opt = if p.is_empty() {
            None
        } else if validate_secret_value(&p, 512) {
            Some(p)
        } else {
            return Err(lang.text("Некорректное значение куки p.", "Invalid p cookie value.").into());
        };
        return Ok(Auth::WebCookies {
            remixsid,
            p: p_opt,
            l: None,
            remixnsid: None,
            remixsuid: None,
            user_agent: ua,
        });
    }
    if !access_token.is_empty() {
        if !validate_secret_value(&access_token, 1024) {
            return Err(lang.text("Некорректный access_token.", "Invalid access_token value.").into());
        }
        return Ok(Auth::Token { access_token, user_agent: ua });
    }
    Err(lang.text("Заполните remixsid или access_token.", "Enter either remixsid or access_token.").into())
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

fn send_html(stream: &mut TcpStream, status: &str, html: &str) {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let body = html.as_bytes();
    let header = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; form-action 'self'\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

const STYLE: &str = "body{font-family:system-ui,-apple-system,sans-serif;max-width:560px;margin:40px auto;padding:0 20px;line-height:1.5;background:#16171a;color:#e9eaee}h1{font-size:22px}label{display:block;margin-top:14px;font-weight:600}input{width:100%;box-sizing:border-box;padding:9px 10px;margin-top:4px;border-radius:8px;border:1px solid #353942;background:#202329;color:#e9eaee;font-family:monospace}button{margin-top:18px;padding:10px 18px;border:none;border-radius:8px;background:#3a7afe;color:#fff;font-size:15px;cursor:pointer}.note{font-size:13px;color:#a7adbb;margin-top:6px}.err{background:#4b1f24;border:1px solid #8a313a;padding:10px 12px;border-radius:8px;margin:14px 0}.ok{background:#183a28;border:1px solid #2d7a4f;padding:12px 14px;border-radius:8px}hr{border:none;border-top:1px solid #2d313a;margin:22px 0}";

fn render_form(lang: Lang, action_path: &str, csrf: &str, error: Option<&str>) -> String {
    let title = lang.text("Вход в ВК Музыку (honeyamp)", "VK Music Sign-In (honeyamp)");
    let intro = lang.text(
        "Данные сохраняются только в системном хранилище учётных данных (Windows Credential Manager) и не попадают в настройки или логи honeyamp.",
        "Credentials are saved only in your OS credential store (Windows Credential Manager) and never stored in plain-text settings or logs.",
    );
    let steps = lang.text(
        "Как получить куки: откройте <b>vk.ru</b> в браузере → нажмите <b>F12</b> → <b>Application / Приложение</b> → <b>Cookies</b> → <b>https://vk.ru</b>. Скопируйте значение <code>remixsid</code> (и при наличии <code>p</code>).",
        "How to get cookies: open <b>vk.ru</b> in your browser → press <b>F12</b> → <b>Application</b> → <b>Cookies</b> → <b>https://vk.ru</b>. Copy <code>remixsid</code> (and <code>p</code> if present).",
    );
    let alt = lang.text(
        "Или используйте прямой access_token (например, мобильного клиента):",
        "Or provide a direct access_token (e.g. from a mobile client):",
    );
    let ua_label = lang.text("User-Agent (необязательно)", "User-Agent (optional)");
    let submit = lang.text("Проверить и сохранить", "Verify & save");
    let err_html = error.map(|e| format!("<div class='err'>{}</div>", escape_html(e))).unwrap_or_default();
    format!(
        "<!doctype html><html><head><meta charset='utf-8'><title>{title}</title><style>{STYLE}</style></head><body><h1>{title}</h1><p class='note'>{intro}</p><p class='note'>{steps}</p>{err_html}<form method='post' action='{}'><input type='hidden' name='csrf' value='{}'><label>remixsid</label><input name='remixsid' type='password' autocomplete='off' placeholder='...'><label>p ({})</label><input name='p' type='password' autocomplete='off' placeholder='...'><hr><p class='note'>{alt}</p><label>access_token</label><input name='access_token' type='password' autocomplete='off' placeholder='vk1.a...'><label>{ua_label}</label><input name='user_agent' type='text' autocomplete='off' placeholder='Mozilla/5.0 ...'><button type='submit'>{submit}</button></form></body></html>",
        escape_html(action_path),
        escape_html(csrf),
        lang.text("необязательно", "optional"),
    )
}

fn render_done(lang: Lang, msg: &str) -> String {
    let title = lang.text("Готово — ВК Музыка", "Done — VK Music");
    let close = lang.text(
        "Можно закрыть эту вкладку и вернуться в honeyamp.",
        "You can close this tab and return to honeyamp.",
    );
    format!(
        "<!doctype html><html><head><meta charset='utf-8'><title>{title}</title><style>{STYLE}</style></head><body><h1>{title}</h1><div class='ok'>{}</div><p class='note'>{close}</p></body></html>",
        escape_html(msg)
    )
}
