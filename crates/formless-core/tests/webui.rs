//! Opt-in localhost web UI (SPEC §12): static shell and Host checks.
#![cfg(unix)]

use formless_core::{Config, Paths};
use formless_protocol::Request;
use std::sync::Arc;

#[tokio::test(flavor = "multi_thread")]
async fn local_web_ui_serves_its_shell_only_for_allowed_hosts() {
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let base = std::path::PathBuf::from(format!("/tmp/fl-web-{short}"));
    let paths = Paths {
        data_dir: base.join("d"),
        config_dir: base.join("c"),
        profile: format!("test-web-{short}"),
    };
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    Config::default().save(&paths).unwrap();
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let r = daemon
        .handle(Request::StartWebUi { port: None })
        .await
        .unwrap();
    let port = r["port"].as_u64().unwrap();
    let origin = format!("http://127.0.0.1:{port}");
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // The page: served with the CSP and the local-mode marker.
    let page = http.get(format!("{origin}/")).send().await.unwrap();
    assert_eq!(page.status(), 200);
    assert!(page.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .contains("default-src 'none'"));
    assert!(page.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .contains("media-src blob:"));
    assert!(page.text().await.unwrap().contains("formless-local"));
    // The installable shell: manifest, service worker and icons.
    for (path, kind) in [
        ("/manifest.webmanifest", "application/manifest+json"),
        ("/sw.js", "text/javascript"),
        ("/locale-policy.js", "text/javascript"),
        ("/transport.mjs", "text/javascript"),
        ("/icon-192.png", "image/png"),
        ("/icon-maskable-192.png", "image/png"),
        ("/icon-maskable-512.png", "image/png"),
    ] {
        let r = http.get(format!("{origin}{path}")).send().await.unwrap();
        assert_eq!(r.status(), 200, "{path}");
        assert_eq!(r.headers()["content-type"], kind, "{path}");
        if path == "/transport.mjs" {
            assert!(r
                .text()
                .await
                .unwrap()
                .contains("export class WireEndpoint"));
        }
    }
    let manifest = http
        .get(format!("{origin}/manifest.webmanifest"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let icons = serde_json::from_str::<serde_json::Value>(&manifest).unwrap();
    let icons = icons["icons"].as_array().unwrap();
    assert!(icons
        .iter()
        .any(|icon| { icon["src"] == "icon-192.png" && icon["purpose"] == "any" }));
    assert!(icons
        .iter()
        .any(|icon| { icon["src"] == "icon-512.png" && icon["purpose"] == "any" }));
    assert!(icons
        .iter()
        .any(|icon| { icon["src"] == "icon-maskable-192.png" && icon["purpose"] == "maskable" }));
    assert!(icons
        .iter()
        .any(|icon| { icon["src"] == "icon-maskable-512.png" && icon["purpose"] == "maskable" }));
    let csp = http
        .get(format!("{origin}/"))
        .send()
        .await
        .unwrap()
        .headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .to_string();
    assert!(csp.contains("manifest-src 'self'") && csp.contains("worker-src 'self'"));
    assert!(csp.contains("img-src 'self' data: blob:"));
    // DNS rebinding: another Host name is refused.
    let rebound = http
        .get(format!("{origin}/"))
        .header("host", "evil.example:80")
        .send()
        .await
        .unwrap();
    assert_eq!(rebound.status(), 403);

    let stopped = daemon.handle(Request::StopWebUi).await.unwrap();
    assert_eq!(stopped["stopped"], true);
    drop(daemon);
    std::fs::remove_dir_all(base).unwrap();
}
