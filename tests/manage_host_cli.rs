//! `hotdata manage host`: saving and switching hosts, and how commands behave
//! against a host with no browser login. Drives the real binary against an
//! isolated config dir and a mock server.

use mockito::Matcher;
use std::path::Path;
use std::process::{Command, Output};

fn hotdata(config_dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hotdata"));
    cmd.env("HOTDATA_CONFIG_DIR", config_dir)
        .env_remove("HOTDATA_API_KEY")
        .env_remove("HOTDATA_API_URL")
        .env_remove("HOTDATA_APP_URL")
        .env_remove("HOTDATA_WORKSPACE")
        .env_remove("HOTDATA_DATABASE")
        .arg("--no-input");
    cmd
}

fn run(config_dir: &Path, args: &[&str]) -> Output {
    hotdata(config_dir).args(args).output().unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn ok(o: Output) -> Output {
    assert!(
        o.status.success(),
        "failed: {}\nstdout: {}\nstderr: {}",
        o.status,
        stdout(&o),
        stderr(&o)
    );
    o
}

fn list_json(dir: &Path) -> serde_json::Value {
    let out = ok(run(dir, &["manage", "host", "list", "-o", "json"]));
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn add_use_list_remove_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();

    let hosts = list_json(dir);
    assert_eq!(hosts.as_array().unwrap().len(), 1);
    assert_eq!(hosts[0]["name"], "prod");
    assert_eq!(hosts[0]["api_url"], "https://api.hotdata.dev/v1");
    assert_eq!(hosts[0]["app_url"], "https://app.hotdata.dev");
    assert_eq!(hosts[0]["current"], true);

    let out = ok(run(
        dir,
        &["manage", "host", "add", "http://localhost:8000"],
    ));
    assert!(stdout(&out).contains("localhost:8000"));

    // `add` saves without switching.
    let hosts = list_json(dir);
    assert_eq!(hosts[1]["name"], "localhost:8000");
    assert_eq!(hosts[1]["api_url"], "http://localhost:8000/v1");
    assert_eq!(hosts[1]["app_url"], serde_json::Value::Null);
    assert_eq!(hosts[0]["current"], true);

    ok(run(dir, &["manage", "host", "use", "localhost:8000"]));
    let hosts = list_json(dir);
    assert_eq!(hosts[0]["current"], false);
    assert_eq!(hosts[1]["current"], true);

    // Non-interactive bare `manage host` prints the current host, never prompts.
    let out = ok(run(dir, &["manage", "host"]));
    assert!(stdout(&out).contains("localhost:8000"), "{}", stdout(&out));
    assert!(stdout(&out).contains("http://localhost:8000/v1"));

    ok(run(dir, &["manage", "host", "remove", "localhost:8000"]));
    let hosts = list_json(dir);
    assert_eq!(hosts.as_array().unwrap().len(), 1);
    assert_eq!(hosts[0]["current"], true);
}

#[test]
fn add_without_a_scheme_suggests_both() {
    let dir = tempfile::tempdir().unwrap();
    let out = run(dir.path(), &["manage", "host", "add", "localhost:8000"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("http://localhost:8000"), "{err}");
    assert!(err.contains("https://localhost:8000"), "{err}");
}

#[test]
fn use_unknown_host_errors_with_the_saved_list() {
    let dir = tempfile::tempdir().unwrap();
    let out = run(dir.path(), &["manage", "host", "use", "nope"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("Saved hosts: prod"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn prod_cannot_be_removed() {
    let dir = tempfile::tempdir().unwrap();
    let out = run(dir.path(), &["manage", "host", "remove", "prod"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("cannot be removed"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn manage_host_says_when_env_overrides_the_saved_host() {
    let dir = tempfile::tempdir().unwrap();
    let out = hotdata(dir.path())
        .env("HOTDATA_API_URL", "http://127.0.0.1:1")
        .args(["manage", "host"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(stderr(&out).contains("HOTDATA_API_URL"), "{}", stderr(&out));
}

/// Save a host pointing at `server` with no app URL and make it the default.
fn use_no_login_host(dir: &Path, server: &mockito::Server) {
    ok(run(
        dir,
        &["manage", "host", "add", &server.url(), "--name", "local"],
    ));
    ok(run(dir, &["manage", "host", "use", "local"]));
}

#[test]
fn no_login_host_runs_commands_without_a_login() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new();
    use_no_login_host(dir.path(), &server);
    let m = server
        .mock("GET", "/v1/workspaces")
        .match_header("authorization", Matcher::Missing)
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"ok":true,"workspaces":[]}"#)
        .create();

    ok(run(dir.path(), &["workspaces", "list", "-o", "json"]));
    m.assert();
}

#[test]
fn no_login_host_sends_a_configured_api_key() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new();
    use_no_login_host(dir.path(), &server);
    let m = server
        .mock("GET", "/v1/workspaces")
        .match_header("authorization", "Bearer hd_local_key")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"ok":true,"workspaces":[]}"#)
        // The list itself, plus the key's workspace-scope probe.
        .expect_at_least(1)
        .create();

    ok(hotdata(dir.path())
        .env("HOTDATA_API_KEY", "hd_local_key")
        .args(["workspaces", "list", "-o", "json"])
        .output()
        .unwrap());
    m.assert();
}

#[test]
fn no_login_host_401_explains_how_to_pass_an_api_key() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = mockito::Server::new();
    use_no_login_host(dir.path(), &server);
    server
        .mock("GET", "/v1/workspaces")
        .with_status(401)
        .with_body(r#"{"error":{"message":"missing credentials"}}"#)
        .create();

    let out = run(dir.path(), &["workspaces", "list"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("HOTDATA_API_KEY"), "{err}");
    assert!(!err.contains("auth login"), "{err}");
}

#[test]
fn auth_login_on_a_no_login_host_explains_there_is_no_login_page() {
    let dir = tempfile::tempdir().unwrap();
    let server = mockito::Server::new();
    use_no_login_host(dir.path(), &server);

    let out = run(dir.path(), &["auth", "login"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("no login page"), "{}", stderr(&out));
}

#[test]
fn auth_status_shows_the_current_host() {
    let dir = tempfile::tempdir().unwrap();
    let server = mockito::Server::new();
    use_no_login_host(dir.path(), &server);

    let out = ok(run(dir.path(), &["auth", "status"]));
    let text = stdout(&out);
    assert!(text.contains("local"), "{text}");
    assert!(text.contains(&format!("{}/v1", server.url())), "{text}");
    assert!(text.contains("no browser login"), "{text}");
}

#[test]
fn unsaved_env_api_url_does_not_send_the_default_hosts_session() {
    let dir = tempfile::tempdir().unwrap();
    // A prod session on disk that must not leak to an unsaved server.
    std::fs::write(
        dir.path().join("session.json"),
        r#"{"access_token":"prod-jwt","access_expires_at":99999999999,
            "refresh_token":"prod-refresh","refresh_expires_at":99999999999,"source":"pkce"}"#,
    )
    .unwrap();
    let mut server = mockito::Server::new();
    let m = server
        .mock("GET", "/v1/workspaces")
        .match_header("authorization", Matcher::Missing)
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"ok":true,"workspaces":[]}"#)
        .create();

    // No app URL either, so the unsaved host has no login and the command
    // goes out unauthenticated rather than with prod's token.
    ok(hotdata(dir.path())
        .env("HOTDATA_API_URL", server.url())
        .args(["workspaces", "list", "-o", "json"])
        .output()
        .unwrap());
    m.assert();
}
