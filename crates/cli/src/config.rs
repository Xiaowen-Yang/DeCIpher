//! CLI configuration reader & writer (`~/.decipher/config.json`).
//!
//! Priority (highest first):
//!   1. Environment variables: `DECIPHER_API_KEY`, `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`,
//!      `DECIPHER_MODEL`, `DECIPHER_BASE_URL`, `DECIPHER_PROVIDER`
//!   2. `~/.decipher/config.json` (or `$DECIPHER_CONFIG_DIR/config.json`)
//!   3. Built-in defaults

use std::path::{Path, PathBuf};

use decipher_policy::PolicyMode;
use serde::Deserialize;
use serde_json::{Map, Value, json};

/// Supported keys for `decipher setting set <key> <value>`.
pub const SETTING_CONFIG_KEYS: &[&str] = &[
    "provider",
    "model",
    "base_url",
    "api_key",
    "policy_mode",
    "approval_policy",
    "max_iterations",
    "notification_command",
];

const VALID_PROVIDERS: &[&str] = &["openai", "anthropic", "custom", "auto"];
const VALID_POLICY_MODES: &[&str] = &["auto", "read-only", "granular", "full-access"];
const VALID_APPROVAL_POLICIES: &[&str] = &["on-request", "on-failure", "never"];
const NULLABLE_CONFIG_KEYS: &[&str] = &["api_key", "base_url", "notification_command"];

/// Which provider protocol to use for LLM calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderType {
    /// Anthropic /v1/messages protocol (x-api-key header).
    Anthropic,
    /// OpenAI /v1/chat/completions protocol (Bearer auth).
    /// Also used for ZhiPu, Groq, Mistral, Together, Deepseek, vLLM, etc.
    OpenAi,
}

/// Runtime configuration for the CLI.
#[derive(Debug, Clone)]
pub struct CliConfig {
    pub api_key: String,
    pub model: String,
    /// Optional base URL override (e.g. for local proxies or alternative providers).
    pub base_url: Option<String>,
    /// Working directory — defaults to `$PWD`.
    pub workspace: String,
    pub policy_mode: PolicyMode,
    /// If true, start in plan mode (generate plan before executing).
    pub plan_mode_flag: bool,
    /// Which provider protocol to use.
    pub provider_type: ProviderType,
}

#[derive(Debug, Deserialize, Default)]
struct ConfigFile {
    api_key: Option<String>,
    model: Option<String>,
    base_url: Option<String>,
    policy_mode: Option<String>,
    /// Provider type: "anthropic", "openai", "custom", or "auto" (default).
    provider: Option<String>,
}

impl CliConfig {
    /// Load config from environment variables and `~/.decipher/config.json`.
    pub fn load() -> Self {
        let file: ConfigFile = read_config_file().unwrap_or_default();

        let api_key = std::env::var("DECIPHER_API_KEY")
            .or_else(|_| std::env::var("ANTHROPIC_API_KEY"))
            .or_else(|_| std::env::var("OPENAI_API_KEY"))
            .ok()
            .or(file.api_key)
            .unwrap_or_default();

        let model = std::env::var("DECIPHER_MODEL")
            .ok()
            .or(file.model)
            .unwrap_or_else(|| "claude-sonnet-4-6".to_string());

        let base_url = std::env::var("DECIPHER_BASE_URL").ok().or(file.base_url);

        let policy_mode = match file.policy_mode.as_deref() {
            Some("read-only") => PolicyMode::ReadOnly,
            Some("granular") => PolicyMode::Granular,
            Some("full-access") => PolicyMode::FullAccess,
            _ => PolicyMode::Auto,
        };

        let workspace = std::env::current_dir()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();

        // --plan flag from CLI args.
        let plan_mode_flag = std::env::args().any(|a| a == "--plan");

        // Provider detection: explicit > env > auto-detect from base_url/model.
        let provider_type = std::env::var("DECIPHER_PROVIDER")
            .ok()
            .or(file.provider)
            .map(|s| match s.to_lowercase().as_str() {
                "anthropic" => ProviderType::Anthropic,
                "openai" => ProviderType::OpenAi,
                "custom" => match base_url.as_deref() {
                    Some(url) if url.contains("anthropic.com") => ProviderType::Anthropic,
                    _ => ProviderType::OpenAi,
                },
                _ => auto_detect_provider(base_url.as_deref(), &model),
            })
            .unwrap_or_else(|| auto_detect_provider(base_url.as_deref(), &model));

        Self {
            api_key,
            model,
            base_url,
            workspace,
            policy_mode,
            plan_mode_flag,
            provider_type,
        }
    }
}

