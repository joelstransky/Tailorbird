use crate::prospect::SpecialField;
use serde::{Deserialize, Serialize};

const AUTOFILL_JS: &str = include_str!("assets/autofill.js");
const CONTEXT_MENU_JS: &str = include_str!("assets/context_menu.js");

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct FilePayload {
    pub file_name: String,
    pub mime_type: String,
    pub base64_data: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CandidateProfile {
    #[serde(default)]
    pub full_name: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub pronouns: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub phone: String,
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub current_company: String,
    #[serde(default)]
    pub linkedin: String,
    #[serde(default)]
    pub github: String,
    #[serde(default)]
    pub portfolio_url: String,
    #[serde(default)]
    pub experience_years: String,
    #[serde(default)]
    pub salary_min: String,
    #[serde(default)]
    pub salary_max: String,
    #[serde(default)]
    pub gender: String,
    #[serde(default)]
    pub race: String,
    #[serde(default)]
    pub veteran_status: String,
    #[serde(default)]
    pub disability_status: String,
    #[serde(default)]
    pub resume_path: String,
    #[serde(default)]
    pub cover_letter_path: String,
    #[serde(default)]
    pub resume_file: Option<FilePayload>,
    #[serde(default)]
    pub cover_letter_file: Option<FilePayload>,
    #[serde(default)]
    pub work_history: Vec<crate::resume::WorkHistoryEntry>,
    #[serde(default)]
    pub special_fields: Vec<crate::prospect::SpecialField>,
}

/// Generates the self-contained JavaScript snippet to be evaluated in the target webview.
pub fn generate_autofill_script(profile: &CandidateProfile) -> String {
    let profile_json = serde_json::to_string(profile).unwrap_or_else(|_| "{}".to_string());
    format!(
        "window.__TB_AUTOFILL_CONFIG__ = {{ \"profile\": {} }};\n{}",
        profile_json, AUTOFILL_JS
    )
}

/// Generates the self-contained contextual menu script that runs in the target webview.
/// Allows right-clicking any input/textarea to insert saved profile fields or special fields.
pub fn generate_context_menu_script(
    profile: Option<&CandidateProfile>,
    special_fields: &[SpecialField],
) -> String {
    let profile_json = serde_json::to_string(&profile).unwrap_or_else(|_| "null".to_string());
    let special_fields_json =
        serde_json::to_string(special_fields).unwrap_or_else(|_| "[]".to_string());
    format!(
        "window.__TAILORBIRD_CONTEXT_DATA__ = window.__TAILORBIRD_CONTEXT_DATA__ || {{}};\n\
         window.__TAILORBIRD_CONTEXT_DATA__.candidateProfile = {};\n\
         window.__TAILORBIRD_CONTEXT_DATA__.specialFields = {};\n{}",
        profile_json, special_fields_json, CONTEXT_MENU_JS
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_autofill_script_contains_solvers() {
        let profile = CandidateProfile {
            full_name: "Barnaby Featherstitch".to_string(),
            role: "Master Leaf Stitcher & Nest Architect".to_string(),
            pronouns: "They/them".to_string(),
            email: "barnaby.featherstitch@canopy.forest".to_string(),
            phone: "(555) 019-2834".to_string(),
            location: "Great Oak Canopy, Whispering Pines".to_string(),
            current_company: "Canopy & Cobwebs Haberdashery".to_string(),
            linkedin: "https://nestwork.forest/in/barnaby-featherstitch".to_string(),
            github: "https://featherhub.forest/barnaby".to_string(),
            portfolio_url: "https://barnabyfeatherstitch.forest".to_string(),
            experience_years: "10".to_string(),
            gender: "Non-binary".to_string(),
            race: "Decline to specify".to_string(),
            veteran_status: "I am not a protected veteran".to_string(),
            disability_status: "No, I don't have a disability".to_string(),
            ..Default::default()
        };

        let script = generate_autofill_script(&profile);
        assert!(script.contains("FormContext"));
        assert!(script.contains("ReactSelectSolver"));
        assert!(script.contains("GreenhouseAtsSolver"));
        assert!(script.contains("NativeInputSolver"));
        assert!(script.contains("NativeSelectSolver"));
        assert!(script.contains("FileAttachmentSolver"));
        assert!(script.contains("Barnaby Featherstitch"));
        assert!(script.contains("Master Leaf Stitcher & Nest Architect"));
        assert!(script.contains("Canopy & Cobwebs Haberdashery"));
        assert!(script.contains("Great Oak Canopy, Whispering Pines"));

        assert!(script.contains("window.__TAILORBIRD_UPDATE_TOAST__ = updateToast;"));

        // Validate syntax with node if available using a unique temp file
        let unique_suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp_path = std::env::temp_dir().join(format!(
            "test_autofill_syntax_{}_{}.js",
            std::process::id(),
            unique_suffix
        ));
        if std::fs::write(&tmp_path, &script).is_ok() {
            let result = std::process::Command::new("node")
                .args(["--check", tmp_path.to_str().unwrap()])
                .output();
            let _ = std::fs::remove_file(&tmp_path);
            if let Ok(output) = result {
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    output.status.success(),
                    "Autofill JS syntax error: {}",
                    stderr
                );
            }
        }
    }

    #[test]
    fn test_generate_context_menu_script_avoids_unsafe_inner_html() {
        let profile = CandidateProfile {
            full_name: "Robin <script>alert(\"xss\")</script> Featherstone".to_string(),
            email: "robin@maplegrove.dev".to_string(),
            ..Default::default()
        };
        let special_fields = vec![SpecialField {
            id: "sf-1".to_string(),
            label: "Bio <b>\"quoted\"</b>".to_string(),
            content: "<img src=x onerror=alert(1)>".to_string(),
        }];

        let script = generate_context_menu_script(Some(&profile), &special_fields);
        assert!(
            !script.contains(".innerHTML"),
            "Context menu script must not use .innerHTML for user-controlled data"
        );
        assert!(script.contains(".textContent"));
        assert!(script.contains(".title"));

        // Validate syntax with node if available using a unique temp file
        let unique_suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp_path = std::env::temp_dir().join(format!(
            "test_context_menu_syntax_{}_{}.js",
            std::process::id(),
            unique_suffix
        ));
        if std::fs::write(&tmp_path, &script).is_ok() {
            let result = std::process::Command::new("node")
                .args(["--check", tmp_path.to_str().unwrap()])
                .output();
            let _ = std::fs::remove_file(&tmp_path);
            if let Ok(output) = result {
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    output.status.success(),
                    "Context menu JS syntax error: {}",
                    stderr
                );
            }
        }
    }
}
