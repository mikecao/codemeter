use serde::{Deserialize, Serialize};
use std::fs;
use std::future::Future;
#[cfg(target_os = "macos")]
use std::process::Command;
use std::sync::Mutex;
use std::time::Instant;
use tauri::{
    image::Image,
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
    Manager, PhysicalPosition, PhysicalSize, Rect, WindowEvent,
};

#[derive(Serialize, Clone)]
pub struct UsageWindow {
    label: String,
    percent: f64,
    resets_at: Option<String>,
}

impl UsageWindow {
    fn new(label: &str, percent: f64, resets_at: Option<String>) -> Self {
        Self {
            label: label.to_string(),
            percent,
            resets_at,
        }
    }
}

#[derive(Serialize, Clone)]
pub struct UsageData {
    windows: Vec<UsageWindow>,
}

#[derive(Serialize, Clone)]
#[serde(tag = "status")]
pub enum ServiceResult {
    #[serde(rename = "ok")]
    Ok(UsageData),
    #[serde(rename = "not_logged_in")]
    NotLoggedIn { login_hint: String },
    /// The CLI's config directory doesn't exist, so it's presumably not installed.
    #[serde(rename = "not_installed")]
    NotInstalled,
    #[serde(rename = "error")]
    Error { message: String },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct ProviderSettings {
    pub claude: bool,
    pub codex: bool,
    pub opencode: bool,
    pub grok: bool,
    pub antigravity: bool,
}

impl Default for ProviderSettings {
    fn default() -> Self {
        Self {
            claude: true,
            codex: true,
            opencode: true,
            grok: true,
            antigravity: true,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub providers: ProviderSettings,
}

fn settings_path(app: &tauri::AppHandle) -> Option<std::path::PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .or_else(|| dirs::config_dir().map(|d| d.join("codemeter")))
        .map(|d| d.join("settings.json"))
}

fn load_settings_from_path(path: &std::path::Path) -> Settings {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Settings>(&raw).ok())
        .unwrap_or_default()
}

fn write_settings_to_path(path: &std::path::Path, settings: &Settings) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Cannot create settings directory: {}", e))?;
    }
    let serialized = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
    let tmp_path = path.with_file_name(format!("settings.json.{}.tmp", std::process::id()));
    fs::write(&tmp_path, serialized).map_err(|e| format!("Cannot write settings.json: {}", e))?;
    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("Cannot save settings.json: {}", e)
    })
}

#[derive(Serialize, Clone)]
pub struct AllUsage {
    claude: ServiceResult,
    codex: ServiceResult,
    opencode: ServiceResult,
    grok: ServiceResult,
    antigravity: ServiceResult,
}

struct CachedResult {
    data: ServiceResult,
    fetched_at: Instant,
}

type Cache = Mutex<Option<CachedResult>>;

struct AppState {
    claude_cache: Cache,
    codex_cache: Cache,
    opencode_cache: Cache,
    grok_cache: Cache,
    antigravity_cache: Cache,
    settings: Mutex<Settings>,
}

const CACHE_SECS: u64 = 300; // 5 minutes

#[tauri::command]
fn get_settings(state: tauri::State<'_, AppState>) -> Settings {
    state.settings.lock().unwrap().clone()
}

#[tauri::command]
fn save_settings(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    settings: Settings,
) -> Result<(), String> {
    let path = settings_path(&app).ok_or_else(|| "Cannot determine config directory".to_string())?;
    write_settings_to_path(&path, &settings)?;
    *state.settings.lock().unwrap() = settings;
    Ok(())
}

async fn cached_if_enabled<F>(enabled: bool, cache: &Cache, fetch: F) -> ServiceResult
where
    F: Future<Output = ServiceResult>,
{
    if !enabled {
        return ServiceResult::NotInstalled;
    }
    cached(cache, fetch).await
}

#[tauri::command]
async fn get_usage(state: tauri::State<'_, AppState>) -> Result<AllUsage, ()> {
    let providers = state.settings.lock().unwrap().providers.clone();
    let (claude, codex, opencode, grok, antigravity) = tokio::join!(
        cached_if_enabled(providers.claude, &state.claude_cache, fetch_claude_usage()),
        cached_if_enabled(providers.codex, &state.codex_cache, fetch_codex_usage()),
        cached_if_enabled(
            providers.opencode,
            &state.opencode_cache,
            fetch_opencode_usage()
        ),
        cached_if_enabled(providers.grok, &state.grok_cache, fetch_grok_usage()),
        cached_if_enabled(
            providers.antigravity,
            &state.antigravity_cache,
            fetch_antigravity_usage()
        ),
    );
    Ok(AllUsage {
        claude,
        codex,
        opencode,
        grok,
        antigravity,
    })
}

async fn cached<F>(cache: &Cache, fetch: F) -> ServiceResult
where
    F: Future<Output = ServiceResult>,
{
    {
        let cache = cache.lock().unwrap();
        if let Some(ref c) = *cache {
            if c.fetched_at.elapsed().as_secs() < CACHE_SECS {
                return c.data.clone();
            }
        }
    }

    let result = fetch.await;
    let mut cache = cache.lock().unwrap();
    *cache = Some(CachedResult {
        data: result.clone(),
        fetched_at: Instant::now(),
    });
    result
}

// --- Claude ---

struct ClaudeCreds {
    access_token: String,
    refresh_token: String,
    raw: serde_json::Value,
    storage: ClaudeCredsStorage,
}

#[derive(Deserialize)]
struct ClaudeTokenResponse {
    access_token: String,
    refresh_token: String,
    expires_in: u64,
}

enum ClaudeCredsStorage {
    File(std::path::PathBuf),
    #[cfg(target_os = "macos")]
    Keychain {
        service: &'static str,
    },
}

async fn refresh_claude_token(refresh_token: &str) -> Result<ClaudeTokenResponse, String> {
    let client = reqwest::Client::new();
    let resp = client
        .post("https://console.anthropic.com/v1/oauth/token")
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", "9d1c250a-e61b-44d9-88ed-5944d1962f5e"),
        ])
        .send()
        .await
        .map_err(|e| e.to_string())?;

    resp.json::<ClaudeTokenResponse>()
        .await
        .map_err(|e| e.to_string())
}

