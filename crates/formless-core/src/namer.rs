//! Session auto-naming: a small LLM embedded in the daemon titles an
//! "Untitled" Session after its first Run. It runs in-process on the CPU
//! (candle, quantized GGUF), so naming never spends provider tokens or
//! needs the network once the model is installed.
//!
//! The weights are too large to ship in the binary; they are fetched once
//! into `<data_dir>/models/` (pinned revision, SHA-256 verified). Until
//! they are present, or when inference fails, a heuristic title taken
//! from the first user message is used instead.
//! Loaded weights are evicted after 15 minutes without a title, and failed
//! model loads get one re-download retry before being suppressed durably.

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::PathBuf;
#[cfg(any(feature = "embedded-llm", test))]
use std::time::Instant;
use std::time::{Duration, UNIX_EPOCH};
use unicode_segmentation::UnicodeSegmentation;

use crate::Paths;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arch {
    Qwen2,
    Lfm2,
}

/// A pinned, downloadable naming model.
#[derive(Debug, Clone, Copy)]
pub struct ModelSpec {
    /// Config name (`naming.model`).
    pub id: &'static str,
    pub arch: Arch,
    pub gguf_url: &'static str,
    pub gguf_sha256: &'static str,
    pub gguf_bytes: u64,
    pub tokenizer_url: &'static str,
    pub tokenizer_sha256: &'static str,
    /// Prepended to the prompt when the chat template starts with BOS.
    pub bos: &'static str,
    pub stop: &'static [&'static str],
}

