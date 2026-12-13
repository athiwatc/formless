//! Artifact retention (SPEC §9.6, §15): stored Tool outputs are removed
//! past `artifacts.max_age_days` and, oldest first, beyond
//! `artifacts.max_total_mb`; deleting a Session deletes its artifacts.

use crate::config::ArtifactsCfg;
use crate::Store;
use anyhow::{Context, Result};

#[cfg(test)]
#[path = "artifact_delete_tests.rs"]
mod deletion_tests;

/// What a collection removed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Collected {
    pub files: usize,
    pub bytes: u64,
}

type OwnedRow = (String, String, u64, String);
struct Inventory {
    root: Option<crate::artifact_delete::Root>,
    owned: Vec<OwnedRow>,
    rejected: Vec<String>,
}
fn verified_root(
    path: Option<&std::path::Path>,
    open: impl FnOnce(&std::path::Path) -> std::io::Result<crate::artifact_delete::Root>,
) -> Result<Option<crate::artifact_delete::Root>> {
    let path = path.context("artifact directory authority unavailable; records retained")?;
    match open(path) {
        Ok(root) => Ok(Some(root)),
        Err(error) if crate::artifact_delete::rejection(&error).is_some() => Ok(None),
        Err(error) => {
            Err(error).context("artifact directory verification is uncertain; records retained")
        }
    }
}
fn inspect(
    root: &Option<crate::artifact_delete::Root>,
    path: &str,
) -> Result<Option<crate::artifact_delete::VerifiedMetadata>> {
    let Some(root) = root else {
        return Ok(None);
    };
    match root.metadata(std::path::Path::new(path)) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if crate::artifact_delete::rejection(&error).is_some() => Ok(None),
        Err(error) => {
            Err(error).context("artifact file verification is uncertain; records retained")
        }
    }
}
fn remove_verified(root: &Option<crate::artifact_delete::Root>, path: &str) -> Result<bool> {
    let Some(root) = root else {
        return Ok(false);
    };
    match root.remove(std::path::Path::new(path)) {
        Ok(()) => Ok(true),
        Err(error) if crate::artifact_delete::rejection(&error).is_some() => Ok(false),
        Err(error) => Err(error).context("artifact deletion failed; records retained"),
    }
}
fn inventory(
    store: &Store,
    open: impl FnOnce(&std::path::Path) -> std::io::Result<crate::artifact_delete::Root>,
) -> Result<Inventory> {
    let rows = store.list_artifacts()?;
    if rows.is_empty() {
        return Ok(Inventory {
            root: None,
            owned: vec![],
            rejected: vec![],
        });
    }
    let root = verified_root(store.artifact_root.as_deref(), open)?;
    let mut owned = Vec::new();
    let mut rejected = Vec::new();
    for (id, path, _, created) in rows {
        match inspect(&root, &path)? {
            Some(info) => owned.push((id, path, info.len(), created)),
            None => rejected.push(id),
        }
    }
    Ok(Inventory {
        root,
        owned,
        rejected,
    })
}
/// Apply retention only after the entire inventory is verified. Unknown I/O
/// is not proof of absence and never commits row/attachment expiry changes.
pub fn gc(store: &Store, cfg: &ArtifactsCfg) -> Result<Collected> {
    gc_with_expired_sessions(store, cfg).map(|(collected, _)| collected)
}
pub(crate) fn gc_with_expired_sessions(
    store: &Store,
    cfg: &ArtifactsCfg,
) -> Result<(Collected, Vec<String>)> {
    gc_with_open_and_expired_sessions(store, cfg, crate::artifact_delete::Root::open)
}
#[cfg(test)]
fn gc_with_open(
    store: &Store,
    cfg: &ArtifactsCfg,
    open: impl FnOnce(&std::path::Path) -> std::io::Result<crate::artifact_delete::Root>,
) -> Result<Collected> {
    gc_with_open_and_expired_sessions(store, cfg, open).map(|(collected, _)| collected)
}
fn gc_with_open_and_expired_sessions(
    store: &Store,
    cfg: &ArtifactsCfg,
    open: impl FnOnce(&std::path::Path) -> std::io::Result<crate::artifact_delete::Root>,
) -> Result<(Collected, Vec<String>)> {
    let Inventory {
        root,
        owned,
        rejected,
    } = inventory(store, open)?;
    let cutoff = (cfg.max_age_days > 0).then(|| {
        (chrono::Utc::now() - chrono::Duration::days(cfg.max_age_days as i64)).to_rfc3339()
    });
    let cap = cfg.max_total_mb.saturating_mul(1_000_000);
    let mut total = owned.iter().fold(0u64, |sum, a| sum.saturating_add(a.2));
    let mut doomed = rejected;
    let mut out = Collected::default();
    for (id, path, bytes, created) in owned {
        if !(cutoff.as_deref().is_some_and(|c| created.as_str() < c) || (cap > 0 && total > cap)) {
            continue;
        }
        total = total.saturating_sub(bytes);
        if remove_verified(&root, &path)? {
            out.files += 1;
            out.bytes = out.bytes.saturating_add(bytes);
        }
        doomed.push(id);
    }
    let expired_sessions = store.transaction(|st| {
        st.delete_artifact_rows(&doomed)?;
        let (_, sessions) = st.mark_attachments_expired_with_sessions(&doomed)?;
        Ok(sessions)
    })?;
    Ok((out, expired_sessions))
}
/// An uncertain inventory returns an error, never a zero-byte estimate.
pub fn gc_preview(store: &Store, cfg: &ArtifactsCfg) -> Result<(usize, u64)> {
    gc_preview_with_open(store, cfg, crate::artifact_delete::Root::open)
}
fn gc_preview_with_open(
    store: &Store,
    cfg: &ArtifactsCfg,
    open: impl FnOnce(&std::path::Path) -> std::io::Result<crate::artifact_delete::Root>,
) -> Result<(usize, u64)> {
    let Inventory { owned, .. } = inventory(store, open)?;
    let cutoff = (cfg.max_age_days > 0).then(|| {
        (chrono::Utc::now() - chrono::Duration::days(cfg.max_age_days as i64)).to_rfc3339()
    });
    let cap = cfg.max_total_mb.saturating_mul(1_000_000);
    let mut total = owned.iter().fold(0u64, |sum, a| sum.saturating_add(a.2));
    let (mut files, mut bytes) = (0, 0u64);
    for (_, _, n, created) in owned {
        if cutoff.as_deref().is_some_and(|c| created.as_str() < c) || (cap > 0 && total > cap) {
            total = total.saturating_sub(n);
            files += 1;
            bytes = bytes.saturating_add(n);
        }
    }
    Ok((files, bytes))
}