fn claude_creds_paths(home: &std::path::Path) -> [std::path::PathBuf; 2] {
    [
        home.join(".claude").join(".credentials.json"),
        home.join(".claude").join("credentials.json"),
    ]
}

fn parse_claude_creds(raw: &str, storage: ClaudeCredsStorage) -> Result<ClaudeCreds, String> {
    let creds = serde_json::from_str::<serde_json::Value>(raw).map_err(|e| e.to_string())?;
    let oauth = creds["claudeAiOauth"]
        .as_object()
        .ok_or_else(|| "Missing claudeAiOauth".to_string())?;
    let access_token = oauth["accessToken"]
        .as_str()
        .ok_or_else(|| "Missing access token".to_string())?
        .to_string();
    let refresh_token = oauth["refreshToken"]
        .as_str()
        .ok_or_else(|| "Missing refresh token".to_string())?
        .to_string();

    Ok(ClaudeCreds {
        access_token,
        refresh_token,
        raw: creds,
        storage,
    })
}

#[cfg(target_os = "macos")]
fn load_claude_creds_from_keychain() -> Option<ClaudeCreds> {
    for service in ["Claude Code-credentials", "Claude Code"] {
        let output = match Command::new("security")
            .args(["find-generic-password", "-s", service, "-w"])
            .output()
        {
            Ok(output) => output,
            Err(_) => continue,
        };

        if !output.status.success() {
            continue;
        }

        let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if raw.is_empty() {
            continue;
        }

        if let Ok(creds) = parse_claude_creds(&raw, ClaudeCredsStorage::Keychain { service }) {
            return Some(creds);
        }
    }

    None
}

fn load_claude_creds(home: &std::path::Path) -> Option<ClaudeCreds> {
    #[cfg(target_os = "macos")]
    if let Some(creds) = load_claude_creds_from_keychain() {
        return Some(creds);
    }

    for path in claude_creds_paths(home) {
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(_) => continue,
        };

        if let Ok(creds) = parse_claude_creds(&raw, ClaudeCredsStorage::File(path)) {
            return Some(creds);
        }
    }

    None
}

fn save_claude_creds(
    creds: &ClaudeCreds,
    access_token: &str,
    refresh_token: &str,
    expires_in: u64,
) {
    let mut updated = creds.raw.clone();
    let expires_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + expires_in * 1000;
    updated["claudeAiOauth"]["accessToken"] = serde_json::json!(access_token);
    updated["claudeAiOauth"]["refreshToken"] = serde_json::json!(refresh_token);
    updated["claudeAiOauth"]["expiresAt"] = serde_json::json!(expires_at);

    let serialized = match serde_json::to_string(&updated) {
        Ok(s) => s,
        Err(_) => return,
    };

    match &creds.storage {
        ClaudeCredsStorage::File(path) => {
            let _ = fs::write(path, serialized);
        }
        #[cfg(target_os = "macos")]
        ClaudeCredsStorage::Keychain { service } => {
            let account = std::env::var("USER").unwrap_or_else(|_| "claude".into());
            let _ = Command::new("security")
                .args([
                    "add-generic-password",
                    "-U",
                    "-a",
                    &account,
                    "-s",
                    service,
                    "-w",
                    &serialized,
                ])
                .output();
        }
    }
}

async fn claude_api_call(token: &str) -> Result<serde_json::Value, reqwest::StatusCode> {
    let client = reqwest::Client::new();
    let resp = client
        .get("https://api.anthropic.com/api/oauth/usage")
        .header("Authorization", format!("Bearer {}", token))
        .header("anthropic-beta", "oauth-2025-04-20")
        .send()
        .await
        .map_err(|_| reqwest::StatusCode::INTERNAL_SERVER_ERROR)?;

    let status = resp.status();
    if !status.is_success() {
        return Err(status);
    }

    resp.json()
        .await
        .map_err(|_| reqwest::StatusCode::INTERNAL_SERVER_ERROR)
}

async fn fetch_claude_usage() -> ServiceResult {
    let home = match dirs::home_dir() {
        Some(h) => h,
        None => {
            return ServiceResult::Error {
                message: "Cannot find home directory".into(),
            }
        }
    };

    let creds = match load_claude_creds(&home) {
        Some(creds) => creds,
        None if !home.join(".claude").is_dir() => return ServiceResult::NotInstalled,
        None => {
            return ServiceResult::NotLoggedIn {
                login_hint: "Run: claude login".into(),
            }
        }
    };

    // Try with current token
    match claude_api_call(&creds.access_token).await {
        Ok(body) => return match parse_claude_response(&body) {
            Ok(data) => ServiceResult::Ok(data),
            Err(message) => ServiceResult::Error { message },
        },
        Err(status)
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::TOO_MANY_REQUESTS =>
        {
            // Refresh and retry
        }
        Err(e) => {
            return ServiceResult::Error {
                message: format!("API error: {}", e),
            }
        }
    }

    // Refresh token
    let token_resp = match refresh_claude_token(&creds.refresh_token).await {
        Ok(t) => t,
        Err(_) => {
            return ServiceResult::NotLoggedIn {
                login_hint: "Session expired. Run: claude login".into(),
            }
        }
    };
    save_claude_creds(
        &creds,
        &token_resp.access_token,
        &token_resp.refresh_token,
        token_resp.expires_in,
    );

    match claude_api_call(&token_resp.access_token).await {
        Ok(body) => match parse_claude_response(&body) {
            Ok(data) => ServiceResult::Ok(data),
            Err(message) => ServiceResult::Error { message },
        },
        Err(e) => ServiceResult::Error {
            message: format!("API error: {}", e),
        },
    }
}