/// Return the DeCIpher home directory (`$DECIPHER_CONFIG_DIR` or `~/.decipher`).
pub fn decipher_home() -> PathBuf {
    if let Ok(dir) = std::env::var("DECIPHER_CONFIG_DIR") {
        return dir.into();
    }
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(|h| PathBuf::from(h).join(".decipher"))
        .unwrap_or_else(|_| PathBuf::from(".decipher"))
}

/// Return the path to `config.json` inside `home`.
pub fn config_path(home: &Path) -> PathBuf {
    home.join("config.json")
}

/// Normalize CLI key names (`api-key` -> `api_key`).
pub fn normalize_config_key(key: &str) -> String {
    key.trim().replace('-', "_")
}

/// Check whether `key` is a supported `setting` key.
pub fn can_update_config_key(key: &str) -> bool {
    let normalized = normalize_config_key(key);
    SETTING_CONFIG_KEYS.contains(&normalized.as_str())
}

/// Mask a secret value for safe terminal display.
pub fn mask_secret(value: Option<&str>) -> Option<String> {
    let raw = value?;
    if raw.is_empty() {
        return None;
    }
    let chars: Vec<char> = raw.chars().collect();
    if chars.len() < 6 {
        return Some("***".to_string());
    }
    let prefix: String = chars[..2].iter().collect();
    let suffix: String = chars[chars.len() - 2..].iter().collect();
    let masked = format!("{prefix}-***{suffix}");
    Some(masked.replace("--***", "-***"))
}

/// Coerce and validate a setting value for `key`.
pub fn coerce_and_validate_value(key: &str, raw_value: &str) -> Result<Value, String> {
    let normalized = normalize_config_key(key);
    let text = raw_value.trim();

    if NULLABLE_CONFIG_KEYS.contains(&normalized.as_str())
        && matches!(text.to_ascii_lowercase().as_str(), "default" | "none" | "null")
    {
        return Ok(Value::Null);
    }

    match normalized.as_str() {
        "provider" => {
            if !VALID_PROVIDERS.contains(&text) {
                return Err(format!(
                    "Invalid provider '{text}'. Expected one of: {}",
                    VALID_PROVIDERS.join(", ")
                ));
            }
            Ok(Value::String(text.to_string()))
        }
        "base_url" => {
            if !is_valid_http_url(text) {
                return Err("Invalid base_url. Expected a full http(s) URL.".to_string());
            }
            Ok(Value::String(text.to_string()))
        }
        "policy_mode" => {
            if !VALID_POLICY_MODES.contains(&text) {
                return Err(format!(
                    "Invalid policy_mode '{text}'. Expected one of: {}",
                    VALID_POLICY_MODES.join(", ")
                ));
            }
            Ok(Value::String(text.to_string()))
        }
        "approval_policy" => {
            if !VALID_APPROVAL_POLICIES.contains(&text) {
                return Err(format!(
                    "Invalid approval_policy '{text}'. Expected one of: {}",
                    VALID_APPROVAL_POLICIES.join(", ")
                ));
            }
            Ok(Value::String(text.to_string()))
        }
        "max_iterations" => {
            let parsed: i64 = text
                .parse()
                .map_err(|_| "Invalid max_iterations. Expected a positive integer.".to_string())?;
            if parsed <= 0 {
                return Err("Invalid max_iterations. Expected a positive integer.".to_string());
            }
            Ok(json!(parsed))
        }
        _ => Ok(Value::String(text.to_string())),
    }
}

fn is_valid_http_url(url: &str) -> bool {
    let rest = if let Some(r) = url.strip_prefix("https://") {
        r
    } else if let Some(r) = url.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or("");
    !host.is_empty() && !host.chars().any(char::is_whitespace)
}

/// Read `<home>/config.json` as a raw JSON object map.
fn read_config_map(home: &Path) -> Map<String, Value> {
    let path = config_path(home);
    let raw = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Map::new(),
        Err(e) => {
            eprintln!("Warning: Could not read config ({e}). Using defaults.");
            return Map::new();
        }
    };

    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(map)) => map,
        _ => {
            eprintln!("Warning: Config file contains invalid JSON: {}", path.display());
            Map::new()
        }
    }
}

/// Update a single key in `<home>/config.json`, preserving all other keys.
pub fn set_config_value(home: &Path, raw_key: &str, raw_value: &str) -> Result<(String, Value), String> {
    let key = normalize_config_key(raw_key);
    if !can_update_config_key(&key) {
        return Err(format!(
            "Unsupported setting '{raw_key}'. Supported keys: {}",
            SETTING_CONFIG_KEYS.join(", ")
        ));
    }

    let value = coerce_and_validate_value(&key, raw_value)?;
    let mut map = read_config_map(home);
    map.insert(key.clone(), value.clone());

    std::fs::create_dir_all(home)
        .map_err(|e| format!("Failed to create config directory {}: {e}", home.display()))?;
    let path = config_path(home);
    let serialized = serde_json::to_string_pretty(&Value::Object(map))
        .map_err(|e| format!("Failed to serialize config: {e}"))?;
    std::fs::write(&path, format!("{serialized}\n"))
        .map_err(|e| format!("Failed to write {}: {e}", path.display()))?;

    Ok((key, value))
}

