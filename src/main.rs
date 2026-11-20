#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autofill;
mod mcp;
mod prospect;
mod resume;

use std::sync::{Arc, Mutex};
use tao::{
    dpi::{LogicalPosition, LogicalSize, Position, Size},
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    window::{Icon, Theme, WindowBuilder},
};

#[cfg(target_os = "windows")]
use tao::platform::windows::WindowExtWindows;
use wry::{NewWindowResponse, PageLoadEvent, Rect, WebView, WebViewBuilder};
#[cfg(target_os = "windows")]
use wry::{WebViewBuilderExtWindows, WebViewExtWindows};

use crate::autofill::{generate_autofill_script, generate_context_menu_script, CandidateProfile};
use crate::mcp::{McpManager, DEFAULT_MCP_PORT};
use crate::prospect::{load_stored_data, save_stored_data, AppData, Prospect, SearchCriteria};
use crate::resume::{load_resume_text, parse_work_history, WorkHistoryEntry};
use base64::Engine;

const LEFT_PANE_WIDTH: f64 = 420.0;
const TOOLBAR_HEIGHT: f64 = 78.0;
const DEFAULT_WINDOW_WIDTH: f64 = 1280.0;
const DEFAULT_WINDOW_HEIGHT: f64 = 750.0;

// Embedded icon bytes for window title bar and taskbar
const ICON_RGBA: &[u8] = include_bytes!("assets/icon_32.rgba");

// Embedded HTML assets for zero-dependency standalone execution
const LEFT_PANE_HTML: &str = include_str!("assets/left_pane.html");
const TOOLBAR_HTML: &str = include_str!("assets/toolbar.html");
const MOCK_JOB_HTML: &str = include_str!("assets/mock_job_page.html");
const HITLIST_HTML: &str = include_str!("assets/hitlist.html");
const SETTINGS_HTML: &str = include_str!("assets/settings.html");
const WELCOME_HTML: &str = include_str!("assets/welcome.html");

const DEFAULT_PRIMARY_COLOR: &str = "#818CF8";
const MAX_ATTACHMENT_BYTES: u64 = 15 * 1024 * 1024; // 15 MB

fn is_valid_hex_color(color: &str) -> bool {
    let bytes = color.as_bytes();
    bytes.len() == 7
        && bytes[0] == b'#'
        && bytes[1..].iter().all(|b| b.is_ascii_hexdigit())
}

fn sanitize_primary_color(color: &str) -> String {
    let trimmed = color.trim();
    if is_valid_hex_color(trimmed) {
        trimmed.to_string()
    } else {
        DEFAULT_PRIMARY_COLOR.to_string()
    }
}

fn json_for_html_script(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for ch in json.chars() {
        match ch {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            _ => out.push(ch),
        }
    }
    out
}

fn is_local_url(url: &str) -> bool {
    url.starts_with("local://")
}

fn is_hitlist_url(url: &str) -> bool {
    url == "local://roster" || url == "local://hitlist"
}

fn is_settings_url(url: &str) -> bool {
    url == "local://settings" || url.starts_with("local://settings#")
}

fn has_http_scheme(url: &str) -> bool {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn can_access_hitlist(tab_url: Option<&str>) -> bool {
    tab_url.map(is_hitlist_url).unwrap_or(false)
}

fn can_set_primary_color(tab_url: Option<&str>) -> bool {
    tab_url.map(is_settings_url).unwrap_or(false)
}

fn can_copy_to_clipboard(tab_url: Option<&str>) -> bool {
    tab_url.map(is_local_url).unwrap_or(false)
}

fn is_allowed_open_new_tab(tab_url: Option<&str>, target_url: &str) -> bool {
    let trimmed = target_url.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("about:blank") {
        return false;
    }
    if tab_url.map(is_local_url).unwrap_or(false) {
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("javascript:")
            || lower.starts_with("data:")
            || lower.starts_with("vbscript:")
            || lower.starts_with("file:")
        {
            return false;
        }
        let formatted = format_input_to_url(trimmed);
        has_http_scheme(&formatted) || is_local_url(&formatted)
    } else {
        has_http_scheme(trimmed)
    }
}

fn sanitize_scraped_data(data: ScrapedData) -> Option<ScrapedData> {
    let url = data.url.trim();
    if url.is_empty() || url.len() > 2048 || (!has_http_scheme(url) && !is_local_url(url)) {
        return None;
    }
    let job_title: String = data.job_title.trim().chars().take(120).collect();
    let company: String = data.company.trim().chars().take(80).collect();
    Some(ScrapedData {
        url: url.to_string(),
        job_title,
        company,
    })
}

fn load_attachment_file(path_str: &str, default_name: &str) -> Option<crate::autofill::FilePayload> {
    let trimmed = path_str.trim();
    if trimmed.is_empty() {
        return None;
    }
    let p = std::path::Path::new(trimmed);
    let meta = match std::fs::metadata(p) {
        Ok(m) if m.is_file() => m,
        _ => return None,
    };
    if meta.len() > MAX_ATTACHMENT_BYTES {
        eprintln!(
            "[Tailorbird Host] Skipping attachment {} ({} bytes exceeds {} byte limit)",
            p.display(),
            meta.len(),
            MAX_ATTACHMENT_BYTES
        );
        return None;
    }
    let bytes = match std::fs::read(p) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[Tailorbird Host] Failed to read attachment {}: {}", p.display(), e);
            return None;
        }
    };
    if (bytes.len() as u64) > MAX_ATTACHMENT_BYTES {
        return None;
    }
    let file_name = p
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(default_name)
        .to_string();
    let mime_type = match p
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase()
        .as_str()
    {
        "pdf" => "application/pdf",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "doc" => "application/msword",
        "txt" => "text/plain",
        "md" => "text/markdown",
        _ => "application/octet-stream",
    }
    .to_string();
    let base64_data = base64::prelude::BASE64_STANDARD.encode(&bytes);
    println!(
        "[Tailorbird Host] Loaded attachment: {} ({} bytes)",
        p.display(),
        bytes.len()
    );
    Some(crate::autofill::FilePayload {
        file_name,
        mime_type,
        base64_data,
    })
}

fn extract_settings_anchor(url: &str) -> Option<&str> {
    url.strip_prefix("local://settings#").filter(|s| !s.is_empty())
}

#[cfg(test)]
fn prepare_settings_html(primary_color: &str) -> String {
    prepare_settings_html_with_anchor(primary_color, None)
}

fn prepare_settings_html_with_anchor(primary_color: &str, anchor: Option<&str>) -> String {
    let safe_color = sanitize_primary_color(primary_color);
    let color_json = json_for_html_script(
        &serde_json::to_string(&safe_color).unwrap_or_else(|_| "\"#818CF8\"".to_string()),
    );
    let anchor_script = if let Some(anc) = anchor {
        let anc_json = json_for_html_script(
            &serde_json::to_string(anc).unwrap_or_else(|_| "\"\"".to_string()),
        );
        format!(" window.__INITIAL_SECTION_ANCHOR__ = {};", anc_json)
    } else {
        String::new()
    };
    SETTINGS_HTML.replace(
        "/*__INITIAL_COLOR__*/",
        &format!("window.__INITIAL_ACCENT_COLOR__ = {};{}", color_json, anchor_script),
    )
}

fn prepare_hitlist_html(targets: &[crate::prospect::HitListTarget]) -> String {
    let raw_json = serde_json::to_string(targets).unwrap_or_else(|_| "[]".to_string());
    let data_json = json_for_html_script(&raw_json);
    HITLIST_HTML.replace(
        "/*__INITIAL_DATA__*/",
        &format!("window.__INITIAL_HITLIST_DATA__ = {};", data_json),
    )
}

#[cfg(target_os = "macos")]
fn setup_macos_menu() {
    use muda::{Menu, PredefinedMenuItem, Submenu};
    let app_menu = Submenu::new("Tailorbird", true);
    let _ = app_menu.append(&PredefinedMenuItem::about(None, None));
    let _ = app_menu.append(&PredefinedMenuItem::separator());
    let _ = app_menu.append(&PredefinedMenuItem::hide(None));
    let _ = app_menu.append(&PredefinedMenuItem::hide_others(None));
    let _ = app_menu.append(&PredefinedMenuItem::show_all(None));
    let _ = app_menu.append(&PredefinedMenuItem::separator());
    let _ = app_menu.append(&PredefinedMenuItem::quit(None));

    let edit_menu = Submenu::new("Edit", true);
    let _ = edit_menu.append(&PredefinedMenuItem::undo(None));
    let _ = edit_menu.append(&PredefinedMenuItem::redo(None));
    let _ = edit_menu.append(&PredefinedMenuItem::separator());
    let _ = edit_menu.append(&PredefinedMenuItem::cut(None));
    let _ = edit_menu.append(&PredefinedMenuItem::copy(None));
    let _ = edit_menu.append(&PredefinedMenuItem::paste(None));
    let _ = edit_menu.append(&PredefinedMenuItem::select_all(None));

    let window_menu = Submenu::new("Window", true);
    let _ = window_menu.append(&PredefinedMenuItem::minimize(None));
    let _ = window_menu.append(&PredefinedMenuItem::close_window(None));

    let menu = Menu::new();
    let _ = menu.append(&app_menu);
    let _ = menu.append(&edit_menu);
    let _ = menu.append(&window_menu);
    menu.init_for_nsapp();
    Box::leak(Box::new(menu));
}

fn prepare_left_pane_html(primary_color: &str) -> String {
    let safe_color = sanitize_primary_color(primary_color);
    let color_json = json_for_html_script(
        &serde_json::to_string(&safe_color).unwrap_or_else(|_| "\"#818CF8\"".to_string()),
    );
    LEFT_PANE_HTML
        .replace("/*__PRIMARY_COLOR__*/ #818CF8", &safe_color)
        .replace(
            "let currentPrimaryColor = (window.__INITIAL_PRIMARY_COLOR__)",
            &format!("window.__INITIAL_PRIMARY_COLOR__ = {}; let currentPrimaryColor = (window.__INITIAL_PRIMARY_COLOR__)", color_json),
        )
}