/// What [`reconcile`] fixed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reconciled {
    /// Files with no row, removed, and their bytes.
    pub orphan_files: usize,
    pub orphan_bytes: u64,
    /// Rows whose file was gone, dropped.
    pub missing_rows: usize,
}

/// Where `emit` writes while its Invocation runs; the file moves into the
/// artifacts folder when it is registered (#1105).
pub fn emitting_dir(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("emitting")
}

static LIVE_EMITS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>,
> = std::sync::OnceLock::new();

fn live_emits() -> &'static std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>> {
    LIVE_EMITS.get_or_init(Default::default)
}

pub(crate) struct LiveEmitFile {
    path: std::path::PathBuf,
    active_path: std::path::PathBuf,
    bytes: i64,
}

impl LiveEmitFile {
    pub(crate) fn new(dir: &std::path::Path) -> Result<Self> {
        let emitting = emitting_dir(dir);
        let path = emitting.join(format!("emit-{}.txt", uuid::Uuid::new_v4()));
        let active_path = std::path::absolute(&path).context("resolve emitted artifact path")?;
        let mut live = live_emits()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::fs::create_dir_all(&emitting).context("create emitted artifact directory")?;
        live.insert(active_path.clone());
        Ok(Self {
            path,
            active_path,
            bytes: 0,
        })
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub(crate) fn bytes(&self) -> i64 {
        self.bytes
    }

    pub(crate) fn check_limit(
        bytes: i64,
        chunk: &str,
        cap: u64,
    ) -> std::result::Result<(), String> {
        if (bytes as u64).saturating_add(chunk.len() as u64) > cap {
            return Err(format!(
                "emit: over the {} MB resource limit (tools.max_emit_bytes)",
                cap >> 20
            ));
        }
        Ok(())
    }

    pub(crate) fn emit(&mut self, chunk: &str, cap: u64) -> Result<()> {
        use std::io::Write;
        Self::check_limit(self.bytes, chunk, cap).map_err(anyhow::Error::msg)?;
        let _live = live_emits()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .context("open emitted artifact")?;
        file.write_all(chunk.as_bytes())
            .context("write emitted artifact")?;
        self.bytes += chunk.len() as i64;
        Ok(())
    }

    pub(crate) fn settle(&mut self, dir: &std::path::Path) -> Result<std::path::PathBuf> {
        self.settle_with(
            dir,
            |from, to| std::fs::rename(from, to),
            |from, to| std::fs::copy(from, to),
        )
    }

    fn settle_with(
        &mut self,
        dir: &std::path::Path,
        rename: impl FnOnce(&std::path::Path, &std::path::Path) -> std::io::Result<()>,
        copy: impl FnOnce(&std::path::Path, &std::path::Path) -> std::io::Result<u64>,
    ) -> Result<std::path::PathBuf> {
        let settled_key = self
            .path
            .file_name()
            .map(|name| dir.join(name))
            .map(|path| std::path::absolute(path))
            .transpose()
            .context("emitted artifact destination could not be resolved")?;
        let mut live = live_emits()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let settled = settle_emit_with(dir, &self.path, rename, copy)?;
        if let Some(settled_key) = settled_key {
            live.remove(&self.active_path);
            live.insert(settled_key.clone());
            self.active_path = settled_key;
        }
        self.path = settled.clone();
        Ok(settled)
    }
}

impl Drop for LiveEmitFile {
    fn drop(&mut self) {
        live_emits()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.active_path);
    }
}

