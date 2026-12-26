//! Native Windows WebView2 sign-in window (`--vk-login-window <profile_dir>`).
//! Shows the official `https://vk.ru/` login page (QR code, phone/email, 2FA, passkey, captcha),
//! reads ALL VK auth cookies across `vk.ru` and `login.vk.ru` via `WebView::cookies()`,
//! captures the exact WebView2 User-Agent, verifies with `login.vk.ru/?act=web_token` + `users.get`,
//! shows live progress/diagnostics in the window title, and saves directly into Windows Credential Manager.

#[cfg(windows)]
mod win {
    use crate::api::VkClient;
    use crate::credentials::{self, Auth, Session, validate_secret_value};
    use crate::locale::Lang;
    use serde_json::Value;
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use tao::dpi::LogicalSize;
    use tao::event::{Event, StartCause, WindowEvent};
    use tao::event_loop::{ControlFlow, EventLoop};
    use tao::window::WindowBuilder;
    use wry::{WebContext, WebViewBuilder};

    const POLL_INTERVAL: Duration = Duration::from_millis(900);
    const RETRY_COOLDOWN: Duration = Duration::from_secs(4);
    const MAX_LIFETIME: Duration = Duration::from_secs(300);

    const INIT_JS: &str = r#"(function(){
        var gotToken = false;
        function send(obj){ try { if (window.ipc) window.ipc.postMessage(JSON.stringify(obj)); } catch(_){} }
        function reportUa(){ send({kind:'ua', ua: navigator.userAgent}); }
        function tryToken(){
            if (gotToken) return;
            var h = location.hostname;
            if (h !== 'vk.ru' && h !== 'm.vk.ru') return;
            fetch('https://login.vk.ru/?act=web_token', {
                method: 'POST',
                credentials: 'include',
                headers: {'Content-Type': 'application/x-www-form-urlencoded'},
                body: 'version=1&app_id=6287487'
            }).then(function(r){ return r.ok ? r.json() : null; }).then(function(j){
                if (j && j.type === 'okay' && j.data && j.data.access_token) {
                    gotToken = true;
                    send({
                        kind: 'web_token',
                        access_token: j.data.access_token,
                        expires: j.data.expires || null,
                        expires_in: j.data.expires_in || null,
                        user_id: j.data.user_id || null
                    });
                }
            }).catch(function(){});
        }
        reportUa();
        window.addEventListener('load', function(){ reportUa(); tryToken(); });
        setInterval(tryToken, 2000);
    })();"#;

    #[derive(Clone, Default)]
    struct BrowserMeta {
        user_agent: Option<String>,
        web_token: Option<(String, u64, Option<i64>)>,
    }

    struct VkCookies {
        remixsid: String,
        p: Option<String>,
        l: Option<String>,
        remixnsid: Option<String>,
        remixsuid: Option<String>,
    }

    impl VkCookies {
        fn fingerprint(&self) -> String {
            format!(
                "{}|{}|{}|{}|{}",
                self.remixsid.len(),
                self.p.as_deref().unwrap_or_default().len(),
                self.l.as_deref().unwrap_or_default().len(),
                self.remixnsid.as_deref().unwrap_or_default().len(),
                self.remixsid.chars().take(8).collect::<String>()
            )
        }
    }

    fn is_vk_domain(domain: &str) -> bool {
        let d = domain.trim_start_matches('.').to_ascii_lowercase();
        d == "vk.ru" || d.ends_with(".vk.ru") || d == "vk.com" || d.ends_with(".vk.com")
    }

    fn is_login_domain(domain: &str) -> bool {
        let d = domain.trim_start_matches('.').to_ascii_lowercase();
        d == "login.vk.ru" || d == "login.vk.com"
    }

    fn collect_cookies(view: &wry::WebView) -> Option<VkCookies> {
        // `cookies()` calls `GetCookies(NULL)` and returns ALL domains including `login.vk.ru` (`p`, `l`)
        // which `cookies_for_url("https://vk.ru/")` never returns!
        let list = view.cookies().ok()?;
        let mut remixsid: Option<(bool, String)> = None;
        let mut p: Option<(bool, String)> = None;
        let mut l: Option<(bool, String)> = None;
        let mut remixnsid: Option<(bool, String)> = None;
        let mut remixsuid: Option<(bool, String)> = None;

        for c in list {
            let domain = c.domain().unwrap_or_default();
            if !is_vk_domain(domain) {
                continue;
            }
            let val = c.value();
            if !validate_secret_value(val, 512) {
                continue;
            }
            let on_login = is_login_domain(domain);
            let on_ru = domain.to_ascii_lowercase().contains("vk.ru");
            let put = |slot: &mut Option<(bool, String)>, prefer: bool| {
                if slot.is_none() || (prefer && !slot.as_ref().is_some_and(|(p, _)| *p)) {
                    *slot = Some((prefer, val.to_owned()));
                }
            };
            match c.name() {
                "remixsid" => put(&mut remixsid, on_ru && !on_login),
                "p" => put(&mut p, on_login),
                "l" => put(&mut l, on_login),
                "remixnsid" => put(&mut remixnsid, on_ru),
                "remixsuid" => put(&mut remixsuid, on_ru),
                _ => {}
            }
        }
        let sid = remixsid?.1;
        Some(VkCookies {
            remixsid: sid,
            p: p.map(|v| v.1),
            l: l.map(|v| v.1),
            remixnsid: remixnsid.map(|v| v.1),
            remixsuid: remixsuid.map(|v| v.1),
        })
    }

    enum VerifyMsg {
        Ok { session: Session, message: String },
        Retry { fingerprint: String, reason: String },
    }

    pub fn run(profile_dir: PathBuf, lang: Lang) -> Result<String, String> {
        let _ = std::fs::create_dir_all(&profile_dir);
        let event_loop = EventLoop::new();
        let base_title = lang.text("Вход в ВК Музыку — войдите в аккаунт", "VK Music Sign-In — sign in to VK");
        let window = WindowBuilder::new()
            .with_title(base_title)
            .with_inner_size(LogicalSize::new(500.0, 760.0))
            .build(&event_loop)
            .map_err(|e| format!("Cannot create sign-in window: {e}"))?;

        let meta = Rc::new(RefCell::new(BrowserMeta::default()));
        let meta_ipc = Rc::clone(&meta);

        let mut web_context = WebContext::new(Some(profile_dir.clone()));
        let webview = WebViewBuilder::with_web_context(&mut web_context)
            .with_initialization_script(INIT_JS)
            .with_ipc_handler(move |req: wry::http::Request<String>| {
                let Ok(v) = serde_json::from_str::<Value>(req.body()) else { return };
                match v["kind"].as_str() {
                    Some("ua") => {
                        if let Some(ua) = v["ua"].as_str().filter(|s| !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control)) {
                            meta_ipc.borrow_mut().user_agent = Some(ua.to_owned());
                        }
                    }
                    Some("web_token") => {
                        if let Some(tok) = v["access_token"].as_str().filter(|s| validate_secret_value(s, 8192)) {
                            let now = credentials::unix_now();
                            let expires_at = v["expires"]
                                .as_u64()
                                .filter(|n| *n > now)
                                .unwrap_or_else(|| now.saturating_add(v["expires_in"].as_u64().unwrap_or(900).clamp(60, 86_400)));
                            let uid = v["user_id"].as_i64().filter(|n| *n > 0);
                            meta_ipc.borrow_mut().web_token = Some((tok.to_owned(), expires_at, uid));
                        }
                    }
                    _ => {}
                }
            })
            .with_url("https://vk.ru/")
            .build(&window)
            .map_err(|e| {
                let _ = std::fs::remove_dir_all(&profile_dir);
                format!("Cannot open WebView2: {e}")
            })?;

        let started = Instant::now();
        let mut next_poll = Instant::now() + Duration::from_secs(1);
        let mut last_attempt: Option<(String, Instant)> = None;
        let (tx, rx) = mpsc::channel::<VerifyMsg>();
        let mut pending = false;

        let mut webview = Some(webview);
        let mut final_result: Option<Result<String, String>> = None;

        use tao::platform::run_return::EventLoopExtRunReturn;
        let mut event_loop = event_loop;
        event_loop.run_return(|event, _, control_flow| {
            *control_flow = ControlFlow::WaitUntil(next_poll.min(started + MAX_LIFETIME));

            if let Ok(msg) = rx.try_recv() {
                pending = false;
                match msg {
                    VerifyMsg::Ok { session, message } => {
                        final_result = Some(credentials::save(&session).map(|()| message));
                        *control_flow = ControlFlow::Exit;
                        return;
                    }
                    VerifyMsg::Retry { fingerprint, reason } => {
                        last_attempt = Some((fingerprint, Instant::now()));
                        let title = if lang.is_ru() {
                            format!("Вход в ВК Музыку — ожидание ({reason})")
                        } else {
                            format!("VK Music Sign-In — waiting ({reason})")
                        };
                        window.set_title(&title);
                    }
                }
            }

            if started.elapsed() >= MAX_LIFETIME {
                final_result = Some(Err(lang.text("Время ожидания входа истекло.", "Sign-in timed out.").into()));
                *control_flow = ControlFlow::Exit;
                return;
            }

            match event {
                Event::NewEvents(
                    StartCause::ResumeTimeReached { .. } | StartCause::WaitCancelled { .. } | StartCause::Poll,
                ) => {
                    if !pending
                        && Instant::now() >= next_poll
                        && let Some(ref view) = webview
                    {
                        next_poll = Instant::now() + POLL_INTERVAL;
                        if let Some(ck) = collect_cookies(view) {
                            let bmeta = meta.borrow().clone();
                            let fp = format!(
                                "{}|{}",
                                ck.fingerprint(),
                                usize::from(bmeta.web_token.is_some())
                            );
                            let in_cooldown = last_attempt.as_ref().is_some_and(|(old_fp, at)| {
                                *old_fp == fp && at.elapsed() < RETRY_COOLDOWN
                            });
                            if !in_cooldown {
                                pending = true;
                                window.set_title(lang.text(
                                    "Вход в ВК Музыку — проверяю сессию…",
                                    "VK Music Sign-In — verifying session…",
                                ));
                                let tx_bg = tx.clone();
                                std::thread::spawn(move || {
                                    let (web_token, token_expires_at, user_id) = match bmeta.web_token {
                                        Some((t, exp, uid)) => (Some(t), Some(exp), uid),
                                        None => (None, None, None),
                                    };
                                    let session = Session {
                                        auth: Auth::WebCookies {
                                            remixsid: ck.remixsid,
                                            p: ck.p,
                                            l: ck.l,
                                            remixnsid: ck.remixnsid,
                                            remixsuid: ck.remixsuid,
                                            user_agent: bmeta.user_agent,
                                        },
                                        user_id,
                                        web_token,
                                        token_expires_at,
                                    };
                                    let mut client = VkClient::from_session(session, lang);
                                    if client.session.active_token(credentials::unix_now()).is_none()
                                        && let Err((_, diag)) = client.exchange_web_token_diag()
                                    {
                                        let _ = tx_bg.send(VerifyMsg::Retry { fingerprint: fp, reason: diag });
                                        return;
                                    }
                                    match client.current_user() {
                                        Ok((uid, name)) => {
                                            let message = if lang.is_ru() {
                                                format!("Вы вошли в ВК Музыку как {name} (ID {uid}).")
                                            } else {
                                                format!("Signed in to VK Music as {name} (ID {uid}).")
                                            };
                                            let _ = tx_bg.send(VerifyMsg::Ok {
                                                session: client.session,
                                                message,
                                            });
                                        }
                                        Err(e) => {
                                            let _ = tx_bg.send(VerifyMsg::Retry {
                                                fingerprint: fp,
                                                reason: format!("users.get: {e:?}"),
                                            });
                                        }
                                    }
                                });
                            }
                        }
                    }
                }
                Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                    final_result = Some(Err(lang.text("Вход отменён.", "Sign-in cancelled.").into()));
                    *control_flow = ControlFlow::Exit;
                }
                _ => {}
            }
        });

        drop(webview.take());
        drop(web_context);
        for _ in 0..5 {
            if std::fs::remove_dir_all(&profile_dir).is_ok() || !profile_dir.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(120));
        }
        final_result.unwrap_or_else(|| Err(lang.text("Вход отменён.", "Sign-in cancelled.").into()))
    }
}

#[cfg(windows)]
pub use win::run;

#[cfg(not(windows))]
pub fn run(_profile_dir: std::path::PathBuf, _lang: crate::locale::Lang) -> Result<String, String> {
    Err("WebView2 sign-in is available on Windows only. Use :vk-login-manual.".into())
}