const SCRAPE_PAGE_SCRIPT: &str = r#"(function() {
    try {
        const url = window.location.href;
        const title = document.title || '';
        const hostname = window.location.hostname.toLowerCase();

        const ogTitle = document.querySelector('meta[property="og:title"]')?.content || '';
        const ogSite = document.querySelector('meta[property="og:site_name"]')?.content || '';

        let jobTitle = '';
        let company = '';

        // 1. Check Schema.org / JSON-LD structured data first (highest accuracy)
        try {
            const scripts = document.querySelectorAll('script[type="application/ld+json"]');
            for (const s of scripts) {
                try {
                    const parsed = JSON.parse(s.innerText || s.textContent || '{}');
                    const items = Array.isArray(parsed) ? parsed : (parsed['@graph'] || [parsed]);
                    for (const item of items) {
                        if (item && (item['@type'] === 'JobPosting' || item['@type'] === 'jobPosting')) {
                            if (!jobTitle && item.title) jobTitle = item.title.trim();
                            if (!company && item.hiringOrganization && item.hiringOrganization.name) {
                                company = item.hiringOrganization.name.trim();
                            }
                        }
                    }
                } catch(e) {}
            }
        } catch(e) {}

        // 2. LinkedIn-specific extraction
        if (hostname.includes('linkedin.com')) {
            // Selectors for company on LinkedIn (public & authenticated)
            if (!company) {
                const liCompanyElem = document.querySelector(
                    'a.topcard__org-name-link, ' +
                    '.topcard__flavor--black-link, ' +
                    'a[data-tracking-control-name="public_jobs_topcard-org-name"], ' +
                    '.job-details-jobs-unified-top-card__company-name a, ' +
                    '.job-details-jobs-unified-top-card__company-name, ' +
                    '.jobs-unified-top-card__company-name a, ' +
                    '.jobs-unified-top-card__company-name, ' +
                    '.sub-nav-cta__optional-url, ' +
                    '.topcard__flavor-row a[href*="/company/"], ' +
                    'a[href*="linkedin.com/company/"], ' +
                    '.jobs-company__box .jobs-company__name'
                );
                if (liCompanyElem) {
                    const txt = liCompanyElem.innerText?.trim();
                    if (txt && txt.toLowerCase() !== 'linkedin') {
                        company = txt;
                    }
                }
            }

            // Selectors for job title on LinkedIn
            if (!jobTitle) {
                const liTitleElem = document.querySelector(
                    'h1.top-card-layout__title, ' +
                    'h1.topcard__title, ' +
                    'h1.job-details-jobs-unified-top-card__job-title, ' +
                    '.jobs-unified-top-card__job-title, ' +
                    'h2.top-card-layout__title'
                );
                if (liTitleElem) {
                    jobTitle = liTitleElem.innerText?.trim();
                }
            }

            // Title parsing for LinkedIn: "Company hiring Job Title in Location | LinkedIn"
            const candidateTitle = ogTitle || title;
            const liHiringMatch = candidateTitle.match(/^(.+?)\s+hiring\s+(.+?)(?:\s+in\s+[^|]+)?(?:\s*\|\s*LinkedIn)?$/i);
            if (liHiringMatch) {
                if (!company) company = liHiringMatch[1].trim();
                if (!jobTitle) jobTitle = liHiringMatch[2].trim();
            }

            // Title parsing: "Job Title at Company | LinkedIn"
            const liAtMatch = candidateTitle.match(/^(.+?)\s+at\s+([^|–-]+)/i);
            if (liAtMatch) {
                if (!jobTitle) jobTitle = liAtMatch[1].trim();
                if (!company) company = liAtMatch[2].trim();
            }

            // Fallback from canonical URL: /jobs/view/job-title-at-company-12345
            if (!company || !jobTitle) {
                const canonical = document.querySelector('link[rel="canonical"]')?.href || url;
                const matchSlug = canonical.match(/\/jobs\/view\/([a-zA-Z0-9-]+)-at-([a-zA-Z0-9-]+)-\d+/);
                if (matchSlug) {
                    if (!company) {
                        company = matchSlug[2].split('-').map(w => w.charAt(0).toUpperCase() + w.slice(1)).join(' ');
                    }
                    if (!jobTitle) {
                        jobTitle = matchSlug[1].split('-').map(w => w.charAt(0).toUpperCase() + w.slice(1)).join(' ');
                    }
                }
            }
        }

        // 3. General ATS & DOM element fallbacks
        const ghTitle = document.querySelector('.app-title')?.innerText?.trim();
        const ghCompany = document.querySelector('.company-name')?.innerText?.trim();
        const leverTitle = document.querySelector('.posting-headline h2')?.innerText?.trim();
        const ashbyTitle = document.querySelector('h1')?.innerText?.trim();
        const badgeCompany = document.querySelector('.company-badge')?.innerText?.trim();
        const compElem = document.querySelector('.company-name, .company, [class*="company-name"], [class*="companyName"]')?.innerText?.trim();
        const h1 = document.querySelector('h1')?.innerText?.trim();

        if (!jobTitle) {
            jobTitle = ghTitle || leverTitle || ashbyTitle || h1 || ogTitle || title;
        }

        if (!company) {
            company = badgeCompany || ghCompany || compElem || '';
        }

        // Filter out job board & ATS platform names from company
        const jobBoardPlatforms = [
            'linkedin', 'indeed', 'glassdoor', 'ziprecruiter', 'dice', 'monster', 'careerbuilder', 'simplyhired', 'builtin',
            'greenhouse', 'lever', 'ashby', 'workday', 'rippling', 'workable', 'smartrecruiters', 'bamboohr', 'icims'
        ];
        if (company && jobBoardPlatforms.includes(company.toLowerCase().trim())) {
            company = '';
        }

        // 3b. Extract company slug from Top 9 ATS URL patterns when DOM/JSON-LD omits company name
        if (!company) {
            const pathParts = window.location.pathname.split('/').filter(Boolean);
            const formatSlug = (slug) => slug.replace(/[-_]+/g, ' ').replace(/\b\w/g, c => c.toUpperCase()).trim();
            if (
                hostname.includes('greenhouse.io') ||
                hostname.includes('jobs.lever.co') ||
                hostname.includes('jobs.ashbyhq.com') ||
                hostname.includes('ats.rippling.com') ||
                hostname.includes('apply.workable.com') ||
                hostname.includes('jobs.smartrecruiters.com')
            ) {
                if (pathParts.length > 0 && !['jobs', 'careers', 'embed', 'j'].includes(pathParts[0].toLowerCase())) {
                    company = formatSlug(decodeURIComponent(pathParts[0]));
                }
            } else if (hostname.endsWith('.myworkdayjobs.com') || hostname.endsWith('.bamboohr.com') || hostname.endsWith('.icims.com')) {
                const sub = hostname.split('.')[0].replace(/^(careers-|jobs-)/i, '');
                if (sub && !['www', 'jobs', 'careers', 'apply'].includes(sub.toLowerCase())) {
                    company = formatSlug(sub);
                }
            }
        }

        // If company still empty, check ogSite (only if not a job board platform!)
        if (!company && ogSite && !jobBoardPlatforms.includes(ogSite.toLowerCase().trim())) {
            company = ogSite.trim();
        }

        // 4. Title string splitting heuristics
        if (!company) {
            if (title.includes(' at ')) {
                company = title.split(' at ')[1].split(/[-–|]/)[0].trim();
            } else if (title.includes(' - ')) {
                const parts = title.split(' - ');
                if (parts.length > 1) {
                    if (parts[1].trim().toLowerCase() === jobTitle.toLowerCase()) {
                        company = parts[0].trim();
                    } else if (parts[0].trim().toLowerCase() === jobTitle.toLowerCase()) {
                        company = parts[1].trim();
                    } else {
                        company = parts[0].trim();
                    }
                }
            } else if (title.includes(' | ')) {
                const parts = title.split(' | ');
                if (parts.length > 1) {
                    const first = parts[0].trim();
                    const last = parts[parts.length - 1].trim();
                    if (!jobBoardPlatforms.includes(last.toLowerCase())) {
                        company = last;
                    } else if (!jobBoardPlatforms.includes(first.toLowerCase())) {
                        company = first;
                    }
                }
            }
        }

        // Final sanitation
        if (company && jobBoardPlatforms.includes(company.toLowerCase().trim())) {
            company = '';
        }

        if (jobTitle.includes(' at ')) {
            jobTitle = jobTitle.split(' at ')[0].trim();
        }
        if (jobTitle.includes(' | ')) {
            const p = jobTitle.split(' | ');
            if (jobBoardPlatforms.includes(p[p.length - 1].trim().toLowerCase())) {
                jobTitle = p[0].trim();
            }
        }

        if (window.ipc && typeof window.ipc.postMessage === 'function') {
            window.ipc.postMessage(JSON.stringify({
                action: "RECORD_PAGE_DATA",
                data: {
                    url: url,
                    jobTitle: jobTitle.substring(0, 120),
                    company: company.substring(0, 80)
                }
            }));
        }
    } catch (e) {
        console.error("Tailorbird scrape error:", e);
    }
})();"#;

const WINDOW_HOOKS_SCRIPT: &str = r#"(function() {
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

const GLOBAL_SHORTCUTS_SCRIPT: &str = r#"(function() {
    if (window.__TAILORBIRD_SHORTCUTS_INSTALLED__) return;
    window.__TAILORBIRD_SHORTCUTS_INSTALLED__ = true;

    window.addEventListener('keydown', function(e) {
        const isMac = navigator.platform.toUpperCase().indexOf('MAC') >= 0;
        const cmdOrCtrl = isMac ? e.metaKey : e.ctrlKey;
        const key = e.key ? e.key.toLowerCase() : '';

        // Never intercept standard clipboard and text editing shortcuts
        if (cmdOrCtrl && !e.shiftKey && (key === 'c' || key === 'v' || key === 'x' || key === 'a' || key === 'z')) {
            return;
        }

        // 1. New Tab: Cmd+T / Ctrl+T
        if (cmdOrCtrl && !e.shiftKey && !e.altKey && key === 't') {
            e.preventDefault();
            sendShortcutIpc({ action: 'NEW_TAB' });
            return;
        }

        // 2. Close Tab: Cmd+W / Ctrl+W
        if (cmdOrCtrl && !e.shiftKey && !e.altKey && key === 'w') {
            e.preventDefault();
            sendShortcutIpc({ action: 'CLOSE_ACTIVE_TAB' });
            return;
        }

        // 3. Reload: Cmd+R / Ctrl+R / F5
        if ((cmdOrCtrl && !e.shiftKey && !e.altKey && key === 'r') || e.key === 'F5') {
            e.preventDefault();
            sendShortcutIpc({ action: 'RELOAD' });
            return;
        }

        // 4. Focus Omnibar: Cmd+L / Ctrl+L
        if (cmdOrCtrl && !e.shiftKey && !e.altKey && key === 'l') {
            e.preventDefault();
            sendShortcutIpc({ action: 'FOCUS_OMNIBAR' });
            return;
        }

        // 5. Back: Cmd+[ / Alt+Left
        if ((isMac && e.metaKey && e.key === '[') || (!isMac && e.altKey && e.key === 'ArrowLeft')) {
            e.preventDefault();
            sendShortcutIpc({ action: 'BACK' });
            return;
        }

        // 6. Forward: Cmd+] / Alt+Right
        if ((isMac && e.metaKey && e.key === ']') || (!isMac && e.altKey && e.key === 'ArrowRight')) {
            e.preventDefault();
            sendShortcutIpc({ action: 'FORWARD' });
            return;
        }

        // 7. Tab Cycling: Ctrl+Tab (next) / Ctrl+Shift+Tab (prev)
        if (e.ctrlKey && e.key === 'Tab') {
            e.preventDefault();
            sendShortcutIpc({ action: 'CYCLE_TAB', direction: e.shiftKey ? -1 : 1 });
            return;
        }

        // 8. Jump to Tab 1-9: Cmd+1..9 / Ctrl+1..9
        if (cmdOrCtrl && !e.shiftKey && !e.altKey && e.key >= '1' && e.key <= '9') {
            e.preventDefault();
            const index = parseInt(e.key, 10);
            sendShortcutIpc({ action: 'SWITCH_TAB_BY_INDEX', index: index });
            return;
        }

        // 9. Scrape / Record Prospect: Cmd+Shift+S / Ctrl+Shift+S
        if (cmdOrCtrl && e.shiftKey && key === 's') {
            e.preventDefault();
            sendShortcutIpc({ action: 'SCRAPE_CURRENT_PAGE' });
            return;
        }
    }, true);

    // Guard against macOS WKWebView inserting AppKit function-key Private Use Area glyphs
    // (such as \uF703 NSRightArrowFunctionKey) when pressing Right Arrow at the end of a text input.
    if (navigator.platform.toUpperCase().indexOf('MAC') >= 0) {
        window.addEventListener('beforeinput', function(e) {
            if (e.data && /[\uF700-\uF8FF]/.test(e.data)) {
                e.preventDefault();
            }
        }, true);

        window.addEventListener('keydown', function(e) {
            if (e.defaultPrevented) return;
            if (e.key !== 'ArrowRight' || e.shiftKey || e.metaKey || e.ctrlKey || e.altKey || e.isComposing) return;
            const el = document.activeElement;
            if (!el) return;
            if (el.tagName === 'TEXTAREA' || el.tagName === 'INPUT') {
                try {
                    if (typeof el.selectionStart === 'number' &&
                        el.selectionStart === el.selectionEnd &&
                        el.selectionStart === el.value.length) {
                        e.preventDefault();
                    }
                } catch (_) {}
            }
        }, false);
    }

    function sendShortcutIpc(msg) {
        if (window.ipc && typeof window.ipc.postMessage === 'function') {
            window.ipc.postMessage(JSON.stringify(msg));
        }
    }
})();"#;

fn decode_percent(s: &str) -> String {
    let mut bytes = Vec::new();
    let mut chars = s.bytes();
    while let Some(b) = chars.next() {
        if b == b'%' {
            let h1 = chars.next();
            let h2 = chars.next();
            if let (Some(h1), Some(h2)) = (h1, h2) {
                let hex_str = [h1, h2];
                if let Ok(hex_val) = std::str::from_utf8(&hex_str) {
                    if let Ok(byte_val) = u8::from_str_radix(hex_val, 16) {
                        bytes.push(byte_val);
                        continue;
                    }
                }
                bytes.push(b'%');
                bytes.push(h1);
                bytes.push(h2);
            } else {
                bytes.push(b'%');
                if let Some(h) = h1 { bytes.push(h); }
            }
        } else if b == b'+' {
            bytes.push(b' ');
        } else {
            bytes.push(b);
        }
    }
    String::from_utf8_lossy(&bytes).to_string()
}

fn unwrap_safety_url(url: &str) -> String {
    if url.contains("linkedin.com/safety/go") && url.contains("url=") {
        if let Some(pos) = url.find("url=") {
            let rest = &url[pos + 4..];
            let end = rest.find('&').unwrap_or(rest.len());
            let encoded = &rest[..end];
            let decoded = decode_percent(encoded);
            if decoded.starts_with("http://") || decoded.starts_with("https://") {
                return decoded;
            }
        }
    }
    url.to_string()
}

#[derive(Debug)]
enum AppEvent {
    CreateTab { url: String, activate: bool },
    SwitchTab { id: usize },
    CloseTab { id: usize },
    CloseActiveTab,
    FocusOmnibar,
    FocusActiveTab,
    CycleTab { direction: i32 },
    SwitchTabByIndex { index: usize },
    TabTitleChanged { id: usize, title: String },
    TabFaviconChanged { id: usize, favicon: String },
    TabPageLoaded { id: usize, url: String },
    NavigateActiveTab { url: String },
    RunSearch { query: String },
    SetLeftWidth { width: f64 },
    SetPrimaryColor { color: String },
    ScrapeCurrentPage,
    ResumeImported { result: Result<Vec<WorkHistoryEntry>, String> },
    ExportProspectsCsv { csv: String },
    McpStateChanged { reload_data: bool },
    Back,
    Forward,
    Reload,
    Home,
}

#[derive(Debug, Clone, serde::Serialize)]
struct TabInfo {
    id: usize,
    title: String,
    url: String,
    #[serde(rename = "isSearch")]
    is_search: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    favicon: Option<String>,
}

struct BrowserTab {
    id: usize,
    title: String,
    url: String,
    webview: WebView,
    is_search: bool,
    favicon: Option<String>,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, serde::Deserialize)]
