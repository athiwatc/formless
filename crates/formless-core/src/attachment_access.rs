//! Internal attachment markers are requests, not filesystem capabilities.
//! Only an owned artifact record plus a rooted native file handle permits reads.
use crate::{Paths, Store};
use anyhow::Result;
use rusqlite::OptionalExtension;
use serde_json::Value;
use std::{
    collections::HashMap,
    fs::File,
    io::Read,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

type Record = (Option<String>, String, i64);
type Records = HashMap<String, Record>;
type Lineage = HashMap<String, Vec<(String, i64)>>;
const MAX_LINEAGE_DEPTH: usize = 64;

pub(crate) fn session_references_artifact(
    conn: &rusqlite::Connection,
    id: &str,
    scope: &str,
    owner: &str,
) -> Result<bool> {
    if topic_provenance(conn, id, scope, None, Some(owner))? {
        return Ok(true);
    }
    let mut statement =
        conn.prepare("SELECT seq,meta FROM messages WHERE session_id=?1 AND meta IS NOT NULL")?;
    let rows = statement.query_map([scope], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (seq, meta) = row?;
        let Ok(meta) = serde_json::from_str::<Value>(&meta) else {
            continue;
        };
        let attached = meta["attachments"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|a| {
                a["imported"] != true
                    && a["reference"] != true
                    && a["expired"] != true
                    && (a["id"].as_str() == Some(id) || a["_artifact_id"].as_str() == Some(id))
            });
        if !attached || seq <= 0 {
            continue;
        }
        let mut current = scope.to_string();
        let mut cutoff = i64::MAX;
        let mut seen = std::collections::HashSet::new();
        for _ in 0..MAX_LINEAGE_DEPTH {
            if !seen.insert(current.clone()) {
                break;
            }
            if current == owner {
                return Ok(true);
            }
            let fork = conn
                .query_row(
                    "SELECT forked_from,fork_point_seq FROM sessions WHERE id=?1",
                    [&current],
                    |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<i64>>(1)?)),
                )
                .optional()?;
            let Some((Some(parent), Some(point))) = fork else {
                break;
            };
            cutoff = cutoff.min(point);
            if seq > cutoff {
                break;
            }
            if parent == owner {
                return Ok(true);
            }
            current = parent;
        }
    }
    Ok(false)
}

pub(crate) fn topic_provenance(
    conn: &rusqlite::Connection,
    id: &str,
    scope: &str,
    seq: Option<i64>,
    owner: Option<&str>,
) -> Result<bool> {
    let Some(owner) = owner else {
        return Ok(false);
    };
    let mut pending = vec![(scope.to_string(), seq, i64::MAX, false)];
    let mut seen = std::collections::HashSet::new();
    while let Some((scope, seq, cutoff, proven)) = pending.pop() {
        if !seen.insert((scope.clone(), seq, cutoff, proven)) {
            continue;
        }
        if proven && scope == owner {
            return Ok(true);
        }
        let fork: Option<(Option<String>, Option<i64>)> = conn
            .query_row(
                "SELECT forked_from,fork_point_seq FROM sessions WHERE id=?1",
                [&scope],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((Some(parent), Some(point))) = fork {
            let cutoff = cutoff.min(point);
            if cutoff >= 0 && seq.is_none_or(|seq| seq > 0 && seq <= cutoff) {
                pending.push((parent, seq, cutoff, proven));
            }
        }
        let mut statement = conn.prepare(
            "SELECT r.source_session_id,r.source_seq,m.meta,
             CASE WHEN m.session_id=t.topic_session_id THEN m.seq ELSE
               (SELECT next.source_seq FROM topic_source_messages next
                WHERE next.message_id=r.message_id AND next.source_session_id=t.topic_session_id
                AND next.moved_at IS NOT NULL LIMIT 1) END AS target_seq
             FROM topic_source_messages r JOIN topics t ON t.id=r.topic_id
             JOIN messages m ON m.id=r.message_id
             WHERE t.topic_session_id=?1 AND r.moved_at IS NOT NULL",
        )?;
        let rows = statement.query_map([&scope], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        })?;
        for row in rows {
            let (source, source_seq, meta, target_seq) = row?;
            let Some(target_seq) = target_seq.filter(|target| {
                *target > 0 && *target <= cutoff && seq.is_none_or(|seq| seq == *target)
            }) else {
                continue;
            };
            let _ = target_seq;
            let Some(meta) = meta.and_then(|meta| serde_json::from_str::<Value>(&meta).ok()) else {
                continue;
            };
            let attached = meta["attachments"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|a| {
                    a["imported"] != true
                        && a["reference"] != true
                        && a["expired"] != true
                        && (a["id"].as_str() == Some(id) || a["_artifact_id"].as_str() == Some(id))
                });
            if attached {
                pending.push((source, Some(source_seq), i64::MAX, true));
            }
        }
    }
    Ok(false)
}

