#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autofill;
mod html;
mod ipc;
mod mcp;
mod platform;
mod prospect;
mod resume;
mod tabs;
mod url;

use std::sync::Arc;
#[cfg(target_os = "windows")]
use std::sync::Mutex;

use base64::Engine;
use tao::{
    dpi::{LogicalPosition, LogicalSize, Position, Size},
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    window::{Theme, Window, WindowBuilder},
};
#[cfg(target_os = "windows")]
use tao::platform::windows::WindowExtWindows;
use wry::{NewWindowResponse, Rect, WebView, WebViewBuilder};
#[cfg(target_os = "windows")]
use wry::{WebViewBuilderExtWindows, WebViewExtWindows};

use crate::autofill::{generate_autofill_script, generate_context_menu_script, FilePayload};
use crate::html::{
    prepare_hitlist_html, prepare_left_pane_html, prepare_settings_html_with_anchor,
    prepare_toolbar_html, prepare_welcome_html, sanitize_primary_color, DEFAULT_PRIMARY_COLOR,
    MOCK_JOB_HTML,
};
use crate::ipc::{
    can_access_hitlist, can_copy_to_clipboard, can_set_primary_color, handle_common_shortcut_ipc,
    is_allowed_open_new_tab, sanitize_scraped_data, AppEvent, IpcMessage, GLOBAL_SHORTCUTS_SCRIPT,
    SCRAPE_PAGE_SCRIPT,
};
use crate::mcp::{McpManager, DEFAULT_MCP_PORT};
use crate::prospect::{load_stored_data, try_update_stored_data, update_stored_data};
use crate::resume::{load_resume_text, parse_work_history};
use crate::tabs::{content_bounds, sync_tabs, sync_url, BrowserTab, TabFactory};
use crate::url::{
    extract_settings_anchor, format_input_to_url, format_search_url, has_http_scheme,
    is_hitlist_url, is_settings_url, unwrap_safety_url,
};

const LEFT_PANE_WIDTH: f64 = 420.0;
const TOOLBAR_HEIGHT: f64 = 78.0;
const DEFAULT_WINDOW_WIDTH: f64 = 1280.0;
const DEFAULT_WINDOW_HEIGHT: f64 = 750.0;
const MAX_ATTACHMENT_BYTES: u64 = 15 * 1024 * 1024; // 15 MB

fn load_attachment_file(path_str: &str, default_name: &str) -> Option<FilePayload> {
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
            eprintln!(
                "[Tailorbird Host] Failed to read attachment {}: {}",
                p.display(),
                e
            );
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
    Some(FilePayload {
        file_name,
        mime_type,
        base64_data,
    })
}

struct AppState {
    left_webview: WebView,
    toolbar_webview: WebView,
    tabs: Vec<BrowserTab>,
    active_tab_id: usize,
    next_tab_id: usize,
    left_width: f64,
    win_size: (f64, f64),
    scale_factor: f64,
    pending_scrape_tab: Option<(usize, std::time::Instant)>,
    tab_factory: TabFactory,
    mcp_manager: Arc<McpManager>,
    proxy: EventLoopProxy<AppEvent>,
    #[cfg(target_os = "windows")]
    resize_metrics: Arc<Mutex<platform::ResizeMetrics>>,
    #[cfg(target_os = "windows")]
    hwnd_raw: isize,
}

impl AppState {
    fn current_tab_bounds(&self) -> Rect {
        content_bounds(
            self.left_width,
            self.win_size.0,
            self.win_size.1,
            TOOLBAR_HEIGHT,
        )
    }

    fn update_layout(&mut self, new_width: Option<f64>) {
        let (win_width, win_height) = self.win_size;
        let cur_lw = new_width.unwrap_or(self.left_width);

        let min_w = 220.0;
        let max_w = (win_width - 250.0).max(min_w);
        let clamped_lw = cur_lw.clamp(min_w, max_w);
        self.left_width = clamped_lw;

        #[cfg(target_os = "windows")]
        if let Ok(mut m) = self.resize_metrics.lock() {
            m.left_width = clamped_lw;
            m.win_width = win_width;
            m.scale_factor = self.scale_factor;
        }

        let right_width = (win_width - clamped_lw).max(0.0);
        let target_height = (win_height - TOOLBAR_HEIGHT).max(0.0);

        let _ = self.left_webview.set_bounds(Rect {
            position: Position::Logical(LogicalPosition::new(0.0, 0.0)),
            size: Size::Logical(LogicalSize::new(clamped_lw, win_height)),
        });
        let _ = self.toolbar_webview.set_bounds(Rect {
            position: Position::Logical(LogicalPosition::new(clamped_lw, 0.0)),
            size: Size::Logical(LogicalSize::new(right_width, TOOLBAR_HEIGHT)),
        });
        if let Some(tab) = self.tabs.iter().find(|t| t.id == self.active_tab_id) {
            let _ = tab.webview.set_bounds(Rect {
                position: Position::Logical(LogicalPosition::new(clamped_lw, TOOLBAR_HEIGHT)),
                size: Size::Logical(LogicalSize::new(right_width, target_height)),
            });
        }
    }

    fn sync_toolbar_tabs(&self) {
        sync_tabs(&self.toolbar_webview, &self.tabs, self.active_tab_id);
    }

    fn sync_toolbar_url(&self, url: &str) {
        sync_url(&self.toolbar_webview, url);
    }

    fn allocate_tab_id(&mut self) -> usize {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        id
    }

