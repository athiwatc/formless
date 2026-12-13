//! Disk use, clean-up and backups (SPEC §9.6): what Formless stores and
//! where, `formless gc`, and rotated database backups.

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::{Paths, Store};

/// `doctor` warns when less than 1 GiB is available for writes.
pub const STORAGE_FREE_SPACE_WARNING_BYTES: u64 = 1024 * 1024 * 1024;

/// Pre-migration database copies kept by `gc` (newest first).
const MIGRATION_BACKUPS_KEEP: usize = 2;
/// Recovery points have independent retention from daily snapshots.
pub const RESTORE_BACKUPS_KEEP: usize = 7;

/// Available bytes for the current user on the volume containing `path`.
pub fn available_space(path: &Path) -> std::io::Result<u64> {
    let directory = existing_directory(path)?;
    available_space_in(directory)
}

fn existing_directory(path: &Path) -> std::io::Result<&Path> {
    let mut current = path;
    loop {
        match std::fs::metadata(current) {
            Ok(metadata) if metadata.is_dir() => return Ok(current),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        current = current.parent().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no existing parent directory for storage path",
            )
        })?;
    }
}

#[cfg(unix)]
fn available_space_in(path: &Path) -> std::io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the CString and writable, aligned statvfs storage outlive the call.
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the successful statvfs call initialized its output structure.
    let stats = unsafe { stats.assume_init() };
    let unit = if stats.f_frsize == 0 {
        stats.f_bsize
    } else {
        stats.f_frsize
    };
    Ok((stats.f_bavail as u64).saturating_mul(unit as u64))
}

#[cfg(windows)]
fn available_space_in(path: &Path) -> std::io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0u64;
    // SAFETY: the NUL-terminated path and writable output live through the
    // call. Both unused output pointers are optional.
    if unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(available)
}

#[cfg(not(any(unix, windows)))]
fn available_space_in(_path: &Path) -> std::io::Result<u64> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "available storage space is unsupported on this platform",
    ))
}

/// Largest on-disk consumers that can guide safe cleanup.
pub fn largest_consumers(paths: &Paths) -> Vec<(String, u64)> {
    let disk = disk_bytes(paths, path_bytes);
    let database = paths.db_file();
    let mut wal_name = database.as_os_str().to_os_string();
    wal_name.push("-wal");
    let mut consumers = vec![
        ("formless.db".to_string(), path_bytes(&database)),
        ("-wal".to_string(), path_bytes(&PathBuf::from(wal_name))),
        (
            "artifacts".to_string(),
            path_bytes(&paths.data_dir.join("artifacts")),
        ),
        (
            "rotated logs".to_string(),
            crate::logs::log_usage(paths).saturating_add(disk.mcp_logs),
        ),
        ("backups (including .bak files)".to_string(), disk.backups),
    ];
    consumers.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    consumers
}

/// Bytes in a file or (recursively) a folder; 0 when missing.
pub fn path_bytes(p: &Path) -> u64 {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => std::fs::read_dir(p)
            .map(|rd| rd.flatten().map(|e| path_bytes(&e.path())).sum())
            .unwrap_or(0),
        Ok(m) => m.len(),
        Err(_) => 0,
    }
}

/// The database with its WAL and shared-memory files.
pub fn db_bytes(paths: &Paths) -> u64 {
    db_paths(paths).iter().map(|p| path_bytes(p)).sum()
}

fn db_paths(paths: &Paths) -> [PathBuf; 3] {
    let db = paths.db_file();
    ["", "-wal", "-shm"].map(|suffix| PathBuf::from(format!("{}{suffix}", db.display())))
}

/// Where rotated backups go.
pub fn backup_dir(paths: &Paths) -> PathBuf {
    paths.data_dir.join("backups")
}

fn is_migration_backup(path: &Path, prefix: &str) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(prefix) && name.ends_with(".bak"))
}

/// Copies made before schema migrations, newest first.
pub(crate) fn migration_backups(paths: &Paths) -> Vec<PathBuf> {
    let db = paths.db_file();
    let (Some(dir), Some(name)) = (db.parent(), db.file_name().and_then(|n| n.to_str())) else {
        return Vec::new();
    };
    let prefix = format!("{name}.v");
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_migration_backup(p, &prefix))
        .collect();
    // Schema prefixes have different widths (v9 sorts after v52). Compare
    // the timestamp after the version instead; malformed legacy names sort
    // oldest.
    found.sort_by_cached_key(|p| {
        let stamp = p
            .file_name()?
            .to_str()?
            .strip_prefix(&prefix)?
            .split_once('-')?
            .1
            .strip_suffix(".bak")?;
        parse_backup_stamp(stamp)
    });
    found.reverse();
    found
}

#[derive(Debug, PartialEq, Eq)]
struct DiskBytes {
    total: u64,
    database: u64,
    mcp_logs: u64,
    skills: u64,
    backups: u64,
}

/// Reuse counts that have the same semantics in the total and in the buckets.
/// The filesystem may still change between observations.
fn disk_bytes(paths: &Paths, mut measure: impl FnMut(&Path) -> u64) -> DiskBytes {
    let root = &paths.data_dir;
    let [db, wal, shm] = db_paths(paths);
    let known = [
        root.join("mcp"),
        root.join("skills"),
        backup_dir(paths),
        db,
        wal,
        shm,
    ];
    let mut buckets = [None; 6];
    let mut migration_bytes = 0;
    let mut total = 0;
    let db = paths.db_file();
    let migration_prefix = db
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| format!("{name}.v"));

    // A final symlink counts as a link in the total. A separate bucket
    // lookup can still follow it as an intermediate component.
    let entries = std::fs::symlink_metadata(root)
        .ok()
        .filter(|metadata| metadata.is_dir())
        .and_then(|_| std::fs::read_dir(root).ok());
    if let Some(entries) = entries {
        for entry in entries.flatten() {
            let path = entry.path();
            let bytes = measure(&path);
            total += bytes;
            if let Some(index) = known.iter().position(|candidate| *candidate == path) {
                buckets[index] = Some(bytes);
            }
            if migration_prefix
                .as_deref()
                .is_some_and(|prefix| is_migration_backup(&path, prefix))
            {
                migration_bytes += bytes;
            }
        }
    } else {
        // Preserve independent bucket checks if the root cannot be listed.
        total = measure(root);
        migration_bytes = migration_backups(paths)
            .iter()
            .map(|path| measure(path))
            .sum();
    }
    let [mcp_logs, skills, copies, db, wal, shm] =
        std::array::from_fn(|index| buckets[index].unwrap_or_else(|| measure(&known[index])));
    DiskBytes {
        total,
        database: db + wal + shm,
        mcp_logs,
        skills,
        backups: copies + migration_bytes,
    }
}

/// Disk use by kind: the database (and roughly what fills it), artifacts,
/// logs, skills and backups.
pub fn usage(paths: &Paths, store: &Store) -> Result<Value> {
    usage_report(paths, store, || {
        storage_backup_listing(paths, |directory| std::fs::read_dir(directory), false)
    })
    .map(|(report, _)| report)
}

pub(crate) fn storage_usage(paths: &Paths, store: &Store) -> Result<Value> {
    storage_usage_with_reader(paths, store, |directory| std::fs::read_dir(directory))
}