fn parse_claude_response(body: &serde_json::Value) -> Result<UsageData, String> {
    // Windows are keyed by name; any of them may be null depending on plan/rollout,
    // so only emit the ones that are actually present.
    let mut windows: Vec<UsageWindow> = [
        ("five_hour", "5h limit"),
        ("seven_day", "Weekly limit"),
        ("seven_day_opus", "Weekly limit (Opus)"),
        ("seven_day_sonnet", "Weekly limit (Sonnet)"),
    ]
    .iter()
    .map(|(k, label)| (&body[*k], *label))
    .filter(|(w, _)| w.is_object())
    .map(|(w, label)| {
        UsageWindow::new(
            label,
            w["utilization"].as_f64().unwrap_or(0.0),
            w["resets_at"].as_str().and_then(normalize_iso),
        )
    })
    .collect();

    // Model-specific weekly limits (e.g. Fable) only appear in the `limits` array,
    // as `weekly_scoped` entries whose scope names the model or surface.
    if let Some(limits) = body["limits"].as_array() {
        for limit in limits.iter().filter(|l| l["kind"] == "weekly_scoped") {
            let Some(name) = scoped_limit_name(&limit["scope"]) else {
                continue;
            };
            let label = format!("Weekly limit ({})", name);
            if windows.iter().any(|w| w.label == label) {
                continue;
            }
            windows.push(UsageWindow::new(
                &label,
                limit["percent"].as_f64().unwrap_or(0.0),
                limit["resets_at"].as_str().and_then(normalize_iso),
            ));
        }
    }

    if windows.is_empty() {
        return Err("No usage windows in response".into());
    }
    Ok(UsageData { windows })
}

/// Display name for a scoped limit: the model if present, otherwise the surface.
fn scoped_limit_name(scope: &serde_json::Value) -> Option<String> {
    ["model", "surface"].iter().find_map(|k| {
        let v = &scope[*k];
        v["display_name"]
            .as_str()
            .or_else(|| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    })
}

// --- Helpers ---

fn unix_to_iso(ts: u64) -> String {
    chrono::DateTime::from_timestamp(ts as i64, 0)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_default()
}

/// Normalize any RFC3339 timestamp (e.g. `+00:00` offsets) to a canonical UTC string.
fn normalize_iso(s: &str) -> Option<String> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.with_timezone(&chrono::Utc).to_rfc3339())
}

fn env_path(var: &str) -> Option<std::path::PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
}

fn position_window_near_tray(window: &tauri::WebviewWindow, tray_rect: &Rect) {
    let window_size = window
        .outer_size()
        .unwrap_or_else(|_| PhysicalSize::new(640, 440));
    let tray_position = tray_rect.position.to_physical::<f64>(1.0);
    let tray_size = tray_rect.size.to_physical::<u32>(1.0);

    let monitor = window
        .monitor_from_point(tray_position.x, tray_position.y)
        .ok()
        .flatten()
        .or_else(|| window.current_monitor().ok().flatten())
        .or_else(|| window.primary_monitor().ok().flatten());

    let Some(monitor) = monitor else {
        let x = (tray_position.x - (window_size.width as f64 / 2.0)).round() as i32;
        let y = tray_position.y.round() as i32 + tray_size.height as i32 + 8;
        let _ = window.set_position(PhysicalPosition::new(x, y));
        return;
    };

    let work_area = monitor.work_area();
    let work_x = work_area.position.x;
    let work_y = work_area.position.y;
    let work_width = work_area.size.width as i32;
    let work_height = work_area.size.height as i32;
    let window_width = window_size.width as i32;
    let window_height = window_size.height as i32;
    let padding = 8;

    let icon_center_x = tray_position.x + (tray_size.width as f64 / 2.0);
    let icon_center_y = tray_position.y + (tray_size.height as f64 / 2.0);
    let work_center_y = work_y as f64 + (work_height as f64 / 2.0);

    let mut x = (icon_center_x - (window_width as f64 / 2.0)).round() as i32;
    let mut y = if icon_center_y <= work_center_y {
        (tray_position.y + tray_size.height as f64).round() as i32 + padding
    } else {
        tray_position.y.round() as i32 - window_height - padding
    };

    let min_x = work_x + padding;
    let max_x = work_x + work_width - window_width - padding;
    let min_y = work_y + padding;
    let max_y = work_y + work_height - window_height - padding;

    x = if max_x < min_x {
        work_x
    } else {
        x.clamp(min_x, max_x)
    };

    y = if max_y < min_y {
        work_y
    } else {
        y.clamp(min_y, max_y)
    };

    let _ = window.set_position(PhysicalPosition::new(x, y));
}

#[cfg(target_os = "macos")]
fn set_popup_space_visibility_webview(window: &tauri::WebviewWindow, visible: bool) {
    let _ = window.set_visible_on_all_workspaces(visible);
}

#[cfg(not(target_os = "macos"))]
fn set_popup_space_visibility_webview(_window: &tauri::WebviewWindow, _visible: bool) {}

#[cfg(target_os = "macos")]
fn set_popup_space_visibility_window(window: &tauri::Window, visible: bool) {
    let _ = window.set_visible_on_all_workspaces(visible);
}

#[cfg(not(target_os = "macos"))]
fn set_popup_space_visibility_window(_window: &tauri::Window, _visible: bool) {}

// --- Codex ---

async fn fetch_codex_usage() -> ServiceResult {
    let home = match dirs::home_dir() {
        Some(h) => h,
        None => {
            return ServiceResult::Error {
                message: "Cannot find home directory".into(),
            }
        }
    };

    let codex_dir = home.join(".codex");
    if !codex_dir.is_dir() {
        return ServiceResult::NotInstalled;
    }

    let auth_path = codex_dir.join("auth.json");
    let auth_str = match fs::read_to_string(&auth_path) {
        Ok(s) => s,
        Err(_) => {
            return ServiceResult::NotLoggedIn {
                login_hint: "Run: codex --login".into(),
            }
        }
    };

    let auth: serde_json::Value = match serde_json::from_str(&auth_str) {
        Ok(a) => a,
        Err(_) => {
            return ServiceResult::NotLoggedIn {
                login_hint: "Run: codex --login".into(),
            }
        }
    };

    let token = match auth["tokens"]["access_token"].as_str() {
        Some(t) => t,
        None => {
            return ServiceResult::NotLoggedIn {
                login_hint: "Run: codex --login".into(),
            }
        }
    };
    let account_id = match auth["tokens"]["account_id"].as_str() {
        Some(id) => id,
        None => {
            return ServiceResult::NotLoggedIn {
                login_hint: "Run: codex --login".into(),
            }
        }
    };

    let client = reqwest::Client::new();
    let resp = match client
        .get("https://chatgpt.com/backend-api/wham/usage")
        .header("Authorization", format!("Bearer {}", token))
        .header("ChatGPT-Account-Id", account_id)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return ServiceResult::Error {
                message: format!("Request failed: {}", e),
            }
        }
    };

    if resp.status() == reqwest::StatusCode::UNAUTHORIZED
        || resp.status() == reqwest::StatusCode::FORBIDDEN
    {
        return ServiceResult::NotLoggedIn {
            login_hint: "Session expired. Run: codex --login".into(),
        };
    }

    let body: serde_json::Value = match resp.json().await {
        Ok(b) => b,
        Err(e) => {
            return ServiceResult::Error {
                message: format!("Invalid response: {}", e),
            }
        }
    };

    // Codex may omit either window (e.g. the hourly limit was temporarily removed),
    // so label each one by its actual duration rather than by position.
    let windows: Vec<UsageWindow> = ["primary_window", "secondary_window"]
        .iter()
        .map(|k| &body["rate_limit"][*k])
        .filter(|w| w.is_object())
        .map(|w| {
            UsageWindow::new(
                &window_label_from_seconds(w["limit_window_seconds"].as_u64()),
                w["used_percent"].as_f64().unwrap_or(0.0),
                w["reset_at"].as_u64().map(unix_to_iso),
            )
        })
        .collect();

    if windows.is_empty() {
        return ServiceResult::Error {
            message: "No rate limit windows in response".into(),
        };
    }

    ServiceResult::Ok(UsageData { windows })
}

