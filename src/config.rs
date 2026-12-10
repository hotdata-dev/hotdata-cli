use crossterm::style::Stylize;
use directories::UserDirs;
use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::fs::File;
use std::ops::Deref;
use std::path::PathBuf;

/// Returns the config directory, defaulting to ~/.hotdata.
/// Override with HOTDATA_CONFIG_DIR env var (useful for testing).
pub fn config_dir() -> Result<PathBuf, String> {
    if let Ok(dir) = env::var("HOTDATA_CONFIG_DIR") {
        return Ok(PathBuf::from(dir));
    }
    let user_dirs = UserDirs::new().ok_or("could not determine home directory")?;
    Ok(user_dirs.home_dir().join(".hotdata"))
}

fn config_path() -> Result<PathBuf, String> {
    Ok(config_dir()?.join("config.yml"))
}

pub const DEFAULT_API_URL: &str = "https://api.hotdata.dev/v1";
pub const DEFAULT_APP_URL: &str = "https://app.hotdata.dev";

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct WorkspaceEntry {
    pub public_id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum ApiKeySource {
    #[default]
    Config,
    Env,
    Flag,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ApiUrl(pub(crate) Option<String>);

impl Deref for ApiUrl {
    type Target = str;

    fn deref(&self) -> &str {
        self.0.as_deref().unwrap_or(DEFAULT_API_URL)
    }
}

impl std::fmt::Display for ApiUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self)
    }
}

impl<'de> Deserialize<'de> for ApiUrl {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(ApiUrl(Option::deserialize(deserializer)?))
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ProfileConfig {
    // Transient only: populated from `--api-key` and `HOTDATA_API_KEY`,
    // never persisted to or read from YAML. Auth state on disk lives
    // entirely in session.json.
    #[serde(skip)]
    pub api_key: Option<String>,
    #[serde(skip)]
    pub api_url: ApiUrl,
    /// Browser-login (OAuth) base for the active host. `None` means the host
    /// has no web app: there is no `auth login`, and commands authenticate
    /// with an API key or not at all.
    #[serde(skip)]
    pub app_url: Option<String>,
    #[serde(skip)]
    pub api_key_source: ApiKeySource,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspaces: Vec<WorkspaceEntry>,
    /// Workspace this machine is working in (`workspaces use`). Local state,
    /// kept across logout so the next login picks up where you left off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_workspace: Option<WorkspaceEntry>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub current_databases: HashMap<String, String>,
}

/// Everything the CLI keeps on disk: config.yml (`profiles`) merged with
/// hosts.yml (`current_host`, `hosts`) by [`read_config`].
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct ConfigFile {
    #[serde(default)]
    pub profiles: HashMap<String, ProfileConfig>,
    /// The saved default host (`manage host use`). Absent means `prod`.
    /// Stored in hosts.yml, never config.yml (see [`HostsFile`]).
    #[serde(skip)]
    pub current_host: Option<String>,
    /// Hosts added with `manage host add`. `prod` is built in and never
    /// stored. Stored in hosts.yml, never config.yml.
    #[serde(skip)]
    pub hosts: BTreeMap<String, HostEntry>,
}

/// hosts.yml: the saved hosts and the default one.
///
/// Kept out of config.yml on purpose. CLIs from before hosts existed know only
/// `profiles`, and every config update they make rewrites config.yml from that
/// shape — so any other key in it would be silently dropped the next time an
/// older CLI (a second install, or a downgrade) ran `workspaces use`. They
/// never open hosts.yml. Per-host state stays in config.yml's `profiles`,
/// which older CLIs round-trip intact.
#[derive(Debug, Default, Deserialize, Serialize)]
struct HostsFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current_host: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    hosts: BTreeMap<String, HostEntry>,
}

/// A saved host as stored in hosts.yml.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct HostEntry {
    pub api_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_url: Option<String>,
}

/// The built-in hosted deployment. Always present, never removable.
pub const PROD_HOST: &str = "prod";

/// Profile key `prod` keeps its state under, so configs written before hosts
/// existed (and older CLIs reading this file) see no change.
const PROD_PROFILE_KEY: &str = "default";

/// A saved host, resolved: `prod` or an entry from `hosts`.
#[derive(Debug, Clone, PartialEq)]
pub struct Host {
    pub name: String,
    pub api_url: String,
    pub app_url: Option<String>,
}

impl Host {
    pub fn prod() -> Self {
        Host {
            name: PROD_HOST.to_string(),
            api_url: DEFAULT_API_URL.to_string(),
            app_url: Some(DEFAULT_APP_URL.to_string()),
        }
    }

    pub fn is_prod(&self) -> bool {
        self.name == PROD_HOST
    }

    /// Key of this host's entry in `profiles` (workspaces, current database).
    pub fn profile_key(&self) -> &str {
        profile_key(&self.name)
    }
}

fn profile_key(host: &str) -> &str {
    if host == PROD_HOST {
        PROD_PROFILE_KEY
    } else {
        host
    }
}