fn settle_emit_with(
    dir: &std::path::Path,
    path: &std::path::Path,
    rename: impl FnOnce(&std::path::Path, &std::path::Path) -> std::io::Result<()>,
    copy: impl FnOnce(&std::path::Path, &std::path::Path) -> std::io::Result<u64>,
) -> Result<std::path::PathBuf> {
    let Some(name) = path.file_name() else {
        return Ok(path.to_path_buf());
    };
    let dest = dir.join(name);
    match rename(path, &dest) {
        Ok(()) => Ok(dest),
        Err(rename_error) => {
            copy(path, &dest).with_context(|| {
                format!("could not rename emitted artifact ({rename_error}) or copy it to {dest:?}")
            })?;
            tracing::warn!(
                path = %path.display(),
                destination = %dest.display(),
                error = %rename_error,
                "artifact emit rename failed; copied output instead"
            );
            std::fs::remove_file(path).with_context(|| {
                format!("copied emitted artifact to {dest:?} but could not remove {path:?}")
            })?;
            Ok(dest)
        }
    }
}

/// An inactive, unregistered emit file this old is considered abandoned.
const EMIT_ABANDONED: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

/// Make disk and database agree (#609): a file in `dir` with no row and
/// older than `grace` is removed, and a row whose file is gone, and was
/// made longer than `grace` ago, is dropped. Live emits remain protected
/// regardless of age; abandoned files in [`emitting_dir`] are removed after
/// a week (#1105).
pub fn reconcile(
    store: &Store,
    dir: &std::path::Path,
    grace: std::time::Duration,
) -> Result<Reconciled> {
    let live = live_emits()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let rows = store.list_artifacts()?;
    let root = verified_root(Some(dir), crate::artifact_delete::Root::open)?;
    let mut known = std::collections::HashSet::new();
    // Protect actual registered files, including valid short/case/hardlink
    // aliases. Uncertain rows abort before orphan classification/deletion.
    for (_, path, _, _) in &rows {
        if let Some(info) = inspect(&root, path)? {
            known.insert(info.identity);
        }
    }
    let mut out = Reconciled::default();
    fn entries(
        root: &Option<crate::artifact_delete::Root>,
        path: &std::path::Path,
    ) -> Result<Vec<std::path::PathBuf>> {
        let Some(root) = root else {
            return Ok(vec![]);
        };
        match root.entries(path) {
            Ok(entries) => Ok(entries),
            Err(error) if crate::artifact_delete::rejection(&error).is_some() => Ok(vec![]),
            Err(error) => Err(error).context("artifact enumeration uncertain; records retained"),
        }
    }
    for path in entries(&root, std::path::Path::new(""))? {
        let text = path
            .to_str()
            .context("artifact filename encoding is uncertain; records retained")?;
        let active_path = std::path::absolute(dir.join(&path))
            .context("artifact path could not be resolved; records retained")?;
        let Some(meta) = inspect(&root, text)? else {
            continue;
        };
        if known.contains(&meta.identity) || live.contains(&active_path) {
            continue;
        }
        let young = meta
            .modified()
            .ok()
            .and_then(|m| m.elapsed().ok())
            .is_none_or(|age| age < grace);
        if !young && remove_verified(&root, text)? {
            out.orphan_files += 1;
            out.orphan_bytes = out.orphan_bytes.saturating_add(meta.len());
        }
    }
    for path in entries(&root, std::path::Path::new("emitting"))? {
        let text = path
            .to_str()
            .context("artifact filename encoding is uncertain; records retained")?;
        let active_path = std::path::absolute(dir.join(&path))
            .context("artifact path could not be resolved; records retained")?;
        let Some(meta) = inspect(&root, text)? else {
            continue;
        };
        if known.contains(&meta.identity) || live.contains(&active_path) {
            continue;
        }
        let abandoned = meta
            .modified()
            .ok()
            .and_then(|m| m.elapsed().ok())
            .is_some_and(|age| age > EMIT_ABANDONED.max(grace));
        if abandoned && remove_verified(&root, text)? {
            out.orphan_files += 1;
            out.orphan_bytes = out.orphan_bytes.saturating_add(meta.len());
        }
    }
    // A row is only dropped once its file has had time to appear (another
    // process may be replacing it right now).
    let cutoff = chrono::Duration::from_std(grace)
        .ok()
        .map(|g| (chrono::Utc::now() - g).to_rfc3339());
    let mut gone = Vec::new();
    for (id, path, _, created) in rows {
        if inspect(&root, &path)?.is_none()
            && cutoff.as_deref().is_none_or(|c| created.as_str() < c)
        {
            gone.push(id);
        }
    }
    out.missing_rows = gone.len();
    store.delete_artifact_rows(&gone)?;
    Ok(out)
}

