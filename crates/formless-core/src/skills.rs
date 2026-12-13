//! Skills (SPEC §7.10): `SKILL.md` packages of procedural know-how
//! (Agent Skills format: YAML frontmatter `name` + `description`, a
//! Markdown body, optional extra files). Installed versioned under
//! `<data>/skills/<name>/v<N>/`; a new install is never trusted until the
//! user enables it.

use anyhow::{anyhow, bail, Context, Result};
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::{profile_lock::ProfileLock, Paths, Store};

/// Bundled files beyond this total are refused.
const MAX_BYTES: u64 = 10_000_000;
/// At most this many entries in a skill archive (#856).
const MAX_ZIP_ENTRIES: usize = 2_000;

#[derive(Debug, Clone, PartialEq)]
pub struct SkillMeta {
    pub name: String,
    pub description: String,
    pub body: String,
}

#[derive(Default)]
struct SkillFrontmatter {
    name: Option<String>,
    description: Option<String>,
}

#[derive(Clone, Copy)]
enum SkillField {
    Name,
    Description,
}

impl SkillField {
    fn validate(self, value: &str) -> Result<()> {
        match self {
            Self::Name => validate_name(value),
            Self::Description => {
                let chars = value.chars().count();
                if chars == 0 || crate::descriptions::screen(value).text.is_empty() {
                    bail!("description must be non-empty");
                }
                if chars > 1024 {
                    bail!("description must be at most 1024 characters");
                }
                Ok(())
            }
        }
    }
}

struct SkillFieldSeed(SkillField);

impl<'de> DeserializeSeed<'de> for SkillFieldSeed {
    type Value = String;

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct StringVisitor(SkillField);

        impl<'de> Visitor<'de> for StringVisitor {
            type Value = String;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a YAML string")
            }

            fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                self.visit_string::<E>(value.to_string())
            }

            fn visit_borrowed_str<E>(self, value: &'de str) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                self.visit_string::<E>(value.to_string())
            }

            fn visit_string<E>(self, value: String) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                self.0.validate(&value).map_err(E::custom)?;
                Ok(value)
            }
        }

        deserializer.deserialize_any(StringVisitor(self.0))
    }
}

struct UniqueFrontmatterKeySeed<'a>(&'a mut HashSet<String>);

impl<'de, 'a> DeserializeSeed<'de> for UniqueFrontmatterKeySeed<'a> {
    type Value = String;

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct KeyVisitor<'a>(&'a mut HashSet<String>);

        impl<'de, 'a> Visitor<'de> for KeyVisitor<'a> {
            type Value = String;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string frontmatter key")
            }

            fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                self.visit_string::<E>(value.to_string())
            }

            fn visit_borrowed_str<E>(self, value: &'de str) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                self.visit_string::<E>(value.to_string())
            }

            fn visit_string<E>(self, value: String) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                if !self.0.insert(value.clone()) {
                    return Err(E::custom(format!("duplicate frontmatter key '{value}'")));
                }
                Ok(value)
            }
        }

        deserializer.deserialize_any(KeyVisitor(self.0))
    }
}

impl<'de> Deserialize<'de> for SkillFrontmatter {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct FieldsVisitor;

        impl<'de> Visitor<'de> for FieldsVisitor {
            type Value = SkillFrontmatter;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a YAML mapping of skill frontmatter fields")
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut fields = SkillFrontmatter::default();
                let mut seen = HashSet::new();
                while let Some(key) = map.next_key_seed(UniqueFrontmatterKeySeed(&mut seen))? {
                    match key.as_str() {
                        "name" => {
                            fields.name =
                                Some(map.next_value_seed(SkillFieldSeed(SkillField::Name))?)
                        }
                        "description" => {
                            fields.description =
                                Some(map.next_value_seed(SkillFieldSeed(SkillField::Description))?)
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(fields)
            }
        }

        deserializer.deserialize_map(FieldsVisitor)
    }
}

fn split_skill_md(text: &str) -> Result<(&str, &str)> {
    let text = text.trim_start_matches('\u{feff}');
    let (opening, rest) = text
        .split_once('\n')
        .context("SKILL.md must start with --- alone on line 1")?;
    if opening.strip_suffix('\r').unwrap_or(opening) != "---" {
        bail!("SKILL.md must start with --- alone on line 1");
    }
    let mut offset = 0;
    let mut closing = None;
    for line in rest.split_inclusive('\n') {
        let content = line.strip_suffix('\n').unwrap_or(line);
        let content = content.strip_suffix('\r').unwrap_or(content);
        if content == "---" {
            closing = Some((offset, line.len()));
            break;
        }
        offset += line.len();
    }
    let Some((end, closing_len)) = closing else {
        let line = 2 + rest.split_inclusive('\n').count();
        bail!("SKILL.md frontmatter has no closing --- line (expected on line {line})");
    };
    let front = &rest[..end];
    let body = &rest[end + closing_len..];
    Ok((front, body))
}

pub(crate) fn skill_body(text: &str) -> Result<String> {
    let (_, body) = split_skill_md(text)?;
    Ok(body.trim_start_matches(['\r', '\n']).to_string())
}

/// Parse `SKILL.md`: `---` frontmatter with `name` and `description`
/// (YAML strings), then the body.
pub fn parse_skill_md(text: &str) -> Result<SkillMeta> {
    let (front, body) = split_skill_md(text)?;
    let closing_line = 2 + front.split_inclusive('\n').count();
    let fields = serde_yaml_ng::from_str::<SkillFrontmatter>(front).map_err(|error| {
        let line = error
            .location()
            .map_or(closing_line, |location| location.line() + 1);
        anyhow!("invalid SKILL.md frontmatter on line {line}: {error}")
    })?;
    let Some(name) = fields.name else {
        bail!("SKILL.md frontmatter on line {closing_line} is missing required 'name' field");
    };
    let Some(description) = fields.description else {
        bail!(
            "SKILL.md frontmatter on line {closing_line} is missing required 'description' field"
        );
    };
    Ok(SkillMeta {
        name,
        description,
        body: body.trim_start_matches(['\r', '\n']).to_string(),
    })
}

/// Agent Skills names: 1-64 lowercase letters, digits and hyphens.
pub fn validate_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--");
    if ok {
        Ok(())
    } else {
        Err(anyhow!(
            "skill names use 1-64 lowercase letters, digits and '-' (got '{name}')"
        ))
    }
}