/// The host commands in this process talk to.
#[derive(Debug, Clone)]
pub struct ActiveHost {
    /// The saved host whose state (session, workspaces) is used.
    pub host: Host,
    /// Effective URLs: the host's, overridden by `HOTDATA_API_URL` /
    /// `HOTDATA_APP_URL` when set.
    pub api_url: String,
    pub app_url: Option<String>,
    /// True when either environment override is set.
    pub env_override: bool,
}

/// Normalize an API URL for storage and comparison: no trailing slash, and a
/// `/v1` suffix (added when missing).
pub fn normalize_api_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1")
    }
}

/// Every saved host, `prod` first, then the rest by name.
pub fn saved_hosts(config: &ConfigFile) -> Vec<Host> {
    let mut hosts = vec![Host::prod()];
    hosts.extend(config.hosts.iter().map(|(name, e)| Host {
        name: name.clone(),
        api_url: e.api_url.clone(),
        app_url: e.app_url.clone(),
    }));
    hosts
}

/// The saved default host. A `current_host` naming a host that no longer
/// exists falls back to `prod`.
pub fn default_host(config: &ConfigFile) -> Host {
    config
        .current_host
        .as_deref()
        .and_then(|name| saved_hosts(config).into_iter().find(|h| h.name == name))
        .unwrap_or_else(Host::prod)
}