/// Build the sanitized JSON view printed by `decipher setting show`.
pub fn build_settings_view(home: &Path) -> Value {
    let map = read_config_map(home);

    let provider = map
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    let model = map
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("claude-sonnet-4-6");
    let base_url = map.get("base_url").and_then(Value::as_str);
    let api_key_masked = mask_secret(map.get("api_key").and_then(Value::as_str));
    let policy_mode = map
        .get("policy_mode")
        .and_then(Value::as_str)
        .unwrap_or("auto");

    json!({
        "provider": provider,
        "model": model,
        "base_url": base_url,
        "api_key": api_key_masked,
        "policy_mode": policy_mode,
        "persistence": {
            "config_dir": home.display().to_string(),
            "config_path": config_path(home).display().to_string(),
            "sessions_dir": home.join("sessions").display().to_string(),
        }
    })
}

/// Remove `<home>/config.json` to reset configuration to defaults.
pub fn reset_config(home: &Path) -> Result<(), String> {
    let path = config_path(home);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Failed to remove {}: {e}", path.display())),
    }
}

/// Read `~/.decipher/config.json` if it exists.
fn read_config_file() -> Option<ConfigFile> {
    let path = config_path(&decipher_home());
    let content = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

/// Auto-detect provider from base_url and model name.
///
/// Default → Anthropic (native Claude). Custom base_url → OpenAI-compatible
/// unless it's `api.anthropic.com`.
pub fn auto_detect_provider(base_url: Option<&str>, model: &str) -> ProviderType {
    // Explicit Anthropic endpoint or claude model with default endpoint.
    match base_url {
        None => {
            // No custom URL. Anthropic if it looks like a Claude model, OpenAI otherwise.
            if model.starts_with("claude-") {
                ProviderType::Anthropic
            } else if model.starts_with("gpt-")
                || model.starts_with("o1")
                || model.starts_with("o3")
                || model.starts_with("o4")
            {
                ProviderType::OpenAi
            } else {
                // Unknown model, no base_url — default Anthropic (the original behavior).
                ProviderType::Anthropic
            }
        }
        Some(url) => {
            if url.contains("anthropic.com") {
                ProviderType::Anthropic
            } else {
                // Any custom base URL → OpenAI-compatible protocol.
                ProviderType::OpenAi
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_home() -> PathBuf {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "decipher-cli-config-test-{}-{}",
            std::process::id(),
            id
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn normalize_and_validate_keys() {
        assert_eq!(normalize_config_key("api-key"), "api_key");
        assert_eq!(normalize_config_key("base-url"), "base_url");
        assert!(can_update_config_key("api-key"));
        assert!(can_update_config_key("policy-mode"));
        assert!(!can_update_config_key("unknown_key"));
    }

    #[test]
    fn mask_secret_handles_short_and_long_values() {
        assert_eq!(mask_secret(None), None);
        assert_eq!(mask_secret(Some("")), None);
        assert_eq!(mask_secret(Some("abc")), Some("***".to_string()));
        assert_eq!(mask_secret(Some("sk-1234567890ab")), Some("sk-***ab".to_string()));
    }

    #[test]
    fn set_show_and_reset_round_trip() {
        let home = temp_home();

        let (k, v) = set_config_value(&home, "provider", "openai").unwrap();
        assert_eq!(k, "provider");
        assert_eq!(v, Value::String("openai".into()));

        let (k, _) = set_config_value(&home, "api-key", "sk-secret99").unwrap();
        assert_eq!(k, "api_key");

        let view = build_settings_view(&home);
        assert_eq!(view["provider"], "openai");
        assert_eq!(view["api_key"], "sk-***99");

        // Clearing nullable key with "default" sets it to null.
        let (_, v) = set_config_value(&home, "api-key", "default").unwrap();
        assert_eq!(v, Value::Null);
        let view = build_settings_view(&home);
        assert_eq!(view["api_key"], Value::Null);

        reset_config(&home).unwrap();
        assert!(!config_path(&home).exists());
        // Resetting again when already absent should still succeed.
        reset_config(&home).unwrap();

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn validation_rejects_invalid_values() {
        let home = temp_home();
        assert!(set_config_value(&home, "provider", "invalid").is_err());
        assert!(set_config_value(&home, "base_url", "ftp://example.com").is_err());
        assert!(set_config_value(&home, "policy_mode", "yolo").is_err());
        assert!(set_config_value(&home, "max_iterations", "0").is_err());
        assert!(set_config_value(&home, "not_a_key", "foo").is_err());
        let _ = std::fs::remove_dir_all(&home);
    }
}