fn prefix(messages: &[Value]) -> impl Iterator<Item = &Value> {
    messages
        .iter()
        .flat_map(|m| m["_attachments"].as_array().into_iter().flatten())
        .take(crate::provider::MAX_NATIVE_ATTACHMENTS)
}
fn snapshot_records(
    messages: &[Value],
    mut lookup: impl FnMut(&str) -> Result<Option<Record>>,
) -> Result<Records> {
    let mut seen = std::collections::HashSet::new();
    let mut records = Records::new();
    // Missing and malformed IDs still consume positions. Negative IDs are
    // remembered so repeats cannot trigger repeated SQLite lookups.
    for attachment in prefix(messages) {
        if let Some(id) = attachment["id"]
            .as_str()
            .filter(|id| seen.insert((*id).to_string()))
        {
            if let Some(record) = lookup(id)? {
                records.insert(id.into(), record);
            }
        }
    }
    Ok(records)
}

#[derive(Clone)]
enum Resolver {
    Profile(PathBuf),
    Snapshot(
        Arc<Records>,
        Arc<Lineage>,
        Arc<std::collections::HashSet<(String, String, i64)>>,
    ),
}

#[derive(Clone)]
pub(crate) struct AttachmentAccess {
    root: PathBuf,
    resolver: Resolver,
}

impl AttachmentAccess {
    pub(crate) fn profile(paths: &Paths) -> Self {
        Self {
            root: paths.data_dir.join("artifacts"),
            resolver: Resolver::Profile(paths.db_file()),
        }
    }

    /// Offline forecasts must never open a pager on the original database.
    /// Resolve only referenced IDs using the caller's existing private snapshot.
    pub(crate) fn snapshot(store: &Store, messages: &[Value]) -> Result<Option<Self>> {
        let Some(root) = store.artifact_root.clone() else {
            return Ok(None);
        };
        let records = snapshot_records(messages, |id| store.get_artifact(id))?;
        let mut lineage = Lineage::new();
        let mut topic_grants = std::collections::HashSet::new();
        for attachment in prefix(messages) {
            let Some(id) = attachment["id"].as_str() else {
                continue;
            };
            if !records.contains_key(id) {
                continue;
            }
            if let Some(scope) = attachment["_source_session"].as_str() {
                if let Some(seq) = attachment["_source_seq"].as_i64() {
                    if store.topic_artifact_access(
                        id,
                        scope,
                        Some(seq),
                        records[id].0.as_deref(),
                    )? {
                        topic_grants.insert((id.into(), scope.into(), seq));
                    }
                }
                if !lineage.contains_key(scope) {
                    let mut chain = Vec::new();
                    let mut current = scope.to_string();
                    let mut seen = std::collections::HashSet::from([current.clone()]);
                    let mut cutoff = i64::MAX;
                    for _ in 0..MAX_LINEAGE_DEPTH {
                        let Some(session) = store.get_session(&current)? else {
                            break;
                        };
                        let (Some(parent), Some(point)) =
                            (session.forked_from, session.fork_point_seq)
                        else {
                            break;
                        };
                        if point < 0 || !seen.insert(parent.clone()) {
                            break;
                        }
                        cutoff = cutoff.min(point);
                        chain.push((parent.clone(), cutoff));
                        current = parent;
                    }
                    lineage.insert(scope.into(), chain);
                }
            }
        }
        Ok(Some(Self {
            root,
            resolver: Resolver::Snapshot(
                Arc::new(records),
                Arc::new(lineage),
                Arc::new(topic_grants),
            ),
        }))
    }

