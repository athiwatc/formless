//! Session-scoped attachment staging. Never replays mutations after reconnect.
use super::{Engine, Pending, Update};
use base64::Engine as _;
use formless_protocol::{AttachmentLimits, Request};
use serde_json::Value;
use std::collections::VecDeque;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

const MAX_IMAGE_DIMENSION: u32 = 16_384;
const MAX_DECODE_BYTES: u64 = 512 * 1024 * 1024;

pub fn clipboard_image_name(number: u64, mime: &str) -> String {
    let extension = match mime {
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "png",
    };
    format!("pasted-image-{number}.{extension}")
}

struct ClipboardPng {
    cursor: Cursor<Vec<u8>>,
    max_bytes: u64,
    exceeded: bool,
}

impl ClipboardPng {
    fn new(max_bytes: u64) -> Self {
        Self {
            cursor: Cursor::new(Vec::new()),
            max_bytes,
            exceeded: false,
        }
    }
}

impl Write for ClipboardPng {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.cursor.position().saturating_add(bytes.len() as u64) > self.max_bytes {
            self.exceeded = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "clipboard PNG exceeds its advertised attachment budget",
            ));
        }
        self.cursor.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.cursor.flush()
    }
}

impl Seek for ClipboardPng {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        self.cursor.seek(position)
    }
}

pub fn clipboard_bytes(
    bytes: &[u8],
    mime: &str,
    limits: AttachmentLimits,
    current_count: usize,
    current_bytes: u64,
) -> Result<(Vec<u8>, String), String> {
    if limits.exceeds_budget(current_count, current_bytes, 1, 0) {
        return Err(limits.budget_error());
    }
    if bytes.len() as u64 > limits.max_file_bytes {
        return Err(format!(
            "Cannot attach clipboard image: file is larger than {}",
            size_limit(limits.max_file_bytes)
        ));
    }
    if matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    ) {
        if limits.exceeds_budget(current_count, current_bytes, 1, bytes.len() as u64) {
            return Err(limits.budget_error());
        }
        return Ok((bytes.to_vec(), mime.into()));
    }
    let remaining = limits.max_total_bytes.saturating_sub(current_bytes);
    let max_output_bytes = limits.max_file_bytes.min(remaining);
    let output_error = if remaining <= limits.max_file_bytes {
        limits.budget_error()
    } else {
        format!(
            "Cannot attach clipboard image: file is larger than {}",
            size_limit(limits.max_file_bytes)
        )
    };
    let format = image::guess_format(bytes)
        .map_err(|error| format!("Could not convert clipboard image to PNG: {error}"))?;
    let convert = || -> Result<Vec<u8>, String> {
        let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
        limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
        limits.max_alloc = Some(MAX_DECODE_BYTES);
        reader.limits(limits);
        let decoded = reader
            .decode()
            .map_err(|error| format!("Could not convert clipboard image to PNG: {error}"))?;
        let mut output = ClipboardPng::new(max_output_bytes);
        let encoded = decoded.write_to(&mut output, image::ImageFormat::Png);
        if output.exceeded {
            return Err(output_error.clone());
        }
        encoded.map_err(|error| format!("Could not convert clipboard image to PNG: {error}"))?;
        Ok(output.cursor.into_inner())
    };
    convert().map(|bytes| (bytes, "image/png".into()))
}

#[derive(Debug)]
pub enum Intake {
    Paths(Vec<PathBuf>),
    Bytes {
        name: String,
        bytes: Vec<u8>,
        mime: String,
    },
    ClipboardImage {
        number: u64,
        bytes: Vec<u8>,
        mime: String,
    },
    Detach {
        id: String,
    },
    Refresh,
}

#[derive(Debug)]
pub struct Operation {
    pub id: uuid::Uuid,
    pub session_id: String,
    pub intake: Intake,
}

impl Operation {
    /// `mime` is the clipboard image format's MIME type, not a filename guess.
    pub fn clipboard_image(session_id: String, number: u64, bytes: Vec<u8>, mime: String) -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            session_id,
            intake: Intake::ClipboardImage {
                number,
                bytes,
                mime,
            },
        }
    }
}

#[derive(Debug)]
pub struct Outcome {
    pub client: uuid::Uuid,
    pub connection: u64,
    pub operation: uuid::Uuid,
    pub session_id: String,
    pub errors: Vec<String>,
    pub pending: Result<crate::pending_files::Report, String>,
}

#[derive(Debug)]
struct File {
    name: String,
    bytes: Vec<u8>,
    mime: Option<String>,
}

fn size_limit(max_bytes: u64) -> String {
    usize::try_from(max_bytes)
        .map(crate::memory::format_bytes)
        .unwrap_or_else(|_| format!("{max_bytes} bytes"))
}