fn storage_usage_with_reader(
    paths: &Paths,
    store: &Store,
    read_dir: impl FnOnce(&Path) -> std::io::Result<std::fs::ReadDir>,
) -> Result<Value> {
    let (mut report, last_daily) = usage_report(paths, store, || {
        storage_backup_listing(paths, read_dir, true)
    })?;
    report["last_backup"] = json!(last_daily.and_then(|path| {
        std::fs::metadata(&path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .map(|_| path.display().to_string())
    }));
    Ok(report)
}

fn usage_report(
    paths: &Paths,
    store: &Store,
    backup_listing: impl FnOnce() -> StorageBackupListing,
) -> Result<(Value, Option<PathBuf>)> {
    let (artifact_count, artifact_bytes) = crate::artifacts::usage(store)?;
    let inside = store.content_bytes()?;
    let (tool_store_bytes, orphaned_namespaces, orphaned_bytes) = store.tool_store_usage()?;
    let snapshots = store.run_file_usage()?;
    let routing = &inside["routing"];
    let routing_calls = routing["calls"]["rows"].as_u64().unwrap_or(0);
    let routing_tasks = routing["tasks"]["rows"].as_u64().unwrap_or(0);
    let routing_links = routing["links"]["rows"].as_u64().unwrap_or(0);
    let routing_payload_bytes = routing["calls"]["payload_bytes"]
        .as_u64()
        .unwrap_or(0)
        .saturating_add(routing["tasks"]["payload_bytes"].as_u64().unwrap_or(0));
    let routing_link_id_bytes = routing["links"]["id_bytes"].as_u64().unwrap_or(0);
    let oversized_mcp_logs = crate::mcp_log::over_limit(paths);
    let log_detail = if oversized_mcp_logs == 0 {
        "daemon and MCP server logs".to_owned()
    } else {
        format!("daemon and MCP server logs ({oversized_mcp_logs} MCP logs over 2 MB)")
    };
    let disk = disk_bytes(paths, path_bytes);
    let StorageBackupListing {
        before_restore,
        last_daily,
    } = backup_listing();
    let rows = vec![
        json!({"kind": "database", "bytes": disk.database, "detail": "formless.db (with its WAL)"}),
        json!({"kind": "sessions", "bytes": inside["messages"], "detail": "messages, inside the database", "inside_db": true}),
        json!({"kind": "invocation logs", "bytes": inside["invocations"], "detail": "Tool inputs and outputs, inside the database", "inside_db": true}),
        json!({"kind": "tool versions", "bytes": inside["tool_versions"], "detail": "every version's code, inside the database", "inside_db": true}),
        json!({"kind": "Tool store", "bytes": tool_store_bytes, "orphaned_namespaces": orphaned_namespaces, "orphaned_bytes": orphaned_bytes, "detail": format!("inside the database, {orphaned_namespaces} shared namespaces without a Tool version ({} retained)", human_bytes(orphaned_bytes as u64)), "inside_db": true}),
        json!({"kind": "file snapshots", "bytes": snapshots.retained_bytes.saturating_add(snapshots.after_state_bytes), "rows": snapshots.rows, "retained_files": snapshots.retained_files, "before_bytes": snapshots.before_bytes, "metadata_bytes": snapshots.metadata_bytes, "after_state_bytes": snapshots.after_state_bytes, "detail": format!("{} recorded paths, {} retained snapshots, inside the database", snapshots.rows, snapshots.retained_files), "inside_db": true}),
        json!({"kind": "routing receipts", "bytes": routing_payload_bytes.saturating_add(routing_link_id_bytes), "calls": routing_calls, "tasks": routing_tasks, "links": routing_links, "payload_bytes": routing_payload_bytes, "link_id_bytes": routing_link_id_bytes, "detail": format!("{routing_calls} calls, {routing_tasks} tasks, {routing_links} links; UTF-8 payload and link-ID bytes are logical only, excluding indexes and SQLite page overhead"), "inside_db": true}),
        json!({"kind": "artifacts", "bytes": artifact_bytes, "detail": format!("{artifact_count} stored outputs")}),
        json!({"kind": "logs", "bytes": crate::logs::log_usage(paths) + disk.mcp_logs, "detail": log_detail, "oversized_mcp_logs": oversized_mcp_logs}),
        json!({"kind": "skills", "bytes": disk.skills, "detail": "installed skill files"}),
        json!({"kind": "backups", "bytes": disk.backups, "detail": "daily, pre-migration and before-restore database copies", "before_restore": before_restore, "before_restore_keep": RESTORE_BACKUPS_KEEP}),
    ];
    Ok((
        json!({"data_dir": paths.data_dir.display().to_string(), "total_bytes": disk.total, "kinds": rows}),
        last_daily,
    ))
}

/// What `gc` would free (dry run) or freed: one row per kind.
pub fn gc(paths: &Paths, store: &Store, cfg: &Config, dry_run: bool) -> Result<Value> {
    gc_inner(
        paths,
        store,
        cfg,
        dry_run,
        true,
        chrono::Utc::now().timestamp_millis(),
        |_| {},
    )
    .map(|(report, _)| report)
}

pub(crate) fn gc_deferred_vacuum(
    paths: &Paths,
    store: &Store,
    cfg: &Config,
    dry_run: bool,
    notify_expired: impl FnMut(String),
) -> Result<(Value, bool)> {
    gc_inner(
        paths,
        store,
        cfg,
        dry_run,
        false,
        chrono::Utc::now().timestamp_millis(),
        notify_expired,
    )
}

#[cfg(test)]
pub(crate) fn gc_at(
    paths: &Paths,
    store: &Store,
    cfg: &Config,
    dry_run: bool,
    now_ms: i64,
) -> Result<Value> {
    gc_inner(paths, store, cfg, dry_run, true, now_ms, |_| {}).map(|(report, _)| report)
}

fn gc_inner(
    paths: &Paths,
    store: &Store,
    cfg: &Config,
    dry_run: bool,
    vacuum_here: bool,
    now_ms: i64,
    mut notify_expired: impl FnMut(String),
) -> Result<(Value, bool)> {
    let free = store.free_bytes()?;
    let mut rows = Vec::new();
    // Artifacts past their retention.
    let (n, bytes) = if dry_run {
        crate::artifacts::gc_preview(store, &cfg.artifacts)?
    } else {
        let (c, sessions) = crate::artifacts::gc_with_expired_sessions(store, &cfg.artifacts)?;
        for session_id in sessions {
            notify_expired(session_id);
        }
        (c.files, c.bytes)
    };
    // Files the database lost track of (#609).
    if !dry_run {
        crate::artifacts::reconcile(
            store,
            &paths.data_dir.join("artifacts"),
            std::time::Duration::from_secs(3600),
        )?;
    }
    rows.push(json!({"kind": "artifacts", "items": n, "bytes": bytes,
        "detail": format!("older than {} days or over {} MB (artifacts.*)", cfg.artifacts.max_age_days, cfg.artifacts.max_total_mb)}));
    // Expiry releases recovery payload while preserving the latest path history.
    let snapshots = store.retain_run_files(&cfg.run_files, dry_run)?;
    rows.push(json!({"kind": "file snapshots", "items": snapshots.files, "runs": snapshots.runs,
        "bytes": snapshots.bytes, "pinned_bytes": snapshots.pinned_bytes,
        "remaining_bytes": snapshots.remaining_bytes, "over_budget_bytes": snapshots.over_budget_bytes,
        "detail": format!("keep {} Runs per Session, {} days, {} MiB (run_files.*); active/latest Runs protected; expired paths remain listed", cfg.run_files.keep_runs_per_session, cfg.run_files.max_age_days, cfg.run_files.max_total_mb)}));
    let routing = store.routing_receipt_gc(cfg, now_ms, dry_run)?;
    rows.push(json!({"kind": "routing receipts", "items": routing.items(), "bytes": 0,
        "calls": routing.calls, "tasks": routing.tasks, "links": routing.links,
        "fully_orphaned_links": routing.fully_orphaned_links,
        "logical_bytes": routing.logical_bytes(),
        "detail": format!("{} calls, {} tasks, {} links ({} fully orphaned); per-provider opt-in via provider.routing_retention_days, effective horizon max(retention, routing_window_days); fully orphaned links are removed only with retention enabled, unresolved one-ended links are preserved unless their persisted task expires; {} logical bytes are not immediate database-file shrinkage", routing.calls, routing.tasks, routing.links, routing.fully_orphaned_links, routing.logical_bytes())}));
    // MCP logs cut to their last part.
    let (n, bytes) = crate::mcp_log::compact_logs(paths, crate::mcp_log::KEEP_BYTES, dry_run)?;
    rows.push(json!({"kind": "MCP logs", "items": n, "bytes": bytes,
        "detail": "cut to their last 1 MB"}));
    // Recovery copies are removed only after a newer one has actually passed
    // structural verification. An active failed-migration receipt pins its copy.
    let migrations = migration_backups(paths);
    let receipt_path = paths.db_file().with_extension("migration-backup.json");
    let pin_result: Result<Option<String>> = (|| {
        let bytes = match std::fs::read(&receipt_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("read pinned migration recovery receipt"),
        };
        let receipt: Value =
            serde_json::from_slice(&bytes).context("parse pinned migration recovery receipt")?;
        let name = receipt["backup_name"]
            .as_str()
            .context("migration recovery receipt has no backup_name")?;
        let prefix = format!(
            "{}.v",
            paths
                .db_file()
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
        );
        if Path::new(name).file_name().and_then(|p| p.to_str()) != Some(name)
            || !name.starts_with(&prefix)
            || !name.ends_with(".bak")
        {
            return Err(anyhow!("invalid pinned migration recovery filename"));
        }
        Ok(Some(name.to_string()))
    })();
    let (pin, pin_error) = match pin_result {
        Ok(pin) => (pin, None),
        Err(error) => {
            tracing::warn!("migration retention blocked by recovery receipt: {error:#}");
            (
                None,
                Some(format!("recovery receipt unreadable or invalid: {error:#}")),
            )
        }
    };
    let candidates: Vec<_> = migrations
        .iter()
        .skip(MIGRATION_BACKUPS_KEEP)
        .filter(|p| p.file_name().and_then(|n| n.to_str()) != pin.as_deref())
        .cloned()
        .collect();
    let mut removed = Vec::new();
    let mut bytes = 0;
    let mut verification_error = pin_error;
    if !candidates.is_empty() && verification_error.is_none() {
        let newest = migrations
            .first()
            .expect("candidates require a newest copy");
        if dry_run {
            // A preview never writes verification receipts or guesses that an
            // unverified snapshot will pass. Show the gate instead.
            if crate::backup_verification::verified(paths, newest).is_some() {
                removed = candidates;
                bytes = removed.iter().map(|p| path_bytes(p)).sum();
            } else {
                verification_error = Some("newest copy needs verification".to_string());
            }
        } else {
            match crate::backup_verification::verify(paths, newest) {
                Ok(_) => {
                    for path in candidates {
                        let size = path_bytes(&path);
                        crate::backup_verification::remove_copy(paths, &path)?;
                        bytes += size;
                        tracing::info!("pruned verified migration backup {}", path.display());
                        store.audit(
                            "daemon",
                            "backup.prune",
                            &format!(
                                "{} ({size} bytes); newest {} verified",
                                path.display(),
                                newest.display()
                            ),
                        )?;
                        removed.push(path);
                    }
                }
                Err(error) => {
                    tracing::warn!("migration backup retention skipped: {error:#}");
                    verification_error = Some(format!("{error:#}"));
                }
            }
        }
    }
    rows.push(json!({"kind":"migration backups","items":removed.len(),"bytes":bytes,
        "detail":format!("keep newest {MIGRATION_BACKUPS_KEEP} and receipt-pinned recovery; verify newest before pruning"),"verification_error":verification_error}));
    // Free pages left behind in the database.
    let vacuum_needed = !dry_run && store.free_bytes()? > 0;
    if vacuum_here && vacuum_needed {
        store.vacuum()?;
    }
    rows.push(
        json!({"kind": "database free space", "items": 0, "bytes": free,
        "detail": "reclaimed with VACUUM"}),
    );
    let total: u64 = rows.iter().map(|r| r["bytes"].as_u64().unwrap_or(0)).sum();
    Ok((
        json!({"dry_run": dry_run, "total_bytes": total, "kinds": rows}),
        vacuum_needed,
    ))
}

fn parse_backup_stamp(stamp: &str) -> Option<chrono::NaiveDateTime> {
    chrono::NaiveDateTime::parse_from_str(stamp.split('-').next()?, "%Y%m%dT%H%M%S%.fZ").ok()
}

/// Fixed-width fractional UTC time keeps filename order chronological;
/// a random suffix also distinguishes calls made within one clock tick.
fn backup_stamp() -> String {
    format!(
        "{}-{}",
        chrono::Utc::now().format("%Y%m%dT%H%M%S%.9fZ"),
        uuid::Uuid::new_v4()
    )
}

/// A consistent copy of the database into `backups/`, keeping the newest
/// `keep` (SPEC §9.6). Returns the new file.
pub fn backup(paths: &Paths, store: &Store, keep: usize) -> Result<PathBuf> {
    let dest = backup_destination(paths)?;
    store.backup_into(&dest)?;
    verify_backup_snapshot(paths, &dest)?;
    finish_backup(paths, store, keep, dest)
}

pub(crate) fn create_backup_snapshot(paths: &Paths, source: &Store) -> Result<PathBuf> {
    create_backup_snapshot_with_compactor(paths, source, Store::vacuum_database)
}

fn create_backup_snapshot_with_compactor(
    paths: &Paths,
    source: &Store,
    compact: impl FnOnce(&Path) -> Result<()>,
) -> Result<PathBuf> {
    let dest = backup_destination(paths)?;
    source.backup_incrementally_into(&dest, compact)?;
    verify_backup_snapshot(paths, &dest)?;
    Ok(dest)
}

fn verify_backup_snapshot(paths: &Paths, dest: &Path) -> Result<()> {
    if let Err(error) = crate::backup_verification::verify(paths, dest)
        .context("verify new backup before retention")
    {
        if let Err(cleanup_error) = crate::backup_verification::remove_copy(paths, dest) {
            tracing::warn!(
                "could not remove unverified backup {}: {cleanup_error:#}",
                dest.display()
            );
        }
        for suffix in ["-wal", "-shm", "-journal"] {
            let sidecar = PathBuf::from(format!("{}{suffix}", dest.display()));
            let _ = std::fs::remove_file(sidecar);
        }
        return Err(error);
    }
    Ok(())
}

pub(crate) fn finish_backup(
    paths: &Paths,
    store: &Store,
    keep: usize,
    dest: PathBuf,
) -> Result<PathBuf> {
    let mut all = list_backups(paths);
    all.reverse(); // newest first
                   // Always retain this verified destination, including after clock rollback
                   // or when an old file has a future timestamp in its name.
    let mut others_kept = 0usize;
    for old in &all {
        if old == &dest {
            continue;
        }
        if others_kept < keep.max(1) - 1 {
            others_kept += 1;
            continue;
        }
        crate::backup_verification::remove_copy(paths, old)?;
        tracing::info!("pruned daily backup {}", old.display());
        store.audit(
            "daemon",
            "backup.prune",
            &format!(
                "daily {}; newest {} verified",
                old.display(),
                dest.display()
            ),
        )?;
    }
    Ok(dest)
}

fn backup_destination(paths: &Paths) -> Result<PathBuf> {
    let dir = backup_dir(paths);
    std::fs::create_dir_all(&dir)?;
    let stamp = backup_stamp();
    Ok(dir.join(format!("formless-{stamp}.db")))
}

/// Daily snapshots, oldest first (independent from restore retention).
pub fn list_backups(paths: &Paths) -> Vec<PathBuf> {
    list_copies(paths, "formless-", ".db")
}

/// Before-restore recovery points, oldest first.
pub fn list_restore_backups(paths: &Paths) -> Vec<PathBuf> {
    storage_backup_listing(paths, |directory| std::fs::read_dir(directory), false).before_restore
}

#[derive(Debug, Default)]
struct StorageBackupListing {
    before_restore: Vec<PathBuf>,
    last_daily: Option<PathBuf>,
}

fn storage_backup_listing(
    paths: &Paths,
    read_dir: impl FnOnce(&Path) -> std::io::Result<std::fs::ReadDir>,
    include_last_daily: bool,
) -> StorageBackupListing {
    let mut before_restore = Vec::new();
    let mut daily = Vec::new();
    for entry in read_dir(&backup_dir(paths)).into_iter().flatten().flatten() {
        if !entry.file_type().is_ok_and(|file_type| file_type.is_file()) {
            continue;
        }
        let path = entry.path();
        if include_last_daily && copy_name_matches(&path, "formless-", ".db") {
            daily.push(path.clone());
        }
        if copy_name_matches(&path, "before-restore-", ".db")
            || copy_name_matches(&path, "formless.db.pre-restore-", "")
        {
            before_restore.push(path);
        }
    }
    sort_restore_copies(&mut before_restore);
    sort_copy_paths(&mut daily, "formless-", ".db");
    StorageBackupListing {
        before_restore,
        last_daily: if include_last_daily {
            daily.pop()
        } else {
            None
        },
    }
}

// New names have no extension, so require the *entire* generated stamp. A
// prefix match alone would mistake a selected snapshot's WAL/SHM for backups.
fn valid_recovery_stamp(stamp: &str) -> bool {
    let Some((timestamp, id)) = stamp.split_once('-') else {
        return false;
    };
    parse_backup_stamp(timestamp).is_some() && id.len() == 36 && uuid::Uuid::parse_str(id).is_ok()
}

fn copy_name_matches(path: &Path, prefix: &str, suffix: &str) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        n.starts_with(prefix)
            && n.ends_with(suffix)
            && (suffix != "" || n.strip_prefix(prefix).is_some_and(valid_recovery_stamp))
    })
}

