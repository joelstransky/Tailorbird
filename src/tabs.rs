use tao::{
    dpi::{LogicalPosition, LogicalSize, Position, Size},
    event_loop::EventLoopProxy,
    window::Window,
};
use wry::{NewWindowResponse, PageLoadEvent, Rect, WebView, WebViewBuilder};
#[cfg(target_os = "windows")]
use wry::{WebViewBuilderExtWindows, WebViewExtWindows};

use crate::html::{
    prepare_hitlist_html, prepare_settings_html_with_anchor, prepare_welcome_html,
    sanitize_primary_color, DEFAULT_PRIMARY_COLOR, MOCK_JOB_HTML,
};
use crate::ipc::{AppEvent, IpcMessage, TabInfo, GLOBAL_SHORTCUTS_SCRIPT};
use crate::prospect::load_stored_data;
use crate::url::{extract_settings_anchor, is_hitlist_url, is_settings_url, unwrap_safety_url};

pub const WINDOW_HOOKS_SCRIPT: &str = r#"(function() {
    if (window.__TAILORBIRD_WINDOW_HOOKS_INSTALLED__) return;
    window.__TAILORBIRD_WINDOW_HOOKS_INSTALLED__ = true;

    function unwrapUrl(dest) {
        if (!dest) return '';
        if (dest.includes('linkedin.com/safety/go') && dest.includes('url=')) {
            try {
                const parsed = new URL(dest, window.location.href);
                const real = parsed.searchParams.get('url');
                if (real) return real;
            } catch(e) {}
        }
        return dest;
    }

    function openInTailorbird(destUrl) {
        if (!destUrl || destUrl === 'about:blank') return;
        const clean = unwrapUrl(destUrl);
        // Do not open empty safety/go placeholders without url parameter
        if (clean.includes('linkedin.com/safety/go') && !clean.includes('url=')) {
            return;
        }
        if (window.ipc && typeof window.ipc.postMessage === 'function') {
            window.ipc.postMessage(JSON.stringify({
                action: "OPEN_NEW_TAB",
                url: clean
            }));
        }
    }

    // Intercept window.open so async handlers (e.g. LinkedIn's Apply button popup blocker bypass)
    // can set win.location.href or win.location.replace without failing or losing the destination URL
    const originalWindowOpen = window.open;
    window.open = function(url, target, features) {
        const initialUrl = url ? String(url).trim() : '';

        if (initialUrl && initialUrl !== 'about:blank') {
            openInTailorbird(initialUrl);
        }

        const winProxy = {
            closed: false,
            name: target || '',
            opener: window,
            focus: function() {},
            blur: function() {},
            close: function() { this.closed = true; },
            postMessage: function() {},
            location: {
                _href: initialUrl,
                set href(newVal) {
                    this._href = newVal;
                    openInTailorbird(newVal);
                },
                get href() {
                    return this._href;
                },
                replace: function(newVal) {
                    this.href = newVal;
                },
                assign: function(newVal) {
                    this.href = newVal;
                },
                toString: function() {
                    return this._href;
                }
            },
            document: {
                write: function() {},
                writeln: function() {},
                close: function() {}
            }
        };

        return winProxy;
    };

    // Auto-unwrap safety/go on any link clicks
    document.addEventListener('click', function(e) {
        const a = e.target.closest('a');
        if (a && a.href && a.href.includes('linkedin.com/safety/go') && a.href.includes('url=')) {
            const clean = unwrapUrl(a.href);
            if (clean && clean !== a.href) {
                a.href = clean;
            }
        }
    }, true);

    // Detect external website favicon from <link rel="icon">
    function detectFavicon() {
        try {
            if (!window.location.protocol.startsWith('http')) return;
            const link = document.querySelector('link[rel~="icon"], link[rel="shortcut icon"], link[rel="apple-touch-icon"]');
            let iconUrl = '';
            if (link && link.href) {
                iconUrl = link.href;
            }
            if (iconUrl && window.ipc && typeof window.ipc.postMessage === 'function') {
                window.ipc.postMessage(JSON.stringify({
                    action: "TAB_FAVICON_DETECTED",
                    favicon: iconUrl
                }));
            }
        } catch(_) {}
    }

    window.__TB_DETECT_FAVICON = detectFavicon;

    if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', detectFavicon);
    } else {
        detectFavicon();
    }
})();"#;