#[serde(tag = "action")]
enum IpcMessage {
    #[serde(rename = "AUTOFILL")]
    Autofill { data: CandidateProfile },
    #[serde(rename = "NAVIGATE")]
    Navigate { url: String },
    #[serde(rename = "RUN_SEARCH")]
    RunSearch { query: String },
    #[serde(rename = "BACK")]
    Back,
    #[serde(rename = "FORWARD")]
    Forward,
    #[serde(rename = "RELOAD")]
    Reload,
    #[serde(rename = "HOME")]
    Home,
    #[serde(rename = "PICK_RESUME_FILE")]
    PickResumeFile,
    #[serde(rename = "PICK_COVER_LETTER_FILE")]
    PickCoverLetterFile,
    #[serde(rename = "IMPORT_RESUME")]
    ImportResume { source: String },
    #[serde(rename = "SCRAPE_CURRENT_PAGE")]
    ScrapeCurrentPage,
    #[serde(rename = "RECORD_PAGE_DATA")]
    RecordPageData { data: ScrapedData },
    #[serde(rename = "START_RESIZE")]
    StartResize,
    #[serde(rename = "SET_LEFT_WIDTH")]
    SetLeftWidth { width: f64 },
    #[serde(rename = "SWITCH_TAB")]
    SwitchTab { id: usize },
    #[serde(rename = "CLOSE_TAB")]
    CloseTab { id: usize },
    #[serde(rename = "NEW_TAB")]
    NewTab {
        #[serde(default)]
        url: Option<String>,
    },
    #[serde(rename = "SAVE_DATA")]
    SaveData {
        #[serde(rename = "candidateProfile")]
        candidate_profile: Option<CandidateProfile>,
        #[serde(rename = "resumeSource")]
        resume_source: String,
        #[serde(default, rename = "coverLetterSource")]
        cover_letter_source: String,
        #[serde(rename = "workHistory")]
        work_history: Vec<WorkHistoryEntry>,
        #[serde(default, rename = "specialFields")]
        special_fields: Vec<crate::prospect::SpecialField>,
        prospects: Vec<Prospect>,
        #[serde(rename = "searchCriteria")]
        search_criteria: Option<SearchCriteria>,
        #[serde(rename = "splitWidth")]
        split_width: Option<f64>,
        #[serde(default, rename = "drawerStates")]
        drawer_states: Option<std::collections::HashMap<String, bool>>,
        #[serde(default, rename = "primaryColor")]
        primary_color: Option<String>,
    },
    #[serde(rename = "SET_PRIMARY_COLOR")]
    SetPrimaryColor {
        color: String,
    },
    #[serde(rename = "LOAD_DATA")]
    LoadData,
    #[serde(rename = "LOAD_HIT_LIST", alias = "LOAD_OUTREACH_ROSTER")]
    LoadHitList,
    #[serde(rename = "SAVE_HIT_LIST", alias = "SAVE_OUTREACH_ROSTER")]
    SaveHitList {
        #[serde(rename = "hitList", alias = "outreachRoster")]
        hit_list: Vec<crate::prospect::HitListTarget>,
    },
    #[serde(rename = "OPEN_NEW_TAB")]
    OpenNewTab {
        url: String,
    },
    #[serde(rename = "EXPORT_PROSPECTS_CSV")]
    ExportProspectsCsv {
        csv: String,
    },
    #[serde(rename = "CLOSE_ACTIVE_TAB")]
    CloseActiveTab,
    #[serde(rename = "FOCUS_OMNIBAR")]
    FocusOmnibar,
    #[serde(rename = "FOCUS_ACTIVE_TAB")]
    FocusActiveTab,
    #[serde(rename = "CYCLE_TAB")]
    CycleTab { direction: i32 },
    #[serde(rename = "SWITCH_TAB_BY_INDEX")]
    SwitchTabByIndex { index: usize },
    #[serde(rename = "COPY_TO_CLIPBOARD")]
    CopyToClipboard { text: String },
    #[serde(rename = "TAB_FAVICON_DETECTED")]
    TabFaviconDetected { favicon: String },
    #[serde(rename = "SET_MCP_ENABLED")]
    SetMcpEnabled { enabled: bool },
    #[serde(rename = "MCP_UNDO")]
    McpUndo,
}

