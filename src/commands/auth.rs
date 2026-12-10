use crate::client::credentials::{AuthStatus, check_status};
use crate::config::{self, ApiKeySource};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use crossterm::ExecutableCommand;
use crossterm::style::{Color, Print, ResetColor, SetForegroundColor, Stylize};
use rand::Rng;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::stdout;

/// Subcommands for `hotdata auth`.
#[derive(clap::Subcommand)]
pub enum AuthCommands {
    /// Log in via browser
    Login,

    /// Create a new account via browser (defaults to GitHub OAuth)
    Register {
        /// Sign up with email and password instead of GitHub
        #[arg(long)]
        email: bool,
    },

    /// Remove authentication for a profile
    Logout,

    /// Show authentication status
    Status,
}

pub fn logout() {
    let active = config::active_host();
    crate::client::jwt::clear_session();
    if let Err(e) = config::clear_workspaces(active.host.profile_key()) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
    let msg = if active.host.is_prod() {
        "Logged out.".to_string()
    } else {
        format!("Logged out of {}.", active.host.name)
    };
    println!("{}", msg.green());
}

/// " to <host>" for messages about a non-`prod` host; empty for `prod`, so
/// output for hosted users is unchanged.
fn host_suffix(host: &config::Host) -> String {
    if host.is_prod() {
        String::new()
    } else {
        format!(" to {}", host.name)
    }
}

/// Hint for a host with no browser login: how to supply a credential instead.
pub(crate) fn no_login_hint(host: &config::Host) -> String {
    format!(
        "Host '{}' has no login page. Pass --api-key or set HOTDATA_API_KEY to authenticate.",
        host.name
    )
}

pub fn status() {
    let active = config::active_host();
    let profile_config = match config::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };

    print_row("Host", &active.host.name.as_str().cyan().to_string());
    print_row("API URL", &profile_config.api_url.cyan().to_string());
    print_row(
        "App URL",
        &match profile_config.app_url.as_deref() {
            Some(url) => url.cyan().to_string(),
            None => "None (no browser login)".dark_grey().to_string(),
        },
    );

    // The credential the CLI is *about to use*. Precedence matches the SDK
    // seam: user CLI session / api_key fallback.
    let method_label = match profile_config.api_key_source {
        ApiKeySource::Flag => "API Key flag",
        ApiKeySource::Env => "API Key env",
        ApiKeySource::Config => "CLI Session",
    };
    // For Flag/Env we mask the api_key the user supplied. For the CLI session
    // path we mask the refresh_token — it's stable across commands (unlike the
    // 5-min access_token), so the tail stays recognizable between runs.
    let credential_tail = match profile_config.api_key_source {
        ApiKeySource::Flag | ApiKeySource::Env => profile_config
            .api_key
            .as_deref()
            .map(crate::util::mask_credential),
        ApiKeySource::Config => crate::client::jwt::load_session()
            .map(|s| crate::util::mask_credential(&s.refresh_token)),
    };
    let method_label = method_label.to_string();
    let method_suffix = match credential_tail {
        Some(tail) => format!(" - {method_label} [{tail}]"),
        None => format!(" - {method_label}"),
    };

    match check_status(&profile_config) {
        AuthStatus::NotConfigured => {
            print_row("Authenticated", &"No".red().to_string());
            if profile_config.app_url.is_none() {
                print_row("", &no_login_hint(&active.host).dark_grey().to_string());
            }
        }
        AuthStatus::Authenticated => {
            print_row(
                "Authenticated",
                &format!("{}{}", "Yes".green(), method_suffix.dark_grey()),
            );
            // The token type (e.g. database_api_token vs. a full api_token)
            // used to be surfaced here by decoding the minted JWT's `source`
            // claim. An api key is now sent verbatim with no client-side
            // exchange, so there's no claim left to read — that row is gone
            // rather than guessing at the token's type.
            //
            // Show the workspace commands will actually target — the exact
            // value `resolve_workspace` uses — so the readout can't lie about
            // where work lands. Resolve a display name from the credential's
            // own authorized workspaces (api key) or the cached list (session),
            // falling back to the bare id if the name isn't known.
            let current_id = crate::client::credentials::current_workspace_id(&profile_config);
            let known = match profile_config.api_key_source {
                ApiKeySource::Flag | ApiKeySource::Env => {
                    api_key_authorized_workspaces(&profile_config)
                }
                ApiKeySource::Config => profile_config.workspaces.clone(),
            };
            match current_id {
                Some(id) => {
                    let name = known
                        .iter()
                        .find(|w| w.public_id == id)
                        .map(|w| w.name.clone());
                    let display = match &name {
                        Some(n) => {
                            format!("{} {}", n.as_str().cyan(), format!("({id})").dark_grey())
                        }
                        None => id.cyan().to_string(),
                    };
                    print_row("Workspace", &display);
                    let hint = if std::env::var_os("HOTDATA_WORKSPACE").is_some() {
                        "set by HOTDATA_WORKSPACE"
                    } else {
                        "use 'hotdata workspaces use' to switch workspaces"
                    };
                    print_row("", &hint.dark_grey().to_string());
                }
                None => print_row("Current Workspace", &"None".dark_grey().to_string()),
            }
        }
        AuthStatus::Invalid(_) => {
            print_row(
                "Authenticated",
                &format!("{}{}", "No".red(), method_suffix.dark_grey()),
            );
        }
        AuthStatus::ConnectionError(e) => {
            eprintln!("error connecting to API: {e}");
            std::process::exit(1);
        }
    }
}

