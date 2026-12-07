use std::collections::HashMap;
use tao::event_loop::EventLoopProxy;

use crate::autofill::CandidateProfile;
use crate::prospect::{HitListTarget, Prospect, SearchCriteria, SpecialField};
use crate::resume::WorkHistoryEntry;
use crate::url::{
    format_input_to_url, has_http_scheme, is_hitlist_url, is_local_url, is_settings_url,
};

pub const SCRAPE_PAGE_SCRIPT: &str = r#"(function() {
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

pub const GLOBAL_SHORTCUTS_SCRIPT: &str = r#"(function() {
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

#[derive(Debug)]
pub enum AppEvent {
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
    TabNewWindowRequest { tab_id: usize, url: String },
    TabIpc { tab_id: usize, msg: Box<IpcMessage> },
    LeftPaneIpc { msg: Box<IpcMessage> },
    NavigateActiveTab { url: String },
    RunSearch { query: String },
    #[cfg(target_os = "windows")]
    SetLeftWidth { width: f64 },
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
pub struct TabInfo {
    pub id: usize,
    pub title: String,
    pub url: String,
    #[serde(rename = "isSearch")]
    pub is_search: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub favicon: Option<String>,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScrapedData {
    pub url: String,
    pub job_title: String,
    pub company: String,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, serde::Deserialize)]
#[serde(tag = "action")]
pub enum IpcMessage {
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
        special_fields: Vec<SpecialField>,
        prospects: Vec<Prospect>,
        #[serde(rename = "searchCriteria")]
        search_criteria: Option<SearchCriteria>,
        #[serde(rename = "splitWidth")]
        split_width: Option<f64>,
        #[serde(default, rename = "drawerStates")]
        drawer_states: Option<HashMap<String, bool>>,
        #[serde(default, rename = "primaryColor")]
        primary_color: Option<String>,
    },
    #[serde(rename = "SET_PRIMARY_COLOR")]
    SetPrimaryColor { color: String },
    #[serde(rename = "LOAD_DATA")]
    LoadData,
    #[serde(rename = "LOAD_HIT_LIST", alias = "LOAD_OUTREACH_ROSTER")]
    LoadHitList,
    #[serde(rename = "SAVE_HIT_LIST", alias = "SAVE_OUTREACH_ROSTER")]
    SaveHitList {
        #[serde(rename = "hitList", alias = "outreachRoster")]
        hit_list: Vec<HitListTarget>,
    },
    #[serde(rename = "OPEN_NEW_TAB")]
    OpenNewTab { url: String },
    #[serde(rename = "EXPORT_PROSPECTS_CSV")]
    ExportProspectsCsv { csv: String },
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
    #[serde(rename = "MCP_REVERT_ITEM")]
    McpRevertItem { scope: String, key: String },
    #[serde(rename = "MCP_ACCEPT_ITEM")]
    McpAcceptItem { scope: String, key: String },
}

pub fn can_access_hitlist(tab_url: Option<&str>) -> bool {
    tab_url.map(is_hitlist_url).unwrap_or(false)
}

pub fn can_set_primary_color(tab_url: Option<&str>) -> bool {
    tab_url.map(is_settings_url).unwrap_or(false)
}

pub fn can_copy_to_clipboard(tab_url: Option<&str>) -> bool {
    tab_url.map(is_local_url).unwrap_or(false)
}