fn env_non_empty(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Prefix of the name given to an `HOTDATA_API_URL` that matches no saved
/// host. Reserved: `manage host add` refuses names starting with it.
pub const UNSAVED_HOST_PREFIX: &str = "unsaved:";

/// A host's default name: the URL's host, plus its port when one is given
/// explicitly (`http://localhost:8000/v1` -> `localhost:8000`).
pub fn host_name_from_url(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    Some(match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

/// Resolve the active host from a parsed config plus the environment.
///
/// `HOTDATA_API_URL` takes precedence over the saved default. When it names a
/// saved host's API URL, that host is active (its session and workspaces are
/// used). When it matches no saved host, it is treated as a separate, unsaved
/// host (`unsaved:<host:port>`) with its own state — so a session issued by
/// one server is never sent to another. `HOTDATA_APP_URL` overrides the app
/// URL either way.
pub fn resolve_active_host(config: &ConfigFile) -> ActiveHost {
    let env_api = env_non_empty("HOTDATA_API_URL");
    let env_app = env_non_empty("HOTDATA_APP_URL");
    let host = match env_api.as_deref() {
        None => default_host(config),
        Some(url) => {
            let wanted = normalize_api_url(url);
            saved_hosts(config)
                .into_iter()
                .find(|h| normalize_api_url(&h.api_url) == wanted)
                .unwrap_or_else(|| Host {
                    name: format!(
                        "{UNSAVED_HOST_PREFIX}{}",
                        host_name_from_url(url).unwrap_or_else(|| "env".to_string())
                    ),
                    api_url: url.to_string(),
                    app_url: None,
                })
        }
    };
    ActiveHost {
        api_url: env_api.clone().unwrap_or_else(|| host.api_url.clone()),
        app_url: env_app.clone().or_else(|| host.app_url.clone()),
        env_override: env_api.is_some() || env_app.is_some(),
        host,
    }
}

/// Read and parse config.yml plus hosts.yml. A missing file reads as empty.
pub fn read_config() -> Result<ConfigFile, String> {
    let path = config_path()?;
    let mut config: ConfigFile = if path.exists() {
        let content =
            fs::read_to_string(&path).map_err(|e| format!("error reading config file: {e}"))?;
        serde_yaml::from_str(&content).map_err(|e| format!("error parsing config file: {e}"))?
    } else {
        ConfigFile::default()
    };
    let hosts = read_hosts_file()?;
    config.current_host = hosts.current_host;
    config.hosts = hosts.hosts;
    Ok(config)
}

fn hosts_path() -> Result<PathBuf, String> {
    Ok(config_dir()?.join("hosts.yml"))
}

fn read_hosts_file() -> Result<HostsFile, String> {
    let path = hosts_path()?;
    if !path.exists() {
        return Ok(HostsFile::default());
    }
    let content =
        fs::read_to_string(&path).map_err(|e| format!("error reading hosts file: {e}"))?;
    serde_yaml::from_str(&content).map_err(|e| format!("error parsing hosts file: {e}"))
}

/// Locked read-modify-write on hosts.yml, under the same lock as config.yml.
fn update_hosts(f: impl FnOnce(&mut HostsFile)) -> Result<(), String> {
    let _lock = lock_file("config.lock");
    let mut hosts = read_hosts_file()?;
    f(&mut hosts);
    let content =
        serde_yaml::to_string(&hosts).map_err(|e| format!("error serializing hosts: {e}"))?;
    // 0644 like config.yml: hosts.yml holds URLs, never credentials.
    crate::util::atomic_write(&hosts_path()?, content.as_bytes(), 0o644)
        .map_err(|e| format!("error writing hosts file: {e}"))
}

/// The active host, from config.yml and the environment. An unreadable config
/// resolves against an empty one (`prod`); `load` reports the parse error.
pub fn active_host() -> ActiveHost {
    resolve_active_host(&read_config().unwrap_or_default())
}

/// Profile key of the active host — the key every per-host config helper
/// (`save_workspaces`, `load_current_database`, ...) takes.
pub fn active_profile_key() -> String {
    active_host().host.profile_key().to_string()
}

/// Session file for `host`: `prod` keeps the original `session.json`; other
/// hosts get `sessions/<name>.json`.
pub fn session_path_for(host: &str) -> Result<PathBuf, String> {
    let dir = config_dir()?;
    Ok(if host == PROD_HOST {
        dir.join("session.json")
    } else {
        dir.join("sessions").join(format!("{host}.json"))
    })
}

/// Host names become file names (`sessions/<name>.json`), so keep them to a
/// safe set.
pub fn validate_host_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("host name cannot be empty".into());
    }
    if name == PROD_HOST || name == PROD_PROFILE_KEY || name.starts_with(UNSAVED_HOST_PREFIX) {
        return Err(format!("'{name}' is a reserved host name"));
    }
    if name.starts_with('.')
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
    {
        return Err(format!(
            "invalid host name '{name}': use letters, digits, '.', '_', ':' and '-'"
        ));
    }
    Ok(())
}

/// "unknown host" error that lists what is saved.
fn unknown_host_message(name: &str, hosts: &BTreeMap<String, HostEntry>) -> String {
    let names: Vec<&str> = std::iter::once(PROD_HOST)
        .chain(hosts.keys().map(String::as_str))
        .collect();
    format!("unknown host '{name}'. Saved hosts: {}", names.join(", "))
}

/// Save a new host. Errors when the name is taken.
pub fn add_host(name: &str, entry: HostEntry) -> Result<(), String> {
    validate_host_name(name)?;
    let mut result = Ok(());
    update_hosts(|file| {
        if file.hosts.contains_key(name) {
            result = Err(format!(
                "host '{name}' already exists (remove it first, or pass --name)"
            ));
            return;
        }
        file.hosts.insert(name.to_string(), entry);
    })?;
    result
}

/// Make `name` the saved default host. Errors when it isn't saved.
pub fn set_default_host(name: &str) -> Result<(), String> {
    let mut result = Ok(());
    update_hosts(|file| {
        if name == PROD_HOST {
            file.current_host = None;
        } else if file.hosts.contains_key(name) {
            file.current_host = Some(name.to_string());
        } else {
            result = Err(unknown_host_message(name, &file.hosts));
        }
    })?;
    result
}

/// Remove a saved host and its state (workspaces, current database, session).
/// Returns true when it was the default, which reverts to `prod`.
pub fn remove_host(name: &str) -> Result<bool, String> {
    if name == PROD_HOST {
        return Err("the 'prod' host is built in and cannot be removed".into());
    }
    let mut result = Ok(false);
    update_hosts(|file| {
        if file.hosts.remove(name).is_none() {
            result = Err(unknown_host_message(name, &file.hosts));
            return;
        }
        let was_default = file.current_host.as_deref() == Some(name);
        if was_default {
            file.current_host = None;
        }
        result = Ok(was_default);
    })?;
    if result.is_ok() {
        update_config(false, |config_file| {
            config_file.profiles.remove(profile_key(name));
        })?;
        let _ = fs::remove_file(session_path_for(name)?);
    }
    result
}

fn write_config(config_path: &std::path::Path, content: &str) -> Result<(), String> {
    // Atomic replace so concurrent readers never observe a truncated or
    // half-written file (a plain fs::write truncates first, and parallel
    // invocations were hitting "error parsing config file"). 0644 keeps the
    // pre-atomic-write mode: config.yml holds no credentials.
    crate::util::atomic_write(config_path, content.as_bytes(), 0o644)
        .map_err(|e| format!("error writing config file: {e}"))
}

/// Exclusive advisory lock on `<config_dir>/<name>`, blocking until granted;
/// released on drop. Serializes read-modify-write cycles on shared on-disk
/// state (config.yml updates, session refresh) across concurrent `hotdata`
/// processes. Best-effort by design: callers proceed unlocked when no lock
/// can be taken — silently where flock simply isn't supported (some network
/// mounts), with a warning for unexpected failures so broken locking doesn't
/// masquerade as working.
pub(crate) fn lock_file(name: &str) -> Option<Flock<File>> {
    fn warn(name: &str, stage: &str, detail: impl std::fmt::Display) {
        eprintln!(
            "{}",
            format!(
                "warning: could not acquire {name} ({stage}: {detail}); proceeding without the lock"
            )
            .yellow()
        );
    }

    let dir = match config_dir() {
        Ok(dir) => dir,
        Err(e) => {
            warn(name, "config dir", e);
            return None;
        }
    };
    if let Err(e) = fs::create_dir_all(&dir) {
        warn(name, "mkdir", e);
        return None;
    }
    let f = match fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join(name))
    {
        Ok(f) => f,
        Err(e) => {
            warn(name, "open", e);
            return None;
        }
    };
    match Flock::lock(f, FlockArg::LockExclusive) {
        Ok(lock) => Some(lock),
        // No flock support on this filesystem — degrade silently to the
        // pre-lock behavior.
        Err((_, Errno::ENOTSUP | Errno::ENOLCK)) => None,
        Err((_, e)) => {
            warn(name, "flock", e);
            None
        }
    }
}