/// Human label for a rate-limit window given its length in seconds.
fn window_label_from_seconds(secs: Option<u64>) -> String {
    const HOUR: u64 = 3600;
    const DAY: u64 = 24 * HOUR;
    match secs {
        None => "Usage".into(),
        Some(s) if s % (7 * DAY) == 0 && s / (7 * DAY) == 1 => "Weekly limit".into(),
        Some(s) if s % DAY == 0 => format!("{}d limit", s / DAY),
        Some(s) if s % HOUR == 0 => format!("{}h limit", s / HOUR),
        Some(s) => format!("{}m limit", s / 60),
    }
}

// --- OpenCode Go ---

const OPENCODE_GO_USAGE_URL: &str = "https://opencode.ai/zen/go/v1/usage";
const OPENCODE_LOGIN_HINT: &str = "Run: opencode auth login (select OpenCode Go)";

fn opencode_auth_path(home: &std::path::Path) -> std::path::PathBuf {
    let data_dir =
        env_path("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local").join("share"));
    data_dir.join("opencode").join("auth.json")
}

async fn fetch_opencode_usage() -> ServiceResult {
    let home = match dirs::home_dir() {
        Some(h) => h,
        None => {
            return ServiceResult::Error {
                message: "Cannot find home directory".into(),
            }
        }
    };

    let auth_path = opencode_auth_path(&home);
    if !auth_path.parent().is_some_and(|d| d.is_dir()) {
        return ServiceResult::NotInstalled;
    }

    let auth: serde_json::Value = match fs::read_to_string(&auth_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
    {
        Some(a) => a,
        None => {
            return ServiceResult::NotLoggedIn {
                login_hint: OPENCODE_LOGIN_HINT.into(),
            }
        }
    };

    let key = match auth["opencode-go"]["key"].as_str() {
        Some(k) if !k.is_empty() => k,
        _ => {
            return ServiceResult::NotLoggedIn {
                login_hint: OPENCODE_LOGIN_HINT.into(),
            }
        }
    };

    let client = reqwest::Client::new();
    let resp = match client
        .get(OPENCODE_GO_USAGE_URL)
        .header("Authorization", format!("Bearer {}", key))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return ServiceResult::Error {
                message: format!("Request failed: {}", e),
            }
        }
    };

    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return ServiceResult::NotLoggedIn {
            login_hint: format!("Invalid API key. {}", OPENCODE_LOGIN_HINT),
        };
    }
    if !status.is_success() {
        return ServiceResult::Error {
            message: format!("API error: {}", status),
        };
    }

    let body: serde_json::Value = match resp.json().await {
        Ok(b) => b,
        Err(e) => {
            return ServiceResult::Error {
                message: format!("Invalid response: {}", e),
            }
        }
    };

    let usage = &body["usage"];
    let windows: Vec<UsageWindow> = [
        ("rolling", "5h limit"),
        ("weekly", "Weekly limit"),
        ("monthly", "Monthly limit"),
    ]
    .iter()
    .filter(|(k, _)| usage[*k].is_object())
    .map(|(k, label)| {
        UsageWindow::new(
            label,
            usage[*k]["percent"].as_f64().unwrap_or(0.0),
            usage[*k]["resetsAt"].as_str().and_then(normalize_iso),
        )
    })
    .collect();

    if windows.is_empty() {
        return ServiceResult::Error {
            message: "No usage data in response".into(),
        };
    }

    ServiceResult::Ok(UsageData { windows })
}

// --- Grok ---

const GROK_BILLING_URL: &str = "https://cli-chat-proxy.grok.com/v1/billing?format=credits";
const GROK_DEFAULT_ISSUER: &str = "https://auth.x.ai";
const GROK_LOGIN_HINT: &str = "Run: grok login";
const GROK_DEFAULT_TOKEN_TTL_SECS: i64 = 6 * 60 * 60;
const GROK_LOCK_TIMEOUT_MS: u64 = 10_000;

#[derive(Clone)]
struct GrokCreds {
    /// Key of this entry inside the top-level `auth.json` object.
    entry_key: String,
    key: String,
    refresh_token: Option<String>,
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
    issuer: String,
    client_id: Option<String>,
    principal_type: Option<String>,
    principal_id: Option<String>,
}

#[derive(Deserialize)]
struct GrokTokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
}

fn grok_home() -> Option<std::path::PathBuf> {
    env_path("GROK_HOME").or_else(|| dirs::home_dir().map(|h| h.join(".grok")))
}

fn parse_grok_creds(raw: &str) -> Option<GrokCreds> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let obj = value.as_object()?;

    let mut fallback: Option<GrokCreds> = None;
    for (entry_key, entry) in obj {
        let key = match entry["key"].as_str() {
            Some(k) if !k.is_empty() => k.to_string(),
            _ => continue,
        };
        let as_string = |field: &str| entry[field].as_str().map(String::from);
        let creds = GrokCreds {
            entry_key: entry_key.clone(),
            key,
            refresh_token: as_string("refresh_token"),
            expires_at: entry["expires_at"]
                .as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&chrono::Utc)),
            issuer: as_string("oidc_issuer").unwrap_or_else(|| GROK_DEFAULT_ISSUER.into()),
            client_id: as_string("oidc_client_id"),
            principal_type: as_string("principal_type"),
            principal_id: as_string("principal_id"),
        };
        // Prefer an entry we can actually refresh.
        if creds.refresh_token.is_some() {
            return Some(creds);
        }
        if fallback.is_none() {
            fallback = Some(creds);
        }
    }
    fallback
}