fn handle_common_shortcut_ipc(
    msg: &IpcMessage,
    proxy: &EventLoopProxy<AppEvent>,
    tab_origin_url: Option<Option<&str>>,
) -> bool {
    match msg {
        IpcMessage::Back => {
            let _ = proxy.send_event(AppEvent::Back);
            true
        }
        IpcMessage::Forward => {
            let _ = proxy.send_event(AppEvent::Forward);
            true
        }
        IpcMessage::Reload => {
            let _ = proxy.send_event(AppEvent::Reload);
            true
        }
        IpcMessage::Home => {
            let _ = proxy.send_event(AppEvent::Home);
            true
        }
        IpcMessage::ScrapeCurrentPage => {
            let _ = proxy.send_event(AppEvent::ScrapeCurrentPage);
            true
        }
        IpcMessage::NewTab { url } => {
            let target_url = match url.as_ref().filter(|u| !u.trim().is_empty() && u.trim() != "about:blank") {
                Some(u) => {
                    if let Some(origin) = tab_origin_url {
                        if !is_allowed_open_new_tab(origin, u) {
                            eprintln!("[Tailorbird Security] Blocked NEW_TAB from {:?} to disallowed URL: {}", origin, u);
                            return true;
                        }
                    }
                    u.clone()
                }
                None => "local://welcome".to_string(),
            };
            let _ = proxy.send_event(AppEvent::CreateTab {
                url: target_url,
                activate: true,
            });
            true
        }
        IpcMessage::CloseActiveTab => {
            let _ = proxy.send_event(AppEvent::CloseActiveTab);
            true
        }
        IpcMessage::FocusOmnibar => {
            let _ = proxy.send_event(AppEvent::FocusOmnibar);
            true
        }
        IpcMessage::FocusActiveTab => {
            let _ = proxy.send_event(AppEvent::FocusActiveTab);
            true
        }
        IpcMessage::CycleTab { direction } => {
            let _ = proxy.send_event(AppEvent::CycleTab { direction: *direction });
            true
        }
        IpcMessage::SwitchTabByIndex { index } => {
            let _ = proxy.send_event(AppEvent::SwitchTabByIndex { index: *index });
            true
        }
        _ => false,
    }
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ScrapedData {
    url: String,
    job_title: String,
    company: String,
}

fn sync_tabs(toolbar_holder: &Arc<Mutex<Option<WebView>>>, tabs: &[BrowserTab], active_id: usize) {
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
    if let Ok(guard) = toolbar_holder.lock() {
        if let Some(ref tb) = *guard {
            let js = format!(
                "if (window.setTabs) {{ window.setTabs({}, {}); }}",
                serde_json::to_string(&info_list).unwrap_or_else(|_| "[]".to_string()),
                active_id
            );
            let _ = tb.evaluate_script(&js);
        }
    }
}

fn sync_url(toolbar_holder: &Arc<Mutex<Option<WebView>>>, url: &str) {
    if let Ok(guard) = toolbar_holder.lock() {
        if let Some(ref tb) = *guard {
            let js = format!(
                "if (window.setUrl) {{ window.setUrl({}); }}",
                serde_json::to_string(url).unwrap_or_default()
            );
            let _ = tb.evaluate_script(&js);
        }
    }
}

#[allow(clippy::arc_with_non_send_sync)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("============================================================");
    println!("  Tailorbird — Dual-Pane Specialized Job-Search Browser");
    println!("============================================================");

    #[cfg(target_os = "macos")]
    setup_macos_menu();

    let mut event_loop_builder = EventLoopBuilder::<AppEvent>::with_user_event();
    let event_loop = event_loop_builder.build();
    let proxy: EventLoopProxy<AppEvent> = event_loop.create_proxy();

    let mut win_builder = WindowBuilder::new()
        .with_title("Tailorbird — Specialized Job Search Browser")
        .with_theme(Some(Theme::Dark))
        .with_inner_size(LogicalSize::new(DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT))
        .with_min_inner_size(LogicalSize::new(760.0, 480.0))
        .with_maximized(true)
        .with_visible(false);

    if let Ok(icon) = Icon::from_rgba(ICON_RGBA.to_vec(), 32, 32) {
        win_builder = win_builder.with_window_icon(Some(icon));
    }

    let window = win_builder.build(&event_loop)?;

    #[cfg(target_os = "windows")]
    let hwnd_raw = window.hwnd();

    #[cfg(target_os = "windows")]
    {
        // Enforce Windows 10/11 immersive dark mode on window frame & title bar immediately
        // 20 = DWMWA_USE_IMMERSIVE_DARK_MODE, 35 = DWMWA_CAPTION_COLOR
        type DwmSetWindowAttrFn = unsafe extern "system" fn(
            isize,
            u32,
            *const std::ffi::c_void,
            u32,
        ) -> i32;

        unsafe {
            use windows_sys::Win32::Foundation::FreeLibrary;
            use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};
            let h_dwm = LoadLibraryA(c"dwmapi.dll".as_ptr() as *const u8);
            if !h_dwm.is_null() {
                let proc = GetProcAddress(h_dwm, c"DwmSetWindowAttribute".as_ptr() as *const u8);
                if let Some(func_ptr) = proc {
                    let func: DwmSetWindowAttrFn = std::mem::transmute(func_ptr);
                    let dark_mode: i32 = 1;
                    let _ = func(
                        hwnd_raw,
                        20, // DWMWA_USE_IMMERSIVE_DARK_MODE
                        &dark_mode as *const _ as *const std::ffi::c_void,
                        std::mem::size_of::<i32>() as u32,
                    );
                    // Dark background caption color 0x00130D0B (COLORREF for #0B0D13)
                    let caption_color: u32 = 0x00130D0B;
                    let _ = func(
                        hwnd_raw,
                        35, // DWMWA_CAPTION_COLOR
                        &caption_color as *const _ as *const std::ffi::c_void,
                        std::mem::size_of::<u32>() as u32,
                    );
                }
                FreeLibrary(h_dwm);
            }
        }
    }

    let initial_inner_size = window.inner_size().to_logical::<f64>(window.scale_factor());
    let init_win_w = if initial_inner_size.width > 0.0 { initial_inner_size.width } else { DEFAULT_WINDOW_WIDTH };
    let init_win_h = if initial_inner_size.height > 0.0 { initial_inner_size.height } else { DEFAULT_WINDOW_HEIGHT };

    // Load persisted app data to restore split width if available
    let initial_app_data = load_stored_data();
    let initial_left_width = initial_app_data.split_width.unwrap_or(LEFT_PANE_WIDTH);
    let initial_data_json = serde_json::to_string(&initial_app_data).unwrap_or_else(|_| "{}".to_string());
    let init_script = format!("window.__INITIAL_DATA__ = {};\n{}", initial_data_json, GLOBAL_SHORTCUTS_SCRIPT);
    let initial_context_script = generate_context_menu_script(
        initial_app_data.candidate_profile.as_ref(),
        &initial_app_data.special_fields,
    );

    // Shared references
    let mcp_manager = Arc::new(McpManager::new(DEFAULT_MCP_PORT));
    let left_wv_holder: Arc<Mutex<Option<WebView>>> = Arc::new(Mutex::new(None));
    let toolbar_wv_holder: Arc<Mutex<Option<WebView>>> = Arc::new(Mutex::new(None));
    let tabs_holder: Arc<Mutex<Vec<BrowserTab>>> = Arc::new(Mutex::new(Vec::new()));
    let active_tab_id_holder = Arc::new(Mutex::new(1usize));
    let next_tab_id_holder = Arc::new(Mutex::new(2usize));

    let left_width_holder = Arc::new(Mutex::new(initial_left_width));
    let window_size_holder = Arc::new(Mutex::new((init_win_w, init_win_h)));
    let scale_factor_holder = Arc::new(Mutex::new(window.scale_factor()));
    let pending_scrape_tab: Arc<Mutex<Option<(usize, std::time::Instant)>>> =
        Arc::new(Mutex::new(None));

    let left_for_ipc = left_wv_holder.clone();
    let left_width_for_ipc = left_width_holder.clone();
    let tabs_for_left = tabs_holder.clone();
    let active_id_for_left = active_tab_id_holder.clone();
    let proxy_for_left = proxy.clone();
    let toolbar_for_left_ipc = toolbar_wv_holder.clone();
    let mcp_for_left_ipc = mcp_manager.clone();
    #[cfg(target_os = "windows")]
    let scale_factor_for_ipc = scale_factor_holder.clone();

    let initial_primary_color = initial_app_data
        .primary_color
        .as_deref()
        .map(sanitize_primary_color)
        .unwrap_or_else(|| DEFAULT_PRIMARY_COLOR.to_string());
    let tb_init_script = format!(
        "window.__INITIAL_PRIMARY_COLOR__ = {};\n{}",
        serde_json::to_string(&initial_primary_color).unwrap_or_default(),
        GLOBAL_SHORTCUTS_SCRIPT
    );
    let prepared_left_html = prepare_left_pane_html(&initial_primary_color);

    // Reusable layout coordinator to update all webview bounds seamlessly
    let layout_coordinator = Arc::new({
        let left_h = left_wv_holder.clone();
        let toolbar_h = toolbar_wv_holder.clone();
        let tabs_h = tabs_holder.clone();
        let active_id_h = active_tab_id_holder.clone();
        let left_w_h = left_width_holder.clone();
        let win_sz_h = window_size_holder.clone();

        move |new_width: Option<f64>| {
            let (win_width, win_height) = *win_sz_h.lock().unwrap();
            let mut cur_lw = *left_w_h.lock().unwrap();
            if let Some(w) = new_width {
                cur_lw = w;
            }

            let min_w = 220.0;
            let max_w = (win_width - 250.0).max(min_w);
            let clamped_lw = cur_lw.clamp(min_w, max_w);
            *left_w_h.lock().unwrap() = clamped_lw;

            let right_width = (win_width - clamped_lw).max(0.0);
            let target_height = (win_height - TOOLBAR_HEIGHT).max(0.0);

            if let Ok(guard) = left_h.lock() {
                if let Some(ref wv) = *guard {
                    let _ = wv.set_bounds(Rect {
                        position: Position::Logical(LogicalPosition::new(0.0, 0.0)),
                        size: Size::Logical(LogicalSize::new(clamped_lw, win_height)),
                    });
                }
            }
            if let Ok(guard) = toolbar_h.lock() {
                if let Some(ref wv) = *guard {
                    let _ = wv.set_bounds(Rect {
                        position: Position::Logical(LogicalPosition::new(clamped_lw, 0.0)),
                        size: Size::Logical(LogicalSize::new(right_width, TOOLBAR_HEIGHT)),
                    });
                }
            }
            if let Ok(guard) = tabs_h.lock() {
                let active_id = *active_id_h.lock().unwrap();
                if let Some(tab) = guard.iter().find(|t| t.id == active_id) {
                    let _ = tab.webview.set_bounds(Rect {
                        position: Position::Logical(LogicalPosition::new(clamped_lw, TOOLBAR_HEIGHT)),
                        size: Size::Logical(LogicalSize::new(right_width, target_height)),
                    });
                }
            }
        }
    });

    // 1. Initialize Left Pane (Control Panel: Profile, Resume/Work History, Prospects, Finder)
    let left_webview = WebViewBuilder::new()
        .with_bounds(Rect {
            position: Position::Logical(LogicalPosition::new(0.0, 0.0)),
            size: Size::Logical(LogicalSize::new(initial_left_width, DEFAULT_WINDOW_HEIGHT)),
        })
        .with_background_color((17, 20, 28, 255)) // #11141C match theme
        .with_initialization_script(&init_script)
        .with_devtools(cfg!(debug_assertions))
        .with_new_window_req_handler({
            let proxy_left = proxy.clone();
            move |url, _features| {
                println!("[Tailorbird Left Pane] New window requested for URL: {}", url);
                if !url.is_empty() && url != "about:blank" {
                    let _ = proxy_left.send_event(AppEvent::CreateTab {
                        url,
                        activate: true,
                    });
                }
                NewWindowResponse::Deny
            }
        })
        .with_html(&prepared_left_html)
        .with_ipc_handler({
            let left_holder = left_for_ipc.clone();
            let tabs_holder = tabs_for_left.clone();
            let active_id_holder = active_id_for_left.clone();
            let proxy_ipc = proxy_for_left.clone();
            let left_w_holder = left_width_for_ipc.clone();
            let toolbar_for_left = toolbar_for_left_ipc.clone();
            let mcp_mgr = mcp_for_left_ipc.clone();
            #[cfg(target_os = "windows")]
            let win_sz_for_ipc = window_size_holder.clone();
            #[cfg(target_os = "windows")]
            let sf_for_ipc = scale_factor_for_ipc.clone();
            #[cfg(target_os = "windows")]
            let hwnd_for_ipc = hwnd_raw;

            move |req| {
                let Ok(msg) = serde_json::from_str::<IpcMessage>(req.body()) else {
                    return;
                };
                if handle_common_shortcut_ipc(&msg, &proxy_ipc, None) {
                    return;
                }
                match msg {
                    IpcMessage::Autofill { mut data } => {
                        println!("[Tailorbird Host] Triggering AUTOFILL for: {}", data.full_name);

                        data.resume_file = load_attachment_file(&data.resume_path, "Resume.pdf");
                        data.cover_letter_file =
                            load_attachment_file(&data.cover_letter_path, "Cover_Letter.pdf");

                        let injection_script = generate_autofill_script(&data);

                        if let Ok(guard) = tabs_holder.lock() {
                            let active_id = *active_id_holder.lock().unwrap();
                            if let Some(tab) = guard.iter().find(|t| t.id == active_id) {
                                if let Err(e) = tab.webview.evaluate_script(&injection_script) {
                                    eprintln!("[Tailorbird Host] Script injection error: {:?}", e);
                                } else {
                                    println!("[Tailorbird Host] Autofill script injected into active tab pane.");
                                }
                            }
                        }
                    }
                    IpcMessage::Navigate { url } => {
                        let _ = proxy_ipc.send_event(AppEvent::NavigateActiveTab { url });
                    }
                    IpcMessage::RunSearch { query } => {
                        let _ = proxy_ipc.send_event(AppEvent::RunSearch { query });
                    }
                    IpcMessage::OpenNewTab { url } => {
                        let _ = proxy_ipc.send_event(AppEvent::CreateTab {
                            url,
                            activate: true,
                        });
                    }
                    IpcMessage::PickResumeFile => {
                        if let Some(file) = rfd::FileDialog::new()
                            .set_title("Select Resume File")
                            .add_filter("Resume / CV Files", &["pdf", "txt", "md", "json", "docx"])
                            .pick_file()
                        {
                            let path_str = file.to_string_lossy().to_string();
                            println!("[Tailorbird Host] Selected resume file: {}", path_str);
                            if let Ok(guard) = left_holder.lock() {
                                if let Some(ref left_wv) = *guard {
                                    let js = format!("if (window.setResumePath) {{ window.setResumePath({}); }}", serde_json::to_string(&path_str).unwrap_or_default());
                                    let _ = left_wv.evaluate_script(&js);
                                }
                            }
                        }
                    }
                    IpcMessage::PickCoverLetterFile => {
                        if let Some(file) = rfd::FileDialog::new()
                            .set_title("Select Cover Letter File")
                            .add_filter("Cover Letter Files", &["pdf", "docx", "doc", "txt", "md"])
                            .pick_file()
                        {
                            let path_str = file.to_string_lossy().to_string();
                            println!("[Tailorbird Host] Selected cover letter file: {}", path_str);
                            if let Ok(guard) = left_holder.lock() {
                                if let Some(ref left_wv) = *guard {
                                    let js = format!("if (window.setCoverLetterPath) {{ window.setCoverLetterPath({}); }}", serde_json::to_string(&path_str).unwrap_or_default());
                                    let _ = left_wv.evaluate_script(&js);
                                }
                            }
                        }
                    }
                    IpcMessage::ImportResume { source } => {
                        let proxy_import = proxy_ipc.clone();
                        std::thread::spawn(move || {
                            println!("[Tailorbird Host] Importing and scanning resume from: {}", source);
                            let result = load_resume_text(&source).map(|text| {
                                let entries = parse_work_history(&text);
                                println!("[Tailorbird Host] Successfully parsed {} work history entries.", entries.len());
                                entries
                            });
                            let _ = proxy_import.send_event(AppEvent::ResumeImported { result });
                        });
                    }
                    IpcMessage::ExportProspectsCsv { csv } => {
                        let _ = proxy_ipc.send_event(AppEvent::ExportProspectsCsv { csv });
                    }
                    IpcMessage::StartResize => {
                        #[cfg(target_os = "windows")]
                        {
                            let proxy_resize = proxy_ipc.clone();
                            let win_sz_h = win_sz_for_ipc.clone();
                            let left_w_h = left_w_holder.clone();
                            let sf_h = sf_for_ipc.clone();
                            let hwnd_isize = hwnd_for_ipc;

                            std::thread::spawn(move || {
                                use windows_sys::Win32::Foundation::POINT;
                                use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
                                use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
                                use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};

                                // 1. Record starting logical width and initial physical cursor position
                                let start_lw = *left_w_h.lock().unwrap();
                                let mut start_pt = POINT { x: 0, y: 0 };
                                unsafe {
                                    GetCursorPos(&mut start_pt);
                                    ScreenToClient(hwnd_isize as _, &mut start_pt);
                                }

                                while (unsafe { GetAsyncKeyState(VK_LBUTTON as i32) } as u16 & 0x8000) != 0 {
                                    let mut pt = POINT { x: 0, y: 0 };
                                    unsafe {
                                        GetCursorPos(&mut pt);
                                        ScreenToClient(hwnd_isize as _, &mut pt);
                                    }

                                    let scale_factor = sf_h.lock().map(|g| *g).unwrap_or(1.0).max(0.1);
                                    let delta_physical = pt.x - start_pt.x;
                                    let delta_logical = (delta_physical as f64) / scale_factor;

                                    let (win_width, _) = *win_sz_h.lock().unwrap();
                                    let min_w = 220.0;
                                    let max_w = (win_width - 250.0).max(min_w);
                                    let new_w = (start_lw + delta_logical).clamp(min_w, max_w);

                                    let _ = proxy_resize.send_event(AppEvent::SetLeftWidth { width: new_w });
                                    std::thread::sleep(std::time::Duration::from_millis(16));
                                }

                                let cur_w = *left_w_h.lock().unwrap();
                                let mut data = load_stored_data();
                                data.split_width = Some(cur_w);
                                let _ = save_stored_data(&data);
                            });
                        }
                    }
                    IpcMessage::SetLeftWidth { width } => {
                        let _ = proxy_ipc.send_event(AppEvent::SetLeftWidth { width });
                    }
                    IpcMessage::SetPrimaryColor { color } => {
                        let _ = proxy_ipc.send_event(AppEvent::SetPrimaryColor { color });
                    }
                    IpcMessage::SaveData {
                        candidate_profile,
                        resume_source,
                        cover_letter_source,
                        work_history,
                        special_fields,
                        prospects,
                        search_criteria,
                        split_width,
                        drawer_states,
                        primary_color,
                    } => {
                        let cur_w = split_width.unwrap_or_else(|| *left_w_holder.lock().unwrap());
                        let existing = load_stored_data();
                        let chosen_color = primary_color
                            .map(|c| sanitize_primary_color(&c))
                            .or_else(|| existing.primary_color.as_deref().map(sanitize_primary_color));
                        let data = AppData {
                            candidate_profile,
                            resume_source,
                            cover_letter_source,
                            work_history,
                            special_fields,
                            prospects,
                            search_criteria,
                            split_width: Some(cur_w),
                            drawer_states,
                            hit_list: existing.hit_list,
                            primary_color: chosen_color.clone(),
                        };
                        if let Err(e) = save_stored_data(&data) {
                            eprintln!("[Tailorbird Host] Error saving app data: {}", e);
                        }
                        if let Some(ref col) = chosen_color {
                            if let Ok(guard) = toolbar_for_left.lock() {
                                if let Some(ref tb) = *guard {
                                    let js = format!("if (window.setPrimaryColor) {{ window.setPrimaryColor({}); }}", serde_json::to_string(col).unwrap_or_default());
                                    let _ = tb.evaluate_script(&js);
                                }
                            }
                        }

                        // Push updated profile & special_fields to active tab context menu
                        if let Ok(guard) = tabs_holder.lock() {
                            let active_id = *active_id_holder.lock().unwrap();
                            if let Some(tab) = guard.iter().find(|t| t.id == active_id) {
                                let context_data = serde_json::json!({
                                    "candidateProfile": data.candidate_profile,
                                    "specialFields": data.special_fields,
                                });
                                let js = format!("if (window.__UPDATE_TAILORBIRD_CONTEXT_MENU__) {{ window.__UPDATE_TAILORBIRD_CONTEXT_MENU__({}); }}", context_data);
                                let _ = tab.webview.evaluate_script(&js);
                            }
                        }
                    }
                    IpcMessage::LoadData => {
                        let data = load_stored_data();
                        let json_str = serde_json::to_string(&data).unwrap_or_else(|_| "{}".to_string());
                        let mcp_status_str = serde_json::to_string(&mcp_mgr.status()).unwrap_or_else(|_| "{}".to_string());
                        if let Ok(guard) = left_holder.lock() {
                            if let Some(ref left_wv) = *guard {
                                let js = format!(
                                    "if (window.setAllData) {{ window.setAllData({}); }} if (window.setMcpStatus) {{ window.setMcpStatus({}, false); }}",
                                    json_str, mcp_status_str
                                );
                                let _ = left_wv.evaluate_script(&js);
                            }
                        }
                    }
                    IpcMessage::SetMcpEnabled { enabled } => {
                        let proxy_for_mcp = proxy_ipc.clone();
                        mcp_mgr.set_enabled(enabled, move |_summary| {
                            let _ = proxy_for_mcp.send_event(AppEvent::McpStateChanged { reload_data: true });
                        });
                        let _ = proxy_ipc.send_event(AppEvent::McpStateChanged { reload_data: false });
                    }
                    IpcMessage::McpUndo => {
                        if let Some(snapshot) = mcp_mgr.pop_undo() {
                            println!("[Tailorbird MCP] Reverting snapshot: {}", snapshot.action_label);
                            if let Err(e) = save_stored_data(&snapshot.data) {
                                eprintln!("[Tailorbird MCP] Failed to save reverted snapshot: {}", e);
                            }
                            let _ = proxy_ipc.send_event(AppEvent::McpStateChanged { reload_data: true });
                        }
                    }
                    IpcMessage::CopyToClipboard { text } => {
                        if let Ok(mut clipboard) = arboard::Clipboard::new() {
                            let _ = clipboard.set_text(text);
                        }
                    }
                    _ => {}
                }
            }
        })
        .build_as_child(&window)?;

    // Share WebView2 environment on Windows across all webviews
    #[cfg(target_os = "windows")]
    let shared_env = left_webview.environment();

    let initial_right_width = (DEFAULT_WINDOW_WIDTH - initial_left_width).max(0.0);

    // 2. Initialize Browser Toolbar (Tabs Strip, Back, Forward, Reload, Home, Omnibar)
    let toolbar_builder = WebViewBuilder::new();
    #[cfg(target_os = "windows")]
    let toolbar_builder = toolbar_builder.with_environment(shared_env.clone());
    let toolbar_webview = toolbar_builder
        .with_bounds(Rect {
            position: Position::Logical(LogicalPosition::new(initial_left_width, 0.0)),
            size: Size::Logical(LogicalSize::new(initial_right_width, TOOLBAR_HEIGHT)),
        })
        .with_background_color((14, 17, 24, 255)) // #0E1118 match tab bar theme
        .with_devtools(cfg!(debug_assertions))
        .with_initialization_script(&tb_init_script)
        .with_html(TOOLBAR_HTML)
        .with_ipc_handler({
            let proxy_tb = proxy.clone();
            move |req| {
                let Ok(msg) = serde_json::from_str::<IpcMessage>(req.body()) else {
                    return;
                };
                if handle_common_shortcut_ipc(&msg, &proxy_tb, None) {
                    return;
                }
                match msg {
                    IpcMessage::Navigate { url } => {
                        let _ = proxy_tb.send_event(AppEvent::NavigateActiveTab { url });
                    }
                    IpcMessage::RunSearch { query } => {
                        let _ = proxy_tb.send_event(AppEvent::RunSearch { query });
                    }
                    IpcMessage::SwitchTab { id } => {
                        let _ = proxy_tb.send_event(AppEvent::SwitchTab { id });
                    }
                    IpcMessage::CloseTab { id } => {
                        let _ = proxy_tb.send_event(AppEvent::CloseTab { id });
                    }
                    _ => {}
                }
            }
        })
        .build_as_child(&window)?;

    // 3. Tab WebView Factory Closure
    let make_tab_webview = {
        #[cfg(target_os = "windows")]
        let shared_env = shared_env.clone();
        let tab_init_script = format!("{}\n{}\n{}", initial_context_script, WINDOW_HOOKS_SCRIPT, GLOBAL_SHORTCUTS_SCRIPT);
        let proxy = proxy.clone();
        let left_holder = left_for_ipc.clone();
        let toolbar_holder = toolbar_wv_holder.clone();
        let tabs_factory_holder = tabs_holder.clone();
        let pending_scrape_factory = pending_scrape_tab.clone();

        move |win: &tao::window::Window, tab_id: usize, url: &str, bounds: Rect, visible: bool| -> Result<WebView, Box<dyn std::error::Error>> {
            let is_mock = url == "local://mock";
            let is_welcome = url == "local://welcome";
            let is_hitlist = is_hitlist_url(url);
            let is_settings = is_settings_url(url);
            let settings_anchor = extract_settings_anchor(url);
            let proxy_title = proxy.clone();
            let proxy_load = proxy.clone();
            let proxy_new_win = proxy.clone();
            let proxy_ipc = proxy.clone();
            let left_h = left_holder.clone();
            let toolbar_h = toolbar_holder.clone();
            let tabs_h = tabs_factory_holder.clone();
            let tabs_for_new_win = tabs_factory_holder.clone();
            let pending_scrape_h = pending_scrape_factory.clone();

            let builder = WebViewBuilder::new();
            #[cfg(target_os = "windows")]
            let builder = builder.with_environment(shared_env.clone());
            #[cfg(target_os = "macos")]
            let builder = builder.with_user_agent(
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.2 Safari/605.1.15"
            );
            let builder = builder
                .with_bounds(bounds)
                .with_background_color((11, 13, 19, 255)) // #0B0D13 match welcome/dark canvas
                .with_visible(visible)
                .with_devtools(cfg!(debug_assertions))
                .with_initialization_script(&tab_init_script)
                .with_new_window_req_handler({
                    let proxy_new_win = proxy_new_win.clone();
                    move |target_url, _features| {
                        println!("[Tailorbird Tab #{}] New window requested for URL: {}", tab_id, target_url);

                        // If it's LinkedIn's placeholder safety/go without destination url, suppress it
                        if target_url.contains("linkedin.com/safety/go") && !target_url.contains("url=") {
                            println!("[Tailorbird Tab #{}] Suppressed empty LinkedIn safety/go placeholder: {}", tab_id, target_url);
                            return NewWindowResponse::Deny;
                        }

                        let actual_url = unwrap_safety_url(&target_url);
                        let cur_url = tabs_for_new_win
                            .lock()
                            .ok()
                            .and_then(|g| g.iter().find(|t| t.id == tab_id).map(|t| t.url.clone()));

                        if is_allowed_open_new_tab(cur_url.as_deref(), &actual_url) {
                            let _ = proxy_new_win.send_event(AppEvent::CreateTab {
                                url: actual_url,
                                activate: true,
                            });
                        } else if !actual_url.is_empty() && actual_url != "about:blank" {
                            eprintln!(
                                "[Tailorbird Security] Blocked new window request from tab #{} ({:?}) to: {}",
                                tab_id, cur_url, actual_url
                            );
                        }
                        NewWindowResponse::Deny
                    }
                })
                .with_document_title_changed_handler({
                    let proxy_title = proxy_title.clone();
                    move |title| {
                        let _ = proxy_title.send_event(AppEvent::TabTitleChanged {
                            id: tab_id,
                            title,
                        });
                    }
                })
                .with_on_page_load_handler({
                    let proxy_load = proxy_load.clone();
                    move |event, page_url| {
                        if let PageLoadEvent::Finished = event {
                            let _ = proxy_load.send_event(AppEvent::TabPageLoaded {
                                id: tab_id,
                                url: page_url,
                            });
                        }
                    }
                })
                .with_ipc_handler({
                    let left_h = left_h.clone();
                    let toolbar_h = toolbar_h.clone();
                    let proxy_ipc = proxy_ipc.clone();
                    move |req| {
                        let Ok(msg) = serde_json::from_str::<IpcMessage>(req.body()) else {
                            return;
                        };
                        let cur_url = tabs_h
                            .lock()
                            .ok()
                            .and_then(|g| g.iter().find(|t| t.id == tab_id).map(|t| t.url.clone()));
                        if handle_common_shortcut_ipc(&msg, &proxy_ipc, Some(cur_url.as_deref())) {
                            return;
                        }
                        match msg {
                            IpcMessage::RecordPageData { data } => {
                                let scrape_authorized = pending_scrape_h
                                    .lock()
                                    .ok()
                                    .map(|mut pending| {
                                        if let Some((expected_tab_id, started_at)) = *pending {
                                            if expected_tab_id == tab_id
                                                && started_at.elapsed() <= std::time::Duration::from_secs(10)
                                            {
                                                *pending = None;
                                                return true;
                                            }
                                        }
                                        false
                                    })
                                    .unwrap_or(false);
                                if !scrape_authorized {
                                    eprintln!(
                                        "[Tailorbird Security] Ignored unsolicited RECORD_PAGE_DATA from tab #{}",
                                        tab_id
                                    );
                                    return;
                                }
                                let Some(data) = sanitize_scraped_data(data) else {
                                    eprintln!(
                                        "[Tailorbird Security] Rejected invalid RECORD_PAGE_DATA payload from tab #{}",
                                        tab_id
                                    );
                                    return;
                                };
                                println!("[Tailorbird Host] Scraped listing: {} at {}", data.job_title, data.company);
                                if let Ok(guard) = left_h.lock() {
                                    if let Some(ref left_wv) = *guard {
                                        let js = format!("if (window.addProspectRow) {{ window.addProspectRow({}); }}", serde_json::to_string(&data).unwrap_or_default());
                                        let _ = left_wv.evaluate_script(&js);
                                    }
                                }
                                if let Ok(guard) = toolbar_h.lock() {
                                    if let Some(ref tb_wv) = *guard {
                                        let js = format!("if (window.showRecordSuccess) {{ window.showRecordSuccess({}); }}", serde_json::to_string(&data.company).unwrap_or_default());
                                        let _ = tb_wv.evaluate_script(&js);
                                    }
                                }
                            }
                            IpcMessage::SaveHitList { hit_list } => {
                                if !can_access_hitlist(cur_url.as_deref()) {
                                    eprintln!(
                                        "[Tailorbird Security] Blocked SAVE_HIT_LIST from non-roster tab #{} ({:?})",
                                        tab_id, cur_url
                                    );
                                    return;
                                }
                                let mut data = load_stored_data();
                                data.hit_list = hit_list;
                                if let Err(e) = save_stored_data(&data) {
                                    eprintln!("[Tailorbird Host] Error saving outreach roster: {}", e);
                                } else {
                                    println!("[Tailorbird Host] Successfully saved {} outreach roster targets.", data.hit_list.len());
                                    let count = data.hit_list.len();
                                    if let Ok(guard) = left_h.lock() {
                                        if let Some(ref left_wv) = *guard {
                                            let js = format!("if (window.updateHitListCount) {{ window.updateHitListCount({}); }}", count);
                                            let _ = left_wv.evaluate_script(&js);
                                        }
                                    }
                                }
                            }
                            IpcMessage::LoadHitList => {
                                if !can_access_hitlist(cur_url.as_deref()) {
                                    eprintln!(
                                        "[Tailorbird Security] Blocked LOAD_HIT_LIST from non-roster tab #{} ({:?})",
                                        tab_id, cur_url
                                    );
                                    return;
                                }
                                let stored = load_stored_data();
                                let data_json = serde_json::to_string(&stored.hit_list).unwrap_or_else(|_| "[]".to_string());
                                let js = format!("if (window.setHitListData) {{ window.setHitListData({}); }}", data_json);
                                if let Ok(guard) = tabs_h.lock() {
                                    if let Some(tab) = guard.iter().find(|t| t.id == tab_id) {
                                        let _ = tab.webview.evaluate_script(&js);
                                    }
                                }
                            }
                            IpcMessage::OpenNewTab { url } => {
                                if !is_allowed_open_new_tab(cur_url.as_deref(), &url) {
                                    eprintln!(
                                        "[Tailorbird Security] Blocked OPEN_NEW_TAB from tab #{} ({:?}) to: {}",
                                        tab_id, cur_url, url
                                    );
                                    return;
                                }
                                let _ = proxy_ipc.send_event(AppEvent::CreateTab {
                                    url,
                                    activate: true,
                                });
                            }
                            IpcMessage::SetPrimaryColor { color } => {
                                if !can_set_primary_color(cur_url.as_deref()) {
                                    eprintln!(
                                        "[Tailorbird Security] Blocked SET_PRIMARY_COLOR from non-settings tab #{} ({:?})",
                                        tab_id, cur_url
                                    );
                                    return;
                                }
                                let _ = proxy_ipc.send_event(AppEvent::SetPrimaryColor { color });
                            }
                            IpcMessage::TabFaviconDetected { favicon } => {
                                let trimmed = favicon.trim();
                                if has_http_scheme(trimmed) || trimmed.starts_with("data:image/") {
                                    let _ = proxy_ipc.send_event(AppEvent::TabFaviconChanged {
                                        id: tab_id,
                                        favicon: trimmed.to_string(),
                                    });
                                }
                            }
                            IpcMessage::CopyToClipboard { text } => {
                                if !can_copy_to_clipboard(cur_url.as_deref()) {
                                    eprintln!(
                                        "[Tailorbird Security] Blocked COPY_TO_CLIPBOARD from non-local tab #{} ({:?})",
                                        tab_id, cur_url
                                    );
                                    return;
                                }
                                if let Ok(mut clipboard) = arboard::Clipboard::new() {
                                    let _ = clipboard.set_text(text);
                                }
                            }
                            _ => {}
                        }
                    }
                });

            let webview = if is_mock {
                builder.with_html(MOCK_JOB_HTML).build_as_child(win)?
            } else if is_welcome {
                builder.with_html(WELCOME_HTML).build_as_child(win)?
            } else if is_hitlist {
                let stored = load_stored_data();
                let html = prepare_hitlist_html(&stored.hit_list);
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
                let js = format!("if (window.__UPDATE_TAILORBIRD_CONTEXT_MENU__) {{ window.__UPDATE_TAILORBIRD_CONTEXT_MENU__({}); }}", context_data);
                let _ = webview.evaluate_script(&js);
            } else if is_hitlist {
                let stored = load_stored_data();
                let data_json = serde_json::to_string(&stored.hit_list).unwrap_or_else(|_| "[]".to_string());
                let js = format!("if (window.setHitListData) {{ window.setHitListData({}); }}", data_json);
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
    };

    // 4. Create Initial Tab (Welcome Page)
    let initial_target_height = (DEFAULT_WINDOW_HEIGHT - TOOLBAR_HEIGHT).max(0.0);
    let initial_bounds = Rect {
        position: Position::Logical(LogicalPosition::new(initial_left_width, TOOLBAR_HEIGHT)),
        size: Size::Logical(LogicalSize::new(initial_right_width, initial_target_height)),
    };

    let initial_tab_wv = make_tab_webview(&window, 1, "local://welcome", initial_bounds, true)?;
    let initial_tab = BrowserTab {
        id: 1,
        title: "Welcome".to_string(),
        url: "local://welcome".to_string(),
        favicon: None,
        webview: initial_tab_wv,
        is_search: false,
    };

    tabs_holder.lock().unwrap().push(initial_tab);
    *left_wv_holder.lock().unwrap() = Some(left_webview);
    *toolbar_wv_holder.lock().unwrap() = Some(toolbar_webview);

    if let Ok(guard) = left_wv_holder.lock() {
        if let Some(ref wv) = *guard {
            let js = format!("if (window.setAllData) {{ window.setAllData({}); }}", initial_data_json);
            let _ = wv.evaluate_script(&js);
        }
    }

    // Sync initial tabs & omnibar to toolbar
    sync_tabs(&toolbar_wv_holder, &tabs_holder.lock().unwrap(), 1);
    sync_url(&toolbar_wv_holder, "local://welcome");

    // Perform initial layout sync to ensure maximized window dimensions apply across all panes immediately
    layout_coordinator(None);

    // Reveal native window smoothly now that all panes, theme attributes, and bounds are synced
    window.set_visible(true);
    window.set_focus();

    println!("[Tailorbird] All panes, multi-tab manager, and browser toolbar ready! Event loop running.");

    let coordinator_for_loop = layout_coordinator.clone();

    // Event loop management
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::UserEvent(app_event) => match app_event {
                AppEvent::CreateTab { url, activate } => {
                    let formatted_url = format_input_to_url(&url);
                    let (win_width, win_height) = *window_size_holder.lock().unwrap();
                    let cur_lw = *left_width_holder.lock().unwrap();
                    let right_width = (win_width - cur_lw).max(0.0);
                    let target_height = (win_height - TOOLBAR_HEIGHT).max(0.0);

                    let bounds = Rect {
                        position: Position::Logical(LogicalPosition::new(cur_lw, TOOLBAR_HEIGHT)),
                        size: Size::Logical(LogicalSize::new(right_width, target_height)),
                    };

                    // Only deduplicate singleton local utility pages (Outreach Roster and Settings).
                    // The test form and standard web pages are never deduplicated so that
                    // the new tab (+) button always creates a new tab unconditionally.
                    let is_singleton_page = formatted_url == "local://hitlist"
                        || formatted_url == "local://roster"
                        || is_settings_url(&formatted_url);
                    let already_open_id = if is_singleton_page {
                        let tabs = tabs_holder.lock().unwrap();
                        tabs.iter().find(|t| {
                            ((formatted_url == "local://hitlist" || formatted_url == "local://roster") && (t.url == "local://hitlist" || t.url == "local://roster" || t.title.contains("Roster")))
                                || (is_settings_url(&formatted_url) && (is_settings_url(&t.url) || t.title.contains("Settings")))
                        }).map(|t| t.id)
                    } else {
                        None
                    };

                    if let Some(existing_id) = already_open_id {
                        let mut tabs = tabs_holder.lock().unwrap();
                        let stored = load_stored_data();
                        let current_color = stored
    .primary_color
    .as_deref()
    .map(sanitize_primary_color)
    .unwrap_or_else(|| DEFAULT_PRIMARY_COLOR.to_string());
                        let anchor_js = if let Some(anc) = extract_settings_anchor(&formatted_url) {
                            format!(
                                " if (window.scrollToSettingsSection) {{ window.scrollToSettingsSection({}); }}",
                                serde_json::to_string(anc).unwrap_or_default()
                            )
                        } else {
                            String::new()
                        };
                        let js_accent = format!(
                            "if (window.setInitialAccentColor) {{ window.setInitialAccentColor({}); }} if (window.setPrimaryColor) {{ window.setPrimaryColor({}); }}{}",
                            serde_json::to_string(&current_color).unwrap_or_default(),
                            serde_json::to_string(&current_color).unwrap_or_default(),
                            anchor_js
                        );
                        let hitlist_js = if formatted_url == "local://hitlist" || formatted_url == "local://roster" {
                            let data_json = serde_json::to_string(&stored.hit_list).unwrap_or_else(|_| "[]".to_string());
                            format!("if (window.setHitListData) {{ window.setHitListData({}); }}", data_json)
                        } else {
                            String::new()
                        };

                        for t in tabs.iter_mut() {
                            if t.id == existing_id {
                                t.url = formatted_url.clone();
                                let _ = t.webview.set_bounds(bounds);
                                let _ = t.webview.set_visible(true);
                                let _ = t.webview.evaluate_script(&js_accent);
                                if !hitlist_js.is_empty() {
                                    let _ = t.webview.evaluate_script(&hitlist_js);
                                }
                                let _ = t.webview.focus();
                            } else {
                                let _ = t.webview.set_visible(false);
                            }
                        }
                        *active_tab_id_holder.lock().unwrap() = existing_id;
                        sync_url(&toolbar_wv_holder, &formatted_url);
                        sync_tabs(&toolbar_wv_holder, &tabs, existing_id);
                    } else {
                        let new_id = {
                            let mut nid = next_tab_id_holder.lock().unwrap();
                            let id = *nid;
                            *nid += 1;
                            id
                        };

                        println!("[Tailorbird Host] Creating tab #{} with URL: {}", new_id, formatted_url);

                        match make_tab_webview(&window, new_id, &formatted_url, bounds, activate) {
                            Ok(wv) => {
                                let initial_title = if formatted_url == "local://welcome" {
                                    "Welcome".to_string()
                                } else if formatted_url == "local://mock" {
                                    "Tailorbird Test Bench".to_string()
                                } else if formatted_url == "local://hitlist" || formatted_url == "local://roster" {
                                    "Outreach Roster".to_string()
                                } else if is_settings_url(&formatted_url) {
                                    "Settings".to_string()
                                } else {
                                    "New Tab".to_string()
                                };

                                let new_tab = BrowserTab {
                                    id: new_id,
                                    title: initial_title,
                                    url: formatted_url.clone(),
                                    favicon: None,
                                    webview: wv,
                                    is_search: false,
                                };

                                let mut tabs = tabs_holder.lock().unwrap();
                                tabs.push(new_tab);

                                if activate {
                                    for t in tabs.iter_mut() {
                                        if t.id != new_id {
                                            let _ = t.webview.set_visible(false);
                                        }
                                    }
                                    *active_tab_id_holder.lock().unwrap() = new_id;
                                    sync_url(&toolbar_wv_holder, &formatted_url);
                                }

                                let cur_active = *active_tab_id_holder.lock().unwrap();
                                sync_tabs(&toolbar_wv_holder, &tabs, cur_active);
                            }
                            Err(e) => {
                                eprintln!("[Tailorbird Host] Error creating tab #{}: {:?}", new_id, e);
                            }
                        }
                    }
                }
                AppEvent::SwitchTab { id } => {
                    let (win_width, win_height) = *window_size_holder.lock().unwrap();
                    let cur_lw = *left_width_holder.lock().unwrap();
                    let right_width = (win_width - cur_lw).max(0.0);
                    let target_height = (win_height - TOOLBAR_HEIGHT).max(0.0);
                    let bounds = Rect {
                        position: Position::Logical(LogicalPosition::new(cur_lw, TOOLBAR_HEIGHT)),
                        size: Size::Logical(LogicalSize::new(right_width, target_height)),
                    };

                    let mut tabs = tabs_holder.lock().unwrap();
                    let mut active_url = String::new();
                    for t in tabs.iter_mut() {
                        if t.id == id {
                            let _ = t.webview.set_bounds(bounds);
                            let _ = t.webview.set_visible(true);
                            let _ = t.webview.focus();
                            active_url = t.url.clone();
                        } else {
                            let _ = t.webview.set_visible(false);
                        }
                    }
                    *active_tab_id_holder.lock().unwrap() = id;
                    sync_url(&toolbar_wv_holder, &active_url);
                    sync_tabs(&toolbar_wv_holder, &tabs, id);
                }
                AppEvent::CloseTab { id } => {
                    let mut tabs = tabs_holder.lock().unwrap();
                    if tabs.len() <= 1 {
                        let single_id = if let Some(t) = tabs.first_mut() {
                            let _ = t.webview.load_html(WELCOME_HTML);
                            t.url = "local://welcome".to_string();
                            t.title = "Welcome".to_string();
                            t.is_search = false;
                            t.id
                        } else {
                            1
                        };
                        sync_url(&toolbar_wv_holder, "local://welcome");
                        sync_tabs(&toolbar_wv_holder, &tabs, single_id);
                        return;
                    }

                    let cur_active = *active_tab_id_holder.lock().unwrap();
                    let pos = tabs.iter().position(|t| t.id == id);
                    if let Some(idx) = pos {
                        let _ = tabs[idx].webview.set_visible(false);
                        tabs.remove(idx);

                        if cur_active == id {
                            let new_idx = idx.min(tabs.len() - 1);
                            let next_id = tabs[new_idx].id;
                            let (win_width, win_height) = *window_size_holder.lock().unwrap();
                            let cur_lw = *left_width_holder.lock().unwrap();
                            let right_width = (win_width - cur_lw).max(0.0);
                            let target_height = (win_height - TOOLBAR_HEIGHT).max(0.0);
                            let bounds = Rect {
                                position: Position::Logical(LogicalPosition::new(cur_lw, TOOLBAR_HEIGHT)),
                                size: Size::Logical(LogicalSize::new(right_width, target_height)),
                            };

                            let active_url = tabs[new_idx].url.clone();
                            let _ = tabs[new_idx].webview.set_bounds(bounds);
                            let _ = tabs[new_idx].webview.set_visible(true);
                            let _ = tabs[new_idx].webview.focus();

                            *active_tab_id_holder.lock().unwrap() = next_id;
                            sync_url(&toolbar_wv_holder, &active_url);
                            sync_tabs(&toolbar_wv_holder, &tabs, next_id);
                        } else {
                            sync_tabs(&toolbar_wv_holder, &tabs, cur_active);
                        }
                    }
                }
                AppEvent::TabTitleChanged { id, title } => {
                    if !title.is_empty() {
                        let mut tabs = tabs_holder.lock().unwrap();
                        if let Some(tab) = tabs.iter_mut().find(|t| t.id == id) {
                            tab.title = title;
                        }
                        let cur_active = *active_tab_id_holder.lock().unwrap();
                        sync_tabs(&toolbar_wv_holder, &tabs, cur_active);
                    }
                }
                AppEvent::TabFaviconChanged { id, favicon } => {
                    if !favicon.is_empty() {
                        let mut tabs = tabs_holder.lock().unwrap();
                        let cur_active = *active_tab_id_holder.lock().unwrap();
                        if let Some(tab) = tabs.iter_mut().find(|t| t.id == id) {
                            if tab.favicon.as_deref() != Some(&favicon) {
                                tab.favicon = Some(favicon);
                                sync_tabs(&toolbar_wv_holder, &tabs, cur_active);
                            }
                        }
                    }
                }
                AppEvent::TabPageLoaded { id, url } => {
                    let mut tabs = tabs_holder.lock().unwrap();
                    let cur_active = *active_tab_id_holder.lock().unwrap();
                    if let Some(tab) = tabs.iter_mut().find(|t| t.id == id) {
                        // Auto-unwrap safety/go URL if present
                        let clean_url = unwrap_safety_url(&url);
                        if clean_url != url {
                            println!("[Tailorbird Tab #{}] Auto-redirecting safety/go to: {}", id, clean_url);
                            let js_redir = format!("window.location.replace({});", serde_json::to_string(&clean_url).unwrap_or_default());
                            let _ = tab.webview.evaluate_script(&js_redir);
                            return;
                        }

                        let is_blank_or_data = url.is_empty() || url == "about:blank" || url.starts_with("data:");
                        let is_currently_local = tab.url.starts_with("local://");

                        // Never overwrite an existing URL with about:blank, data:..., or empty string
                        if !is_blank_or_data {
                            tab.url = url.clone();
                        }

                        if url.starts_with("http://") || url.starts_with("https://") {
                            let js_fav = "(function(){ if (window.__TB_DETECT_FAVICON) { window.__TB_DETECT_FAVICON(); } })();";
                            let _ = tab.webview.evaluate_script(js_fav);
                        }

                        if id == cur_active {
                            let omnibar_url = if is_blank_or_data && is_currently_local {
                                &tab.url
                            } else {
                                &url
                            };
                            if !omnibar_url.is_empty() && omnibar_url != "about:blank" {
                                sync_url(&toolbar_wv_holder, omnibar_url);
                            }
                            let stored = load_stored_data();
                            let context_data = serde_json::json!({
                                "candidateProfile": stored.candidate_profile,
                                "specialFields": stored.special_fields,
                            });
                            let js = format!("if (window.__UPDATE_TAILORBIRD_CONTEXT_MENU__) {{ window.__UPDATE_TAILORBIRD_CONTEXT_MENU__({}); }}", context_data);
                            let _ = tab.webview.evaluate_script(&js);
                        }
                    }
                    sync_tabs(&toolbar_wv_holder, &tabs, cur_active);
                }
                AppEvent::NavigateActiveTab { url } => {
                    let formatted = format_input_to_url(&url);
                    let cur_active = *active_tab_id_holder.lock().unwrap();
                    let mut tabs = tabs_holder.lock().unwrap();
                    if let Some(tab) = tabs.iter_mut().find(|t| t.id == cur_active) {
                        if formatted.starts_with("local://") || (!formatted.contains("google.com/search") && !formatted.contains("bing.com/search") && !formatted.contains("duckduckgo.com")) {
                            tab.is_search = false;
                        }
                        if formatted == "local://welcome" {
                            let _ = tab.webview.load_html(WELCOME_HTML);
                            tab.url = "local://welcome".to_string();
                            tab.title = "Welcome".to_string();
                        } else if formatted == "local://mock" {
                            let _ = tab.webview.load_html(MOCK_JOB_HTML);
                            tab.url = "local://mock".to_string();
                            tab.title = "Tailorbird Mock Job Listing".to_string();
                            let stored = load_stored_data();
                            let context_data = serde_json::json!({
                                "candidateProfile": stored.candidate_profile,
                                "specialFields": stored.special_fields,
                            });
                            let js = format!("if (window.__UPDATE_TAILORBIRD_CONTEXT_MENU__) {{ window.__UPDATE_TAILORBIRD_CONTEXT_MENU__({}); }}", context_data);
                            let _ = tab.webview.evaluate_script(&js);
                        } else if formatted == "local://hitlist" || formatted == "local://roster" {
                            let stored = load_stored_data();
                            let html = prepare_hitlist_html(&stored.hit_list);
                            let _ = tab.webview.load_html(&html);
                            tab.url = "local://roster".to_string();
                            tab.title = "Outreach Roster".to_string();
                            let data_json = serde_json::to_string(&stored.hit_list).unwrap_or_else(|_| "[]".to_string());
                            let js = format!("if (window.setHitListData) {{ window.setHitListData({}); }}", data_json);
                            let _ = tab.webview.evaluate_script(&js);
                        } else if is_settings_url(&formatted) {
                            let stored = load_stored_data();
                            let current_color = stored
    .primary_color
    .as_deref()
    .map(sanitize_primary_color)
    .unwrap_or_else(|| DEFAULT_PRIMARY_COLOR.to_string());
                            let anchor = extract_settings_anchor(&formatted);
                            let html = prepare_settings_html_with_anchor(&current_color, anchor);
                            let _ = tab.webview.load_html(&html);
                            tab.url = formatted.clone();
                            tab.title = "Settings".to_string();
                            let anchor_js = if let Some(anc) = anchor {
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
                                anchor_js
                            );
                            let _ = tab.webview.evaluate_script(&js);
                        } else {
                            tab.favicon = None;
                            let _ = tab.webview.load_url(&formatted);
                            tab.url = formatted.clone();
                        }
                        sync_url(&toolbar_wv_holder, &formatted);
                    }
                    sync_tabs(&toolbar_wv_holder, &tabs, cur_active);
                }
                AppEvent::RunSearch { query } => {
                    let search_url = if query.trim().is_empty() {
                        "https://www.google.com".to_string()
                    } else {
                        format_search_url(&query)
                    };

                    let (win_width, win_height) = *window_size_holder.lock().unwrap();
                    let cur_lw = *left_width_holder.lock().unwrap();
                    let right_width = (win_width - cur_lw).max(0.0);
                    let target_height = (win_height - TOOLBAR_HEIGHT).max(0.0);
                    let bounds = Rect {
                        position: Position::Logical(LogicalPosition::new(cur_lw, TOOLBAR_HEIGHT)),
                        size: Size::Logical(LogicalSize::new(right_width, target_height)),
                    };

                    let mut tabs = tabs_holder.lock().unwrap();
                    let existing_search_id = tabs.iter().find(|t| {
                        t.is_search
                            || t.url.contains("google.com/search")
                            || t.title == "Job Search"
                    }).map(|t| t.id);

                    if let Some(search_id) = existing_search_id {
                        println!("[Tailorbird Host] Reusing existing search tab #{}, navigating to: {}", search_id, search_url);
                        for t in tabs.iter_mut() {
                            if t.id == search_id {
                                t.is_search = true;
                                t.url = search_url.clone();
                                t.title = "Job Search".to_string();
                                t.favicon = None;
                                let _ = t.webview.load_url(&search_url);
                                let _ = t.webview.set_bounds(bounds);
                                let _ = t.webview.set_visible(true);
                                let _ = t.webview.focus();
                            } else {
                                let _ = t.webview.set_visible(false);
                            }
                        }
                        *active_tab_id_holder.lock().unwrap() = search_id;
                        sync_url(&toolbar_wv_holder, &search_url);
                        sync_tabs(&toolbar_wv_holder, &tabs, search_id);
                    } else {
                        let new_id = {
                            let mut nid = next_tab_id_holder.lock().unwrap();
                            let id = *nid;
                            *nid += 1;
                            id
                        };
                        println!("[Tailorbird Host] Launching new search tab #{} with URL: {}", new_id, search_url);

                        match make_tab_webview(&window, new_id, &search_url, bounds, true) {
                            Ok(wv) => {
                                let new_tab = BrowserTab {
                                    id: new_id,
                                    title: "Job Search".to_string(),
                                    url: search_url.clone(),
                                    favicon: None,
                                    webview: wv,
                                    is_search: true,
                                };

                                for t in tabs.iter_mut() {
                                    let _ = t.webview.set_visible(false);
                                }
                                tabs.push(new_tab);
                                *active_tab_id_holder.lock().unwrap() = new_id;
                                sync_url(&toolbar_wv_holder, &search_url);
                                sync_tabs(&toolbar_wv_holder, &tabs, new_id);
                            }
                            Err(e) => {
                                eprintln!("[Tailorbird Host] Error creating search tab #{}: {:?}", new_id, e);
                            }
                        }
                    }
                }
                AppEvent::SetLeftWidth { width } => {
                    coordinator_for_loop(Some(width));
                }
                AppEvent::SetPrimaryColor { color } => {
                    let color = sanitize_primary_color(&color);
                    println!("[Tailorbird EventLoop] SetPrimaryColor applied: {}", color);
                    let mut data = load_stored_data();
                    data.primary_color = Some(color.clone());
                    if let Err(e) = save_stored_data(&data) {
                        eprintln!("[Tailorbird Host] Error saving primary color: {}", e);
                    }

                    // 1. Update Left Control Panel
                    if let Ok(guard) = left_wv_holder.lock() {
                        if let Some(ref left_wv) = *guard {
                            let js = format!(
                                r#"
                                (function() {{
                                    try {{
                                        if (window.applyPrimaryColor) {{
                                            window.applyPrimaryColor({col}, false);
                                        }} else {{
                                            document.documentElement.style.setProperty('--accent', {col});
                                        }}
                                    }} catch (e) {{
                                        console.error('applyPrimaryColor error:', e);
                                    }}
                                }})();
                                "#,
                                col = serde_json::to_string(&color).unwrap_or_default()
                            );
                            if let Err(e) = left_wv.evaluate_script(&js) {
                                eprintln!("[Tailorbird Host] Failed to evaluate applyPrimaryColor on left_wv: {:?}", e);
                            } else {
                                println!("[Tailorbird Host] Successfully dispatched primary color to left_wv: {}", color);
                            }
                        }
                    }

                    // 2. Update Browser Toolbar
                    if let Ok(guard) = toolbar_wv_holder.lock() {
                        if let Some(ref tb) = *guard {
                            let js = format!("if (window.setPrimaryColor) {{ window.setPrimaryColor({}); }}", serde_json::to_string(&color).unwrap_or_default());
                            let _ = tb.evaluate_script(&js);
                        }
                    }

                    // 3. Update all open tabs (settings, hitlist, etc.)
                    if let Ok(guard) = tabs_holder.lock() {
                        let js_settings = format!("if (window.setInitialAccentColor) {{ window.setInitialAccentColor({}); }}", serde_json::to_string(&color).unwrap_or_default());
                        let js_tab = format!("if (window.setPrimaryColor) {{ window.setPrimaryColor({}); }}", serde_json::to_string(&color).unwrap_or_default());
                        for tab in guard.iter() {
                            let _ = tab.webview.evaluate_script(&js_settings);
                            let _ = tab.webview.evaluate_script(&js_tab);
                        }
                    }
                }
                AppEvent::Back => {
                    let cur_active = *active_tab_id_holder.lock().unwrap();
                    let tabs = tabs_holder.lock().unwrap();
                    if let Some(tab) = tabs.iter().find(|t| t.id == cur_active) {
                        let _ = tab.webview.go_back();
                    }
                }
                AppEvent::Forward => {
                    let cur_active = *active_tab_id_holder.lock().unwrap();
                    let tabs = tabs_holder.lock().unwrap();
                    if let Some(tab) = tabs.iter().find(|t| t.id == cur_active) {
                        let _ = tab.webview.go_forward();
                    }
                }
                AppEvent::Reload => {
                    let cur_active = *active_tab_id_holder.lock().unwrap();
                    let mut tabs = tabs_holder.lock().unwrap();
                    if let Some(tab) = tabs.iter_mut().find(|t| t.id == cur_active) {
                        if tab.url == "local://hitlist" || tab.url == "local://roster" {
                            let stored = load_stored_data();
                            let html = prepare_hitlist_html(&stored.hit_list);
                            let _ = tab.webview.load_html(&html);
                            let data_json = serde_json::to_string(&stored.hit_list).unwrap_or_else(|_| "[]".to_string());
                            let js = format!("if (window.setHitListData) {{ window.setHitListData({}); }}", data_json);
                            let _ = tab.webview.evaluate_script(&js);
                        } else if is_settings_url(&tab.url) {
                            let stored = load_stored_data();
                            let current_color = stored
    .primary_color
    .as_deref()
    .map(sanitize_primary_color)
    .unwrap_or_else(|| DEFAULT_PRIMARY_COLOR.to_string());
                            let anchor = extract_settings_anchor(&tab.url);
                            let html = prepare_settings_html_with_anchor(&current_color, anchor);
                            let _ = tab.webview.load_html(&html);
                            let anchor_js = if let Some(anc) = anchor {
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
                                anchor_js
                            );
                            let _ = tab.webview.evaluate_script(&js);
                        } else if tab.url == "local://mock" {
                            let _ = tab.webview.load_html(MOCK_JOB_HTML);
                            let stored = load_stored_data();
                            let context_data = serde_json::json!({
                                "candidateProfile": stored.candidate_profile,
                                "specialFields": stored.special_fields,
                            });
                            let js = format!("if (window.__UPDATE_TAILORBIRD_CONTEXT_MENU__) {{ window.__UPDATE_TAILORBIRD_CONTEXT_MENU__({}); }}", context_data);
                            let _ = tab.webview.evaluate_script(&js);
                        } else if tab.url == "local://welcome" {
                            let _ = tab.webview.load_html(WELCOME_HTML);
                        } else {
                            let _ = tab.webview.reload();
                        }
                    }
                }
                AppEvent::Home => {
                    let cur_active = *active_tab_id_holder.lock().unwrap();
                    let mut tabs = tabs_holder.lock().unwrap();
                    if let Some(tab) = tabs.iter_mut().find(|t| t.id == cur_active) {
                        let _ = tab.webview.load_html(WELCOME_HTML);
                        tab.url = "local://welcome".to_string();
                        tab.title = "Welcome".to_string();
                        sync_url(&toolbar_wv_holder, "local://welcome");
                    }
                    sync_tabs(&toolbar_wv_holder, &tabs, cur_active);
                }
                AppEvent::ScrapeCurrentPage => {
                    println!("[Tailorbird Host] Triggering page scraper on active tab...");
                    if let Ok(guard) = tabs_holder.lock() {
                        let active_id = *active_tab_id_holder.lock().unwrap();
                        if let Some(tab) = guard.iter().find(|t| t.id == active_id) {
                            if let Ok(mut pending) = pending_scrape_tab.lock() {
                                *pending = Some((active_id, std::time::Instant::now()));
                            }
                            let _ = tab.webview.evaluate_script(SCRAPE_PAGE_SCRIPT);
                        }
                    }
                }
                AppEvent::ResumeImported { result } => match result {
                    Ok(entries) => {
                        if let Ok(guard) = left_wv_holder.lock() {
                            if let Some(ref left_wv) = *guard {
                                let json_entries = serde_json::to_string(&entries)
                                    .unwrap_or_else(|_| "[]".to_string());
                                let js = format!(
                                    "if (window.setWorkHistory) {{ window.setWorkHistory({}); }}",
                                    json_entries
                                );
                                let _ = left_wv.evaluate_script(&js);
                            }
                        }
                    }
                    Err(err) => {
                        eprintln!("[Tailorbird Host] Error reading resume: {}", err);
                        if let Ok(guard) = left_wv_holder.lock() {
                            if let Some(ref left_wv) = *guard {
                                let err_json = serde_json::to_string(&err).unwrap_or_default();
                                let js = format!(
                                    "if (window.showErrorAlert) {{ window.showErrorAlert({}, 'Failed to Read Resume'); }} else {{ alert({}); }}",
                                    err_json, err_json
                                );
                                let _ = left_wv.evaluate_script(&js);
                            }
                        }
                    }
                },
                AppEvent::ExportProspectsCsv { csv } => {
                    if let Some(path) = rfd::FileDialog::new()
                        .set_title("Export Prospects as CSV")
                        .set_file_name("tailorbird_prospects.csv")
                        .add_filter("CSV Files", &["csv"])
                        .save_file()
                    {
                        std::thread::spawn(move || {
                            if let Err(e) = std::fs::write(&path, &csv) {
                                eprintln!("[Tailorbird Host] Failed to save CSV file: {}", e);
                            } else {
                                println!(
                                    "[Tailorbird Host] Successfully exported prospects to {:?}",
                                    path
                                );
                            }
                        });
                    }
                }
                AppEvent::CloseActiveTab => {
                    let cur_active = *active_tab_id_holder.lock().unwrap();
                    let _ = proxy.send_event(AppEvent::CloseTab { id: cur_active });
                }
                AppEvent::FocusOmnibar => {
                    if let Ok(guard) = toolbar_wv_holder.lock() {
                        if let Some(ref tb) = *guard {
                            let _ = tb.focus();
                            let _ = tb.evaluate_script("if (window.focusOmnibar) { window.focusOmnibar(); }");
                        }
                    }
                }
                AppEvent::FocusActiveTab => {
                    let cur_active = *active_tab_id_holder.lock().unwrap();
                    if let Ok(guard) = tabs_holder.lock() {
                        if let Some(tab) = guard.iter().find(|t| t.id == cur_active) {
                            let _ = tab.webview.focus();
                        }
                    }
                }
                AppEvent::CycleTab { direction } => {
                    let tabs = tabs_holder.lock().unwrap();
                    if tabs.len() > 1 {
                        let cur_active = *active_tab_id_holder.lock().unwrap();
                        if let Some(pos) = tabs.iter().position(|t| t.id == cur_active) {
                            let count = tabs.len() as i32;
                            let next_pos = ((pos as i32 + direction).rem_euclid(count)) as usize;
                            let next_id = tabs[next_pos].id;
                            drop(tabs);
                            let _ = proxy.send_event(AppEvent::SwitchTab { id: next_id });
                        }
                    }
                }
                AppEvent::SwitchTabByIndex { index } => {
                    let tabs = tabs_holder.lock().unwrap();
                    if index >= 1 && index <= tabs.len() {
                        let target_id = tabs[index - 1].id;
                        drop(tabs);
                        let _ = proxy.send_event(AppEvent::SwitchTab { id: target_id });
                    }
                }
                AppEvent::McpStateChanged { reload_data } => {
                    let status = mcp_manager.status();
                    let status_json = serde_json::to_string(&status).unwrap_or_else(|_| "{}".to_string());

                    if reload_data {
                        let stored = load_stored_data();
                        let data_json = serde_json::to_string(&stored).unwrap_or_else(|_| "{}".to_string());
                        if let Ok(guard) = left_wv_holder.lock() {
                            if let Some(ref left_wv) = *guard {
                                let js = format!(
                                    "if (window.onMcpDataUpdated) {{ window.onMcpDataUpdated({}, {}); }}",
                                    data_json, status_json
                                );
                                let _ = left_wv.evaluate_script(&js);
                            }
                        }

                        if let Ok(guard) = tabs_holder.lock() {
                            let active_id = *active_tab_id_holder.lock().unwrap();
                            let hitlist_json = serde_json::to_string(&stored.hit_list).unwrap_or_else(|_| "[]".to_string());
                            let hitlist_js = format!("if (window.setHitListData) {{ window.setHitListData({}); }}", hitlist_json);
                            let context_data = serde_json::json!({
                                "candidateProfile": stored.candidate_profile,
                                "specialFields": stored.special_fields,
                            });
                            let context_js = format!(
                                "if (window.__UPDATE_TAILORBIRD_CONTEXT_MENU__) {{ window.__UPDATE_TAILORBIRD_CONTEXT_MENU__({}); }}",
                                context_data
                            );

                            for tab in guard.iter() {
                                if tab.url == "local://hitlist" || tab.url == "local://roster" || tab.title.contains("Roster") {
                                    let _ = tab.webview.evaluate_script(&hitlist_js);
                                }
                                if tab.id == active_id {
                                    let _ = tab.webview.evaluate_script(&context_js);
                                }
                            }
                        }
                    } else if let Ok(guard) = left_wv_holder.lock() {
                        if let Some(ref left_wv) = *guard {
                            let js = format!("if (window.setMcpStatus) {{ window.setMcpStatus({}, false); }}", status_json);
                            let _ = left_wv.evaluate_script(&js);
                        }
                    }
                }
            },
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                mcp_manager.set_enabled(false, |_| {});
                println!("[Tailorbird] Window close requested, exiting application cleanly.");
                *control_flow = ControlFlow::Exit;
            }
            Event::WindowEvent {
                event: WindowEvent::Resized(physical_size),
                ..
            } => {
                let scale_factor = window.scale_factor();
                if let Ok(mut sf) = scale_factor_holder.lock() {
                    *sf = scale_factor;
                }
                let logical_size = physical_size.to_logical::<f64>(scale_factor);
                if let Ok(mut sz) = window_size_holder.lock() {
                    *sz = (logical_size.width, logical_size.height);
                }
                coordinator_for_loop(None);
            }
            Event::WindowEvent {
                event: WindowEvent::ScaleFactorChanged { scale_factor, .. },
                ..
            } => {
                if let Ok(mut sf) = scale_factor_holder.lock() {
                    *sf = scale_factor;
                }
            }
            _ => {}
        }
    });
}

