use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

use crate::{config, profile_lock::MaintenanceGuard, Config, Paths, Store};

#[derive(Debug, Clone, Copy, Default)]
pub struct CloneOptions {
    pub config_only: bool,
    pub without_sessions: bool,
}

struct StoredCredentials {
    api_key: Option<String>,
    relay_secret: Option<String>,
    provider_keys: Vec<(String, String)>,
    oauth_tokens: Vec<(config::AuthCfg, crate::auth::OAuthTokens)>,
}

fn stored_credentials(paths: &Paths) -> Result<StoredCredentials> {
    let file_config = Config::load_file_only(paths)?;
    let mut oauth_tokens = Vec::new();
    let mut seen_token_files = std::collections::HashSet::new();
    for auth in std::iter::once(file_config.provider.auth.clone()).chain(
        file_config
            .providers
            .values()
            .map(|provider| provider.auth.clone()),
    ) {
        if !seen_token_files.insert(crate::auth::oauth_tokens_file(paths, &auth)) {
            continue;
        }
        if let Some(tokens) = crate::auth::load_oauth_tokens(paths, &auth) {
            oauth_tokens.push((auth, tokens));
        }
    }
    Ok(StoredCredentials {
        api_key: config::stored_api_key(paths),
        relay_secret: config::stored_relay_secret(paths),
        provider_keys: config::stored_provider_keys(paths)?,
        oauth_tokens,
    })
}

fn validate_transfer(
    source: &Paths,
    destination: &Paths,
    source_guard: &MaintenanceGuard,
    destination_guard: &MaintenanceGuard,
) -> Result<()> {
    anyhow::ensure!(
        source.profile != destination.profile,
        "source and destination profiles must be different"
    );
    anyhow::ensure!(
        destination.profile != "default",
        "the default profile can't be replaced or renamed"
    );
    source.validate_cleanup_namespace()?;
    destination.validate_profile_namespace()?;
    anyhow::ensure!(
        source_guard.covers(source)? && destination_guard.covers(destination)?,
        "profile transfer paths are outside the frozen namespace"
    );
    Ok(())
}

fn ensure_destination_absent(destination: &Paths) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for path in [&destination.data_dir, &destination.config_dir] {
        if !seen.insert(path) {
            continue;
        }
        match std::fs::symlink_metadata(path) {
            Ok(_) => anyhow::bail!(
                "profile destination already exists at {path:?}; existing files are preserved"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| "inspect profile destination"),
        }
    }
    Ok(())
}

fn create_private_profile_directory(path: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    Ok(())
}

fn ensure_profile_parent(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(()),
        Ok(_) => anyhow::bail!("profile parent is not a real directory: {path:?}"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match create_private_profile_directory(path) {
                Ok(()) => Ok(()),
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists) =>
                {
                    let metadata = std::fs::symlink_metadata(path)?;
                    anyhow::ensure!(
                        metadata.is_dir() && !metadata.file_type().is_symlink(),
                        "profile parent is not a real directory: {path:?}"
                    );
                    Ok(())
                }
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error).with_context(|| format!("inspect profile parent {path:?}")),
    }
}

fn copy_profile_directory(
    source: &Path,
    destination: &Path,
    config_root: bool,
    default_source: bool,
) -> Result<()> {
    fn copy_entries(
        source: &Path,
        destination: &Path,
        relative: &Path,
        config_root: bool,
        default_source: bool,
    ) -> Result<()> {
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            let name = entry.file_name();
            let name_text = name.to_string_lossy();
            if name_text.starts_with(".formless-profile-stage-") {
                continue;
            }
            if relative.as_os_str().is_empty() {
                if (default_source && name_text == "profiles")
                    || (config_root
                        && (matches!(name_text.as_ref(), "api_key" | "relay_secret")
                            || name_text.starts_with("provider-key-")
                            || name_text.starts_with("oauth_tokens-")))
                    || matches!(
                        name_text.as_ref(),
                        "daemon.sock" | "daemon.log" | "daemon.lock"
                    )
                {
                    continue;
                }
            }
            let from = entry.path();
            let to = destination.join(&name);
            let metadata = std::fs::symlink_metadata(&from)?;
            anyhow::ensure!(
                !metadata.file_type().is_symlink(),
                "profile clone refuses linked entry {from:?}; source files were preserved"
            );
            if metadata.is_dir() {
                std::fs::create_dir(&to)?;
                copy_entries(
                    &from,
                    &to,
                    &relative.join(&name),
                    config_root,
                    default_source,
                )?;
                std::fs::set_permissions(&to, metadata.permissions())?;
            } else if metadata.is_file() {
                std::fs::copy(&from, &to).with_context(|| format!("copy profile file {from:?}"))?;
            } else {
                anyhow::bail!("profile clone refuses unsupported entry {from:?}");
            }
        }
        Ok(())
    }

    match std::fs::symlink_metadata(source) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("inspect profile directory {source:?}"))
        }
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            anyhow::bail!("profile source {source:?} is not a real directory")
        }
        Ok(_) => {}
    }
    copy_entries(
        source,
        destination,
        Path::new(""),
        config_root,
        default_source,
    )
}