fn grok_token_expired(creds: &GrokCreds) -> bool {
    match creds.expires_at {
        // Treat tokens expiring within the next minute as expired.
        Some(exp) => exp <= chrono::Utc::now() + chrono::Duration::seconds(60),
        None => false,
    }
}

/// Acquire the same advisory lock the Grok CLI uses (`auth.json.lock`) so we never
/// race it on a refresh-token rotation. Polls so a wedged holder can't block forever.
async fn lock_grok_auth(auth_path: &std::path::Path) -> Result<fs::File, String> {
    use fs2::FileExt;

    let lock_path = auth_path.with_file_name("auth.json.lock");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(&lock_path)
        .map_err(|e| format!("Cannot open lock file: {}", e))?;

    let deadline = Instant::now() + std::time::Duration::from_millis(GROK_LOCK_TIMEOUT_MS);
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(file),
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Err(e) => return Err(format!("Timed out waiting for auth lock: {}", e)),
        }
    }
}

fn save_grok_creds(
    auth_path: &std::path::Path,
    raw: &str,
    entry_key: &str,
    token: &GrokTokenResponse,
) -> Result<(), String> {
    let mut value: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("Invalid auth.json: {}", e))?;
    let entry = value
        .get_mut(entry_key)
        .ok_or_else(|| "Auth entry disappeared".to_string())?;

    let now = chrono::Utc::now();
    let expires_at = now
        + chrono::Duration::seconds(token.expires_in.unwrap_or(GROK_DEFAULT_TOKEN_TTL_SECS));
    entry["key"] = serde_json::json!(token.access_token);
    entry["create_time"] =
        serde_json::json!(now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true));
    entry["expires_at"] =
        serde_json::json!(expires_at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true));
    if let Some(rt) = &token.refresh_token {
        entry["refresh_token"] = serde_json::json!(rt);
    }

    let serialized = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?;

    // Atomic replace, mirroring the CLI's own `auth.json.<pid>.tmp` pattern.
    let tmp_path = auth_path.with_file_name(format!("auth.json.{}.tmp", std::process::id()));
    fs::write(&tmp_path, serialized).map_err(|e| format!("Cannot write auth.json: {}", e))?;
    fs::rename(&tmp_path, auth_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("Cannot replace auth.json: {}", e)
    })
}

/// Refresh the Grok OIDC session and persist it. Returns the new access token.
async fn refresh_grok_token(
    auth_path: &std::path::Path,
    creds: &GrokCreds,
) -> Result<String, String> {
    let refresh_token = creds
        .refresh_token
        .clone()
        .ok_or_else(|| "No refresh token".to_string())?;

    let lock = lock_grok_auth(auth_path).await?;
    let result = refresh_grok_token_locked(auth_path, creds, &refresh_token).await;
    let _ = fs2::FileExt::unlock(&lock);
    result
}

async fn refresh_grok_token_locked(
    auth_path: &std::path::Path,
    creds: &GrokCreds,
    refresh_token: &str,
) -> Result<String, String> {
    // Re-read under the lock: the CLI may have rotated the token in the meantime.
    let raw =
        fs::read_to_string(auth_path).map_err(|e| format!("Cannot read auth.json: {}", e))?;
    if let Some(fresh) = parse_grok_creds(&raw) {
        if fresh.key != creds.key && !grok_token_expired(&fresh) {
            return Ok(fresh.key);
        }
    }

    let mut params: Vec<(&str, &str)> = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
    ];
    if let Some(cid) = &creds.client_id {
        params.push(("client_id", cid));
    }
    if let Some(pt) = &creds.principal_type {
        params.push(("principal_type", pt));
    }
    if let Some(pid) = &creds.principal_id {
        params.push(("principal_id", pid));
    }

    let token_url = format!("{}/oauth2/token", creds.issuer.trim_end_matches('/'));
    let client = reqwest::Client::new();
    let resp = client
        .post(&token_url)
        .form(&params)
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("Refresh request failed: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!("Refresh failed: {}", resp.status()));
    }

    let token: GrokTokenResponse = resp
        .json()
        .await
        .map_err(|e| format!("Invalid refresh response: {}", e))?;

    save_grok_creds(auth_path, &raw, &creds.entry_key, &token)?;
    Ok(token.access_token)
}

async fn grok_api_call(token: &str) -> Result<serde_json::Value, reqwest::StatusCode> {
    let client = reqwest::Client::new();
    let resp = client
        .get(GROK_BILLING_URL)
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await
        .map_err(|_| reqwest::StatusCode::INTERNAL_SERVER_ERROR)?;

    let status = resp.status();
    if !status.is_success() {
        return Err(status);
    }

    resp.json()
        .await
        .map_err(|_| reqwest::StatusCode::INTERNAL_SERVER_ERROR)
}

fn parse_grok_response(body: &serde_json::Value) -> UsageData {
    let cfg = &body["config"];

    // Mirrors the CLI: prefer `creditUsagePercent`, fall back to legacy used/monthlyLimit.
    let percent = cfg["creditUsagePercent"]
        .as_f64()
        .or_else(|| {
            let limit = cfg["monthlyLimit"]["val"].as_f64()?;
            let used = cfg["used"]["val"].as_f64()?;
            (limit > 0.0).then(|| used / limit * 100.0)
        })
        .unwrap_or(0.0)
        .clamp(0.0, 100.0);

    let resets_at = cfg["currentPeriod"]["end"]
        .as_str()
        .or_else(|| cfg["billingPeriodEnd"].as_str())
        .and_then(normalize_iso);

    let label = match cfg["currentPeriod"]["type"].as_str() {
        Some(t) if t.contains("WEEKLY") => "Weekly limit",
        Some(t) if t.contains("MONTHLY") => "Monthly limit",
        _ => "Usage",
    };

    UsageData {
        windows: vec![UsageWindow::new(label, percent, resets_at)],
    }
}