pub struct BrowserTab {
    pub id: usize,
    pub title: String,
    pub url: String,
    pub webview: WebView,
    pub is_search: bool,
    pub favicon: Option<String>,
}

pub struct TabFactory {
    tab_init_script: String,
    proxy: EventLoopProxy<AppEvent>,
}

impl TabFactory {
    pub fn new(initial_context_script: &str, proxy: EventLoopProxy<AppEvent>) -> Self {
        let tab_init_script = format!(
            "{}\n{}\n{}",
            initial_context_script, WINDOW_HOOKS_SCRIPT, GLOBAL_SHORTCUTS_SCRIPT
        );
        Self {
            tab_init_script,
            proxy,
        }
    }

    pub fn make_tab_webview(
        &self,
        win: &Window,
        env_source: &WebView,
        tab_id: usize,
        url: &str,
        bounds: Rect,
        visible: bool,
    ) -> Result<WebView, Box<dyn std::error::Error>> {
        let _ = env_source;
        let is_mock = url == "local://mock";
        let is_welcome = url == "local://welcome";
        let is_hitlist = is_hitlist_url(url);
        let is_settings = is_settings_url(url);
        let settings_anchor = extract_settings_anchor(url);

        let proxy_title = self.proxy.clone();
        let proxy_load = self.proxy.clone();
        let proxy_new_win = self.proxy.clone();
        let proxy_ipc = self.proxy.clone();

        let builder = WebViewBuilder::new();
        #[cfg(target_os = "windows")]
        let builder = builder.with_environment(env_source.environment());
        #[cfg(target_os = "macos")]
        let builder = builder.with_user_agent(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.2 Safari/605.1.15",
        );
        let builder = builder
            .with_bounds(bounds)
            .with_background_color((11, 13, 19, 255)) // #0B0D13 match welcome/dark canvas
            .with_visible(visible)
            .with_devtools(cfg!(debug_assertions))
            .with_initialization_script(&self.tab_init_script)
            .with_new_window_req_handler(move |target_url, _features| {
                println!(
                    "[Tailorbird Tab #{}] New window requested for URL: {}",
                    tab_id, target_url
                );

                // If it's LinkedIn's placeholder safety/go without destination url, suppress it
                if target_url.contains("linkedin.com/safety/go") && !target_url.contains("url=") {
                    println!(
                        "[Tailorbird Tab #{}] Suppressed empty LinkedIn safety/go placeholder: {}",
                        tab_id, target_url
                    );
                    return NewWindowResponse::Deny;
                }

                let actual_url = unwrap_safety_url(&target_url);
                let _ = proxy_new_win.send_event(AppEvent::TabNewWindowRequest {
                    tab_id,
                    url: actual_url,
                });
                NewWindowResponse::Deny
            })
            .with_document_title_changed_handler(move |title| {
                let _ = proxy_title.send_event(AppEvent::TabTitleChanged { id: tab_id, title });
            })
            .with_on_page_load_handler(move |event, page_url| {
                if let PageLoadEvent::Finished = event {
                    let _ = proxy_load.send_event(AppEvent::TabPageLoaded {
                        id: tab_id,
                        url: page_url,
                    });
                }
            })
            .with_ipc_handler(move |req| {
                let Ok(msg) = serde_json::from_str::<IpcMessage>(req.body()) else {
                    return;
                };
                let _ = proxy_ipc.send_event(AppEvent::TabIpc {
                    tab_id,
                    msg: Box::new(msg),
                });
            });

        let webview = if is_mock {
            builder.with_html(MOCK_JOB_HTML).build_as_child(win)?
        } else if is_welcome {
            let html = prepare_welcome_html();
            builder.with_html(&html).build_as_child(win)?
        } else if is_hitlist {
            let stored = load_stored_data();
            let html = prepare_hitlist_html(&stored.hit_list, &stored.mcp_reverts.outreach);
            builder.with_html(&html).build_as_child(win)?
        } else if is_settings {
            let stored = load_stored_data();
            let current_color = stored
                .primary_color
                .as_deref()
                .map(sanitize_primary_color)
                .unwrap_or_else(|| DEFAULT_PRIMARY_COLOR.to_string());
            let html = prepare_settings_html_with_anchor(&current_color, settings_anchor);
            builder.with_html(&html).build_as_child(win)?
        } else {
            builder.with_url(url).build_as_child(win)?
        };

        if is_mock {
            let stored = load_stored_data();
            let context_data = serde_json::json!({
                "candidateProfile": stored.candidate_profile,
                "specialFields": stored.special_fields,
            });
            let js = format!(
                "if (window.__UPDATE_TAILORBIRD_CONTEXT_MENU__) {{ window.__UPDATE_TAILORBIRD_CONTEXT_MENU__({}); }}",
                context_data
            );
            let _ = webview.evaluate_script(&js);
        } else if is_hitlist {
            let stored = load_stored_data();
            let data_json =
                serde_json::to_string(&stored.hit_list).unwrap_or_else(|_| "[]".to_string());
            let reverts_json = serde_json::to_string(&stored.mcp_reverts.outreach)
                .unwrap_or_else(|_| "{}".to_string());
            let js = format!(
                "if (window.setHitListData) {{ window.setHitListData({}, {}); }}",
                data_json, reverts_json
            );
            let _ = webview.evaluate_script(&js);
        } else if is_settings {
            let stored = load_stored_data();
            let current_color = stored
                .primary_color
                .as_deref()
                .map(sanitize_primary_color)
                .unwrap_or_else(|| DEFAULT_PRIMARY_COLOR.to_string());
            let anchor_call = if let Some(anc) = settings_anchor {
                format!(
                    " if (window.scrollToSettingsSection) {{ window.scrollToSettingsSection({}); }}",
                    serde_json::to_string(anc).unwrap_or_default()
                )
            } else {
                String::new()
            };
            let js = format!(
                "if (window.setInitialAccentColor) {{ window.setInitialAccentColor({}); }}{}",
                serde_json::to_string(&current_color).unwrap_or_default(),
                anchor_call
            );
            let _ = webview.evaluate_script(&js);
        }

        Ok(webview)
    }
}

