//! The local HTTP API and CLI boundaries, tested against a running daemon with raw HTTP requests:
//! token, Host header, Origin header, security headers, loopback-only configuration, invalid input,
//! pairing attempt limits and refusals, and the CLI without a running device.

mod common;

use std::{
    io::{Read, Write},
    net::TcpStream,
    process::Command,
    time::Duration,
};

use common::*;
use ronin_mesh::api::{InvitationView, JoinResponse, PairingView};
use serde_json::json;

struct Reply {
    status: u16,
    headers: String,
    body: String,
}

/// One HTTP/1.1 request with exactly the given headers (the Host header included).
fn raw(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Reply {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    s.write_all(req.as_bytes()).unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).unwrap();
    let text = String::from_utf8_lossy(&out).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    Reply {
        status,
        headers: head.to_ascii_lowercase(),
        body: body.to_string(),
    }
}

fn host(port: u16) -> String {
    format!("127.0.0.1:{port}")
}

#[test]
fn every_api_request_needs_the_token() {
    let _p = ports_lock();
    let dir = scratch("api-token");
    let mut n = Node::init(&dir, 0, "alpha", &["--discovery", "off"]);
    n.start();
    let port = n.ui_port();
    let h = host(port);
    let token = n.token();
    let good = format!("Bearer {token}");
    let wrong = format!("Bearer {}", "0".repeat(token.len()));
    let lower = format!("bearer {token}");
    let prefix = format!("Bearer {}", &token[..token.len() - 1]);
    for (auth, expect) in [
        (None, 401),
        (Some(wrong.as_str()), 401),
        (Some(lower.as_str()), 401),
        (Some(prefix.as_str()), 401),
        (Some(good.as_str()), 200),
    ] {
        let mut hs = vec![("Host", h.as_str())];
        if let Some(a) = auth {
            hs.push(("Authorization", a));
        }
        let r = raw(port, "GET", "/api/state", &hs, "");
        assert_eq!(r.status, expect, "auth {auth:?}: {}", r.body);
    }
    // A token in the query string is not accepted.
    let r = raw(port, "GET", &format!("/api/state?token={token}"), &[("Host", &h)], "");
    assert_eq!(r.status, 401);
    // State-changing routes too.
    let r = raw(
        port,
        "POST",
        "/api/shutdown",
        &[("Host", &h), ("Content-Type", "application/json")],
        "{}",
    );
    assert_eq!(r.status, 401);
    assert!(n.running());
    n.stop();
}

#[test]
fn foreign_host_and_origin_headers_are_refused() {
    let _p = ports_lock();
    let dir = scratch("api-host-origin");
    let mut n = Node::init(&dir, 0, "alpha", &["--discovery", "off"]);
    n.start();
    let port = n.ui_port();
    let auth = format!("Bearer {}", n.token());
    // DNS rebinding: the right token, a foreign Host header.
    for (host_header, expect) in [
        ("evil.example:47220", 403),
        ("127.0.0.1", 403),
        ("127.0.0.1:1", 403),
        ("localhost:47220", 200),
        ("127.0.0.1:47220", 200),
    ] {
        let r = raw(
            port,
            "GET",
            "/api/state",
            &[("Host", host_header), ("Authorization", &auth)],
            "",
        );
        assert_eq!(r.status, expect, "Host {host_header}");
    }
    // The page itself is refused under a foreign Host too.
    assert_eq!(raw(port, "GET", "/", &[("Host", "evil.example")], "").status, 403);
    // Cross-site writes: refused with a foreign Origin, accepted from the UI's own origin.
    let h = host(port);
    let json = ("Content-Type", "application/json");
    for (origin, expect) in [
        ("http://evil.example", 403),
        ("null", 403),
        ("http://127.0.0.1:47221", 403),
        ("http://127.0.0.1:47220", 200),
    ] {
        let r = raw(
            port,
            "POST",
            "/api/pair/invite/close",
            &[("Host", &h), ("Authorization", &auth), ("Origin", origin), json],
            "{}",
        );
        assert_eq!(r.status, expect, "Origin {origin}");
    }
    n.stop();
}

