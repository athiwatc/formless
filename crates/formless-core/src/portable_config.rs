//! The structured config portion of a formless.all/1 bundle (SPEC §15).
use super::Config;
use serde_json::Value;
use std::collections::HashSet;

/// Use the same notice for API bundles and the CLI, including exports with
/// no omitted values. Command lines are arbitrary programs, not key maps.
pub const EXPORT_REVIEW_NOTICE: &str = concat!(
    "Keep this file private. Before sharing, review mcp.servers.*.command, ",
    "mcp.servers.*.args, mcp.servers.*.url and other free-form settings ",
    "and content. They can still contain credentials."
);

/// Only field names belong in a fill-in hint. Do not print arbitrary map
/// keys as if they were trusted paths; '*' denotes an unnamed entry.
fn label(key: &str) -> &str {
    if !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        key
    } else {
        "*"
    }
}

#[derive(Default)]
struct Omissions<'a> {
    // On import, only report known empty fields also marked by the writer.
    // Never return strings from the bundle's free-form 'blanked' list.
    claimed: Option<HashSet<&'a str>>,
    paths: Vec<String>,
}

impl Omissions<'_> {
    fn field(&mut self, value: &mut Value, path: String) {
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    self.field(child, format!("{path}.{}", label(key)));
                }
            }
            Value::String(text) => {
                if let Some(claimed) = &self.claimed {
                    if text.is_empty() && claimed.contains(path.as_str()) {
                        self.paths.push(path);
                    }
                } else if !text.is_empty() {
                    *text = String::new();
                    self.paths.push(path);
                }
            }
            _ => {}
        }
    }

    fn endpoint(&mut self, value: &mut Value, path: String) {
        // Keep ordinary endpoints, not user information or arbitrary URL
        // parameters. Never print the address or include parse failures.
        if value.as_str().is_some_and(|s| {
            reqwest::Url::parse(s).ok().is_none_or(|url| {
                !url.username().is_empty()
                    || url.password().is_some()
                    || url.query().is_some()
                    || url.fragment().is_some()
            })
        }) {
            self.field(value, path);
        }
    }

    fn provider(&mut self, provider: &mut Value, path: &str) {
        for key in ["extra_headers", "query_params"] {
            self.field(&mut provider[key], format!("{path}.{key}"));
        }
        for key in ["base_url", "proxy"] {
            self.endpoint(&mut provider[key], format!("{path}.{key}"));
        }
        let auth = &mut provider["auth"];
        // Keep the previous token_url omission, and cover both parameter
        // maps regardless of what each provider calls its parameters.
        for key in ["token_url", "extra_token_params", "extra_authorize_params"] {
            self.field(&mut auth[key], format!("{path}.auth.{key}"));
        }
        // A blank revocation_url is skipped when the typed import config
        // is serialized. Restore it only on this temporary report copy.
        if self.claimed.is_some() && auth.get("revocation_url").is_none() {
            auth["revocation_url"] = Value::String(String::new());
        }
        for key in ["authorize_url", "revocation_url"] {
            if let Some(value) = auth.get_mut(key) {
                self.endpoint(value, format!("{path}.auth.{key}"));
            }
        }
    }

    fn visit(&mut self, cfg: &mut Value) {
        self.provider(&mut cfg["provider"], "provider");
        if let Some(providers) = cfg["providers"].as_object_mut() {
            for (name, p) in providers {
                self.provider(p, &format!("providers.{}", label(name)));
            }
        }
        if let Some(servers) = cfg["mcp"]["servers"].as_object_mut() {
            for (name, server) in servers {
                let path = format!("mcp.servers.{}", label(name));
                for key in ["env", "headers", "oauth_client_id"] {
                    self.field(&mut server[key], format!("{path}.{key}"));
                }
                self.endpoint(&mut server["url"], format!("{path}.url"));
            }
        }
    }
}