pub fn is_allowed_open_new_tab(tab_url: Option<&str>, target_url: &str) -> bool {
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

pub fn sanitize_scraped_data(data: ScrapedData) -> Option<ScrapedData> {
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

pub fn handle_common_shortcut_ipc(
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
            let target_url = match url
                .as_ref()
                .filter(|u| !u.trim().is_empty() && u.trim() != "about:blank")
            {
                Some(u) => {
                    if let Some(origin) = tab_origin_url {
                        if !is_allowed_open_new_tab(origin, u) {
                            eprintln!(
                                "[Tailorbird Security] Blocked NEW_TAB from {:?} to disallowed URL: {}",
                                origin, u
                            );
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
            let _ = proxy.send_event(AppEvent::CycleTab {
                direction: *direction,
            });
            true
        }
        IpcMessage::SwitchTabByIndex { index } => {
            let _ = proxy.send_event(AppEvent::SwitchTabByIndex { index: *index });
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let msg: IpcMessage =
            serde_json::from_str(json).expect("COPY_TO_CLIPBOARD should deserialize");
        match msg {
            IpcMessage::CopyToClipboard { text } => {
                assert_eq!(text, "Strategic value alignment hook")
            }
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
            IpcMessage::SaveData {
                candidate_profile,
                search_criteria,
                primary_color,
                ..
            } => {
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
        let msg_load: IpcMessage =
            serde_json::from_str(json_load).expect("LOAD_HIT_LIST should deserialize");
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
        let msg_save: IpcMessage =
            serde_json::from_str(json_save).expect("SAVE_HIT_LIST should deserialize");
        match msg_save {
            IpcMessage::SaveHitList { hit_list } => {
                assert_eq!(hit_list.len(), 1);
                assert_eq!(hit_list[0].company_name, "Canopy & Cobwebs Haberdashery");
            }
            _ => panic!("Expected SaveHitList variant"),
        }
    }

    #[test]
    fn test_ipc_message_deserialization_tab_favicon_detected() {
        let json =
            r#"{"action": "TAB_FAVICON_DETECTED", "favicon": "https://example.com/favicon.ico"}"#;
        let msg: IpcMessage =
            serde_json::from_str(json).expect("TAB_FAVICON_DETECTED should deserialize");
        match msg {
            IpcMessage::TabFaviconDetected { favicon } => {
                assert_eq!(favicon, "https://example.com/favicon.ico");
            }
            _ => panic!("Expected TabFaviconDetected variant"),
        }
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
        assert!(is_allowed_open_new_tab(
            Some("https://wren.example"),
            "https://owl.example/jobs"
        ));
        assert!(is_allowed_open_new_tab(
            Some("https://wren.example"),
            "http://owl.example/jobs"
        ));
        assert!(!is_allowed_open_new_tab(
            Some("https://wren.example"),
            "file:///C:/Windows/win.ini"
        ));
        assert!(!is_allowed_open_new_tab(
            Some("https://wren.example"),
            "javascript:alert(1)"
        ));
        assert!(!is_allowed_open_new_tab(
            Some("https://wren.example"),
            "local://settings"
        ));
        assert!(!is_allowed_open_new_tab(
            Some("https://wren.example"),
            "about:blank"
        ));
        assert!(is_allowed_open_new_tab(
            Some("local://welcome"),
            "local://mock"
        ));
        assert!(is_allowed_open_new_tab(
            Some("local://roster"),
            "https://owl.example"
        ));
        assert!(!is_allowed_open_new_tab(
            Some("local://roster"),
            "javascript:alert(1)"
        ));
        assert!(!is_allowed_open_new_tab(
            Some("local://roster"),
            "file:///etc/passwd"
        ));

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

    #[test]
    fn test_ipc_message_deserialization_mcp_revert_and_accept() {
        let rev_json = r#"{"action": "MCP_REVERT_ITEM", "scope": "profile", "key": "role"}"#;
        let rev_msg: IpcMessage = serde_json::from_str(rev_json).expect("Deserialize MCP_REVERT_ITEM");
        match rev_msg {
            IpcMessage::McpRevertItem { scope, key } => {
                assert_eq!(scope, "profile");
                assert_eq!(key, "role");
            }
            _ => panic!("Expected McpRevertItem"),
        }

        let acc_json = r#"{"action": "MCP_ACCEPT_ITEM", "scope": "outreach", "key": "target-1"}"#;
        let acc_msg: IpcMessage = serde_json::from_str(acc_json).expect("Deserialize MCP_ACCEPT_ITEM");
        match acc_msg {
            IpcMessage::McpAcceptItem { scope, key } => {
                assert_eq!(scope, "outreach");
                assert_eq!(key, "target-1");
            }
            _ => panic!("Expected McpAcceptItem"),
        }
    }
}