/// Wait for the browser callback, verify state, and extract the authorization code.
///
/// `success_title` and `success_body` are interpolated directly into HTML
/// without escaping. Callers **must** pass static, trusted strings — never
/// dynamic or user-supplied content.
fn receive_callback(
    server: &tiny_http::Server,
    expected_state: &str,
    success_title: &str,
    success_body: &str,
) -> Result<String, String> {
    let request = server
        .recv()
        .map_err(|e| format!("failed to receive callback: {e}"))?;
    let raw_url = request.url().to_string();
    let params = parse_query_params(&raw_url);

    if params.get("state").map(String::as_str) != Some(expected_state) {
        let _ = request.respond(tiny_http::Response::from_string(
            "Login failed: state mismatch",
        ));
        return Err("state mismatch — possible CSRF attack".into());
    }

    let code = match params.get("code") {
        Some(c) => c.clone(),
        None => {
            let _ = request.respond(tiny_http::Response::from_string("Login failed: no code"));
            return Err("no authorization code received in callback".into());
        }
    };

    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1.0" />
  <title>Hotdata — {success_title}</title>
  <style>
    *, *::before, *::after {{ box-sizing: border-box; margin: 0; padding: 0; }}
    body {{
      font-family: ui-sans-serif, system-ui, -apple-system, sans-serif;
      background: #121212;
      color: #e5e7eb;
      display: flex;
      align-items: center;
      justify-content: center;
      min-height: 100vh;
    }}
    .card {{
      background: #1a1a1a;
      border: 1px solid #333333;
      border-radius: 0.5rem;
      padding: 2.5rem;
      max-width: 420px;
      width: 100%;
      text-align: center;
    }}
    .icon {{
      width: 48px;
      height: 48px;
      background: #14532d;
      border-radius: 50%;
      display: flex;
      align-items: center;
      justify-content: center;
      margin: 0 auto 1.25rem;
    }}
    .icon svg {{ width: 24px; height: 24px; stroke: #86efac; }}
    h1 {{ font-size: 1.25rem; font-weight: 600; color: #f3f4f6; margin-bottom: 0.5rem; }}
    p {{ font-size: 0.875rem; color: #9ca3af; line-height: 1.5; }}
  </style>
</head>
<body>
  <div class="card">
    <div class="icon">
      <svg fill="none" viewBox="0 0 24 24" stroke-width="2.5" stroke="currentColor">
        <path stroke-linecap="round" stroke-linejoin="round" d="M4.5 12.75l6 6 9-13.5" />
      </svg>
    </div>
    <h1>{success_title}</h1>
    <p>{success_body}</p>
  </div>
</body>
</html>"#
    );
    let response = tiny_http::Response::from_string(html).with_header(
        "Content-Type: text/html"
            .parse::<tiny_http::Header>()
            .unwrap(),
    );
    let _ = request.respond(response);

    Ok(code)
}

fn is_already_signed_in(profile_config: &config::ProfileConfig) -> bool {
    check_status(profile_config) == AuthStatus::Authenticated
}

/// Shared PKCE browser-handoff loop used by both `login` and `register`.
///
/// 1. Generates PKCE params and starts the local loopback callback server.
/// 2. Calls `build_url(app_url, code_challenge, state, port)` to construct
///    the browser URL.
/// 3. Opens the browser and waits for the OAuth/registration callback.
/// 4. Calls `exchange(code, code_verifier, port)` to mint a JWT session.
/// 5. Saves the session, prints `success_print`, and displays the workspace.
#[allow(clippy::too_many_arguments)]
fn run_browser_auth(
    profile_config: &config::ProfileConfig,
    opening_msg: &str,
    waiting_msg: &str,
    success_print: &str,
    success_title: &str,
    success_body: &str,
    build_url: impl Fn(&str, &str, &str, u16) -> String,
    exchange: impl Fn(&str, &str, u16) -> Result<crate::client::jwt::Session, String>,
) {
    let Some(app_url) = profile_config.app_url.clone() else {
        // `login`/`register` check this first via `require_browser_login`.
        unreachable!("browser auth on a host with no app URL");
    };
    let code_verifier = generate_code_verifier();
    let code_challenge = generate_code_challenge(&code_verifier);
    let state = generate_random_string(32);

    let server =
        tiny_http::Server::http("127.0.0.1:0").expect("failed to start local callback server");
    let port = server.server_addr().to_ip().unwrap().port();

    let url = build_url(app_url.trim_end_matches('/'), &code_challenge, &state, port);

    println!("{opening_msg}");
    stdout()
        .execute(Print("If your browser does not open, visit:\n  "))
        .unwrap()
        .execute(SetForegroundColor(Color::DarkGrey))
        .unwrap()
        .execute(Print(format!("{url}\n")))
        .unwrap()
        .execute(ResetColor)
        .unwrap();

    if let Err(e) = open::that(&url) {
        eprintln!("failed to open browser: {e}");
    }

    println!("{waiting_msg}");

    let code = match receive_callback(&server, &state, success_title, success_body) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };

    match exchange(&code, &code_verifier, port) {
        Ok(session) => {
            if let Err(e) = crate::client::jwt::save_session(&session) {
                eprintln!("warning: could not save session: {e}");
            }
            stdout()
                .execute(SetForegroundColor(Color::Green))
                .unwrap()
                .execute(Print(format!("{success_print}\n")))
                .unwrap()
                .execute(ResetColor)
                .unwrap();

            let current = cache_workspaces(profile_config, &session.access_token)
                .unwrap_or_else(|_| profile_config.current_workspace.clone());
            match current {
                Some(w) => {
                    print_row(
                        "Workspace",
                        &format!(
                            "{} {}",
                            w.name.as_str().cyan(),
                            format!("({})", w.public_id).dark_grey()
                        ),
                    );
                    print_row(
                        "",
                        &"use 'hotdata workspaces use' to switch workspaces"
                            .dark_grey()
                            .to_string(),
                    );
                }
                None => print_row("Workspace", &"None".dark_grey().to_string()),
            }
        }
        Err(msg) => {
            eprintln!("{}", msg.red());
            std::process::exit(1);
        }
    }
}

/// Exit with an explanation when the active host has no browser login.
fn require_browser_login(host: &config::Host, profile_config: &config::ProfileConfig) {
    if profile_config.app_url.is_none() {
        eprintln!("{}", no_login_hint(host).red());
        eprintln!(
            "To enable browser login, re-add the host with --app-url (or set HOTDATA_APP_URL)."
        );
        std::process::exit(1);
    }
}

pub fn login() {
    let host = config::active_host().host;
    let profile_config = config::load().unwrap_or_default();
    require_browser_login(&host, &profile_config);
    let to_host = host_suffix(&host);

    if is_already_signed_in(&profile_config) {
        println!("{}", format!("You are already signed in{to_host}.").green());
        if !crate::util::is_interactive() {
            return;
        }
        print!("Do you want to log in again? [y/N] ");
        use std::io::Write;
        std::io::stdout().flush().unwrap();
        let mut input = String::new();
        std::io::stdin().read_line(&mut input).unwrap();
        if !input.trim().eq_ignore_ascii_case("y") {
            return;
        }
    }

    // DOT's `/o/authorize/` endpoint is mounted off the app URL (the
    // browser-facing one; allauth session cookies live here). We send
    // no `scope` parameter — the consent page picks permissions and
    // workspace scope interactively, then composes the scope string
    // server-side (see HotdataAllowForm).
    run_browser_auth(
        &profile_config,
        &format!("Opening browser to log in{to_host}..."),
        "Waiting for login callback...",
        &if host.is_prod() {
            "Logged in successfully.".to_string()
        } else {
            format!("Logged in to {}.", host.name)
        },
        "Login successful",
        "You're now authenticated with Hotdata.<br/>You can close this tab and return to the terminal.",
        |app_url, code_challenge, state, port| {
            let redirect_uri = format!("http://127.0.0.1:{port}/");
            format!(
                "{app_url}/o/authorize/\
                ?client_id=hotdata-cli\
                &response_type=code\
                &redirect_uri={redirect_uri}\
                &code_challenge={code_challenge}\
                &code_challenge_method=S256\
                &state={state}"
            )
        },
        |code, code_verifier, port| {
            let redirect_uri = format!("http://127.0.0.1:{port}/");
            crate::client::jwt::mint_from_pkce_code(
                &profile_config,
                code,
                code_verifier,
                &redirect_uri,
            )
        },
    );
}

pub fn register(use_email: bool) {
    let host = config::active_host().host;
    let profile_config = config::load().unwrap_or_default();
    require_browser_login(&host, &profile_config);

    if is_already_signed_in(&profile_config) {
        println!(
            "{}",
            "You are already signed in. Use 'hotdata auth login' to log in with a different account.".green()
        );
        return;
    }

    let method = if use_email { "email" } else { "github" };
    run_browser_auth(
        &profile_config,
        "Opening browser to create your account...",
        "Waiting for account setup to complete...",
        "Account created and logged in.",
        "Account created",
        "Your Hotdata account is ready.<br/>You can close this tab and return to the terminal.",
        |app_url, code_challenge, state, port| {
            format!(
                "{app_url}/auth/cli-register/\
                ?code_challenge={code_challenge}\
                &code_challenge_method=S256\
                &state={state}\
                &callback_port={port}\
                &method={method}"
            )
        },
        |code, code_verifier, _port| {
            crate::client::jwt::exchange_cli_register_code(&profile_config, code, code_verifier)
        },
    );
}

/// Fetch workspaces with a freshly minted JWT and cache them in config.
/// Returns the current workspace: the one saved on this machine if the
/// account can still access it, otherwise the first one.
fn cache_workspaces(
    profile: &config::ProfileConfig,
    access_token: &str,
) -> Result<Option<config::WorkspaceEntry>, String> {
    let entries =
        crate::client::credentials::fetch_workspaces(&profile.api_url.to_string(), access_token)?;
    config::save_workspaces(&config::active_profile_key(), entries)
}

/// Workspaces the active api-key credential (`--api-key` / `HOTDATA_API_KEY`) is
/// authorized for, fetched live with that credential.
///
/// `config.workspaces` caches the CLI *session*'s workspaces (from PKCE login)
/// and is unrelated to a passed api key — so for an api-key credential
/// `auth status` must read the workspace from the key itself. A database API
/// token is bound to exactly one workspace, which is what this surfaces.
/// Returns an empty list (no row shown) if the key can't be exchanged or the
/// fetch fails.
fn api_key_authorized_workspaces(
    profile_config: &config::ProfileConfig,
) -> Vec<config::WorkspaceEntry> {
    let Some(key) = profile_config
        .api_key
        .as_deref()
        .filter(|k| !k.is_empty() && *k != "PLACEHOLDER")
    else {
        return Vec::new();
    };
    let Ok(access_token) = crate::client::jwt::ensure_access_token(profile_config, Some(key))
    else {
        return Vec::new();
    };
    crate::client::credentials::fetch_workspaces(&profile_config.api_url.to_string(), &access_token)
        .unwrap_or_default()
}

fn generate_code_verifier() -> String {
    generate_random_string(64)
}

fn generate_random_string(len: usize) -> String {
    let charset = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::thread_rng();
    (0..len)
        .map(|_| charset[rng.gen_range(0..charset.len())] as char)
        .collect()
}

fn generate_code_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn parse_query_params(url: &str) -> HashMap<String, String> {
    url.split_once('?')
        .map(|(_, q)| q)
        .unwrap_or("")
        .split('&')
        .filter_map(|pair| {
            let mut parts = pair.splitn(2, '=');
            Some((parts.next()?.to_string(), parts.next()?.to_string()))
        })
        .collect()
}

fn print_row(label: &str, value: &str) {
    stdout()
        .execute(SetForegroundColor(Color::DarkGrey))
        .unwrap()
        .execute(Print(format!(
            "{:<16}",
            if label.is_empty() {
                String::new()
            } else {
                format!("{label}:")
            }
        )))
        .unwrap()
        .execute(ResetColor)
        .unwrap()
        .execute(Print(format!("{value}\n")))
        .unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::{ApiUrl, ProfileConfig, test_helpers::with_temp_config_dir};

    fn mock_profile(url: &str, api_key: Option<&str>) -> ProfileConfig {
        ProfileConfig {
            api_key: api_key.map(String::from),
            api_url: ApiUrl(Some(url.to_string())),
            // Point app_url at the same server so any oauth path (e.g.
            // ensure_access_token minting from an api_key) hits the
            // mock instead of the real production app.
            app_url: Some(url.to_string()),
            ..Default::default()
        }
    }

    /// Persist a fully-valid session so check_status can short-circuit
    /// the JWT mint/refresh path and go straight to the /workspaces
    /// probe — mirrors the on-disk state immediately after a PKCE login.
    fn save_test_session(token: &str) {
        use std::time::{SystemTime, UNIX_EPOCH};
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        crate::client::jwt::save_session(&crate::client::jwt::Session {
            access_token: token.to_string(),
            access_expires_at: now + 3600,
            refresh_token: "r".into(),
            refresh_expires_at: now + 86400,
            source: "pkce".into(),
        })
        .unwrap();
    }

    // --- api_key_authorized_workspaces tests ---

    #[test]
    fn api_key_authorized_workspaces_returns_the_credentials_workspace() {
        // A database API token is authorized for exactly one workspace. `auth
        // status` must show THAT workspace (fetched live with the raw token
        // as bearer — no client-side exchange), not the CLI session's cached
        // config.workspaces.
        let (_tmp, _guard) = with_temp_config_dir();
        let mut server = mockito::Server::new();
        let ws = server
            .mock("GET", "/workspaces")
            .match_header("Authorization", "Bearer hd_dbtoken")
            .with_status(200)
            .with_body(r#"{"workspaces":[{"public_id":"workbound","name":"Bound WS"}]}"#)
            .create();

        let profile = mock_profile(&server.url(), Some("hd_dbtoken"));
        let result = api_key_authorized_workspaces(&profile);
        ws.assert();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].public_id, "workbound");
        assert_eq!(result[0].name, "Bound WS");
    }

    // --- is_already_signed_in tests ---

    #[test]
    fn already_signed_in_when_session_valid() {
        let (_tmp, _guard) = with_temp_config_dir();
        save_test_session("session-jwt");
        let mut server = mockito::Server::new();
        let mock = server
            .mock("GET", "/workspaces")
            .match_header("Authorization", "Bearer session-jwt")
            .with_status(200)
            .with_body(r#"{"workspaces":[]}"#)
            .create();

        let profile = mock_profile(&server.url(), None);
        assert!(is_already_signed_in(&profile));
        mock.assert();
    }

    #[test]
    fn not_signed_in_when_no_key_no_session() {
        let (_tmp, _guard) = with_temp_config_dir();
        let profile = mock_profile("http://localhost", None);
        assert!(!is_already_signed_in(&profile));
    }

    #[test]
    fn not_signed_in_when_session_invalid() {
        let (_tmp, _guard) = with_temp_config_dir();
        save_test_session("expired-jwt");
        let mut server = mockito::Server::new();
        let mock = server.mock("GET", "/workspaces").with_status(401).create();

        let profile = mock_profile(&server.url(), None);
        assert!(!is_already_signed_in(&profile));
        mock.assert();
    }

    // --- receive_callback tests ---

    #[test]
    fn receive_callback_success() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();

        // Simulate browser redirect in a background thread
        let handle = std::thread::spawn(move || {
            let client = reqwest::blocking::Client::new();
            client
                .get(format!(
                    "http://127.0.0.1:{port}/callback?code=test-auth-code&state=expected-state"
                ))
                .send()
                .unwrap();
        });

        let result = receive_callback(&server, "expected-state", "", "");
        handle.join().unwrap();

        assert_eq!(result.unwrap(), "test-auth-code");
    }

    #[test]
    fn receive_callback_state_mismatch() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();

        let handle = std::thread::spawn(move || {
            let client = reqwest::blocking::Client::new();
            let _ = client
                .get(format!(
                    "http://127.0.0.1:{port}/callback?code=code&state=wrong-state"
                ))
                .send();
        });

        let result = receive_callback(&server, "expected-state", "", "");
        handle.join().unwrap();

        assert!(result.is_err());
        assert!(result.unwrap_err().contains("state mismatch"));
    }

    // --- cache_workspaces tests ---

    #[test]
    fn cache_workspaces_persists_to_config() {
        let (_tmp, _guard) = with_temp_config_dir();
        let mut server = mockito::Server::new();
        let m = server
            .mock("GET", "/workspaces")
            .match_header("Authorization", "Bearer jwt-xyz")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"workspaces":[{"public_id":"ws-1","name":"My WS"},{"public_id":"ws-2","name":"Other"}]}"#,
            )
            .create();

        let profile = mock_profile(&server.url(), None);
        let current = cache_workspaces(&profile, "jwt-xyz").unwrap().unwrap();
        m.assert();
        assert_eq!(current.public_id, "ws-1");
        assert_eq!(current.name, "My WS");

        // Reload from disk and confirm the cache survived.
        let loaded = config::load().unwrap();
        assert_eq!(loaded.workspaces.len(), 2);
        assert_eq!(loaded.workspaces[1].public_id, "ws-2");
    }

    #[test]
    fn cache_workspaces_empty_list() {
        let (_tmp, _guard) = with_temp_config_dir();
        let mut server = mockito::Server::new();
        let m = server
            .mock("GET", "/workspaces")
            .with_status(200)
            .with_body(r#"{"workspaces":[]}"#)
            .create();

        let profile = mock_profile(&server.url(), None);
        let current = cache_workspaces(&profile, "jwt").unwrap();
        m.assert();
        assert!(current.is_none());
    }

    #[test]
    fn cache_workspaces_http_error() {
        let (_tmp, _guard) = with_temp_config_dir();
        let mut server = mockito::Server::new();
        let m = server.mock("GET", "/workspaces").with_status(500).create();
        let profile = mock_profile(&server.url(), None);
        let err = cache_workspaces(&profile, "jwt").unwrap_err();
        m.assert();
        assert!(err.contains("500"), "got: {err}");
    }

    #[test]
    fn cache_workspaces_connection_error() {
        let (_tmp, _guard) = with_temp_config_dir();
        let profile = mock_profile("http://127.0.0.1:1", None);
        assert!(cache_workspaces(&profile, "jwt").is_err());
    }

    #[test]
    fn receive_callback_no_code() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();

        let handle = std::thread::spawn(move || {
            let client = reqwest::blocking::Client::new();
            let _ = client
                .get(format!(
                    "http://127.0.0.1:{port}/callback?state=expected-state"
                ))
                .send();
        });

        let result = receive_callback(&server, "expected-state", "", "");
        handle.join().unwrap();

        assert!(result.is_err());
        assert!(result.unwrap_err().contains("no authorization code"));
    }
}