impl ModelSpec {
    fn file_stem(&self) -> String {
        self.id.replace('.', "_")
    }
    pub fn gguf_path(&self, paths: &Paths) -> PathBuf {
        models_dir(paths).join(format!("{}.gguf", self.file_stem()))
    }
    pub fn tokenizer_path(&self, paths: &Paths) -> PathBuf {
        models_dir(paths).join(format!("{}.tokenizer.json", self.file_stem()))
    }
    /// Both files present, the weights at their pinned size (a truncated
    /// file counts as missing, so it is fetched again).
    pub fn installed(&self, paths: &Paths) -> bool {
        std::fs::metadata(self.gguf_path(paths)).is_ok_and(|m| m.len() == self.gguf_bytes)
            && self.tokenizer_path(paths).is_file()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    bytes: u64,
    modified_secs: u64,
    modified_nanos: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ModelFiles {
    gguf: FileStamp,
    tokenizer: FileStamp,
}

fn file_stamp(path: &std::path::Path) -> Result<FileStamp> {
    let metadata =
        std::fs::metadata(path).with_context(|| format!("inspect {}", path.display()))?;
    anyhow::ensure!(metadata.is_file(), "not a model file: {}", path.display());
    let modified = metadata
        .modified()
        .with_context(|| format!("read modification time for {}", path.display()))?
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    Ok(FileStamp {
        bytes: metadata.len(),
        modified_secs: modified.as_secs(),
        modified_nanos: modified.subsec_nanos(),
    })
}

fn model_files(paths: &Paths, spec: &ModelSpec) -> Result<ModelFiles> {
    Ok(ModelFiles {
        gguf: file_stamp(&spec.gguf_path(paths))?,
        tokenizer: file_stamp(&spec.tokenizer_path(paths))?,
    })
}

fn spec_signature(spec: &ModelSpec) -> String {
    let mut hash = Sha256::new();
    let arch = match spec.arch {
        Arch::Qwen2 => "qwen2",
        Arch::Lfm2 => "lfm2",
    };
    for field in [
        spec.id,
        arch,
        spec.gguf_url,
        spec.gguf_sha256,
        spec.tokenizer_url,
        spec.tokenizer_sha256,
        spec.bos,
    ] {
        hash.update((field.len() as u64).to_le_bytes());
        hash.update(field.as_bytes());
    }
    hash.update(spec.gguf_bytes.to_le_bytes());
    hash.update((spec.stop.len() as u64).to_le_bytes());
    for stop in spec.stop {
        hash.update((stop.len() as u64).to_le_bytes());
        hash.update(stop.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoadFailurePhase {
    CleanupPending,
    RetryAvailable,
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LoadFailureState {
    spec_signature: String,
    files: ModelFiles,
    phase: LoadFailurePhase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(any(feature = "embedded-llm", test))]
enum LoadDisposition {
    FirstAttempt,
    Retry,
    Blocked,
}

#[cfg(any(feature = "embedded-llm", test))]
fn load_disposition(
    state: Option<&LoadFailureState>,
    signature: &str,
    files: ModelFiles,
) -> LoadDisposition {
    match state.filter(|state| state.spec_signature == signature) {
        Some(LoadFailureState {
            phase: LoadFailurePhase::Blocked,
            files: failed_files,
            ..
        }) if *failed_files == files => LoadDisposition::Blocked,
        Some(LoadFailureState {
            phase: LoadFailurePhase::RetryAvailable,
            ..
        }) => LoadDisposition::Retry,
        _ => LoadDisposition::FirstAttempt,
    }
}

fn load_failure_path(paths: &Paths, spec: &ModelSpec) -> PathBuf {
    models_dir(paths).join(format!("{}.load-failure", spec.file_stem()))
}

fn parse_load_failure_state(contents: &str) -> Option<LoadFailureState> {
    let fields = contents.lines().collect::<Vec<_>>();
    if fields.len() != 9 || !matches!(fields[0], "v1" | "v2") {
        return None;
    }
    let phase = match (fields[0], fields[2]) {
        ("v1", "retry") | ("v2", "cleanup") => LoadFailurePhase::CleanupPending,
        ("v2", "retry") => LoadFailurePhase::RetryAvailable,
        ("v1" | "v2", "blocked") => LoadFailurePhase::Blocked,
        _ => return None,
    };
    let number_u64 = |index: usize| fields[index].parse::<u64>().ok();
    let number_u32 = |index: usize| fields[index].parse::<u32>().ok();
    Some(LoadFailureState {
        spec_signature: fields[1].to_owned(),
        phase,
        files: ModelFiles {
            gguf: FileStamp {
                bytes: number_u64(3)?,
                modified_secs: number_u64(4)?,
                modified_nanos: number_u32(5)?,
            },
            tokenizer: FileStamp {
                bytes: number_u64(6)?,
                modified_secs: number_u64(7)?,
                modified_nanos: number_u32(8)?,
            },
        },
    })
}

fn read_load_failure_state(paths: &Paths, spec: &ModelSpec) -> Result<Option<LoadFailureState>> {
    match std::fs::read_to_string(load_failure_path(paths, spec)) {
        Ok(contents) => Ok(parse_load_failure_state(&contents)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("read naming model load-failure state"),
    }
}

fn write_load_failure_state(
    paths: &Paths,
    spec: &ModelSpec,
    state: &LoadFailureState,
) -> Result<()> {
    let directory = models_dir(paths);
    std::fs::create_dir_all(&directory)?;
    let destination = load_failure_path(paths, spec);
    let temporary = directory.join(format!(
        "{}.{}.tmp",
        destination
            .file_name()
            .and_then(|name| name.to_str())
            .context("invalid naming model failure-state filename")?,
        uuid::Uuid::new_v4()
    ));
    let phase = match state.phase {
        LoadFailurePhase::CleanupPending => "cleanup",
        LoadFailurePhase::RetryAvailable => "retry",
        LoadFailurePhase::Blocked => "blocked",
    };
    let contents = format!(
        "v2\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
        state.spec_signature,
        phase,
        state.files.gguf.bytes,
        state.files.gguf.modified_secs,
        state.files.gguf.modified_nanos,
        state.files.tokenizer.bytes,
        state.files.tokenizer.modified_secs,
        state.files.tokenizer.modified_nanos,
    );
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let write_result = (|| -> Result<()> {
        let mut file = options.open(&temporary)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        drop(file);
        #[cfg(windows)]
        if destination.exists() {
            std::fs::remove_file(&destination)?;
        }
        std::fs::rename(&temporary, &destination)?;
        #[cfg(unix)]
        if let Ok(directory) = std::fs::File::open(&directory) {
            let _ = directory.sync_all();
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    write_result
}

#[cfg(feature = "embedded-llm")]
fn clear_load_failure_state(paths: &Paths, spec: &ModelSpec) -> Result<()> {
    match std::fs::remove_file(load_failure_path(paths, spec)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("clear naming model load-failure state"),
    }
}

fn file_stamp_if_present(path: &std::path::Path) -> Result<Option<FileStamp>> {
    match std::fs::metadata(path) {
        Ok(_) => file_stamp(path).map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("inspect {}", path.display())),
    }
}

fn finish_pending_cleanup(
    paths: &Paths,
    spec: &ModelSpec,
    state: &LoadFailureState,
) -> Result<LoadFailureState> {
    anyhow::ensure!(
        state.phase == LoadFailurePhase::CleanupPending,
        "naming model cleanup is not pending"
    );
    for (path, expected) in [
        (spec.gguf_path(paths), state.files.gguf),
        (spec.tokenizer_path(paths), state.files.tokenizer),
    ] {
        if file_stamp_if_present(&path)? == Some(expected) {
            match std::fs::remove_file(&path) {
                Ok(()) => (),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("remove failed naming model file {}", path.display())
                    })
                }
            }
        }
    }
    let retry = LoadFailureState {
        phase: LoadFailurePhase::RetryAvailable,
        ..state.clone()
    };
    write_load_failure_state(paths, spec, &retry)?;
    Ok(retry)
}

fn prepare_model_download(paths: &Paths, spec: &ModelSpec) -> Result<()> {
    let Some(state) = read_load_failure_state(paths, spec)? else {
        return Ok(());
    };
    if state.phase == LoadFailurePhase::CleanupPending {
        finish_pending_cleanup(paths, spec, &state)?;
        return Ok(());
    }
    if state.phase == LoadFailurePhase::Blocked
        && state.spec_signature == spec_signature(spec)
        && spec.installed(paths)
        && model_files(paths, spec)? == state.files
    {
        bail!(
            "naming model {} previously failed to load; replace its files or change the spec to retry",
            spec.id
        );
    }
    Ok(())
}

#[cfg(any(feature = "embedded-llm", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
struct CacheIdentity {
    spec_signature: String,
    gguf_path: PathBuf,
    tokenizer_path: PathBuf,
    files: ModelFiles,
}

#[cfg(any(feature = "embedded-llm", test))]
impl CacheIdentity {
    fn matches(&self, paths: &Paths, spec: &ModelSpec, signature: &str, files: ModelFiles) -> bool {
        self.spec_signature == signature
            && self.gguf_path == spec.gguf_path(paths)
            && self.tokenizer_path == spec.tokenizer_path(paths)
            && self.files == files
    }
}

#[cfg(any(feature = "embedded-llm", test))]
fn evict_cache_on_error<T, U, E>(
    cache: &mut Option<T>,
    result: std::result::Result<U, E>,
) -> std::result::Result<U, E> {
    if result.is_err() {
        *cache = None;
    }
    result
}

#[cfg(any(feature = "embedded-llm", test))]
fn evict_idle_cache<T>(
    cache: &mut Option<T>,
    last_used: Instant,
    now: Instant,
    idle_period: Duration,
) -> bool {
    if cache.is_some() && now.saturating_duration_since(last_used) >= idle_period {
        *cache = None;
        true
    } else {
        false
    }
}

/// Default: Qwen2.5-0.5B-Instruct (Apache-2.0). It titles better than
/// smaller models and handles non-English conversations.
pub const QWEN2_5_0_5B: ModelSpec = ModelSpec {
    id: "qwen2.5-0.5b",
    arch: Arch::Qwen2,
    gguf_url: "https://huggingface.co/Qwen/Qwen2.5-0.5B-Instruct-GGUF/resolve/9217f5db79a29953eb74d5343926648285ec7e67/qwen2.5-0.5b-instruct-q4_0.gguf",
    gguf_sha256: "7671c0c304e6ce5a7fc577bcb12aba01e2c155cc2efd29b2213c95b18edaf6ed",
    gguf_bytes: 428_730_208,
    tokenizer_url: "https://huggingface.co/Qwen/Qwen2.5-0.5B-Instruct/resolve/7ae557604adf67be50417f59c2c2f167def9a775/tokenizer.json",
    tokenizer_sha256: "c0382117ea329cdf097041132f6d735924b697924d6f6fc3945713e96ce87539",
    bos: "",
    stop: &["<|im_end|>", "<|endoftext|>"],
};

/// Smaller and faster alternative: LFM2.5-350M (LFM Open License v1.0,
/// which restricts some commercial use).
pub const LFM2_5_350M: ModelSpec = ModelSpec {
    id: "lfm2.5-350m",
    arch: Arch::Lfm2,
    gguf_url: "https://huggingface.co/LiquidAI/LFM2.5-350M-GGUF/resolve/657e078c94084481950a2d555a941481f715536b/LFM2.5-350M-Q4_K_M.gguf",
    gguf_sha256: "7e6f72643caafc9a68256686638c4d7916f2cec76d1df478d4c3ddcd95a6aed4",
    gguf_bytes: 229_312_224,
    tokenizer_url: "https://huggingface.co/LiquidAI/LFM2.5-350M/resolve/9e6c6ccf47cd318696e137d381a7ded8fe4df09f/tokenizer.json",
    tokenizer_sha256: "df1d8d5ec5d091b460562ffd545e4a5e91d17d4a0db7ebe733be34ed374377bd",
    bos: "<|startoftext|>",
    stop: &["<|im_end|>", "<|endoftext|>"],
};

pub const MODELS: &[ModelSpec] = &[QWEN2_5_0_5B, LFM2_5_350M];

pub fn spec(id: &str) -> Option<ModelSpec> {
    MODELS
        .iter()
        .copied()
        .find(|m| m.id.eq_ignore_ascii_case(id.trim()))
}

pub fn models_dir(paths: &Paths) -> PathBuf {
    paths.data_dir.join("models")
}

pub fn display_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{} KiB", (bytes as f64 / 1024.0).round() as u64)
    } else {
        format!("{} MiB", (bytes as f64 / (1024.0 * 1024.0)).round() as u64)
    }
}

pub struct CachedModel {
    pub id: &'static str,
    pub bytes: u64,
    pub installed: bool,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct CacheRemoval {
    pub files: usize,
    pub bytes: u64,
}

/// Refuse a cache directory redirected to a different location.
fn existing_cache(paths: &Paths) -> Result<Option<PathBuf>> {
    let dir = models_dir(paths);
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => Ok(Some(dir)),
        Ok(_) => bail!("naming cache is not a directory: {}", dir.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("inspect {}", dir.display())),
    }
}

fn staging_prefix(dest: &std::path::Path) -> Result<String> {
    let name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .context("invalid naming model filename")?;
    Ok(format!("{name}.download-"))
}

fn named_download_part(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .and_then(|name| name.strip_suffix(".part"))
        .is_some_and(|id| {
            uuid::Uuid::parse_str(id)
                .is_ok_and(|uuid| uuid.get_version_num() == 4 && uuid.to_string() == id)
        })
}

fn cache_files(
    paths: &Paths,
    spec: &ModelSpec,
    directory: &std::path::Path,
) -> Result<Vec<PathBuf>> {
    let gguf = spec.gguf_path(paths);
    let tokenizer = spec.tokenizer_path(paths);
    let gguf_prefix = staging_prefix(&gguf)?;
    let tokenizer_prefix = staging_prefix(&tokenizer)?;
    let mut files = vec![
        gguf.with_extension("part"),
        tokenizer.with_extension("part"),
        gguf,
        tokenizer,
    ];
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_str().is_some_and(|name| {
            named_download_part(name, &gguf_prefix) || named_download_part(name, &tokenizer_prefix)
        }) {
            files.push(entry.path());
        }
    }
    Ok(files)
}

fn cached_file_bytes(file: &std::path::Path) -> Result<Option<u64>> {
    match std::fs::symlink_metadata(file) {
        Ok(meta) if meta.is_file() => Ok(Some(meta.len())),
        // The link itself can be removed without reading its target.
        Ok(meta) if meta.file_type().is_symlink() => Ok(Some(0)),
        Ok(_) => bail!("naming cache entry is not a file: {}", file.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("inspect {}", file.display())),
    }
}

pub fn cached_models(paths: &Paths) -> Result<Vec<CachedModel>> {
    let directory = models_dir(paths);
    if !directory.try_exists()? {
        return Ok(Vec::new());
    }
    let mut models = Vec::new();
    for spec in MODELS {
        let mut bytes = 0u64;
        let mut present = false;
        for file in cache_files(paths, spec, &directory)? {
            if let Some(size) = cached_file_bytes(&file)? {
                present = true;
                bytes = bytes.saturating_add(size);
            }
        }
        if present {
            models.push(CachedModel {
                id: spec.id,
                bytes,
                installed: spec.installed(paths),
            });
        }
    }
    Ok(models)
}

fn open_model_lock(directory: &std::path::Path, spec: &ModelSpec) -> Result<std::fs::File> {
    let lock_path = directory.join(format!("{}.lock", spec.file_stem()));
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("open naming model lock {}", lock_path.display()))
}

fn try_model_lock(directory: &std::path::Path, spec: &ModelSpec) -> Result<std::fs::File> {
    let lock = open_model_lock(directory, spec)?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(std::fs::TryLockError::WouldBlock) => bail!(
            "naming model '{}' is in use. Retry when its load or download finishes.",
            spec.id
        ),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("lock naming model {}", spec.id))
        }
    }
}