async fn fetch_grok_usage() -> ServiceResult {
    let auth_path = match grok_home() {
        Some(h) => h.join("auth.json"),
        None => {
            return ServiceResult::Error {
                message: "Cannot find home directory".into(),
            }
        }
    };

    if !auth_path.parent().is_some_and(|d| d.is_dir()) {
        return ServiceResult::NotInstalled;
    }

    let creds = match fs::read_to_string(&auth_path)
        .ok()
        .and_then(|raw| parse_grok_creds(&raw))
    {
        Some(c) => c,
        None => {
            return ServiceResult::NotLoggedIn {
                login_hint: GROK_LOGIN_HINT.into(),
            }
        }
    };

    let expired_hint = || ServiceResult::NotLoggedIn {
        login_hint: format!("Session expired. {}", GROK_LOGIN_HINT),
    };

    // Refresh up front if we already know the token is stale.
    let mut token = creds.key.clone();
    if grok_token_expired(&creds) {
        token = match refresh_grok_token(&auth_path, &creds).await {
            Ok(t) => t,
            Err(_) => return expired_hint(),
        };
    }

    match grok_api_call(&token).await {
        Ok(body) => return ServiceResult::Ok(parse_grok_response(&body)),
        Err(status)
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN =>
        {
            // Refresh and retry
        }
        Err(e) => {
            return ServiceResult::Error {
                message: format!("API error: {}", e),
            }
        }
    }

    let token = match refresh_grok_token(&auth_path, &creds).await {
        Ok(t) => t,
        Err(_) => return expired_hint(),
    };

    match grok_api_call(&token).await {
        Ok(body) => ServiceResult::Ok(parse_grok_response(&body)),
        Err(status)
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN =>
        {
            expired_hint()
        }
        Err(e) => ServiceResult::Error {
            message: format!("API error: {}", e),
        },
    }
}

// --- Antigravity (agy) ---

const ANTIGRAVITY_LOGIN_HINT: &str = "Run: agy";
const ANTIGRAVITY_TIMEOUT_SECS: u64 = 30;
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn is_executable_file(path: &std::path::Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_agy_binary() -> Option<std::path::PathBuf> {
    // Explicit override is authoritative.
    if let Some(raw) = std::env::var_os("ANTIGRAVITY_CLI_PATH") {
        let path = std::path::PathBuf::from(raw);
        return is_executable_file(&path).then_some(path);
    }

    let bin_name = if cfg!(windows) { "agy.exe" } else { "agy" };

    // Check standard install locations first (GUI apps often have a minimal PATH).
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    #[cfg(target_os = "windows")]
    if let Some(local_app_data) = dirs::data_local_dir() {
        candidates.push(local_app_data.join("agy").join("bin").join(bin_name));
    }
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".local").join("bin").join(bin_name));
    }
    #[cfg(target_os = "macos")]
    {
        candidates.push(std::path::PathBuf::from("/opt/homebrew/bin/agy"));
        candidates.push(std::path::PathBuf::from("/usr/local/bin/agy"));
        candidates.push(std::path::PathBuf::from(
            "/Applications/Antigravity.app/Contents/MacOS/agy",
        ));
        candidates.push(std::path::PathBuf::from(
            "/Applications/Gemini.app/Contents/MacOS/agy",
        ));
    }
    #[cfg(target_os = "linux")]
    {
        candidates.push(std::path::PathBuf::from("/usr/local/bin/agy"));
        candidates.push(std::path::PathBuf::from("/usr/bin/agy"));
    }

    for path in candidates {
        if is_executable_file(&path) {
            return Some(path);
        }
    }

    // Fall back to PATH lookup.
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(bin_name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    None
}

