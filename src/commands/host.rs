//! `hotdata manage host` — save and switch between Hotdata hosts.
//!
//! Hosts live in config.yml (see [`crate::config::Host`]); each keeps its own
//! login session and workspace state. `prod` is built in.

use crate::config::{self, ActiveHost, Host, HostEntry};
use crossterm::style::Stylize;
use serde::Serialize;

/// Subcommands for `hotdata manage host`.
#[derive(clap::Subcommand)]
pub enum HostCommands {
    /// Switch the saved default host (opens a picker when no name is given)
    Use {
        /// Host to switch to (from `hotdata manage host list`)
        name: Option<String>,
    },

    /// List saved hosts, marking the current one
    List {
        /// Output format
        #[arg(long = "output", short = 'o', default_value = "table", value_parser = ["table", "json", "yaml"])]
        output: String,
    },

    /// Save a host. Does not switch to it; run `manage host use <name>` for that
    Add {
        /// API URL including the scheme, e.g. http://localhost:8000 (a trailing /v1 is optional)
        url: String,

        /// Web app URL for browser login (`hotdata auth login`). Without it the
        /// host has no login, and commands authenticate with --api-key /
        /// HOTDATA_API_KEY
        #[arg(long)]
        app_url: Option<String>,

        /// Name for the host (defaults to the URL's host and port, e.g. localhost:8000)
        #[arg(long)]
        name: Option<String>,
    },

    /// Remove a saved host and its login session
    Remove {
        /// Host to remove
        name: String,
    },
}

pub fn dispatch(command: Option<HostCommands>) {
    match command {
        None | Some(HostCommands::Use { name: None }) => pick(),
        Some(HostCommands::Use { name: Some(name) }) => use_host(&name),
        Some(HostCommands::List { output }) => list(&output),
        Some(HostCommands::Add { url, app_url, name }) => {
            add(&url, app_url.as_deref(), name.as_deref())
        }
        Some(HostCommands::Remove { name }) => remove(&name),
    }
}

fn fail(msg: impl std::fmt::Display) -> ! {
    eprintln!("{}", format!("error: {msg}").red());
    std::process::exit(1);
}

fn read_config_or_exit() -> config::ConfigFile {
    config::read_config().unwrap_or_else(|e| fail(e))
}

/// Check a user-supplied URL has an http(s) scheme. The CLI never guesses one.
fn require_scheme(url: &str, what: &str) -> Result<reqwest::Url, String> {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        if trimmed.contains("://") {
            return Err(format!("{what} '{trimmed}' must use http:// or https://"));
        }
        return Err(format!(
            "{what} '{trimmed}' has no scheme. Use http://{trimmed} or https://{trimmed}"
        ));
    }
    let parsed =
        reqwest::Url::parse(trimmed).map_err(|e| format!("invalid {what} '{trimmed}': {e}"))?;
    if parsed.host_str().is_none() {
        return Err(format!("invalid {what} '{trimmed}': no host"));
    }
    Ok(parsed)
}

/// Validate `manage host add` input and build the host to save.
fn parse_add(
    url: &str,
    app_url: Option<&str>,
    name: Option<&str>,
) -> Result<(String, HostEntry), String> {
    require_scheme(url, "URL")?;
    let api_url = config::normalize_api_url(url);
    let app_url = match app_url {
        Some(app) => {
            require_scheme(app, "app URL")?;
            Some(app.trim().trim_end_matches('/').to_string())
        }
        None => None,
    };
    let name = match name {
        Some(n) => n.trim().to_string(),
        None => config::host_name_from_url(url.trim())
            .ok_or_else(|| format!("could not derive a name from '{url}'; pass --name"))?,
    };
    config::validate_host_name(&name)?;
    Ok((name, HostEntry { api_url, app_url }))
}

fn add(url: &str, app_url: Option<&str>, name: Option<&str>) {
    let (name, entry) = parse_add(url, app_url, name).unwrap_or_else(|e| fail(e));
    let login = entry.app_url.is_some();
    let api_url = entry.api_url.clone();
    config::add_host(&name, entry).unwrap_or_else(|e| fail(e));
    println!("{}", format!("Added host {name} ({api_url}).").green());
    if !login {
        println!(
            "{}",
            "No --app-url: this host has no browser login; commands use --api-key / HOTDATA_API_KEY."
                .dark_grey()
        );
    }
    println!(
        "{}",
        format!("Switch to it with 'hotdata manage host use {name}'.").dark_grey()
    );
}