fn read_path(
    path: &std::path::Path,
    limits: AttachmentLimits,
    current_count: usize,
    current_bytes: u64,
) -> Result<File, String> {
    if limits.exceeds_budget(current_count, current_bytes, 1, 0) {
        return Err(limits.budget_error());
    }
    let metadata =
        std::fs::metadata(path).map_err(|e| format!("Cannot inspect {}: {e}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!(
            "Cannot attach {}: select a regular file, not a directory",
            path.display()
        ));
    }
    let max_file_bytes = limits.max_file_bytes;
    if metadata.len() > max_file_bytes {
        return Err(format!(
            "Cannot attach {}: file is larger than {}",
            path.display(),
            size_limit(max_file_bytes)
        ));
    }
    if limits.exceeds_budget(current_count, current_bytes, 1, metadata.len()) {
        return Err(limits.budget_error());
    }
    let file =
        std::fs::File::open(path).map_err(|e| format!("Cannot attach {}: {e}", path.display()))?;
    let metadata = file
        .metadata()
        .map_err(|e| format!("Cannot inspect {}: {e}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!(
            "Cannot attach {}: select a regular file, not a directory",
            path.display()
        ));
    }
    if metadata.len() > max_file_bytes {
        return Err(format!(
            "Cannot attach {}: file is larger than {}",
            path.display(),
            size_limit(max_file_bytes)
        ));
    }
    if limits.exceeds_budget(current_count, current_bytes, 1, metadata.len()) {
        return Err(limits.budget_error());
    }
    let mut bytes = Vec::new();
    let remaining = limits.max_total_bytes.saturating_sub(current_bytes);
    let read_limit = max_file_bytes.min(remaining);
    file.take(read_limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    if bytes.len() as u64 > max_file_bytes {
        return Err(format!(
            "Cannot attach {}: file grew beyond {}",
            path.display(),
            size_limit(max_file_bytes)
        ));
    }
    if limits.exceeds_budget(current_count, current_bytes, 1, bytes.len() as u64) {
        return Err(limits.budget_error());
    }
    Ok(File {
        name: path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        bytes,
        mime: None,
    })
}

#[derive(Debug)]
enum Source {
    Path(PathBuf),
    Bytes(File),
}
#[derive(Debug)]
struct ClipboardInput {
    number: u64,
    bytes: Vec<u8>,
    mime: String,
}
#[derive(Debug)]
enum Phase {
    Preflight,
    Begin,
    Chunk,
    Finish,
    Abort,
    Detach,
    Refresh,
}
#[derive(Debug)]
pub(super) struct Work {
    outcome: Outcome,
    sources: VecDeque<Source>,
    clipboard: Option<ClipboardInput>,
    file: Option<File>,
    phase: Phase,
    limits: Option<AttachmentLimits>,
    current_count: usize,
    current_bytes: u64,
    upload: String,
    chunk: usize,
    offset: usize,
    index: u64,
}

pub(super) struct ClipboardJob {
    work: Box<Work>,
    number: u64,
    bytes: Vec<u8>,
    mime: String,
    limits: AttachmentLimits,
    current_count: usize,
    current_bytes: u64,
}

pub(super) struct ConvertedClipboard {
    work: Box<Work>,
    file: Result<File, String>,
}

impl ClipboardJob {
    pub(super) fn convert(self) -> ConvertedClipboard {
        self.convert_with(clipboard_bytes)
    }

    fn convert_with(
        self,
        convert: impl FnOnce(
            &[u8],
            &str,
            AttachmentLimits,
            usize,
            u64,
        ) -> Result<(Vec<u8>, String), String>,
    ) -> ConvertedClipboard {
        let file = convert(
            &self.bytes,
            &self.mime,
            self.limits,
            self.current_count,
            self.current_bytes,
        )
        .map(|(bytes, mime)| File {
            name: clipboard_image_name(self.number, &mime),
            bytes,
            mime: Some(mime),
        });
        ConvertedClipboard {
            work: self.work,
            file,
        }
    }
}

impl Engine {
    pub(super) fn stage_attachments(&mut self, operation: Operation) {
        let mut work = Box::new(Work {
            outcome: Outcome {
                client: self.instance,
                connection: self.connection,
                operation: operation.id,
                session_id: operation.session_id,
                errors: Vec::new(),
                pending: Err("Pending attachments were not refreshed".into()),
            },
            sources: VecDeque::new(),
            clipboard: None,
            file: None,
            phase: Phase::Refresh,
            limits: None,
            current_count: 0,
            current_bytes: 0,
            upload: String::new(),
            chunk: 0,
            offset: 0,
            index: 0,
        });
        if matches!(operation.intake, Intake::Refresh) && !self.reviewed_send_available {
            work.outcome.pending = Err(
                "Pending-file inventory unavailable. Update the daemon or use Formless TUI.".into(),
            );
            self.updates.push(Update::AttachmentStaged(work.outcome));
            return;
        }
        if !self.ready {
            work.outcome
                .errors
                .push("Not connected; no attachment was staged".into());
            self.updates.push(Update::AttachmentStaged(work.outcome));
            return;
        }
        match operation.intake {
            Intake::Paths(paths) => work.sources.extend(paths.into_iter().map(Source::Path)),
            Intake::Bytes { name, bytes, mime } => work.sources.push_back(Source::Bytes(File {
                name,
                bytes,
                mime: Some(mime),
            })),
            Intake::ClipboardImage {
                number,
                bytes,
                mime,
            } => {
                work.clipboard = Some(ClipboardInput {
                    number,
                    bytes,
                    mime,
                });
            }
            Intake::Detach { id } => {
                work.phase = Phase::Detach;
                self.request(
                    Request::DetachFile {
                        session_id: work.outcome.session_id.clone(),
                        id,
                    },
                    Pending::Attachment(work),
                );
                return;
            }
            Intake::Refresh => {}
        }
        self.preflight_attachments(work);
    }