fn agy_text_requires_login(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "not logged in",
        "not signed in",
        "unauthenticated",
        "authentication required",
        "login required",
        "please log in",
        "please sign in",
        "sign in to continue",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn agy_text_is_network_error(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "no such host",
        "connection refused",
        "connection reset",
        "network is unreachable",
        "deadline exceeded",
        "i/o timeout",
        "timed out",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn classify_agy_failure(stdout: &str, stderr: &str, code: Option<i32>) -> ServiceResult {
    let combined = format!("{}\n{}", stderr, stdout);
    if agy_text_requires_login(&combined) {
        return ServiceResult::NotLoggedIn {
            login_hint: ANTIGRAVITY_LOGIN_HINT.into(),
        };
    }
    if agy_text_is_network_error(&combined) {
        return ServiceResult::Error {
            message: "Network error querying Antigravity".into(),
        };
    }
    let message = match code {
        Some(c) => format!("agy exited with status {}", c),
        None => "agy failed".into(),
    };
    ServiceResult::Error { message }
}

fn short_antigravity_group_name(raw: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("gemini") {
        "Gemini".into()
    } else if lower.contains("claude") && lower.contains("gpt") {
        "Claude & GPT".into()
    } else if trimmed.is_empty() {
        "Quota".into()
    } else {
        trimmed.to_string()
    }
}

fn antigravity_window_meta(bucket: &serde_json::Value) -> (u8, String) {
    let window = bucket["window"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let id = bucket["id"]
        .as_str()
        .or_else(|| bucket["bucketId"].as_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let name = bucket["name"]
        .as_str()
        .or_else(|| bucket["displayName"].as_str())
        .unwrap_or_default()
        .trim();
    let name_lower = name.to_ascii_lowercase();

    if window == "5h"
        || id.ends_with("-5h")
        || name_lower.contains("five hour")
        || name_lower.contains("5-hour")
        || name_lower.contains("5h")
    {
        (0, "5h limit".into())
    } else if window == "weekly" || id.ends_with("-weekly") || name_lower.contains("weekly") {
        (1, "Weekly limit".into())
    } else if window == "daily" || id.ends_with("-daily") || name_lower.contains("daily") {
        (2, "Daily limit".into())
    } else if window == "monthly" || id.ends_with("-monthly") || name_lower.contains("monthly") {
        (3, "Monthly limit".into())
    } else if !name.is_empty() {
        (4, name.to_string())
    } else if !id.is_empty() {
        (4, id)
    } else {
        (4, "Usage".into())
    }
}

/// Normalize an RFC3339 timestamp, treating epoch-zero sentinels (`1970-01-01T00:00:00Z`)
/// returned for untouched buckets as absent.
fn normalize_antigravity_reset(s: &str) -> Option<String> {
    let dt = chrono::DateTime::parse_from_rfc3339(s).ok()?;
    if dt.timestamp() <= 0 {
        return None;
    }
    Some(dt.with_timezone(&chrono::Utc).to_rfc3339())
}

fn parse_agy_json_stdout(stdout: &str) -> Result<serde_json::Value, String> {
    let trimmed = stdout.trim();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return Ok(v);
    }
    // Defensive fallback if any non-JSON prefix line was printed before the JSON report.
    for line in trimmed.lines().rev() {
        let line = line.trim();
        if line.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                return Ok(v);
            }
        }
    }
    Err("Invalid JSON output from agy".into())
}

fn parse_antigravity_response(body: &serde_json::Value) -> Result<UsageData, String> {
    let status = body["status"].as_str().unwrap_or_default();
    if status != "SUCCESS" {
        return Err("Unsuccessful usage report from agy".into());
    }

    let command = &body["command"];
    if command["name"].as_str() != Some("usage") {
        return Err("Unexpected command response from agy".into());
    }

    let groups = command["data"]["groups"]
        .as_array()
        .ok_or_else(|| "No quota groups in agy response".to_string())?;

    struct ParsedBucket {
        order: u8,
        base_label: String,
        percent: f64,
        resets_at: Option<String>,
    }

    let mut parsed_groups: Vec<(String, Vec<ParsedBucket>)> = Vec::new();
    for group in groups {
        let Some(buckets) = group["buckets"].as_array() else {
            continue;
        };
        let mut group_buckets: Vec<ParsedBucket> = Vec::new();
        for bucket in buckets {
            if bucket["disabled"].as_bool() == Some(true) {
                continue;
            }
            let remaining = bucket["remaining_fraction"]
                .as_f64()
                .or_else(|| bucket["remainingFraction"].as_f64())
                .or_else(|| bucket["remaining"]["remaining_fraction"].as_f64())
                .or_else(|| bucket["remaining"]["remainingFraction"].as_f64());
            let Some(remaining) = remaining.filter(|f| f.is_finite()) else {
                continue;
            };
            let percent = ((1.0 - remaining.clamp(0.0, 1.0)) * 100.0).clamp(0.0, 100.0);
            let resets_at = bucket["reset_time"]
                .as_str()
                .or_else(|| bucket["resetTime"].as_str())
                .and_then(normalize_antigravity_reset);
            let (order, base_label) = antigravity_window_meta(bucket);
            group_buckets.push(ParsedBucket {
                order,
                base_label,
                percent,
                resets_at,
            });
        }
        if group_buckets.is_empty() {
            continue;
        }
        group_buckets.sort_by_key(|b| b.order);
        let group_name = group["name"]
            .as_str()
            .or_else(|| group["displayName"].as_str())
            .unwrap_or_default();
        parsed_groups.push((short_antigravity_group_name(group_name), group_buckets));
    }

    if parsed_groups.is_empty() {
        return Err("No quota buckets in agy response".into());
    }

    let show_group_suffix = parsed_groups.len() > 1;
    let mut windows: Vec<UsageWindow> = Vec::new();
    for (group_name, buckets) in parsed_groups {
        for bucket in buckets {
            let label = if show_group_suffix {
                format!("{} ({})", bucket.base_label, group_name)
            } else {
                bucket.base_label
            };
            if windows.iter().any(|w| w.label == label) {
                continue;
            }
            windows.push(UsageWindow::new(&label, bucket.percent, bucket.resets_at));
        }
    }

    Ok(UsageData { windows })
}

async fn fetch_antigravity_usage() -> ServiceResult {
    let Some(bin) = find_agy_binary() else {
        return ServiceResult::NotInstalled;
    };

    let mut cmd = tokio::process::Command::new(&bin);
    cmd.args([
        "-p",
        "/usage",
        "--output-format",
        "json",
        "--print-timeout",
        "25s",
    ])
    .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
    .current_dir(std::env::temp_dir())
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .kill_on_drop(true);

    #[cfg(target_os = "windows")]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let output = match tokio::time::timeout(
        std::time::Duration::from_secs(ANTIGRAVITY_TIMEOUT_SECS),
        cmd.output(),
    )
    .await
    {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            return ServiceResult::Error {
                message: format!("Failed to run agy: {}", e),
            }
        }
        Err(_) => {
            return ServiceResult::Error {
                message: "Timed out querying agy".into(),
            }
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if !output.status.success() {
        return classify_agy_failure(&stdout, &stderr, output.status.code());
    }

    let body = match parse_agy_json_stdout(&stdout) {
        Ok(v) => v,
        Err(message) => {
            if agy_text_requires_login(&format!("{}\n{}", stderr, stdout)) {
                return ServiceResult::NotLoggedIn {
                    login_hint: ANTIGRAVITY_LOGIN_HINT.into(),
                };
            }
            return ServiceResult::Error { message };
        }
    };

    match parse_antigravity_response(&body) {
        Ok(data) => ServiceResult::Ok(data),
        Err(message) => {
            if agy_text_requires_login(&stdout) {
                ServiceResult::NotLoggedIn {
                    login_hint: ANTIGRAVITY_LOGIN_HINT.into(),
                }
            } else {
                ServiceResult::Error { message }
            }
        }
    }
}

// --- App ---

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(AppState {
            claude_cache: Mutex::new(None),
            codex_cache: Mutex::new(None),
            opencode_cache: Mutex::new(None),
            grok_cache: Mutex::new(None),
            antigravity_cache: Mutex::new(None),
            settings: Mutex::new(Settings::default()),
        })
        .invoke_handler(tauri::generate_handler![
            get_usage,
            get_settings,
            save_settings
        ])
        .setup(|app| {
            if let Some(path) = settings_path(app.handle()) {
                let loaded = load_settings_from_path(&path);
                *app.state::<AppState>().settings.lock().unwrap() = loaded;
            }

            // macOS: run as an accessory (menu bar / notification center only,
            // no Dock icon and no app menu bar).
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            if cfg!(debug_assertions) {
                app.handle().plugin(
                    tauri_plugin_log::Builder::default()
                        .level(log::LevelFilter::Info)
                        .build(),
                )?;
            }

            // Hide the main window on startup
            let window = app.get_webview_window("main").unwrap();

            // macOS: strip the title bar / traffic-light buttons so the window
            // reads as a bare popup. Windows and Linux keep their normal frame.
            #[cfg(target_os = "macos")]
            window.set_decorations(false)?;

            window.hide()?;

            // Create system tray icon (embedded at compile time)
            let tray_icon = Image::from_bytes(include_bytes!("../icons/icon.png"))?;

            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&quit])?;

            let win = window.clone();
            TrayIconBuilder::new()
                .icon(tray_icon)
                .tooltip("codemeter")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| {
                    if event.id() == "quit" {
                        app.exit(0);
                    }
                })
                .on_tray_icon_event(move |_tray, event| {
                    if let tauri::tray::TrayIconEvent::Click {
                        rect,
                        button: tauri::tray::MouseButton::Left,
                        button_state: tauri::tray::MouseButtonState::Up,
                        ..
                    } = event
                    {
                        if win.is_visible().unwrap_or(false) {
                            let _ = win.hide();
                            set_popup_space_visibility_webview(&win, false);
                        } else {
                            set_popup_space_visibility_webview(&win, true);
                            position_window_near_tray(&win, &rect);
                            let _ = win.show();
                            let _ = win.set_focus();
                        }
                    }
                })
                .build(app)?;

            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
                set_popup_space_visibility_window(window, false);
            } else if cfg!(target_os = "macos") {
                if let WindowEvent::Focused(false) = event {
                    let _ = window.hide();
                    set_popup_space_visibility_window(window, false);
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_antigravity_usage_report_multi_group() {
        let body = serde_json::json!({
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {
                                    "id": "gemini-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 0.735,
                                    "reset_time": "2026-12-04T17:15:04Z"
                                },
                                {
                                    "id": "gemini-5h",
                                    "name": "Five Hour Limit Remaining",
                                    "window": "5h",
                                    "remaining_fraction": 0.90,
                                    "reset_time": "2026-11-29T08:01:35Z"
                                }
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "buckets": [
                                {
                                    "id": "3p-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 1.0,
                                    "reset_time": "1970-01-01T00:00:00Z"
                                },
                                {
                                    "id": "3p-5h",
                                    "name": "Five Hour Limit Remaining",
                                    "window": "5h",
                                    "remaining_fraction": 1.0,
                                    "reset_time": "1970-01-01T00:00:00Z"
                                }
                            ]
                        }
                    ]
                }
            }
        });

        let data = parse_antigravity_response(&body).expect("should parse");
        assert_eq!(data.windows.len(), 4);

        assert_eq!(data.windows[0].label, "5h limit (Gemini)");
        assert!((data.windows[0].percent - 10.0).abs() < 1e-6);
        assert_eq!(
            data.windows[0].resets_at.as_deref(),
            Some("2026-11-29T08:01:35+00:00")
        );

        assert_eq!(data.windows[1].label, "Weekly limit (Gemini)");
        assert!((data.windows[1].percent - 26.5).abs() < 1e-6);
        assert_eq!(
            data.windows[1].resets_at.as_deref(),
            Some("2026-12-04T17:15:04+00:00")
        );

        assert_eq!(data.windows[2].label, "5h limit (Claude & GPT)");
        assert!((data.windows[2].percent - 0.0).abs() < 1e-6);
        assert_eq!(data.windows[2].resets_at, None);

        assert_eq!(data.windows[3].label, "Weekly limit (Claude & GPT)");
        assert!((data.windows[3].percent - 0.0).abs() < 1e-6);
        assert_eq!(data.windows[3].resets_at, None);
    }

    #[test]
    fn parse_antigravity_single_group_omits_suffix_and_skips_disabled() {
        let body = serde_json::json!({
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {
                                    "id": "gemini-weekly",
                                    "window": "weekly",
                                    "remaining_fraction": 0.5,
                                    "reset_time": "2026-12-04T17:15:04Z"
                                },
                                {
                                    "id": "gemini-5h",
                                    "window": "5h",
                                    "disabled": true,
                                    "remaining_fraction": 1.0
                                }
                            ]
                        }
                    ]
                }
            }
        });

        let data = parse_antigravity_response(&body).expect("should parse");
        assert_eq!(data.windows.len(), 1);
        assert_eq!(data.windows[0].label, "Weekly limit");
        assert!((data.windows[0].percent - 50.0).abs() < 1e-6);
    }

    #[test]
    fn classify_agy_failures() {
        match classify_agy_failure("", "Error: authentication required", Some(1)) {
            ServiceResult::NotLoggedIn { login_hint } => assert_eq!(login_hint, "Run: agy"),
            _ => panic!("expected NotLoggedIn"),
        }
        match classify_agy_failure("", "dial tcp: lookup foo: no such host", Some(1)) {
            ServiceResult::Error { message } => assert!(message.contains("Network")),
            _ => panic!("expected network Error"),
        }
    }

    #[test]
    fn parse_agy_stdout_handles_leading_noise() {
        let raw = "Fetching usage...\n{\"status\":\"SUCCESS\",\"command\":{\"name\":\"usage\",\"data\":{\"groups\":[]}}}\n";
        let v = parse_agy_json_stdout(raw).expect("should extract trailing JSON");
        assert_eq!(v["status"], "SUCCESS");
    }

    #[test]
    fn settings_roundtrip_and_defaults() {
        let dir = std::env::temp_dir().join(format!("codemeter-test-{}", std::process::id()));
        let path = dir.join("settings.json");

        // Missing file falls back to all providers enabled.
        assert_eq!(load_settings_from_path(&path), Settings::default());

        // Partial JSON keeps unspecified providers enabled.
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, r#"{"providers":{"grok":false}}"#).unwrap();
        let partial = load_settings_from_path(&path);
        assert!(!partial.providers.grok);
        assert!(partial.providers.claude);
        assert!(partial.providers.antigravity);

        // Save + reload round-trip.
        let mut custom = Settings::default();
        custom.providers.codex = false;
        custom.providers.opencode = false;
        write_settings_to_path(&path, &custom).unwrap();
        assert_eq!(load_settings_from_path(&path), custom);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[ignore = "requires local signed-in agy CLI"]
    async fn live_fetch_antigravity_usage() {
        let result = fetch_antigravity_usage().await;
        println!("{}", serde_json::to_string_pretty(&result).unwrap());
        assert!(matches!(result, ServiceResult::Ok(_)));
    }
}
