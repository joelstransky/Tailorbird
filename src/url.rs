pub fn decode_percent(s: &str) -> String {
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
                if let Some(h) = h1 {
                    bytes.push(h);
                }
            }
        } else if b == b'+' {
            bytes.push(b' ');
        } else {
            bytes.push(b);
        }
    }
    String::from_utf8_lossy(&bytes).to_string()
}

pub fn unwrap_safety_url(url: &str) -> String {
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

pub fn is_local_url(url: &str) -> bool {
    url.starts_with("local://")
}

pub fn is_hitlist_url(url: &str) -> bool {
    url == "local://roster" || url == "local://hitlist"
}

pub fn is_settings_url(url: &str) -> bool {
    url == "local://settings" || url.starts_with("local://settings#")
}

pub fn extract_settings_anchor(url: &str) -> Option<&str> {
    url.strip_prefix("local://settings#")
        .filter(|s| !s.is_empty())
}

pub fn has_http_scheme(url: &str) -> bool {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

pub fn format_input_to_url(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty()
        || trimmed == "about:blank"
        || trimmed == "local://welcome"
        || trimmed.eq_ignore_ascii_case("welcome")
    {
        return "local://welcome".to_string();
    }
    if trimmed == "local://mock"
        || trimmed.eq_ignore_ascii_case("mock")
        || trimmed.eq_ignore_ascii_case("test")
    {
        return "local://mock".to_string();
    }
    if trimmed == "local://roster"
        || trimmed == "local://hitlist"
        || trimmed.eq_ignore_ascii_case("roster")
        || trimmed.eq_ignore_ascii_case("hitlist")
    {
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
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("file://")
    {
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

pub fn format_search_url(query: &str) -> String {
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
        assert_eq!(
            format_input_to_url("https://github.com"),
            "https://github.com"
        );
        assert_eq!(
            format_input_to_url("http://example.com"),
            "http://example.com"
        );
        assert_eq!(
            format_input_to_url("file:///path/to/file"),
            "file:///path/to/file"
        );
        assert_eq!(format_input_to_url("local://roster"), "local://roster");
        assert_eq!(format_input_to_url("local://settings"), "local://settings");
        assert_eq!(
            format_input_to_url("local://settings#mcp-config"),
            "local://settings#mcp-config"
        );
        assert_eq!(
            format_input_to_url("settings#mcp-config"),
            "local://settings#mcp-config"
        );
        assert!(is_settings_url("local://settings"));
        assert!(is_settings_url("local://settings#mcp-config"));
        assert_eq!(
            extract_settings_anchor("local://settings#mcp-config"),
            Some("mcp-config")
        );
    }

    #[test]
    fn test_format_input_to_url_domain_without_scheme() {
        assert_eq!(format_input_to_url("google.com"), "https://google.com");
        assert_eq!(
            format_input_to_url("boards.greenhouse.io/company"),
            "https://boards.greenhouse.io/company"
        );
    }

    #[test]
    fn test_format_input_to_url_localhost() {
        assert_eq!(
            format_input_to_url("localhost:3000"),
            "http://localhost:3000"
        );
        assert_eq!(
            format_input_to_url("127.0.0.1:8080"),
            "http://127.0.0.1:8080"
        );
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
}
