use formless_core::{Config, Paths};
use serde_json::Value;
use std::process::Command;

struct Fixture {
    _root: tempfile::TempDir,
    paths: Paths,
}

impl Fixture {
    fn new(relay_enabled: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::from_dirs(root.path().join("data"), root.path().join("config")).unwrap();
        let mut config = Config::default();
        config.provider.model = "file-model".into();
        config.security.secure = false;
        config.relay.enabled = relay_enabled;
        config.relay.url = "wss://relay.example.invalid".into();
        config.save(&paths).unwrap();
        Self { _root: root, paths }
    }

    fn command(&self, args: &[&str]) -> std::process::Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_formless"));
        command.env_clear();
        for key in ["PATH", "HOME", "SystemRoot", "WINDIR", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command
            .args(args)
            .env("FORMLESS_DATA_DIR", &self.paths.data_dir)
            .env("FORMLESS_CONFIG_DIR", &self.paths.config_dir)
            .env("FORMLESS_RELAY_SECRET", "synthetic-pairing-secret")
            .env("FORMLESS_MODEL", "environment-model")
            .env("FORMLESS_SECURE", "1")
            .output()
            .unwrap()
    }

    fn assert_file_values(&self, relay_enabled: bool) {
        let persisted = Config::load_file_only(&self.paths).unwrap();
        assert_eq!(persisted.provider.model, "file-model");
        assert!(!persisted.security.secure);
        assert_eq!(persisted.relay.enabled, relay_enabled);
        assert_eq!(persisted.relay.url, "wss://relay.example.invalid");
    }

    fn assert_effective_overrides(&self) {
        let output = self.command(&["config", "list", "--json"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let values: Value = serde_json::from_slice(&output.stdout).unwrap();
        let settings = &values["settings"];
        assert_eq!(settings["provider.model"]["effective"], "environment-model");
        assert_eq!(settings["security.secure"]["effective"], true);

        let status = self.command(&["relay", "status", "--json"]);
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
        let status: Value = serde_json::from_slice(&status.stdout).unwrap();
        assert_eq!(status["daemon_running"], false);
    }
}

#[test]
fn relay_enable_keeps_environment_overrides_out_of_config_file() {
    let fixture = Fixture::new(false);
    let output = fixture.command(&["relay", "enable"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("daemon:     not running"));

    fixture.assert_file_values(true);
    fixture.assert_effective_overrides();
}

#[test]
fn relay_disable_keeps_environment_overrides_out_of_config_file() {
    let fixture = Fixture::new(true);
    let output = fixture.command(&["relay", "disable"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    fixture.assert_file_values(false);
    fixture.assert_effective_overrides();
}
