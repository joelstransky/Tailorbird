use std::collections::HashMap;
use crate::mcp::get_mcp_bearer_token;
use crate::prospect::HitListTarget;

// Embedded HTML/JS assets for zero-dependency standalone execution
const COMMON_JS: &str = include_str!("assets/common.js");
const LEFT_PANE_HTML: &str = include_str!("assets/left_pane.html");
const TOOLBAR_HTML: &str = include_str!("assets/toolbar.html");
pub const MOCK_JOB_HTML: &str = include_str!("assets/mock_job_page.html");
const HITLIST_HTML: &str = include_str!("assets/hitlist.html");
const SETTINGS_HTML: &str = include_str!("assets/settings.html");
const WELCOME_HTML: &str = include_str!("assets/welcome.html");

pub const DEFAULT_PRIMARY_COLOR: &str = "#818CF8";
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn is_valid_hex_color(color: &str) -> bool {
    let bytes = color.as_bytes();
    bytes.len() == 7
        && bytes[0] == b'#'
        && bytes[1..].iter().all(|b| b.is_ascii_hexdigit())
}

pub fn sanitize_primary_color(color: &str) -> String {
    let trimmed = color.trim();
    if is_valid_hex_color(trimmed) {
        trimmed.to_string()
    } else {
        DEFAULT_PRIMARY_COLOR.to_string()
    }
}

pub fn json_for_html_script(json: &str) -> String {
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

pub fn prepare_welcome_html() -> String {
    WELCOME_HTML.replace("__APP_VERSION__", APP_VERSION)
}

pub fn prepare_toolbar_html() -> String {
    TOOLBAR_HTML.replace("/*__TAILORBIRD_COMMON_JS__*/", COMMON_JS)
}

pub fn prepare_left_pane_html(primary_color: &str) -> String {
    let safe_color = sanitize_primary_color(primary_color);
    let color_json = json_for_html_script(
        &serde_json::to_string(&safe_color).unwrap_or_else(|_| "\"#818CF8\"".to_string()),
    );
    LEFT_PANE_HTML
        .replace("__APP_VERSION__", APP_VERSION)
        .replace("/*__TAILORBIRD_COMMON_JS__*/", COMMON_JS)
        .replace("/*__PRIMARY_COLOR__*/ #818CF8", &safe_color)
        .replace(
            "let currentPrimaryColor = (window.__INITIAL_PRIMARY_COLOR__)",
            &format!(
                "window.__INITIAL_PRIMARY_COLOR__ = {}; let currentPrimaryColor = (window.__INITIAL_PRIMARY_COLOR__)",
                color_json
            ),
        )
}

pub fn prepare_hitlist_html(
    targets: &[HitListTarget],
    outreach_reverts: &HashMap<String, Option<HitListTarget>>,
) -> String {
    let raw_json = serde_json::to_string(targets).unwrap_or_else(|_| "[]".to_string());
    let data_json = json_for_html_script(&raw_json);
    let raw_reverts = serde_json::to_string(outreach_reverts).unwrap_or_else(|_| "{}".to_string());
    let reverts_json = json_for_html_script(&raw_reverts);
    HITLIST_HTML
        .replace("/*__TAILORBIRD_COMMON_JS__*/", COMMON_JS)
        .replace(
            "/*__INITIAL_DATA__*/",
            &format!(
                "window.__INITIAL_HITLIST_DATA__ = {}; window.__INITIAL_OUTREACH_REVERTS__ = {};",
                data_json, reverts_json
            ),
        )
}

#[cfg(test)]
pub fn prepare_settings_html(primary_color: &str) -> String {
    prepare_settings_html_with_anchor(primary_color, None)
}

pub fn prepare_settings_html_with_anchor(primary_color: &str, anchor: Option<&str>) -> String {
    let safe_color = sanitize_primary_color(primary_color);
    let color_json = json_for_html_script(
        &serde_json::to_string(&safe_color).unwrap_or_else(|_| "\"#818CF8\"".to_string()),
    );
    let mcp_token = get_mcp_bearer_token();
    let token_json = json_for_html_script(
        &serde_json::to_string(&mcp_token).unwrap_or_else(|_| "\"\"".to_string()),
    );
    let anchor_script = if let Some(anc) = anchor {
        let anc_json = json_for_html_script(
            &serde_json::to_string(anc).unwrap_or_else(|_| "\"\"".to_string()),
        );
        format!(" window.__INITIAL_SECTION_ANCHOR__ = {};", anc_json)
    } else {
        String::new()
    };
    SETTINGS_HTML
        .replace("__APP_VERSION__", APP_VERSION)
        .replace("/*__TAILORBIRD_COMMON_JS__*/", COMMON_JS)
        .replace(
            "/*__INITIAL_COLOR__*/",
            &format!(
                "window.__INITIAL_ACCENT_COLOR__ = {}; window.__MCP_BEARER_TOKEN__ = {};{}",
                color_json, token_json, anchor_script
            ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prepare_settings_html() {
        let html = prepare_settings_html("#10B981");
        assert!(html.contains("window.__INITIAL_ACCENT_COLOR__ = \"#10B981\""));
        assert!(html.contains("function sendIpc("));
        assert!(html.contains(&format!("v{}", env!("CARGO_PKG_VERSION"))));
        assert!(!html.contains("__APP_VERSION__"));
        assert!(!html.contains("/*__TAILORBIRD_COMMON_JS__*/"));
        let token = get_mcp_bearer_token();
        assert!(html.contains(&format!("window.__MCP_BEARER_TOKEN__ = \"{}\"", token)));
    }

    #[test]
    fn test_prepare_hitlist_html() {
        let target = HitListTarget {
            id: "test-1".to_string(),
            company_name: "Great Oak Haberdashery".to_string(),
            ..Default::default()
        };
        let html = prepare_hitlist_html(&[target], &HashMap::new());
        assert!(html.contains("window.__INITIAL_HITLIST_DATA__ = ["));
        assert!(html.contains("window.__INITIAL_OUTREACH_REVERTS__ = {}"));
        assert!(html.contains("\"companyName\":\"Great Oak Haberdashery\""));
        assert!(html.contains("function sendIpc("));
        assert!(!html.contains("/*__TAILORBIRD_COMMON_JS__*/"));
    }

    #[test]
    fn test_prepare_welcome_and_toolbar_html() {
        let welcome = prepare_welcome_html();
        assert!(welcome.contains(&format!("v{}", env!("CARGO_PKG_VERSION"))));
        assert!(!welcome.contains("__APP_VERSION__"));

        let toolbar = prepare_toolbar_html();
        assert!(toolbar.contains("function sendIpc("));
        assert!(!toolbar.contains("/*__TAILORBIRD_COMMON_JS__*/"));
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

        let target = HitListTarget {
            id: "t-xss".to_string(),
            company_name: "</script><script>alert(1)</script>".to_string(),
            ..Default::default()
        };
        let html = prepare_hitlist_html(&[target], &HashMap::new());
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
        assert!(!is_valid_hex_color(
            "#818CF8; background:url(javascript:alert(1))"
        ));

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
        assert!(left_html.contains(&format!("v{}", env!("CARGO_PKG_VERSION"))));
        assert!(!left_html.contains("__APP_VERSION__"));
        assert!(left_html.contains("function sendIpc("));
    }
}