/// Delete a Session's artifact files and rows (call before the Session).
pub fn remove_for_session(store: &Store, session_id: &str) -> Result<()> {
    remove_for_session_with_expired_sessions(store, session_id).map(|_| ())
}

pub(crate) fn remove_for_session_with_expired_sessions(
    store: &Store,
    session_id: &str,
) -> Result<Vec<String>> {
    let family = store.topic_session_family(session_id)?;
    let survivors = store
        .list_topics()?
        .into_iter()
        .filter(|topic| {
            !matches!(
                topic.status,
                formless_protocol::TopicStatus::PendingApproval
                    | formless_protocol::TopicStatus::Rejected
            )
        })
        .filter_map(|topic| topic.topic_session_id)
        .filter(|session| !family.contains(session))
        .collect::<Vec<_>>();
    let mut doomed = Vec::new();
    let mut retained = std::collections::HashSet::new();
    for (id, path) in store.session_artifact_records(session_id)? {
        let mut keep = false;
        for session in &survivors {
            if store.topic_artifact_access(&id, session, None, Some(session_id))? {
                keep = true;
                break;
            }
        }
        if keep {
            retained.insert(path);
        } else {
            doomed.push((id, path));
        }
    }
    let paths = doomed
        .iter()
        .map(|(_, path)| path)
        .filter(|path| !retained.contains(*path))
        .collect::<Vec<_>>();
    if !paths.is_empty() {
        let root = verified_root(
            store.artifact_root.as_deref(),
            crate::artifact_delete::Root::open,
        )?;
        for path in &paths {
            inspect(&root, path)?;
        }
        for path in &paths {
            remove_verified(&root, path)?;
        }
    }
    let doomed_ids = doomed.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
    store.transaction(|st| {
        let (_, expired_sessions) = st.mark_attachments_expired_with_sessions(&doomed_ids)?;
        st.delete_artifact_rows(&doomed_ids)?;
        Ok(expired_sessions)
    })
}