#[test]
fn the_page_is_served_with_a_strict_policy() {
    let _p = ports_lock();
    let dir = scratch("api-headers");
    let mut n = Node::init(&dir, 0, "alpha", &["--discovery", "off"]);
    n.start();
    let port = n.ui_port();
    let h = host(port);
    let r = raw(port, "GET", "/", &[("Host", &h)], "");
    assert_eq!(r.status, 200);
    assert!(
        r.headers
            .contains("content-security-policy: default-src 'none'; script-src 'self'"),
        "{}",
        r.headers
    );
    assert!(r.headers.contains("frame-ancestors 'none'"));
    assert!(r.headers.contains("x-frame-options: deny"));
    assert!(r.headers.contains("x-content-type-options: nosniff"));
    assert!(r.headers.contains("referrer-policy: no-referrer"));
    assert!(r.headers.contains("cache-control: no-store"));
    assert!(!r.headers.contains("access-control-allow-origin"), "no CORS");
    for path in ["/app.js", "/style.css", "/fonts/PublicSans-Regular.woff2"] {
        assert_eq!(raw(port, "GET", path, &[("Host", &h)], "").status, 200, "{path}");
    }
    assert_eq!(
        raw(port, "GET", "/fonts/..%2fapi.token", &[("Host", &h)], "").status,
        404
    );
    assert_eq!(raw(port, "GET", "/api.token", &[("Host", &h)], "").status, 404);
    // The token is never in the page.
    let page = raw(port, "GET", "/", &[("Host", &h)], "").body;
    assert!(!page.contains(&n.token()));
    n.stop();
}

