//! Live consent for configured hook commands. Each grant belongs to one
//! complete hook definition and disappears when its daemon exits.
use crate::config::HookCfg;
use chrono::{DateTime, Duration, Utc};
use formless_protocol::{ApprovalScope, GrantInfo};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub(crate) async fn identify(hook: &HookCfg) -> Result<(String, PathBuf), String> {
    let program = hook.command.first().ok_or("empty hook command")?.clone();
    let definition = serde_json::to_vec(hook).expect("serializable hook configuration");
    tokio::task::spawn_blocking(move || {
        let (invocation, path) = formless_runtime::resolve_host_program(&program)?;
        let mut file = std::fs::File::open(&path).map_err(|e| e.to_string())?;
        if !file.metadata().map_err(|e| e.to_string())?.is_file() {
            return Err("hook executable is not a regular file".into());
        }
        let mut hash = Sha256::new();
        std::io::copy(&mut file, &mut hash).map_err(|e| e.to_string())?;
        Ok((
            id(&definition, &invocation, &path, &hash.finalize()),
            invocation,
        ))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn id(definition: &[u8], invocation: &Path, path: &Path, content_hash: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(Sha256::digest(definition));
    hash.update(Sha256::digest(invocation.as_os_str().as_encoded_bytes()));
    hash.update(Sha256::digest(path.as_os_str().as_encoded_bytes()));
    hash.update(content_hash);
    format!("hook:{:x}", hash.finalize())
}

#[derive(Default)]
pub(crate) struct HookGrants(Vec<(GrantInfo, Option<DateTime<Utc>>)>);

impl HookGrants {
    fn expire(&mut self, now: DateTime<Utc>) {
        self.0.retain(|(_, end)| end.is_none_or(|end| end > now));
    }

    pub(crate) fn allows(&mut self, id: &str, session: &str) -> bool {
        self.expire(Utc::now());
        self.0
            .iter()
            .any(|(g, _)| g.tool_id == id && g.session_id.as_deref().is_none_or(|s| s == session))
    }

    pub(crate) fn remember(
        &mut self,
        id: String,
        detail: String,
        scope: ApprovalScope,
        session: &str,
    ) {
        if scope == ApprovalScope::Once {
            return;
        }
        let now = Utc::now();
        self.expire(now);
        let session_id = (scope == ApprovalScope::Session).then_some(session.to_owned());
        self.revoke(&id, None, Some((scope, session_id.as_deref())));
        let until = (scope == ApprovalScope::Hour).then(|| now + Duration::hours(1));
        self.0.push((
            GrantInfo {
                tool_id: id.clone(),
                tool_name: id,
                capability: detail,
                scope,
                granted_at: Some(now.to_rfc3339()),
                granted_by: String::new(),
                expires_at: until.map(|end| end.to_rfc3339()),
                session_id,
                last_used: None,
                trusted: false,
                scope_warning: None,
            },
            until,
        ));
    }

    pub(crate) fn list(&mut self) -> Vec<GrantInfo> {
        self.expire(Utc::now());
        self.0.iter().map(|(grant, _)| grant.clone()).collect()
    }

    pub(crate) fn revoke(
        &mut self,
        id: &str,
        capability: Option<&str>,
        scope: Option<(ApprovalScope, Option<&str>)>,
    ) -> bool {
        let before = self.0.len();
        self.0.retain(|(g, _)| {
            !(g.tool_id == id
                && capability.is_none_or(|cap| cap == g.capability)
                && scope.is_none_or(|(scope, session)| {
                    scope == g.scope && session == g.session_id.as_deref()
                }))
        });
        self.0.len() < before
    }

    pub(crate) fn end_session(&mut self, session: &str) {
        self.0
            .retain(|(g, _)| g.session_id.as_deref() != Some(session));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hook_command_keys_preserve_argv_boundaries_events_and_filters() {
        let hook = HookCfg {
            event: "pre_tool".into(),
            command: vec!["a b".into(), "c".into()],
            ..Default::default()
        };
        let definition = serde_json::to_vec(&hook).unwrap();
        assert_ne!(
            id(
                &definition,
                Path::new("/hook"),
                Path::new("/a/tool"),
                &[0; 32]
            ),
            id(
                &definition,
                Path::new("/hook"),
                Path::new("/b/tool"),
                &[0; 32]
            )
        );
        for other in [
            HookCfg {
                command: vec!["a".into(), "b c".into()],
                ..hook.clone()
            },
            HookCfg {
                event: "run_end".into(),
                ..hook.clone()
            },
            HookCfg {
                tool: Some("one".into()),
                ..hook.clone()
            },
        ] {
            let identity = |hook| {
                id(
                    &serde_json::to_vec(hook).unwrap(),
                    Path::new("/hook"),
                    Path::new("/hook"),
                    &[0; 32],
                )
            };
            assert_ne!(identity(&hook), identity(&other));
        }
    }

    #[test]
    fn hook_command_grants_expire_and_end_at_the_selected_boundary() {
        let mut grants = HookGrants::default();
        grants.remember("one".into(), "cmd".into(), ApprovalScope::Session, "s");
        assert!(grants.allows("one", "s"));
        assert!(!grants.allows("one", "other"));
        grants.end_session("s");
        assert!(!grants.allows("one", "s"));
        grants.remember("two".into(), "cmd".into(), ApprovalScope::Hour, "s");
        grants.remember("three".into(), "cmd".into(), ApprovalScope::Always, "s");
        assert!(grants.allows("two", "other"));
        grants.expire(Utc::now() + Duration::hours(1));
        assert!(!grants.allows("two", "s"));
        assert!(grants.allows("three", "other"));
    }
}
