use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::autofill::CandidateProfile;
use crate::resume::WorkHistoryEntry;

static DATA_STORE: OnceLock<Mutex<Option<AppData>>> = OnceLock::new();
static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

fn data_store() -> &'static Mutex<Option<AppData>> {
    DATA_STORE.get_or_init(|| Mutex::new(None))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Prospect {
    pub id: String,
    pub company: String,
    pub job_title: String,
    pub url: String,
    pub status: String,
    pub date_added: String,
    #[serde(default)]
    pub notes: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SearchCriteria {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub greenhouse: bool,
    #[serde(default)]
    pub lever: bool,
    #[serde(default)]
    pub ashby: bool,
    #[serde(default)]
    pub workday: bool,
    #[serde(default)]
    pub rippling: bool,
    #[serde(default)]
    pub workable: bool,
    #[serde(default)]
    pub smartrecruiters: bool,
    #[serde(default)]
    pub bamboohr: bool,
    #[serde(default)]
    pub icims: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SpecialField {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HitListContact {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub linkedin_url: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub twitter_url: String,
    #[serde(default)]
    pub github_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HitListTarget {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub company_name: String,
    #[serde(default)]
    pub website_url: String,
    #[serde(default)]
    pub industry: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub contact: HitListContact,
    #[serde(default)]
    pub value_angle: String,
    #[serde(default)]
    pub draft_message: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub date_added: String,
    #[serde(default)]
    pub last_contacted: String,
}

/// Persistent single-step pre-MCP baselines for fields and items last touched or created by MCP.
/// `None` for collection items indicates the item was newly created by MCP (reverting deletes it).
/// `Some(prev)` indicates an existing item was modified by MCP (reverting restores `prev`).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpReverts {
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub profile: std::collections::HashMap<String, String>,
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub special_fields: std::collections::HashMap<String, Option<SpecialField>>,
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub prospects: std::collections::HashMap<String, Option<Prospect>>,
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub outreach: std::collections::HashMap<String, Option<HitListTarget>>,
}

impl McpReverts {
    pub fn is_empty(&self) -> bool {
        self.profile.is_empty()
            && self.special_fields.is_empty()
            && self.prospects.is_empty()
            && self.outreach.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AppData {
    #[serde(default)]
    pub candidate_profile: Option<CandidateProfile>,
    #[serde(default)]
    pub resume_source: String,
    #[serde(default)]
    pub cover_letter_source: String,
    #[serde(default)]
    pub work_history: Vec<WorkHistoryEntry>,
    #[serde(default)]
    pub special_fields: Vec<SpecialField>,
    #[serde(default)]
    pub prospects: Vec<Prospect>,
    #[serde(default)]
    pub search_criteria: Option<SearchCriteria>,
    #[serde(default)]
    pub split_width: Option<f64>,
    #[serde(default)]
    pub drawer_states: Option<std::collections::HashMap<String, bool>>,
    #[serde(default, alias = "outreach_roster", alias = "outreachRoster", alias = "roster")]
    pub hit_list: Vec<HitListTarget>,
    #[serde(default)]
    pub primary_color: Option<String>,
    #[serde(default, skip_serializing_if = "McpReverts::is_empty")]
    pub mcp_reverts: McpReverts,
}

impl AppData {
    pub fn record_profile_revert(&mut self, field: &str, previous: String, current: &str) {
        if previous == current {
            return;
        }
        let baseline = self
            .mcp_reverts
            .profile
            .entry(field.to_string())
            .or_insert(previous);
        if baseline == current {
            self.mcp_reverts.profile.remove(field);
        }
    }

    pub fn record_special_field_revert(
        &mut self,
        id: &str,
        previous: Option<SpecialField>,
        current: &SpecialField,
    ) {
        if previous.as_ref() == Some(current) {
            return;
        }
        let baseline = self
            .mcp_reverts
            .special_fields
            .entry(id.to_string())
            .or_insert(previous);
        if baseline.as_ref() == Some(current) {
            self.mcp_reverts.special_fields.remove(id);
        }
    }

    pub fn record_prospect_revert(
        &mut self,
        id: &str,
        previous: Option<Prospect>,
        current: &Prospect,
    ) {
        if previous.as_ref() == Some(current) {
            return;
        }
        let baseline = self
            .mcp_reverts
            .prospects
            .entry(id.to_string())
            .or_insert(previous);
        if baseline.as_ref() == Some(current) {
            self.mcp_reverts.prospects.remove(id);
        }
    }

    pub fn record_outreach_revert(
        &mut self,
        id: &str,
        previous: Option<HitListTarget>,
        current: &HitListTarget,
    ) {
        if previous.as_ref() == Some(current) {
            return;
        }
        let baseline = self
            .mcp_reverts
            .outreach
            .entry(id.to_string())
            .or_insert(previous);
        if baseline.as_ref() == Some(current) {
            self.mcp_reverts.outreach.remove(id);
        }
    }

    pub fn accept_mcp_item(&mut self, scope: &str, key: &str) -> bool {
        match scope {
            "profile" => self.mcp_reverts.profile.remove(key).is_some(),
            "special_fields" | "specialFields" => {
                self.mcp_reverts.special_fields.remove(key).is_some()
            }
            "prospects" => self.mcp_reverts.prospects.remove(key).is_some(),
            "outreach" => self.mcp_reverts.outreach.remove(key).is_some(),
            _ => false,
        }
    }

    pub fn revert_mcp_item(&mut self, scope: &str, key: &str) -> Option<String> {
        match scope {
            "profile" => {
                let prev = self.mcp_reverts.profile.remove(key)?;
                let profile = self
                    .candidate_profile
                    .get_or_insert_with(CandidateProfile::default);
                match key {
                    "fullName" => profile.full_name = prev,
                    "role" => profile.role = prev,
                    "pronouns" => profile.pronouns = prev,
                    "email" => profile.email = prev,
                    "phone" => profile.phone = prev,
                    "location" => profile.location = prev,
                    "currentCompany" => profile.current_company = prev,
                    "linkedin" => profile.linkedin = prev,
                    "github" => profile.github = prev,
                    "portfolioUrl" => profile.portfolio_url = prev,
                    "experienceYears" => profile.experience_years = prev,
                    "salaryMin" => profile.salary_min = prev,
                    "salaryMax" => profile.salary_max = prev,
                    "gender" => profile.gender = prev,
                    "race" => profile.race = prev,
                    "veteranStatus" => profile.veteran_status = prev,
                    "disabilityStatus" => profile.disability_status = prev,
                    "resumePath" => {
                        profile.resume_path = prev.clone();
                        self.resume_source = prev;
                    }
                    "coverLetterPath" => {
                        profile.cover_letter_path = prev.clone();
                        self.cover_letter_source = prev;
                    }
                    _ => return None,
                }
                Some(format!("Reverted profile field: {}", key))
            }
            "special_fields" | "specialFields" => {
                let prev_opt = self.mcp_reverts.special_fields.remove(key)?;
                let label = match prev_opt {
                    None => {
                        let removed_label = self
                            .special_fields
                            .iter()
                            .find(|f| f.id == key)
                            .map(|f| f.label.clone())
                            .unwrap_or_else(|| key.to_string());
                        self.special_fields.retain(|f| f.id != key);
                        format!("Removed MCP snippet: {}", removed_label)
                    }
                    Some(prev) => {
                        let lbl = prev.label.clone();
                        if let Some(existing) =
                            self.special_fields.iter_mut().find(|f| f.id == key)
                        {
                            *existing = prev;
                        } else {
                            self.special_fields.push(prev);
                        }
                        format!("Reverted snippet: {}", lbl)
                    }
                };
                if let Some(ref mut prof) = self.candidate_profile {
                    prof.special_fields = self.special_fields.clone();
                }
                Some(label)
            }
            "prospects" => {
                let prev_opt = self.mcp_reverts.prospects.remove(key)?;
                let label = match prev_opt {
                    None => {
                        let removed_name = self
                            .prospects
                            .iter()
                            .find(|p| p.id == key)
                            .map(|p| p.company.clone())
                            .unwrap_or_else(|| key.to_string());
                        self.prospects.retain(|p| p.id != key);
                        format!("Removed MCP prospect: {}", removed_name)
                    }
                    Some(prev) => {
                        let name = prev.company.clone();
                        if let Some(existing) = self.prospects.iter_mut().find(|p| p.id == key) {
                            *existing = prev;
                        } else {
                            self.prospects.insert(0, prev);
                        }
                        format!("Reverted prospect: {}", name)
                    }
                };
                Some(label)
            }
            "outreach" => {
                let prev_opt = self.mcp_reverts.outreach.remove(key)?;
                let label = match prev_opt {
                    None => {
                        let removed_name = self
                            .hit_list
                            .iter()
                            .find(|t| t.id == key)
                            .map(|t| t.company_name.clone())
                            .unwrap_or_else(|| key.to_string());
                        self.hit_list.retain(|t| t.id != key);
                        format!("Removed MCP outreach card: {}", removed_name)
                    }
                    Some(prev) => {
                        let name = prev.company_name.clone();
                        if let Some(existing) = self.hit_list.iter_mut().find(|t| t.id == key) {
                            *existing = prev;
                        } else {
                            self.hit_list.insert(0, prev);
                        }
                        format!("Reverted outreach card: {}", name)
                    }
                };
                Some(label)
            }
            _ => None,
        }
    }

    pub fn prune_orphaned_mcp_reverts(&mut self) {
        self.mcp_reverts
            .special_fields
            .retain(|id, _| self.special_fields.iter().any(|f| &f.id == id));
        self.mcp_reverts
            .prospects
            .retain(|id, _| self.prospects.iter().any(|p| &p.id == id));
        self.mcp_reverts
            .outreach
            .retain(|id, _| self.hit_list.iter().any(|t| &t.id == id));
    }
}

#[cfg(any(target_os = "linux", test))]
fn resolve_linux_config_dir(xdg: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    if let Some(xdg_dir) = xdg.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(xdg_dir).join("tailorbird"));
    }
    if let Some(home_dir) = home.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(home_dir).join(".config").join("tailorbird"));
    }
    None
}

fn storage_file_path() -> PathBuf {
    // 1. In debug/development mode only, check current working directory for local testing
    #[cfg(debug_assertions)]
    {
        let local = PathBuf::from("tailorbird_data.json");
        if local.exists() {
            return local;
        }
    }

    // 2. Portable mode: check next to running binary
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            let exe_local = exe_dir.join("tailorbird_data.json");
            if exe_local.exists() {
                return exe_local;
            }
        }
    }

    // 3. Platform-specific user data directories (for installed applications):
    // Windows: %APPDATA%\Tailorbird
    #[cfg(target_os = "windows")]
    if let Ok(appdata) = std::env::var("APPDATA") {
        let app_dir = PathBuf::from(appdata).join("Tailorbird");
        let _ = fs::create_dir_all(&app_dir);
        return app_dir.join("tailorbird_data.json");
    }

    // macOS: ~/Library/Application Support/Tailorbird
    #[cfg(target_os = "macos")]
    if let Ok(home) = std::env::var("HOME") {
        let app_dir = PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("Tailorbird");
        let _ = fs::create_dir_all(&app_dir);
        return app_dir.join("tailorbird_data.json");
    }

    // Linux (Arch, Debian, etc.): $XDG_CONFIG_HOME/tailorbird or ~/.config/tailorbird
    #[cfg(target_os = "linux")]
    {
        let xdg = std::env::var("XDG_CONFIG_HOME").ok();
        let home = std::env::var("HOME").ok();
        if let Some(app_dir) = resolve_linux_config_dir(xdg.as_deref(), home.as_deref()) {
            let _ = fs::create_dir_all(&app_dir);
            return app_dir.join("tailorbird_data.json");
        }
    }

    PathBuf::from("tailorbird_data.json")
}