/// Locked read-modify-write on config.yml: takes the config lock, parses the
/// current file, applies `f`, and writes the result back atomically. Every
/// config mutation must go through here so none can skip the lock. When the
/// file doesn't exist yet, `create` picks between starting from an empty
/// config (true) and a no-op (false).
fn update_config(create: bool, f: impl FnOnce(&mut ConfigFile)) -> Result<(), String> {
    let config_path = config_path()?;
    let _lock = lock_file("config.lock");

    let mut config_file: ConfigFile = if config_path.exists() {
        let content = fs::read_to_string(&config_path)
            .map_err(|e| format!("error reading config file: {e}"))?;
        serde_yaml::from_str(&content).map_err(|e| format!("error parsing config file: {e}"))?
    } else if create {
        ConfigFile::default()
    } else {
        return Ok(());
    };

    f(&mut config_file);

    let content = serde_yaml::to_string(&config_file)
        .map_err(|e| format!("error serializing config: {e}"))?;
    write_config(&config_path, &content)
}

/// Wipe the workspace cache for a profile. Paired with
/// `jwt::clear_session()` in `commands::auth::logout`. Leaves
/// `current_workspace` and `current_databases` alone so the next login
/// resumes in the same workspace and database.
pub fn clear_workspaces(profile: &str) -> Result<(), String> {
    update_config(false, |config_file| {
        if let Some(entry) = config_file.profiles.get_mut(profile) {
            // Legacy config: the choice lives in `workspaces[0]`. Keep it
            // before the list is wiped.
            if entry.current_workspace.is_none() {
                entry.current_workspace = entry.workspaces.first().cloned();
            }
            entry.workspaces.clear();
        }
    })
}

/// Replace the cached workspace list (what the account can access). If there
/// is no current workspace yet, or it's no longer accessible, the first one
/// becomes current. Returns the current workspace after the update.
pub fn save_workspaces(
    profile: &str,
    workspaces: Vec<WorkspaceEntry>,
) -> Result<Option<WorkspaceEntry>, String> {
    let mut current = None;
    update_config(true, |config_file| {
        let entry = config_file.profiles.entry(profile.to_string()).or_default();
        // `current_workspace_id` also covers legacy configs (`workspaces[0]`).
        let kept = entry
            .current_workspace_id()
            .and_then(|id| workspaces.iter().find(|w| w.public_id == id).cloned());
        if let Some(w) = kept.or_else(|| workspaces.first().cloned()) {
            entry.current_workspace = Some(w);
        }
        entry.workspaces = workspaces;
        current = entry.current_workspace.clone();
    })?;
    Ok(current)
}

pub fn save_current_workspace(profile: &str, workspace: WorkspaceEntry) -> Result<(), String> {
    update_config(true, move |config_file| {
        config_file
            .profiles
            .entry(profile.to_string())
            .or_default()
            .current_workspace = Some(workspace);
    })
}

impl ProfileConfig {
    /// The saved current workspace id. Configs written before
    /// `current_workspace` existed fall back to the first cached workspace.
    pub fn current_workspace_id(&self) -> Option<String> {
        self.current_workspace
            .as_ref()
            .or(self.workspaces.first())
            .map(|w| w.public_id.clone())
    }
}

pub fn save_current_database(
    profile: &str,
    workspace_id: &str,
    database_id: &str,
) -> Result<(), String> {
    update_config(true, |config_file| {
        config_file
            .profiles
            .entry(profile.to_string())
            .or_default()
            .current_databases
            .insert(workspace_id.to_string(), database_id.to_string());
    })
}

pub fn load_current_database(profile: &str, workspace_id: &str) -> Option<String> {
    let config_path = config_path().ok()?;
    if !config_path.exists() {
        return None;
    }
    let content = fs::read_to_string(&config_path).ok()?;
    let config_file: ConfigFile = serde_yaml::from_str(&content).ok()?;
    config_file
        .profiles
        .get(profile)?
        .current_databases
        .get(workspace_id)
        .cloned()
}

pub fn clear_current_database(profile: &str, workspace_id: &str) -> Result<(), String> {
    update_config(false, |config_file| {
        if let Some(entry) = config_file.profiles.get_mut(profile) {
            entry.current_databases.remove(workspace_id);
        }
    })
}

/// Global API key override set via --api-key flag.
/// Call `set_api_key_flag` once at startup; `load` picks it up automatically.
static API_KEY_FLAG: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub fn set_api_key_flag(key: String) {
    let _ = API_KEY_FLAG.set(key);
}