    pub(super) fn complete_clipboard_conversion(&mut self, converted: ConvertedClipboard) {
        let mut work = converted.work;
        if !self.ready
            || work.outcome.client != self.instance
            || work.outcome.connection != self.connection
        {
            return;
        }
        match converted.file {
            Ok(file) => work.sources.push_back(Source::Bytes(file)),
            Err(error) => work.outcome.errors.push(error),
        }
        self.next_attachment(work);
    }

    fn preflight_attachments(&mut self, mut work: Box<Work>) {
        if work.sources.is_empty() && work.clipboard.is_none() {
            self.next_attachment(work);
            return;
        }
        work.phase = Phase::Preflight;
        self.request(
            Request::ListPendingAttachments {
                session_id: work.outcome.session_id.clone(),
            },
            Pending::Attachment(work),
        );
    }

    fn next_attachment(&mut self, mut work: Box<Work>) {
        work.file = None;
        work.upload.clear();
        while let Some(source) = work.sources.pop_front() {
            let file = match source {
                Source::Path(path) => work
                    .limits
                    .map(|limits| {
                        read_path(
                            &path,
                            limits,
                            work.current_count,
                            work.current_bytes,
                        )
                    })
                    .unwrap_or_else(|| {
                        Err("Attachment budget is unavailable; update the daemon or use Formless TUI.".into())
                    }),
                Source::Bytes(file) => match work.limits {
                    Some(limits)
                        if !limits.exceeds_budget(
                            work.current_count,
                            work.current_bytes,
                            1,
                            file.bytes.len() as u64,
                        ) && file.bytes.len() as u64 <= limits.max_file_bytes =>
                    {
                        Ok(file)
                    }
                    Some(limits)
                        if limits.exceeds_budget(
                            work.current_count,
                            work.current_bytes,
                            1,
                            file.bytes.len() as u64,
                        ) =>
                    {
                        Err(limits.budget_error())
                    }
                    Some(limits) => Err(format!(
                        "{} is larger than {}",
                        file.name,
                        size_limit(limits.max_file_bytes)
                    )),
                    None => Err(
                        "Attachment budget is unavailable; update the daemon or use Formless TUI."
                            .into(),
                    ),
                },
            };
            match file {
                Ok(file) => {
                    let request = Request::AttachBegin {
                        session_id: work.outcome.session_id.clone(),
                        name: file.name.clone(),
                        bytes: file.bytes.len() as u64,
                        mime: file.mime.clone(),
                    };
                    work.file = Some(file);
                    work.phase = Phase::Begin;
                    work.offset = 0;
                    work.index = 0;
                    self.request(request, Pending::Attachment(work));
                    return;
                }
                Err(error) => work.outcome.errors.push(error),
            }
        }
        work.phase = Phase::Refresh;
        self.request(
            Request::ListPendingAttachments {
                session_id: work.outcome.session_id.clone(),
            },
            Pending::Attachment(work),
        );
    }

    fn attachment_piece(&mut self, mut work: Box<Work>) {
        let file = work.file.as_ref().expect("active attachment");
        let request = if work.offset == file.bytes.len() {
            work.phase = Phase::Finish;
            Request::AttachFinish {
                upload_id: work.upload.clone(),
            }
        } else {
            let end = work.offset.saturating_add(work.chunk).min(file.bytes.len());
            let data_b64 =
                base64::engine::general_purpose::STANDARD.encode(&file.bytes[work.offset..end]);
            work.offset = end;
            work.phase = Phase::Chunk;
            Request::AttachChunk {
                upload_id: work.upload.clone(),
                index: work.index,
                data_b64,
            }
        };
        self.request(request, Pending::Attachment(work));
    }