fn format_input_to_url(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed == "about:blank" || trimmed == "local://welcome" || trimmed.eq_ignore_ascii_case("welcome") {
        return "local://welcome".to_string();
    }
    if trimmed == "local://mock" || trimmed.eq_ignore_ascii_case("mock") || trimmed.eq_ignore_ascii_case("test") {
        return "local://mock".to_string();
    }
    if trimmed == "local://roster" || trimmed == "local://hitlist" || trimmed.eq_ignore_ascii_case("roster") || trimmed.eq_ignore_ascii_case("hitlist") {
        return "local://roster".to_string();
    }
    if trimmed == "local://settings" || trimmed.eq_ignore_ascii_case("settings") {
        return "local://settings".to_string();
    }
    if let Some(anchor) = trimmed.strip_prefix("local://settings#") {
        let clean_anchor = anchor.trim();
        return if clean_anchor.is_empty() {
            "local://settings".to_string()
        } else {
            format!("local://settings#{}", clean_anchor)
        };
    }
    if let Some((prefix, anchor)) = trimmed.split_once('#') {
        if prefix.eq_ignore_ascii_case("settings") {
            let clean_anchor = anchor.trim();
            return if clean_anchor.is_empty() {
                "local://settings".to_string()
            } else {
                format!("local://settings#{}", clean_anchor)
            };
        }
    }

    // Explicit protocol schemes
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") || trimmed.starts_with("file://") {
        return trimmed.to_string();
    }

    // Whitespace indicates a multi-word search phrase
    if trimmed.contains(char::is_whitespace) {
        return format_search_url(trimmed);
    }

    // Check for localhost or local IP addresses
    if trimmed.starts_with("localhost") || trimmed.starts_with("127.0.0.1") {
        return format!("http://{}", trimmed);
    }

    // Check for domain-like structure: e.g. "google.com", "boards.greenhouse.io/github", "site.org:8080"
    let host_part = match trimmed.split_once('/') {
        Some((host, _)) => host,
        None => trimmed,
    };

    if host_part.contains('.') && !host_part.starts_with('.') && !host_part.ends_with('.') {
        if let Some(tld) = host_part.rsplit('.').next() {
            let tld_clean = tld.split(':').next().unwrap_or(tld);
            if tld_clean.len() >= 2 && tld_clean.chars().all(|c| c.is_alphanumeric()) {
                return format!("https://{}", trimmed);
            }
        }
    }

    // Fall back to search phrase
    format_search_url(trimmed)
}