fn remove_profile_directories(paths: &[PathBuf]) -> Result<()> {
    let mut errors = Vec::new();
    for path in paths.iter().rev() {
        if let Err(error) = std::fs::remove_dir_all(path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                errors.push(format!("{}: {error}", path.display()));
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        anyhow::bail!(
            "failed to remove profile directories: {}",
            errors.join("; ")
        )
    }
}

fn copy_profile_trees(
    source: &Paths,
    destination: &Paths,
    config_only: bool,
) -> Result<Vec<PathBuf>> {
    if config_only && source.data_dir == source.config_dir {
        anyhow::bail!("--config-only requires separate data and config directories");
    }
    let pairs = if config_only {
        vec![(&source.config_dir, &destination.config_dir, true)]
    } else if source.data_dir == source.config_dir {
        vec![(&source.data_dir, &destination.data_dir, true)]
    } else {
        vec![
            (&source.data_dir, &destination.data_dir, false),
            (&source.config_dir, &destination.config_dir, true),
        ]
    };
    let mut stages = Vec::new();
    let mut installed = Vec::new();
    let operation = (|| -> Result<()> {
        for (_, target, _) in &pairs {
            let parent = target
                .parent()
                .context("profile destination has no parent directory")?;
            ensure_profile_parent(parent)?;
            let staging_root =
                parent.join(format!(".formless-profile-stage-{}", uuid::Uuid::now_v7()));
            create_private_profile_directory(&staging_root)?;
            let content = staging_root.join("content");
            create_private_profile_directory(&content)?;
            stages.push((staging_root, content, (*target).clone()));
        }
        for ((from, _, config_root), (_, content, _)) in pairs.iter().zip(stages.iter()) {
            copy_profile_directory(from, content, *config_root, source.profile == "default")?;
        }
        if let Some((_, content, _)) = stages
            .iter()
            .find(|(_, _, target)| *target == destination.config_dir)
        {
            let config_file = content.join("config.toml");
            if !config_file.exists() {
                std::fs::write(config_file, "")?;
            }
        }
        for (_, content, target) in &stages {
            std::fs::rename(content, target)
                .with_context(|| format!("install cloned profile at {target:?}"))?;
            installed.push(target.clone());
        }
        Ok(())
    })();
    if let Err(error) = operation {
        let mut cleanup_errors = Vec::new();
        if let Err(cleanup) = remove_profile_directories(&installed) {
            cleanup_errors.push(format!("destination: {cleanup:#}"));
        }
        let stage_roots = stages
            .iter()
            .map(|(root, _, _)| root.clone())
            .collect::<Vec<_>>();
        if let Err(cleanup) = remove_profile_directories(&stage_roots) {
            cleanup_errors.push(format!("staging: {cleanup:#}"));
        }
        if !cleanup_errors.is_empty() {
            return Err(error.context(format!(
                "profile clone cleanup was incomplete: {}",
                cleanup_errors.join("; ")
            )));
        }
        return Err(error);
    }
    let stage_roots = stages
        .iter()
        .map(|(root, _, _)| root.clone())
        .collect::<Vec<_>>();
    if let Err(error) = remove_profile_directories(&stage_roots) {
        let destination_cleanup = remove_profile_directories(&installed);
        return Err(error).context(format!(
            "profile clone staging cleanup failed; destination cleanup: {}",
            destination_cleanup
                .err()
                .map(|error| format!("incomplete: {error:#}"))
                .unwrap_or_else(|| "complete".into())
        ));
    }
    Ok(installed)
}

fn rebase_copied_artifacts(source: &Paths, destination: &Paths) -> Result<()> {
    if !destination.db_file().exists() {
        return Ok(());
    }
    Store::open(&destination.db_file())?.rebase_artifact_paths(
        &source.data_dir.join("artifacts"),
        &destination.data_dir.join("artifacts"),
    )?;
    Ok(())
}

fn write_credentials(
    paths: &Paths,
    credentials: &StoredCredentials,
    rotate_relay: bool,
) -> Result<()> {
    if let Some(key) = credentials.api_key.as_deref() {
        config::save_api_key(paths, key)?;
    }
    for (name, key) in &credentials.provider_keys {
        config::save_provider_key(paths, name, key)?;
    }
    for (auth, tokens) in &credentials.oauth_tokens {
        crate::auth::save_oauth_tokens(paths, auth, tokens)?;
    }
    if rotate_relay {
        let secret = config::generate_relay_secret();
        config::save_relay_secret(paths, &secret)?;
    } else if let Some(secret) = credentials.relay_secret.as_deref() {
        config::save_relay_secret(paths, secret)?;
    }
    Ok(())
}

fn delete_transfer_credentials(
    paths: &Paths,
    credentials: &StoredCredentials,
    relay: bool,
) -> Vec<String> {
    let mut errors = Vec::new();
    if credentials.api_key.is_some() {
        config::delete_api_key(paths);
        if config::stored_api_key(paths).is_some() {
            errors.push("default API key remains in the destination store".into());
        }
    }
    if relay {
        config::delete_relay_secret(paths);
        if config::stored_relay_secret(paths).is_some() {
            errors.push("relay secret remains in the destination store".into());
        }
    }
    for (name, _) in &credentials.provider_keys {
        errors.extend(
            crate::auth::delete_named_secret(paths, &format!("provider-key-{name}"))
                .into_iter()
                .map(|error| format!("provider {name:?}: {error}")),
        );
    }
    for (auth, _) in &credentials.oauth_tokens {
        errors.extend(
            crate::auth::delete_oauth_tokens(paths, auth)
                .into_iter()
                .map(|error| format!("OAuth token store: {error}")),
        );
    }
    errors
}

pub fn clone_profile(
    source: &Paths,
    destination: &Paths,
    options: CloneOptions,
    source_guard: &MaintenanceGuard,
    destination_guard: &MaintenanceGuard,
) -> Result<()> {
    anyhow::ensure!(
        !options.config_only || !options.without_sessions,
        "--config-only and --without-sessions cannot be combined"
    );
    validate_transfer(source, destination, source_guard, destination_guard)?;
    ensure_destination_absent(destination)?;
    let credentials = stored_credentials(source)?;
    let installed = copy_profile_trees(source, destination, options.config_only)?;
    let result = (|| -> Result<()> {
        rebase_copied_artifacts(source, destination)?;
        if options.without_sessions && destination.db_file().exists() {
            Store::open(&destination.db_file())?.delete_all_sessions()?;
        }
        write_credentials(destination, &credentials, true)
    })();
    if let Err(error) = result {
        let credential_cleanup = delete_transfer_credentials(destination, &credentials, true);
        let mut cleanup_errors = Vec::new();
        if !credential_cleanup.is_empty() {
            cleanup_errors.push(format!("credentials: {}", credential_cleanup.join("; ")));
        }
        if let Err(cleanup) = remove_profile_directories(&installed) {
            cleanup_errors.push(format!("destination directories: {cleanup:#}"));
        }
        if !cleanup_errors.is_empty() {
            return Err(error.context(format!(
                "profile clone failed and rollback was incomplete: {}",
                cleanup_errors.join("; ")
            )));
        }
        return Err(error);
    }
    Ok(())
}

fn move_profile_directories(
    source: &Paths,
    destination: &Paths,
) -> Result<Vec<(PathBuf, PathBuf)>> {
    let mut moves = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (from, to) in [
        (&source.data_dir, &destination.data_dir),
        (&source.config_dir, &destination.config_dir),
    ] {
        if !seen.insert(from.clone()) {
            continue;
        }
        match std::fs::symlink_metadata(from) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("inspect profile path {from:?}"))
            }
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                anyhow::bail!("profile source {from:?} is not a real directory")
            }
            Ok(_) => moves.push((from.clone(), to.clone())),
        }
    }
    anyhow::ensure!(
        !moves.is_empty(),
        "profile has no data or config directory to rename"
    );
    let mut moved = Vec::new();
    for (from, to) in &moves {
        if let Err(error) = std::fs::rename(from, to) {
            if let Err(rollback) = rollback_profile_directories(&moved) {
                return Err(error).context(format!(
                    "profile rename rollback failed: {rollback:#}; inspect both profile directories before retrying"
                ));
            }
            return Err(error).with_context(|| format!("rename profile directory {from:?}"));
        }
        moved.push((from.clone(), to.clone()));
    }
    Ok(moved)
}