    pub(super) fn attachment_reply(&mut self, mut work: Box<Work>, result: Result<Value, String>) {
        if matches!(work.phase, Phase::Preflight) {
            let preflight = result.and_then(|value| {
                let limits = serde_json::from_value::<AttachmentLimits>(
                    value["attachment_limits"].clone(),
                )
                .map_err(|_| {
                    "Attachment budget is unavailable; update the daemon or use Formless TUI."
                        .to_string()
                })?;
                let report = crate::pending_files::Report::decode(&work.outcome.session_id, value)?;
                let current_bytes = report
                    .rows
                    .iter()
                    .try_fold(0u64, |total, row| total.checked_add(row.bytes))
                    .ok_or_else(|| limits.budget_error())?;
                if limits.exceeds_budget(report.rows.len(), current_bytes, 0, 0) {
                    return Err(limits.budget_error());
                }
                Ok((limits, report, current_bytes))
            });
            match preflight {
                Ok((limits, report, current_bytes)) => {
                    work.limits = Some(limits);
                    work.current_count = report.rows.len();
                    work.current_bytes = current_bytes;
                    work.outcome.pending = Ok(report);
                    if let Some(clipboard) = work.clipboard.take() {
                        if limits.exceeds_budget(work.current_count, current_bytes, 1, 0) {
                            work.outcome.errors.push(limits.budget_error());
                            self.next_attachment(work);
                            return;
                        }
                        if clipboard.bytes.len() as u64 > limits.max_file_bytes {
                            work.outcome.errors.push(format!(
                                "Cannot attach clipboard image: file is larger than {}",
                                size_limit(limits.max_file_bytes)
                            ));
                            self.next_attachment(work);
                            return;
                        }
                        let current_count = work.current_count;
                        self.attachment_conversions.push_back(ClipboardJob {
                            work,
                            number: clipboard.number,
                            bytes: clipboard.bytes,
                            mime: clipboard.mime,
                            limits,
                            current_count,
                            current_bytes,
                        });
                        return;
                    }
                }
                Err(error) => {
                    work.outcome.errors.push(error);
                    work.sources.clear();
                    work.clipboard = None;
                }
            }
            self.next_attachment(work);
            return;
        }
        if matches!(work.phase, Phase::Refresh) {
            work.outcome.pending = result
                .and_then(|v| crate::pending_files::Report::decode(&work.outcome.session_id, v));
            self.updates.push(Update::AttachmentStaged(work.outcome));
            return;
        }
        if matches!(work.phase, Phase::Abort) {
            if let Err(error) = result {
                work.outcome
                    .errors
                    .push(format!("Upload cleanup failed: {error}"));
            }
            self.next_attachment(work);
            return;
        }
        let checked = result.and_then(|value| {
            match work.phase {
                Phase::Begin => {
                    work.upload = value["upload_id"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .ok_or("Invalid upload identity")?
                        .into();
                    work.chunk = value["chunk_bytes"]
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .filter(|n| *n > 0)
                        .ok_or("Invalid upload chunk size")?;
                    if value["max_bytes"]
                        .as_u64()
                        .is_none_or(|max| work.file.as_ref().unwrap().bytes.len() as u64 > max)
                    {
                        return Err("Attachment exceeds the daemon's advertised size limit".into());
                    }
                }
                Phase::Chunk if value["received"].as_u64() != Some(work.offset as u64) => {
                    return Err("Invalid upload acknowledgement".into())
                }
                Phase::Finish if value["id"].as_str().is_none_or(str::is_empty) => {
                    return Err(
                        "Invalid attachment acknowledgement; refresh pending files before retrying"
                            .into(),
                    )
                }
                Phase::Finish => {
                    if let Some(warning) = value["inline_warning"]
                        .as_str()
                        .filter(|warning| !warning.is_empty() && warning.len() <= 1024)
                    {
                        work.outcome.errors.push(warning.to_string());
                    }
                }
                Phase::Detach if value["removed"] != true => {
                    return Err("Attachment was not removed; refresh pending files".into())
                }
                _ => {}
            }
            Ok(())
        });
        if let Err(error) = checked {
            let name = work.file.as_ref().map_or("Attachment", |f| f.name.as_str());
            if error.starts_with("attachment budget exceeded: ") {
                work.outcome.errors.push(error);
            } else {
                work.outcome.errors.push(format!("{name}: {error}"));
            }
            if !work.upload.is_empty() {
                work.phase = Phase::Abort;
                self.request(
                    Request::AttachAbort {
                        upload_id: work.upload.clone(),
                    },
                    Pending::Attachment(work),
                );
            } else {
                self.next_attachment(work);
            }
            return;
        }
        match work.phase {
            Phase::Begin => self.attachment_piece(work),
            Phase::Chunk => {
                work.index += 1;
                self.attachment_piece(work);
            }
            Phase::Finish => {
                if let Some(file) = &work.file {
                    work.current_count = work.current_count.saturating_add(1);
                    work.current_bytes = work.current_bytes.saturating_add(file.bytes.len() as u64);
                }
                self.next_attachment(work);
            }
            Phase::Detach => self.next_attachment(work),
            Phase::Abort | Phase::Preflight | Phase::Refresh => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn daemon_replies_are_processed_while_clipboard_conversion_is_pending() {
        let mut e = engine(Intake::Refresh);
        let clipboard_operation = Operation::clipboard_image(
            "chosen".into(),
            1,
            solid_tiff(128, 128),
            "image/tiff".into(),
        );
        e.command(Command::StageAttachments(clipboard_operation));
        assert!(refreshed(&mut e).pending.unwrap().rows.is_empty());
        preflight(&mut e, default_limits(), Vec::new());
        let job = e
            .attachment_conversions
            .pop_front()
            .expect("conversion deferred by dispatcher");
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let worker = tokio::task::spawn_blocking(move || {
            job.convert_with(|bytes, mime, limits, count, total| {
                entered.send(()).unwrap();
                wait.recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
                clipboard_bytes(bytes, mime, limits, count, total)
            })
        });
        started.await.unwrap();
        assert!(!worker.is_finished());
        e.command(Command::StageAttachments(operation(Intake::Refresh)));
        assert!(refreshed(&mut e).pending.unwrap().rows.is_empty());
        assert!(e.outgoing.is_empty());
        assert!(!worker.is_finished());
        e.active = Some("another-session".into());
        release.send(()).unwrap();
        e.complete_clipboard_conversion(worker.await.unwrap());
        assert!(
            matches!(&e.outgoing.front().unwrap().request, Request::AttachBegin { session_id, name, mime: Some(mime), .. } if session_id == "chosen" && name == "pasted-image-1.png" && mime == "image/png")
        );
    }

    #[test]
    fn stale_clipboard_conversion_cannot_start_an_upload() {
        for stale_owner in 0..3 {
            let mut e = engine(Intake::Refresh);
            refreshed(&mut e);
            e.command(Command::StageAttachments(Operation::clipboard_image(
                "chosen".into(),
                1,
                vec![],
                "image/png".into(),
            )));
            preflight(&mut e, default_limits(), Vec::new());
            let converted = e.attachment_conversions.pop_front().unwrap().convert();
            match stale_owner {
                0 => e.connection += 1,
                1 => e.instance = uuid::Uuid::new_v4(),
                _ => e.ready = false,
            }
            e.complete_clipboard_conversion(converted);
            assert!(e.outgoing.is_empty());
            assert!(e.updates.is_empty());
        }
    }

    #[test]
    fn client_task_converts_clipboard_images_before_upload_and_reports_decode_errors() {
        let operation = Operation::clipboard_image(
            "chosen".into(),
            4,
            solid_tiff(128, 128),
            "image/tiff".into(),
        );
        let mut e = engine(operation.intake);
        preflight(&mut e, default_limits(), Vec::new());
        convert_clipboard(&mut e);
        assert!(
            matches!(reply(&mut e, Ok(json!({"upload_id":"upload", "chunk_bytes":1024, "max_bytes":default_limits().max_file_bytes}))), Request::AttachBegin { name, mime: Some(mime), .. } if name == "pasted-image-4.png" && mime == "image/png")
        );
        let Request::AttachChunk { data_b64, .. } = reply(&mut e, Err("chunk rejected")) else {
            panic!("encoded PNG chunk");
        };
        let png = base64::engine::general_purpose::STANDARD
            .decode(data_b64)
            .unwrap();
        assert_eq!(image::guess_format(&png).unwrap(), image::ImageFormat::Png);
        assert!(matches!(
            reply(&mut e, Ok(json!({"aborted":true}))),
            Request::AttachAbort { .. }
        ));
        assert!(refreshed(&mut e).errors[0].contains("chunk rejected"));
        let operation = Operation::clipboard_image(
            "chosen".into(),
            5,
            b"invalid TIFF".to_vec(),
            "image/tiff".into(),
        );
        let mut e = engine(operation.intake);
        preflight(&mut e, default_limits(), Vec::new());
        convert_clipboard(&mut e);
        assert!(refreshed(&mut e).errors[0].contains("convert clipboard image"));
    }

    #[test]
    fn clipboard_upload_names_match_the_final_mime() {
        for (mime, extension) in [
            ("image/png", "png"),
            ("image/jpeg", "jpg"),
            ("image/gif", "gif"),
            ("image/webp", "webp"),
            ("image/tiff", "png"),
        ] {
            assert_eq!(
                clipboard_image_name(3, mime),
                format!("pasted-image-3.{extension}")
            );
        }
    }

    fn solid_tiff(width: u32, height: u32) -> Vec<u8> {
        // One RGB strip using PackBits repeat runs, with an out-of-line BitsPerSample.
        let raw_bytes = width as u64 * height as u64 * 3;
        assert_eq!(raw_bytes % 128, 0);
        let packed_bytes = u32::try_from(raw_bytes / 128 * 2).unwrap();
        let tags = [
            (256_u16, 4_u16, 1_u32, width),
            (257, 4, 1, height),
            (258, 3, 3, 134),
            (259, 3, 1, 32773),
            (262, 3, 1, 2),
            (273, 4, 1, 140),
            (277, 3, 1, 3),
            (278, 4, 1, height),
            (279, 4, 1, packed_bytes),
            (284, 3, 1, 1),
        ];
        let mut tiff = b"II\x2a\0\x08\0\0\0".to_vec();
        tiff.extend_from_slice(&(tags.len() as u16).to_le_bytes());
        for (tag, kind, count, value) in tags {
            tiff.extend_from_slice(&tag.to_le_bytes());
            tiff.extend_from_slice(&kind.to_le_bytes());
            tiff.extend_from_slice(&count.to_le_bytes());
            tiff.extend_from_slice(&value.to_le_bytes());
        }
        tiff.extend_from_slice(&[0, 0, 0, 0, 8, 0, 8, 0, 8, 0]);
        for _ in 0..raw_bytes / 128 {
            tiff.extend_from_slice(&[129, 0]);
        }
        tiff
    }

    #[test]
    fn compressed_4k_tiff_uses_separate_decode_and_upload_limits() {
        let tiff = solid_tiff(4096, 4096);
        let limits = limits(10, 4 * 1024 * 1024, 1024 * 1024, 64 * 1024);
        assert!(tiff.len() as u64 <= limits.max_file_bytes);
        let dimensions = image::ImageReader::new(Cursor::new(&tiff))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert!(u64::from(dimensions.0) * u64::from(dimensions.1) * 3 > limits.max_file_bytes);
        let (png, mime) = clipboard_bytes(&tiff, "image/tiff", limits, 0, 0).unwrap();
        assert_eq!(mime, "image/png");
        assert!(png.len() as u64 <= limits.max_file_bytes);
        assert_eq!(
            image::ImageReader::new(Cursor::new(&png))
                .with_guessed_format()
                .unwrap()
                .into_dimensions()
                .unwrap(),
            (4096, 4096)
        );
        assert!(clipboard_bytes(
            &solid_tiff(MAX_IMAGE_DIMENSION + 128, 1),
            "image/tiff",
            limits,
            0,
            0
        )
        .is_err());
    }

    #[test]
    fn clipboard_output_respects_advertised_file_and_total_limits() {
        let source = solid_tiff(128, 128);
        let generous = limits(2, 1024 * 1024, 1024 * 1024, 1);
        let (png, _) = clipboard_bytes(&source, "image/tiff", generous, 0, 0).unwrap();
        let exact_total = limits(2, png.len() as u64, source.len() as u64, 1);
        assert!(clipboard_bytes(&source, "image/tiff", exact_total, 0, 0).is_ok());
        let too_small_total = limits(2, png.len() as u64 - 1, source.len() as u64, 1);
        assert_eq!(
            clipboard_bytes(&source, "image/tiff", too_small_total, 0, 0).unwrap_err(),
            too_small_total.budget_error()
        );

        let file_limit = limits(2, 16, 8, 1);
        assert!(clipboard_bytes(&[0; 9], "image/png", file_limit, 0, 0)
            .unwrap_err()
            .contains("8 bytes"));
        let mut output = ClipboardPng::new(8);
        output.seek(SeekFrom::Start(8)).unwrap();
        assert!(output.write_all(&[0]).is_err());
        assert!(output.exceeded);
        assert!(output.cursor.get_ref().is_empty());
    }

    #[test]
    fn clipboard_ico_aliases_are_detected_from_bytes_and_converted_to_png() {
        let original = image::DynamicImage::new_rgba8(2, 2);
        let mut encoded = Cursor::new(Vec::new());
        original
            .write_to(&mut encoded, image::ImageFormat::Ico)
            .unwrap();
        for mime in ["image/ico", "image/x-icon", "image/vnd.microsoft.icon"] {
            let (png, mime) =
                clipboard_bytes(encoded.get_ref(), mime, default_limits(), 0, 0).unwrap();
            assert_eq!(mime, "image/png");
            assert_eq!(image::guess_format(&png).unwrap(), image::ImageFormat::Png);
            assert_eq!(
                image::load_from_memory(&png).unwrap().to_rgba8(),
                original.to_rgba8()
            );
        }
    }

    #[test]
    fn vision_clipboard_formats_preserve_every_encoded_byte() {
        let frames = b"encoded animation frames and metadata must not be decoded or flattened";
        for mime in ["image/gif", "image/webp"] {
            assert_eq!(
                clipboard_bytes(frames, mime, default_limits(), 0, 0).unwrap(),
                (frames.to_vec(), mime.into())
            );
        }
    }

    #[test]
    fn clipboard_rasters_convert_to_png_and_invalid_images_report_errors() {
        let original = image::DynamicImage::new_rgb8(2, 2);
        for (format, mime) in [
            (image::ImageFormat::Tiff, "image/tiff"),
            (image::ImageFormat::Bmp, "image/bmp"),
        ] {
            let mut encoded = Cursor::new(Vec::new());
            original.write_to(&mut encoded, format).unwrap();
            let (png, mime) =
                clipboard_bytes(encoded.get_ref(), mime, default_limits(), 0, 0).unwrap();
            assert_eq!(mime, "image/png");
            assert!(png.starts_with(b"\x89PNG"));
            assert_eq!(
                image::load_from_memory(&png).unwrap().to_rgb8(),
                original.to_rgb8()
            );
        }
        for mime in ["image/png", "image/jpeg"] {
            assert_eq!(
                clipboard_bytes(b"encoded", mime, default_limits(), 0, 0).unwrap(),
                (b"encoded".to_vec(), mime.into())
            );
        }
        assert!(
            clipboard_bytes(b"broken", "image/tiff", default_limits(), 0, 0)
                .unwrap_err()
                .contains("convert clipboard image")
        );
        assert!(clipboard_bytes(b"", "image/svg+xml", default_limits(), 0, 0).is_err());
    }
    use crate::client::{Command, ServerMessage};
    use serde_json::json;

    fn operation(intake: Intake) -> Operation {
        Operation {
            id: uuid::Uuid::new_v4(),
            session_id: "chosen".into(),
            intake,
        }
    }
    fn engine(intake: Intake) -> Engine {
        let mut engine = Engine {
            ready: true,
            reviewed_send_available: true,
            ..Engine::default()
        };
        engine.command(Command::StageAttachments(operation(intake)));
        while let Some(job) = engine.attachment_conversions.pop_front() {
            engine.complete_clipboard_conversion(job.convert());
        }
        engine
    }
    fn reply(engine: &mut Engine, value: Result<Value, &str>) -> Request {
        let envelope = engine.outgoing.pop_front().unwrap();
        let response = match value {
            Ok(value) => ServerMessage::ok(envelope.id, value),
            Err(error) => ServerMessage::err(envelope.id, error.into()),
        };
        engine.receive(response).unwrap();
        envelope.request
    }
    fn begin() -> Value {
        json!({"upload_id":"upload", "chunk_bytes":3, "max_bytes":default_limits().max_file_bytes})
    }
    fn begin_with_limit(max_file_bytes: u64) -> Value {
        json!({"upload_id":"upload", "chunk_bytes":128, "max_bytes":max_file_bytes})
    }
    fn limits(
        max_count: usize,
        max_total_bytes: u64,
        max_file_bytes: u64,
        inline_image_bytes: u64,
    ) -> AttachmentLimits {
        AttachmentLimits {
            max_count,
            max_total_bytes,
            max_file_bytes,
            inline_image_bytes,
        }
    }
    fn default_limits() -> AttachmentLimits {
        limits(10, 4 * 1024 * 1024, 1024 * 1024, 64 * 1024)
    }
    fn inventory(limits: AttachmentLimits, attachments: Vec<Value>) -> Value {
        json!({"session_id":"chosen", "attachments":attachments, "attachment_limits":limits})
    }
    fn stored(name: &str, bytes: u64) -> Value {
        json!({"id":format!("pending-{name}"), "name":name, "mime":"text/plain", "path":format!("/pending/{name}"), "bytes":bytes})
    }
    fn preflight(engine: &mut Engine, limits: AttachmentLimits, attachments: Vec<Value>) {
        assert!(matches!(
            reply(engine, Ok(inventory(limits, attachments))),
            Request::ListPendingAttachments { session_id } if session_id == "chosen"
        ));
    }
    fn convert_clipboard(engine: &mut Engine) {
        while let Some(job) = engine.attachment_conversions.pop_front() {
            engine.complete_clipboard_conversion(job.convert());
        }
    }
    fn bytes(data: &[u8]) -> Intake {
        Intake::Bytes {
            name: "file.txt".into(),
            bytes: data.to_vec(),
            mime: "text/plain".into(),
        }
    }
    fn refreshed(engine: &mut Engine) -> Outcome {
        refreshed_with(engine, default_limits(), Vec::new())
    }
    fn refreshed_with(
        engine: &mut Engine,
        limits: AttachmentLimits,
        attachments: Vec<Value>,
    ) -> Outcome {
        assert!(matches!(
            reply(engine, Ok(inventory(limits, attachments))),
            Request::ListPendingAttachments { session_id } if session_id == "chosen"
        ));
        match engine.updates.pop().unwrap() {
            Update::AttachmentStaged(outcome) => outcome,
            _ => panic!("attachment result"),
        }
    }

    #[test]
    fn chunk_splitting_uses_advertised_size_and_keeps_session_after_switch() {
        let mut e = engine(bytes(b"abcdefg"));
        preflight(&mut e, default_limits(), Vec::new());
        assert!(
            matches!(reply(&mut e, Ok(begin())), Request::AttachBegin { bytes:7, session_id, .. } if session_id=="chosen")
        );
        e.active = Some("other".into());
        for (index, (data, received)) in [
            (b"abc".as_slice(), 3),
            (b"def".as_slice(), 6),
            (b"g".as_slice(), 7),
        ]
        .into_iter()
        .enumerate()
        {
            let req = reply(&mut e, Ok(json!({"received":received})));
            assert!(
                matches!(req, Request::AttachChunk{index:found,data_b64,..} if found==index as u64 && base64::engine::general_purpose::STANDARD.decode(&data_b64).unwrap()==data)
            );
        }
        assert!(matches!(
            reply(&mut e, Ok(json!({"id":"artifact"}))),
            Request::AttachFinish { .. }
        ));
        let outcome = refreshed(&mut e);
        assert_eq!(outcome.session_id, "chosen");
        assert!(outcome.errors.is_empty());
        assert!(outcome.pending.unwrap().rows.is_empty());
    }

    #[test]
    fn empty_file_finishes_without_chunks_and_empty_batch_refreshes() {
        let mut e = engine(bytes(b""));
        preflight(&mut e, default_limits(), Vec::new());
        reply(&mut e, Ok(begin()));
        assert!(matches!(
            reply(&mut e, Ok(json!({"id":"empty"}))),
            Request::AttachFinish { .. }
        ));
        assert!(refreshed(&mut e).errors.is_empty());
        assert!(refreshed(&mut engine(Intake::Paths(vec![])))
            .pending
            .is_ok());
    }

    #[test]
    fn upload_errors_abort_before_continuing_and_refresh() {
        for phase in ["begin", "chunk", "finish", "bad chunk", "bad received"] {
            let mut e = engine(bytes(b"abc"));
            preflight(&mut e, default_limits(), Vec::new());
            if phase == "begin" {
                reply(&mut e, Err("begin rejected"));
            } else if phase == "bad chunk" {
                reply(
                    &mut e,
                    Ok(
                        json!({"upload_id":"upload","chunk_bytes":0,"max_bytes":default_limits().max_file_bytes}),
                    ),
                );
            } else {
                reply(&mut e, Ok(begin()));
                if phase == "finish" {
                    reply(&mut e, Ok(json!({"received":3})));
                    reply(&mut e, Err("finish rejected"));
                } else if phase == "bad received" {
                    reply(&mut e, Ok(json!({"received":2})));
                } else {
                    reply(&mut e, Err("chunk rejected"));
                }
            }
            if phase != "begin" {
                assert!(
                    matches!(reply(&mut e, Ok(json!({"aborted":true}))), Request::AttachAbort{upload_id} if upload_id=="upload")
                );
            }
            assert_eq!(refreshed(&mut e).errors.len(), 1, "{phase}");
        }
    }

    #[test]
    fn paths_reject_directories_and_oversize_before_reading_and_continue() {
        let root = std::env::temp_dir().join(format!("desktop-attach-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let limits = limits(2, 6, 4, 1);
        let large = root.join("large");
        std::fs::write(&large, b"12345").unwrap();
        let good = root.join("good");
        std::fs::write(&good, b"ok").unwrap();
        assert!(read_path(&root, limits, 0, 0)
            .err()
            .unwrap()
            .contains("directory"));
        assert!(read_path(&large, limits, 0, 0)
            .err()
            .unwrap()
            .contains("4 bytes"));
        let mut e = engine(Intake::Paths(vec![
            root.clone(),
            large,
            root.join("missing"),
            good,
        ]));
        preflight(&mut e, limits, Vec::new());
        reply(&mut e, Ok(begin_with_limit(limits.max_file_bytes)));
        reply(&mut e, Ok(json!({"received":2})));
        reply(&mut e, Ok(json!({"id":"good"})));
        assert_eq!(
            refreshed_with(&mut e, limits, vec![stored("good", 2)])
                .errors
                .len(),
            3
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn path_intake_rejects_count_and_total_overages_before_reading() {
        let root = std::env::temp_dir().join(format!("desktop-budget-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let limits = limits(2, 6, 4, 1);
        let missing = root.join("missing");
        let mut count_limited = engine(Intake::Paths(vec![missing]));
        preflight(
            &mut count_limited,
            limits,
            vec![stored("one", 1), stored("two", 1)],
        );
        let count_error = refreshed(&mut count_limited).errors;
        assert_eq!(count_error, vec![limits.budget_error()]);

        let too_large = root.join("too-large-for-budget");
        std::fs::write(&too_large, b"123").unwrap();
        let mut total_limited = engine(Intake::Paths(vec![too_large]));
        preflight(&mut total_limited, limits, vec![stored("existing", 4)]);
        let total_error = refreshed(&mut total_limited).errors;
        assert_eq!(total_error, vec![limits.budget_error()]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn advertised_exact_boundary_upload_surfaces_inline_reference_warning() {
        let png = base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
            .unwrap();
        let limits = limits(2, 100 + png.len() as u64, png.len() as u64, 1);
        let root = std::env::temp_dir().join(format!("desktop-image-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("image.png");
        std::fs::write(&path, &png).unwrap();
        let mut e = engine(Intake::Paths(vec![path]));
        preflight(&mut e, limits, vec![stored("existing", 100)]);
        assert!(matches!(
            reply(&mut e, Ok(begin_with_limit(limits.max_file_bytes))),
            Request::AttachBegin { bytes, .. } if bytes == png.len() as u64
        ));
        assert!(matches!(
            reply(&mut e, Ok(json!({"received":png.len()}))),
            Request::AttachChunk { .. }
        ));
        assert!(matches!(
            reply(
                &mut e,
                Ok(
                    json!({"id":"image","bytes":png.len(),"inline_warning":limits.image_reference_warning()})
                )
            ),
            Request::AttachFinish { .. }
        ));
        let outcome = refreshed_with(
            &mut e,
            limits,
            vec![
                stored("existing", 100),
                stored("image.png", png.len() as u64),
            ],
        );
        assert_eq!(outcome.errors, vec![limits.image_reference_warning()]);
        let pending = outcome.pending.unwrap();
        assert_eq!(pending.rows.len(), 2);
        assert_eq!(
            pending.rows.iter().map(|row| row.bytes).sum::<u64>(),
            limits.max_total_bytes
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn server_budget_error_is_displayed_without_a_filename_prefix() {
        let mut e = engine(bytes(b"x"));
        let limits = limits(2, 4, 4, 1);
        preflight(&mut e, limits, Vec::new());
        let error = limits.budget_error();
        assert!(matches!(
            reply(&mut e, Err(&error)),
            Request::AttachBegin { .. }
        ));
        assert_eq!(refreshed(&mut e).errors, vec![error]);
    }

    #[test]
    fn clipboard_name_mime_oversize_detach_and_refresh_errors() {
        let op = Operation::clipboard_image("chosen".into(), 2, vec![1], "image/webp".into());
        let mut e = engine(op.intake);
        preflight(&mut e, default_limits(), Vec::new());
        convert_clipboard(&mut e);
        assert!(
            matches!(reply(&mut e,Err("no session")), Request::AttachBegin{name,mime:Some(mime),..} if name=="pasted-image-2.webp" && mime=="image/webp")
        );
        refreshed(&mut e);
        let limits = limits(2, 6, 4, 1);
        let mut e = engine(bytes(b"12345"));
        preflight(&mut e, limits, Vec::new());
        assert!(refreshed_with(&mut e, limits, Vec::new()).errors[0].contains("4 bytes"));
        let mut e = engine(Intake::Detach {
            id: "artifact".into(),
        });
        assert!(
            matches!(reply(&mut e,Ok(json!({"removed":true}))), Request::DetachFile{id,..} if id=="artifact")
        );
        reply(&mut e, Err("inventory unavailable"));
        assert!(matches!(
            e.updates.pop(),
            Some(Update::AttachmentStaged(Outcome {
                pending: Err(_),
                ..
            }))
        ));
    }

    #[test]
    fn failed_upload_does_not_drop_later_files() {
        let root = std::env::temp_dir().join(format!("desktop-batch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let first = root.join("first");
        let second = root.join("second");
        std::fs::write(&first, b"one").unwrap();
        std::fs::write(&second, b"two").unwrap();
        let mut e = engine(Intake::Paths(vec![first, second]));
        preflight(&mut e, default_limits(), Vec::new());
        reply(&mut e, Ok(begin()));
        reply(&mut e, Err("piece rejected"));
        assert!(matches!(
            reply(&mut e, Ok(json!({"aborted":true}))),
            Request::AttachAbort { .. }
        ));
        assert!(
            matches!(reply(&mut e,Ok(begin())),Request::AttachBegin{name,..} if name=="second")
        );
        reply(&mut e, Ok(json!({"received":3})));
        reply(&mut e, Ok(json!({"id":"second"})));
        assert_eq!(refreshed(&mut e).errors.len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }
}
