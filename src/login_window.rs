//! Native Windows WebView2 sign-in window (`--vk-login-window <profile_dir>`).
//! Shows the official `https://vk.ru/` login page (QR code, phone/password, 2FA, passkey, captcha)
//! and reads `remixsid` (+ `p`) directly via `WebView::cookies_for_url`, never touching the user's browser.

#[cfg(windows)]
mod win {
    use crate::api::VkClient;
    use crate::credentials::{self, Auth, Session, validate_secret_value};
    use crate::locale::Lang;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use tao::dpi::LogicalSize;
    use tao::event::{Event, StartCause, WindowEvent};
    use tao::event_loop::{ControlFlow, EventLoop};
    use tao::window::WindowBuilder;
    use wry::{WebContext, WebViewBuilder};

    const POLL_INTERVAL: Duration = Duration::from_millis(800);
    const MAX_LIFETIME: Duration = Duration::from_secs(300);

    enum VerifyMsg {
        Ok { session: Session, message: String },
        Rejected(String),
    }

    pub fn run(profile_dir: PathBuf, lang: Lang) -> Result<String, String> {
        let _ = std::fs::create_dir_all(&profile_dir);
        let event_loop = EventLoop::new();
        let title = lang.text("Вход в ВК Музыку — honeyamp", "VK Music Sign-In — honeyamp");
        let window = WindowBuilder::new()
            .with_title(title)
            .with_inner_size(LogicalSize::new(480.0, 740.0))
            .build(&event_loop)
            .map_err(|e| format!("Cannot create sign-in window: {e}"))?;

        let mut web_context = WebContext::new(Some(profile_dir.clone()));
        let webview = WebViewBuilder::new_with_web_context(&mut web_context)
            .with_url("https://vk.ru/")
            .build(&window)
            .map_err(|e| {
                let _ = std::fs::remove_dir_all(&profile_dir);
                format!("Cannot open WebView2: {e}")
            })?;

        let started = Instant::now();
        let mut next_poll = Instant::now() + Duration::from_secs(1);
        let mut last_tried_sid = String::new();
        let (tx, rx) = mpsc::channel::<VerifyMsg>();
        let mut pending = false;

        let mut webview = Some(webview);
        let mut final_result: Option<Result<String, String>> = None;

        // Keep `run_return` instead of `run` so we clean up the temp WebView2 profile directory.
        use tao::platform::run_return::EventLoopExtRunReturn;
        let mut event_loop = event_loop;
        event_loop.run_return(|event, _, control_flow| {
            *control_flow = ControlFlow::WaitUntil(next_poll.min(started + MAX_LIFETIME));

            if let Ok(msg) = rx.try_recv() {
                pending = false;
                match msg {
                    VerifyMsg::Ok { session, message } => {
                        match credentials::save(&session) {
                            Ok(()) => {
                                final_result = Some(Ok(message));
                            }
                            Err(err) => {
                                final_result = Some(Err(err));
                            }
                        }
                        *control_flow = ControlFlow::Exit;
                        return;
                    }
                    VerifyMsg::Rejected(sid) => {
                        last_tried_sid = sid;
                    }
                }
            }

            if started.elapsed() >= MAX_LIFETIME {
                final_result = Some(Err(
                    lang.text("Время ожидания входа истекло.", "Sign-in timed out.").into()
                ));
                *control_flow = ControlFlow::Exit;
                return;
            }

            match event {
                Event::NewEvents(StartCause::ResumeTimeReached { .. } | StartCause::WaitCancelled { .. } | StartCause::Poll) => {
                    if !pending
                        && Instant::now() >= next_poll
                        && let Some(ref view) = webview
                    {
                        next_poll = Instant::now() + POLL_INTERVAL;
                        if let Ok(cookies) = view.cookies_for_url("https://vk.ru/") {
                            let mut remixsid = None;
                            let mut p_cookie = None;
                            for c in cookies {
                                match c.name() {
                                    "remixsid" if validate_secret_value(c.value(), 512) => {
                                        remixsid = Some(c.value().to_owned());
                                    }
                                    "p" if validate_secret_value(c.value(), 512) => {
                                        p_cookie = Some(c.value().to_owned());
                                    }
                                    _ => {}
                                }
                            }
                            if let Some(sid) = remixsid
                                && sid != last_tried_sid
                            {
                                pending = true;
                                let tx_bg = tx.clone();
                                let p_bg = p_cookie;
                                let sid_bg = sid.clone();
                                std::thread::spawn(move || {
                                    let session = Session {
                                        auth: Auth::WebCookies {
                                            remixsid: sid_bg.clone(),
                                            p: p_bg,
                                            user_agent: None,
                                        },
                                        user_id: None,
                                        web_token: None,
                                        token_expires_at: None,
                                    };
                                    let mut client = VkClient { session, lang };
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
                                        Err(_) => {
                                            let _ = tx_bg.send(VerifyMsg::Rejected(sid_bg));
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
        // Briefly retry cleanup because WebView2 releases profile files asynchronously.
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