/// Remove weights, tokenizers and partial downloads for the selected models.
/// Lock files stay linked so a later download coordinates with this process.
pub fn remove_cached_models(paths: &Paths, selected: &[ModelSpec]) -> Result<CacheRemoval> {
    let Some(directory) = existing_cache(paths)? else {
        return Ok(CacheRemoval::default());
    };
    let _locks = selected
        .iter()
        .map(|spec| try_model_lock(&directory, spec))
        .collect::<Result<Vec<_>>>()?;
    let mut files = Vec::new();
    for spec in selected {
        for file in cache_files(paths, spec, &directory)? {
            if let Some(size) = cached_file_bytes(&file)? {
                files.push((file, size));
            }
        }
        let failure_state = load_failure_path(paths, spec);
        if let Some(size) = cached_file_bytes(&failure_state)? {
            files.push((failure_state, size));
        }
    }
    let mut removed = CacheRemoval::default();
    for (file, bytes) in files {
        std::fs::remove_file(&file)
            .with_context(|| format!("remove naming cache file {}", file.display()))?;
        removed.files += 1;
        removed.bytes = removed.bytes.saturating_add(bytes);
    }
    Ok(removed)
}

/// Whether this build can run a naming model at all.
pub const fn embedded_available() -> bool {
    cfg!(feature = "embedded-llm")
}

const DOWNLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
// Enough time for the larger weights at about 60 KB/s.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);

fn download_client(idle_timeout: Duration, timeout: Duration) -> Result<reqwest::Client> {
    let builder = reqwest::Client::builder()
        .user_agent(concat!("formless/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(idle_timeout)
        .timeout(timeout);
    #[cfg(test)]
    let builder = builder.no_proxy();
    Ok(builder.build()?)
}

/// Fetch missing model files. Hold a per-model lock across both files so
/// the daemon and CLI can share one download, including across processes.
pub async fn download(paths: &Paths, spec: &ModelSpec) -> Result<()> {
    use std::fs::TryLockError;

    let models = models_dir(paths);
    std::fs::create_dir_all(&models)?;
    // Keep the lock file in place so concurrent callers always lock the
    // same inode. A cancelling or exiting process releases the lock.
    let lock = open_model_lock(&models, spec)?;
    let deadline = tokio::time::Instant::now() + DOWNLOAD_TIMEOUT;
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if tokio::time::Instant::now() >= deadline => {
                bail!("timed out waiting for the {} download lock", spec.id)
            }
            Err(TryLockError::WouldBlock) => tokio::time::sleep(Duration::from_millis(100)).await,
            Err(TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("lock model {}", spec.id))
            }
        }
    }
    prepare_model_download(paths, spec)?;
    let http = download_client(DOWNLOAD_IDLE_TIMEOUT, DOWNLOAD_TIMEOUT)?;
    fetch_verified(
        &http,
        spec.tokenizer_url,
        spec.tokenizer_sha256,
        None,
        &spec.tokenizer_path(paths),
    )
    .await?;
    fetch_verified(
        &http,
        spec.gguf_url,
        spec.gguf_sha256,
        Some(spec.gguf_bytes),
        &spec.gguf_path(paths),
    )
    .await
}

struct DownloadPart(PathBuf);

impl Drop for DownloadPart {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Only the holder of the per-model lock may clean up this destination's staging files.
fn clear_abandoned_downloads(directory: &std::path::Path, prefix: &str) -> Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|name| named_download_part(name, prefix))
            && entry.file_type()?.is_file()
        {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

async fn fetch_verified(
    http: &reqwest::Client,
    url: &str,
    sha256: &str,
    bytes: Option<u64>,
    dest: &std::path::Path,
) -> Result<()> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;
    let directory = dest
        .parent()
        .context("model download has no parent directory")?;
    let prefix = staging_prefix(dest)?;
    clear_abandoned_downloads(directory, &prefix)?;
    match std::fs::metadata(dest) {
        Ok(meta) if !meta.is_file() => {
            bail!(
                "model download destination is not a file: {}",
                dest.display()
            )
        }
        Ok(meta) if bytes.is_none_or(|b| meta.len() == b) => return Ok(()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("inspect {}", dest.display())),
    }
    let resp = http.get(url).send().await?.error_for_status()?;
    // A unique file also avoids sharing an inode with an older downloader
    // that still writes the fixed .part name.
    let part = directory.join(format!("{prefix}{}.part", uuid::Uuid::new_v4()));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)?;
    let part = DownloadPart(part);
    let mut file = tokio::fs::File::from_std(file);
    let mut hasher = Sha256::new();
    let mut body = resp.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.with_context(|| format!("download {url}"))?;
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    drop(file);
    let got = format!("{:x}", hasher.finalize());
    if got != sha256 {
        bail!("checksum mismatch for {url}: expected {sha256}, got {got}");
    }
    // Commit synchronously before relinquishing the lock on cancellation.
    std::fs::rename(&part.0, dest)?;
    Ok(())
}

const MAX_TITLE_CHARS: usize = 60;
const HEURISTIC_WORDS: usize = 6;
/// Title budget, in grapheme clusters, for text written without spaces
/// between words (Thai, Chinese, Japanese) (#872).
const MAX_UNSPACED_GRAPHEMES: usize = 24;

/// Where a title came from: provisional `Heuristic` titles are replaced
/// once the naming model can do better (#871).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleSource {
    Heuristic,
    Model,
}

impl TitleSource {
    pub fn as_str(self) -> &'static str {
        match self {
            TitleSource::Heuristic => "heuristic",
            TitleSource::Model => "model",
        }
    }
}

/// Whether `s` is mostly written without spaces: few spaces for its
/// length, as in Thai or CJK.
fn unspaced(s: &str) -> bool {
    let graphemes = s.graphemes(true).count();
    let spaces = s.chars().filter(|c| c.is_whitespace()).count();
    graphemes > 12 && spaces * 12 < graphemes
}