fn rollback_profile_directories(moved: &[(PathBuf, PathBuf)]) -> Result<()> {
    let mut errors = Vec::new();
    for (from, to) in moved.iter().rev() {
        if let Err(error) = std::fs::rename(to, from) {
            errors.push(format!("{}: {error}", from.display()));
        }
    }
    if !errors.is_empty() {
        anyhow::bail!(
            "failed to restore profile directories: {}",
            errors.join("; ")
        );
    }
    Ok(())
}

fn delete_old_credentials(paths: &Paths, credentials: &StoredCredentials) {
    if credentials.api_key.is_some() {
        config::delete_api_key(paths);
        if config::stored_api_key(paths).is_some() {
            tracing::warn!("could not fully remove renamed default API credential");
        }
    }
    if credentials.relay_secret.is_some() {
        config::delete_relay_secret(paths);
        if config::stored_relay_secret(paths).is_some() {
            tracing::warn!("could not fully remove renamed relay credential");
        }
    }
    for (name, _) in &credentials.provider_keys {
        let errors = crate::auth::delete_named_secret(paths, &format!("provider-key-{name}"));
        if !errors.is_empty() {
            tracing::warn!("could not fully remove renamed provider credential {name:?}");
        }
    }
    for (auth, _) in &credentials.oauth_tokens {
        let errors = crate::auth::delete_oauth_tokens(paths, auth);
        if !errors.is_empty() {
            tracing::warn!("could not fully remove renamed OAuth credential");
        }
    }
}