/// Load the active host's profile: its saved state plus the transient
/// credential and URL fields resolved from flags and the environment.
pub fn load() -> Result<ProfileConfig, String> {
    let config_file = read_config().unwrap_or_else(|_| {
        eprintln!("{}", "error parsing config file.".red());
        eprintln!("Run 'hotdata auth login' to generate a new config file.");
        std::process::exit(1);
    });
    let active = resolve_active_host(&config_file);

    let mut profile_config = config_file
        .profiles
        .get(active.host.profile_key())
        .cloned()
        .unwrap_or_default();

    // Priority: config (lowest) < env var < --api-key flag (highest)
    if let Ok(val) = env::var("HOTDATA_API_KEY") {
        profile_config.api_key = Some(val);
        profile_config.api_key_source = ApiKeySource::Env;
    }

    if let Some(val) = API_KEY_FLAG.get() {
        profile_config.api_key = Some(val.clone());
        profile_config.api_key_source = ApiKeySource::Flag;
    }

    profile_config.api_url = ApiUrl(Some(active.api_url));
    profile_config.app_url = active.app_url;

    Ok(profile_config)
}

/// Test utilities shared across modules.
#[cfg(test)]
pub mod test_helpers {
    use std::sync::Mutex;

    // Serialize all tests that modify HOTDATA_CONFIG_DIR env var.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Set HOTDATA_CONFIG_DIR to a temp dir and return it with a lock guard.
    /// Hold the guard for the duration of the test.
    pub fn with_temp_config_dir() -> (tempfile::TempDir, std::sync::MutexGuard<'static, ()>) {
        let guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        // SAFETY: tests are serialized via ENV_LOCK mutex, so no concurrent env mutation.
        unsafe {
            std::env::set_var("HOTDATA_CONFIG_DIR", tmp.path());
            std::env::remove_var("HOTDATA_API_KEY");
            // Host resolution reads these; an ambient value would change
            // which host (and session file) a test sees.
            std::env::remove_var("HOTDATA_API_URL");
            std::env::remove_var("HOTDATA_APP_URL");
            // Pins the workspace ahead of the profile; tests set it explicitly.
            std::env::remove_var("HOTDATA_WORKSPACE");
        }
        (tmp, guard)
    }
}

#[cfg(test)]
mod tests {
    use super::test_helpers::with_temp_config_dir;
    use super::*;

    fn ws(id: &str, name: &str) -> WorkspaceEntry {
        WorkspaceEntry {
            public_id: id.into(),
            name: name.into(),
        }
    }

    #[test]
    fn save_workspaces_creates_config_dir() {
        let (_tmp, _guard) = with_temp_config_dir();

        let path = config_path().unwrap();
        assert!(!path.exists());

        save_workspaces("default", vec![ws("ws-1", "WS")]).unwrap();
        assert!(path.exists());
    }

    #[test]
    fn clear_workspaces_empties_the_list() {
        let (_tmp, _guard) = with_temp_config_dir();
        save_workspaces("default", vec![ws("ws-1", "Test WS")]).unwrap();

        clear_workspaces("default").unwrap();

        let profile = load().unwrap();
        assert!(profile.workspaces.is_empty());
    }

    #[test]
    fn clear_workspaces_noop_when_no_config() {
        let (_tmp, _guard) = with_temp_config_dir();
        assert!(clear_workspaces("default").is_ok());
    }

    #[test]
    fn save_and_load_workspaces() {
        let (_tmp, _guard) = with_temp_config_dir();
        save_workspaces("default", vec![ws("ws-1", "First"), ws("ws-2", "Second")]).unwrap();

        let profile = load().unwrap();
        assert_eq!(profile.workspaces.len(), 2);
        assert_eq!(profile.workspaces[0].public_id, "ws-1");
        assert_eq!(profile.workspaces[1].name, "Second");
    }

    #[test]
    fn save_current_workspace_does_not_reorder_cache() {
        let (_tmp, _guard) = with_temp_config_dir();
        save_workspaces("default", vec![ws("ws-1", "First"), ws("ws-2", "Second")]).unwrap();

        save_current_workspace("default", ws("ws-2", "Second")).unwrap();

        let profile = load().unwrap();
        assert_eq!(profile.current_workspace_id().as_deref(), Some("ws-2"));
        assert_eq!(profile.workspaces[0].public_id, "ws-1");
    }

    #[test]
    fn first_login_makes_first_workspace_current() {
        let (_tmp, _guard) = with_temp_config_dir();
        let current =
            save_workspaces("default", vec![ws("ws-1", "First"), ws("ws-2", "Second")]).unwrap();
        assert_eq!(current, Some(ws("ws-1", "First")));
    }

    #[test]
    fn current_workspace_and_database_survive_logout_and_login() {
        let (_tmp, _guard) = with_temp_config_dir();
        save_workspaces("default", vec![ws("ws-1", "First"), ws("ws-2", "Second")]).unwrap();
        save_current_workspace("default", ws("ws-2", "Second")).unwrap();
        save_current_database("default", "ws-2", "db-9").unwrap();

        // logout, then login re-fetches workspaces
        clear_workspaces("default").unwrap();
        let current =
            save_workspaces("default", vec![ws("ws-1", "First"), ws("ws-2", "Second")]).unwrap();

        assert_eq!(current.map(|w| w.public_id).as_deref(), Some("ws-2"));
        assert_eq!(
            load_current_database("default", "ws-2").as_deref(),
            Some("db-9")
        );
    }