/// Files of a skill directory, relative, sorted (no `.git`).
pub fn files(dir: &Path) -> Result<Vec<String>> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_name() == ".git" {
                continue;
            }
            if entry.file_type()?.is_dir() {
                walk(root, &path, out)?;
            } else {
                out.push(
                    path.strip_prefix(root)?
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out)?;
    out.sort();
    Ok(out)
}

/// Bundled files with executable content or metadata (SPEC §7.10).
pub fn script_flags(
    dir: &Path,
    files: &[String],
) -> Result<Vec<formless_protocol::SkillScriptFlag>> {
    const EXTENSIONS: &[&str] = &[
        "py", "sh", "bash", "zsh", "fish", "csh", "ksh", "js", "mjs", "cjs", "jsx", "ts", "tsx",
        "rb", "pl", "pm", "php", "lua", "ps1", "psm1", "bat", "cmd", "vbs", "vbe", "tcl", "r",
        "groovy", "exe", "wasm", "jar",
    ];

    let zip_executable_files = read_zip_executable_metadata(dir)?
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
    let mut flags = Vec::new();
    for rel in files {
        let path = Path::new(rel);
        let mut reasons = Vec::new();
        if let Some(extension) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.rsplit_once('.').map(|(_, extension)| extension))
        {
            let extension = extension.to_ascii_lowercase();
            if EXTENSIONS.contains(&extension.as_str()) {
                reasons.push(format!(
                    "recognized executable/script extension (.{extension})"
                ));
            }
        }
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                matches!(
                    name.to_ascii_lowercase().as_str(),
                    "makefile" | "gnumakefile"
                )
            })
        {
            reasons.push("Makefile filename".into());
        }

        let file = dir.join(rel);
        #[cfg(unix)]
        let metadata = std::fs::metadata(&file)?;
        let mut magic = [0u8; 4];
        let n = read_prefix(&mut std::fs::File::open(&file)?, &mut magic)?;
        let magic = &magic[..n];
        if magic.starts_with(b"#!") {
            reasons.push("shebang header on first line".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o111 != 0 {
                reasons.push("executable permission bits".into());
            }
        }
        if zip_executable_files.contains(rel) {
            reasons.push("executable permission bits in ZIP metadata".into());
        }
        let binary_reason = if magic.starts_with(b"\x7fELF") {
            Some("ELF magic")
        } else if matches!(
            magic,
            [0xfe, 0xed, 0xfa, 0xce]
                | [0xce, 0xfa, 0xed, 0xfe]
                | [0xfe, 0xed, 0xfa, 0xcf]
                | [0xcf, 0xfa, 0xed, 0xfe]
        ) {
            Some("Mach-O native binary magic")
        } else if magic == b"\xca\xfe\xba\xbe" {
            Some("CAFEBABE signature (Mach-O universal or Java class)")
        } else if magic == b"\xbe\xba\xfe\xca" {
            Some("Mach-O universal binary signature (reverse CAFEBABE)")
        } else if magic == b"\xca\xfe\xba\xbf" {
            Some("Mach-O 64-bit universal signature (CAFEBABF)")
        } else if magic == b"\xbf\xba\xfe\xca" {
            Some("Mach-O 64-bit universal signature (reverse CAFEBABF)")
        } else if magic.starts_with(b"MZ") {
            Some("DOS/PE signature (MZ)")
        } else if magic.starts_with(b"\0asm") {
            Some("WebAssembly magic")
        } else {
            None
        };
        if let Some(reason) = binary_reason {
            reasons.push(reason.into());
        }
        if !reasons.is_empty() {
            flags.push(formless_protocol::SkillScriptFlag {
                path: rel.clone(),
                reasons,
            });
        }
    }
    Ok(flags)
}

