//! Standalone Windows WebView2 helper for signing into vk.ru and copying
//! `remixsid`, `p`, `l`, and `remixnsid` directly to the clipboard for honeyamp's
//! sandboxed Wasm VK Music plugin (`session` form).
//! Secret cookie values never enter HTML, JS, logs, stdout, or disk.

#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(windows)]
mod win {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use tao::dpi::LogicalSize;
    use tao::event::{Event, StartCause, WindowEvent};
    use tao::event_loop::{ControlFlow, EventLoop};
    use tao::platform::run_return::EventLoopExtRunReturn;
    use tao::window::WindowBuilder;
    use wry::{WebContext, WebViewBuilder};

    const POLL_INTERVAL: Duration = Duration::from_millis(750);
    const SETTLE_WAIT: Duration = Duration::from_secs(3);
    const QUICK_SETTLE: Duration = Duration::from_millis(700);
    const COOKIE_KEYS: &[&str] = &["remixsid", "p", "l", "remixnsid"];

    #[derive(Clone)]
    struct FoundCookie {
        value: String,
        host: String,
        preferred: bool,
    }

    enum UiCmd {
        Copy(String),
        Recheck,
        OpenVk,
        Close,
    }

    fn valid_cookie_value(val: &str) -> bool {
        !val.is_empty()
            && val.len() <= 2048
            && val.bytes().all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b',' | b';' | b'\\'))
    }

    fn is_vk_domain(domain: &str) -> bool {
        let d = domain.trim_start_matches('.').to_ascii_lowercase();
        d == "vk.ru" || d.ends_with(".vk.ru") || d == "vk.com" || d.ends_with(".vk.com")
    }

    fn is_login_domain(domain: &str) -> bool {
        let d = domain.trim_start_matches('.').to_ascii_lowercase();
        d == "login.vk.ru" || d == "login.vk.com"
    }

    fn collect_cookies(view: &wry::WebView) -> BTreeMap<&'static str, FoundCookie> {
        let mut out: BTreeMap<&'static str, FoundCookie> = BTreeMap::new();
        let Ok(list) = view.cookies() else {
            return out;
        };
        for c in list {
            let domain = c.domain().unwrap_or_default();
            if !is_vk_domain(domain) {
                continue;
            }
            let val = c.value();
            if !valid_cookie_value(val) {
                continue;
            }
            let name = c.name();
            let Some(&key) = COOKIE_KEYS.iter().find(|&&k| k == name) else {
                continue;
            };
            let on_login = is_login_domain(domain);
            let on_ru = domain.to_ascii_lowercase().contains("vk.ru");
            let preferred = match key {
                "p" | "l" => on_login && on_ru,
                _ => on_ru && !on_login,
            };
            let replace = match out.get(key) {
                None => true,
                Some(prev) => preferred && !prev.preferred,
            };
            if replace {
                let host = domain.trim_start_matches('.').to_ascii_lowercase();
                out.insert(key, FoundCookie { value: val.to_owned(), host, preferred });
            }
        }
        out
    }

    fn build_html(found: &BTreeMap<&'static str, FoundCookie>) -> String {
        let labels = [
            ("remixsid", "VK remixsid cookie", true),
            ("p", "VK p cookie", false),
            ("l", "VK l cookie", false),
            ("remixnsid", "VK remixnsid cookie", false),
        ];
        let mut rows = String::new();
        for (key, label, required) in labels {
            let opt = if required { "" } else { " · необязательно" };
            let (status_html, btn_attr) = match found.get(key) {
                Some(entry) => (
                    format!(
                        "<span class=\"ok\">Найдено ({} симв. · {})</span>",
                        entry.value.len(),
                        escape_html(&entry.host)
                    ),
                    "",
                ),
                None => ("<span class=\"miss\">Не найдено</span>".to_owned(), "disabled"),
            };
            rows.push_str(&format!(
                r#"<div class="row">
  <div class="meta">
    <div class="title">{label}<span class="opt">{opt}</span></div>
    <div class="status">{status_html}</div>
  </div>
  <button id="btn-{key}" data-key="{key}" onclick="copyKey('{key}')" {btn_attr}>Скопировать</button>
</div>"#
            ));
        }

        format!(
            r#"<!doctype html>
<html lang="ru">
<head>
<meta charset="utf-8">
<style>
  * {{ box-sizing: border-box; font-family: "Segoe UI", system-ui, sans-serif; }}
  body {{ margin: 0; padding: 28px 24px; background: #1e1e1e; color: #f2f2f2; }}
  h1 {{ margin: 0 0 6px; font-size: 22px; font-weight: 700; }}
  p.sub {{ margin: 0 0 22px; color: #b5b5b5; font-size: 13px; line-height: 1.45; }}
  .row {{
    display: flex; align-items: center; justify-content: space-between; gap: 14px;
    padding: 13px 14px; margin-bottom: 10px;
    background: #272727; border: 1px solid #3a3a3a; border-radius: 10px;
  }}
  .meta {{ min-width: 0; }}
  .title {{ font-size: 14px; font-weight: 600; }}
  .opt {{ font-weight: 400; color: #9a9a9a; font-size: 12px; }}
  .status {{ margin-top: 3px; font-size: 12px; }}
  .ok {{ color: #6ee7a8; }}
  .miss {{ color: #8c8c8c; }}
  button {{
    flex-shrink: 0; padding: 8px 14px; border-radius: 8px;
    border: 1px solid #4a4a4a; background: #333333; color: #f2f2f2;
    font-size: 13px; font-weight: 600; cursor: pointer;
  }}
  button:hover:not(:disabled) {{ background: #414141; }}
  button:disabled {{ opacity: 0.4; cursor: default; }}
  button.copied {{ background: #1f5f3f; border-color: #36a16b; color: #eafff3; }}
  .actions {{ display: flex; flex-wrap: wrap; gap: 8px; margin-top: 20px; }}
  .primary {{ background: #3b3b3b; border-color: #5b5b5b; }}
  .note {{ margin-top: 18px; color: #9a9a9a; font-size: 12px; line-height: 1.45; }}
</style>
</head>
<body>
  <h1>Куки ВК готовы</h1>
  <p class="sub">Нажимайте «Скопировать» и вставляйте значения в соответствующие поля формы «Войти» плагина ВК Музыка в honeyamp.</p>
  {rows}
  <div class="actions">
    <button onclick="send('recheck')">Перепроверить куки</button>
    <button onclick="send('open_vk')">Открыть vk.ru снова</button>
    <button class="primary" onclick="send('close')">Закрыть</button>
  </div>
  <p class="note">Значения не отображаются на экране, никуда не отправляются и не сохраняются на диск. После закрытия окна временный профиль WebView2 будет удалён.</p>
<script>
  function send(cmd) {{ if (window.ipc) window.ipc.postMessage(cmd); }}
  function copyKey(key) {{ send('copy:' + key); }}
  window.__markCopied = function(key) {{
    var btn = document.getElementById('btn-' + key);
    if (!btn) return;
    btn.classList.add('copied');
    btn.textContent = 'Скопировано ✓';
    setTimeout(function() {{
      btn.classList.remove('copied');
      btn.textContent = 'Скопировать';
    }}, 1600);
  }};
  window.__markError = function(key) {{
    var btn = document.getElementById('btn-' + key);
    if (!btn) return;
    btn.textContent = 'Ошибка буфера';
    setTimeout(function() {{ btn.textContent = 'Скопировать'; }}, 1800);
  }};
</script>
</body>
</html>"#
        )
    }

    fn escape_html(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    }

    fn temp_profile_dir() -> PathBuf {
        std::env::temp_dir().join(format!("vk-login-helper-{}", std::process::id()))
    }

    fn cleanup_dir(dir: &std::path::Path) {
        for _ in 0..6 {
            if std::fs::remove_dir_all(dir).is_ok() || !dir.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(120));
        }
    }

    pub fn run() -> Result<(), String> {
        let profile_dir = temp_profile_dir();
        let _ = std::fs::remove_dir_all(&profile_dir);
        std::fs::create_dir_all(&profile_dir).map_err(|e| format!("Cannot create temp dir: {e}"))?;

        let mut event_loop = EventLoop::new();
        let window = WindowBuilder::new()
            .with_title("Вход в ВК для honeyamp — войдите в аккаунт")
            .with_inner_size(LogicalSize::new(500.0, 740.0))
            .build(&event_loop)
            .map_err(|e| format!("Cannot create window: {e}"))?;

        let (tx, rx) = mpsc::channel::<UiCmd>();
        let mut web_context = WebContext::new(Some(profile_dir.clone()));
        let webview = WebViewBuilder::with_web_context(&mut web_context)
            .with_ipc_handler(move |req: wry::http::Request<String>| {
                let body = req.body();
                if let Some(key) = body.strip_prefix("copy:")
                    && COOKIE_KEYS.contains(&key)
                {
                    let _ = tx.send(UiCmd::Copy(key.to_owned()));
                } else if body == "recheck" {
                    let _ = tx.send(UiCmd::Recheck);
                } else if body == "open_vk" {
                    let _ = tx.send(UiCmd::OpenVk);
                } else if body == "close" {
                    let _ = tx.send(UiCmd::Close);
                }
            })
            .with_url("https://vk.ru/")
            .build(&window)
            .map_err(|e| {
                cleanup_dir(&profile_dir);
                format!("Cannot open WebView2: {e}")
            })?;

        let mut webview = Some(webview);
        let mut captured: BTreeMap<&'static str, FoundCookie> = BTreeMap::new();
        let mut showing_copy_ui = false;
        let mut sid_first_seen: Option<Instant> = None;
        let mut next_poll = Instant::now() + POLL_INTERVAL;

        event_loop.run_return(|event, _, control_flow| {
            *control_flow = ControlFlow::WaitUntil(next_poll);

            while let Ok(cmd) = rx.try_recv() {
                match cmd {
                    UiCmd::Copy(key) => {
                        if let (Some(entry), Some(view)) = (captured.get(key.as_str()), webview.as_ref()) {
                            let ok = clipboard_win::set_clipboard_string(&entry.value).is_ok();
                            let js = if ok {
                                format!("window.__markCopied && window.__markCopied('{key}');")
                            } else {
                                format!("window.__markError && window.__markError('{key}');")
                            };
                            let _ = view.evaluate_script(&js);
                        }
                    }
                    UiCmd::Recheck => {
                        if let Some(view) = webview.as_ref() {
                            let latest = collect_cookies(view);
                            if !latest.is_empty() {
                                captured = latest;
                            }
                            let _ = view.load_html(&build_html(&captured));
                        }
                    }
                    UiCmd::OpenVk => {
                        showing_copy_ui = false;
                        sid_first_seen = None;
                        window.set_title("Вход в ВК для honeyamp — войдите в аккаунт");
                        if let Some(view) = webview.as_ref() {
                            let _ = view.load_url("https://vk.ru/");
                        }
                        next_poll = Instant::now() + POLL_INTERVAL;
                    }
                    UiCmd::Close => {
                        *control_flow = ControlFlow::Exit;
                        return;
                    }
                }
            }

            match event {
                Event::NewEvents(StartCause::ResumeTimeReached { .. }) if !showing_copy_ui => {
                    next_poll = Instant::now() + POLL_INTERVAL;
                    if let Some(view) = webview.as_ref() {
                        let latest = collect_cookies(view);
                        if latest.contains_key("remixsid") {
                            let first = *sid_first_seen.get_or_insert_with(Instant::now);
                            let has_pl = latest.contains_key("p") || latest.contains_key("l");
                            let wait = if has_pl { QUICK_SETTLE } else { SETTLE_WAIT };
                            if first.elapsed() >= wait {
                                captured = latest;
                                showing_copy_ui = true;
                                window.set_title("Вход в ВК для honeyamp — скопируйте куки");
                                let _ = view.load_html(&build_html(&captured));
                            } else {
                                window.set_title("Вход в ВК для honeyamp — получена remixsid, жду p/l…");
                            }
                        }
                    }
                }
                Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                    *control_flow = ControlFlow::Exit;
                }
                _ => {}
            }
        });

        drop(webview.take());
        drop(web_context);
        cleanup_dir(&profile_dir);
        Ok(())
    }
}

#[cfg(windows)]
fn main() {
    let _ = win::run();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("vk-login-helper is Windows-only (WebView2).");
    std::process::exit(1);
}