impl Config {
    /// Copy the portable settings, omitting machine-local voice commands
    /// and the known structured values enumerated above. Not a content scan.
    pub fn portable(&self) -> (Value, Vec<String>) {
        let mut config = serde_json::to_value(self).unwrap_or_default();
        if let Some(map) = config.as_object_mut() {
            map.remove("voice");
        }
        let mut omissions = Omissions::default();
        omissions.visit(&mut config);
        (config, omissions.paths)
    }

    pub(crate) fn portable_fill_ins(&self, blanked: &Value) -> Vec<String> {
        let Some(paths) = blanked.as_array().filter(|p| !p.is_empty()) else {
            return Vec::new();
        };
        let mut omissions = Omissions {
            claimed: Some(paths.iter().filter_map(Value::as_str).collect()),
            paths: Vec::new(),
        };
        omissions.visit(&mut serde_json::to_value(self).unwrap_or_default());
        omissions.paths
    }
}

pub(crate) fn skipped_local_config(config: &Value) -> Vec<&'static str> {
    [
        (
            "provider",
            "provider: the default provider must be configured locally",
        ),
        (
            "hooks",
            "hooks: local commands require review on this machine",
        ),
        ("security", "security: trust settings are machine-specific"),
        ("relay", "relay: connection settings are managed locally"),
    ]
    .into_iter()
    .filter_map(|(field, reason)| config.get(field).map(|_| reason))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::McpServerCfg;
    use serde_json::json;

    #[test]
    fn portable_config_omits_nested_values_and_reports_only_known_empty_paths() {
        let mut cfg = Config::default();
        cfg.provider.model = "example".into();
        cfg.provider.auth.revocation_url =
            "https://example.invalid/revoke?variant=fixture-nine".into();
        cfg.provider.base_url = "https://example.invalid/v1".into();
        cfg.provider
            .auth
            .extra_token_params
            .insert("client_secret".into(), "fixture-one".into());
        cfg.provider
            .auth
            .extra_authorize_params
            .insert("audience".into(), "fixture-two".into());
        cfg.provider
            .query_params
            .insert("version".into(), "fixture-three".into());
        cfg.provider
            .extra_headers
            .insert("X-Header".into(), "fixture-four".into());
        cfg.providers.insert("other".into(), cfg.provider.clone());
        let mut server = McpServerCfg {
            command: "example".into(),
            args: vec!["--example".into()],
            url: "https://example.invalid/path?version=fixture-five".into(),
            oauth_client_id: Some("fixture-six".into()),
            ..Default::default()
        };
        server.env.insert("VALUE".into(), "fixture-seven".into());
        server
            .headers
            .insert("X-Other".into(), "fixture-eight".into());
        cfg.mcp.servers.insert("files".into(), server);
        let (v, fields) = cfg.portable();
        assert!(!v.to_string().contains("fixture-"));
        assert!(!json!(fields).to_string().contains("fixture-"));
        assert_eq!(v["provider"]["model"], "example");
        assert_eq!(
            v["providers"]["other"]["base_url"],
            "https://example.invalid/v1"
        );
        assert_eq!(v["mcp"]["servers"]["files"]["args"], json!(["--example"]));
        for name in ["command", "args", "url"] {
            assert!(EXPORT_REVIEW_NOTICE.contains(&format!("mcp.servers.*.{name}")));
        }
        for p in ["provider", "providers.other"] {
            for key in [
                "auth.revocation_url",
                "auth.extra_token_params.client_secret",
                "auth.extra_authorize_params.audience",
                "query_params.version",
                "extra_headers.X-Header",
            ] {
                assert!(fields.contains(&format!("{p}.{key}")));
            }
        }
        for key in ["env.VALUE", "headers.X-Other", "oauth_client_id", "url"] {
            assert!(fields.contains(&format!("mcp.servers.files.{key}")));
        }
        assert_eq!(fields.len(), 14);
        assert_eq!(skipped_local_config(&v).len(), 4);
        let incoming: Config = serde_json::from_value(v).unwrap();
        let mut claimed = fields.clone();
        claimed.push("not a field".into());
        assert_eq!(incoming.portable_fill_ins(&json!(claimed)), fields);
        assert!(cfg.portable_fill_ins(&json!(fields)).is_empty());
    }
}