    fn handle_left_pane_ipc(&mut self, msg: IpcMessage) {
        match msg {
            IpcMessage::Autofill { mut data } => {
                println!(
                    "[Tailorbird Host] Triggering AUTOFILL for: {}",
                    data.full_name
                );

                data.resume_file = load_attachment_file(&data.resume_path, "Resume.pdf");
                data.cover_letter_file =
                    load_attachment_file(&data.cover_letter_path, "Cover_Letter.pdf");

                let injection_script = generate_autofill_script(&data);

                if let Some(tab) = self.tabs.iter().find(|t| t.id == self.active_tab_id) {
                    if let Err(e) = tab.webview.evaluate_script(&injection_script) {
                        eprintln!("[Tailorbird Host] Script injection error: {:?}", e);
                    } else {
                        println!("[Tailorbird Host] Autofill script injected into active tab pane.");
                    }
                }
            }
            IpcMessage::Navigate { url } => {
                let _ = self.proxy.send_event(AppEvent::NavigateActiveTab { url });
            }
            IpcMessage::RunSearch { query } => {
                let _ = self.proxy.send_event(AppEvent::RunSearch { query });
            }
            IpcMessage::OpenNewTab { url } => {
                let _ = self.proxy.send_event(AppEvent::CreateTab {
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
                    let js = format!(
                        "if (window.setResumePath) {{ window.setResumePath({}); }}",
                        serde_json::to_string(&path_str).unwrap_or_default()
                    );
                    let _ = self.left_webview.evaluate_script(&js);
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
                    let js = format!(
                        "if (window.setCoverLetterPath) {{ window.setCoverLetterPath({}); }}",
                        serde_json::to_string(&path_str).unwrap_or_default()
                    );
                    let _ = self.left_webview.evaluate_script(&js);
                }
            }
            IpcMessage::ImportResume { source } => {
                let proxy_import = self.proxy.clone();
                std::thread::spawn(move || {
                    println!(
                        "[Tailorbird Host] Importing and scanning resume from: {}",
                        source
                    );
                    let result = load_resume_text(&source).map(|text| {
                        let entries = parse_work_history(&text);
                        println!(
                            "[Tailorbird Host] Successfully parsed {} work history entries.",
                            entries.len()
                        );
                        entries
                    });
                    let _ = proxy_import.send_event(AppEvent::ResumeImported { result });
                });
            }
            IpcMessage::ExportProspectsCsv { csv } => {
                let _ = self.proxy.send_event(AppEvent::ExportProspectsCsv { csv });
            }
            IpcMessage::StartResize => {
                #[cfg(target_os = "windows")]
                {
                    if let Ok(mut m) = self.resize_metrics.lock() {
                        m.left_width = self.left_width;
                        m.win_width = self.win_size.0;
                        m.scale_factor = self.scale_factor;
                    }
                    platform::spawn_windows_split_resize(
                        self.hwnd_raw,
                        self.resize_metrics.clone(),
                        self.proxy.clone(),
                    );
                }
            }
            IpcMessage::SetLeftWidth { width } => {
                self.update_layout(Some(width));
            }
            IpcMessage::SetPrimaryColor { color } => {
                self.apply_primary_color(&color);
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
                let cur_w = split_width.unwrap_or(self.left_width);
                let update_res = update_stored_data(|data| {
                    let chosen_color = primary_color
                        .map(|c| sanitize_primary_color(&c))
                        .or_else(|| data.primary_color.as_deref().map(sanitize_primary_color));
                    data.candidate_profile = candidate_profile;
                    data.resume_source = resume_source;
                    data.cover_letter_source = cover_letter_source;
                    data.work_history = work_history;
                    data.special_fields = special_fields;
                    data.prospects = prospects;
                    data.search_criteria = search_criteria;
                    data.split_width = Some(cur_w);
                    data.drawer_states = drawer_states;
                    data.primary_color = chosen_color.clone();
                    data.prune_orphaned_mcp_reverts();
                    (
                        chosen_color,
                        serde_json::json!({
                            "candidateProfile": data.candidate_profile,
                            "specialFields": data.special_fields,
                        }),
                    )
                });

                match update_res {
                    Ok((chosen_color, context_data)) => {
                        if let Some(ref col) = chosen_color {
                            let js = format!(
                                "if (window.setPrimaryColor) {{ window.setPrimaryColor({}); }}",
                                serde_json::to_string(col).unwrap_or_default()
                            );
                            let _ = self.toolbar_webview.evaluate_script(&js);
                        }
                        if let Some(tab) = self.tabs.iter().find(|t| t.id == self.active_tab_id) {
                            let js = format!(
                                "if (window.__UPDATE_TAILORBIRD_CONTEXT_MENU__) {{ window.__UPDATE_TAILORBIRD_CONTEXT_MENU__({}); }}",
                                context_data
                            );
                            let _ = tab.webview.evaluate_script(&js);
                        }
                    }
                    Err(e) => {
                        eprintln!("[Tailorbird Host] Error saving app data: {}", e);
                    }
                }
            }
            IpcMessage::LoadData => {
                let data = load_stored_data();
                let json_str = serde_json::to_string(&data).unwrap_or_else(|_| "{}".to_string());
                let mcp_status_str = serde_json::to_string(&self.mcp_manager.status())
                    .unwrap_or_else(|_| "{}".to_string());
                let js = format!(
                    "if (window.setAllData) {{ window.setAllData({}); }} if (window.setMcpStatus) {{ window.setMcpStatus({}, false); }}",
                    json_str, mcp_status_str
                );
                let _ = self.left_webview.evaluate_script(&js);
            }
            IpcMessage::SetMcpEnabled { enabled } => {
                let proxy_for_mcp = self.proxy.clone();
                self.mcp_manager.set_enabled(enabled, move |_summary| {
                    let _ = proxy_for_mcp.send_event(AppEvent::McpStateChanged {
                        reload_data: true,
                    });
                });
                let _ = self.proxy.send_event(AppEvent::McpStateChanged {
                    reload_data: false,
                });
            }
            IpcMessage::McpRevertItem { scope, key } => {
                match try_update_stored_data(|data| {
                    let reverted = data.revert_mcp_item(&scope, &key);
                    let changed = reverted.is_some();
                    Ok((reverted, changed))
                }) {
                    Ok(Some(label)) => {
                        println!("[Tailorbird MCP] {}", label);
                        self.mcp_manager.set_last_action(label);
                        let _ = self.proxy.send_event(AppEvent::McpStateChanged {
                            reload_data: true,
                        });
                    }
                    Ok(None) => {}
                    Err(e) => {
                        eprintln!("[Tailorbird MCP] Failed to revert item {}/{}: {}", scope, key, e);
                    }
                }
            }
            IpcMessage::McpAcceptItem { scope, key } => {
                if let Err(e) = try_update_stored_data(|data| {
                    let changed = data.accept_mcp_item(&scope, &key);
                    Ok(((), changed))
                }) {
                    eprintln!("[Tailorbird MCP] Failed to accept item {}/{}: {}", scope, key, e);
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

    fn handle_tab_ipc(&mut self, tab_id: usize, msg: IpcMessage) {
        let cur_url = self
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .map(|t| t.url.clone());

        if handle_common_shortcut_ipc(&msg, &self.proxy, Some(cur_url.as_deref())) {
            return;
        }

        match msg {
            IpcMessage::RecordPageData { data } => {
                let scrape_authorized = match self.pending_scrape_tab {
                    Some((expected_tab_id, started_at))
                        if expected_tab_id == tab_id
                            && started_at.elapsed() <= std::time::Duration::from_secs(10) =>
                    {
                        self.pending_scrape_tab = None;
                        true
                    }
                    _ => false,
                };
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
                println!(
                    "[Tailorbird Host] Scraped listing: {} at {}",
                    data.job_title, data.company
                );
                let js_left = format!(
                    "if (window.addProspectRow) {{ window.addProspectRow({}); }}",
                    serde_json::to_string(&data).unwrap_or_default()
                );
                let _ = self.left_webview.evaluate_script(&js_left);

                let js_tb = format!(
                    "if (window.showRecordSuccess) {{ window.showRecordSuccess({}); }}",
                    serde_json::to_string(&data.company).unwrap_or_default()
                );
                let _ = self.toolbar_webview.evaluate_script(&js_tb);
            }
            IpcMessage::SaveHitList { hit_list } => {
                if !can_access_hitlist(cur_url.as_deref()) {
                    eprintln!(
                        "[Tailorbird Security] Blocked SAVE_HIT_LIST from non-roster tab #{} ({:?})",
                        tab_id, cur_url
                    );
                    return;
                }
                match update_stored_data(|data| {
                    data.hit_list = hit_list;
                    data.prune_orphaned_mcp_reverts();
                    data.hit_list.len()
                }) {
                    Ok(count) => {
                        println!(
                            "[Tailorbird Host] Successfully saved {} outreach roster targets.",
                            count
                        );
                        let js = format!(
                            "if (window.updateHitListCount) {{ window.updateHitListCount({}); }}",
                            count
                        );
                        let _ = self.left_webview.evaluate_script(&js);
                    }
                    Err(e) => {
                        eprintln!("[Tailorbird Host] Error saving outreach roster: {}", e);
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
                let data_json =
                    serde_json::to_string(&stored.hit_list).unwrap_or_else(|_| "[]".to_string());
                let reverts_json = serde_json::to_string(&stored.mcp_reverts.outreach)
                    .unwrap_or_else(|_| "{}".to_string());
                let js = format!(
                    "if (window.setHitListData) {{ window.setHitListData({}, {}); }}",
                    data_json, reverts_json
                );
                if let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) {
                    let _ = tab.webview.evaluate_script(&js);
                }
            }
            IpcMessage::McpRevertItem { scope, key } => {
                if !can_access_hitlist(cur_url.as_deref()) || scope != "outreach" {
                    eprintln!(
                        "[Tailorbird Security] Blocked MCP_REVERT_ITEM ({}) from tab #{} ({:?})",
                        scope, tab_id, cur_url
                    );
                    return;
                }
                match try_update_stored_data(|data| {
                    let reverted = data.revert_mcp_item(&scope, &key);
                    let changed = reverted.is_some();
                    Ok((reverted, changed))
                }) {
                    Ok(Some(label)) => {
                        println!("[Tailorbird MCP] {}", label);
                        self.mcp_manager.set_last_action(label);
                        let _ = self.proxy.send_event(AppEvent::McpStateChanged {
                            reload_data: true,
                        });
                    }
                    Ok(None) => {}
                    Err(e) => {
                        eprintln!("[Tailorbird MCP] Failed to revert outreach item {}: {}", key, e);
                    }
                }
            }
            IpcMessage::McpAcceptItem { scope, key } => {
                if !can_access_hitlist(cur_url.as_deref()) || scope != "outreach" {
                    eprintln!(
                        "[Tailorbird Security] Blocked MCP_ACCEPT_ITEM ({}) from tab #{} ({:?})",
                        scope, tab_id, cur_url
                    );
                    return;
                }
                if let Err(e) = try_update_stored_data(|data| {
                    let changed = data.accept_mcp_item(&scope, &key);
                    Ok(((), changed))
                }) {
                    eprintln!("[Tailorbird MCP] Failed to accept outreach item {}: {}", key, e);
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
                let _ = self.proxy.send_event(AppEvent::CreateTab {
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
                self.apply_primary_color(&color);
            }
            IpcMessage::TabFaviconDetected { favicon } => {
                let trimmed = favicon.trim();
                if has_http_scheme(trimmed) || trimmed.starts_with("data:image/") {
                    let _ = self.proxy.send_event(AppEvent::TabFaviconChanged {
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

    fn apply_primary_color(&self, raw_color: &str) {
        let color = sanitize_primary_color(raw_color);
        println!("[Tailorbird EventLoop] SetPrimaryColor applied: {}", color);
        if let Err(e) = update_stored_data(|data| {
            data.primary_color = Some(color.clone());
        }) {
            eprintln!("[Tailorbird Host] Error saving primary color: {}", e);
        }

        // 1. Update Left Control Panel
        let js_left = format!(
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
        if let Err(e) = self.left_webview.evaluate_script(&js_left) {
            eprintln!(
                "[Tailorbird Host] Failed to evaluate applyPrimaryColor on left_wv: {:?}",
                e
            );
        } else {
            println!(
                "[Tailorbird Host] Successfully dispatched primary color to left_wv: {}",
                color
            );
        }

        // 2. Update Browser Toolbar
        let js_tb = format!(
            "if (window.setPrimaryColor) {{ window.setPrimaryColor({}); }}",
            serde_json::to_string(&color).unwrap_or_default()
        );
        let _ = self.toolbar_webview.evaluate_script(&js_tb);

        // 3. Update all open tabs (settings, hitlist, etc.)
        let js_settings = format!(
            "if (window.setInitialAccentColor) {{ window.setInitialAccentColor({}); }}",
            serde_json::to_string(&color).unwrap_or_default()
        );
        let js_tab = format!(
            "if (window.setPrimaryColor) {{ window.setPrimaryColor({}); }}",
            serde_json::to_string(&color).unwrap_or_default()
        );
        for tab in &self.tabs {
            let _ = tab.webview.evaluate_script(&js_settings);
            let _ = tab.webview.evaluate_script(&js_tab);
        }
    }

    fn handle_create_tab(&mut self, window: &Window, url: String, activate: bool) {
        let formatted_url = format_input_to_url(&url);
        let bounds = self.current_tab_bounds();

        // Only deduplicate singleton local utility pages (Outreach Roster and Settings).
        let is_singleton_page = is_hitlist_url(&formatted_url) || is_settings_url(&formatted_url);
        let already_open_id = if is_singleton_page {
            self.tabs
                .iter()
                .find(|t| {
                    (is_hitlist_url(&formatted_url)
                        && (is_hitlist_url(&t.url) || t.title.contains("Roster")))
                        || (is_settings_url(&formatted_url)
                            && (is_settings_url(&t.url) || t.title.contains("Settings")))
                })
                .map(|t| t.id)
        } else {
            None
        };

        if let Some(existing_id) = already_open_id {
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
            let hitlist_js = if is_hitlist_url(&formatted_url) {
                let data_json =
                    serde_json::to_string(&stored.hit_list).unwrap_or_else(|_| "[]".to_string());
                let reverts_json = serde_json::to_string(&stored.mcp_reverts.outreach)
                    .unwrap_or_else(|_| "{}".to_string());
                format!(
                    "if (window.setHitListData) {{ window.setHitListData({}, {}); }}",
                    data_json, reverts_json
                )
            } else {
                String::new()
            };

            for t in &mut self.tabs {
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
            self.active_tab_id = existing_id;
            self.sync_toolbar_url(&formatted_url);
            self.sync_toolbar_tabs();
        } else {
            let new_id = self.allocate_tab_id();
            println!(
                "[Tailorbird Host] Creating tab #{} with URL: {}",
                new_id, formatted_url
            );

            match self.tab_factory.make_tab_webview(
                window,
                &self.left_webview,
                new_id,
                &formatted_url,
                bounds,
                activate,
            ) {
                Ok(wv) => {
                    let initial_title = if formatted_url == "local://welcome" {
                        "Welcome".to_string()
                    } else if formatted_url == "local://mock" {
                        "Tailorbird Test Bench".to_string()
                    } else if is_hitlist_url(&formatted_url) {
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

                    self.tabs.push(new_tab);

                    if activate {
                        for t in &mut self.tabs {
                            if t.id != new_id {
                                let _ = t.webview.set_visible(false);
                            }
                        }
                        self.active_tab_id = new_id;
                        self.sync_toolbar_url(&formatted_url);
                    }

                    self.sync_toolbar_tabs();
                }
                Err(e) => {
                    eprintln!("[Tailorbird Host] Error creating tab #{}: {:?}", new_id, e);
                }
            }
        }
    }

    fn handle_run_search(&mut self, window: &Window, query: String) {
        let search_url = if query.trim().is_empty() {
            "https://www.google.com".to_string()
        } else {
            format_search_url(&query)
        };
        let bounds = self.current_tab_bounds();

        let existing_search_id = self
            .tabs
            .iter()
            .find(|t| {
                t.is_search || t.url.contains("google.com/search") || t.title == "Job Search"
            })
            .map(|t| t.id);

        if let Some(search_id) = existing_search_id {
            println!(
                "[Tailorbird Host] Reusing existing search tab #{}, navigating to: {}",
                search_id, search_url
            );
            for t in &mut self.tabs {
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
            self.active_tab_id = search_id;
            self.sync_toolbar_url(&search_url);
            self.sync_toolbar_tabs();
        } else {
            let new_id = self.allocate_tab_id();
            println!(
                "[Tailorbird Host] Launching new search tab #{} with URL: {}",
                new_id, search_url
            );

            match self.tab_factory.make_tab_webview(
                window,
                &self.left_webview,
                new_id,
                &search_url,
                bounds,
                true,
            ) {
                Ok(wv) => {
                    let new_tab = BrowserTab {
                        id: new_id,
                        title: "Job Search".to_string(),
                        url: search_url.clone(),
                        favicon: None,
                        webview: wv,
                        is_search: true,
                    };

                    for t in &mut self.tabs {
                        let _ = t.webview.set_visible(false);
                    }
                    self.tabs.push(new_tab);
                    self.active_tab_id = new_id;
                    self.sync_toolbar_url(&search_url);
                    self.sync_toolbar_tabs();
                }
                Err(e) => {
                    eprintln!(
                        "[Tailorbird Host] Error creating search tab #{}: {:?}",
                        new_id, e
                    );
                }
            }
        }
    }

    fn handle_event(&mut self, window: &Window, app_event: AppEvent) {
        match app_event {
            AppEvent::LeftPaneIpc { msg } => self.handle_left_pane_ipc(*msg),
            AppEvent::TabIpc { tab_id, msg } => self.handle_tab_ipc(tab_id, *msg),
            AppEvent::TabNewWindowRequest { tab_id, url } => {
                let cur_url = self
                    .tabs
                    .iter()
                    .find(|t| t.id == tab_id)
                    .map(|t| t.url.as_str());
                if is_allowed_open_new_tab(cur_url, &url) {
                    self.handle_create_tab(window, url, true);
                } else if !url.is_empty() && url != "about:blank" {
                    eprintln!(
                        "[Tailorbird Security] Blocked new window request from tab #{} ({:?}) to: {}",
                        tab_id, cur_url, url
                    );
                }
            }
            AppEvent::CreateTab { url, activate } => self.handle_create_tab(window, url, activate),
            AppEvent::SwitchTab { id } => {
                let bounds = self.current_tab_bounds();
                let mut active_url = String::new();
                for t in &mut self.tabs {
                    if t.id == id {
                        let _ = t.webview.set_bounds(bounds);
                        let _ = t.webview.set_visible(true);
                        let _ = t.webview.focus();
                        active_url = t.url.clone();
                    } else {
                        let _ = t.webview.set_visible(false);
                    }
                }
                self.active_tab_id = id;
                self.sync_toolbar_url(&active_url);
                self.sync_toolbar_tabs();
            }
            AppEvent::CloseTab { id } => {
                if self.tabs.len() <= 1 {
                    if let Some(t) = self.tabs.first_mut() {
                        let welcome_html = prepare_welcome_html();
                        let _ = t.webview.load_html(&welcome_html);
                        t.url = "local://welcome".to_string();
                        t.title = "Welcome".to_string();
                        t.is_search = false;
                        self.active_tab_id = t.id;
                    }
                    self.sync_toolbar_url("local://welcome");
                    self.sync_toolbar_tabs();
                    return;
                }

                let cur_active = self.active_tab_id;
                if let Some(idx) = self.tabs.iter().position(|t| t.id == id) {
                    let _ = self.tabs[idx].webview.set_visible(false);
                    self.tabs.remove(idx);

                    if cur_active == id {
                        let new_idx = idx.min(self.tabs.len() - 1);
                        let next_id = self.tabs[new_idx].id;
                        let bounds = self.current_tab_bounds();
                        let active_url = self.tabs[new_idx].url.clone();
                        let _ = self.tabs[new_idx].webview.set_bounds(bounds);
                        let _ = self.tabs[new_idx].webview.set_visible(true);
                        let _ = self.tabs[new_idx].webview.focus();

                        self.active_tab_id = next_id;
                        self.sync_toolbar_url(&active_url);
                        self.sync_toolbar_tabs();
                    } else {
                        self.sync_toolbar_tabs();
                    }
                }
            }
            AppEvent::TabTitleChanged { id, title } => {
                if !title.is_empty() {
                    if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) {
                        tab.title = title;
                    }
                    self.sync_toolbar_tabs();
                }
            }
            AppEvent::TabFaviconChanged { id, favicon } => {
                if !favicon.is_empty() {
                    let mut changed = false;
                    if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) {
                        if tab.favicon.as_deref() != Some(&favicon) {
                            tab.favicon = Some(favicon);
                            changed = true;
                        }
                    }
                    if changed {
                        self.sync_toolbar_tabs();
                    }
                }
            }
            AppEvent::TabPageLoaded { id, url } => {
                let cur_active = self.active_tab_id;
                let mut omnibar_to_sync: Option<String> = None;

                if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) {
                    let clean_url = unwrap_safety_url(&url);
                    if clean_url != url {
                        println!(
                            "[Tailorbird Tab #{}] Auto-redirecting safety/go to: {}",
                            id, clean_url
                        );
                        let js_redir = format!(
                            "window.location.replace({});",
                            serde_json::to_string(&clean_url).unwrap_or_default()
                        );
                        let _ = tab.webview.evaluate_script(&js_redir);
                        return;
                    }

                    let is_blank_or_data =
                        url.is_empty() || url == "about:blank" || url.starts_with("data:");
                    let is_currently_local = tab.url.starts_with("local://");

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
                            omnibar_to_sync = Some(omnibar_url.to_string());
                        }
                        let stored = load_stored_data();
                        let context_data = serde_json::json!({
                            "candidateProfile": stored.candidate_profile,
                            "specialFields": stored.special_fields,
                        });
                        let js = format!(
                            "if (window.__UPDATE_TAILORBIRD_CONTEXT_MENU__) {{ window.__UPDATE_TAILORBIRD_CONTEXT_MENU__({}); }}",
                            context_data
                        );
                        let _ = tab.webview.evaluate_script(&js);
                    }
                }
                if let Some(ref u) = omnibar_to_sync {
                    self.sync_toolbar_url(u);
                }
                self.sync_toolbar_tabs();
            }
            AppEvent::NavigateActiveTab { url } => {
                let formatted = format_input_to_url(&url);
                let cur_active = self.active_tab_id;
                let mut navigated = false;
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == cur_active) {
                    navigated = true;
                    if formatted.starts_with("local://")
                        || (!formatted.contains("google.com/search")
                            && !formatted.contains("bing.com/search")
                            && !formatted.contains("duckduckgo.com"))
                    {
                        tab.is_search = false;
                    }
                    if formatted == "local://welcome" {
                        let welcome_html = prepare_welcome_html();
                        let _ = tab.webview.load_html(&welcome_html);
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
                        let js = format!(
                            "if (window.__UPDATE_TAILORBIRD_CONTEXT_MENU__) {{ window.__UPDATE_TAILORBIRD_CONTEXT_MENU__({}); }}",
                            context_data
                        );
                        let _ = tab.webview.evaluate_script(&js);
                    } else if is_hitlist_url(&formatted) {
                        let stored = load_stored_data();
                        let html =
                            prepare_hitlist_html(&stored.hit_list, &stored.mcp_reverts.outreach);
                        let _ = tab.webview.load_html(&html);
                        tab.url = "local://roster".to_string();
                        tab.title = "Outreach Roster".to_string();
                        let data_json = serde_json::to_string(&stored.hit_list)
                            .unwrap_or_else(|_| "[]".to_string());
                        let reverts_json = serde_json::to_string(&stored.mcp_reverts.outreach)
                            .unwrap_or_else(|_| "{}".to_string());
                        let js = format!(
                            "if (window.setHitListData) {{ window.setHitListData({}, {}); }}",
                            data_json, reverts_json
                        );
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
                }
                if navigated {
                    self.sync_toolbar_url(&formatted);
                }
                self.sync_toolbar_tabs();
            }
            AppEvent::RunSearch { query } => self.handle_run_search(window, query),
            #[cfg(target_os = "windows")]
            AppEvent::SetLeftWidth { width } => self.update_layout(Some(width)),
            AppEvent::Back => {
                if let Some(tab) = self.tabs.iter().find(|t| t.id == self.active_tab_id) {
                    let _ = tab.webview.go_back();
                }
            }
            AppEvent::Forward => {
                if let Some(tab) = self.tabs.iter().find(|t| t.id == self.active_tab_id) {
                    let _ = tab.webview.go_forward();
                }
            }
            AppEvent::Reload => {
                let cur_active = self.active_tab_id;
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == cur_active) {
                    if is_hitlist_url(&tab.url) {
                        let stored = load_stored_data();
                        let html =
                            prepare_hitlist_html(&stored.hit_list, &stored.mcp_reverts.outreach);
                        let _ = tab.webview.load_html(&html);
                        let data_json = serde_json::to_string(&stored.hit_list)
                            .unwrap_or_else(|_| "[]".to_string());
                        let reverts_json = serde_json::to_string(&stored.mcp_reverts.outreach)
                            .unwrap_or_else(|_| "{}".to_string());
                        let js = format!(
                            "if (window.setHitListData) {{ window.setHitListData({}, {}); }}",
                            data_json, reverts_json
                        );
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
                        let js = format!(
                            "if (window.__UPDATE_TAILORBIRD_CONTEXT_MENU__) {{ window.__UPDATE_TAILORBIRD_CONTEXT_MENU__({}); }}",
                            context_data
                        );
                        let _ = tab.webview.evaluate_script(&js);
                    } else if tab.url == "local://welcome" {
                        let welcome_html = prepare_welcome_html();
                        let _ = tab.webview.load_html(&welcome_html);
                    } else {
                        let _ = tab.webview.reload();
                    }
                }
            }
            AppEvent::Home => {
                let cur_active = self.active_tab_id;
                let mut went_home = false;
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == cur_active) {
                    let welcome_html = prepare_welcome_html();
                    let _ = tab.webview.load_html(&welcome_html);
                    tab.url = "local://welcome".to_string();
                    tab.title = "Welcome".to_string();
                    went_home = true;
                }
                if went_home {
                    self.sync_toolbar_url("local://welcome");
                }
                self.sync_toolbar_tabs();
            }
            AppEvent::ScrapeCurrentPage => {
                println!("[Tailorbird Host] Triggering page scraper on active tab...");
                let active_id = self.active_tab_id;
                if let Some(tab) = self.tabs.iter().find(|t| t.id == active_id) {
                    self.pending_scrape_tab = Some((active_id, std::time::Instant::now()));
                    let _ = tab.webview.evaluate_script(SCRAPE_PAGE_SCRIPT);
                }
            }
            AppEvent::ResumeImported { result } => match result {
                Ok(entries) => {
                    let json_entries =
                        serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string());
                    let js = format!(
                        "if (window.setWorkHistory) {{ window.setWorkHistory({}); }}",
                        json_entries
                    );
                    let _ = self.left_webview.evaluate_script(&js);
                }
                Err(err) => {
                    eprintln!("[Tailorbird Host] Error reading resume: {}", err);
                    let err_json = serde_json::to_string(&err).unwrap_or_default();
                    let js = format!(
                        "if (window.showErrorAlert) {{ window.showErrorAlert({}, 'Failed to Read Resume'); }} else {{ alert({}); }}",
                        err_json, err_json
                    );
                    let _ = self.left_webview.evaluate_script(&js);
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
                let _ = self.proxy.send_event(AppEvent::CloseTab {
                    id: self.active_tab_id,
                });
            }
            AppEvent::FocusOmnibar => {
                let _ = self.toolbar_webview.focus();
                let _ = self
                    .toolbar_webview
                    .evaluate_script("if (window.focusOmnibar) { window.focusOmnibar(); }");
            }
            AppEvent::FocusActiveTab => {
                if let Some(tab) = self.tabs.iter().find(|t| t.id == self.active_tab_id) {
                    let _ = tab.webview.focus();
                }
            }
            AppEvent::CycleTab { direction } => {
                if self.tabs.len() > 1 {
                    if let Some(pos) = self.tabs.iter().position(|t| t.id == self.active_tab_id) {
                        let count = self.tabs.len() as i32;
                        let next_pos = (pos as i32 + direction).rem_euclid(count) as usize;
                        let next_id = self.tabs[next_pos].id;
                        let _ = self.proxy.send_event(AppEvent::SwitchTab { id: next_id });
                    }
                }
            }
            AppEvent::SwitchTabByIndex { index } => {
                if index >= 1 && index <= self.tabs.len() {
                    let target_id = self.tabs[index - 1].id;
                    let _ = self.proxy.send_event(AppEvent::SwitchTab { id: target_id });
                }
            }
            AppEvent::McpStateChanged { reload_data } => {
                let status = self.mcp_manager.status();
                let status_json =
                    serde_json::to_string(&status).unwrap_or_else(|_| "{}".to_string());

                if reload_data {
                    let stored = load_stored_data();
                    let data_json =
                        serde_json::to_string(&stored).unwrap_or_else(|_| "{}".to_string());
                    let js_left = format!(
                        "if (window.onMcpDataUpdated) {{ window.onMcpDataUpdated({}, {}); }}",
                        data_json, status_json
                    );
                    let _ = self.left_webview.evaluate_script(&js_left);

                    let hitlist_json = serde_json::to_string(&stored.hit_list)
                        .unwrap_or_else(|_| "[]".to_string());
                    let outreach_reverts_json = serde_json::to_string(&stored.mcp_reverts.outreach)
                        .unwrap_or_else(|_| "{}".to_string());
                    let hitlist_js = format!(
                        "if (window.setHitListData) {{ window.setHitListData({}, {}); }}",
                        hitlist_json, outreach_reverts_json
                    );
                    let context_data = serde_json::json!({
                        "candidateProfile": stored.candidate_profile,
                        "specialFields": stored.special_fields,
                    });
                    let context_js = format!(
                        "if (window.__UPDATE_TAILORBIRD_CONTEXT_MENU__) {{ window.__UPDATE_TAILORBIRD_CONTEXT_MENU__({}); }}",
                        context_data
                    );

                    for tab in &self.tabs {
                        if is_hitlist_url(&tab.url) || tab.title.contains("Roster") {
                            let _ = tab.webview.evaluate_script(&hitlist_js);
                        }
                        if tab.id == self.active_tab_id {
                            let _ = tab.webview.evaluate_script(&context_js);
                        }
                    }
                } else {
                    let js = format!(
                        "if (window.setMcpStatus) {{ window.setMcpStatus({}, false); }}",
                        status_json
                    );
                    let _ = self.left_webview.evaluate_script(&js);
                }
            }
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("============================================================");
    println!("  Tailorbird — Dual-Pane Specialized Job-Search Browser");
    println!("============================================================");

    #[cfg(target_os = "macos")]
    platform::setup_macos_menu();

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

    if let Some(icon) = platform::load_window_icon() {
        win_builder = win_builder.with_window_icon(Some(icon));
    }

    let window = win_builder.build(&event_loop)?;

    #[cfg(target_os = "windows")]
    let hwnd_raw = window.hwnd();

    #[cfg(target_os = "windows")]
    platform::apply_windows_dark_titlebar(hwnd_raw);

    let initial_inner_size = window
        .inner_size()
        .to_logical::<f64>(window.scale_factor());
    let init_win_w = if initial_inner_size.width > 0.0 {
        initial_inner_size.width
    } else {
        DEFAULT_WINDOW_WIDTH
    };
    let init_win_h = if initial_inner_size.height > 0.0 {
        initial_inner_size.height
    } else {
        DEFAULT_WINDOW_HEIGHT
    };

    // Load persisted app data to restore split width and theme
    let initial_app_data = load_stored_data();
    let initial_left_width = initial_app_data.split_width.unwrap_or(LEFT_PANE_WIDTH);
    let initial_data_json =
        serde_json::to_string(&initial_app_data).unwrap_or_else(|_| "{}".to_string());
    let init_script = format!(
        "window.__INITIAL_DATA__ = {};\n{}",
        initial_data_json, GLOBAL_SHORTCUTS_SCRIPT
    );
    let initial_context_script = generate_context_menu_script(
        initial_app_data.candidate_profile.as_ref(),
        &initial_app_data.special_fields,
    );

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
    let prepared_toolbar_html = prepare_toolbar_html();

    // 1. Initialize Left Pane (Control Panel)
    let left_webview = WebViewBuilder::new()
        .with_bounds(Rect {
            position: Position::Logical(LogicalPosition::new(0.0, 0.0)),
            size: Size::Logical(LogicalSize::new(initial_left_width, DEFAULT_WINDOW_HEIGHT)),
        })
        .with_background_color((17, 20, 28, 255))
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
            let proxy_ipc = proxy.clone();
            move |req| {
                let Ok(msg) = serde_json::from_str::<IpcMessage>(req.body()) else {
                    return;
                };
                if handle_common_shortcut_ipc(&msg, &proxy_ipc, None) {
                    return;
                }
                let _ = proxy_ipc.send_event(AppEvent::LeftPaneIpc { msg: Box::new(msg) });
            }
        })
        .build_as_child(&window)?;

    let initial_right_width = (DEFAULT_WINDOW_WIDTH - initial_left_width).max(0.0);

    // 2. Initialize Browser Toolbar
    let toolbar_builder = WebViewBuilder::new();
    #[cfg(target_os = "windows")]
    let toolbar_builder = toolbar_builder.with_environment(left_webview.environment());
    let toolbar_webview = toolbar_builder
        .with_bounds(Rect {
            position: Position::Logical(LogicalPosition::new(initial_left_width, 0.0)),
            size: Size::Logical(LogicalSize::new(initial_right_width, TOOLBAR_HEIGHT)),
        })
        .with_background_color((14, 17, 24, 255))
        .with_devtools(cfg!(debug_assertions))
        .with_initialization_script(&tb_init_script)
        .with_html(&prepared_toolbar_html)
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

    // 3. Create Initial Tab (Welcome Page)
    let tab_factory = TabFactory::new(&initial_context_script, proxy.clone());
    let initial_bounds = content_bounds(
        initial_left_width,
        DEFAULT_WINDOW_WIDTH,
        DEFAULT_WINDOW_HEIGHT,
        TOOLBAR_HEIGHT,
    );
    let initial_tab_wv = tab_factory.make_tab_webview(
        &window,
        &left_webview,
        1,
        "local://welcome",
        initial_bounds,
        true,
    )?;
    let initial_tab = BrowserTab {
        id: 1,
        title: "Welcome".to_string(),
        url: "local://welcome".to_string(),
        favicon: None,
        webview: initial_tab_wv,
        is_search: false,
    };

    let init_data_js = format!(
        "if (window.setAllData) {{ window.setAllData({}); }}",
        initial_data_json
    );
    let _ = left_webview.evaluate_script(&init_data_js);

    let scale_factor = window.scale_factor();
    let mut state = AppState {
        left_webview,
        toolbar_webview,
        tabs: vec![initial_tab],
        active_tab_id: 1,
        next_tab_id: 2,
        left_width: initial_left_width,
        win_size: (init_win_w, init_win_h),
        scale_factor,
        pending_scrape_tab: None,
        tab_factory,
        mcp_manager: Arc::new(McpManager::new(DEFAULT_MCP_PORT)),
        proxy,
        #[cfg(target_os = "windows")]
        resize_metrics: Arc::new(Mutex::new(platform::ResizeMetrics {
            left_width: initial_left_width,
            win_width: init_win_w,
            scale_factor,
        })),
        #[cfg(target_os = "windows")]
        hwnd_raw,
    };

    // Sync initial tabs, omnibar, and layout
    state.sync_toolbar_tabs();
    state.sync_toolbar_url("local://welcome");
    state.update_layout(None);

    // Reveal native window smoothly now that all panes, theme attributes, and bounds are synced
    window.set_visible(true);
    window.set_focus();

    println!("[Tailorbird] All panes, multi-tab manager, and browser toolbar ready! Event loop running.");

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::UserEvent(app_event) => state.handle_event(&window, app_event),
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                state.mcp_manager.set_enabled(false, |_| {});
                println!("[Tailorbird] Window close requested, exiting application cleanly.");
                *control_flow = ControlFlow::Exit;
            }
            Event::WindowEvent {
                event: WindowEvent::Resized(physical_size),
                ..
            } => {
                let scale_factor = window.scale_factor();
                state.scale_factor = scale_factor;
                let logical_size = physical_size.to_logical::<f64>(scale_factor);
                state.win_size = (logical_size.width, logical_size.height);
                state.update_layout(None);
            }
            Event::WindowEvent {
                event: WindowEvent::ScaleFactorChanged { scale_factor, .. },
                ..
            } => {
                state.scale_factor = scale_factor;
                #[cfg(target_os = "windows")]
                if let Ok(mut m) = state.resize_metrics.lock() {
                    m.scale_factor = scale_factor;
                }
            }
            _ => {}
        }
    });
}