    fn record(&self, id: &str, scope: &str, seq: i64) -> Option<Record> {
        let allowed = |owner: &Option<String>, chain: &[(String, i64)]| {
            owner.as_deref() == Some(scope)
                || (seq > 0
                    && owner.as_ref().is_some_and(|owner| {
                        chain
                            .iter()
                            .any(|(parent, cutoff)| parent == owner && seq <= *cutoff)
                    }))
        };
        match &self.resolver {
            Resolver::Snapshot(records, lineage, topic_grants) => {
                let record = records.get(id)?;
                (allowed(&record.0, lineage.get(scope).map_or(&[], Vec::as_slice))
                    || topic_grants.contains(&(id.into(), scope.into(), seq)))
                .then(|| record.clone())
            }
            Resolver::Profile(db) => {
                let conn = rusqlite::Connection::open_with_flags(
                    db,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                        | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )
                .ok()?;
                let record: Record = conn
                    .query_row(
                        "SELECT session_id,path,bytes FROM artifacts WHERE id=?1",
                        [id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .ok()?;
                if record.0.as_deref() == Some(scope) {
                    return Some(record);
                }
                if topic_provenance(&conn, id, scope, Some(seq), record.0.as_deref()).ok()? {
                    return Some(record);
                }
                if seq <= 0 {
                    return None;
                }
                let mut current = scope.to_string();
                let mut seen = std::collections::HashSet::from([current.clone()]);
                let mut cutoff = i64::MAX;
                for _ in 0..MAX_LINEAGE_DEPTH {
                    let (parent, point): (Option<String>, Option<i64>) = conn
                        .query_row(
                            "SELECT forked_from,fork_point_seq FROM sessions WHERE id=?1",
                            [&current],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .ok()?;
                    let (Some(parent), Some(point)) = (parent, point) else {
                        return None;
                    };
                    if point < 0 || !seen.insert(parent.clone()) {
                        return None;
                    }
                    cutoff = cutoff.min(point);
                    if seq > cutoff {
                        return None;
                    }
                    // The persisted direct edge is evidence even if the parent
                    // row was deleted. Missing intermediate edges fail closed.
                    if record.0.as_deref() == Some(parent.as_str()) {
                        return Some(record);
                    }
                    current = parent;
                }
                None
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn read(
        &self,
        attachment: &Value,
        max_bytes: usize,
    ) -> std::result::Result<Vec<u8>, String> {
        let mut remaining = max_bytes;
        self.read_charged(attachment, max_bytes, &mut remaining)
    }

    /// Reserve registered source bytes before opening/reading. Failed attempts
    /// retain their reservation, bounding work even for corrupt/hash-mismatched
    /// images repeatedly named in an imported conversation.
    pub(crate) fn read_charged(
        &self,
        attachment: &Value,
        max_bytes: usize,
        remaining: &mut usize,
    ) -> std::result::Result<Vec<u8>, String> {
        let denied = || "no verified owned artifact reference".to_string();
        let id = attachment["id"].as_str().ok_or_else(denied)?;
        let claimed = attachment["path"].as_str().ok_or_else(denied)?;
        let scope = attachment["_source_session"].as_str().ok_or_else(denied)?;
        let seq = attachment["_source_seq"].as_i64().ok_or_else(denied)?;
        let (_, path, recorded_bytes) = self.record(id, scope, seq).ok_or_else(denied)?;
        if claimed != path || recorded_bytes < 0 {
            return Err(denied());
        }
        if attachment
            .get("bytes")
            .is_some_and(|v| !v.is_null() && v.as_u64() != Some(recorded_bytes as u64))
        {
            return Err("attachment size does not match its owned record".into());
        }
        if recorded_bytes as u64 > max_bytes as u64 {
            return Err("the stored attachment exceeds the source size limit".into());
        }
        let reserved = usize::try_from(recorded_bytes).map_err(|_| denied())?;
        if reserved > *remaining {
            return Err("the request's attachment source-byte budget is exhausted".into());
        }
        *remaining -= reserved;
        let root = std::path::absolute(&self.root).map_err(|_| denied())?;
        let path = std::path::absolute(Path::new(&path)).map_err(|_| denied())?;
        let relative = path.strip_prefix(&root).map_err(|_| {
            "the attachment is outside this profile's artifact directory".to_string()
        })?;
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(denied());
        }
        let root_info = std::fs::symlink_metadata(&root).map_err(|_| denied())?;
        if !root_info.is_dir() || root_info.file_type().is_symlink() {
            return Err("the artifact directory is not an owned regular directory".into());
        }
        let file = open_rooted(&root, relative, &root_info).map_err(|_| {
            "the attachment is missing, nonregular, or uses a symbolic link".to_string()
        })?;
        let metadata = file.metadata().map_err(|_| denied())?;
        if !metadata.is_file() || metadata.len() != recorded_bytes as u64 {
            return Err("the stored attachment changed or is not a regular file".into());
        }
        let mut bytes = Vec::new();
        // Bound a concurrent growth race to one EOF lookahead byte rather
        // than reusing the much larger per-file intake limit.
        file.take(recorded_bytes as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "the stored attachment could not be read".to_string())?;
        if bytes.len() != recorded_bytes as usize || bytes.len() > max_bytes {
            return Err("the stored attachment changed while reading".into());
        }
        if let Some(hash) = attachment.get("sha256").filter(|v| !v.is_null()) {
            use sha2::Digest;
            let actual = format!("{:x}", sha2::Sha256::digest(&bytes));
            if !hash
                .as_str()
                .is_some_and(|expected| expected.eq_ignore_ascii_case(&actual))
            {
                return Err("the attachment hash does not match its recorded metadata".into());
            }
        }
        Ok(bytes)
    }
}

/// Shared text/client artifact reads have their own bounded source budget.
/// Registry rows authorize an ID, never an arbitrary filesystem path.
pub(crate) const MAX_ARTIFACT_TEXT_BYTES: usize = 32 * 1024 * 1024;

pub(crate) fn read_artifact_record(
    paths: &Paths,
    path: &str,
    recorded_bytes: i64,
) -> Result<Vec<u8>> {
    let size = usize::try_from(recorded_bytes)
        .ok()
        .filter(|size| *size <= MAX_ARTIFACT_TEXT_BYTES)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "artifact exceeds the 32 MiB text-reader limit or has an invalid recorded size"
            )
        })?;
    let root = std::path::absolute(paths.data_dir.join("artifacts"))?;
    let path = std::path::absolute(path)?;
    let bytes = read_rooted_file_checked(&root, &path, size, Some(size as u64)).map_err(|_| {
        anyhow::anyhow!("artifact is missing, changed, nonregular, or outside its owned directory")
    })?;
    anyhow::ensure!(
        bytes.len() == size,
        "artifact size changed since it was stored"
    );
    Ok(bytes)
}

pub(crate) fn read_artifact_record_range(
    paths: &Paths,
    path: &str,
    recorded_bytes: i64,
    offset: usize,
    length: usize,
) -> Result<Vec<u8>> {
    let size = usize::try_from(recorded_bytes)
        .ok()
        .filter(|size| *size <= MAX_ARTIFACT_TEXT_BYTES)
        .ok_or_else(|| anyhow::anyhow!("artifact has an invalid recorded size"))?;
    anyhow::ensure!(offset <= size, "artifact offset exceeds its recorded size");
    let length = length.min(size - offset);
    let root = std::path::absolute(paths.data_dir.join("artifacts"))?;
    let path = std::path::absolute(path)?;
    let bytes = read_rooted_file_range_checked(&root, &path, size as u64, offset, length).map_err(
        |_| {
            anyhow::anyhow!(
                "artifact is missing, changed, nonregular, or outside its owned directory"
            )
        },
    )?;
    anyhow::ensure!(
        bytes.len() == length,
        "artifact size changed since it was stored"
    );
    Ok(bytes)
}

/// Explicit @path intake has already authorized a working/home root. Reuse
/// the same native no-follow handles, without granting provider file authority.
pub(crate) fn read_rooted_file(
    root: &Path,
    path: &Path,
    max_bytes: usize,
) -> std::io::Result<Vec<u8>> {
    read_rooted_file_checked(root, path, max_bytes, None)
}

fn read_rooted_file_checked(
    root: &Path,
    path: &Path,
    max_bytes: usize,
    expected_bytes: Option<u64>,
) -> std::io::Result<Vec<u8>> {
    let denied = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    let relative = path.strip_prefix(root).map_err(|_| denied())?;
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(denied());
    }
    let info = std::fs::symlink_metadata(root)?;
    if !info.is_dir() || info.file_type().is_symlink() {
        return Err(denied());
    }
    let file = open_rooted(root, relative, &info)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.len() > max_bytes as u64
        || expected_bytes.is_some_and(|expected| metadata.len() != expected)
    {
        return Err(denied());
    }
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the inline file grew beyond its size limit",
        ));
    }
    Ok(bytes)
}