    #[test]
    fn inaccessible_current_workspace_is_replaced_on_login() {
        let (_tmp, _guard) = with_temp_config_dir();
        save_current_workspace("default", ws("ws-old", "Old")).unwrap();
        let current =
            save_workspaces("default", vec![ws("ws-1", "First"), ws("ws-2", "Second")]).unwrap();
        assert_eq!(current.map(|w| w.public_id).as_deref(), Some("ws-1"));
    }

    /// Write a pre-`current_workspace` config: the choice is `workspaces[0]`.
    fn write_legacy_config() {
        let legacy = "profiles:\n  default:\n    workspaces:\n    - public_id: ws-2\n      name: Second\n    - public_id: ws-1\n      name: First\n";
        fs::create_dir_all(config_dir().unwrap()).unwrap();
        fs::write(config_path().unwrap(), legacy).unwrap();
    }

    #[test]
    fn legacy_choice_survives_first_login() {
        let (_tmp, _guard) = with_temp_config_dir();
        write_legacy_config();
        let current =
            save_workspaces("default", vec![ws("ws-1", "First"), ws("ws-2", "Second")]).unwrap();
        assert_eq!(current.map(|w| w.public_id).as_deref(), Some("ws-2"));
    }

    #[test]
    fn legacy_choice_survives_logout_and_login() {
        let (_tmp, _guard) = with_temp_config_dir();
        write_legacy_config();
        clear_workspaces("default").unwrap();
        let current =
            save_workspaces("default", vec![ws("ws-1", "First"), ws("ws-2", "Second")]).unwrap();
        assert_eq!(current.map(|w| w.public_id).as_deref(), Some("ws-2"));
    }

    #[test]
    fn legacy_config_without_current_workspace_uses_first_cached() {
        let profile = ProfileConfig {
            workspaces: vec![ws("ws-1", "First"), ws("ws-2", "Second")],
            ..Default::default()
        };
        assert_eq!(profile.current_workspace_id().as_deref(), Some("ws-1"));
    }

    fn add_local_host(app_url: Option<&str>) {
        add_host(
            "localhost:8000",
            HostEntry {
                api_url: "http://localhost:8000/v1".into(),
                app_url: app_url.map(String::from),
            },
        )
        .unwrap();
    }

    /// Set (Some) or clear (None) an env var. Callers hold the
    /// `with_temp_config_dir` guard, which serializes env mutation.
    fn set_env(name: &str, value: Option<&str>) {
        // SAFETY: serialized via with_temp_config_dir's ENV_LOCK guard.
        unsafe {
            match value {
                Some(v) => std::env::set_var(name, v),
                None => std::env::remove_var(name),
            }
        }
    }

    #[test]
    fn a_fresh_config_targets_prod() {
        let (_tmp, _guard) = with_temp_config_dir();
        let active = active_host();
        assert_eq!(active.host, Host::prod());
        assert_eq!(active.api_url, DEFAULT_API_URL);
        assert_eq!(active.app_url.as_deref(), Some(DEFAULT_APP_URL));
        assert!(!active.env_override);

        let profile = load().unwrap();
        assert_eq!(&*profile.api_url, DEFAULT_API_URL);
        assert_eq!(profile.app_url.as_deref(), Some(DEFAULT_APP_URL));
    }

    #[test]
    fn existing_config_and_session_belong_to_prod() {
        // Pre-hosts users: state in `profiles.default` and `session.json` is
        // prod's, with no rewrite of either file.
        let (_tmp, _guard) = with_temp_config_dir();
        write_legacy_config();
        assert_eq!(active_profile_key(), "default");
        assert_eq!(
            load().unwrap().current_workspace_id().as_deref(),
            Some("ws-2")
        );
        assert_eq!(
            session_path_for(PROD_HOST).unwrap(),
            config_dir().unwrap().join("session.json")
        );
    }

    #[test]
    fn switching_hosts_switches_urls_and_state() {
        let (_tmp, _guard) = with_temp_config_dir();
        save_workspaces(&active_profile_key(), vec![ws("ws-prod", "Prod")]).unwrap();
        add_local_host(None);

        // `add` doesn't switch.
        assert!(active_host().host.is_prod());

        set_default_host("localhost:8000").unwrap();
        let active = active_host();
        assert_eq!(active.host.name, "localhost:8000");
        assert_eq!(active.api_url, "http://localhost:8000/v1");
        assert_eq!(active.app_url, None);
        let profile = load().unwrap();
        assert_eq!(profile.app_url, None);
        assert!(profile.workspaces.is_empty(), "prod's workspaces leaked");

        save_workspaces(&active_profile_key(), vec![ws("ws-local", "Local")]).unwrap();
        set_default_host(PROD_HOST).unwrap();
        assert_eq!(load().unwrap().workspaces[0].public_id, "ws-prod");
        set_default_host("localhost:8000").unwrap();
        assert_eq!(load().unwrap().workspaces[0].public_id, "ws-local");
    }

    #[test]
    fn each_host_has_its_own_session_file() {
        let (_tmp, _guard) = with_temp_config_dir();
        let dir = config_dir().unwrap();
        assert_eq!(
            session_path_for("localhost:8000").unwrap(),
            dir.join("sessions").join("localhost:8000.json")
        );
        assert_ne!(
            session_path_for("localhost:8000").unwrap(),
            session_path_for(PROD_HOST).unwrap()
        );
    }