fn format_search_url(query: &str) -> String {
    let sanitized: String = query
        .chars()
        .filter(|c| !('\u{F700}'..='\u{F8FF}').contains(c))
        .collect();
    let mut encoded = String::new();
    for b in sanitized.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(b as char);
            }
            b' ' => encoded.push('+'),
            _ => encoded.push_str(&format!("%{:02X}", b)),
        }
    }
    format!("https://www.google.com/search?q={}", encoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_input_to_url_with_scheme() {
        assert_eq!(format_input_to_url("https://github.com"), "https://github.com");
        assert_eq!(format_input_to_url("http://example.com"), "http://example.com");
        assert_eq!(format_input_to_url("file:///path/to/file"), "file:///path/to/file");
        assert_eq!(format_input_to_url("local://roster"), "local://roster");
        assert_eq!(format_input_to_url("local://settings"), "local://settings");
        assert_eq!(format_input_to_url("local://settings#mcp-config"), "local://settings#mcp-config");
        assert_eq!(format_input_to_url("settings#mcp-config"), "local://settings#mcp-config");
        assert!(is_settings_url("local://settings"));
        assert!(is_settings_url("local://settings#mcp-config"));
        assert_eq!(extract_settings_anchor("local://settings#mcp-config"), Some("mcp-config"));
    }

    #[test]
    fn test_format_input_to_url_domain_without_scheme() {
        assert_eq!(format_input_to_url("google.com"), "https://google.com");
        assert_eq!(format_input_to_url("boards.greenhouse.io/company"), "https://boards.greenhouse.io/company");
    }

    #[test]
    fn test_format_input_to_url_localhost() {
        assert_eq!(format_input_to_url("localhost:3000"), "http://localhost:3000");
        assert_eq!(format_input_to_url("127.0.0.1:8080"), "http://127.0.0.1:8080");
    }

    #[test]
    fn test_format_input_to_url_search_query() {
        let result = format_input_to_url("senior rust engineer remote");
        assert!(result.starts_with("https://www.google.com/search?q="));
        assert!(result.contains("senior+rust+engineer+remote"));
    }

    #[test]
    fn test_decode_percent() {
        assert_eq!(decode_percent("Hello%20World"), "Hello World");
        assert_eq!(decode_percent("%2Fpath%2Fto"), "/path/to");
        assert_eq!(decode_percent("normal_text"), "normal_text");
        assert_eq!(decode_percent("broken%2"), "broken%2");
    }

    #[test]
    fn test_ipc_message_deserialization_navigate() {
        let json = r#"{"action": "NAVIGATE", "url": "https://google.com"}"#;
        let msg: IpcMessage = serde_json::from_str(json).expect("NAVIGATE should deserialize");
        match msg {
            IpcMessage::Navigate { url } => assert_eq!(url, "https://google.com"),
            _ => panic!("Expected Navigate variant"),
        }
    }

    #[test]
    fn test_ipc_message_deserialization_copy_to_clipboard() {
        let json = r#"{"action": "COPY_TO_CLIPBOARD", "text": "Strategic value alignment hook"}"#;
        let msg: IpcMessage = serde_json::from_str(json).expect("COPY_TO_CLIPBOARD should deserialize");
        match msg {
            IpcMessage::CopyToClipboard { text } => assert_eq!(text, "Strategic value alignment hook"),
            _ => panic!("Expected CopyToClipboard variant"),
        }
    }

    #[test]
    fn test_ipc_message_deserialization_save_data() {
        let json = r##"{
            "action": "SAVE_DATA",
            "candidateProfile": {
                "fullName": "Penelope Plumage"
            },
            "resumeSource": "",
            "workHistory": [],
            "specialFields": [],
            "prospects": [],
            "searchCriteria": {
                "title": "Senior Caterpillar QA Specialist"
            },
            "splitWidth": 450.0,
            "primaryColor": "#3B82F6"
        }"##;

        let msg: IpcMessage = serde_json::from_str(json).expect("SAVE_DATA should deserialize");
        match msg {
            IpcMessage::SaveData { candidate_profile, search_criteria, primary_color, .. } => {
                let prof = candidate_profile.expect("Profile should be present");
                assert_eq!(prof.full_name, "Penelope Plumage");
                let crit = search_criteria.expect("Search criteria should be present");
                assert_eq!(crit.title, "Senior Caterpillar QA Specialist");
                assert_eq!(primary_color, Some("#3B82F6".to_string()));
            }
            _ => panic!("Expected SaveData variant"),
        }
    }

    #[test]
    fn test_ipc_message_deserialization_hit_list() {
        let json_load = r#"{"action": "LOAD_HIT_LIST"}"#;
        let msg_load: IpcMessage = serde_json::from_str(json_load).expect("LOAD_HIT_LIST should deserialize");
        match msg_load {
            IpcMessage::LoadHitList => {}
            _ => panic!("Expected LoadHitList variant"),
        }

        let json_save = r#"{
            "action": "SAVE_HIT_LIST",
            "hitList": [
                {
                    "id": "t-1",
                    "companyName": "Canopy & Cobwebs Haberdashery",
                    "websiteUrl": "https://canopy-cobwebs.forest",
                    "status": "Targeted"
                }
            ]
        }"#;
        let msg_save: IpcMessage = serde_json::from_str(json_save).expect("SAVE_HIT_LIST should deserialize");
        match msg_save {
            IpcMessage::SaveHitList { hit_list } => {
                assert_eq!(hit_list.len(), 1);
                assert_eq!(hit_list[0].company_name, "Canopy & Cobwebs Haberdashery");
            }
            _ => panic!("Expected SaveHitList variant"),
        }
    }

    #[test]
    fn test_prepare_settings_html() {
        let html = prepare_settings_html("#10B981");
        assert!(html.contains("window.__INITIAL_ACCENT_COLOR__ = \"#10B981\""));
    }

    #[test]
    fn test_prepare_hitlist_html() {
        let target = crate::prospect::HitListTarget {
            id: "test-1".to_string(),
            company_name: "Great Oak Haberdashery".to_string(),
            ..Default::default()
        };
        let html = prepare_hitlist_html(&[target]);
        assert!(html.contains("window.__INITIAL_HITLIST_DATA__ = ["));
        assert!(html.contains("\"companyName\":\"Great Oak Haberdashery\""));
    }

    #[test]
    fn test_ipc_message_deserialization_tab_favicon_detected() {
        let json = r#"{"action": "TAB_FAVICON_DETECTED", "favicon": "https://example.com/favicon.ico"}"#;
        let msg: IpcMessage = serde_json::from_str(json).expect("TAB_FAVICON_DETECTED should deserialize");
        match msg {
            IpcMessage::TabFaviconDetected { favicon } => {
                assert_eq!(favicon, "https://example.com/favicon.ico");
            }
            _ => panic!("Expected TabFaviconDetected variant"),
        }
    }

    #[test]
    fn test_json_for_html_script_escapes_dangerous_chars() {
        let raw = "{\"name\":\"</script><img src=x>&\u{2028}\u{2029}\"}";
        let escaped = json_for_html_script(raw);
        assert!(!escaped.contains('<'));
        assert!(!escaped.contains('>'));
        assert!(!escaped.contains('&'));
        assert!(!escaped.contains('\u{2028}'));
        assert!(!escaped.contains('\u{2029}'));
        assert!(escaped.contains("\\u003c/script\\u003e"));
        assert!(escaped.contains("\\u0026"));
        assert!(escaped.contains("\\u2028"));
        assert!(escaped.contains("\\u2029"));

        let target = crate::prospect::HitListTarget {
            id: "t-xss".to_string(),
            company_name: "</script><script>alert(1)</script>".to_string(),
            ..Default::default()
        };
        let html = prepare_hitlist_html(&[target]);
        assert!(!html.contains("</script><script>alert(1)</script>"));
        assert!(html.contains("\\u003c/script\\u003e\\u003cscript\\u003ealert(1)\\u003c/script\\u003e"));
    }

    #[test]
    fn test_primary_color_validation_and_fallback() {
        assert!(is_valid_hex_color("#818CF8"));
        assert!(is_valid_hex_color("#00ffaa"));
        assert!(!is_valid_hex_color("#fff"));
        assert!(!is_valid_hex_color("818CF8"));
        assert!(!is_valid_hex_color("#12345G"));
        assert!(!is_valid_hex_color("#818CF8; background:url(javascript:alert(1))"));

        assert_eq!(sanitize_primary_color("#10B981"), "#10B981");
        assert_eq!(sanitize_primary_color("  #aabbcc  "), "#aabbcc");
        assert_eq!(sanitize_primary_color("red"), DEFAULT_PRIMARY_COLOR);
        assert_eq!(
            sanitize_primary_color("#123456</style><script>alert(1)</script>"),
            DEFAULT_PRIMARY_COLOR
        );

        let left_html = prepare_left_pane_html("red; }</style><script>alert(1)</script>");
        assert!(left_html.contains(DEFAULT_PRIMARY_COLOR));
        assert!(!left_html.contains("red; }</style><script>alert(1)</script>"));
    }

    #[test]
    fn test_tab_ipc_origin_gating_helpers() {
        // Hit list / outreach roster gating
        assert!(can_access_hitlist(Some("local://roster")));
        assert!(can_access_hitlist(Some("local://hitlist")));
        assert!(!can_access_hitlist(Some("local://settings")));
        assert!(!can_access_hitlist(Some("https://evil.example")));
        assert!(!can_access_hitlist(None));

        // Settings / primary color gating
        assert!(can_set_primary_color(Some("local://settings")));
        assert!(can_set_primary_color(Some("local://settings#mcp-config")));
        assert!(!can_set_primary_color(Some("local://roster")));
        assert!(!can_set_primary_color(Some("https://evil.example")));
        assert!(!can_set_primary_color(None));

        // Clipboard gating
        assert!(can_copy_to_clipboard(Some("local://roster")));
        assert!(can_copy_to_clipboard(Some("local://settings")));
        assert!(!can_copy_to_clipboard(Some("https://evil.example")));
        assert!(!can_copy_to_clipboard(None));

        // OpenNewTab scheme gating
        assert!(is_allowed_open_new_tab(Some("https://wren.example"), "https://owl.example/jobs"));
        assert!(is_allowed_open_new_tab(Some("https://wren.example"), "http://owl.example/jobs"));
        assert!(!is_allowed_open_new_tab(Some("https://wren.example"), "file:///C:/Windows/win.ini"));
        assert!(!is_allowed_open_new_tab(Some("https://wren.example"), "javascript:alert(1)"));
        assert!(!is_allowed_open_new_tab(Some("https://wren.example"), "local://settings"));
        assert!(!is_allowed_open_new_tab(Some("https://wren.example"), "about:blank"));
        assert!(is_allowed_open_new_tab(Some("local://welcome"), "local://mock"));
        assert!(is_allowed_open_new_tab(Some("local://roster"), "https://owl.example"));
        assert!(!is_allowed_open_new_tab(Some("local://roster"), "javascript:alert(1)"));
        assert!(!is_allowed_open_new_tab(Some("local://roster"), "file:///etc/passwd"));

        // Scraped data validation & bounds
        let valid = sanitize_scraped_data(ScrapedData {
            url: "https://wren.example/jobs/1".to_string(),
            job_title: "A".repeat(200),
            company: "B".repeat(150),
        })
        .expect("Valid http scraped data should pass");
        assert_eq!(valid.job_title.chars().count(), 120);
        assert_eq!(valid.company.chars().count(), 80);

        assert!(sanitize_scraped_data(ScrapedData {
            url: "javascript:alert(1)".to_string(),
            job_title: "Nest Architect".to_string(),
            company: "Wren Industries".to_string(),
        })
        .is_none());
    }
}