fn copy_sort_key(
    path: &Path,
    prefix: &str,
    suffix: &str,
) -> (Option<chrono::NaiveDateTime>, PathBuf) {
    let at = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix(prefix))
        .and_then(|n| n.strip_suffix(suffix))
        .and_then(parse_backup_stamp);
    (at, path.to_path_buf())
}

fn sort_copy_paths(found: &mut [PathBuf], prefix: &str, suffix: &str) {
    found.sort_by_cached_key(|path| copy_sort_key(path, prefix, suffix));
}

fn sort_restore_copies(copies: &mut [PathBuf]) {
    copies.sort_by_cached_key(|path| {
        let at = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|name| {
                name.strip_prefix("formless.db.pre-restore-").or_else(|| {
                    name.strip_prefix("before-restore-")
                        .and_then(|n| n.strip_suffix(".db"))
                })
            })
            .and_then(parse_backup_stamp);
        (at, path.clone())
    });
}

fn list_copies(paths: &Paths, prefix: &str, suffix: &str) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(backup_dir(paths))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .filter(|p| copy_name_matches(p, prefix, suffix))
        .collect();
    sort_copy_paths(&mut found, prefix, suffix);
    found
}

/// When the newest rotated backup was taken.
pub fn last_backup(paths: &Paths) -> Option<(PathBuf, std::time::SystemTime)> {
    let last = list_backups(paths).pop()?;
    let at = std::fs::metadata(&last).and_then(|m| m.modified()).ok()?;
    Some((last, at))
}

/// Replace the database with `file` (the daemon must be stopped). The file
/// is checked first (a Formless database this build can open), and the
/// current database is backed up next to it. Returns that backup.
pub fn restore(paths: &Paths, file: &Path) -> Result<PathBuf> {
    restore_report(paths, file).map(|outcome| outcome.saved)
}

#[derive(Debug)]
pub struct RestoreReport {
    pub saved: PathBuf,
    /// A failed diagnostic never turns a completed atomic replacement into a
    /// purported failed restore. The caller must surface the explicit warning.
    pub references: std::result::Result<crate::restore_references::Report, String>,
}

impl RestoreReport {
    pub fn warnings(&self) -> Vec<String> {
        match &self.references {
            Ok(report) => report.warnings(),
            Err(error) => vec![format!("database restored, but file-reference check could not complete: {error}; file recovery is unverified")],
        }
    }
}

pub fn restore_report(paths: &Paths, file: &Path) -> Result<RestoreReport> {
    restore_with(paths, file, |stage, db| {
        std::fs::rename(stage, db).context("atomically replace the profile database")
    })
}

// The replace boundary permits deterministic failure testing without global
// hooks. Both guards stay alive until migration, checkpoint and replacement end.
fn restore_with(
    paths: &Paths,
    file: &Path,
    replace: impl FnOnce(&Path, &Path) -> Result<()>,
) -> Result<RestoreReport> {
    restore_with_check(paths, file, replace, crate::restore_references::inspect)
}