    #[test]
    fn use_unknown_host_lists_saved_hosts() {
        let (_tmp, _guard) = with_temp_config_dir();
        add_local_host(None);
        let err = set_default_host("nope").unwrap_err();
        assert!(err.contains("unknown host 'nope'"), "got: {err}");
        assert!(err.contains("prod, localhost:8000"), "got: {err}");
    }

    #[test]
    fn add_refuses_a_duplicate_name() {
        let (_tmp, _guard) = with_temp_config_dir();
        add_local_host(None);
        let err = add_host(
            "localhost:8000",
            HostEntry {
                api_url: "http://other/v1".into(),
                app_url: None,
            },
        )
        .unwrap_err();
        assert!(err.contains("already exists"), "got: {err}");
    }

    #[test]
    fn prod_cannot_be_removed() {
        let (_tmp, _guard) = with_temp_config_dir();
        assert!(remove_host(PROD_HOST).is_err());
    }

    #[test]
    fn removing_the_default_host_reverts_to_prod_and_deletes_its_state() {
        let (_tmp, _guard) = with_temp_config_dir();
        add_local_host(None);
        set_default_host("localhost:8000").unwrap();
        save_workspaces(&active_profile_key(), vec![ws("ws-local", "Local")]).unwrap();
        let session = session_path_for("localhost:8000").unwrap();
        fs::create_dir_all(session.parent().unwrap()).unwrap();
        fs::write(&session, "{}").unwrap();

        assert!(remove_host("localhost:8000").unwrap());

        assert!(active_host().host.is_prod());
        assert!(!session.exists(), "session not deleted");
        let config = read_config().unwrap();
        assert!(config.hosts.is_empty());
        assert!(!config.profiles.contains_key("localhost:8000"));
    }

    #[test]
    fn removing_a_non_default_host_keeps_the_default() {
        let (_tmp, _guard) = with_temp_config_dir();
        add_local_host(None);
        assert!(!remove_host("localhost:8000").unwrap());
        assert!(remove_host("localhost:8000").is_err(), "second remove");
    }

    #[test]
    fn env_api_url_matching_a_saved_host_uses_that_host() {
        let (_tmp, _guard) = with_temp_config_dir();
        add_local_host(Some("http://localhost:3000"));
        // Trailing `/v1` and slash differences still match.
        set_env("HOTDATA_API_URL", Some("http://localhost:8000/"));
        let active = active_host();
        set_env("HOTDATA_API_URL", None);

        assert_eq!(active.host.name, "localhost:8000");
        assert_eq!(active.api_url, "http://localhost:8000/");
        assert_eq!(active.app_url.as_deref(), Some("http://localhost:3000"));
        assert!(active.env_override);
    }

    #[test]
    fn env_api_url_matching_no_saved_host_never_reuses_the_default_login() {
        // A session issued by the saved default host (prod here) must not be
        // sent to a server the user never saved.
        let (_tmp, _guard) = with_temp_config_dir();
        set_env("HOTDATA_API_URL", Some("https://staging.example.com"));
        let active = active_host();
        set_env("HOTDATA_API_URL", None);

        assert_eq!(active.host.name, "unsaved:staging.example.com");
        assert_eq!(active.app_url, None, "prod's app URL must not carry over");
        assert_ne!(
            session_path_for(&active.host.name).unwrap(),
            session_path_for(PROD_HOST).unwrap()
        );
        assert_ne!(active.host.profile_key(), "default");
    }

    #[test]
    fn env_app_url_overrides_the_saved_one() {
        let (_tmp, _guard) = with_temp_config_dir();
        set_env("HOTDATA_APP_URL", Some("http://localhost:3000"));
        let active = active_host();
        set_env("HOTDATA_APP_URL", None);
        assert!(active.host.is_prod());
        assert_eq!(active.app_url.as_deref(), Some("http://localhost:3000"));
        assert!(active.env_override);
    }

    #[test]
    fn env_api_url_for_prod_keeps_prod_state() {
        // The integration harness points HOTDATA_API_URL at prod without /v1.
        let (_tmp, _guard) = with_temp_config_dir();
        set_env("HOTDATA_API_URL", Some("https://api.hotdata.dev"));
        let active = active_host();
        set_env("HOTDATA_API_URL", None);
        assert!(active.host.is_prod());
    }

    #[test]
    fn saved_hosts_survive_an_older_cli_rewriting_config_yml() {
        // CLIs from before hosts existed know only `profiles`. Their config
        // updates (`workspaces use`, `databases use`) deserialize config.yml
        // into that shape and write it back, dropping every other key — so
        // nothing about hosts may live there.
        #[derive(Deserialize, Serialize)]
        struct OldConfigFile {
            profiles: HashMap<String, serde_yaml::Value>,
        }
        let (_tmp, _guard) = with_temp_config_dir();
        add_local_host(None);
        set_default_host("localhost:8000").unwrap();
        save_workspaces(&active_profile_key(), vec![ws("ws-local", "Local")]).unwrap();

        let path = config_path().unwrap();
        let old: OldConfigFile = serde_yaml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        fs::write(&path, serde_yaml::to_string(&old).unwrap()).unwrap();

        let active = active_host();
        assert_eq!(active.host.name, "localhost:8000", "default host lost");
        assert_eq!(active.api_url, "http://localhost:8000/v1");
        assert_eq!(load().unwrap().workspaces[0].public_id, "ws-local");
    }