fn read_prefix(reader: &mut impl std::io::Read, prefix: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < prefix.len() {
        match reader.read(&mut prefix[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

fn zip_executable_metadata_path(skill_dir: &Path) -> PathBuf {
    let version = skill_dir
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    skill_dir.with_file_name(format!(".{version}.formless-zip-executable-metadata.json"))
}

fn read_zip_executable_metadata(skill_dir: &Path) -> Result<Vec<String>> {
    let metadata_path = zip_executable_metadata_path(skill_dir);
    match std::fs::read(metadata_path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

/// What the agent is told about flagged Skill files (SPEC §7.10): they are
/// never executed on the host directly.
pub const SCRIPTS_NOTE: &str =
    "This skill bundles executable/script-like files. Formless never runs them on the host. \
To use one, read it with read_skill_file and port it to a Tool with create_tool \
(sandboxed, approval applies), or create a Tool that runs it through process.run \
with a process: capability the user approves.";

pub fn scripts_note(flags: &[formless_protocol::SkillScriptFlag]) -> String {
    let details = flags
        .iter()
        .map(|flag| format!("{}: {}", flag.path, flag.reasons.join("; ")))
        .collect::<Vec<_>>()
        .join("\n- ");
    format!("{SCRIPTS_NOTE}\n\nFlagged files and reasons:\n- {details}")
}

fn copy_dir(from: &Path, to: &Path) -> Result<u64> {
    let mut total = 0;
    std::fs::create_dir_all(to)?;
    let root = from.canonicalize()?;
    for rel in files(from)? {
        let (src, dst) = (from.join(&rel), to.join(&rel));
        // A link may point anywhere on this machine: only ones that stay
        // inside the skill are followed (#856).
        if std::fs::symlink_metadata(&src)?.file_type().is_symlink()
            && !src.canonicalize().is_ok_and(|t| t.starts_with(&root))
        {
            bail!("skill file '{rel}' is a link to outside the skill folder");
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        total += std::fs::copy(&src, &dst)?;
        if total > MAX_BYTES {
            bail!("skill is larger than {} MB", MAX_BYTES / 1_000_000);
        }
    }
    Ok(total)
}

/// How long fetching a skill (`git clone`) may take.
const FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Run `cmd`, killing it after [`FETCH_TIMEOUT`] (#856).
fn run(cmd: &mut std::process::Command, what: &str) -> Result<()> {
    use std::io::Read;
    let mut child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .with_context(|| format!("run {what}"))?;
    let mut stderr = child.stderr.take().expect("piped");
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > FETCH_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{what} took longer than {}s", FETCH_TIMEOUT.as_secs());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let err = reader.join().unwrap_or_default();
    if !status.success() {
        bail!("{what} failed: {}", err.trim());
    }
    Ok(())
}

/// Extract a skill archive in-process (no `unzip`, so Windows works too),
/// enforcing the caps while writing: entry count, each file's size and
/// the total, counted on the bytes actually decompressed. Entries that
/// would land outside `dest` (absolute, `..`) and links are refused by
/// name (#856).
pub fn extract_zip(archive: &Path, dest: &Path) -> Result<u64> {
    extract_zip_with_exec_metadata(archive, dest).map(|(total, _)| total)
}

fn extract_zip_with_exec_metadata(archive: &Path, dest: &Path) -> Result<(u64, Vec<String>)> {
    use std::io::Read;
    let file =
        std::fs::File::open(archive).with_context(|| format!("open {}", archive.display()))?;
    let mut zip = zip::ZipArchive::new(file).context("not a readable .zip archive")?;
    if zip.len() > MAX_ZIP_ENTRIES {
        bail!(
            "the archive has {} entries; skills may have at most {MAX_ZIP_ENTRIES}",
            zip.len()
        );
    }
    let mut total = 0u64;
    let mut zip_executable_files = Vec::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        let name = entry
            .name()
            .context("zip entry name could not be decoded")?
            .into_owned();
        if entry.is_symlink() {
            bail!("zip entry '{name}' is a symbolic link; skills may not contain links");
        }
        // `enclosed_name` would quietly make "/etc/x" relative: refuse it.
        let absolute = name.starts_with(['/', '\\']) || name.as_bytes().get(1) == Some(&b':');
        let Some(rel) = entry.enclosed_name().filter(|_| !absolute) else {
            bail!("zip entry '{name}' would be written outside the skill folder");
        };
        let out = dest.join(&rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let left = MAX_BYTES.saturating_sub(total);
        let mut writer = std::fs::File::create(&out)?;
        // Read one byte past what is left: more means over the cap, however
        // small the archive claimed the entry was.
        let n = std::io::copy(&mut (&mut entry).take(left + 1), &mut writer)?;
        total += n;
        if total > MAX_BYTES {
            bail!(
                "the archive expands to more than {} MB (at '{name}')",
                MAX_BYTES / 1_000_000
            );
        }
        if entry.unix_mode().is_some_and(|mode| mode & 0o111 != 0) {
            zip_executable_files.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    zip_executable_files.sort();
    zip_executable_files.dedup();
    Ok((total, zip_executable_files))
}

/// Fetch a source into a temporary directory: a local folder, a git URL
/// (optionally at `git_ref`), or a `.zip`. On failure nothing is left behind.
fn stage(paths: &Paths, source: &str, git_ref: Option<&str>) -> Result<(PathBuf, Vec<String>)> {
    let staging = paths
        .data_dir
        .join("skills")
        .join(".staging")
        .join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&staging)?;
    match fetch_into(&staging, source, git_ref) {
        Ok(zip_executable_files) => Ok((staging, zip_executable_files)),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staging);
            Err(e)
        }
    }
}

/// Accept only sources that can be shown verbatim before fetching.
pub(crate) fn validate_agent_source(source: &str) -> Result<()> {
    if source.is_empty()
        || source.len() > 1024
        || source.chars().any(char::is_control)
        || crate::secrets::scan(source).is_some()
    {
        bail!("agent Skill source must be a displayable path or URL without secrets");
    }
    if source.contains("://") {
        let url =
            reqwest::Url::parse(source).map_err(|_| anyhow!("invalid agent Skill source URL"))?;
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            bail!("agent Skill source URLs cannot contain user information, query parameters or fragments");
        }
    }
    Ok(())
}

/// The optional directory in an agent install must be safe to display and
/// journal as-is. Missing, null and the root spellings select the source root.
pub(crate) fn agent_subdir(value: &serde_json::Value) -> Result<Option<&str>> {
    if value.is_null() {
        return Ok(None);
    }
    let subdir = value
        .as_str()
        .context("Skill subdir must be a string or null")?;
    if matches!(subdir, "" | ".") {
        return Ok(None);
    }
    if subdir.len() > 1024
        || subdir.trim().is_empty()
        || subdir.chars().any(char::is_control)
        || subdir.starts_with(['/', '\\'])
        || subdir.contains(':')
        || subdir.split(['/', '\\']).any(|part| part == "..")
        || crate::secrets::scan(subdir).is_some()
    {
        bail!("Skill subdir must be a displayable relative directory without secrets");
    }
    Ok(Some(subdir))
}

// Normalize only recognized URI schemes for Git's transport lookup. Legacy
// git@ and .git spellings still delegate validation/policy to Git itself.
fn git_source(source: &str) -> Option<std::borrow::Cow<'_, str>> {
    if let Some((scheme, remainder)) = source.split_once("://") {
        if ["http", "https", "ssh", "git", "file"]
            .iter()
            .any(|known| scheme.eq_ignore_ascii_case(known))
        {
            return Some(std::borrow::Cow::Owned(format!(
                "{}://{remainder}",
                scheme.to_ascii_lowercase()
            )));
        }
    }
    (source.starts_with("git@") || source.trim_end_matches('/').ends_with(".git"))
        .then_some(std::borrow::Cow::Borrowed(source))
}

fn fetch_into(staging: &Path, source: &str, git_ref: Option<&str>) -> Result<Vec<String>> {
    let local = Path::new(source);
    if local.is_dir() {
        copy_dir(local, staging)?;
        Ok(Vec::new())
    } else if source.to_lowercase().ends_with(".zip") && local.is_file() {
        extract_zip_with_exec_metadata(local, staging).map(|(_, files)| files)
    } else if let Some(git_source) = git_source(source) {
        let mut git = std::process::Command::new("git");
        git.args(["clone", "--depth", "1"]);
        if let Some(r) = git_ref {
            git.args(["--branch", r]);
        }
        git.arg(git_source.as_ref()).arg(staging);
        run(&mut git, "git clone")?;
        Ok(Vec::new())
    } else {
        bail!("skill source must be a folder, a .zip or a git URL: {source}");
    }
}

fn source_directory_name(
    source: &str,
    subdir: Option<&str>,
    staging: &Path,
    root: &Path,
) -> Option<String> {
    if root != staging {
        return root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
    }
    if let Some(subdir) = subdir.filter(|subdir| !subdir.is_empty() && *subdir != ".") {
        return Path::new(subdir)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
    }
    let local = Path::new(source);
    if local.is_dir() {
        return local
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
    }
    if git_source(source).is_some() {
        let path = source.split(['?', '#']).next()?.trim_end_matches('/');
        let name = path.rsplit(['/', ':']).next()?;
        let name = name.strip_suffix(".git").unwrap_or(name);
        return (!name.is_empty()).then(|| name.to_string());
    }
    None
}

/// Resolve the selected ZIP directory to its on-disk spelling for matching
/// archive evidence. Use directory identity, not a case-insensitive string
/// comparison, so distinct directories never share evidence.
fn zip_root_spelling(staging: &Path, relative: &Path) -> Result<PathBuf> {
    let mut actual = staging.to_path_buf();
    for component in relative.components() {
        let name = component.as_os_str();
        let entries = std::fs::read_dir(&actual)?.collect::<std::io::Result<Vec<_>>>()?;
        if entries.iter().any(|entry| entry.file_name() == name) {
            actual.push(name);
            continue;
        }
        let selected = same_file::Handle::from_path(actual.join(name))?;
        let mut matched = None;
        for entry in entries {
            if entry.file_type()?.is_dir()
                && same_file::Handle::from_path(entry.path())? == selected
            {
                matched = Some(entry.path());
                break;
            }
        }
        actual = matched.context("could not identify the selected ZIP Skill directory")?;
    }
    Ok(actual.strip_prefix(staging)?.to_path_buf())
}

/// A fetched, validated skill not yet installed (no database access, so
/// slow fetches never hold the store).
pub struct Staged {
    staging: PathBuf,
    root: PathBuf,
    pub meta: SkillMeta,
    pub files: Vec<String>,
    source: String,
    zip_executable_files: Vec<String>,
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.staging);
    }
}

/// Fetch and validate a skill source.
pub fn prepare(
    paths: &Paths,
    source: &str,
    subdir: Option<&str>,
    git_ref: Option<&str>,
) -> Result<Staged> {
    prepare_inner(paths, source, subdir, git_ref, true)
}

fn prepare_inner(
    paths: &Paths,
    source: &str,
    subdir: Option<&str>,
    git_ref: Option<&str>,
    validate_directory_name: bool,
) -> Result<Staged> {
    let (staging, archive_executable_files) = stage(paths, source, git_ref)?;
    let mut staged = Staged {
        staging: staging.clone(),
        root: staging.clone(),
        meta: SkillMeta {
            name: String::new(),
            description: String::new(),
            body: String::new(),
        },
        files: Vec::new(),
        source: source.to_string(),
        zip_executable_files: Vec::new(),
    };
    if let Some(sub) = subdir.filter(|s| !s.is_empty()) {
        if sub.split(['/', '\\']).any(|p| p == "..") {
            bail!("subdir may not contain '..'");
        }
        staged.root = staged.root.join(sub);
    }
    // A zip often wraps the skill in one folder.
    if !staged.root.join("SKILL.md").is_file() {
        let dirs: Vec<PathBuf> = std::fs::read_dir(&staged.root)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.join("SKILL.md").is_file())
            .collect();
        if let [only] = dirs.as_slice() {
            staged.root = only.clone();
        }
    }
    let text = std::fs::read_to_string(staged.root.join("SKILL.md"))
        .context("no SKILL.md in the skill source")?;
    staged.meta = parse_skill_md(&text)?;
    if validate_directory_name {
        if let Some(directory) = source_directory_name(source, subdir, &staging, &staged.root) {
            if staged.meta.name != directory {
                bail!(
                    "skill name '{}' does not match source directory '{directory}'",
                    staged.meta.name
                );
            }
        }
    }
    let selected_root = staged.root.strip_prefix(&staging)?;
    if !archive_executable_files.is_empty() {
        let selected_root = zip_root_spelling(&staging, selected_root)?;
        staged.zip_executable_files = archive_executable_files
            .into_iter()
            .filter_map(|path| {
                let relative = Path::new(&path).strip_prefix(&selected_root).ok()?;
                (!relative.as_os_str().is_empty())
                    .then(|| relative.to_string_lossy().replace('\\', "/"))
            })
            .collect();
    }
    staged.zip_executable_files.sort();
    staged.zip_executable_files.dedup();
    staged.files = files(&staged.root)?;
    Ok(staged)
}

/// Copy a staged skill into place as its next version, recorded
/// **disabled**: the user reviews it (`GetSkill`) and enables it.
pub fn commit(
    paths: &Paths,
    store: &Store,
    staged: &Staged,
    author: &str,
) -> Result<formless_protocol::SkillInfo> {
    commit_with_copy(paths, store, staged, author, copy_dir)
}

fn remove_install_path(path: &Path) -> Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_dir() {
        std::fs::remove_dir_all(path)?;
    } else {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

fn commit_with_copy(
    paths: &Paths,
    store: &Store,
    staged: &Staged,
    author: &str,
    copy: impl FnOnce(&Path, &Path) -> Result<u64>,
) -> Result<formless_protocol::SkillInfo> {
    commit_with_copy_and_cleanup_hook(paths, store, staged, author, copy, || {})
}

fn commit_with_copy_and_cleanup_hook(
    paths: &Paths,
    store: &Store,
    staged: &Staged,
    author: &str,
    copy: impl FnOnce(&Path, &Path) -> Result<u64>,
    on_failure_cleanup: impl FnOnce(),
) -> Result<formless_protocol::SkillInfo> {
    let _install_lock = ProfileLock::skill_install(paths, &staged.meta.name)?;
    let meta = &staged.meta;
    let mut temporary = None;
    let mut installed = None;
    let mut installed_metadata = None;
    let result = store.transaction(|store| {
        let version = store.next_skill_version(&meta.name)?;
        let parent = paths.data_dir.join("skills").join(&meta.name);
        std::fs::create_dir_all(&parent)?;
        let dest = parent.join(format!("v{version}"));
        let temp = parent.join(format!(".v{version}.installing"));
        let zip_metadata = zip_executable_metadata_path(&dest);
        // A prior interrupted install may have left unpublished files behind.
        remove_install_path(&temp)?;
        remove_install_path(&dest)?;
        remove_install_path(&zip_metadata)?;
        temporary = Some(temp.clone());
        copy(&staged.root, &temp)?;
        std::fs::rename(&temp, &dest)?;
        temporary = None;
        installed = Some(dest.clone());
        // Publish evidence with the version record under the same install lock.
        // The archive mode is never applied to the file.
        if !staged.zip_executable_files.is_empty() {
            installed_metadata = Some(zip_metadata.clone());
            std::fs::write(
                zip_metadata,
                serde_json::to_vec(&staged.zip_executable_files)?,
            )?;
        }
        let script_flags = script_flags(&dest, &files(&dest)?)?;
        let mut info = store.add_skill_version(
            &meta.name,
            &meta.description,
            version,
            &dest.to_string_lossy(),
            &staged.source,
            author,
            !script_flags.is_empty(),
        )?;
        info.script_flags = script_flags;
        Ok(info)
    });
    match result {
        Ok(info) => Ok(info),
        Err(error) => {
            on_failure_cleanup();
            for path in temporary
                .into_iter()
                .chain(installed_metadata)
                .chain(installed)
            {
                if let Err(cleanup) = remove_install_path(&path) {
                    return Err(error.context(format!(
                        "failed to clean up Skill installation path {}: {cleanup}",
                        path.display()
                    )));
                }
            }
            Err(error)
        }
    }
}

/// Fetch, validate and install in one go (CLI and tests).
pub fn install(
    paths: &Paths,
    store: &Store,
    source: &str,
    subdir: Option<&str>,
    git_ref: Option<&str>,
    author: &str,
) -> Result<formless_protocol::SkillInfo> {
    let staged = prepare(paths, source, subdir, git_ref)?;
    commit(paths, store, &staged, author)
}

/// Export a skill's current version as a `formless.skill/1` bundle: its
/// files only (base64), never metrics, loads or history (SPEC §7.8).
pub fn export(store: &Store, name: &str) -> Result<serde_json::Value> {
    use base64::Engine;
    let info = store
        .get_skill(name)?
        .with_context(|| format!("no skill named '{name}'"))?;
    let dir = current_dir(store, name)?;
    let mut out = Vec::new();
    for rel in files(&dir)? {
        let bytes = std::fs::read(dir.join(&rel))?;
        out.push(serde_json::json!({
            "path": rel,
            "content_b64": base64::engine::general_purpose::STANDARD.encode(bytes),
        }));
    }
    Ok(serde_json::json!({
        "format": "formless.skill/1",
        "name": info.name,
        "description": info.description,
        "files": out,
    }))
}

/// Unpack a `formless.skill/1` bundle and validate it like any other
/// source. Paths may not be absolute or leave the skill folder.
pub fn prepare_bundle(paths: &Paths, bundle: &serde_json::Value) -> Result<Staged> {
    use base64::Engine;
    if bundle["format"].as_str() != Some("formless.skill/1") {
        bail!("not a formless.skill/1 bundle");
    }
    let unpack = paths
        .data_dir
        .join("skills")
        .join(".staging")
        .join(uuid::Uuid::new_v4().to_string());
    let result = (|| {
        let mut total = 0u64;
        for f in bundle["files"].as_array().into_iter().flatten() {
            let rel = f["path"].as_str().context("bundle file without a path")?;
            let rel_path = Path::new(rel);
            if rel_path.is_absolute()
                || rel_path
                    .components()
                    .any(|c| !matches!(c, std::path::Component::Normal(_)))
            {
                bail!("bundle path '{rel}' leaves the skill folder");
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(f["content_b64"].as_str().unwrap_or_default())
                .with_context(|| format!("bad content for '{rel}'"))?;
            total += bytes.len() as u64;
            if total > MAX_BYTES {
                bail!("skill is larger than {} MB", MAX_BYTES / 1_000_000);
            }
            let dst = unpack.join(rel_path);
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(dst, bytes)?;
        }
        let mut staged = prepare_inner(paths, &unpack.to_string_lossy(), None, None, false)?;
        staged.source = "import".into();
        Ok(staged)
    })();
    let _ = std::fs::remove_dir_all(&unpack);
    result
}

/// Install a skill from SKILL.md text alone (auto-created skills).
pub fn install_text(
    paths: &Paths,
    store: &Store,
    skill_md: &str,
    source: &str,
    author: &str,
) -> Result<formless_protocol::SkillInfo> {
    let dir = paths
        .data_dir
        .join("skills")
        .join(".staging")
        .join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&dir)?;
    let result = (|| {
        std::fs::write(dir.join("SKILL.md"), skill_md)?;
        let mut staged = prepare_inner(paths, &dir.to_string_lossy(), None, None, false)?;
        staged.source = source.into();
        commit(paths, store, &staged, author)
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// System prompt for distilling a skill from a successful Run.
pub const DISTIL_PROMPT: &str = "You turn a successfully completed agent task into a reusable \
skill: a SKILL.md that helps an agent do the same kind of task well next time.

Reply with the SKILL.md only, in this exact form:
---
name: lowercase-words-with-hyphens
description: \"One or two sentences: what the skill does and when to use it.\"
---
# Title
## When to use
## Steps
## Pitfalls
## Tools

Rules:
- Generic: describe the kind of task, not this instance. No names, paths, \
URLs, numbers, file contents or other user data from the transcript.
- Never include secrets, tokens, passwords or keys.
- Mention the Tools by name where they help.
- If an existing skill listed below already covers this, reuse its exact \
name to improve it; if the task is trivial or not reusable, reply NONE.";

/// The user message for [`DISTIL_PROMPT`]: the task, the Tool calls and
/// the outcome, each clipped, plus the existing skills for dedup.
pub fn distil_input(
    task: &str,
    calls: &[(String, String, String)],
    outcome: &str,
    existing: &[formless_protocol::SkillInfo],
) -> String {
    fn clip(s: &str, n: usize) -> String {
        let mut out: String = s.chars().take(n).collect();
        if out.len() < s.len() {
            out.push('…');
        }
        out
    }
    let mut text = format!("Task:\n{}\n\nTool calls:\n", clip(task, 2000));
    for (i, (tool, input, status)) in calls.iter().enumerate().take(60) {
        text.push_str(&format!(
            "{}. {tool} [{status}] {}\n",
            i + 1,
            clip(input, 300)
        ));
    }
    text.push_str(&format!(
        "\nOutcome:\n{}\n\nExisting skills:\n",
        clip(outcome, 2000)
    ));
    if existing.is_empty() {
        text.push_str("(none)\n");
    }
    for s in existing {
        text.push_str(&format!(
            "- {}: {}\n",
            s.name,
            crate::descriptions::model_text(&s.description)
        ));
    }
    text
}

/// The SKILL.md in a distillation reply, or `None` for NONE or anything
/// that does not parse as a valid skill.
pub fn parse_distilled(reply: &str) -> Option<(SkillMeta, String)> {
    let mut text = reply.trim();
    if let Some(rest) = text.strip_prefix("```") {
        // Drop a code fence (and its language tag) around the reply.
        text = rest.split_once('\n').map(|(_, r)| r).unwrap_or("");
        text = text.trim_end().trim_end_matches("```").trim();
    }
    if text.eq_ignore_ascii_case("none") || !text.starts_with("---") {
        return None;
    }
    let meta = parse_skill_md(text).ok()?;
    (!meta.body.trim().is_empty()).then(|| (meta, format!("{text}\n")))
}

/// The installed directory of a skill's current version.
pub fn current_dir(store: &Store, name: &str) -> Result<PathBuf> {
    store
        .skill_path(name)?
        .map(PathBuf::from)
        .with_context(|| format!("no skill named '{name}'"))
}

/// Read a file of a skill, refusing paths that leave its folder.
pub fn read_file(store: &Store, name: &str, rel: &str) -> Result<String> {
    let dir = current_dir(store, name)?.canonicalize()?;
    let path = dir
        .join(rel)
        .canonicalize()
        .with_context(|| format!("no file '{rel}' in skill '{name}'"))?;
    if !path.starts_with(&dir) {
        bail!("'{rel}' is outside the skill");
    }
    Ok(String::from_utf8_lossy(&std::fs::read(path)?).into_owned())
}

#[cfg(test)]
mod source_tests {
    use super::{git_source, read_prefix};
    use std::io::Read;

    struct OneByteReader<'a> {
        bytes: &'a [u8],
        position: usize,
    }

    impl Read for OneByteReader<'_> {
        fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
            if output.is_empty() || self.position == self.bytes.len() {
                return Ok(0);
            }
            output[0] = self.bytes[self.position];
            self.position += 1;
            Ok(1)
        }
    }

    #[test]
    fn prefix_reader_handles_repeated_short_reads() {
        let mut reader = OneByteReader {
            bytes: b"\xca\xfe\xba\xbf",
            position: 0,
        };
        let mut prefix = [0; 4];
        assert_eq!(read_prefix(&mut reader, &mut prefix).unwrap(), 4);
        assert_eq!(prefix, *b"\xca\xfe\xba\xbf");
    }

    #[test]
    fn recognized_git_uri_schemes_normalize_only_the_scheme() {
        for (source, expected) in [
            (
                "http://Case.Example/Team/Skill",
                "http://Case.Example/Team/Skill",
            ),
            (
                "HTTPS://Case.Example/Team/Skill",
                "https://Case.Example/Team/Skill",
            ),
            (
                "HtTpS://Case.Example/Team/Skill%2FPart?Token=AbC#Frag",
                "https://Case.Example/Team/Skill%2FPart?Token=AbC#Frag",
            ),
            (
                "ssh://GitUser@Case.Example/Team/Skill",
                "ssh://GitUser@Case.Example/Team/Skill",
            ),
            (
                "SSH://GitUser@Case.Example/Team/Skill",
                "ssh://GitUser@Case.Example/Team/Skill",
            ),
            (
                "GiT://Case.Example/Team/Skill",
                "git://Case.Example/Team/Skill",
            ),
            (
                "FILE:///Owned/Case/Repo.git/",
                "file:///Owned/Case/Repo.git/",
            ),
            ("git@Case.Example:Team/Skill", "git@Case.Example:Team/Skill"),
            ("host:Team/Repo.git", "host:Team/Repo.git"),
        ] {
            assert_eq!(git_source(source).as_deref(), Some(expected), "{source}");
        }
        for source in [
            "notes.txt",
            "httpsx://example.test/Skill",
            "ws://example.test/Skill",
            "",
        ] {
            assert!(git_source(source).is_none(), "{source}");
        }
    }
}

#[cfg(test)]
mod commit_tests {
    use super::*;
    use rusqlite::Connection;
    use std::sync::mpsc;
    use std::time::Duration;

    struct TestTree(PathBuf);

    impl Drop for TestTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn paths() -> (TestTree, Paths) {
        let root =
            std::env::temp_dir().join(format!("formless-skill-install-{}", uuid::Uuid::new_v4()));
        let data_dir = root.join("data");
        let config_dir = root.join("config");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        (
            TestTree(root),
            Paths {
                data_dir,
                config_dir,
                profile: "default".into(),
            },
        )
    }

    fn staged(paths: &Paths, source_name: &str) -> Staged {
        let staging = paths.data_dir.join("sources").join(source_name);
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(
            staging.join("SKILL.md"),
            "---\nname: atomic-skill\ndescription: a fixture skill\n---\n\nhello\n",
        )
        .unwrap();
        Staged {
            root: staging.clone(),
            staging,
            meta: parse_skill_md(
                "---\nname: atomic-skill\ndescription: a fixture skill\n---\n\nhello\n",
            )
            .unwrap(),
            files: vec!["SKILL.md".into()],
            source: "local".into(),
            zip_executable_files: Vec::new(),
        }
    }

    fn open_store(paths: &Paths) -> Store {
        Store::open(&paths.data_dir.join("formless.db")).unwrap()
    }

    #[test]
    fn failed_copy_leaves_no_partial_install_or_registry_entry() {
        let (_tree, paths) = paths();
        let store = open_store(&paths);
        let staged = staged(&paths, "copy-failure");
        let root = paths.data_dir.join("skills").join("atomic-skill");

        let result = commit_with_copy(&paths, &store, &staged, "test", |_from, to| {
            std::fs::create_dir_all(to)?;
            std::fs::write(to.join("partial.txt"), "partial")?;
            Err(anyhow!("simulated interrupted copy"))
        });

        assert!(result
            .unwrap_err()
            .to_string()
            .contains("simulated interrupted copy"));
        assert!(store.get_skill("atomic-skill").unwrap().is_none());
        assert!(!root.join("v1").exists());
        assert!(!root.join(".v1.installing").exists());
    }

    #[test]
    fn failed_version_record_removes_published_directory_and_rolls_back_rows() {
        let (_tree, paths) = paths();
        let store = open_store(&paths);
        let staged = staged(&paths, "database-failure");
        let root = paths.data_dir.join("skills").join("atomic-skill");
        let connection = Connection::open(paths.data_dir.join("formless.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER reject_skill_version BEFORE INSERT ON skill_versions
                 BEGIN SELECT RAISE(ABORT, 'simulated skill version write failure'); END;",
            )
            .unwrap();
        drop(connection);

        let error = commit(&paths, &store, &staged, "test").unwrap_err();

        assert!(error
            .to_string()
            .contains("simulated skill version write failure"));
        assert!(store.get_skill("atomic-skill").unwrap().is_none());
        assert!(store.skill_path("atomic-skill").unwrap().is_none());
        assert!(!root.join("v1").exists());
        assert!(!root.join(".v1.installing").exists());
    }

    #[test]
    fn commit_recovers_stale_installing_and_version_paths() {
        let (_tree, paths) = paths();
        let store = open_store(&paths);
        let staged = staged(&paths, "stale-path-recovery");
        let root = paths.data_dir.join("skills/atomic-skill");
        let temporary = root.join(".v1.installing");
        let installed = root.join("v1");
        std::fs::create_dir_all(&temporary).unwrap();
        std::fs::write(temporary.join("partial.txt"), "partial install").unwrap();
        std::fs::create_dir_all(&installed).unwrap();
        std::fs::write(installed.join("stale.txt"), "orphaned version").unwrap();

        let info = commit(&paths, &store, &staged, "test").unwrap();

        assert_eq!(info.version, 1);
        assert!(!temporary.exists());
        assert!(installed.join("SKILL.md").is_file());
        assert!(!installed.join("partial.txt").exists());
        assert!(!installed.join("stale.txt").exists());
    }

    #[test]
    fn failed_upgrade_preserves_the_current_version_and_its_files() {
        let (_tree, paths) = paths();
        let store = open_store(&paths);
        let prior = staged(&paths, "prior-version");
        std::fs::write(prior.root.join("SKILL.md"), "prior version contents\n").unwrap();
        std::fs::write(prior.root.join("reference.txt"), "prior reference\n").unwrap();
        let prior_info = commit(&paths, &store, &prior, "test").unwrap();
        assert_eq!(prior_info.version, 1);

        let upgrade = staged(&paths, "failed-upgrade");
        let root = paths.data_dir.join("skills/atomic-skill");
        let result = commit_with_copy(&paths, &store, &upgrade, "test", |_from, to| {
            std::fs::create_dir_all(to)?;
            std::fs::write(to.join("partial.txt"), "partial upgrade")?;
            Err(anyhow!("simulated upgrade copy failure"))
        });

        assert!(result
            .unwrap_err()
            .to_string()
            .contains("simulated upgrade copy failure"));
        assert_eq!(store.get_skill("atomic-skill").unwrap().unwrap().version, 1);
        assert_eq!(
            std::fs::read_to_string(root.join("v1/SKILL.md")).unwrap(),
            "prior version contents\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("v1/reference.txt")).unwrap(),
            "prior reference\n"
        );
        assert!(!root.join("v2").exists());
        assert!(!root.join(".v2.installing").exists());
    }

    #[test]
    fn concurrent_commits_publish_distinct_skill_versions() {
        let (_tree, paths) = paths();
        let store_a = open_store(&paths);
        let store_b = open_store(&paths);
        let staged_a = staged(&paths, "concurrent-a");
        let staged_b = staged(&paths, "concurrent-b");
        let paths_a = paths.clone();
        let paths_b = paths.clone();
        let (first_copy_tx, first_copy_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (second_started_tx, second_started_rx) = mpsc::channel();
        let (second_copy_tx, second_copy_rx) = mpsc::channel();

        let first = std::thread::spawn(move || {
            commit_with_copy(&paths_a, &store_a, &staged_a, "test", |from, to| {
                first_copy_tx.send(()).unwrap();
                release_rx
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(|error| anyhow!("test release failed: {error}"))?;
                copy_dir(from, to)
            })
        });
        first_copy_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first install reached its copy while holding the transaction");

        let second = std::thread::spawn(move || {
            second_started_tx.send(()).unwrap();
            commit_with_copy(&paths_b, &store_b, &staged_b, "test", |from, to| {
                second_copy_tx.send(()).unwrap();
                copy_dir(from, to)
            })
        });
        second_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("second install started");
        let second_was_blocked = second_copy_rx
            .recv_timeout(Duration::from_millis(150))
            .is_err();
        release_tx.send(()).unwrap();

        let first = first.join().unwrap().unwrap();
        let second = second.join().unwrap().unwrap();
        assert!(
            second_was_blocked,
            "second install copied before the first committed"
        );
        assert_eq!([first.version, second.version], [1, 2]);
        let store = open_store(&paths);
        assert_eq!(store.get_skill("atomic-skill").unwrap().unwrap().version, 2);
        assert!(paths
            .data_dir
            .join("skills/atomic-skill/v1/SKILL.md")
            .is_file());
        assert!(paths
            .data_dir
            .join("skills/atomic-skill/v2/SKILL.md")
            .is_file());
    }

    #[test]
    fn failed_commit_cleanup_is_serialized_with_concurrent_retry() {
        let (_tree, paths) = paths();
        let store_a = open_store(&paths);
        let store_b = open_store(&paths);
        let mut staged_a = staged(&paths, "failed-commit");
        staged_a.source = "simulated-commit-failure".into();
        let staged_b = staged(&paths, "commit-winner");
        std::fs::write(staged_b.root.join("SKILL.md"), "winner owns version one\n").unwrap();
        let connection = Connection::open(paths.data_dir.join("formless.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE commit_failure_parent(id TEXT PRIMARY KEY);
                 CREATE TABLE commit_failure_child(
                   parent_id TEXT NOT NULL REFERENCES commit_failure_parent(id)
                     DEFERRABLE INITIALLY DEFERRED
                 );
                 CREATE TRIGGER fail_one_skill_commit AFTER INSERT ON skill_versions
                 WHEN (SELECT source FROM skills WHERE id=NEW.skill_id)
                      = 'simulated-commit-failure'
                 BEGIN
                   INSERT INTO commit_failure_child(parent_id) VALUES('missing');
                 END;",
            )
            .unwrap();
        drop(connection);

        let paths_a = paths.clone();
        let (cleanup_started_tx, cleanup_started_rx) = mpsc::channel();
        let (release_cleanup_tx, release_cleanup_rx) = mpsc::channel();
        let (retry_started_tx, retry_started_rx) = mpsc::channel();
        let first = std::thread::spawn(move || {
            commit_with_copy_and_cleanup_hook(
                &paths_a,
                &store_a,
                &staged_a,
                "test",
                copy_dir,
                || {
                    cleanup_started_tx.send(()).unwrap();
                    let _ = release_cleanup_rx.recv_timeout(Duration::from_secs(10));
                },
            )
        });
        let cleanup_reached = cleanup_started_rx
            .recv_timeout(Duration::from_secs(5))
            .is_ok();

        let paths_b = paths.clone();
        let retry = std::thread::spawn(move || {
            retry_started_tx.send(()).unwrap();
            commit_with_copy(&paths_b, &store_b, &staged_b, "test", copy_dir)
        });
        let retry_started = retry_started_rx
            .recv_timeout(Duration::from_secs(5))
            .is_ok();
        let per_skill_lock_held = matches!(
            ProfileLock::try_skill_install(&paths, "atomic-skill"),
            Ok(None)
        );

        let release_sent = release_cleanup_tx.send(());
        let first_result = first.join();
        let retry_result = retry.join();

        assert!(cleanup_reached, "failed COMMIT did not reach cleanup");
        assert!(
            retry_started,
            "retry did not start while cleanup was paused"
        );
        assert!(release_sent.is_ok(), "cleanup barrier was not released");
        assert!(
            per_skill_lock_held,
            "per-Skill lock was not held through cleanup"
        );
        let error = first_result
            .expect("failed install thread panicked")
            .unwrap_err();
        assert!(error.to_string().contains("FOREIGN KEY constraint failed"));
        let winner = retry_result.expect("retry thread panicked").unwrap();
        assert_eq!(winner.version, 1);
        assert_eq!(
            std::fs::read_to_string(paths.data_dir.join("skills/atomic-skill/v1/SKILL.md"))
                .unwrap(),
            "winner owns version one\n"
        );
        let store = open_store(&paths);
        assert_eq!(store.get_skill("atomic-skill").unwrap().unwrap().version, 1);
    }
}