fn backup_corrupt_file(path: &Path) -> Option<PathBuf> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let file_name = path.file_name()?;
    let mut backup_name = file_name.to_os_string();
    backup_name.push(format!(".corrupt.{}", ts));
    let mut backup_path = path.with_file_name(backup_name);

    // Avoid overwriting an existing backup created in the same second
    if backup_path.exists() {
        let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut unique_name = file_name.to_os_string();
        unique_name.push(format!(".corrupt.{}.{}", ts, seq));
        backup_path = path.with_file_name(unique_name);
    }

    match fs::copy(path, &backup_path) {
        Ok(_) => Some(backup_path),
        Err(err) => {
            eprintln!(
                "[Tailorbird Storage] Failed to back up corrupt file {:?} to {:?}: {}",
                path, backup_path, err
            );
            None
        }
    }
}

/// Attempts to load `AppData` from `path`.
/// If the file does not exist, returns `Ok(AppData::default())`.
/// If the file exists but contains corrupt JSON, backs up the corrupt file to
/// `<filename>.corrupt.<timestamp>`, logs an error, and returns `Err(...)`.
pub fn try_load_stored_data_from_path(path: &Path) -> Result<AppData, String> {
    let display_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    println!(
        "[Tailorbird Storage] Checking app data file at: {:?}",
        display_path
    );

    if !path.exists() {
        println!(
            "[Tailorbird Storage] No data file found at {:?}. Will create on save.",
            display_path
        );
        return Ok(AppData::default());
    }

    let content = fs::read_to_string(path).map_err(|err| {
        eprintln!("[Tailorbird Storage] Error reading file {:?}: {}", path, err);
        format!("Error reading file {:?}: {}", path, err)
    })?;

    match serde_json::from_str::<AppData>(&content) {
        Ok(data) => {
            println!(
                "[Tailorbird Storage] Loaded data successfully: {} history entries, {} special fields, {} prospects.",
                data.work_history.len(),
                data.special_fields.len(),
                data.prospects.len()
            );
            Ok(data)
        }
        Err(err) => {
            let backup_info = match backup_corrupt_file(path) {
                Some(backup_path) => {
                    eprintln!(
                        "[Tailorbird Storage] Error parsing JSON from {:?}: {}. Backed up corrupt file to {:?}",
                        path, err, backup_path
                    );
                    format!(" (backed up to {:?})", backup_path)
                }
                None => {
                    eprintln!(
                        "[Tailorbird Storage] Error parsing JSON from {:?}: {}",
                        path, err
                    );
                    String::new()
                }
            };
            Err(format!(
                "Error parsing JSON from {:?}: {}{}",
                path, err, backup_info
            ))
        }
    }
}