#[test]
fn the_api_only_listens_on_loopback() {
    let _p = ports_lock();
    let dir = scratch("api-loopback");
    for ui in ["0.0.0.0:47220", "192.168.1.10:47220", "[::]:47220"] {
        let out = Command::new(exe())
            .args([
                "--home",
                dir.join(format!("h{}", ui.len())).to_str().unwrap(),
                "init",
                "--name",
                "x",
                "--ui",
                ui,
            ])
            .output()
            .unwrap();
        assert!(!out.status.success(), "init accepted the UI address {ui}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("loopback"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    // A configuration edited by hand to a LAN address: the daemon refuses to start.
    let n = Node::init(&dir, 0, "alpha", &["--discovery", "off"]);
    let cfg = n.home.join("config.toml");
    let text = std::fs::read_to_string(&cfg)
        .unwrap()
        .replace("ui = \"127.0.0.1:47220\"", "ui = \"0.0.0.0:47220\"");
    std::fs::write(&cfg, text).unwrap();
    let out = Command::new(exe())
        .args(["--home", n.home.to_str().unwrap(), "daemon"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("loopback"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn invalid_input_gets_a_clear_error_and_changes_nothing() {
    let _p = ports_lock();
    let dir = scratch("api-invalid");
    let mut n = Node::init(&dir, 0, "alpha", &["--discovery", "off"]);
    n.start();
    let port = n.ui_port();
    let h = host(port);
    let auth = format!("Bearer {}", n.token());
    let post = |path: &str, body: &str| {
        raw(
            port,
            "POST",
            path,
            &[
                ("Host", &h),
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
            ],
            body,
        )
    };
    let data = n.data.to_str().unwrap().replace('\\', "\\\\");
    let home = n.home.to_str().unwrap().replace('\\', "\\\\");
    let missing = dir.join("does-not-exist").to_str().unwrap().replace('\\', "\\\\");
    let cases: Vec<(String, String, u16, &str)> = vec![
        ("/api/folders".into(), "not json".into(), 400, "invalid request body"),
        (
            "/api/folders".into(),
            format!(r#"{{"path":"{data}","id":"../up"}}"#),
            400,
            "folder id",
        ),
        (
            "/api/folders".into(),
            format!(r#"{{"path":"{data}","id":""}}"#),
            400,
            "folder id",
        ),
        (
            "/api/folders".into(),
            format!(r#"{{"path":"{missing}","id":"docs"}}"#),
            400,
            "not found",
        ),
        (
            "/api/folders".into(),
            format!(r#"{{"path":"{home}","id":"docs"}}"#),
            400,
            "home directory",
        ),
        (
            "/api/folders".into(),
            format!(r#"{{"path":"{data}","id":"docs","peers":["nonsense"]}}"#),
            400,
            "invalid device id",
        ),
        (
            "/api/folders".into(),
            format!(r#"{{"path":"{data}","id":"docs","peers":["AAAAAA-AAAAAA-AAAAAA-AAAAAA"]}}"#),
            400,
            "not paired",
        ),
        (
            "/api/pair/join".into(),
            r#"{"code":"1234","address":"127.0.0.1:47224"}"#.into(),
            400,
            "8 digits",
        ),
        (
            "/api/pair/join".into(),
            r#"{"code":"abcdefgh","address":"127.0.0.1:47224"}"#.into(),
            400,
            "8 digits",
        ),
        (
            "/api/pair/join".into(),
            r#"{"code":"12345678","address":"nowhere"}"#.into(),
            400,
            "host:port",
        ),
        (
            "/api/pair/join".into(),
            r#"{"code":"12345678"}"#.into(),
            400,
            "address or device id",
        ),
        (
            "/api/pair/abc/decision".into(),
            r#"{"accept":true}"#.into(),
            400,
            "number",
        ),
        (
            "/api/pair/999/decision".into(),
            r#"{"accept":true}"#.into(),
            400,
            "session",
        ),
        (
            "/api/conflicts/abc/resolve".into(),
            r#"{"choice":"keep-both"}"#.into(),
            400,
            "number",
        ),
        (
            "/api/conflicts/999/resolve".into(),
            r#"{"choice":"keep-both"}"#.into(),
            404,
            "no conflict",
        ),
        (
            "/api/conflicts/1/resolve".into(),
            r#"{"choice":"delete-everything"}"#.into(),
            400,
            "invalid request body",
        ),
        (
            "/api/limit".into(),
            r#"{"bytes_per_sec":-5}"#.into(),
            400,
            "invalid request body",
        ),
        (
            "/api/limit".into(),
            r#"{"bytes_per_sec":1000,"peer":"garbage"}"#.into(),
            400,
            "invalid device id",
        ),
        (
            "/api/limit".into(),
            r#"{"bytes_per_sec":1000,"peer":"AAAAAA-AAAAAA-AAAAAA-AAAAAA"}"#.into(),
            404,
            "not paired",
        ),
        ("/api/nothing-here".into(), "{}".into(), 404, "not found"),
    ];
    for (path, body, status, needle) in &cases {
        let r = post(path, body);
        assert_eq!(r.status, *status, "{path} {body}: {}", r.body);
        assert!(
            r.body.to_lowercase().contains(&needle.to_lowercase()),
            "{path} {body}: {}",
            r.body
        );
        assert!(r.body.starts_with("{\"error\":"), "errors are JSON: {}", r.body);
    }
    let bad_query = raw(
        port,
        "GET",
        "/api/history?limit=-1",
        &[("Host", &h), ("Authorization", &auth)],
        "",
    );
    assert_eq!(bad_query.status, 400);
    // Nothing was created by the refused requests, and the device still works.
    let st = n.state();
    assert!(st.folders.is_empty() && st.peers.is_empty());
    n.add_folder("docs");
    // The same folder or an overlapping one is refused.
    let r = post("/api/folders", &format!(r#"{{"path":"{data}","id":"docs2"}}"#));
    assert_eq!(r.status, 400);
    assert!(r.body.contains("overlaps"), "{}", r.body);
    let inner = n.data.join("inner");
    std::fs::create_dir_all(&inner).unwrap();
    let r = post(
        "/api/folders",
        &format!(
            r#"{{"path":"{}","id":"docs3"}}"#,
            inner.to_str().unwrap().replace('\\', "\\\\")
        ),
    );
    assert_eq!(r.status, 400);
    let r = post("/api/folders", &format!(r#"{{"path":"{data}","id":"docs"}}"#));
    assert_eq!(r.status, 400);
    assert_eq!(n.state().folders.len(), 1);
    n.stop();
}

#[test]
fn the_cli_explains_when_no_device_is_running() {
    let _p = ports_lock();
    let dir = scratch("cli-no-device");
    let n = Node::init(&dir, 0, "alpha", &["--discovery", "off"]);
    let out = Command::new(exe())
        .args(["--home", n.home.to_str().unwrap(), "status"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("no device is running"), "{err}");
    // A home that was never initialised.
    let out = Command::new(exe())
        .args(["--home", dir.join("nothing").to_str().unwrap(), "status"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    // init refuses to overwrite an existing identity.
    let out = Command::new(exe())
        .args(["--home", n.home.to_str().unwrap(), "init", "--name", "again"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    // A second daemon on the same home is refused (its ports are taken).
    let mut n = n;
    n.start();
    let out = Command::new(exe())
        .args(["--home", n.home.to_str().unwrap(), "daemon"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("another device running"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    n.stop();
}

#[test]
fn pairing_attempts_are_limited_and_both_people_must_accept() {
    let _p = ports_lock();
    let dir = scratch("pairing-limits");
    let mut a = Node::init(&dir, 0, "alpha", &["--discovery", "off"]);
    let mut b = Node::init(&dir, 1, "bravo", &["--discovery", "off"]);
    a.start();
    b.start();
    let (ca, cb) = (a.client(), b.client());
    let inv: InvitationView = ca.post("/api/pair/invite", &json!({})).unwrap();
    assert_eq!(inv.attempts_left, 5);
    let wrong = if inv.code == "00000000" { "11111111" } else { "00000000" };
    for i in 1..=5 {
        let j: JoinResponse = cb
            .post("/api/pair/join", &json!({ "code": wrong, "address": a.sync_addr() }))
            .unwrap();
        wait_until("the wrong code fails", Duration::from_secs(10), || {
            let v: PairingView = cb.get("/api/pair").unwrap();
            v.sessions.iter().any(|s| s.id == j.session && s.phase == "failed")
        });
        let v: PairingView = ca.get("/api/pair").unwrap();
        if i < 5 {
            assert_eq!(
                v.invitation.as_ref().map(|x| x.attempts_left),
                Some(5 - i),
                "attempt {i}"
            );
        } else {
            assert!(v.invitation.is_none(), "the invitation closes after five attempts");
        }
    }
    // Even the right code is refused now.
    let j: JoinResponse = cb
        .post("/api/pair/join", &json!({ "code": inv.code, "address": a.sync_addr() }))
        .unwrap();
    wait_until(
        "the right code fails on a closed invitation",
        Duration::from_secs(10),
        || {
            let v: PairingView = cb.get("/api/pair").unwrap();
            v.sessions.iter().any(|s| s.id == j.session && s.phase == "failed")
        },
    );
    assert!(a.state().peers.is_empty() && b.state().peers.is_empty());

    // A fresh invitation, the right code, and one person refuses: nobody is paired.
    let inv: InvitationView = ca.post("/api/pair/invite", &json!({})).unwrap();
    let j: JoinResponse = cb
        .post("/api/pair/join", &json!({ "code": inv.code, "address": a.sync_addr() }))
        .unwrap();
    let mut a_session = 0;
    wait_until("both show the string", Duration::from_secs(10), || {
        let va: PairingView = ca.get("/api/pair").unwrap();
        let vb: PairingView = cb.get("/api/pair").unwrap();
        match (
            va.sessions.iter().find(|s| s.phase == "awaiting-decision"),
            vb.sessions
                .iter()
                .find(|s| s.id == j.session && s.phase == "awaiting-decision"),
        ) {
            (Some(x), Some(_)) => {
                a_session = x.id;
                true
            }
            _ => false,
        }
    });
    let _: ronin_mesh::api::Ack = cb
        .post(
            &format!("/api/pair/{}/decision", j.session),
            &json!({ "accept": false }),
        )
        .unwrap();
    wait_until("alpha learns of the refusal", Duration::from_secs(10), || {
        let va: PairingView = ca.get("/api/pair").unwrap();
        va.sessions.iter().any(|s| s.id == a_session && s.phase == "rejected")
    });
    assert!(a.state().peers.is_empty() && b.state().peers.is_empty());
    // The CLI refuses when the typed digits differ.
    let inv: InvitationView = ca.post("/api/pair/invite", &json!({})).unwrap();
    let out = Command::new(exe())
        .args([
            "--home",
            b.home.to_str().unwrap(),
            "pair",
            "join",
            &inv.code,
            "--addr",
            &a.sync_addr(),
            "--no-wait",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let out = Command::new(exe())
        .args(["--home", b.home.to_str().unwrap(), "pair", "confirm", "000 000"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    // (One time in a million the real string is 000 000; then this check does not apply.)
    if !text.contains("Digits match") {
        assert_eq!(out.status.code(), Some(3), "{text}");
        assert!(text.contains("differ"), "{text}");
    }
    a.stop();
    b.stop();
}
