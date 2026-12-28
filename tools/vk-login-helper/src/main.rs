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
    use tao::window::{Window, WindowBuilder};
    use wry::{WebContext, WebViewBuilder};

    const POLL_INTERVAL: Duration = Duration::from_millis(750);
    const SETTLE_WAIT: Duration = Duration::from_secs(3);
    const QUICK_SETTLE: Duration = Duration::from_millis(700);
    const COOKIE_KEYS: &[&str] = &["remixsid", "p", "l", "remixnsid"];

    const TITLE_SIGN_IN: &str = "Вход в ВК для honeyamp — войдите в аккаунт";
    const TITLE_WAIT_PL: &str = "Вход в ВК для honeyamp — получена remixsid, жду p/l…";
    const TITLE_READY: &str = "Вход в ВК для honeyamp — скопируйте куки";

    // Floating always-on-top toggle pill shown on top-level vk.ru / vk.com pages
    // using pure DOM APIs (no innerHTML, compatible with CSP / Trusted Types).
    const PIN_INIT_SCRIPT: &str = r#"
(function () {
  if (window.top !== window.self) return;
  if (!/(^|\.)vk\.(ru|com)$/i.test(location.hostname)) return;

  var pinned = false;
  var btn = null;

  function applyStyle(el, on) {
    el.textContent = on ? '📌 Закреплено' : '📌 Поверх окон';
    el.title = on ? 'Снять закрепление поверх окон' : 'Закрепить окно поверх всех окон';
    el.style.background = on ? '#1f5f3f' : 'rgba(30, 30, 30, 0.88)';
    el.style.borderColor = on ? '#36a16b' : 'rgba(255, 255, 255, 0.22)';
    el.style.color = on ? '#eafff3' : '#f2f2f2';
  }

  function ensureButton() {
    if (btn && btn.isConnected) return btn;
    var root = document.body || document.documentElement;
    if (!root) return null;
    btn = document.createElement('button');
    btn.id = '__honeyamp_vk_pin_btn';
    btn.type = 'button';
    btn.style.cssText =
      'position:fixed;right:12px;bottom:12px;z-index:2147483647;' +
      'padding:7px 12px;border-radius:999px;border:1px solid rgba(255,255,255,0.22);' +
      'font:600 12px/1.2 "Segoe UI",system-ui,sans-serif;cursor:pointer;' +
      'box-shadow:0 4px 14px rgba(0,0,0,0.45);backdrop-filter:blur(8px);' +
      'transition:background 0.15s,border-color 0.15s,opacity 0.15s;opacity:0.92;';
    btn.onmouseenter = function () { btn.style.opacity = '1'; };
    btn.onmouseleave = function () { btn.style.opacity = '0.92'; };
    btn.onclick = function (e) {
      e.preventDefault();
      e.stopPropagation();
      if (window.ipc) window.ipc.postMessage('toggle_pin');
    };
    applyStyle(btn, pinned);
    root.appendChild(btn);
    if (window.ipc) window.ipc.postMessage('sync_pin');
    return btn;
  }

  window.__setPinned = function (on) {
    pinned = !!on;
    if (btn) applyStyle(btn, pinned);
  };

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', ensureButton, { once: true });
  } else {
    ensureButton();
  }
  window.addEventListener('load', ensureButton, { once: true });
})();
"#;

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
        TogglePin,
        SyncPin,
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

    fn set_window_title(window: &Window, base: &str, pinned: bool) {
        if pinned {
            window.set_title(&format!("{base} · поверх окон"));
        } else {
            window.set_title(base);
        }
    }

    fn sync_pin_js(view: &wry::WebView, pinned: bool) {
        let val = if pinned { "true" } else { "false" };
        let _ = view.evaluate_script(&format!("window.__setPinned && window.__setPinned({val});"));
    }

    fn build_html(found: &BTreeMap<&'static str, FoundCookie>, pinned: bool) -> String {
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
        let pin_class = if pinned { "pin pinned" } else { "pin" };
        let pin_label = if pinned { "📌 Закреплено" } else { "📌 Поверх окон" };
        let pin_title = if pinned {
            "Снять закрепление поверх окон"
        } else {
            "Закрепить окно поверх всех окон"
        };

        format!(
            r#"<!doctype html>
<html lang="ru">
<head>
<meta charset="utf-8">
<style>
  * {{ box-sizing: border-box; font-family: "Segoe UI", system-ui, sans-serif; }}
  body {{ margin: 0; padding: 26px 24px; background: #1e1e1e; color: #f2f2f2; }}
  .head {{ display: flex; align-items: flex-start; justify-content: space-between; gap: 12px; margin-bottom: 6px; }}
  h1 {{ margin: 0; font-size: 22px; font-weight: 700; }}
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
  button.pin {{ padding: 6px 12px; font-size: 12px; border-radius: 999px; }}
  button.pin.pinned {{ background: #1f5f3f; border-color: #36a16b; color: #eafff3; }}
  .actions {{ display: flex; flex-wrap: wrap; gap: 8px; margin-top: 20px; }}
  .primary {{ background: #3b3b3b; border-color: #5b5b5b; }}
  .note {{ margin-top: 18px; color: #9a9a9a; font-size: 12px; line-height: 1.45; }}
</style>
</head>
<body>
  <div class="head">
    <h1>Куки ВК готовы</h1>
    <button id="btn-pin" class="{pin_class}" title="{pin_title}" onclick="send('toggle_pin')">{pin_label}</button>
  </div>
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
  window.__setPinned = function(on) {{
    var btn = document.getElementById('btn-pin');
    if (!btn) return;
    btn.classList.toggle('pinned', !!on);
    btn.textContent = on ? '📌 Закреплено' : '📌 Поверх окон';
    btn.title = on ? 'Снять закрепление поверх окон' : 'Закрепить окно поверх всех окон';
  }};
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
        let mut always_on_top = std::env::args().any(|a| a == "--on-top" || a == "--topmost");

        let profile_dir = temp_profile_dir();
        let _ = std::fs::remove_dir_all(&profile_dir);
        std::fs::create_dir_all(&profile_dir).map_err(|e| format!("Cannot create temp dir: {e}"))?;

        let mut event_loop = EventLoop::new();
        let window = WindowBuilder::new()
            .with_title(TITLE_SIGN_IN)
            .with_inner_size(LogicalSize::new(500.0, 740.0))
            .with_always_on_top(always_on_top)
            .build(&event_loop)
            .map_err(|e| format!("Cannot create window: {e}"))?;
        let mut title_base = TITLE_SIGN_IN;
        set_window_title(&window, title_base, always_on_top);

        let (tx, rx) = mpsc::channel::<UiCmd>();
        let mut web_context = WebContext::new(Some(profile_dir.clone()));
        let webview = WebViewBuilder::with_web_context(&mut web_context)
            .with_initialization_script(PIN_INIT_SCRIPT)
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
                } else if body == "toggle_pin" {
                    let _ = tx.send(UiCmd::TogglePin);
                } else if body == "sync_pin" {
                    let _ = tx.send(UiCmd::SyncPin);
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
                    UiCmd::Copy(key) if showing_copy_ui => {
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
                    UiCmd::Recheck if showing_copy_ui => {
                        if let Some(view) = webview.as_ref() {
                            let latest = collect_cookies(view);
                            if !latest.is_empty() {
                                captured = latest;
                            }
                            let _ = view.load_html(&build_html(&captured, always_on_top));
                        }
                    }
                    UiCmd::OpenVk if showing_copy_ui => {
                        showing_copy_ui = false;
                        sid_first_seen = None;
                        title_base = TITLE_SIGN_IN;
                        set_window_title(&window, title_base, always_on_top);
                        if let Some(view) = webview.as_ref() {
                            let _ = view.load_url("https://vk.ru/");
                        }
                        next_poll = Instant::now() + POLL_INTERVAL;
                    }
                    UiCmd::TogglePin => {
                        always_on_top = !always_on_top;
                        window.set_always_on_top(always_on_top);
                        set_window_title(&window, title_base, always_on_top);
                        if let Some(view) = webview.as_ref() {
                            sync_pin_js(view, always_on_top);
                        }
                    }
                    UiCmd::SyncPin => {
                        if let Some(view) = webview.as_ref() {
                            sync_pin_js(view, always_on_top);
                        }
                    }
                    UiCmd::Close if showing_copy_ui => {
                        *control_flow = ControlFlow::Exit;
                        return;
                    }
                    _ => {}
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
                                title_base = TITLE_READY;
                                set_window_title(&window, title_base, always_on_top);
                                let _ = view.load_html(&build_html(&captured, always_on_top));
                            } else {
                                title_base = TITLE_WAIT_PL;
                                set_window_title(&window, title_base, always_on_top);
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