fn read_rooted_file_range_checked(
    root: &Path,
    path: &Path,
    expected_bytes: u64,
    offset: usize,
    length: usize,
) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let denied = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    let relative = path.strip_prefix(root).map_err(|_| denied())?;
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(denied());
    }
    let info = std::fs::symlink_metadata(root)?;
    if !info.is_dir() || info.file_type().is_symlink() {
        return Err(denied());
    }
    let mut file = open_rooted(root, relative, &info)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() != expected_bytes {
        return Err(denied());
    }
    file.seek(SeekFrom::Start(offset as u64))?;
    let mut bytes = vec![0; length];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

#[cfg(unix)]
fn open_rooted(
    root: &Path,
    relative: &Path,
    expected: &std::fs::Metadata,
) -> std::io::Result<File> {
    use std::{
        ffi::CString,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::{ffi::OsStrExt, fs::MetadataExt},
        },
    };
    fn open(dir: Option<&File>, name: &std::ffi::OsStr, directory: bool) -> std::io::Result<File> {
        let name = CString::new(name.as_bytes()).map_err(|_| std::io::ErrorKind::InvalidInput)?;
        let flags = libc::O_RDONLY
            | libc::O_CLOEXEC
            | libc::O_NOFOLLOW
            | libc::O_NONBLOCK
            | if directory { libc::O_DIRECTORY } else { 0 };
        // SAFETY: NUL-terminated path, valid borrowed parent descriptor, and
        // native ABI flags. Every successful owned descriptor closes via File.
        let fd = unsafe {
            libc::openat(
                dir.map_or(libc::AT_FDCWD, |d| d.as_raw_fd()),
                name.as_ptr(),
                flags,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: openat returned a fresh nonnegative descriptor. This File is its sole owner.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
    let mut parent = open(None, root.as_os_str(), true)?;
    let opened = parent.metadata()?;
    if (opened.dev(), opened.ino()) != (expected.dev(), expected.ino()) {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    let mut components = relative.components().peekable();
    while let Some(Component::Normal(name)) = components.next() {
        let file = open(Some(&parent), name, components.peek().is_some())?;
        if components.peek().is_none() {
            return Ok(file);
        }
        parent = file;
    }
    Err(std::io::ErrorKind::InvalidInput.into())
}

#[cfg(windows)]
fn open_rooted(root: &Path, relative: &Path, _: &std::fs::Metadata) -> std::io::Result<File> {
    use std::{
        ffi::OsString,
        os::windows::{
            ffi::OsStringExt,
            fs::{MetadataExt, OpenOptionsExt},
            io::AsRawHandle,
        },
    };
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, GetFinalPathNameByHandleW, BY_HANDLE_FILE_INFORMATION,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    fn directory(path: &Path) -> std::io::Result<File> {
        let dir = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        if !dir.metadata()?.is_dir()
            || dir.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        Ok(dir)
    }
    fn identity(file: &File) -> std::io::Result<(u32, u32, u32)> {
        let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
        // SAFETY: live borrowed HANDLE and valid output storage. Read only
        // fields initialized by the successful native metadata operation.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: GetFileInformationByHandle succeeded and initialized info.
        let info = unsafe { info.assume_init() };
        Ok((
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        ))
    }
    fn final_path(file: &File) -> std::io::Result<PathBuf> {
        let mut buffer = vec![0u16; 32768];
        // SAFETY: live owned file HANDLE and writable, correctly sized UTF-16
        // buffer. Inspect the opened target before any content is read.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                0,
            )
        } as usize;
        if len == 0 || len >= buffer.len() {
            return Err(std::io::Error::last_os_error());
        }
        Ok(PathBuf::from(OsString::from_wide(&buffer[..len])))
    }
    let owned_root = directory(root)?;
    let root_identity = identity(&owned_root)?;
    let root_final = final_path(&owned_root)?;
    let mut named = root_final.clone();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(std::io::ErrorKind::InvalidInput.into());
        };
        named.push(name);
        if std::fs::symlink_metadata(&named)?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&named)?;
    if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    let opened = final_path(&file)?;
    if !opened.starts_with(&root_final) || identity(&directory(root)?)? != root_identity {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

#[cfg(not(any(unix, windows)))]
fn open_rooted(_: &Path, _: &Path, _: &std::fs::Metadata) -> std::io::Result<File> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn rooted_inline_intake_is_bounded_and_rejects_links_and_nonregular_files() {
        let root = std::env::temp_dir().join(format!("fl-rooted-inline-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("file");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(read_rooted_file(&root, &file, 1).unwrap(), b"x");
        std::fs::write(&file, b"grown").unwrap();
        assert!(read_rooted_file(&root, &file, 1).is_err());
        assert!(read_rooted_file(&root, &root, 100).is_err());
        #[cfg(unix)]
        {
            let link = root.join("link");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(read_rooted_file(&root, &link, 100).is_err());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn artifact_ranges_are_bounded_and_read_only_the_requested_slice() {
        let root = std::env::temp_dir().join(format!("fl-artifact-range-{}", uuid::Uuid::new_v4()));
        let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
        let dir = paths.data_dir.join("artifacts");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("fixture");
        std::fs::write(&file, b"abcdef").unwrap();
        assert_eq!(
            read_artifact_record_range(&paths, file.to_str().unwrap(), 6, 2, 3).unwrap(),
            b"cde"
        );
        assert!(read_artifact_record_range(&paths, file.to_str().unwrap(), 6, 7, 1).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn snapshot_lookup_work_is_prefix_bounded_and_negative_cached() {
        let mut calls = Vec::new();
        let mut candidates = vec![json!({}); 8];
        candidates.extend(vec![json!({"id":"missing"}); 100]);
        candidates.push(json!({"id":"must-not-query"}));
        assert!(
            snapshot_records(&[json!({"_attachments":candidates})], |id| {
                calls.push(id.to_string());
                Ok(None)
            })
            .unwrap()
            .is_empty()
        );
        assert_eq!(calls, vec!["missing"]);
        calls.clear();
        let messages = [
            json!({"_attachments":(0..8).map(|n|json!({"id":n.to_string()})).collect::<Vec<_>>()}),
            json!({"_attachments":(8..100).map(|n|json!({"id":n.to_string()})).collect::<Vec<_>>()}),
        ];
        snapshot_records(&messages, |id| {
            calls.push(id.to_string());
            Ok(None)
        })
        .unwrap();
        assert_eq!(calls, (0..16).map(|n| n.to_string()).collect::<Vec<_>>());
    }
    #[test]
    fn row_scope_fork_cutoff_and_cycles_are_checked_by_live_and_snapshot_resolvers() {
        let root = std::env::temp_dir().join(format!("fl-artifact-scope-{}", uuid::Uuid::new_v4()));
        let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
        std::fs::create_dir_all(paths.data_dir.join("artifacts")).unwrap();
        let st = Store::open(&paths.db_file()).unwrap();
        let parent = st.create_session(None).unwrap().id;
        let path = paths.data_dir.join("artifacts/file");
        std::fs::write(&path, b"data").unwrap();
        let id = st
            .save_artifact(Some(&parent), path.to_str().unwrap(), "", 4)
            .unwrap();
        st.append_message(&parent, "user", "copied history")
            .unwrap();
        let fork = st.fork_session(&parent, None, None).unwrap().unwrap().id;
        let other = st.create_session(None).unwrap().id;
        let marker = |scope: &str, seq: i64| json!({"id":id,"path":path,"bytes":4,"_source_session":scope,"_source_seq":seq});
        let candidates = [
            (marker(&parent, 1), true),
            (marker(&fork, 1), true),
            (marker(&fork, 2), false),
            (marker(&fork, 0), false),
            (marker(&other, 1), false),
        ];
        for (a, allowed) in &candidates {
            for access in [
                AttachmentAccess::profile(&paths),
                AttachmentAccess::snapshot(&st, &[json!({"_attachments":[a]})])
                    .unwrap()
                    .unwrap(),
            ] {
                assert_eq!(access.read(a, 100).is_ok(), *allowed, "{a}");
            }
        }
        let access = AttachmentAccess::profile(&paths);
        let mut remaining = 4;
        assert_eq!(
            access
                .read_charged(&marker(&parent, 1), 100, &mut remaining)
                .unwrap(),
            b"data"
        );
        assert_eq!(remaining, 0);
        assert!(access
            .read_charged(&marker(&parent, 1), 100, &mut remaining)
            .unwrap_err()
            .contains("source-byte budget"));
        // A direct recorded edge survives deletion. Missing intermediate
        // evidence and cycles never manufacture access to an unrelated owner.
        st.delete_session(&parent).unwrap();
        let a = marker(&fork, 1);
        for access in [
            AttachmentAccess::profile(&paths),
            AttachmentAccess::snapshot(&st, &[json!({"_attachments":[a]})])
                .unwrap()
                .unwrap(),
        ] {
            assert_eq!(access.read(&a, 100).unwrap(), b"data");
        }
        let conn = rusqlite::Connection::open(paths.db_file()).unwrap();
        conn.execute(
            "UPDATE sessions SET forked_from=?2,fork_point_seq=1 WHERE id=?1",
            [&fork, &other],
        )
        .unwrap();
        conn.execute(
            "UPDATE sessions SET forked_from=?2,fork_point_seq=1 WHERE id=?1",
            [&other, &fork],
        )
        .unwrap();
        for access in [
            AttachmentAccess::profile(&paths),
            AttachmentAccess::snapshot(&st, &[json!({"_attachments":[a]})])
                .unwrap()
                .unwrap(),
        ] {
            assert!(access.read(&a, 100).is_err());
        }
        drop(conn);
        drop(st);
        std::fs::remove_dir_all(root).unwrap();
    }
}