pub(crate) fn remove_retained_for_topic_purge(store: &Store, family: &[String]) -> Result<()> {
    let sessions = store.artifact_reference_sessions()?;
    let mut doomed = std::collections::HashSet::new();
    for (id, owner) in store.orphaned_artifact_records()? {
        let mut referenced_by_doomed = false;
        let mut referenced_by_survivor = false;
        for session in &sessions {
            if store.session_references_artifact(&id, session, &owner)? {
                if family.contains(session) {
                    referenced_by_doomed = true;
                } else {
                    referenced_by_survivor = true;
                }
            }
        }
        if referenced_by_doomed && !referenced_by_survivor {
            doomed.insert(id);
        }
    }
    let records = store.list_artifacts()?;
    let retained_paths = records
        .iter()
        .filter(|(id, _, _, _)| !doomed.contains(id))
        .map(|(_, path, _, _)| path)
        .collect::<std::collections::HashSet<_>>();
    for (id, path, _, _) in &records {
        if doomed.contains(id) {
            if retained_paths.contains(path) {
                store.delete_artifact_rows(std::slice::from_ref(id))?;
            } else {
                remove_record(store, id)?;
            }
        }
    }
    Ok(())
}

/// Delete one recorded artifact; metadata from held/imported JSON is never
/// authority. Unknown verification/deletion errors preserve the durable row.
pub(crate) fn remove_record(store: &Store, id: &str) -> Result<()> {
    if let Some((_, path, _)) = store.get_artifact(id)? {
        let root = verified_root(
            store.artifact_root.as_deref(),
            crate::artifact_delete::Root::open,
        )?;
        inspect(&root, &path)?;
        remove_verified(&root, &path)?;
    }
    store.delete_artifact_rows(&[id.to_string()])
}