pub fn rename_profile(
    source: &Paths,
    destination: &Paths,
    source_guard: &MaintenanceGuard,
    destination_guard: &MaintenanceGuard,
) -> Result<()> {
    anyhow::ensure!(
        source.profile != "default",
        "the default profile can't be renamed"
    );
    validate_transfer(source, destination, source_guard, destination_guard)?;
    ensure_destination_absent(destination)?;
    let credentials = stored_credentials(source)?;
    let moved = move_profile_directories(source, destination)?;
    let result = write_credentials(destination, &credentials, false);
    if let Err(error) = result {
        if let Err(rollback) = rollback_profile_directories(&moved) {
            return Err(error.context(format!(
                "profile data rollback failed: {rollback:#}; inspect both profile directories before retrying"
            )));
        }
        let credential_cleanup = delete_transfer_credentials(destination, &credentials, false);
        if !credential_cleanup.is_empty() {
            return Err(error.context(format!(
                "profile data was restored but destination credential cleanup was incomplete: {}",
                credential_cleanup.join("; ")
            )));
        }
        return Err(error);
    }
    delete_old_credentials(source, &credentials);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex, Once},
        time::Duration,
    };

    #[derive(Default)]
    struct SharedMockBuilder(
        Mutex<HashMap<(Option<String>, String, String), Arc<keyring::mock::MockCredential>>>,
    );

    struct SharedMockCredential(Arc<keyring::mock::MockCredential>);

    impl keyring::credential::CredentialApi for SharedMockCredential {
        fn set_secret(&self, secret: &[u8]) -> keyring::Result<()> {
            keyring::credential::CredentialApi::set_secret(self.0.as_ref(), secret)
        }

        fn get_secret(&self) -> keyring::Result<Vec<u8>> {
            keyring::credential::CredentialApi::get_secret(self.0.as_ref())
        }

        fn delete_credential(&self) -> keyring::Result<()> {
            keyring::credential::CredentialApi::delete_credential(self.0.as_ref())
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    impl keyring::credential::CredentialBuilderApi for SharedMockBuilder {
        fn build(
            &self,
            target: Option<&str>,
            service: &str,
            user: &str,
        ) -> keyring::Result<Box<keyring::credential::Credential>> {
            let credential = self
                .0
                .lock()
                .unwrap()
                .entry((target.map(str::to_string), service.into(), user.into()))
                .or_default()
                .clone();
            Ok(Box::new(SharedMockCredential(credential)))
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn persistence(&self) -> keyring::credential::CredentialPersistence {
            keyring::credential::CredentialPersistence::UntilDelete
        }
    }

    fn install_mock_keyring() {
        static MOCK: Once = Once::new();
        MOCK.call_once(|| {
            keyring::set_default_credential_builder(Box::<SharedMockBuilder>::default())
        });
    }

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "formless-profile-transfer-{}",
                uuid::Uuid::now_v7()
            ));
            std::fs::create_dir_all(&root).unwrap();
            Self(root)
        }

        fn base(&self) -> Paths {
            Paths::from_dirs(self.0.join("data"), self.0.join("config")).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn clone_default(source: &Paths, destination: &Paths, options: CloneOptions) -> Result<()> {
        let gate = crate::profile_lock::ProfileLock::maintenance(source, Duration::from_secs(5))?;
        let guard = gate.freeze()?;
        clone_profile(source, destination, options, &guard, &guard)
    }

    fn remove_if_present(path: impl AsRef<Path>) -> std::io::Result<()> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    #[tokio::test]
    async fn default_clone_rekeys_stored_credentials_excludes_nested_profiles_and_runs() {
        let _env = crate::credential_env::EnvGuard::isolated();
        install_mock_keyring();
        std::env::set_var("FORMLESS_API_KEY", "synthetic-environment-key");
        let fixture = Fixture::new();
        let source = fixture.base();
        let destination = source.named("scratch").unwrap();
        std::fs::create_dir_all(&source.data_dir).unwrap();
        std::fs::create_dir_all(&source.config_dir).unwrap();
        std::fs::write(source.data_dir.join("fixture.txt"), "default state").unwrap();
        let nested = source.data_dir.join("profiles/existing");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("config.toml"), "").unwrap();
        std::fs::create_dir_all(source.config_dir.join("profiles/existing")).unwrap();
        std::fs::write(source.config_dir.join("profiles/existing/config.toml"), "").unwrap();
        let nested_stage = source
            .data_dir
            .join("fixture-data/.formless-profile-stage-stale/content");
        std::fs::create_dir_all(&nested_stage).unwrap();
        std::fs::write(nested_stage.join("partial.txt"), "partial").unwrap();

        let mut config = Config::default();
        let mut provider = crate::config::ProviderCfg::default();
        provider.auth.token_url = "https://auth.invalid/token".into();
        provider.auth.client_id = "synthetic-client".into();
        config.providers.insert("synthetic".into(), provider);
        config.save(&source).unwrap();
        let auth = Config::load_file_only(&source).unwrap().providers["synthetic"]
            .auth
            .clone();

        config::save_api_key(&source, "synthetic-default-key").unwrap();
        config::save_provider_key(&source, "synthetic", "synthetic-named-key").unwrap();
        let tokens = crate::auth::OAuthTokens {
            access_token: "synthetic-access-token".into(),
            refresh_token: Some("synthetic-refresh-token".into()),
            expires_at: None,
            token_type: "Bearer".into(),
            scope: Some("profile".into()),
        };
        crate::auth::save_oauth_tokens(&source, &auth, &tokens).unwrap();
        config::save_relay_secret(&source, "synthetic-source-relay-secret").unwrap();
        for path in [
            source.key_fallback_file(),
            source.config_dir.join("provider-key-synthetic.json"),
            crate::auth::oauth_tokens_file(&source, &auth),
        ] {
            remove_if_present(path).unwrap();
        }

        clone_default(&source, &destination, CloneOptions::default()).unwrap();
        assert_eq!(
            std::fs::read_to_string(destination.data_dir.join("fixture.txt")).unwrap(),
            "default state"
        );
        assert!(!destination.data_dir.join("profiles").exists());
        assert!(!destination.config_dir.join("profiles").exists());
        assert!(!destination
            .data_dir
            .join("fixture-data/.formless-profile-stage-stale")
            .exists());
        assert!(nested.join("config.toml").exists());
        assert!(std::fs::read_dir(source.data_dir.join("profiles"))
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".formless-profile-stage-")));
        remove_if_present(destination.key_fallback_file()).unwrap();
        remove_if_present(destination.config_dir.join("provider-key-synthetic.json")).unwrap();
        remove_if_present(crate::auth::oauth_tokens_file(&destination, &auth)).unwrap();
        assert_eq!(
            config::stored_api_key(&destination).as_deref(),
            Some("synthetic-default-key")
        );
        assert_eq!(
            config::stored_provider_key(&destination, "synthetic").as_deref(),
            Some("synthetic-named-key")
        );
        assert_eq!(
            crate::auth::load_oauth_tokens(&destination, &auth),
            Some(tokens)
        );
        assert_ne!(
            config::stored_relay_secret(&destination),
            config::stored_relay_secret(&source)
        );

        let daemon = Arc::new(crate::daemon::Daemon::new(destination.clone()).unwrap());
        let serve = tokio::spawn(daemon.clone().serve());
        for _ in 0..200 {
            if crate::daemon::daemon_reachable(&destination) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(crate::daemon::daemon_reachable(&destination));
        daemon.request_shutdown();
        tokio::time::timeout(Duration::from_secs(10), serve)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[test]
    fn without_sessions_rebases_artifacts_before_deleting_only_the_clone_copies() {
        let _env = crate::credential_env::EnvGuard::isolated();
        install_mock_keyring();
        let fixture = Fixture::new();
        let source = fixture.base();
        let destination = source.named("scratch").unwrap();
        std::fs::create_dir_all(&source.data_dir).unwrap();
        std::fs::create_dir_all(&source.config_dir).unwrap();
        std::fs::write(source.config_file(), "").unwrap();
        let copied_artifact = source.data_dir.join("artifacts/owned.bin");
        std::fs::create_dir_all(copied_artifact.parent().unwrap()).unwrap();
        std::fs::write(&copied_artifact, b"profile-owned artifact").unwrap();
        let external_artifact = fixture.0.join("outside.bin");
        std::fs::write(&external_artifact, b"external artifact").unwrap();
        let store = Store::open(&source.db_file()).unwrap();
        let session = store
            .create_session(Some("artifact fixture".into()))
            .unwrap();
        for path in [&copied_artifact, &external_artifact] {
            store
                .save_artifact(Some(&session.id), path.to_str().unwrap(), "", 1)
                .unwrap();
        }
        drop(store);

        clone_default(
            &source,
            &destination,
            CloneOptions {
                without_sessions: true,
                ..CloneOptions::default()
            },
        )
        .unwrap();
        assert!(copied_artifact.exists());
        assert!(external_artifact.exists());
        assert!(!destination.data_dir.join("artifacts/owned.bin").exists());
        let cloned = Store::open(&destination.db_file()).unwrap();
        assert!(cloned.list_sessions().unwrap().is_empty());
        assert!(cloned.list_artifacts().unwrap().is_empty());
    }

    #[test]
    fn reverse_profile_maintenance_pairs_acquire_in_a_consistent_order() {
        let fixture = Fixture::new();
        let base = fixture.base();
        let first = base.named("first").unwrap();
        let second = base.named("second").unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let threads = [
            (first.clone(), second.clone()),
            (second.clone(), first.clone()),
        ]
        .into_iter()
        .map(|(source, destination)| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let (source_gate, destination_gate) =
                    crate::profile_lock::ProfileLock::maintenance_pair(
                        &source,
                        &destination,
                        Duration::from_secs(5),
                    )?;
                let guard = source_gate.freeze_pair(destination_gate)?;
                anyhow::ensure!(guard.covers(&source)? && guard.covers(&destination)?);
                Ok::<_, anyhow::Error>(())
            })
        })
        .collect::<Vec<_>>();
        barrier.wait();
        for thread in threads {
            thread.join().unwrap().unwrap();
        }
    }

    #[test]
    fn partial_profile_move_restores_directories_in_reverse_order() {
        let fixture = Fixture::new();
        let source = Paths::from_dirs(
            fixture.0.join("source/data"),
            fixture.0.join("source/config"),
        )
        .unwrap();
        let destination = Paths::from_dirs(
            fixture.0.join("destination/data"),
            fixture.0.join("missing/parent/config"),
        )
        .unwrap();
        std::fs::create_dir_all(&source.data_dir).unwrap();
        std::fs::create_dir_all(&source.config_dir).unwrap();
        std::fs::create_dir_all(destination.data_dir.parent().unwrap()).unwrap();
        std::fs::remove_dir_all(fixture.0.join("missing")).unwrap();
        std::fs::write(source.data_dir.join("data.txt"), "data").unwrap();
        std::fs::write(source.config_dir.join("config.txt"), "config").unwrap();

        assert!(move_profile_directories(&source, &destination).is_err());
        assert_eq!(
            std::fs::read_to_string(source.data_dir.join("data.txt")).unwrap(),
            "data"
        );
        assert_eq!(
            std::fs::read_to_string(source.config_dir.join("config.txt")).unwrap(),
            "config"
        );
        assert!(!destination.data_dir.exists());
    }
}