/// The first `n` grapheme clusters of `s`, so a base letter never loses
/// its tone mark or vowel sign.
fn take_graphemes(s: &str, n: usize) -> &str {
    match s.grapheme_indices(true).nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// Title from a user message alone: its first non-empty line, cut to a
/// few words, or to a few characters when the line has no spaces.
pub fn heuristic_title(user: &str) -> Option<String> {
    let line = user.lines().map(str::trim).find(|l| !l.is_empty())?;
    let words: Vec<&str> = line.split_whitespace().collect();
    let mut title = words
        .iter()
        .take(HEURISTIC_WORDS)
        .copied()
        .collect::<Vec<_>>()
        .join(" ");
    let mut cut = words.len() > HEURISTIC_WORDS;
    if unspaced(&title) && title.graphemes(true).count() > MAX_UNSPACED_GRAPHEMES {
        title = take_graphemes(&title, MAX_UNSPACED_GRAPHEMES)
            .trim_end()
            .to_string();
        cut = true;
    }
    if cut {
        title.push('…');
    }
    clean_title(&title)
}

/// Recognized small-talk openers only. An uncertain short message may carry
/// the whole task in any script, so length is not evidence of triviality.
fn trivial(message: &str) -> bool {
    let t = message.trim();
    let opener = t.trim_matches(|c: char| c.is_ascii_punctuation() || c.is_whitespace());
    opener.is_empty()
        || (!t.contains('\n')
            && ["hi", "hello", "hey", "thanks", "thank you", "ok", "okay"]
                .iter()
                .any(|greeting| opener.eq_ignore_ascii_case(greeting)))
}

/// `text` is already trimmed. A long message keeps the head and the tail
/// (one third for the tail, with the separator included in the budget).
fn shape_naming_text(text: &str) -> String {
    if text.chars().count() <= MAX_PROMPT_CHARS {
        return text.to_string();
    }
    let separator = "\n…\n";
    let tail_chars = MAX_PROMPT_CHARS / 3;
    let head = truncate_chars(
        text,
        MAX_PROMPT_CHARS - tail_chars - separator.chars().count(),
    );
    let skip = text.chars().count() - tail_chars;
    let tail_at = text.char_indices().nth(skip).map_or(text.len(), |(i, _)| i);
    format!("{head}{separator}{}", &text[tail_at..])
}

/// What to name a Session from (#871): its first substantive user message
/// (greetings and other trivial openers are skipped when something follows
/// them), with its head and its tail when it is long, since the task often
/// comes after pasted context.
pub fn naming_text(user_messages: &[String]) -> Option<String> {
    let mut msgs = user_messages
        .iter()
        .map(|m| m.trim())
        .filter(|m| !m.is_empty());
    let first = msgs.clone().find(|m| !trivial(m));
    let text = first.or_else(|| msgs.next())?;
    Some(shape_naming_text(text))
}

/// Oldest-first user contents. Keeps the first nonempty trimmed row as the
/// fallback and the current row, and stops at the first nontrivial row.
/// Empty and trivial follow [`naming_text`]: Unicode trim, then conservative
/// recognized openers rather than a language-dependent length threshold.
pub(crate) fn try_naming_text_from_contents<I, S, E>(
    contents: I,
) -> std::result::Result<Option<String>, E>
where
    I: IntoIterator<Item = std::result::Result<S, E>>,
    S: AsRef<str>,
{
    let mut fallback: Option<String> = None;
    for content in contents {
        let content = content?;
        let trimmed = content.as_ref().trim();
        if trimmed.is_empty() {
            continue;
        }
        if !trivial(trimmed) {
            return Ok(Some(shape_naming_text(trimmed)));
        }
        if fallback.is_none() {
            fallback = Some(trimmed.to_string());
        }
    }
    Ok(fallback.as_deref().map(shape_naming_text))
}

/// Normalise raw model output into a title: first line, no "Title:"
/// prefix, no wrapping quotes/markdown, no trailing punctuation, capped
/// at a word boundary.
pub fn clean_title(raw: &str) -> Option<String> {
    let mut t = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    for prefix in ["title:", "conversation title:"] {
        // `get`: a non-ASCII title has no char boundary there.
        if t.get(..prefix.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
        {
            t = t[prefix.len()..].trim();
        }
    }
    const TRAILING: &[char] = &['.', '!', '?', ':', ';', ',', '。'];
    loop {
        let before = t;
        t = t.trim_end_matches(TRAILING).trim();
        // A heading marker needs separating whitespace: #1234 is text,
        // and a trailing # (C#, F#) is never a wrapper.
        let heading = t.trim_start_matches('#');
        if heading.starts_with(char::is_whitespace) {
            t = heading.trim_start();
        }
        if let Some(inner) = strip_title_wrapper(t) {
            t = inner.trim();
        }
        if t == before {
            break;
        }
    }
    let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.is_empty() {
        return None;
    }
    // Unspaced scripts get a character budget, cut between graphemes;
    // spaced text is cut at a word boundary (#872).
    if unspaced(&t) {
        let body = t.trim_end_matches('…');
        if body.graphemes(true).count() <= MAX_UNSPACED_GRAPHEMES {
            return Some(t);
        }
        return Some(format!(
            "{}…",
            take_graphemes(body, MAX_UNSPACED_GRAPHEMES).trim_end()
        ));
    }
    if t.graphemes(true).count() <= MAX_TITLE_CHARS {
        return Some(t);
    }
    let cut = take_graphemes(&t, MAX_TITLE_CHARS);
    let cut = match cut.rfind(' ') {
        Some(i) if cut[..i].graphemes(true).count() > MAX_TITLE_CHARS / 2 => &cut[..i],
        _ => cut,
    };
    Some(format!("{}…", cut.trim_end()))
}

/// Strip only an enclosing pair, never independent punctuation at either end.
fn strip_title_wrapper(t: &str) -> Option<&str> {
    for (open, close) in [
        ('"', '"'),
        ('\'', '\''),
        ('“', '”'),
        ('‘', '’'),
        ('「', '」'),
    ] {
        if let Some(inner) = t.strip_prefix(open).and_then(|s| s.strip_suffix(close)) {
            // A prior closer means these are separate quoted phrases,
            // not one enclosing quote around the entire title.
            if !inner.contains(close) {
                return Some(inner);
            }
        }
    }
    for marker in ['*', '`'] {
        let leading = t.chars().take_while(|c| *c == marker).count();
        let trailing = t.chars().rev().take_while(|c| *c == marker).count();
        // Both markers are ASCII; these offsets are UTF-8 boundaries.
        if leading > 0 && leading == trailing {
            if leading * 2 <= t.len() {
                let inner = &t[leading..t.len() - trailing];
                // An equal-width delimiter inside closes the first span
                // before the title ends (`foo` and `bar`, for example).
                if !inner.split(|c| c != marker).any(|run| run.len() == leading) {
                    return Some(inner);
                }
            }
            if leading == t.len() && leading % 2 == 0 {
                return Some("");
            }
        }
    }
    None
}

fn truncate_chars(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

#[cfg(any(feature = "embedded-llm", test))]
const SYSTEM: &str = "You write short titles for chat conversations. Reply with only the title, a short phrase in the same language as the conversation (a few words; for Thai, Chinese or Japanese a short phrase without spaces), no quotes, no trailing punctuation.";
const MAX_PROMPT_CHARS: usize = 1200;
#[cfg(feature = "embedded-llm")]
const MAX_NEW_TOKENS: usize = 24;

#[cfg(any(feature = "embedded-llm", test))]
fn prompt(spec: &ModelSpec, user: &str) -> String {
    format!(
        "{}<|im_start|>system\n{SYSTEM}<|im_end|>\n<|im_start|>user\nConversation:\n{}\n\nTitle:<|im_end|>\n<|im_start|>assistant\n",
        spec.bos,
        truncate_chars(user.trim(), MAX_PROMPT_CHARS)
    )
}

#[cfg(feature = "embedded-llm")]
mod embedded {
    use super::{evict_idle_cache, prompt, Arch, CacheIdentity, ModelSpec, MAX_NEW_TOKENS};
    use crate::Paths;
    use anyhow::{bail, Result};
    use candle_core::{quantized::gguf_file, Device, Tensor};
    use candle_transformers::models::{quantized_lfm2, quantized_qwen2};
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    const CACHE_IDLE_PERIOD: Duration = Duration::from_secs(15 * 60);
    const CACHE_SWEEP_INTERVAL: Duration = Duration::from_secs(30);

    enum Weights {
        Qwen2(quantized_qwen2::ModelWeights),
        Lfm2(quantized_lfm2::ModelWeights),
    }
    impl Weights {
        fn forward(&mut self, x: &Tensor, pos: usize) -> candle_core::Result<Tensor> {
            match self {
                Weights::Qwen2(m) => m.forward(x, pos),
                Weights::Lfm2(m) => m.forward(x, pos),
            }
        }
    }

    /// Weights and tokenizer, loaded once per spec and reused: opening the
    /// GGUF costs more than titling itself.
    pub(super) struct Loaded {
        model: Weights,
        tok: tokenizers::Tokenizer,
        stops: Vec<u32>,
    }

    pub(super) fn load(paths: &Paths, spec: &ModelSpec) -> Result<Loaded> {
        let dev = Device::Cpu;
        let mut file = std::fs::File::open(spec.gguf_path(paths))?;
        let content = gguf_file::Content::read(&mut file)?;
        let model = match spec.arch {
            Arch::Qwen2 => Weights::Qwen2(quantized_qwen2::ModelWeights::from_gguf(
                content, &mut file, &dev,
            )?),
            Arch::Lfm2 => Weights::Lfm2(quantized_lfm2::ModelWeights::from_gguf(
                content, &mut file, &dev,
            )?),
        };
        let tok = tokenizers::Tokenizer::from_file(spec.tokenizer_path(paths))
            .map_err(anyhow::Error::msg)?;
        let stops = spec
            .stop
            .iter()
            .filter_map(|s| tok.token_to_id(s))
            .collect();
        Ok(Loaded { model, tok, stops })
    }

    pub(super) struct CachedLoaded {
        pub(super) identity: CacheIdentity,
        pub(super) last_used: Instant,
        pub(super) loaded: Loaded,
    }

    pub(super) static CACHE: std::sync::Mutex<Option<CachedLoaded>> = std::sync::Mutex::new(None);

    pub(super) fn ensure_idle_unloader() -> Result<()> {
        static STARTED: OnceLock<std::result::Result<(), String>> = OnceLock::new();
        match STARTED.get_or_init(|| {
            std::thread::Builder::new()
                .name("naming-model-cache".into())
                .spawn(|| loop {
                    std::thread::sleep(CACHE_SWEEP_INTERVAL);
                    let mut cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
                    let last_used = cache.as_ref().map(|cached| cached.last_used);
                    if last_used.is_some_and(|last_used| {
                        evict_idle_cache(&mut cache, last_used, Instant::now(), CACHE_IDLE_PERIOD)
                    }) {
                        tracing::debug!("unloaded idle session-naming model");
                    }
                })
                .map(|_| ())
                .map_err(|error| error.to_string())
        }) {
            Ok(()) => Ok(()),
            Err(error) => bail!("could not start naming model cache idle-unloader: {error}"),
        }
    }

    pub(super) fn generate(l: &mut Loaded, spec: &ModelSpec, user: &str) -> Result<String> {
        let dev = Device::Cpu;
        let ids = l
            .tok
            .encode(prompt(spec, user), false)
            .map_err(anyhow::Error::msg)?
            .get_ids()
            .to_vec();
        let mut out = Vec::new();
        let mut input = Tensor::new(ids.as_slice(), &dev)?.unsqueeze(0)?;
        // Position 0 resets the model's KV cache from the previous title.
        let mut pos = 0;
        for _ in 0..MAX_NEW_TOKENS {
            let logits = l.model.forward(&input, pos)?.squeeze(0)?;
            // Some models return logits for every position, others only the last.
            let logits = if logits.rank() == 2 {
                logits.get(logits.dim(0)? - 1)?
            } else {
                logits
            };
            let next = logits.argmax(0)?.to_scalar::<u32>()?;
            pos += input.dim(1)?;
            if l.stops.contains(&next) {
                break;
            }
            out.push(next);
            // Titles are one line; stop as soon as the model starts another.
            if l.tok
                .decode(&[next], true)
                .map_err(anyhow::Error::msg)?
                .contains('\n')
            {
                break;
            }
            input = Tensor::new(&[next], &dev)?.unsqueeze(0)?;
        }
        l.tok.decode(&out, true).map_err(anyhow::Error::msg)
    }
}

/// Run the model on the first user message. Blocking and CPU-heavy
/// (~0.5-1 s, plus loading the model the first time): call from
/// `spawn_blocking`, never from an async task.
#[cfg(feature = "embedded-llm")]
pub fn llm_title(paths: &Paths, spec: &ModelSpec, user: &str) -> Result<String> {
    embedded::ensure_idle_unloader()?;
    let mut cache = embedded::CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if !spec.installed(paths) {
        *cache = None;
        bail!("naming model files are missing");
    }
    let _model_lock = match try_model_lock(&models_dir(paths), spec) {
        Ok(lock) => lock,
        Err(error) => {
            *cache = None;
            return Err(error);
        }
    };
    if !spec.installed(paths) {
        *cache = None;
        bail!("naming model files are missing");
    }
    let signature = spec_signature(spec);
    let mut failure_state = read_load_failure_state(paths, spec)?;
    if let Some(state) = failure_state.as_ref() {
        if state.phase == LoadFailurePhase::CleanupPending {
            *cache = None;
            failure_state = Some(finish_pending_cleanup(paths, spec, state)?);
            if !spec.installed(paths) {
                bail!("failed naming model files were removed; download them before retrying");
            }
        }
    }
    let files = match model_files(paths, spec) {
        Ok(files) => files,
        Err(error) => {
            *cache = None;
            return Err(error);
        }
    };
    let identity = CacheIdentity {
        spec_signature: signature.clone(),
        gguf_path: spec.gguf_path(paths),
        tokenizer_path: spec.tokenizer_path(paths),
        files,
    };
    if !cache
        .as_ref()
        .is_some_and(|cached| cached.identity.matches(paths, spec, &signature, files))
    {
        *cache = None;
        let disposition = load_disposition(failure_state.as_ref(), &signature, files);
        if disposition == LoadDisposition::Blocked {
            bail!(
                "naming model {} previously failed to load; replace its files or change the spec to retry",
                spec.id
            );
        }
        match embedded::load(paths, spec) {
            Ok(loaded) => {
                clear_load_failure_state(paths, spec)?;
                *cache = Some(embedded::CachedLoaded {
                    identity,
                    last_used: Instant::now(),
                    loaded,
                });
            }
            Err(e) => {
                let phase = if disposition == LoadDisposition::Retry {
                    LoadFailurePhase::Blocked
                } else {
                    LoadFailurePhase::CleanupPending
                };
                let failure = LoadFailureState {
                    spec_signature: signature,
                    files,
                    phase,
                };
                write_load_failure_state(paths, spec, &failure)?;
                if phase == LoadFailurePhase::CleanupPending {
                    tracing::warn!(
                        "session-naming model {} would not load; deleting it for one re-download",
                        spec.id
                    );
                    if let Err(cleanup_error) = finish_pending_cleanup(paths, spec, &failure) {
                        return Err(e.context(format!(
                            "load the naming model; cleanup failed: {cleanup_error:#}"
                        )));
                    }
                } else {
                    tracing::warn!(
                        "session-naming model {} failed to load again; suppressing further downloads until its spec or files change",
                        spec.id
                    );
                }
                return Err(e.context("load the naming model"));
            }
        }
    }
    let loaded = &mut cache.as_mut().expect("loaded above").loaded;
    let result = embedded::generate(loaded, spec, user);
    let result = evict_cache_on_error(&mut cache, result);
    if result.is_ok() {
        cache
            .as_mut()
            .expect("successful generation retains cache")
            .last_used = Instant::now();
    }
    result
}

#[cfg(not(feature = "embedded-llm"))]
pub fn llm_title(_paths: &Paths, _spec: &ModelSpec, _user: &str) -> Result<String> {
    bail!("this build has no embedded model support (feature `embedded-llm`)")
}

/// Whether the naming model can run now.
pub fn model_ready(paths: &Paths, spec: Option<&ModelSpec>) -> bool {
    spec.is_some_and(|s| embedded_available() && s.installed(paths))
}

/// Best available title and where it came from: the embedded model when
/// installed, else the heuristic. Blocking; see [`llm_title`].
pub fn title(paths: &Paths, spec: Option<&ModelSpec>, user: &str) -> Option<(String, TitleSource)> {
    if let Some(spec) = spec.filter(|s| model_ready(paths, Some(s))) {
        match llm_title(paths, spec, user) {
            Ok(raw) => {
                if let Some(t) = clean_title(&raw) {
                    return Some((t, TitleSource::Model));
                }
            }
            Err(e) => tracing::warn!("session naming model failed: {e:#}"),
        }
    }
    heuristic_title(user).map(|t| (t, TitleSource::Heuristic))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache_fixture() -> (Paths, PathBuf) {
        let root = std::env::temp_dir().join(format!("fl-naming-cache-{}", uuid::Uuid::new_v4()));
        let paths = Paths::from_dirs(root.join("d"), root.join("c")).unwrap();
        std::fs::create_dir_all(models_dir(&paths)).unwrap();
        (paths, root)
    }

    #[cfg(feature = "embedded-llm")]
    fn invalid_fixture_spec() -> ModelSpec {
        ModelSpec {
            id: "invalid-fixture",
            arch: Arch::Qwen2,
            gguf_url: "http://127.0.0.1:1/weights",
            gguf_sha256: "invalid-fixture-weights",
            gguf_bytes: 4,
            tokenizer_url: "http://127.0.0.1:1/tokenizer",
            tokenizer_sha256: "invalid-fixture-tokenizer",
            bos: "",
            stop: &[],
        }
    }

    #[cfg(feature = "embedded-llm")]
    fn write_invalid_fixture(paths: &Paths, spec: &ModelSpec, marker: u8, timestamp: u64) {
        let gguf = spec.gguf_path(paths);
        let tokenizer = spec.tokenizer_path(paths);
        std::fs::write(&gguf, [b'b', b'a', b'd', marker]).unwrap();
        std::fs::write(&tokenizer, b"{}").unwrap();
        let modified = std::time::SystemTime::now() + Duration::from_secs(timestamp);
        for path in [gguf, tokenizer] {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(modified))
                .unwrap();
        }
    }

    #[test]
    fn naming_cache_identity_tracks_model_files_and_spec() {
        let (paths, root) = cache_fixture();
        let spec = QWEN2_5_0_5B;
        std::fs::write(spec.gguf_path(&paths), b"weights").unwrap();
        std::fs::write(spec.tokenizer_path(&paths), b"tokenizer").unwrap();
        let files = model_files(&paths, &spec).unwrap();
        let signature = spec_signature(&spec);
        let identity = CacheIdentity {
            spec_signature: signature.clone(),
            gguf_path: spec.gguf_path(&paths),
            tokenizer_path: spec.tokenizer_path(&paths),
            files,
        };
        assert!(identity.matches(&paths, &spec, &signature, files));

        let other_paths = Paths::from_dirs(root.join("other-d"), root.join("other-c")).unwrap();
        assert!(!identity.matches(&other_paths, &spec, &signature, files));

        let changed_spec = ModelSpec {
            gguf_sha256: "changed checksum",
            ..spec
        };
        assert!(!identity.matches(&paths, &changed_spec, &spec_signature(&changed_spec), files));

        let weights = spec.gguf_path(&paths);
        let modified = std::time::SystemTime::now() + Duration::from_secs(10);
        std::fs::File::options()
            .write(true)
            .open(weights)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        let changed_files = model_files(&paths, &spec).unwrap();
        assert_ne!(files, changed_files);
        assert!(!identity.matches(&paths, &spec, &signature, changed_files));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn naming_load_failure_is_durable_until_spec_or_files_change() {
        let (paths, root) = cache_fixture();
        let spec = QWEN2_5_0_5B;
        std::fs::write(spec.gguf_path(&paths), b"weights").unwrap();
        std::fs::write(spec.tokenizer_path(&paths), b"tokenizer").unwrap();
        let files = model_files(&paths, &spec).unwrap();
        let signature = spec_signature(&spec);
        assert_eq!(
            load_disposition(None, &signature, files),
            LoadDisposition::FirstAttempt
        );
        write_load_failure_state(
            &paths,
            &spec,
            &LoadFailureState {
                spec_signature: signature.clone(),
                files,
                phase: LoadFailurePhase::RetryAvailable,
            },
        )
        .unwrap();

        let restarted = Paths::from_dirs(paths.data_dir.clone(), paths.config_dir.clone()).unwrap();
        let retry_state = read_load_failure_state(&restarted, &spec).unwrap().unwrap();
        assert_eq!(
            load_disposition(Some(&retry_state), &signature, files),
            LoadDisposition::Retry
        );
        let blocked = LoadFailureState {
            phase: LoadFailurePhase::Blocked,
            ..retry_state
        };
        write_load_failure_state(&restarted, &spec, &blocked).unwrap();
        let blocked = read_load_failure_state(&restarted, &spec).unwrap().unwrap();
        assert_eq!(
            load_disposition(Some(&blocked), &signature, files),
            LoadDisposition::Blocked
        );
        let changed_files = ModelFiles {
            gguf: FileStamp {
                bytes: files.gguf.bytes + 1,
                ..files.gguf
            },
            ..files
        };
        assert_eq!(
            load_disposition(Some(&blocked), &signature, changed_files),
            LoadDisposition::FirstAttempt
        );
        let changed_spec = ModelSpec {
            gguf_sha256: "changed checksum",
            ..spec
        };
        assert_eq!(
            load_disposition(Some(&blocked), &spec_signature(&changed_spec), files),
            LoadDisposition::FirstAttempt
        );
        std::fs::remove_file(spec.gguf_path(&restarted)).unwrap();
        std::fs::remove_file(spec.tokenizer_path(&restarted)).unwrap();
        let failure_state_bytes = std::fs::metadata(load_failure_path(&restarted, &spec))
            .unwrap()
            .len();
        assert_eq!(
            remove_cached_models(&restarted, &[spec]).unwrap(),
            CacheRemoval {
                files: 1,
                bytes: failure_state_bytes
            }
        );
        assert!(read_load_failure_state(&restarted, &spec)
            .unwrap()
            .is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(feature = "embedded-llm")]
    #[tokio::test]
    async fn llm_title_retries_once_then_persists_blocked_state_across_restart() {
        let (paths, root) = cache_fixture();
        let spec = invalid_fixture_spec();
        write_invalid_fixture(&paths, &spec, b'1', 10);
        let original_files = model_files(&paths, &spec).unwrap();

        assert!(llm_title(&paths, &spec, "hello").is_err());
        assert!(!spec.gguf_path(&paths).exists());
        assert!(!spec.tokenizer_path(&paths).exists());
        let retry = read_load_failure_state(&paths, &spec).unwrap().unwrap();
        assert_eq!(retry.phase, LoadFailurePhase::RetryAvailable);
        assert_eq!(retry.files, original_files);

        write_invalid_fixture(&paths, &spec, b'2', 20);
        let replacement_files = model_files(&paths, &spec).unwrap();
        assert_ne!(original_files, replacement_files);
        assert!(llm_title(&paths, &spec, "hello").is_err());
        let blocked = read_load_failure_state(&paths, &spec).unwrap().unwrap();
        assert_eq!(blocked.phase, LoadFailurePhase::Blocked);
        assert_eq!(blocked.files, replacement_files);
        assert!(spec.gguf_path(&paths).exists());
        assert!(spec.tokenizer_path(&paths).exists());
        let download_error = download(&paths, &spec).await.unwrap_err();
        assert!(download_error
            .to_string()
            .contains("previously failed to load"));

        let restarted = Paths::from_dirs(paths.data_dir.clone(), paths.config_dir.clone()).unwrap();
        let error = llm_title(&restarted, &spec, "hello").unwrap_err();
        assert!(error.to_string().contains("previously failed to load"));
        assert_eq!(
            read_load_failure_state(&restarted, &spec).unwrap().unwrap(),
            blocked
        );
        assert!(spec.gguf_path(&restarted).exists());

        write_invalid_fixture(&restarted, &spec, b'3', 30);
        assert!(llm_title(&restarted, &spec, "hello").is_err());
        let changed_file_retry = read_load_failure_state(&restarted, &spec).unwrap().unwrap();
        assert_eq!(changed_file_retry.phase, LoadFailurePhase::RetryAvailable);
        assert!(!spec.gguf_path(&restarted).exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(feature = "embedded-llm")]
    #[test]
    fn llm_title_resumes_legacy_retry_cleanup_after_crash() {
        let (paths, root) = cache_fixture();
        let spec = invalid_fixture_spec();
        write_invalid_fixture(&paths, &spec, b'1', 10);
        let files = model_files(&paths, &spec).unwrap();
        let signature = spec_signature(&spec);
        let legacy_state = format!(
            "v1\n{signature}\nretry\n{}\n{}\n{}\n{}\n{}\n{}\n",
            files.gguf.bytes,
            files.gguf.modified_secs,
            files.gguf.modified_nanos,
            files.tokenizer.bytes,
            files.tokenizer.modified_secs,
            files.tokenizer.modified_nanos,
        );
        std::fs::write(load_failure_path(&paths, &spec), legacy_state).unwrap();

        let restarted = Paths::from_dirs(paths.data_dir.clone(), paths.config_dir.clone()).unwrap();
        let error = llm_title(&restarted, &spec, "hello").unwrap_err();
        assert!(error
            .to_string()
            .contains("failed naming model files were removed"));
        assert!(!spec.gguf_path(&restarted).exists());
        assert!(!spec.tokenizer_path(&restarted).exists());
        let retry = read_load_failure_state(&restarted, &spec).unwrap().unwrap();
        assert_eq!(retry.phase, LoadFailurePhase::RetryAvailable);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(all(feature = "embedded-llm", unix))]
    #[tokio::test]
    async fn download_stops_when_pending_cleanup_fails() {
        use std::os::unix::fs::PermissionsExt;

        let (paths, root) = cache_fixture();
        let spec = invalid_fixture_spec();
        write_invalid_fixture(&paths, &spec, b'1', 10);
        let state = LoadFailureState {
            spec_signature: spec_signature(&spec),
            files: model_files(&paths, &spec).unwrap(),
            phase: LoadFailurePhase::CleanupPending,
        };
        write_load_failure_state(&paths, &spec, &state).unwrap();
        drop(try_model_lock(&models_dir(&paths), &spec).unwrap());

        let directory = models_dir(&paths);
        let probe = directory.join("cleanup-probe");
        std::fs::write(&probe, b"").unwrap();
        let original_mode = std::fs::metadata(&directory).unwrap().permissions().mode();
        std::fs::set_permissions(
            &directory,
            std::fs::Permissions::from_mode(original_mode & !0o222),
        )
        .unwrap();
        // A privileged release container can delete files despite the mode.
        // In that case make inspection fail on a directory at the weights path.
        let expected_error = match std::fs::remove_file(&probe) {
            Ok(()) => {
                let weights = spec.gguf_path(&paths);
                std::fs::remove_file(&weights).unwrap();
                std::fs::create_dir(&weights).unwrap();
                "not a model file:"
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                "remove failed naming model file"
            }
            Err(error) => panic!("unexpected error removing cleanup probe: {error}"),
        };
        let result = download(&paths, &spec).await;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(original_mode))
            .unwrap();

        let error = result.unwrap_err();
        assert!(format!("{error:#}").contains(expected_error));
        assert!(spec.gguf_path(&paths).exists());
        assert!(spec.tokenizer_path(&paths).is_file());
        assert_eq!(
            read_load_failure_state(&paths, &spec)
                .unwrap()
                .unwrap()
                .phase,
            LoadFailurePhase::CleanupPending
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn generation_failure_evicts_cached_weights_and_idle_period_expires() {
        let mut cache = Some("loaded weights");
        let result = evict_cache_on_error(&mut cache, Err::<(), _>("inference failed"));
        assert_eq!(result, Err("inference failed"));
        assert!(cache.is_none());

        let last_used = Instant::now();
        let mut cache = Some("loaded weights");
        assert!(!evict_idle_cache(
            &mut cache,
            last_used,
            last_used + Duration::from_secs(899),
            Duration::from_secs(900)
        ));
        assert!(cache.is_some());
        assert!(evict_idle_cache(
            &mut cache,
            last_used,
            last_used + Duration::from_secs(900),
            Duration::from_secs(900)
        ));
        assert!(cache.is_none());
    }

    #[test]
    fn naming_cache_reports_bytes_and_removes_selected_models_and_parts() {
        let (paths, root) = cache_fixture();
        let qwen = QWEN2_5_0_5B;
        let lfm = LFM2_5_350M;
        let weights = qwen.gguf_path(&paths);
        std::fs::File::create(&weights)
            .unwrap()
            .set_len(qwen.gguf_bytes)
            .unwrap();
        std::fs::write(qwen.tokenizer_path(&paths), b"{}").unwrap();
        std::fs::write(weights.with_extension("part"), b"old").unwrap();
        let part = models_dir(&paths).join(format!(
            "{}{}.part",
            staging_prefix(&weights).unwrap(),
            uuid::Uuid::new_v4()
        ));
        std::fs::write(part, b"part").unwrap();
        std::fs::write(
            lfm.tokenizer_path(&paths).with_extension("part"),
            b"partial",
        )
        .unwrap();
        let unrelated = models_dir(&paths).join("notes.txt");
        std::fs::write(&unrelated, b"keep").unwrap();

        let models = cached_models(&paths).unwrap();
        let totals: Vec<_> = models
            .iter()
            .map(|model| (model.id, model.bytes, model.installed))
            .collect();
        assert_eq!(
            totals,
            [(qwen.id, qwen.gguf_bytes + 9, true), (lfm.id, 7, false)]
        );
        assert_eq!(
            remove_cached_models(&paths, &[qwen]).unwrap(),
            CacheRemoval {
                files: 4,
                bytes: qwen.gguf_bytes + 9
            }
        );
        assert_eq!(cached_models(&paths).unwrap()[0].id, lfm.id);
        assert_eq!(
            remove_cached_models(&paths, MODELS).unwrap(),
            CacheRemoval { files: 1, bytes: 7 }
        );
        assert!(cached_models(&paths).unwrap().is_empty());
        assert!(unrelated.is_file());
        assert!(models_dir(&paths)
            .join(format!("{}.lock", qwen.file_stem()))
            .is_file());
        assert_eq!(
            remove_cached_models(&paths, MODELS).unwrap(),
            CacheRemoval::default()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remove_all_requires_exclusive_access_to_every_selected_model() {
        // A parallel sibling may fork while the model lock is held. Its
        // close-on-exec descriptor still holds the lock until that child
        // execs. Exercise release in a single-test process after exec.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "namer::tests::remove_all_exclusive_access_child_fixture",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("running 1 test"),
            "isolated model-cache fixture did not pass one test: {}\n{stdout}{stderr}",
            output.status
        );
    }

    #[test]
    #[ignore = "private subprocess fixture for the exclusive model-cache test"]
    fn remove_all_exclusive_access_child_fixture() {
        let (paths, root) = cache_fixture();
        let active = try_model_lock(&models_dir(&paths), &LFM2_5_350M).unwrap();
        let first = QWEN2_5_0_5B.gguf_path(&paths);
        let second = LFM2_5_350M.gguf_path(&paths).with_extension("part");
        std::fs::write(&first, b"first").unwrap();
        std::fs::write(&second, b"second").unwrap();
        let error = remove_cached_models(&paths, MODELS).unwrap_err();
        assert!(error.to_string().contains("is in use"));
        assert!(first.is_file() && second.is_file());
        drop(active);
        assert_eq!(
            remove_cached_models(&paths, MODELS).unwrap(),
            CacheRemoval {
                files: 2,
                bytes: 11
            }
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn removal_preserves_files_outside_a_redirected_cache_directory() {
        let (paths, root) = cache_fixture();
        let models = models_dir(&paths);
        let outside = root.join("elsewhere");
        std::fs::rename(&models, &outside).unwrap();
        let filename = QWEN2_5_0_5B.gguf_path(&paths);
        let outside_weights = outside.join(filename.file_name().unwrap());
        std::fs::write(&outside_weights, b"keep this model").unwrap();
        std::os::unix::fs::symlink(&outside, &models).unwrap();
        assert_eq!(cached_models(&paths).unwrap()[0].bytes, 15);
        assert!(remove_cached_models(&paths, MODELS).is_err());
        assert_eq!(std::fs::read(outside_weights).unwrap(), b"keep this model");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn clean_title_strips_wrapping_and_prefixes() {
        assert_eq!(
            clean_title("\"Top 5 Hacker News Stories\"").as_deref(),
            Some("Top 5 Hacker News Stories")
        );
        assert_eq!(clean_title("Title: \"Hi\"").as_deref(), Some("Hi"));
        assert_eq!(
            clean_title("**CSV to JSON**.\nmore").as_deref(),
            Some("CSV to JSON")
        );
        assert_eq!(clean_title("  \n \"\" "), None);
    }

    #[test]
    fn title_cleanup_preserves_unpaired_punctuation_in_both_paths() {
        for title in [
            "Port this to C#",
            "Port this to F#",
            "#1234 is flaky again",
            "Explain `useEffect`",
            "**kwargs vs *args",
            "'til the build passes",
            "A trailing apostrophe'",
            "Unmatched quote\"",
            "“Unclosed quote",
            "Wrong quote”",
            "**Unequal stars*",
            "``Unequal backticks`",
            "#No heading",
            "Keep trailing #",
            "`foo` and `bar`",
            "*foo* and *bar*",
            "**foo** and **bar**",
            "\"foo\" and \"bar\"",
            "“foo” and “bar”",
            "*",
            "`",
        ] {
            assert_eq!(
                clean_title(title).as_deref(),
                Some(title),
                "model cleanup: {title}"
            );
            assert_eq!(
                heuristic_title(title).as_deref(),
                Some(title),
                "heuristic cleanup: {title}"
            );
        }
    }

    #[test]
    fn title_cleanup_removes_only_balanced_nested_wrappers() {
        for (raw, expected) in [
            ("\"**C#**\".", "C#"),
            ("## **Title**", "Title"),
            ("# Title #", "Title #"),
            ("###\tTitle", "Title"),
            ("*Title*", "Title"),
            ("**Title**", "Title"),
            ("***Title***", "Title"),
            ("`Title`", "Title"),
            ("``Title``", "Title"),
            ("``Title with `code` ``", "Title with `code`"),
            ("**Title with *italic* text**", "Title with *italic* text"),
            ("'Title'", "Title"),
            ("“Title”", "Title"),
            ("‘Title’", "Title"),
            ("「名前」", "名前"),
            ("Title: \"**Hello**\"!", "Hello"),
            ("Conversation title: **Hello**.\nignored", "Hello"),
        ] {
            assert_eq!(clean_title(raw).as_deref(), Some(expected), "{raw}");
        }
        for empty in ["\"\"", "**", "``", "‘’", "「」", "** **"] {
            assert_eq!(clean_title(empty), None, "{empty}");
        }
    }

    #[test]
    fn clean_title_caps_length_on_char_boundaries() {
        let long = "ทดสอบ ".repeat(30);
        let t = clean_title(&long).unwrap();
        assert!(t.chars().count() <= MAX_TITLE_CHARS + 1);
        assert!(t.ends_with('…'));
    }

    /// No cut leaves a Thai base letter without its tone mark or vowel
    /// sign: the kept text is a prefix of whole grapheme clusters.
    fn whole_graphemes(original: &str, title: &str) -> bool {
        let kept = title.trim_end_matches('…');
        let gs: Vec<&str> = original.graphemes(true).collect();
        let mut acc = String::new();
        for g in gs {
            if acc == kept {
                return true;
            }
            acc.push_str(g);
        }
        acc == kept
    }

    #[test]
    fn unspaced_thai_and_cjk_titles_are_cut_between_graphemes() {
        // Realistic unspaced Thai: tone marks and above/below vowels.
        let thai = "ช่วยเขียนสคริปต์ที่แปลงไฟล์ซีเอสวีเป็นเจสันให้หน่อยได้ไหมครับ แล้วก็อธิบายด้วย";
        let h = heuristic_title(thai).unwrap();
        assert!(h.ends_with('…'), "{h}");
        assert!(
            h.graphemes(true).count() <= MAX_UNSPACED_GRAPHEMES + 1,
            "{h}"
        );
        assert!(whole_graphemes(thai, &h), "{h}");
        assert_ne!(h, thai, "not the whole first line");

        let ja = "このリポジトリのビルドが失敗する原因を調べて修正してください。テストも追加して";
        let h = heuristic_title(ja).unwrap();
        assert!(
            h.graphemes(true).count() <= MAX_UNSPACED_GRAPHEMES + 1,
            "{h}"
        );
        assert!(whole_graphemes(ja, &h), "{h}");

        // Model output in Thai that runs long is cut the same way.
        let c = clean_title("สรุปข่าวเทคโนโลยีประจำสัปดาห์นี้แบบละเอียดมากมายหลายหัวข้อ").unwrap();
        assert!(
            c.graphemes(true).count() <= MAX_UNSPACED_GRAPHEMES + 1,
            "{c}"
        );
        assert!(
            whole_graphemes("สรุปข่าวเทคโนโลยีประจำสัปดาห์นี้แบบละเอียดมากมายหลายหัวข้อ", &c),
            "{c}"
        );
        // A short one is kept whole.
        assert_eq!(clean_title("แปลงไฟล์ CSV").as_deref(), Some("แปลงไฟล์ CSV"));
        // Mixed Thai-English keeps word cutting.
        assert_eq!(
            heuristic_title("ช่วย debug โค้ด Rust ตัวนี้ ที่ compile ไม่ผ่าน").as_deref(),
            Some("ช่วย debug โค้ด Rust ตัวนี้ ที่…")
        );
    }

    #[test]
    fn naming_retains_short_requests_and_skips_only_recognized_openers() {
        let log = format!("{}\nPrivate log tail", "long pasted context\n".repeat(200));
        for request in [
            "Fix the CI",
            "Add tests",
            "修复登录错误",
            "แก้บั๊ก",
            "🦀",
            "你好",
            "hi there, fix CI",
            "No",
            "e\u{301}",
        ] {
            let messages = vec!["".into(), format!("  {request}  "), log.clone()];
            assert_eq!(naming_text(&messages).as_deref(), Some(request));
            let selected =
                try_naming_text_from_contents(messages.iter().map(|s| Ok::<_, ()>(s.as_str())))
                    .unwrap();
            assert_eq!(selected.as_deref(), Some(request));
        }
        for opener in ["hi", "Hello?", "HEY!", "ok", "Thank you.", "!!!", "  ...  "] {
            let messages = vec![opener.into(), "convert this csv to json please".into()];
            assert_eq!(
                naming_text(&messages).as_deref(),
                Some("convert this csv to json please")
            );
        }
        assert_eq!(naming_text(&[]), None);
        assert_eq!(naming_text(&["".into(), " \n ".into()]), None);
        assert_eq!(
            naming_text(&["hi".into(), "okay".into(), "!!!".into()]).as_deref(),
            Some("hi")
        );
        assert_eq!(
            naming_text(&["".into(), "!!!".into(), "hi".into()]).as_deref(),
            Some("!!!")
        );
        let selected = naming_text(&["hi".into(), log.clone()]).unwrap();
        assert_eq!(selected, shape_naming_text(&log));
        assert!(selected.ends_with("Private log tail"));
        assert!(selected.chars().count() <= MAX_PROMPT_CHARS);
    }

    #[test]
    fn shaped_naming_tail_reaches_every_supported_prompt_intact() {
        let ending = "Now: summarise the bug above ไทย 日本語 🦀";
        let long = format!("{}\n{ending}", "context 日本語\n".repeat(200));
        let shaped = naming_text(&[long]).unwrap();
        assert!(shaped.chars().count() <= MAX_PROMPT_CHARS);
        for spec in MODELS {
            assert!(prompt(spec, &shaped).contains(ending), "{}", spec.id);
        }
        for length in [1, MAX_PROMPT_CHARS - 1, MAX_PROMPT_CHARS] {
            let short = "日".repeat(length);
            let shaped = naming_text(std::slice::from_ref(&short)).unwrap();
            assert_eq!(shaped, short);
            assert_eq!(
                prompt(&QWEN2_5_0_5B, &shaped),
                prompt(&QWEN2_5_0_5B, &short)
            );
        }
    }

    #[test]
    fn naming_skips_trivial_openers_and_keeps_the_tail_of_long_messages() {
        let msgs = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            naming_text(&msgs(&["hi", "convert this csv to json please"])).as_deref(),
            Some("convert this csv to json please")
        );
        assert_eq!(naming_text(&msgs(&["hi"])).as_deref(), Some("hi"));
        let long = format!(
            "{}\nNow: summarise the bug above",
            "context line\n".repeat(200)
        );
        let t = naming_text(&msgs(&[&long])).unwrap();
        assert!(t.starts_with("context line"));
        assert!(
            t.ends_with("Now: summarise the bug above"),
            "the tail is kept"
        );
        assert!(t.chars().count() <= MAX_PROMPT_CHARS);
    }

    #[test]
    fn heuristic_uses_first_line_and_few_words() {
        assert_eq!(
            heuristic_title("\n  can you write me a tool that converts csv\nsecond").as_deref(),
            Some("can you write me a tool…")
        );
        assert_eq!(heuristic_title("hi").as_deref(), Some("hi"));
        assert_eq!(heuristic_title("   \n"), None);
    }

    #[test]
    fn specs_resolve_by_id() {
        assert_eq!(spec("Qwen2.5-0.5B").unwrap().arch, Arch::Qwen2);
        assert_eq!(spec("lfm2.5-350m").unwrap().arch, Arch::Lfm2);
        assert!(spec("nope").is_none());
    }

    #[tokio::test]
    async fn a_stalled_body_times_out_and_the_next_fetch_can_install() {
        use futures_util::{stream, StreamExt};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let weights = b"verified weights";
        let calls = Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new().route(
            "/w",
            axum::routing::get({
                let calls = calls.clone();
                move || {
                    let first = calls.fetch_add(1, Ordering::Relaxed) == 0;
                    async move {
                        if first {
                            let chunk = Ok::<_, std::io::Error>(weights[..3].to_vec());
                            axum::body::Body::from_stream(
                                stream::once(async { chunk }).chain(stream::pending()),
                            )
                        } else {
                            axum::body::Body::from(weights.as_slice())
                        }
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/w", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = std::env::temp_dir().join(format!("fl-namer-stall-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("test.gguf");
        let checksum = format!("{:x}", Sha256::digest(weights));
        let http = download_client(Duration::from_millis(200), Duration::from_secs(5)).unwrap();
        let error = fetch_verified(&http, &url, &checksum, None, &dest)
            .await
            .unwrap_err();
        assert!(
            error
                .downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_timeout),
            "{error:#}"
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        fetch_verified(&http, &url, &checksum, None, &dest)
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(std::fs::read(&dest).unwrap(), weights);
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_truncated_model_counts_as_missing_and_is_fetched_again() {
        let weights: &'static [u8] = b"full weights";
        let app = axum::Router::new()
            .route("/w", axum::routing::get(move || async move { weights }))
            .route("/t", axum::routing::get(|| async { "{}" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
        let spec = ModelSpec {
            id: "test-model",
            gguf_url: leak(format!("{base}/w")),
            gguf_sha256: leak(format!("{:x}", Sha256::digest(weights))),
            gguf_bytes: weights.len() as u64,
            tokenizer_url: leak(format!("{base}/t")),
            tokenizer_sha256: leak(format!("{:x}", Sha256::digest(b"{}"))),
            ..QWEN2_5_0_5B
        };
        let dir = std::env::temp_dir().join(format!("fl-namer-{}", uuid::Uuid::new_v4()));
        let paths = Paths {
            data_dir: dir.join("d"),
            config_dir: dir.join("c"),
            profile: "t".into(),
        };
        std::fs::create_dir_all(models_dir(&paths)).unwrap();
        std::fs::write(spec.gguf_path(&paths), b"full").unwrap();
        std::fs::write(spec.tokenizer_path(&paths), b"{}").unwrap();
        let staging_name = |filename: &str| {
            models_dir(&paths).join(format!("{filename}.download-{}.part", uuid::Uuid::new_v4()))
        };
        let abandoned = staging_name(
            spec.gguf_path(&paths)
                .file_name()
                .unwrap()
                .to_str()
                .unwrap(),
        );
        let unrelated = staging_name("another-model.gguf");
        let legacy = spec.gguf_path(&paths).with_extension("part");
        for path in [&abandoned, &unrelated, &legacy] {
            std::fs::write(path, "synthetic partial").unwrap();
        }
        assert!(!spec.installed(&paths), "a short file is not installed");
        let mut bad_spec = spec;
        bad_spec.gguf_sha256 = "invalid-fixture-checksum";
        assert!(download(&paths, &bad_spec)
            .await
            .unwrap_err()
            .to_string()
            .contains("checksum mismatch"));
        assert_eq!(std::fs::read(spec.gguf_path(&paths)).unwrap(), b"full");
        let staged = std::fs::read_dir(models_dir(&paths))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "part")
            })
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(staged, std::collections::HashSet::from([unrelated, legacy]));
        download(&paths, &spec).await.unwrap();
        assert!(spec.installed(&paths));
        assert_eq!(std::fs::read(spec.gguf_path(&paths)).unwrap(), weights);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn overlapping_model_downloads_share_one_verified_installation() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::Duration;
        use tokio::sync::Notify;

        let weights = b"verified weights";
        let requested = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let tokenizer_count = Arc::new(AtomicUsize::new(0));
        let weights_count = Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new()
            .route(
                "/t",
                axum::routing::get({
                    let (requested, release, count) =
                        (requested.clone(), release.clone(), tokenizer_count.clone());
                    move || {
                        let (requested, release, count) =
                            (requested.clone(), release.clone(), count.clone());
                        async move {
                            if count.fetch_add(1, Ordering::Relaxed) == 0 {
                                requested.notify_one();
                                release.notified().await;
                            }
                            "{}"
                        }
                    }
                }),
            )
            .route(
                "/w",
                axum::routing::get({
                    let count = weights_count.clone();
                    move || {
                        count.fetch_add(1, Ordering::Relaxed);
                        async move { weights.as_slice() }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let spec = ModelSpec {
            id: "test-model",
            gguf_url: Box::leak(format!("{base}/w").into_boxed_str()),
            gguf_sha256: Box::leak(format!("{:x}", Sha256::digest(weights)).into_boxed_str()),
            gguf_bytes: weights.len() as u64,
            tokenizer_url: Box::leak(format!("{base}/t").into_boxed_str()),
            tokenizer_sha256: Box::leak(format!("{:x}", Sha256::digest(b"{}")).into_boxed_str()),
            ..QWEN2_5_0_5B
        };
        let root = std::env::temp_dir().join(format!("fl-namer-race-{}", uuid::Uuid::new_v4()));
        let paths = Paths::from_dirs(root.join("d"), root.join("c")).unwrap();
        let first = tokio::spawn({
            let paths = paths.clone();
            async move { download(&paths, &spec).await }
        });
        tokio::time::timeout(Duration::from_secs(5), requested.notified())
            .await
            .unwrap();
        let mut second = Box::pin(download(&paths, &spec));
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut second)
                .await
                .is_err(),
            "the second caller waits for the first install"
        );
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), async {
            first.await.unwrap().unwrap();
            second.await.unwrap();
        })
        .await
        .unwrap();
        assert_eq!(tokenizer_count.load(Ordering::Relaxed), 1);
        assert_eq!(weights_count.load(Ordering::Relaxed), 1);
        assert_eq!(std::fs::read(spec.gguf_path(&paths)).unwrap(), weights);
        assert_eq!(std::fs::read(spec.tokenizer_path(&paths)).unwrap(), b"{}");
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
}