    #[test]
    fn a_stale_current_host_falls_back_to_prod() {
        let (_tmp, _guard) = with_temp_config_dir();
        fs::create_dir_all(config_dir().unwrap()).unwrap();
        fs::write(hosts_path().unwrap(), "current_host: gone\n").unwrap();
        assert!(active_host().host.is_prod());
    }

    #[test]
    fn host_names_are_file_safe() {
        assert!(validate_host_name("localhost:8000").is_ok());
        assert!(validate_host_name("staging.example.com").is_ok());
        for bad in ["", "prod", "default", "unsaved:x", ".hidden", "a/b", "a b"] {
            assert!(validate_host_name(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn normalize_api_url_appends_v1_once() {
        assert_eq!(normalize_api_url("http://h:1"), "http://h:1/v1");
        assert_eq!(normalize_api_url("http://h:1/"), "http://h:1/v1");
        assert_eq!(normalize_api_url("http://h:1/v1/"), "http://h:1/v1");
    }

    #[test]
    fn host_name_from_url_keeps_only_an_explicit_port() {
        assert_eq!(
            host_name_from_url("http://localhost:8000/v1").as_deref(),
            Some("localhost:8000")
        );
        assert_eq!(
            host_name_from_url("https://api.example.com").as_deref(),
            Some("api.example.com")
        );
    }

    #[test]
    fn load_no_config_file_returns_default() {
        let (_tmp, _guard) = with_temp_config_dir();

        let profile = load().unwrap();
        assert_eq!(profile.api_key, None);
    }

    #[test]
    fn lock_file_degrades_to_none_when_config_dir_unavailable() {
        // Locking is best-effort: when the config dir can't even be
        // created (here: the path is a regular file), lock_file must
        // degrade to None — warn and proceed unlocked — not error or hang.
        let (tmp, _guard) = with_temp_config_dir();
        let not_a_dir = tmp.path().join("not-a-dir");
        fs::write(&not_a_dir, "x").unwrap();
        // SAFETY: serialized via with_temp_config_dir's ENV_LOCK guard.
        unsafe {
            std::env::set_var("HOTDATA_CONFIG_DIR", &not_a_dir);
        }
        let lock = lock_file("config.lock");
        unsafe {
            std::env::set_var("HOTDATA_CONFIG_DIR", tmp.path());
        }
        assert!(lock.is_none());
    }

    #[test]
    fn config_file_stays_world_readable() {
        // The atomic-write path must not silently flip config.yml from the
        // fs::write-era 0644 to tempfile's 0600 — it holds no credentials
        // and other tooling may read it.
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, _guard) = with_temp_config_dir();
        save_workspaces("default", vec![ws("ws-1", "WS")]).unwrap();

        let mode = fs::metadata(config_path().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o644);
    }

    #[test]
    fn concurrent_saves_keep_all_entries_and_parse_cleanly() {
        // Regression: parallel `hotdata` invocations doing read-modify-write
        // on config.yml used to tear the file (readers hit "error parsing
        // config file") and drop each other's entries. The config lock +
        // atomic rename must keep every writer's entry.
        let (_tmp, _guard) = with_temp_config_dir();
        let threads: Vec<_> = (0..8)
            .map(|i| {
                std::thread::spawn(move || {
                    save_current_database("default", &format!("ws-{i}"), &format!("db-{i}"))
                        .unwrap()
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }

        let profile = load().unwrap();
        for i in 0..8 {
            assert_eq!(
                profile.current_databases.get(&format!("ws-{i}")),
                Some(&format!("db-{i}")),
                "entry ws-{i} lost by a concurrent writer"
            );
        }
    }

    #[test]
    fn legacy_api_key_in_yaml_is_ignored_on_load() {
        // Older configs (pre-jwt-branch) had `api_key: hd_xxx` written
        // to disk. After the migration, the api_key field is purely
        // transient — `#[serde(skip)]` must drop any value present in
        // YAML on load. This pins down the migration behavior so a
        // stale entry can't silently reappear in profile.api_key.
        let (_tmp, _guard) = with_temp_config_dir();
        let path = config_path().unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "profiles:\n  default:\n    api_key: legacy-hd-token\n",
        )
        .unwrap();

        let profile = load().unwrap();
        assert_eq!(profile.api_key, None);
    }

    #[test]
    fn save_does_not_persist_transient_api_key() {
        // Even if api_key was set in-memory (e.g. via env var), saving
        // workspaces must NOT round-trip api_key into YAML.
        let (_tmp, _guard) = with_temp_config_dir();
        save_workspaces("default", vec![ws("ws-1", "WS")]).unwrap();

        let yaml = fs::read_to_string(config_path().unwrap()).unwrap();
        assert!(
            !yaml.contains("api_key"),
            "api_key must not appear in YAML, got:\n{yaml}"
        );
    }
}