fn use_host(name: &str) {
    config::set_default_host(name).unwrap_or_else(|e| fail(e));
    let config_file = read_config_or_exit();
    let host = config::default_host(&config_file);
    println!(
        "{}",
        format!("Switched to host {} ({}).", host.name, host.api_url).green()
    );
    note_env_override(&config::resolve_active_host(&config_file));
}

fn remove(name: &str) {
    let was_default = config::remove_host(name).unwrap_or_else(|e| fail(e));
    println!("{}", format!("Removed host {name}.").green());
    if was_default {
        println!(
            "{}",
            format!("Default host is now {}.", config::PROD_HOST).dark_grey()
        );
    }
}

/// Tell the user when `HOTDATA_API_URL` / `HOTDATA_APP_URL` override the saved
/// host in this shell.
fn note_env_override(active: &ActiveHost) {
    if active.env_override {
        eprintln!(
            "{}",
            format!(
                "note: HOTDATA_API_URL / HOTDATA_APP_URL are set and take precedence over the saved host in this shell (now using {}, {}).",
                active.host.name, active.api_url
            )
            .yellow()
        );
    }
}

/// Print the current saved host and its URLs.
fn print_current(host: &Host) {
    println!("Current host: {}", host.name.as_str().cyan());
    println!("API URL:      {}", host.api_url);
    println!(
        "App URL:      {}",
        host.app_url.as_deref().unwrap_or("None (no browser login)")
    );
}

/// What `manage host` / `manage host use` with no name does, by situation.
#[derive(Debug, PartialEq)]
enum PickMode {
    /// Interactive, 2+ hosts: show the picker.
    Picker,
    /// Interactive, only `prod`: show it and how to add another.
    OnlyProd,
    /// Non-interactive: show the current host; never prompt.
    Show,
}

fn pick_mode(interactive: bool, host_count: usize) -> PickMode {
    match (interactive, host_count) {
        (false, _) => PickMode::Show,
        (true, n) if n < 2 => PickMode::OnlyProd,
        (true, _) => PickMode::Picker,
    }
}

/// One picker line: name and API URL in columns, the current host marked.
fn picker_label(host: &Host, width: usize, current: bool) -> String {
    let marker = if current { "   (current)" } else { "" };
    format!("{:<width$}   {}{marker}", host.name, host.api_url)
}

fn pick() {
    let config_file = read_config_or_exit();
    let hosts = config::saved_hosts(&config_file);
    let current = config::default_host(&config_file);
    note_env_override(&config::resolve_active_host(&config_file));

    match pick_mode(crate::util::is_interactive(), hosts.len()) {
        PickMode::Show => print_current(&current),
        PickMode::OnlyProd => {
            print_current(&current);
            println!(
                "{}",
                "Add another host with 'hotdata manage host add <url>'.".dark_grey()
            );
        }
        PickMode::Picker => {
            let width = hosts.iter().map(|h| h.name.len()).max().unwrap_or(0);
            let labels: Vec<String> = hosts
                .iter()
                .map(|h| picker_label(h, width, h.name == current.name))
                .collect();
            let start = hosts
                .iter()
                .position(|h| h.name == current.name)
                .unwrap_or(0);
            let choice = inquire::Select::new("Select host:", labels.clone())
                .with_starting_cursor(start)
                .prompt();
            let Ok(choice) = choice else {
                // Esc / Ctrl-C: leave the saved default unchanged.
                return;
            };
            let idx = labels.iter().position(|l| *l == choice).unwrap_or(start);
            use_host(&hosts[idx].name);
        }
    }
}

#[derive(Serialize)]
struct HostRow {
    name: String,
    api_url: String,
    app_url: Option<String>,
    current: bool,
}

fn host_rows(config_file: &config::ConfigFile) -> Vec<HostRow> {
    let current = config::default_host(config_file);
    config::saved_hosts(config_file)
        .into_iter()
        .map(|h| HostRow {
            current: h.name == current.name,
            name: h.name,
            api_url: h.api_url,
            app_url: h.app_url,
        })
        .collect()
}