/// (count, bytes) of stored artifacts.
pub fn usage(store: &Store) -> Result<(usize, u64)> {
    store.artifact_usage()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orphans_both_ways_are_reconciled() {
        let dir = std::env::temp_dir().join(format!("fl-recon-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open_in_memory().unwrap();
        assert_eq!(usage(&store).unwrap(), (0, 0));
        let kept = dir.join("kept.txt");
        std::fs::write(&kept, "keep").unwrap();
        store
            .save_artifact(None, &kept.display().to_string(), "", 4)
            .unwrap();
        store
            .save_artifact(None, &dir.join("gone.txt").display().to_string(), "", 9)
            .unwrap();
        std::fs::write(dir.join("orphan.txt"), "12345").unwrap();
        // Too young to touch: a file or row may still be on its way.
        let r = reconcile(&store, &dir, std::time::Duration::from_secs(3600)).unwrap();
        assert_eq!((r.orphan_files, r.missing_rows), (0, 0));
        let r = reconcile(&store, &dir, std::time::Duration::ZERO).unwrap();
        assert_eq!((r.orphan_files, r.orphan_bytes, r.missing_rows), (1, 5, 1));
        assert!(kept.exists() && !dir.join("orphan.txt").exists());
        let other = dir.join("other.txt");
        std::fs::write(&other, "abc").unwrap();
        store
            .save_artifact(None, &other.display().to_string(), "", 3)
            .unwrap();
        let (n, bytes) = usage(&store).unwrap();
        assert_eq!((n, bytes), (2, 7), "usage matches the disk");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A live emit survives after its abandoned-file threshold and registers
    /// its complete output after the next chunk (#1105, #1132).
    #[test]
    fn live_emit_survives_reconcile_after_week_idle_then_registers_complete_output() {
        let dir = std::env::temp_dir().join(format!("fl-emit-{}", uuid::Uuid::new_v4()));
        let store = Store::open_in_memory().unwrap();
        let mut emitted = LiveEmitFile::new(&dir).unwrap();
        emitted.emit("early ", u64::MAX).unwrap();
        let file = emitted.path().to_path_buf();
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(
                std::time::SystemTime::now() - EMIT_ABANDONED - std::time::Duration::from_secs(1),
            ))
            .unwrap();

        let reconciled = reconcile(&store, &dir, std::time::Duration::ZERO).unwrap();
        assert_eq!(reconciled.orphan_files, 0);
        assert!(file.exists(), "live emit is kept regardless of mtime");

        emitted.emit("late", u64::MAX).unwrap();
        let settled = emitted.settle(&dir).unwrap();
        assert_eq!(settled.parent(), Some(dir.as_path()));
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&settled)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(
                std::time::SystemTime::now() - EMIT_ABANDONED - std::time::Duration::from_secs(1),
            ))
            .unwrap();
        let reconciled = reconcile(&store, &dir, std::time::Duration::ZERO).unwrap();
        assert_eq!(reconciled.orphan_files, 0);
        assert!(
            settled.exists(),
            "settled output stays live until registration"
        );
        store
            .save_artifact(None, settled.to_str().unwrap(), "", emitted.bytes())
            .unwrap();
        assert_eq!(std::fs::read_to_string(&settled).unwrap(), "early late");
        let rows = store.list_artifacts().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, settled.to_string_lossy().into_owned());
        assert_eq!(rows[0].2, emitted.bytes());
        drop(emitted);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropped_abandoned_live_emit_is_reclaimed() {
        let dir = std::env::temp_dir().join(format!("fl-emit-abandoned-{}", uuid::Uuid::new_v4()));
        let store = Store::open_in_memory().unwrap();
        let mut emitted = LiveEmitFile::new(&dir).unwrap();
        emitted.emit("abandoned", u64::MAX).unwrap();
        let path = emitted.path().to_path_buf();
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(
                std::time::SystemTime::now() - EMIT_ABANDONED - std::time::Duration::from_secs(1),
            ))
            .unwrap();

        drop(emitted);
        let reconciled = reconcile(&store, &dir, std::time::Duration::ZERO).unwrap();

        assert_eq!(reconciled.orphan_files, 1);
        assert_eq!(reconciled.orphan_bytes, 9);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_failure_copies_emit_to_artifact_directory() {
        let dir = std::env::temp_dir().join(format!("fl-emit-rename-{}", uuid::Uuid::new_v4()));
        let mut emitted = LiveEmitFile::new(&dir).unwrap();
        emitted.emit("complete output", u64::MAX).unwrap();
        let source = emitted.path().to_path_buf();
        let settled = emitted
            .settle_with(
                &dir,
                |_, _| {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "simulated rename failure",
                    ))
                },
                |from, to| std::fs::copy(from, to),
            )
            .unwrap();

        assert_eq!(settled.parent(), Some(dir.as_path()));
        assert!(!source.exists());
        assert_eq!(
            std::fs::read_to_string(&settled).unwrap(),
            "complete output"
        );
        drop(emitted);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_and_copy_failure_is_reported_without_losing_source() {
        let dir = std::env::temp_dir().join(format!("fl-emit-fail-{}", uuid::Uuid::new_v4()));
        let mut emitted = LiveEmitFile::new(&dir).unwrap();
        emitted.emit("complete output", u64::MAX).unwrap();
        let source = emitted.path().to_path_buf();
        let error = emitted
            .settle_with(
                &dir,
                |_, _| {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "simulated rename failure",
                    ))
                },
                |_, _| {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "simulated copy failure",
                    ))
                },
            )
            .unwrap_err();

        let message = format!("{error:#}");
        assert!(message.contains("simulated rename failure"), "{message}");
        assert!(message.contains("simulated copy failure"), "{message}");
        assert!(source.exists(), "failed fallback retains the source");
        drop(emitted);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