// The diagnostic boundary permits a deterministic post-commit failure without
// malformed source schemas, environment hooks or weakening staged verification.
fn restore_with_check(
    paths: &Paths,
    file: &Path,
    replace: impl FnOnce(&Path, &Path) -> Result<()>,
    inspect: impl FnOnce(&Path, &Paths) -> Result<crate::restore_references::Report>,
) -> Result<RestoreReport> {
    let _gate = crate::profile_lock::ProfileLock::launcher(paths, std::time::Duration::ZERO)?;
    let _owner = crate::profile_lock::ProfileLock::owner(paths)?;
    if crate::daemon::endpoint_occupied(paths)? {
        return Err(anyhow!(
            "a daemon is still reachable; stop it before restoring"
        ));
    }
    let probe =
        rusqlite::Connection::open_with_flags(file, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("cannot open {}", file.display()))?;
    let ok: String = probe
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .context("not a SQLite database")?;
    if ok != "ok" {
        return Err(anyhow!(
            "{} failed its integrity check: {ok}",
            file.display()
        ));
    }
    let version: i64 = probe.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let has_sessions: bool = probe.query_row(
        "SELECT count(*) > 0 FROM sqlite_master WHERE type='table' AND name='sessions'",
        [],
        |r| r.get(0),
    )?;
    if !has_sessions {
        return Err(anyhow!("{} is not a Formless database", file.display()));
    }
    if version > crate::storage::SCHEMA_VERSION {
        return Err(anyhow!(
            "{} is schema v{version}, newer than this build (v{}); upgrade formless first",
            file.display(),
            crate::storage::SCHEMA_VERSION
        ));
    }
    let db = paths.db_file();
    let dir = backup_dir(paths);
    std::fs::create_dir_all(&dir)?;
    let saved = dir.join(format!("formless.db.pre-restore-{}", backup_stamp()));
    if db.exists() {
        // Never migrate the current file: it may itself need recovery.
        let current =
            rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        snapshot_into(&current, &saved)
            .with_context(|| format!("back up current database to {}", saved.display()))?;
        #[cfg(unix)]
        std::fs::File::open(&dir)?.sync_all()?;
    }
    let stage =
        RestoreStage(db.with_file_name(format!(".formless-restore-{}.db", uuid::Uuid::new_v4())));
    let result = (|| -> Result<()> {
        // Capture the source WAL, including committed uncheckpointed rows.
        snapshot_into(&probe, &stage.0)?;
        drop(probe);
        // Close the selected snapshot before pruning: Windows may refuse to
        // delete an open old recovery point. Retention also applies on a failed
        // migration, so repeated failures cannot grow recovery copies forever.
        let all = list_restore_backups(paths);
        // Both naming generations share one bound. Preserve the new displaced
        // copy across clock rollback, and preserve a selected recovery source.
        let source = std::fs::canonicalize(file).ok();
        let protected: Vec<_> = all
            .iter()
            .filter(|p| {
                **p == saved
                    || source.as_ref().is_some_and(|source| {
                        std::fs::canonicalize(p).ok().as_ref() == Some(source)
                    })
            })
            .collect();
        let mut remaining = RESTORE_BACKUPS_KEEP.saturating_sub(protected.len());
        for old in all.iter().rev() {
            if protected.contains(&old) {
                continue;
            }
            if remaining > 0 {
                remaining -= 1;
                continue;
            }
            crate::backup_verification::remove_copy(paths, old)?;
        }
        #[cfg(unix)]
        std::fs::File::open(&dir)?.sync_all()?;
        drop(Store::open(&stage.0)?);
        let staged = rusqlite::Connection::open(&stage.0)?;
        let ok: String = staged.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        if ok != "ok" {
            return Err(anyhow!("staged restore failed integrity check: {ok}"));
        }
        checkpoint(&staged)?;
        staged.pragma_update(None, "journal_mode", "DELETE")?;
        drop(staged);
        crate::backup_verification::inspect(&stage.0)
            .context("verify migrated restore stage before replacing the destination")?;
        sync_file(&stage.0)?;
        // Fold any old WAL into the old canonical file before removing its
        // sidecars. If replacement fails, that old file remains complete.
        if db.exists() {
            let current = rusqlite::Connection::open_with_flags(
                &db,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
            )?;
            checkpoint(&current)?;
        }
        for suffix in ["-wal", "-shm"] {
            match std::fs::remove_file(format!("{}{suffix}", db.display())) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        replace(&stage.0, &db)?;
        #[cfg(unix)]
        std::fs::File::open(&paths.data_dir)?.sync_all()?;
        Ok(())
    })();
    result.with_context(|| {
        if saved.is_file() {
            format!("restore did not complete; recovery copy at {}",saved.display())
        } else {
            "restore did not complete; the destination had no database, so no displaced-database recovery copy was created".to_string()
        }
    })?;
    // Both ownership guards remain held while checking the restored rows.
    let references = inspect(&db, paths).map_err(|error| format!("{error:#}"));
    let outcome = RestoreReport { saved, references };
    for warning in outcome.warnings() {
        tracing::warn!("{warning}");
    }
    Ok(outcome)
}

fn snapshot_into(conn: &rusqlite::Connection, path: &Path) -> Result<()> {
    // SQLite permits an existing empty destination; reserve it privately before
    // the first database byte is written and never overwrite a prior snapshot.
    reserve_private(path)?;
    if let Err(error) = conn.execute("VACUUM INTO ?1", [path.to_string_lossy().as_ref()]) {
        let _ = std::fs::remove_file(path);
        return Err(error.into());
    }
    sync_file(path)
}

fn sync_file(path: &Path) -> Result<()> {
    // FlushFileBuffers on Windows requires a writable handle.
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .sync_all()?;
    Ok(())
}

fn reserve_private(path: &Path) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?;
    Ok(())
}

fn checkpoint(conn: &rusqlite::Connection) -> Result<()> {
    let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
    if busy != 0 {
        return Err(anyhow!(
            "database is busy; close other database clients before restoring"
        ));
    }
    Ok(())
}

struct RestoreStage(PathBuf);
impl Drop for RestoreStage {
    fn drop(&mut self) {
        // Only this random staging namespace; preserve all canonical recovery
        // receipts and copies from ordinary failed migrations (#1208).
        if let (Some(parent), Some(stem)) =
            (self.0.parent(), self.0.file_name().and_then(|n| n.to_str()))
        {
            if let Ok(entries) = std::fs::read_dir(parent) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if name == stem
                        || name.starts_with(&format!("{stem}-"))
                        || name.starts_with(&format!("{stem}.v"))
                        || entry.path() == self.0.with_extension("migration-backup.json")
                    {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
        }
    }
}

/// The daemon's own memory (RSS bytes), CPU % and CPU time, from `ps`
/// (none on Windows).
pub fn process_usage(pid: u32) -> Value {
    #[cfg(unix)]
    {
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=,%cpu=,time=", "-p", &pid.to_string()])
            .output();
        if let Ok(o) = out {
            let text = String::from_utf8_lossy(&o.stdout);
            let f: Vec<&str> = text.split_whitespace().collect();
            if let [rss, cpu, time, ..] = f.as_slice() {
                return json!({
                    "memory_bytes": rss.parse::<u64>().ok().map(|k| k * 1024),
                    "cpu_percent": cpu.parse::<f64>().ok(),
                    "cpu_percent_semantics": process_cpu_semantics(),
                    "cpu_time": time,
                });
            }
        }
        json!({})
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        json!({})
    }
}

#[cfg(unix)]
fn process_cpu_semantics() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        "lifetime_average"
    }
    #[cfg(target_os = "macos")]
    {
        "decaying_average"
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        "best_effort"
    }
}

pub fn cpu_percent_semantics_label(semantics: Option<&str>) -> &'static str {
    match semantics {
        Some("lifetime_average") => "lifetime average",
        Some("decaying_average") => "decaying average",
        _ => "best-effort",
    }
}

