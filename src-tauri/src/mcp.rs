use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpProfile {
    None,
    Web,
    Files,
    BlockedCombo,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, rename = "serverUrl", skip_serializing_if = "Option::is_none")]
    pub server_url: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConfig {
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
}

#[derive(Default)]
struct ProfileSyncState {
    mtime: Option<SystemTime>,
    valid: bool,
}

#[derive(Default)]
struct McpProfileCaches {
    files: ProfileSyncState,
    web: ProfileSyncState,
}

static MCP_CACHES: OnceLock<Mutex<McpProfileCaches>> = OnceLock::new();

pub fn mcp_files_path(config_dir: &Path) -> PathBuf {
    config_dir.join("mcp-files.json")
}

pub fn mcp_web_path(config_dir: &Path) -> PathBuf {
    config_dir.join("mcp-web.json")
}

fn workspaces_root(config_dir: &Path) -> PathBuf {
    config_dir.join(".workspaces")
}

fn empty_workspace_dir(config_dir: &Path) -> PathBuf {
    workspaces_root(config_dir).join("none")
}

fn profile_workspace_dir(config_dir: &Path, profile: McpProfile) -> PathBuf {
    match profile {
        McpProfile::Files => workspaces_root(config_dir).join("files"),
        McpProfile::Web => workspaces_root(config_dir).join("web"),
        McpProfile::None | McpProfile::BlockedCombo => empty_workspace_dir(config_dir),
    }
}

fn profile_plugin_name(profile: McpProfile) -> &'static str {
    match profile {
        McpProfile::Files => "beck-mcp-files",
        McpProfile::Web => "beck-mcp-web",
        McpProfile::None | McpProfile::BlockedCombo => "beck-mcp-none",
    }
}

fn profile_plugin_dir(config_dir: &Path, profile: McpProfile) -> PathBuf {
    profile_workspace_dir(config_dir, profile)
        .join(".agents")
        .join("plugins")
        .join(profile_plugin_name(profile))
}

fn has_control_chars(s: &str) -> bool {
    s.chars().any(|c| c.is_control())
}

fn is_forbidden_fs_root(arg: &str) -> bool {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return false;
    }

    let lower = trimmed.to_ascii_lowercase().replace('/', "\\");
    let stripped = lower.trim_end_matches('\\');

    if stripped.is_empty() || (stripped.len() == 2 && stripped.ends_with(':')) {
        return true;
    }

    if lower.contains("\\.ssh")
        || lower.contains("\\.gemini")
        || lower == ".ssh"
        || lower == ".gemini"
    {
        return true;
    }

    if let Ok(home) = std::env::var("USERPROFILE") {
        let home_norm = home.to_ascii_lowercase().replace('/', "\\");
        if stripped == home_norm.trim_end_matches('\\') {
            return true;
        }
    }

    false
}

fn validate_profile_config(cfg: &McpConfig, profile: McpProfile) -> Result<(), String> {
    let mut has_filesystem = false;
    let mut has_fetch = false;

    for (name, server) in &cfg.mcp_servers {
        let lower_name = name.to_ascii_lowercase();
        if lower_name == "filesystem" {
            has_filesystem = true;
        }
        if lower_name == "fetch" {
            has_fetch = true;
        }

        if server.url.is_some() || server.server_url.is_some() {
            return Err(format!(
                "Server '{name}' uses HTTP/URL transport; only stdio transport is allowed"
            ));
        }

        if server.command.trim().is_empty() || has_control_chars(&server.command) {
            return Err(format!("Server '{name}' has an invalid command"));
        }

        for arg in &server.args {
            if has_control_chars(arg) {
                return Err(format!("Server '{name}' has control characters in args"));
            }
            if lower_name == "filesystem" && is_forbidden_fs_root(arg) {
                return Err(format!(
                    "Filesystem server path '{arg}' is blocked (use specific folders like Desktop/Documents)"
                ));
            }
        }

        for (k, v) in &server.env {
            if k.trim().is_empty() || has_control_chars(k) || has_control_chars(v) {
                return Err(format!("Server '{name}' has invalid env entry"));
            }
        }
    }

    // Enforce strict profile isolation: never allow filesystem + fetch in the same config.
    if has_filesystem && has_fetch {
        return Err("Profile cannot combine both filesystem and fetch servers".to_string());
    }
    if profile == McpProfile::Files && has_fetch {
        return Err("mcp-files.json cannot include the fetch server".to_string());
    }
    if profile == McpProfile::Web && has_filesystem {
        return Err("mcp-web.json cannot include the filesystem server".to_string());
    }

    Ok(())
}

fn default_files_config(desktop_dir: Option<&Path>, documents_dir: Option<&Path>) -> McpConfig {
    let mut servers = BTreeMap::new();
    let mut fs_args = vec![
        "-y".to_string(),
        "@modelcontextprotocol/server-filesystem".to_string(),
    ];
    if let Some(desktop) = desktop_dir {
        fs_args.push(desktop.to_string_lossy().to_string());
    }
    if let Some(docs) = documents_dir {
        fs_args.push(docs.to_string_lossy().to_string());
    }
    if fs_args.len() > 2 {
        servers.insert(
            "filesystem".to_string(),
            McpServerConfig {
                command: "npx".to_string(),
                args: fs_args,
                env: BTreeMap::new(),
                url: None,
                server_url: None,
            },
        );
    }
    McpConfig {
        mcp_servers: servers,
    }
}

