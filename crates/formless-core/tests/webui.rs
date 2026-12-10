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
    let build_id = page.headers()["x-formless-build-id"]
        .to_str()
        .unwrap()
        .to_string();
    let page_text = page.text().await.unwrap();
    assert!(page_text.contains("formless-local"));
    assert!(page_text.contains(&format!("name=\"formless-build\" content=\"{build_id}\"")));
    for asset in [
        "manifest.webmanifest",
        "icon-192.png",
        "app.css",
        "locale-policy.js",
        "app.js",
    ] {
        assert!(page_text.contains(&format!("{asset}?v={build_id}")));
    }
    // The installable shell: manifest, service worker and icons.
    for (path, kind) in [
        ("/manifest.webmanifest", "application/manifest+json"),
        ("/sw.js", "text/javascript"),
        ("/locale-policy.js", "text/javascript"),
        ("/app.js", "text/javascript"),
        ("/transport.mjs", "text/javascript"),
        ("/icon-192.png", "image/png"),
        ("/icon-maskable-192.png", "image/png"),
        ("/icon-maskable-512.png", "image/png"),
    ] {
        let r = http.get(format!("{origin}{path}")).send().await.unwrap();
        assert_eq!(r.status(), 200, "{path}");
        assert_eq!(r.headers()["content-type"], kind, "{path}");
        assert_eq!(r.headers()["x-formless-build-id"], build_id, "{path}");
        if path != "/vendor/mermaid.min.js" {
            assert_eq!(r.headers()["cache-control"], "no-cache", "{path}");
        }
        if path == "/sw.js" || path == "/transport.mjs" {
            let body = r.text().await.unwrap();
            if path == "/sw.js" {
                assert!(body.contains(&format!("const BUILD_ID = \"{build_id}\"")));
                assert!(body.contains("const CACHE_PREFIX = \"formless-shell-\""));
                assert!(body.contains("const CACHE = CACHE_PREFIX + BUILD_ID"));
            }
            if path == "/transport.mjs" {
                assert!(body.contains("export class WireEndpoint"));
            }
        }
    }
    for path in [
        "/app.js",
        "/locale-policy.js",
        "/transport.mjs",
        "/app.css",
        "/manifest.webmanifest",
        "/icon-192.png",
        "/icon-512.png",
    ] {
        let r = http
            .get(format!("{origin}{path}?v={build_id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{path}");
        assert_eq!(r.headers()["x-formless-build-id"], build_id, "{path}");
        assert_eq!(
            r.headers()["cache-control"],
            "public, max-age=31536000, immutable",
            "{path}"
        );
    }
    for path in [
        "/app.js",
        "/locale-policy.js",
        "/manifest.webmanifest",
        "/icon-192.png",
    ] {
        let stale = http
            .get(format!("{origin}{path}?v=older-build"))
            .send()
            .await
            .unwrap();
        assert_eq!(stale.status(), 404, "{path}");
        assert_eq!(stale.headers()["cache-control"], "no-cache", "{path}");
    }
    let legacy_mermaid = http
        .get(format!("{origin}/vendor/mermaid.min.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(legacy_mermaid.status(), 200);
    assert_eq!(legacy_mermaid.headers()["cache-control"], "no-cache");
    let mermaid = http
        .get(format!("{origin}/vendor/mermaid.min.js?v={build_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(mermaid.status(), 200);
    assert_eq!(mermaid.headers()["x-formless-build-id"], build_id);
    assert_eq!(
        mermaid.headers()["cache-control"],
        "public, max-age=31536000, immutable"
    );
    let stale_mermaid = http
        .get(format!("{origin}/vendor/mermaid.min.js?v=older-build"))
        .send()
        .await
        .unwrap();
    assert_eq!(stale_mermaid.status(), 404);
    assert_eq!(stale_mermaid.headers()["cache-control"], "no-cache");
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
    assert!(icons.iter().any(|icon| {
        icon["src"] == format!("icon-192.png?v={build_id}") && icon["purpose"] == "any"
    }));
    assert!(icons.iter().any(|icon| {
        icon["src"] == format!("icon-512.png?v={build_id}") && icon["purpose"] == "any"
    }));
    assert!(icons.iter().any(|icon| {
        icon["src"] == format!("icon-maskable-192.png?v={build_id}")
            && icon["purpose"] == "maskable"
    }));
    assert!(icons.iter().any(|icon| {
        icon["src"] == format!("icon-maskable-512.png?v={build_id}")
            && icon["purpose"] == "maskable"
    }));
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