pub fn load_stored_data_from_path(path: &Path) -> AppData {
    try_load_stored_data_from_path(path).unwrap_or_default()
}

pub fn save_stored_data_to_path(data: &AppData, path: &Path) -> Result<(), String> {
    println!(
        "[Tailorbird Storage] Saving data to {:?}: {} history entries, {} special fields, {} prospects.",
        path,
        data.work_history.len(),
        data.special_fields.len(),
        data.prospects.len()
    );
    let json = serde_json::to_string_pretty(data).map_err(|e| e.to_string())?;

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }

    let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = path
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("tailorbird_data.json"));
    let mut tmp_name = file_name.to_os_string();
    tmp_name.push(format!(".tmp.{}.{}", pid, seq));
    let tmp_path = path.with_file_name(tmp_name);

    {
        let mut file = fs::File::create(&tmp_path).map_err(|e| e.to_string())?;
        file.write_all(json.as_bytes()).map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            e.to_string()
        })?;
        file.sync_all().map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            e.to_string()
        })?;
    }

    // Rename temp file over destination atomically (with brief retry for transient Windows locks)
    let mut last_err = None;
    for attempt in 0..3 {
        match fs::rename(&tmp_path, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    let _ = fs::remove_file(&tmp_path);
    Err(last_err
        .map(|e| e.to_string())
        .unwrap_or_else(|| "Failed to rename temporary data file".to_string()))
}

pub fn load_stored_data() -> AppData {
    let mut guard = data_store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(ref cached) = *guard {
        return cached.clone();
    }
    let path = storage_file_path();
    let loaded = load_stored_data_from_path(&path);
    *guard = Some(loaded.clone());
    loaded
}

/// Atomically loads, mutates, and saves `AppData` while holding the global persistence mutex.
pub fn update_stored_data<F, R>(f: F) -> Result<R, String>
where
    F: FnOnce(&mut AppData) -> R,
{
    try_update_stored_data(|data| Ok((f(data), true)))
}

/// Atomically loads, runs a fallible mutation, and conditionally saves `AppData` while holding
/// the global persistence mutex. The closure returns `Ok((result, should_save))`.
pub fn try_update_stored_data<F, R>(f: F) -> Result<R, String>
where
    F: FnOnce(&mut AppData) -> Result<(R, bool), String>,
{
    let mut guard = data_store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = storage_file_path();
    let current = match *guard {
        Some(ref cached) => cached.clone(),
        None => {
            let loaded = load_stored_data_from_path(&path);
            *guard = Some(loaded.clone());
            loaded
        }
    };

    let mut next = current;
    let (result, should_save) = f(&mut next)?;
    if should_save {
        save_stored_data_to_path(&next, &path)?;
        *guard = Some(next);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_app_data_default_is_empty() {
        let app_data = AppData::default();
        assert!(app_data.candidate_profile.is_none());
        assert!(app_data.prospects.is_empty());
        assert!(app_data.hit_list.is_empty());
        assert!(app_data.work_history.is_empty());
        assert!(app_data.special_fields.is_empty());
    }

    #[test]
    fn test_app_data_deserialization_from_empty_json() {
        let json = "{}";
        let parsed: AppData = serde_json::from_str(json).expect("Empty JSON should parse with defaults");
        assert!(parsed.candidate_profile.is_none());
        assert!(parsed.prospects.is_empty());
        assert!(parsed.hit_list.is_empty());
    }

    #[test]
    fn test_app_data_backward_compatibility_with_partial_fields() {
        let json = r#"{
            "candidateProfile": {
                "fullName": "Barnaby Featherstitch",
                "email": "barnaby@canopy.forest"
            },
            "resumeSource": "/path/to/nest_tailoring_resume.pdf",
            "prospects": [
                {
                    "id": "p-1",
                    "company": "Bramble & Burlap Guild",
                    "jobTitle": "Master Twig Weaver",
                    "url": "https://bramble-burlap.forest/perch/1",
                    "status": "Applied",
                    "dateAdded": "2026-10-01"
                }
            ]
        }"#;

        let parsed: AppData = serde_json::from_str(json).expect("Partial legacy JSON should deserialize");
        let profile = parsed.candidate_profile.expect("Profile should be present");
        assert_eq!(profile.full_name, "Barnaby Featherstitch");
        assert_eq!(profile.email, "barnaby@canopy.forest");
        assert_eq!(parsed.prospects.len(), 1);
        assert_eq!(parsed.prospects[0].company, "Bramble & Burlap Guild");
        assert!(parsed.hit_list.is_empty());
        assert!(parsed.special_fields.is_empty());
    }

    #[test]
    fn test_hit_list_aliases_deserialization() {
        // Test that 'outreachRoster' alias correctly maps to hit_list
        let json = r#"{
            "outreachRoster": [
                {
                    "id": "h-1",
                    "companyName": "Canopy & Cobwebs Haberdashery",
                    "websiteUrl": "https://canopy-cobwebs.forest",
                    "industry": "Fine Leaf Weaving",
                    "status": "Targeted",
                    "contact": {
                        "name": "Penelope Plumage",
                        "title": "Head of Twig Architecture"
                    }
                }
            ]
        }"#;

        let parsed: AppData = serde_json::from_str(json).expect("Alias outreachRoster should deserialize");
        assert_eq!(parsed.hit_list.len(), 1);
        assert_eq!(parsed.hit_list[0].company_name, "Canopy & Cobwebs Haberdashery");
        assert_eq!(parsed.hit_list[0].contact.name, "Penelope Plumage");
    }

    #[test]
    fn test_special_field_roundtrip() {
        let field = SpecialField {
            id: "sp-1".to_string(),
            label: "Cover Note".to_string(),
            content: "Excited about Tailorbird!".to_string(),
        };

        let json = serde_json::to_string(&field).expect("Serialization should succeed");
        let decoded: SpecialField = serde_json::from_str(&json).expect("Deserialization should succeed");
        assert_eq!(decoded.id, "sp-1");
        assert_eq!(decoded.label, "Cover Note");
        assert_eq!(decoded.content, "Excited about Tailorbird!");
    }

    #[test]
    fn test_save_and_load_filesystem_roundtrip() {
        let temp_dir = std::env::temp_dir();
        let unique_name = format!(
            "tailorbird_test_{}.json",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let test_file = temp_dir.join(unique_name);

        let test_data = AppData {
            candidate_profile: Some(CandidateProfile {
                full_name: "Robin Needlewing".to_string(),
                email: "robin@nest.forest".to_string(),
                phone: "(555) CHIRP-02".to_string(),
                ..Default::default()
            }),
            search_criteria: Some(SearchCriteria {
                title: "Chief Twig Weaver".to_string(),
                location: "High Canopy".to_string(),
                ..Default::default()
            }),
            prospects: vec![Prospect {
                id: "p-test-1".to_string(),
                company: "Great Oak Guild".to_string(),
                job_title: "Senior Leaf Stitcher".to_string(),
                url: "https://great-oak.forest/perch/1".to_string(),
                status: "Applied".to_string(),
                date_added: "2026-10-02".to_string(),
                notes: "Notes on spider-silk tensile strength and leaf alignment".to_string(),
            }],
            ..Default::default()
        };

        // Test save
        let save_res = save_stored_data_to_path(&test_data, &test_file);
        assert!(save_res.is_ok(), "Saving data to temp file should succeed");

        // Test load
        let loaded = load_stored_data_from_path(&test_file);
        assert_eq!(loaded.prospects.len(), 1);
        assert_eq!(loaded.prospects[0].company, "Great Oak Guild");
        assert_eq!(loaded.prospects[0].notes, "Notes on spider-silk tensile strength and leaf alignment");
        assert!(loaded.candidate_profile.is_some());
        assert_eq!(loaded.candidate_profile.as_ref().unwrap().full_name, "Robin Needlewing");

        // Clean up
        let _ = fs::remove_file(&test_file);
    }

    #[test]
    fn test_corrupt_json_creates_backup_and_returns_error() {
        let unique_dir = std::env::temp_dir().join(format!(
            "tailorbird_corrupt_test_{}_{}",
            std::process::id(),
            TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&unique_dir).expect("Should create temp test dir");
        let test_file = unique_dir.join("tailorbird_data.json");
        let corrupt_content = "{ \"candidateProfile\": { \"fullName\": \"Robin Featherstone\" BROKEN";
        fs::write(&test_file, corrupt_content).expect("Should write corrupt file");

        let res = try_load_stored_data_from_path(&test_file);
        assert!(res.is_err(), "Corrupt JSON should return Err");

        // Verify original file is untouched
        assert_eq!(
            fs::read_to_string(&test_file).expect("Original file should still exist"),
            corrupt_content
        );

        // Verify backup file exists with .corrupt. prefix and identical content
        let backups: Vec<PathBuf> = fs::read_dir(&unique_dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with("tailorbird_data.json.corrupt."))
                    .unwrap_or(false)
            })
            .collect();
        assert_eq!(backups.len(), 1, "Exactly one corrupt backup file should exist");
        assert_eq!(
            fs::read_to_string(&backups[0]).expect("Backup should be readable"),
            corrupt_content
        );

        let _ = fs::remove_dir_all(&unique_dir);
    }

    #[test]
    fn test_atomic_save_overwrites_existing_and_cleans_temp_files() {
        let unique_dir = std::env::temp_dir().join(format!(
            "tailorbird_atomic_test_{}_{}",
            std::process::id(),
            TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&unique_dir).expect("Should create temp test dir");
        let test_file = unique_dir.join("tailorbird_data.json");

        let first = AppData {
            candidate_profile: Some(CandidateProfile {
                full_name: "Finley Sparrow".to_string(),
                email: "nest@aviary.example".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        save_stored_data_to_path(&first, &test_file).expect("Initial atomic save should succeed");

        let second = AppData {
            candidate_profile: Some(CandidateProfile {
                full_name: "Wren Macaw".to_string(),
                email: "robin@maplegrove.dev".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        save_stored_data_to_path(&second, &test_file).expect("Overwrite atomic save should succeed");

        let loaded = try_load_stored_data_from_path(&test_file).expect("Reload should succeed");
        assert_eq!(
            loaded.candidate_profile.as_ref().unwrap().full_name,
            "Wren Macaw"
        );

        // Ensure no lingering .tmp files remain
        let leftover_tmps: Vec<PathBuf> = fs::read_dir(&unique_dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.contains(".tmp."))
                    .unwrap_or(false)
            })
            .collect();
        assert!(leftover_tmps.is_empty(), "No temp files should remain after atomic save");

        let _ = fs::remove_dir_all(&unique_dir);
    }

    #[test]
    fn test_resolve_linux_config_dir_empty_xdg_falls_back_to_home() {
        assert_eq!(
            resolve_linux_config_dir(Some(""), Some("/home/robin")),
            Some(PathBuf::from("/home/robin").join(".config").join("tailorbird"))
        );
        assert_eq!(
            resolve_linux_config_dir(Some("   \t  "), Some("/home/robin")),
            Some(PathBuf::from("/home/robin").join(".config").join("tailorbird"))
        );
        assert_eq!(
            resolve_linux_config_dir(Some("/custom/xdg"), Some("/home/robin")),
            Some(PathBuf::from("/custom/xdg").join("tailorbird"))
        );
        assert_eq!(resolve_linux_config_dir(Some(""), Some("  ")), None);
    }

    #[test]
    fn test_mcp_reverts_persistence_and_skip_when_empty() {
        let empty = AppData::default();
        let empty_json = serde_json::to_string(&empty).expect("Serialize default AppData");
        assert!(
            !empty_json.contains("mcpReverts"),
            "Empty mcpReverts should be omitted from JSON"
        );

        let mut data = AppData::default();
        data.record_profile_revert("role", "Leaf Engineer".to_string(), "Senior Nest Architect");
        let prospect = Prospect {
            id: "p-1".to_string(),
            company: "Wren Industries".to_string(),
            job_title: "Canopy Lead".to_string(),
            url: "https://aviary.network/jobs/1".to_string(),
            status: "Interested".to_string(),
            date_added: "2026-12-06".to_string(),
            notes: String::new(),
        };
        data.prospects.push(prospect.clone());
        data.record_prospect_revert("p-1", None, &prospect);

        let serialized = serde_json::to_string(&data).expect("Serialize AppData with reverts");
        assert!(serialized.contains("\"mcpReverts\""));
        let reloaded: AppData = serde_json::from_str(&serialized).expect("Reload AppData");
        assert_eq!(
            reloaded.mcp_reverts.profile.get("role").map(String::as_str),
            Some("Leaf Engineer")
        );
        assert_eq!(reloaded.mcp_reverts.prospects.get("p-1"), Some(&None));
    }
}