pub fn content_bounds(left_width: f64, win_width: f64, win_height: f64, toolbar_height: f64) -> Rect {
    let right_width = (win_width - left_width).max(0.0);
    let target_height = (win_height - toolbar_height).max(0.0);
    Rect {
        position: Position::Logical(LogicalPosition::new(left_width, toolbar_height)),
        size: Size::Logical(LogicalSize::new(right_width, target_height)),
    }
}

pub fn sync_tabs(toolbar_webview: &WebView, tabs: &[BrowserTab], active_id: usize) {
    let info_list: Vec<TabInfo> = tabs
        .iter()
        .map(|t| TabInfo {
            id: t.id,
            title: t.title.clone(),
            url: t.url.clone(),
            is_search: t.is_search,
            favicon: t.favicon.clone(),
        })
        .collect();
    let js = format!(
        "if (window.setTabs) {{ window.setTabs({}, {}); }}",
        serde_json::to_string(&info_list).unwrap_or_else(|_| "[]".to_string()),
        active_id
    );
    let _ = toolbar_webview.evaluate_script(&js);
}

pub fn sync_url(toolbar_webview: &WebView, url: &str) {
    let js = format!(
        "if (window.setUrl) {{ window.setUrl({}); }}",
        serde_json::to_string(url).unwrap_or_default()
    );
    let _ = toolbar_webview.evaluate_script(&js);
}