fn default_web_config() -> McpConfig {
    let mut servers = BTreeMap::new();
    servers.insert(
        "fetch".to_string(),
        McpServerConfig {
            command: "uvx".to_string(),
            args: vec![
                "--python".to_string(),
                "3.12".to_string(),
                "mcp-server-fetch".to_string(),
            ],
            env: BTreeMap::new(),
            url: None,
            server_url: None,
        },
    );
    McpConfig {
        mcp_servers: servers,
    }
}

fn ensure_plugin_manifest(config_dir: &Path, profile: McpProfile) -> Result<(), String> {
    let pdir = profile_plugin_dir(config_dir, profile);
    fs::create_dir_all(&pdir)
        .map_err(|e| format!("Failed to create MCP plugin directory: {e}"))?;

    let manifest = pdir.join("plugin.json");
    if !manifest.is_file() {
        let name = profile_plugin_name(profile);
        let content = format!("{{\n  \"name\": \"{name}\",\n  \"version\": \"1.0.0\"\n}}\n");
        fs::write(&manifest, content)
            .map_err(|e| format!("Failed to write plugin.json: {e}"))?;
    }
    Ok(())
}

pub fn ensure_default_mcp_profiles(
    config_dir: &Path,
    desktop_dir: Option<&Path>,
    documents_dir: Option<&Path>,
) -> Result<(), String> {
    fs::create_dir_all(config_dir)
        .map_err(|e| format!("Failed to create Beck config directory: {e}"))?;
    fs::create_dir_all(empty_workspace_dir(config_dir))
        .map_err(|e| format!("Failed to create empty agy workspace: {e}"))?;

    // Remove legacy internal staged plugin dir (never touches user's old mcp.json on disk).
    let legacy_plugin = config_dir.join(".agents").join("plugins").join("beck-mcp");
    if legacy_plugin.is_dir() {
        let _ = fs::remove_dir_all(legacy_plugin);
    }

    let files_path = mcp_files_path(config_dir);
    if !files_path.is_file() {
        let cfg = default_files_config(desktop_dir, documents_dir);
        let serialized = serde_json::to_string_pretty(&cfg)
            .map_err(|e| format!("Failed to serialize default mcp-files.json: {e}"))?;
        fs::write(&files_path, format!("{serialized}\n"))
            .map_err(|e| format!("Failed to write default mcp-files.json: {e}"))?;
    }

    let web_path = mcp_web_path(config_dir);
    if !web_path.is_file() {
        let cfg = default_web_config();
        let serialized = serde_json::to_string_pretty(&cfg)
            .map_err(|e| format!("Failed to serialize default mcp-web.json: {e}"))?;
        fs::write(&web_path, format!("{serialized}\n"))
            .map_err(|e| format!("Failed to write default mcp-web.json: {e}"))?;
    }

    let _ = prepare_profile_workspace(config_dir, McpProfile::Files);
    let _ = prepare_profile_workspace(config_dir, McpProfile::Web);
    Ok(())
}

/// Prepares the isolated `agy` working directory for the selected `McpProfile`.
/// - `McpProfile::None`: returns an empty workspace with zero MCP configs.
/// - `McpProfile::Files` / `McpProfile::Web`: validates the corresponding JSON file and syncs it
///   into its isolated workspace plugin. On invalid/unreadable JSON, logs to stderr and falls back
///   to the empty (no-MCP) workspace without ever falling back to the other profile.
pub fn prepare_profile_workspace(config_dir: &Path, profile: McpProfile) -> Option<PathBuf> {
    let none_dir = empty_workspace_dir(config_dir);
    let _ = fs::create_dir_all(&none_dir);

    let (source_path, label) = match profile {
        McpProfile::Files => (mcp_files_path(config_dir), "mcp-files.json"),
        McpProfile::Web => (mcp_web_path(config_dir), "mcp-web.json"),
        McpProfile::None | McpProfile::BlockedCombo => return Some(none_dir),
    };

    let lock = MCP_CACHES.get_or_init(|| Mutex::new(McpProfileCaches::default()));
    let Ok(mut caches) = lock.lock() else {
        return Some(none_dir);
    };

    let state = match profile {
        McpProfile::Files => &mut caches.files,
        McpProfile::Web => &mut caches.web,
        _ => return Some(none_dir),
    };

    let current_mtime = fs::metadata(&source_path).and_then(|m| m.modified()).ok();
    let target_workspace = profile_workspace_dir(config_dir, profile);

    if state.mtime.is_some() && state.mtime == current_mtime {
        return Some(if state.valid {
            target_workspace
        } else {
            none_dir
        });
    }

    let plugin_mcp_file = profile_plugin_dir(config_dir, profile).join("mcp_config.json");
    let result = fs::read_to_string(&source_path)
        .map_err(|e| format!("Failed to read {label}: {e}"))
        .and_then(|content| {
            serde_json::from_str::<McpConfig>(&content)
                .map_err(|e| format!("Failed to parse {label}: {e}"))
        })
        .and_then(|cfg| {
            validate_profile_config(&cfg, profile)?;
            ensure_plugin_manifest(config_dir, profile)?;
            let serialized = serde_json::to_string_pretty(&cfg)
                .map_err(|e| format!("Failed to serialize plugin mcp_config.json: {e}"))?;
            fs::write(&plugin_mcp_file, format!("{serialized}\n"))
                .map_err(|e| format!("Failed to write plugin mcp_config.json: {e}"))?;
            Ok(())
        });

    state.mtime = current_mtime;
    match result {
        Ok(()) => {
            state.valid = true;
            Some(target_workspace)
        }
        Err(err) => {
            eprintln!("{label} validation/load error (running agy without MCP): {err}");
            state.valid = false;
            let _ = fs::remove_file(&plugin_mcp_file);
            Some(none_dir)
        }
    }
}