/// "1.2 MB".
pub fn human_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_percent_semantics_labels_are_explicit_and_conservative() {
        assert_eq!(
            cpu_percent_semantics_label(Some("lifetime_average")),
            "lifetime average"
        );
        assert_eq!(
            cpu_percent_semantics_label(Some("decaying_average")),
            "decaying average"
        );
        assert_eq!(
            cpu_percent_semantics_label(Some("best_effort")),
            "best-effort"
        );
        assert_eq!(cpu_percent_semantics_label(None), "best-effort");
    }

    #[cfg(unix)]
    #[test]
    fn process_cpu_semantics_match_the_target_os() {
        let expected = if cfg!(target_os = "linux") {
            "lifetime_average"
        } else if cfg!(target_os = "macos") {
            "decaying_average"
        } else {
            "best_effort"
        };
        assert_eq!(process_cpu_semantics(), expected);
    }

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> (Self, Paths) {
            let base = std::env::temp_dir().join(format!("fl-restore-{}", uuid::Uuid::new_v4()));
            let paths = Paths::from_dirs(base.join("d"), base.join("c")).unwrap();
            (Self(base), paths)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn legacy_storage_backup_listing(paths: &Paths) -> StorageBackupListing {
        let mut before_restore = list_copies(paths, "before-restore-", ".db");
        before_restore.extend(list_copies(paths, "formless.db.pre-restore-", ""));
        sort_restore_copies(&mut before_restore);
        StorageBackupListing {
            before_restore,
            last_daily: list_copies(paths, "formless-", ".db").pop(),
        }
    }

    #[test]
    fn reader_backup_snapshot_is_verified_and_contains_current_rows() {
        let (fixture, paths) = Fixture::new();
        let store = Store::open(&paths.db_file()).unwrap();
        let session = store.create_session(Some("backup fixture".into())).unwrap();
        let database = paths.db_file();
        {
            let connection = rusqlite::Connection::open(&database).unwrap();
            connection
                .execute_batch("CREATE TABLE backup_compaction_fixture(payload BLOB NOT NULL)")
                .unwrap();
            connection
                .execute(
                    "INSERT INTO backup_compaction_fixture(payload) VALUES (?1)",
                    rusqlite::params![vec![0x5au8; 2 * 1024 * 1024]],
                )
                .unwrap();
            connection
                .execute("DELETE FROM backup_compaction_fixture", [])
                .unwrap();
            connection
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .unwrap();
        }
        let source_stats = rusqlite::Connection::open(&database).unwrap();
        let source_freelist: i64 = source_stats
            .query_row("PRAGMA freelist_count", [], |row| row.get(0))
            .unwrap();
        let source_bytes = path_bytes(&database);
        assert!(
            source_freelist > 0,
            "fixture should retain unused source pages"
        );
        let reader = Store::open_reader(&paths.db_file()).unwrap();

        let destination = create_backup_snapshot(&paths, &reader).unwrap();
        assert!(crate::backup_verification::verified(&paths, &destination).is_some());
        let copy = Store::open(&destination).unwrap();
        assert!(copy.get_session(&session.id).unwrap().is_some());
        let copied_stats = rusqlite::Connection::open(&destination).unwrap();
        let copied_freelist: i64 = copied_stats
            .query_row("PRAGMA freelist_count", [], |row| row.get(0))
            .unwrap();
        assert_eq!(copied_freelist, 0, "backup should discard unused pages");
        assert!(
            path_bytes(&destination) < source_bytes,
            "compacted backup should be smaller than the source database"
        );

        drop(copy);
        drop(copied_stats);
        drop(source_stats);
        drop(reader);
        drop(store);
        drop(fixture);
    }

    #[test]
    fn copied_backup_survives_compaction_failure_for_verification() {
        let (fixture, paths) = Fixture::new();
        let store = Store::open(&paths.db_file()).unwrap();
        let session = store
            .create_session(Some("compaction failure fixture".into()))
            .unwrap();
        let destination = create_backup_snapshot_with_compactor(&paths, &store, |_| {
            Err(anyhow!("injected no-space VACUUM failure"))
        })
        .unwrap_or_else(|error| {
            panic!("a valid copied database must survive compaction failure: {error:#}")
        });

        assert!(crate::backup_verification::verified(&paths, &destination).is_some());
        let copy = Store::open(&destination).unwrap();
        assert!(copy.get_session(&session.id).unwrap().is_some());

        drop(copy);
        drop(store);
        drop(fixture);
    }

    #[test]
    fn unverified_snapshot_is_discarded_without_replacing_last_backup() {
        let (fixture, paths) = Fixture::new();
        let store = Store::open(&paths.db_file()).unwrap();
        store
            .create_session(Some("verification failure fixture".into()))
            .unwrap();
        let previous = create_backup_snapshot(&paths, &store).unwrap();
        assert!(crate::backup_verification::verified(&paths, &previous).is_some());

        let failed = create_backup_snapshot_with_compactor(&paths, &store, |dest| {
            std::fs::write(dest, b"not a SQLite database")?;
            Ok(())
        });
        assert!(failed.is_err(), "corrupted copy should fail verification");

        let (last, _) = last_backup(&paths).expect("previous verified backup remains");
        assert_eq!(last, previous);
        assert_eq!(list_backups(&paths), vec![previous]);

        drop(store);
        drop(fixture);
    }

    fn seed_external_references(paths: &Paths, make_files: bool) -> Store {
        let store = Store::open(&paths.db_file()).unwrap();
        let artifact = paths.data_dir.join("artifacts/output.txt");
        store
            .save_artifact(None, artifact.to_str().unwrap(), "preview", 6)
            .unwrap();
        if make_files {
            std::fs::create_dir_all(artifact.parent().unwrap()).unwrap();
            std::fs::write(&artifact, "output").unwrap();
        }
        for version in [1, 2] {
            let directory = paths.data_dir.join(format!("skills/example/v{version}"));
            store
                .add_skill_version(
                    "example",
                    "fixture skill",
                    version,
                    directory.to_str().unwrap(),
                    "fixture",
                    "user",
                    false,
                )
                .unwrap();
            if make_files {
                std::fs::create_dir_all(&directory).unwrap();
                std::fs::write(directory.join("SKILL.md"), "# Example").unwrap();
            }
        }
        let conn = rusqlite::Connection::open(paths.db_file()).unwrap();
        conn.execute("UPDATE skills SET retired=1, enabled=0", [])
            .unwrap();
        drop(conn);
        store
    }

    #[test]
    fn fresh_restore_reports_missing_artifacts_and_all_skill_versions_without_deleting_rows() {
        let (fixture, source) = Fixture::new();
        let store = seed_external_references(&source, false);
        let backup = fixture.0.join("backup.db");
        store.backup_into(&backup).unwrap();
        let expected_artifacts = store.list_artifacts().unwrap();
        drop(store);
        let target =
            Paths::from_dirs(fixture.0.join("new-data"), fixture.0.join("new-config")).unwrap();
        let outcome = restore_report(&target, &backup).unwrap();
        let report = outcome.references.as_ref().unwrap();
        assert_eq!(report.artifacts.total, 1);
        assert_eq!(report.artifacts.missing, 1);
        assert_eq!(report.artifacts.foreign, 1);
        assert_eq!(
            report.skill_versions.total, 2,
            "old and current disabled/retired versions are both checked"
        );
        assert_eq!(report.skill_versions.missing, 2);
        assert_eq!(report.skill_versions.foreign, 2);
        assert_eq!(outcome.warnings().len(), 2);
        let restored = Store::open(&target.db_file()).unwrap();
        assert_eq!(
            restored.list_artifacts().unwrap(),
            expected_artifacts,
            "missing rows and paths are recovery clues, not garbage"
        );
        let conn = rusqlite::Connection::open_with_flags(
            target.db_file(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let versions: i64 = conn
            .query_row("SELECT count(*) FROM skill_versions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(versions, 2);
        drop(conn);
        drop(restored);
    }

    #[test]
    fn existing_source_files_are_foreign_to_a_fresh_restore_and_local_files_pass() {
        let (fixture, source) = Fixture::new();
        let store = seed_external_references(&source, true);
        let backup = fixture.0.join("backup.db");
        store.backup_into(&backup).unwrap();
        drop(store);
        let target =
            Paths::from_dirs(fixture.0.join("new-data"), fixture.0.join("new-config")).unwrap();
        let foreign = restore_report(&target, &backup).unwrap();
        let report = foreign.references.as_ref().unwrap();
        assert_eq!(report.artifacts.missing, 0);
        assert_eq!(
            report.artifacts.foreign, 1,
            "existing old-profile files do not certify portability"
        );
        assert_eq!(report.skill_versions.missing, 0);
        assert_eq!(report.skill_versions.foreign, 2);
        assert_eq!(foreign.warnings().len(), 2);
        let local = restore_report(&source, &backup).unwrap();
        let report = local.references.as_ref().unwrap();
        assert_eq!(report.artifacts.total, 1);
        assert_eq!(report.skill_versions.total, 2);
        assert!(!report.artifacts.has_issues() && !report.skill_versions.has_issues());
        assert!(local.warnings().is_empty());
        // A diagnostic alone is read-only, including database bytes and rows.
        let before = std::fs::read(source.db_file()).unwrap();
        assert_eq!(
            crate::restore_references::inspect(&source.db_file(), &source).unwrap(),
            *report
        );
        assert_eq!(std::fs::read(source.db_file()).unwrap(), before);
        // An existing old-version directory is still incomplete without its
        // manifest, even when the latest version remains readable.
        std::fs::remove_file(source.data_dir.join("skills/example/v1/SKILL.md")).unwrap();
        let incomplete = restore_report(&source, &backup).unwrap();
        let report = incomplete.references.as_ref().unwrap();
        assert_eq!(report.skill_versions.total, 2);
        assert_eq!(report.skill_versions.missing, 1);
        assert_eq!(report.skill_versions.foreign, 0);
    }

    #[test]
    fn reference_diagnostic_failure_is_a_warning_after_a_committed_restore() {
        let (fixture, target) = Fixture::new();
        let original = Store::open(&target.db_file()).unwrap();
        original.create_session(Some("old".into())).unwrap();
        drop(original);
        let source = fixture.0.join("source.db");
        let store = Store::open(&source).unwrap();
        store.create_session(Some("restored".into())).unwrap();
        drop(store);
        let outcome = restore_with_check(
            &target,
            &source,
            |stage, db| {
                std::fs::rename(stage, db)?;
                Ok(())
            },
            |db, _| {
                let committed = rusqlite::Connection::open_with_flags(
                    db,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )?;
                let name: String =
                    committed.query_row("SELECT name FROM sessions", [], |row| row.get(0))?;
                assert_eq!(name, "restored", "injection runs only after commit");
                Err(anyhow!("injected reference diagnostic unavailable"))
            },
        )
        .unwrap();
        assert!(outcome.references.is_err());
        assert!(outcome.warnings()[0]
            .contains("database restored, but file-reference check could not complete"));
        assert!(outcome.saved.is_file());
        let restored = Store::open(&target.db_file()).unwrap();
        assert_eq!(restored.list_sessions().unwrap()[0].name, "restored");
        drop(restored);
    }

    #[test]
    fn restore_rejects_a_concurrent_owner_before_touching_database_or_backups() {
        let (_fixture, paths) = Fixture::new();
        std::fs::write(paths.db_file(), "unchanged").unwrap();
        let owner = crate::profile_lock::ProfileLock::owner(&paths).unwrap();
        let error = restore(&paths, &paths.data_dir.join("missing-source.db")).unwrap_err();
        assert!(error.to_string().contains("owned"));
        assert_eq!(
            std::fs::read_to_string(paths.db_file()).unwrap(),
            "unchanged"
        );
        assert!(!backup_dir(&paths).exists());
        drop(owner);
    }

    #[test]
    fn restore_stages_source_wal_and_keeps_original_on_injected_replace_failure() {
        let (fixture, paths) = Fixture::new();
        let original = Store::open(&paths.db_file()).unwrap();
        original.create_session(Some("original".into())).unwrap();
        drop(original);
        let source = fixture.0.join("source.db");
        let source_store = Store::open(&source).unwrap();
        source_store
            .create_session(Some("committed in source WAL".into()))
            .unwrap();
        assert!(path_bytes(&PathBuf::from(format!("{}-wal", source.display()))) > 0);
        let error = restore_with(&paths, &source, |stage, db| {
            assert_eq!(
                stage.parent(),
                db.parent(),
                "replacement stays on the same filesystem"
            );
            assert!(
                crate::profile_lock::ProfileLock::try_owner(&paths)?.is_none(),
                "ownership spans replacement"
            );
            let conn = rusqlite::Connection::open(stage)?;
            let name: String = conn.query_row("SELECT name FROM sessions", [], |r| r.get(0))?;
            assert_eq!(name, "committed in source WAL");
            Err(anyhow!("injected replacement failure"))
        })
        .unwrap_err();
        assert!(format!("{error:#}").contains("injected replacement failure"));
        let current = Store::open(&paths.db_file()).unwrap();
        assert_eq!(current.list_sessions().unwrap()[0].name, "original");
        drop(current);
        assert_eq!(list_restore_backups(&paths).len(), 1);
        assert!(
            std::fs::read_dir(&paths.data_dir)
                .unwrap()
                .flatten()
                .all(|e| !e
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".formless-restore-")),
            "staging database, sidecars and migration receipts are cleaned"
        );
        restore(&paths, &source).unwrap();
        let current = Store::open(&paths.db_file()).unwrap();
        assert_eq!(
            current.list_sessions().unwrap()[0].name,
            "committed in source WAL"
        );
        drop(current);
        drop(source_store);
    }

    #[test]
    fn restore_retention_is_seven_and_independent_of_daily_backups_and_gc() {
        // A parallel sibling can fork while restore holds its launcher lock;
        // CLOEXEC closes the inherited descriptor at exec, not at fork. Run
        // this fixture in a single-test child after exec to avoid contention.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "housekeeping::tests::restore_retention_child_fixture",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "isolated restore retention fixture failed: {}\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
            "isolated restore retention fixture did not execute exactly one test:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    #[ignore = "private subprocess fixture for the restore retention test"]
    fn restore_retention_child_fixture() {
        restore_retention_assertions();
    }

    fn restore_retention_assertions() {
        let (fixture, paths) = Fixture::new();
        let current = Store::open(&paths.db_file()).unwrap();
        current.create_session(Some("original".into())).unwrap();
        let daily = backup(&paths, &current, 1).unwrap();
        let source = fixture.0.join("source.db");
        current.backup_into(&source).unwrap();
        drop(current);
        let mut copies = Vec::new();
        for _ in 0..9 {
            copies.push(restore(&paths, &source).unwrap());
        }
        assert_eq!(list_restore_backups(&paths), copies[2..]);
        assert!(!copies[0].exists() && !copies[1].exists());
        assert!(daily.is_file());
        let current = Store::open(&paths.db_file()).unwrap();
        backup(&paths, &current, 1).unwrap();
        assert!(!daily.exists());
        assert_eq!(list_backups(&paths).len(), 1);
        assert_eq!(list_restore_backups(&paths).len(), RESTORE_BACKUPS_KEEP);
        let report = usage(&paths, &current).unwrap();
        let row = report["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|k| k["kind"] == "backups")
            .unwrap();
        assert_eq!(
            row["before_restore"].as_array().unwrap().len(),
            RESTORE_BACKUPS_KEEP
        );
        let mut cfg = Config::default();
        cfg.daemon.backups_keep = 0;
        gc(&paths, &current, &cfg, false).unwrap();
        assert_eq!(list_restore_backups(&paths).len(), RESTORE_BACKUPS_KEEP);
        drop(current);
    }

    #[test]
    fn backups_rotate_and_restore_round_trips() {
        let base = std::env::temp_dir().join(format!("fl-hk-{}", uuid::Uuid::new_v4()));
        let paths = Paths::from_dirs(base.join("d"), base.join("c")).unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let store = Store::open(&paths.db_file()).unwrap();
        let s = store.create_session(Some("kept".into())).unwrap().id;
        let first = backup(&paths, &store, 2).unwrap();
        let original = std::fs::read(&first).unwrap();
        assert!(store
            .backup_into(&first)
            .unwrap_err()
            .to_string()
            .contains("already exists"));
        assert_eq!(
            std::fs::read(&first).unwrap(),
            original,
            "existing snapshots are untouched"
        );
        let second = backup(&paths, &store, 2).unwrap();
        assert_ne!(first, second);
        assert!(
            first.exists() && second.exists(),
            "rapid backups both survive"
        );
        let third = backup(&paths, &store, 2).unwrap();
        assert!(second < third, "filename order follows backup creation");
        let all = list_backups(&paths);
        assert_eq!(all.len(), 2, "rotated to backups_keep");
        assert!(!first.exists());
        // Changes after the backup are undone by restoring it.
        store.create_session(Some("later".into())).unwrap();
        // Retain real sidecars containing the later row, then put them back
        // after closing to simulate leftovers from the replaced database.
        let sidecars: Vec<_> = ["-wal", "-shm"]
            .into_iter()
            .map(|suffix| {
                let path = PathBuf::from(format!("{}{suffix}", paths.db_file().display()));
                let bytes = std::fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect();
        drop(store);
        for (path, bytes) in &sidecars {
            std::fs::write(path, bytes).unwrap();
        }
        let saved = restore(&paths, all.last().unwrap()).unwrap();
        assert!(saved.exists());
        assert!(
            sidecars.iter().all(|(path, _)| !path.exists()),
            "stale sidecars are removed"
        );
        let saved_again = restore(&paths, all.last().unwrap()).unwrap();
        assert_ne!(saved, saved_again);
        assert!(
            saved.exists() && saved_again.exists(),
            "restore safety copies survive"
        );
        let store = Store::open(&paths.db_file()).unwrap();
        let names: Vec<String> = store
            .list_sessions()
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, ["kept"]);
        assert!(store.get_session(&s).unwrap().is_some());
        // Not a database: refused.
        let junk = base.join("junk.db");
        std::fs::write(&junk, "hello").unwrap();
        assert!(restore(&paths, &junk).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn restore_refuses_corrupt_foreign_and_newer_databases_without_touching_live_data() {
        let base = std::env::temp_dir().join(format!("fl-hk-{}", uuid::Uuid::new_v4()));
        let paths = Paths::from_dirs(base.join("d"), base.join("c")).unwrap();
        let store = Store::open(&paths.db_file()).unwrap();
        store.create_session(Some("untouched".into())).unwrap();
        drop(store);
        let before = std::fs::read(paths.db_file()).unwrap();
        let refused = |file: &Path, reason: &str| {
            let error = restore(&paths, file).unwrap_err().to_string();
            assert!(error.contains(reason), "wrong refusal: {error}");
            assert_eq!(std::fs::read(paths.db_file()).unwrap(), before);
            assert!(
                !backup_dir(&paths).exists(),
                "refusal must not make a safety copy"
            );
        };

        let corrupt = base.join("corrupt.db");
        let conn = rusqlite::Connection::open(&corrupt).unwrap();
        conn.execute_batch("CREATE TABLE sessions(id TEXT); INSERT INTO sessions VALUES('bad');")
            .unwrap();
        let page: usize = conn
            .query_row(
                "SELECT rootpage FROM sqlite_master WHERE name='sessions'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let size: usize = conn
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .unwrap();
        drop(conn);
        let mut bytes = std::fs::read(&corrupt).unwrap();
        // Damage the leaf page's freeblock pointer while leaving SQLite's
        // header/schema readable: integrity_check returns a real corruption
        // report, rather than failing to open or parse the database.
        let offset = (page - 1) * size;
        bytes[offset + 1..offset + 3].copy_from_slice(&[0xff, 0xff]);
        std::fs::write(&corrupt, bytes).unwrap();
        refused(&corrupt, "failed its integrity check");

        let foreign = base.join("foreign.db");
        let conn = rusqlite::Connection::open(&foreign).unwrap();
        conn.execute_batch("CREATE TABLE unrelated(id TEXT);")
            .unwrap();
        drop(conn);
        refused(&foreign, "is not a Formless database");

        let newer = base.join("newer.db");
        let conn = rusqlite::Connection::open(&newer).unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE sessions(id TEXT); PRAGMA user_version={};",
            crate::storage::SCHEMA_VERSION + 1
        ))
        .unwrap();
        drop(conn);
        refused(&newer, "newer than this build");
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn failed_restore_migration_keeps_a_restorable_safety_copy() {
        let base = std::env::temp_dir().join(format!("fl-hk-{}", uuid::Uuid::new_v4()));
        let paths = Paths::from_dirs(base.join("d"), base.join("c")).unwrap();
        let store = Store::open(&paths.db_file()).unwrap();
        store.create_session(Some("original".into())).unwrap();
        drop(store);
        let old = base.join("old.db");
        let store = Store::open(&old).unwrap();
        store
            .create_session(Some("from broken backup".into()))
            .unwrap();
        drop(store);
        let conn = rusqlite::Connection::open(&old).unwrap();
        // Step 51 completes; step 52 fails because it needs run_usage.
        conn.execute_batch("DROP TABLE run_usage; PRAGMA user_version=50;")
            .unwrap();
        drop(conn);
        let error = restore(&paths, &old).unwrap_err();
        assert!(format!("{error:#}").contains("migrate database to v52"));
        let saved: Vec<_> = std::fs::read_dir(backup_dir(&paths))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(saved.len(), 1);
        assert!(error.to_string().contains(&saved[0].display().to_string()));
        let conn = rusqlite::Connection::open(paths.db_file()).unwrap();
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            crate::storage::SCHEMA_VERSION
        );
        assert_eq!(
            conn.query_row("SELECT name FROM sessions", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "original"
        );
        drop(conn);
        // The recovery point remains usable through the public restore path.
        let failed_copy = restore(&paths, &saved[0]).unwrap();
        assert!(failed_copy.exists());
        let store = Store::open(&paths.db_file()).unwrap();
        assert_eq!(store.list_sessions().unwrap()[0].name, "original");
        drop(store);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn rotated_backups_order_legacy_and_fractional_timestamps() {
        let base = std::env::temp_dir().join(format!("fl-hk-{}", uuid::Uuid::new_v4()));
        let paths = Paths::from_dirs(base.join("d"), base.join("c")).unwrap();
        std::fs::create_dir_all(backup_dir(&paths)).unwrap();
        let names = [
            "formless-20260101T120000Z.db",
            "formless-20260101T120000.123000000Z-unique.db",
            "formless-20260101T120001Z.db",
        ];
        let expected: Vec<_> = names.iter().map(|n| backup_dir(&paths).join(n)).collect();
        for path in expected.iter().rev() {
            std::fs::write(path, "backup").unwrap();
        }
        assert_eq!(list_backups(&paths), expected);
        assert_eq!(last_backup(&paths).unwrap().0, expected[2]);
        // Rotation must keep the fractional snapshot ahead of its legacy
        // whole-second predecessor, even when both share a UTC second.
        std::fs::remove_file(&expected[2]).unwrap();
        assert_eq!(last_backup(&paths).unwrap().0, expected[1]);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn migration_gc_keeps_newest_timestamps_across_schema_widths() {
        let base = std::env::temp_dir().join(format!("fl-hk-{}", uuid::Uuid::new_v4()));
        let paths = Paths::from_dirs(base.join("d"), base.join("c")).unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let store = Store::open(&paths.db_file()).unwrap();
        let mut copies = Vec::new();
        for (version, day) in [(8, 1), (9, 2), (51, 3), (52, 4)] {
            let copy = paths
                .data_dir
                .join(format!("formless.db.v{version}-202601{day:02}T120000Z.bak"));
            // Build the actual migration prefix at its stamped version, rather
            // than restamping a current schema or using non-SQLite bytes.
            let historical = crate::storage::schema_at(version).unwrap();
            historical
                .pragma_update(None, "user_version", version)
                .unwrap();
            historical.execute("INSERT INTO sessions(id,name,created_at,updated_at) VALUES('known','historical fixture','','')",[]).unwrap();
            historical
                .execute("VACUUM INTO ?1", [copy.to_str().unwrap()])
                .unwrap();
            copies.push(copy);
        }
        assert_eq!(
            migration_backups(&paths),
            copies.iter().rev().cloned().collect::<Vec<_>>()
        );
        let cfg = Config::default();
        let sizes: Vec<_> = copies.iter().map(|copy| path_bytes(copy)).collect();
        crate::backup_verification::verify(&paths, copies.last().unwrap()).unwrap();
        let receipt_bytes = path_bytes(&backup_dir(&paths));
        let before = usage(&paths, &store).unwrap();
        let backup_bytes = |u: &Value| {
            u["kinds"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["kind"] == "backups")
                .unwrap()["bytes"]
                .as_u64()
                .unwrap()
        };
        assert_eq!(
            backup_bytes(&before),
            sizes.iter().sum::<u64>() + receipt_bytes
        );
        let dry = gc(&paths, &store, &cfg, true).unwrap();
        let migration_row = |report: &Value| {
            report["kinds"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["kind"] == "migration backups")
                .unwrap()
                .clone()
        };
        assert_eq!(migration_row(&dry)["items"], 2);
        assert_eq!(migration_row(&dry)["bytes"], sizes[0] + sizes[1]);
        assert_eq!(
            path_bytes(&backup_dir(&paths)),
            receipt_bytes,
            "dry run never rewrites receipts"
        );
        assert!(
            copies.iter().all(|p| p.exists()),
            "dry run preserves all copies"
        );
        let removed = gc(&paths, &store, &cfg, false).unwrap();
        assert_eq!(migration_row(&removed)["items"], 2);
        assert_eq!(migration_row(&removed)["bytes"], sizes[0] + sizes[1]);
        assert!(!copies[0].exists() && !copies[1].exists());
        assert!(copies[2].exists() && copies[3].exists());
        assert_eq!(
            migration_backups(&paths),
            vec![copies[3].clone(), copies[2].clone()]
        );
        assert_eq!(
            backup_bytes(&usage(&paths, &store).unwrap()),
            sizes[2] + sizes[3] + path_bytes(&backup_dir(&paths))
        );
        drop(store);
        let _ = std::fs::remove_dir_all(base);
    }

    fn legacy_disk_bytes(paths: &Paths, mut measure: impl FnMut(&Path) -> u64) -> DiskBytes {
        let root = &paths.data_dir;
        let mcp_logs = measure(&root.join("mcp"));
        let db = paths.db_file();
        let name = db.file_name().and_then(|name| name.to_str()).unwrap();
        let backups = measure(&backup_dir(paths))
            + std::fs::read_dir(db.parent().unwrap())
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with(&format!("{name}.v")) && n.ends_with(".bak"))
                })
                .map(|path| measure(&path))
                .sum::<u64>();
        let database = ["", "-wal", "-shm"]
            .iter()
            .map(|suffix| measure(&PathBuf::from(format!("{}{suffix}", db.display()))))
            .sum();
        let skills = measure(&root.join("skills"));
        let total = measure(root);
        DiskBytes {
            total,
            database,
            mcp_logs,
            skills,
            backups,
        }
    }

    fn synthetic_file(root: &Path, relative: &str, len: usize) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![0u8; len]).unwrap();
    }

    #[derive(Default, Debug)]
    struct WalkWork {
        metadata: usize,
        listings: usize,
    }

    impl WalkWork {
        fn measure(&mut self, path: &Path) -> u64 {
            self.metadata += 1;
            match std::fs::symlink_metadata(path) {
                Ok(metadata) if metadata.is_dir() => {
                    self.listings += 1;
                    std::fs::read_dir(path)
                        .map(|entries| {
                            entries
                                .flatten()
                                .map(|entry| self.measure(&entry.path()))
                                .sum()
                        })
                        .unwrap_or(0)
                }
                Ok(metadata) => metadata.len(),
                Err(_) => 0,
            }
        }
    }

    #[test]
    fn usage_reuses_each_accounted_subtree_measurement() {
        let (_fixture, paths) = Fixture::new();
        let root = &paths.data_dir;
        for (index, relative) in [
            "formless.db",
            "formless.db-wal",
            "formless.db.v9-malformed.bak/copy",
            "formless.db.v52-20260101T120000Z.bak",
            "formless.db.v52-ignored.bak-wal",
            "unclassified/data",
        ]
        .into_iter()
        .enumerate()
        {
            synthetic_file(root, relative, index + 1);
        }
        for dir in ["mcp", "skills", "backups"] {
            for i in 0..16 {
                synthetic_file(root, &format!("{dir}/nested/file-{i}"), i + 1);
            }
        }
        // Include the root metadata/listing done directly by the shared walk,
        // and the separate migration listing in the previous implementation.
        let mut old = WalkWork {
            metadata: 0,
            listings: 1,
        };
        let legacy = legacy_disk_bytes(&paths, |path| old.measure(path));
        let mut new = WalkWork {
            metadata: 1,
            listings: 1,
        };
        let mut top_level = std::collections::HashMap::new();
        let measured = disk_bytes(&paths, |path| {
            *top_level.entry(path.to_path_buf()).or_insert(0) += 1;
            new.measure(path)
        });
        assert_eq!(measured, legacy);
        assert_eq!(measured, disk_bytes(&paths, path_bytes));
        assert!(!top_level.contains_key(root));
        for entry in std::fs::read_dir(root).unwrap() {
            assert_eq!(top_level.get(&entry.unwrap().path()), Some(&1));
        }
        assert_eq!(top_level.get(&root.join("formless.db-shm")), Some(&1));
        assert!(new.metadata < old.metadata && new.listings < old.listings);
        eprintln!("synthetic accounting work: legacy {old:?}, shared {new:?}");
    }

    #[test]
    fn usage_preserves_bucket_rows_and_listing_order_on_a_stable_layout() {
        let (fixture, paths) = Fixture::new();
        let store = Store::open(&fixture.0.join("synthetic-report.db")).unwrap();
        let root = &paths.data_dir;
        let backups = root.join("backups");
        let session = store.create_session(Some("usage fixture".into())).unwrap();
        store.append_message(&session.id, "user", "hello").unwrap();
        store.kv_set("shared:usage", "x", &json!(1)).unwrap();
        let tool_code = "function run(){return 1;}";
        let (tool, version) = store
            .create_tool_version(
                "usage fixture",
                "",
                "{}",
                "{}",
                tool_code,
                &formless_runtime::Capabilities::default(),
                64,
                "test",
            )
            .unwrap();
        store
            .record_invocation(
                &tool.id,
                version,
                Some(&session.id),
                None,
                None,
                "success",
                "",
                "i",
                "o",
                "e",
                0,
                10,
            )
            .unwrap();
        let run = store.create_run(&session.id).unwrap();
        store
            .snapshot_run_file_capped(
                &session.id,
                &run,
                "snapshot.txt",
                true,
                Some(b"before"),
                Some("{}"),
                "file",
                None,
                &crate::config::RunFilesCfg::default(),
            )
            .unwrap();
        let after_state = r#"{"version":1}"#;
        assert!(store
            .set_run_file_after_state(&session.id, &run, "snapshot.txt", after_state)
            .unwrap());
        store
            .save_artifact(Some(&session.id), "artifact.txt", "", 11)
            .unwrap();
        for (relative, size) in [
            ("formless.db", 8),
            ("formless.db-wal", 3),
            ("daemon.log", 2),
            ("daemon.log.1", 3),
            ("daemon.log.65", 5),
            ("daemon.log.0", 11),
            ("daemon.log.fake", 13),
            ("formless.db.v9-20260101T120000Z.bak", 17),
            ("formless.db.v52-20251231T120000Z.bak", 19),
            ("mcp/owned.log", 23),
            ("backups/formless-not-a-date.db", 29),
            ("backups/formless-20260101T120000Z.db", 31),
            ("backups/formless-20260102T120000Z.db", 32),
            ("backups/before-restore-20260102T120000Z.db", 31),
            ("backups/before-restore-20260101T120000Z.db", 37),
            ("backups/before-restore-not-a-date.db", 41),
            (
                "backups/formless.db.pre-restore-20260103T120000Z-123e4567-e89b-12d3-a456-426614174000",
                43,
            ),
            (
                "backups/formless.db.pre-restore-20260102T120000Z-123e4567-e89b-12d3-a456-426614174000",
                44,
            ),
            (
                "backups/formless.db.pre-restore-20260104T120000Z-not-a-uuid",
                47,
            ),
        ] {
            synthetic_file(root, relative, size);
        }
        synthetic_file(root, "backups/formless-20260105T120000Z.db/child", 5);
        synthetic_file(root, "backups/before-restore-20260105T120000Z.db/child", 7);
        #[cfg(unix)]
        {
            let target = fixture.0.join("backup-target");
            std::fs::write(&target, "target").unwrap();
            std::os::unix::fs::symlink(target, backups.join("formless-20260106T120000Z.db"))
                .unwrap();
        }
        let expected = legacy_disk_bytes(&paths, path_bytes);
        let mut backup_listing_reads = 0;
        let report = storage_usage_with_reader(&paths, &store, |directory| {
            backup_listing_reads += 1;
            assert_eq!(directory, backup_dir(&paths));
            std::fs::read_dir(directory)
        })
        .unwrap();
        assert_eq!(backup_listing_reads, 1);
        let before_restore = [
            backups.join("before-restore-not-a-date.db"),
            backups.join("before-restore-20260101T120000Z.db"),
            backups.join("before-restore-20260102T120000Z.db"),
            backups.join(
                "formless.db.pre-restore-20260102T120000Z-123e4567-e89b-12d3-a456-426614174000",
            ),
            backups.join(
                "formless.db.pre-restore-20260103T120000Z-123e4567-e89b-12d3-a456-426614174000",
            ),
        ];
        let legacy_listing = legacy_storage_backup_listing(&paths);
        assert_eq!(
            before_restore.as_slice(),
            legacy_listing.before_restore.as_slice()
        );
        assert_eq!(
            last_backup(&paths).map(|(path, _)| path),
            legacy_listing.last_daily
        );
        assert_eq!(
            report["last_backup"],
            json!(last_backup(&paths).map(|(path, _)| path.display().to_string()))
        );
        assert_eq!(
            report,
            json!({
                "data_dir": root.display().to_string(),
                "total_bytes": expected.total,
                "last_backup": backups.join("formless-20260102T120000Z.db").display().to_string(),
                "kinds": [
                    {"kind": "database", "bytes": expected.database, "detail": "formless.db (with its WAL)"},
                    {"kind": "sessions", "bytes": 5, "detail": "messages, inside the database", "inside_db": true},
                    {"kind": "invocation logs", "bytes": 5, "detail": "Tool inputs and outputs, inside the database", "inside_db": true},
                    {"kind": "tool versions", "bytes": tool_code.len() + 4, "detail": "every version's code, inside the database", "inside_db": true},
                    {"kind": "Tool store", "bytes": 14, "orphaned_namespaces": 1, "orphaned_bytes": 14, "detail": "inside the database, 1 shared namespaces without a Tool version (14 B retained)", "inside_db": true},
                    {"kind": "file snapshots", "bytes": 6 + 2 + after_state.len(), "rows": 1, "retained_files": 1, "before_bytes": 6, "metadata_bytes": 2, "after_state_bytes": after_state.len(), "detail": "1 recorded paths, 1 retained snapshots, inside the database", "inside_db": true},
                    {"kind": "routing receipts", "bytes": 0, "calls": 0, "tasks": 0, "links": 0, "payload_bytes": 0, "link_id_bytes": 0, "detail": "0 calls, 0 tasks, 0 links; UTF-8 payload and link-ID bytes are logical only, excluding indexes and SQLite page overhead", "inside_db": true},
                    {"kind": "artifacts", "bytes": 11, "detail": "1 stored outputs"},
                    {"kind": "logs", "bytes": 2 + 3 + 5 + expected.mcp_logs, "detail": "daemon and MCP server logs", "oversized_mcp_logs": 0},
                    {"kind": "skills", "bytes": expected.skills, "detail": "installed skill files"},
                    {"kind": "backups", "bytes": expected.backups, "detail": "daily, pre-migration and before-restore database copies", "before_restore": before_restore, "before_restore_keep": RESTORE_BACKUPS_KEEP},
                ],
            })
        );
        let mut usage_report = report.clone();
        usage_report.as_object_mut().unwrap().remove("last_backup");
        assert_eq!(usage(&paths, &store).unwrap(), usage_report);
        assert_eq!(
            migration_backups(&paths),
            [
                root.join("formless.db.v9-20260101T120000Z.bak"),
                root.join("formless.db.v52-20251231T120000Z.bak"),
            ]
        );
        let missing = Paths {
            data_dir: root.join("missing"),
            ..paths
        };
        assert_eq!(
            disk_bytes(&missing, path_bytes),
            legacy_disk_bytes(&missing, path_bytes)
        );
    }

    #[test]
    fn storage_backup_listing_matches_legacy_for_empty_and_missing_directories() {
        let (fixture, _) = Fixture::new();
        let store = Store::open(&fixture.0.join("empty-report.db")).unwrap();
        let empty =
            Paths::from_dirs(fixture.0.join("empty"), fixture.0.join("empty-config")).unwrap();
        std::fs::create_dir_all(backup_dir(&empty)).unwrap();
        let missing =
            Paths::from_dirs(fixture.0.join("missing"), fixture.0.join("missing-config")).unwrap();

        for paths in [&empty, &missing] {
            let shared =
                storage_backup_listing(paths, |directory| std::fs::read_dir(directory), true);
            let legacy = legacy_storage_backup_listing(paths);
            assert_eq!(shared.before_restore, legacy.before_restore);
            assert_eq!(shared.last_daily, legacy.last_daily);
            assert_eq!(last_backup(paths).map(|(path, _)| path), legacy.last_daily);

            let report =
                storage_usage_with_reader(paths, &store, |directory| std::fs::read_dir(directory))
                    .unwrap();
            assert!(report["last_backup"].is_null());
            let backups = report["kinds"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["kind"] == "backups")
                .unwrap();
            assert_eq!(backups["before_restore"], json!([]));
        }
    }

    #[cfg(unix)]
    #[test]
    fn usage_preserves_final_links_and_counts_hard_link_names_independently() {
        use std::os::unix::fs::symlink;

        let (fixture, paths) = Fixture::new();
        let root = &paths.data_dir;
        let target = fixture.0.join("link-target");
        synthetic_file(&target, "large", 4096);
        symlink(&target, root.join("skills")).unwrap();
        symlink(target.join("large"), root.join("formless.db.v9-old.bak")).unwrap();
        symlink(fixture.0.join("missing"), root.join("unclassified")).unwrap();
        symlink(target.join("large"), root.join("daemon.log")).unwrap();
        symlink(target.join("large"), root.join("daemon.log.66")).unwrap();
        synthetic_file(root, "mcp/original", 3);
        std::fs::hard_link(root.join("mcp/original"), root.join("mcp/second-name")).unwrap();
        let measured = disk_bytes(&paths, path_bytes);
        assert_eq!(measured, legacy_disk_bytes(&paths, path_bytes));
        assert_eq!(crate::logs::log_usage(&paths), 0);
        assert_eq!(measured.mcp_logs, 6);
        assert_eq!(
            measured.skills,
            std::fs::symlink_metadata(root.join("skills"))
                .unwrap()
                .len()
        );

        let linked_root = fixture.0.join("linked-root");
        symlink(root, &linked_root).unwrap();
        let linked = Paths {
            data_dir: linked_root,
            ..paths
        };
        let measured = disk_bytes(&linked, path_bytes);
        assert_eq!(measured, legacy_disk_bytes(&linked, path_bytes));
        assert_eq!(measured.mcp_logs, 6);
        assert_eq!(
            measured.total,
            std::fs::symlink_metadata(&linked.data_dir).unwrap().len()
        );
    }

    #[cfg(unix)]
    #[test]
    fn usage_probes_known_paths_when_the_root_cannot_be_listed() {
        use std::os::unix::fs::PermissionsExt;

        let (_fixture, paths) = Fixture::new();
        let root = &paths.data_dir;
        synthetic_file(root, "mcp/owned.log", 11);
        synthetic_file(root, "formless.db", 13);
        synthetic_file(root, "formless.db.v9-hidden.bak", 17);
        let permissions = std::fs::metadata(root).unwrap().permissions();
        // Permit traversal to known names but deny directory enumeration.
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o300)).unwrap();
        let listing = std::fs::read_dir(root);
        let measured = disk_bytes(&paths, path_bytes);
        let legacy = legacy_disk_bytes(&paths, path_bytes);
        std::fs::set_permissions(root, permissions).unwrap();

        assert_eq!(measured, legacy);
        if let Err(error) = listing {
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
            assert_eq!(
                (
                    measured.total,
                    measured.mcp_logs,
                    measured.database,
                    measured.backups
                ),
                (0, 11, 13, 0)
            );
            eprintln!("synthetic denied-listing fallback exercised");
        } else {
            // A privileged test process may bypass ordinary permissions.
            assert_eq!(measured.total, 41);
        }
    }

    #[cfg(unix)]
    #[test]
    fn database_bucket_paths_use_display_spelling_on_non_utf8_roots() {
        use std::os::unix::ffi::OsStringExt;

        let paths = Paths {
            data_dir: PathBuf::from(std::ffi::OsString::from_vec(b"raw-\xff".to_vec())),
            config_dir: PathBuf::from("config"),
            profile: "default".into(),
        };
        let display_root = Path::new("raw-�");
        assert_ne!(paths.db_file(), display_root.join("formless.db"));
        assert_eq!(
            db_paths(&paths),
            ["formless.db", "formless.db-wal", "formless.db-shm"]
                .map(|name| display_root.join(name))
        );
    }

    #[cfg(unix)]
    #[test]
    fn usage_keeps_database_display_paths_distinct_on_non_utf8_roots() {
        use std::os::unix::ffi::OsStringExt;

        let (fixture, paths) = Fixture::new();
        let root = fixture
            .0
            .join(std::ffi::OsString::from_vec(b"raw-\xff".to_vec()));
        match std::fs::create_dir(&root) {
            Ok(()) => {}
            // APFS rejects invalid UTF-8 names. The separate database path
            // test exercises the lossy spelling without creating this directory.
            #[cfg(target_vendor = "apple")]
            Err(error) if error.raw_os_error() == Some(libc::EILSEQ) => return,
            Err(error) => panic!("could not create invalid-byte test directory: {error}"),
        }
        let replacement = fixture.0.join("raw-�");
        synthetic_file(&root, "formless.db", 4);
        synthetic_file(&root, "formless.db.v9-test.bak", 3);
        synthetic_file(&replacement, "formless.db", 6);
        let raw = Paths {
            data_dir: root,
            ..paths
        };
        let measured = disk_bytes(&raw, path_bytes);
        assert_eq!(measured, legacy_disk_bytes(&raw, path_bytes));
        assert_eq!(measured.total, 7);
        assert_eq!(measured.database, 6);
        assert_eq!(measured.backups, 3);
    }

    #[test]
    fn usage_and_gc_report_every_kind() {
        let base = std::env::temp_dir().join(format!("fl-hk-{}", uuid::Uuid::new_v4()));
        let paths = Paths::from_dirs(base.join("d"), base.join("c")).unwrap();
        std::fs::create_dir_all(paths.data_dir.join("mcp")).unwrap();
        std::fs::write(paths.data_dir.join("mcp/x.log"), "line\n".repeat(300_000)).unwrap();
        let store = Store::open(&paths.db_file()).unwrap();
        let u = usage(&paths, &store).unwrap();
        assert!(u["kinds"].as_array().unwrap().len() >= 8);
        let cfg = Config::default();
        let dry = gc(&paths, &store, &cfg, true).unwrap();
        let mcp = dry["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["kind"] == "MCP logs")
            .unwrap()
            .clone();
        assert_eq!(mcp["items"], 1);
        assert_eq!(
            path_bytes(&paths.data_dir.join("mcp/x.log")),
            1_500_000,
            "dry run changes nothing"
        );
        gc(&paths, &store, &cfg, false).unwrap();
        assert!(path_bytes(&paths.data_dir.join("mcp/x.log")) <= crate::mcp_log::KEEP_BYTES);
        assert_eq!(human_bytes(1_500_000), "1.5 MB");
        let _ = std::fs::remove_dir_all(&base);
    }
}