fn list(output: &str) {
    let config_file = read_config_or_exit();
    let rows = host_rows(&config_file);
    match output {
        "json" => println!("{}", serde_json::to_string_pretty(&rows).unwrap()),
        "yaml" => print!("{}", serde_yaml::to_string(&rows).unwrap()),
        _ => {
            let table: Vec<Vec<String>> = rows
                .iter()
                .map(|r| {
                    vec![
                        if r.current { "*" } else { "" }.to_string(),
                        r.name.clone(),
                        r.api_url.clone(),
                        r.app_url.clone().unwrap_or_else(|| "-".to_string()),
                    ]
                })
                .collect();
            crate::output::table::print(&["CURRENT", "NAME", "API_URL", "APP_URL"], &table);
            note_env_override(&config::resolve_active_host(&config_file));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_helpers::with_temp_config_dir;

    #[test]
    fn add_requires_a_scheme_and_suggests_both() {
        let err = parse_add("localhost:8000", None, None).unwrap_err();
        assert!(err.contains("http://localhost:8000"), "got: {err}");
        assert!(err.contains("https://localhost:8000"), "got: {err}");
    }

    #[test]
    fn add_rejects_a_non_http_scheme() {
        let err = parse_add("ftp://example.com", None, None).unwrap_err();
        assert!(err.contains("http:// or https://"), "got: {err}");
    }

    #[test]
    fn add_names_the_host_by_host_and_port_and_appends_v1() {
        let (name, entry) = parse_add("http://localhost:8000", None, None).unwrap();
        assert_eq!(name, "localhost:8000");
        assert_eq!(entry.api_url, "http://localhost:8000/v1");
        assert_eq!(entry.app_url, None);
    }

    #[test]
    fn add_keeps_an_existing_v1_and_drops_trailing_slashes() {
        let (name, entry) = parse_add("https://staging.example.com/v1/", None, None).unwrap();
        assert_eq!(name, "staging.example.com");
        assert_eq!(entry.api_url, "https://staging.example.com/v1");
    }

    #[test]
    fn add_accepts_name_and_app_url() {
        let (name, entry) = parse_add(
            "https://api.staging.example.com",
            Some("https://app.staging.example.com/"),
            Some("staging"),
        )
        .unwrap();
        assert_eq!(name, "staging");
        assert_eq!(
            entry.app_url.as_deref(),
            Some("https://app.staging.example.com")
        );
    }

    #[test]
    fn add_validates_the_app_url_scheme() {
        let err = parse_add("http://localhost:8000", Some("localhost:3000"), None).unwrap_err();
        assert!(err.contains("http://localhost:3000"), "got: {err}");
    }

    #[test]
    fn add_rejects_reserved_and_unsafe_names() {
        for bad in ["prod", "default", "unsaved:x", "../etc", "a/b", ""] {
            assert!(
                parse_add("http://localhost:8000", None, Some(bad)).is_err(),
                "name {bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn pick_mode_follows_the_issue_table() {
        assert_eq!(pick_mode(true, 2), PickMode::Picker);
        assert_eq!(pick_mode(true, 1), PickMode::OnlyProd);
        assert_eq!(pick_mode(false, 1), PickMode::Show);
        assert_eq!(pick_mode(false, 3), PickMode::Show);
    }

    #[test]
    fn picker_marks_the_current_host() {
        let prod = Host::prod();
        let label = picker_label(&prod, 14, true);
        assert!(label.starts_with("prod "), "got: {label}");
        assert!(label.contains("https://api.hotdata.dev/v1"));
        assert!(label.ends_with("(current)"));
        assert!(!picker_label(&prod, 14, false).contains("(current)"));
    }

    #[test]
    fn list_rows_put_prod_first_and_mark_the_default() {
        let (_tmp, _guard) = with_temp_config_dir();
        let (name, entry) = parse_add("http://localhost:8000", None, None).unwrap();
        config::add_host(&name, entry).unwrap();
        config::set_default_host("localhost:8000").unwrap();

        let rows = host_rows(&config::read_config().unwrap());
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["prod", "localhost:8000"]);
        assert!(!rows[0].current);
        assert!(rows[1].current);
    }
}
