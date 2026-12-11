//! Skills (SPEC §7.10): SKILL.md parsing, installs from a folder, a zip and
//! git, versioning, trust (installed disabled) and safe file reads.

mod common;

use formless_core::skills::{install, parse_skill_md, read_file, script_flags, validate_name};
use formless_core::{Paths, Store};

struct Fixture(std::path::PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_paths(tag: &str) -> (Fixture, Paths) {
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let base = std::env::temp_dir().join(format!("fl-{tag}-{short}"));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&base).unwrap();
    let paths = Paths {
        data_dir: base.join("d"),
        config_dir: base.join("c"),
        profile: format!("test-{tag}-{short}"),
    };
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    (Fixture(base), paths)
}

fn write_skill(dir: &std::path::Path, name: &str, body: &str) {
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: >\n  Turn spreadsheets into\n  tidy reports.\n---\n\n{body}\n"),
    )
    .unwrap();
    std::fs::write(dir.join("reference.md"), "extra notes").unwrap();
    std::fs::write(dir.join("scripts/run"), b"#!\n").unwrap();
    std::fs::write(dir.join("bin/fake-elf"), b"\x7fELF").unwrap();
}

#[cfg(unix)]
fn mark_inert_file_executable(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_mode(permissions.mode() | 0o100);
    std::fs::set_permissions(path, permissions).unwrap();
}

#[test]
fn skill_md_frontmatter_is_parsed_and_validated() {
    let m = parse_skill_md(
        "---\nname: pdf-tools\ndescription: \"Work with PDFs\"\nlicense: MIT\n---\n# Body\n",
    )
    .unwrap();
    assert_eq!(
        (m.name.as_str(), m.description.as_str(), m.body.as_str()),
        ("pdf-tools", "Work with PDFs", "# Body\n")
    );
    assert!(parse_skill_md("no frontmatter").is_err());
    assert!(parse_skill_md("---\nname: Bad Name\ndescription: x\n---\n").is_err());
    assert!(parse_skill_md("---anything\nname: ok\ndescription: x\n---\n").is_err());
    assert!(parse_skill_md("---\nname: ok\ndescription: x\n---anything\n").is_err());
    assert!(
        parse_skill_md("---\nname: ok\n---\nbody").is_err(),
        "description required"
    );
    let literal = parse_skill_md(
        "---\nname: pdf-tools\ndescription: |\n  before\n  ---\n  after\n---\n# Body",
    )
    .unwrap();
    assert_eq!(literal.description, "before\n---\nafter\n");
    assert_eq!(literal.body, "# Body");
}

#[test]
fn executable_skill_classifier_reports_content_and_metadata_reasons() {
    let (_fixture, paths) = temp_paths("skill-classifier");
    let root = paths.data_dir.join("classifier");
    std::fs::create_dir_all(&root).unwrap();
    for (name, bytes) in [
        ("run", b"#!\n".as_slice()),
        ("fake-elf", b"\x7fELF".as_slice()),
        ("fake-macho", b"\xfe\xed\xfa\xcf".as_slice()),
        ("fake-macho-fat64", b"\xca\xfe\xba\xbf".as_slice()),
        ("fake-macho-fat64-reverse", b"\xbf\xba\xfe\xca".as_slice()),
        ("fake-macho-fat32", b"\xca\xfe\xba\xbe".as_slice()),
        ("fake-macho-fat32-reverse", b"\xbe\xba\xfe\xca".as_slice()),
        ("fake-pe", b"MZ".as_slice()),
        ("fake-wasm", b"\0asm".as_slice()),
        (".sh", b"inert fixture data\n".as_slice()),
        ("Makefile", b"inert fixture data\n".as_slice()),
        ("hook.zsh", b"inert fixture data\n".as_slice()),
        ("hook.fish", b"inert fixture data\n".as_slice()),
        ("plugin.php", b"inert fixture data\n".as_slice()),
        ("task.lua", b"inert fixture data\n".as_slice()),
        ("app.exe", b"inert fixture data\n".as_slice()),
        ("archive.jar", b"inert fixture data\n".as_slice()),
        ("plain.txt", b"inert fixture data\n".as_slice()),
    ] {
        std::fs::write(root.join(name), bytes).unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = root.join("mode.txt");
        std::fs::write(&path, b"inert fixture data\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    let files = formless_core::skills::files(&root).unwrap();
    let flags = script_flags(&root, &files).unwrap();
    let reasons = |path: &str| {
        flags
            .iter()
            .find(|flag| flag.path == path)
            .unwrap_or_else(|| panic!("missing flag for {path}"))
            .reasons
            .clone()
    };
    assert_eq!(
        reasons("run"),
        vec!["shebang header on first line".to_string()]
    );
    assert_eq!(reasons("fake-elf"), vec!["ELF magic".to_string()]);
    assert_eq!(
        reasons("fake-macho"),
        vec!["Mach-O native binary magic".to_string()]
    );
    assert_eq!(
        reasons("fake-macho-fat64"),
        vec!["Mach-O 64-bit universal signature (CAFEBABF)".to_string()]
    );
    assert_eq!(
        reasons("fake-macho-fat64-reverse"),
        vec!["Mach-O 64-bit universal signature (reverse CAFEBABF)".to_string()]
    );
    assert_eq!(
        reasons("fake-macho-fat32"),
        vec!["CAFEBABE signature (Mach-O universal or Java class)".to_string()]
    );
    assert_eq!(
        reasons("fake-macho-fat32-reverse"),
        vec!["Mach-O universal binary signature (reverse CAFEBABE)".to_string()]
    );
    assert_eq!(
        reasons("fake-pe"),
        vec!["DOS/PE signature (MZ)".to_string()]
    );
    assert_eq!(reasons("fake-wasm"), vec!["WebAssembly magic".to_string()]);
    assert_eq!(reasons("Makefile"), vec!["Makefile filename".to_string()]);
    for name in [
        ".sh",
        "hook.zsh",
        "hook.fish",
        "plugin.php",
        "task.lua",
        "app.exe",
        "archive.jar",
    ] {
        assert_eq!(
            reasons(name),
            vec![format!(
                "recognized executable/script extension (.{})",
                name.rsplit('.').next().unwrap()
            )]
        );
    }
    assert!(flags.iter().all(|flag| flag.path != "plain.txt"));
    #[cfg(unix)]
    assert_eq!(
        reasons("mode.txt"),
        vec!["executable permission bits".to_string()]
    );
}

#[test]
fn skill_scalar_quotes_follow_yaml_semantics() {
    for (value, expected) in [
        (r#"say "hello""#, r#"say "hello""#),
        (r#"hi" there"#, r#"hi" there"#),
        ("users'", "users'"),
        (r#""Work with PDFs""#, "Work with PDFs"),
        (r#""say \"hi\"""#, r#"say "hi""#),
        (r#""C:\\work\\file""#, r"C:\work\file"),
        ("'It''s useful'", "It's useful"),
        ("'\"hello\"'", "\"hello\""),
    ] {
        let source = format!("---\nname: pdf-tools\ndescription: {value}\n---\n# Body\n");
        let meta = parse_skill_md(&source).unwrap();
        assert_eq!(meta.description, expected, "{value}");
        assert_eq!(meta.body, "# Body\n");
    }
    assert!(parse_skill_md("---\nname: pdf-tools\ndescription: \"hi\" there\n---\n").is_err());
    let meta = parse_skill_md(
        "---\nname: pdf-tools\ndescription: |-\n  \"literal quoted block\"\n---\nBody",
    )
    .unwrap();
    assert_eq!(meta.description, "\"literal quoted block\"");
}

#[test]
fn skill_frontmatter_follows_yaml_scalar_semantics() {
    for (indicator, expected) in [
        ("|", "First\nSecond\n"),
        ("|-", "First\nSecond"),
        ("|+", "First\nSecond\n"),
        ("|2", "First\nSecond\n"),
        ("|2-", "First\nSecond"),
        ("|-2", "First\nSecond"),
        ("|+2", "First\nSecond\n"),
        ("|2+", "First\nSecond\n"),
        (">", "First Second\n"),
        (">-", "First Second"),
        (">+", "First Second\n"),
        ("> # note", "First Second\n"),
        (">2-", "First Second"),
        (">-2", "First Second"),
        (">+2", "First Second\n"),
        (">2+", "First Second\n"),
    ] {
        let source =
            format!("---\nname: pdf-tools\ndescription: {indicator}\n  First\n  Second\n---\nBody");
        assert_eq!(
            parse_skill_md(&source).unwrap().description,
            expected,
            "{indicator}"
        );
    }
    let kept =
        parse_skill_md("---\nname: pdf-tools\ndescription: |+\n  First\n\n---\nBody").unwrap();
    assert_eq!(kept.description, "First\n\n");
    let folded_kept =
        parse_skill_md("---\nname: pdf-tools\ndescription: >+\n  First\n\n---\nBody").unwrap();
    assert_eq!(folded_kept.description, "First\n\n");

    let plain = parse_skill_md(
        "---\nname: pdf-tools\ndescription: Work with PDFs\n  across multiple lines.\n---\nBody",
    )
    .unwrap();
    assert_eq!(plain.description, "Work with PDFs across multiple lines.");

    let escaped =
        parse_skill_md("---\nname: pdf-tools\ndescription: \"Say: \\\"hi\\\"\\nnext\"\n---\nBody")
            .unwrap();
    assert_eq!(escaped.description, "Say: \"hi\"\nnext");
    let yaml_escape =
        parse_skill_md("---\nname: pdf-tools\ndescription: \"Letter: \\x41\"\n---\nBody").unwrap();
    assert_eq!(yaml_escape.description, "Letter: A");

    let crlf =
        parse_skill_md("---\r\nname: pdf-tools\r\ndescription: CRLF fences\r\n---\r\n# Body\r\n")
            .unwrap();
    assert_eq!(crlf.description, "CRLF fences");
    assert_eq!(crlf.body, "# Body\r\n");

    let quoted_colon_key = parse_skill_md(
        "---\n':anything': ignored\nname: pdf-tools\ndescription: quoted key\n---\nBody",
    )
    .unwrap();
    assert_eq!(quoted_colon_key.name, "pdf-tools");

    let example = parse_skill_md(
        "---\nname: expense-report\ndescription: File and validate reports.\nlicense: Apache-2.0\ncompatibility: Requires python3\nmetadata:\n  author: example-org\n  version: \"2.1\"\nallowed-tools: Bash(git status:*)\n---\n# Expense reports",
    )
    .unwrap();
    assert_eq!(example.name, "expense-report");
    assert_eq!(example.description, "File and validate reports.");
}

#[test]
fn skill_frontmatter_errors_name_duplicate_keys_and_source_lines() {
    for (key, line, source) in [
        (
            "name",
            3,
            "---\nname: first\nname: second\ndescription: d\n---\nBody",
        ),
        (
            "description",
            4,
            "---\nname: skill\ndescription: first\ndescription: second\n---\nBody",
        ),
        (
            "license",
            5,
            "---\nname: skill\ndescription: d\nlicense: MIT\nlicense: Apache-2.0\n---\nBody",
        ),
    ] {
        let error = parse_skill_md(source).unwrap_err().to_string();
        assert!(
            error.contains(&format!("duplicate frontmatter key '{key}'")),
            "{error}"
        );
        assert!(error.contains(&format!("on line {line}")), "{error}");
    }

    let error = parse_skill_md(
        "---\nname: skill\ndescription: \"first line\nlicense: scalar text\ncontinues\"\nlicense: MIT\nlicense: Apache-2.0\n---\nBody",
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("duplicate frontmatter key 'license'"),
        "{error}"
    );
    assert!(error.contains("on line 7"), "{error}");

    let error = parse_skill_md("---\nname: skill\ndescription: [unterminated\n---\nBody")
        .unwrap_err()
        .to_string();
    assert!(error.contains("on line 3"), "{error}");
}

#[test]
fn skill_frontmatter_field_errors_include_source_lines() {
    for (source, line) in [
        ("---\nname: Bad Name\ndescription: d\n---\nBody", 2),
        ("---\nname: skill\ndescription: \"\"\n---\nBody", 3),
        ("---\ndescription: d\n---\nBody", 3),
        ("---\nname: skill\n---\nBody", 3),
        ("---\nname: 42\ndescription: d\n---\nBody", 2),
        ("---\nname: true\ndescription: d\n---\nBody", 2),
        ("---\nname: null\ndescription: d\n---\nBody", 2),
        ("---\nname: skill\ndescription: 42\n---\nBody", 3),
        ("---\nname: skill\ndescription: false\n---\nBody", 3),
        ("---\nname: skill\ndescription: null\n---\nBody", 3),
    ] {
        let error = parse_skill_md(source).unwrap_err().to_string();
        assert!(error.contains(&format!("line {line}")), "{error}");
    }

    let too_long = format!(
        "---\nname: skill\ndescription: {}\n---\nBody",
        "d".repeat(1025)
    );
    let error = parse_skill_md(&too_long).unwrap_err().to_string();
    assert!(error.contains("line 3"), "{error}");

    let indented =
        parse_skill_md("---\n# Root comment\n  name: skill\n  description: d\n---\nBody").unwrap();
    assert_eq!(indented.name, "skill");
    let error =
        parse_skill_md("---\n# Root comment\n  name: Bad Name\n  description: d\n---\nBody")
            .unwrap_err()
            .to_string();
    assert!(error.contains("on line 3"), "{error}");
}

#[test]
fn skill_names_follow_agent_skills_rules_and_match_source_directory() {
    for name in ["-leading", "trailing-", "double--hyphen"] {
        assert!(validate_name(name).is_err(), "{name}");
    }
    for name in ["pdf-tools", "a", "a-1"] {
        validate_name(name).unwrap();
    }
    let too_long = "d".repeat(1025);
    assert!(parse_skill_md(&format!(
        "---\nname: skill\ndescription: {too_long}\n---\nBody"
    ))
    .is_err());

    let (_fixture, paths) = temp_paths("skill-name-directory");
    let store = Store::open(&paths.db_file()).unwrap();
    let src = paths.data_dir.join("src/directory-name");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("SKILL.md"),
        "---\nname: metadata-name\ndescription: d\n---\nBody",
    )
    .unwrap();
    let error = install(&paths, &store, src.to_str().unwrap(), None, None, "user")
        .unwrap_err()
        .to_string();
    assert!(error.contains("metadata-name"), "{error}");
    assert!(error.contains("directory-name"), "{error}");
    assert!(store.list_skills().unwrap().is_empty());

    let text = "---\nname: metadata-name\ndescription: d\n---\nBody";
    let info = formless_core::skills::install_text(&paths, &store, text, "auto", "auto").unwrap();
    assert_eq!(info.name, "metadata-name");

    let bundle = formless_core::skills::export(&store, "metadata-name").unwrap();
    let (_other_fixture, other_paths) = temp_paths("skill-name-bundle");
    let other_store = Store::open(&other_paths.db_file()).unwrap();
    let staged = formless_core::skills::prepare_bundle(&other_paths, &bundle).unwrap();
    let imported =
        formless_core::skills::commit(&other_paths, &other_store, &staged, "import").unwrap();
    assert_eq!(imported.name, "metadata-name");
}

#[test]
fn skill_scalar_comments_leave_quoted_hashes_and_block_content_intact() {
    for (value, expected) in [
        ("Work with PDFs # annotation", "Work with PDFs"),
        (r#""Work with PDFs" # annotation"#, "Work with PDFs"),
        ("'It''s # useful' # annotation", "It's # useful"),
        (r#""Say \"hi\" # text" # annotation"#, "Say \"hi\" # text"),
        (
            "https://example.test/#anchor # annotation",
            "https://example.test/#anchor",
        ),
        ("C# helpers # annotation", "C# helpers"),
        ("Bob's notes # annotation", "Bob's notes"),
        (
            "|- # header annotation\n  literal # content",
            "literal # content",
        ),
    ] {
        let source=format!("---\n# name: ignored\nname: 'pdf-tools' # primary\ndescription: {value}\n---\n# Body # unchanged\n");
        let meta = parse_skill_md(&source).unwrap();
        assert_eq!(meta.name, "pdf-tools");
        assert_eq!(meta.description, expected, "{value}");
        assert_eq!(meta.body, "# Body # unchanged\n");
    }
}

#[test]
fn skill_scalar_metadata_survives_disabled_installation() {
    let (_fixture, paths) = temp_paths("skill-scalars");
    let store = Store::open(&paths.db_file()).unwrap();
    let src = paths.data_dir.join("src/pdf-tools");
    std::fs::create_dir_all(&src).unwrap();
    let source="---\nname: pdf-tools # primary\ndescription: \"say \\\"hi\\\"\" # annotation\n---\n# Body\n";
    std::fs::write(src.join("SKILL.md"), source).unwrap();
    let installed = install(&paths, &store, src.to_str().unwrap(), None, None, "user").unwrap();
    assert_eq!(installed.description, "say \"hi\"");
    assert!(!installed.enabled);
    let saved = store.get_skill("pdf-tools").unwrap().unwrap();
    assert_eq!(saved.description, "say \"hi\"");
    assert!(!saved.enabled);
}

#[test]
fn skills_install_from_folder_zip_and_git_and_version() {
    let (_fixture, paths) = temp_paths("skills");
    let store = Store::open(&paths.db_file()).unwrap();
    let src = paths.data_dir.join("src/report-writer");
    write_skill(&src, "report-writer", "Step 1: read the sheet.");
    #[cfg(unix)]
    {
        let mode_file = src.join("folder-mode.txt");
        std::fs::write(&mode_file, b"inert permission fixture\n").unwrap();
        mark_inert_file_executable(&mode_file);
    }

    let v1 = install(&paths, &store, src.to_str().unwrap(), None, None, "user").unwrap();
    assert_eq!(
        (v1.version, v1.enabled, v1.has_scripts),
        (1, false, true),
        "installed disabled"
    );
    assert_eq!(v1.description, "Turn spreadsheets into tidy reports.");
    #[cfg(unix)]
    {
        assert!(v1.script_flags.iter().any(|flag| {
            flag.path == "folder-mode.txt"
                && flag
                    .reasons
                    .iter()
                    .any(|reason| reason == "executable permission bits")
        }));
        let installed = paths
            .data_dir
            .join("skills/report-writer/v1/folder-mode.txt");
        use std::os::unix::fs::PermissionsExt;
        assert_ne!(
            std::fs::metadata(installed).unwrap().permissions().mode() & 0o111,
            0
        );
    }
    store.set_skill_enabled("report-writer", true).unwrap();
    assert_eq!(
        read_file(&store, "report-writer", "reference.md").unwrap(),
        "extra notes"
    );
    assert!(
        read_file(&store, "report-writer", "../../../../etc/hosts").is_err(),
        "no escaping the folder"
    );

    // A zip that wraps the skill in a folder: a new version, disabled again.
    write_skill(&src, "report-writer", "Step 1: read the sheet carefully.");
    let zip = paths.data_dir.join("report.zip");
    let report = paths.data_dir.join("src/report-writer");
    let mut entries = Vec::new();
    for rel in formless_core::skills::files(&report).unwrap() {
        entries.push((
            format!("report-writer/{rel}"),
            std::fs::read(report.join(&rel)).unwrap(),
        ));
    }
    write_zip(&zip, &entries);
    let v2 = install(&paths, &store, zip.to_str().unwrap(), None, None, "user").unwrap();
    assert_eq!((v2.version, v2.enabled), (2, false));
    assert_eq!(
        read_file(&store, "report-writer", "SKILL.md").unwrap(),
        std::fs::read_to_string(src.join("SKILL.md")).unwrap(),
        "zip install must contain the updated version's actual files"
    );
    let mismatched_entries = entries
        .iter()
        .map(|(path, bytes)| {
            (
                path.replacen("report-writer/", "wrong-wrapper/", 1),
                bytes.clone(),
            )
        })
        .collect::<Vec<_>>();
    let mismatched_zip = paths.data_dir.join("mismatched.zip");
    write_zip(&mismatched_zip, &mismatched_entries);
    let error = install(
        &paths,
        &store,
        mismatched_zip.to_str().unwrap(),
        None,
        None,
        "user",
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("report-writer"), "{error}");
    assert!(error.contains("wrong-wrapper"), "{error}");
    assert_eq!(
        store.get_skill("report-writer").unwrap().unwrap().version,
        2
    );

    // git (a local bare repo stands in for a URL), with a subdir.
    let repo = paths.data_dir.join("work");
    write_skill(&repo.join("skills/git-skill"), "git-skill", "From git.");
    write_skill(
        &repo.join("skills/wrong-directory"),
        "git-skill",
        "Wrong directory.",
    );
    write_skill(
        &repo.join("container/nested-skill"),
        "nested-skill",
        "From a nested directory.",
    );
    #[cfg(unix)]
    {
        let mode_file = repo.join("skills/git-skill/git-mode.txt");
        std::fs::write(&mode_file, b"inert permission fixture\n").unwrap();
        mark_inert_file_executable(&mode_file);
    }
    let git = |args: &[&str], dir: &std::path::Path| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} in {}: {}\nstdout: {}\nstderr: {}",
            dir.display(),
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q"], &repo);
    git(
        &["-c", "user.email=t@t", "-c", "user.name=t", "add", "."],
        &repo,
    );
    git(
        &[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-qm",
            "skill",
        ],
        &repo,
    );
    let bare = paths.data_dir.join("skills-repo.git");
    git(
        &[
            "clone",
            "-q",
            "--bare",
            repo.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
        &paths.data_dir,
    );
    // A local path always copies working files, including .git directories.
    // An explicit file URL requests Git cloning; uppercase also exercises the
    // real normalized transport lookup without a remote/network dependency.
    let source = reqwest::Url::from_directory_path(&bare)
        .unwrap()
        .to_string()
        .replacen("file:", "FILE:", 1);
    let g = install(
        &paths,
        &store,
        &source,
        Some("skills/git-skill"),
        None,
        "user",
    )
    .unwrap();
    assert_eq!(g.name, "git-skill");
    assert_eq!(g.source, source);
    assert_eq!((g.version, g.enabled, g.has_scripts), (1, false, true));
    #[cfg(unix)]
    {
        assert!(g.script_flags.iter().any(|flag| {
            flag.path == "git-mode.txt"
                && flag
                    .reasons
                    .iter()
                    .any(|reason| reason == "executable permission bits")
        }));
        let installed = paths.data_dir.join("skills/git-skill/v1/git-mode.txt");
        use std::os::unix::fs::PermissionsExt;
        assert_ne!(
            std::fs::metadata(installed).unwrap().permissions().mode() & 0o111,
            0
        );
    }
    assert_eq!(
        read_file(&store, "git-skill", "reference.md").unwrap(),
        "extra notes"
    );
    assert_eq!(
        read_file(&store, "git-skill", "scripts/run").unwrap(),
        "#!\n"
    );
    let nested = install(&paths, &store, &source, Some("container"), None, "user").unwrap();
    assert_eq!(nested.name, "nested-skill");
    let error = install(
        &paths,
        &store,
        &source,
        Some("skills/wrong-directory"),
        None,
        "user",
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("git-skill"), "{error}");
    assert!(error.contains("wrong-directory"), "{error}");
    assert_eq!(store.list_skills().unwrap().len(), 3);
    // Removing deletes rows; files are the caller's to delete.
    assert!(!store.remove_skill("git-skill").unwrap().is_empty());
    assert!(store.get_skill("git-skill").unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn skills_are_managed_through_the_daemon() {
    use formless_protocol::Request;
    use std::sync::Arc;
    let (_fixture, paths) = temp_paths("skillsd");
    formless_core::Config::default().save(&paths).unwrap();
    let src = paths.data_dir.join("src/note-taker");
    write_skill(&src, "note-taker", "Write notes.");
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let info = daemon
        .handle(Request::AddSkill {
            source: src.to_string_lossy().into(),
            subdir: None,
            git_ref: None,
        })
        .await
        .unwrap();
    assert_eq!(
        (info["name"].as_str(), info["enabled"].as_bool()),
        (Some("note-taker"), Some(false))
    );
    assert_eq!(info["has_scripts"], true);
    assert_eq!(
        info["script_flags"],
        serde_json::json!([
            {"path":"bin/fake-elf","reasons":["ELF magic"]},
            {"path":"scripts/run","reasons":["shebang header on first line"]}
        ])
    );
    std::fs::write(
        paths.data_dir.join("skills/note-taker/v1/SKILL.md"),
        "---\nname: note-taker\ndescription: \"hi\" there\n---\nWrite notes.\n",
    )
    .unwrap();
    let got = daemon
        .handle(Request::GetSkill {
            name: "note-taker".into(),
        })
        .await
        .unwrap();
    assert_eq!(got["body"], "Write notes.\n");
    assert_eq!(
        got["files"],
        serde_json::json!(["SKILL.md", "bin/fake-elf", "reference.md", "scripts/run"])
    );
    assert_eq!(got["script_flags"], info["script_flags"]);
    daemon
        .handle(Request::SetSkillEnabled {
            name: "note-taker".into(),
            enabled: true,
        })
        .await
        .unwrap();
    let list = daemon.handle(Request::ListSkills).await.unwrap();
    assert_eq!(list[0]["enabled"], true);
    assert_eq!(list[0]["script_flags"], info["script_flags"]);
    std::fs::remove_dir_all(paths.data_dir.join("skills/note-taker/v1")).unwrap();
    let list_without_files = daemon.handle(Request::ListSkills).await.unwrap();
    assert_eq!(list_without_files.as_array().unwrap().len(), 1);
    assert_eq!(list_without_files[0]["has_scripts"], true);
    assert!(list_without_files[0]["script_classification_error"]
        .as_str()
        .unwrap()
        .contains("classification is unavailable"));
    daemon
        .handle(Request::RemoveSkill {
            name: "note-taker".into(),
        })
        .await
        .unwrap();
    assert!(
        !paths.data_dir.join("skills/note-taker").exists(),
        "files deleted"
    );
    assert_eq!(
        daemon.handle(Request::ListSkills).await.unwrap(),
        serde_json::json!([])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_agent_loads_enabled_skills() {
    use std::sync::Arc;
    let (_fixture, paths) = temp_paths("loadskill");
    formless_core::Config::default().save(&paths).unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    let src = paths.data_dir.join("src/report-writer");
    write_skill(&src, "report-writer", "Step 1: read the sheet.");
    #[cfg(unix)]
    mark_inert_file_executable(&src.join("SKILL.md"));
    let info = install(&paths, &store, src.to_str().unwrap(), None, None, "user").unwrap();
    let session = store.create_session(None).unwrap().id;
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let call = |name: &'static str, args: serde_json::Value| {
        let (d, s) = (daemon.clone(), session.clone());
        async move { d.call_tool_direct(&s, name, args).await }
    };
    let off = call("load_skill", serde_json::json!({"name": "report-writer"})).await;
    assert!(
        off.contains("no enabled skill"),
        "disabled skills stay closed: {off}"
    );
    store.set_skill_enabled("report-writer", true).unwrap();
    std::fs::write(
        paths.data_dir.join("skills/report-writer/v1/SKILL.md"),
        "---\nname: report-writer\ndescription: \"hi\" there\n---\nStep 1: read the sheet.\n",
    )
    .unwrap();
    let loaded: serde_json::Value = serde_json::from_str(
        &call("load_skill", serde_json::json!({"name": "report-writer"})).await,
    )
    .unwrap();
    assert_eq!(loaded["instructions"], "Step 1: read the sheet.\n");
    assert_eq!(
        loaded["files"],
        serde_json::json!(["bin/fake-elf", "reference.md", "scripts/run"])
    );
    assert_eq!(store.get_skill("report-writer").unwrap().unwrap().loads, 1);
    // Bundled scripts are listed with how (not) to run them.
    #[cfg(unix)]
    let expected_paths = ["SKILL.md", "bin/fake-elf", "scripts/run"];
    #[cfg(not(unix))]
    let expected_paths = ["bin/fake-elf", "scripts/run"];
    assert_eq!(loaded["scripts"], serde_json::json!(expected_paths));
    assert_eq!(
        loaded["script_flags"],
        serde_json::to_value(&info.script_flags).unwrap()
    );
    assert!(loaded["scripts_note"]
        .as_str()
        .unwrap()
        .contains("never runs them on the host"));
    assert!(loaded["scripts_note"]
        .as_str()
        .unwrap()
        .contains("ELF magic"));
    let file = call(
        "read_skill_file",
        serde_json::json!({"name": "report-writer", "path": "reference.md"}),
    )
    .await;
    assert_eq!(file, "extra notes");
    let found: serde_json::Value = serde_json::from_str(
        &call(
            "find_tools",
            serde_json::json!({"query": "spreadsheets reports"}),
        )
        .await,
    )
    .unwrap();
    assert_eq!(found["skills"][0]["name"], "report-writer");
    let before_manual = store.get_skill("report-writer").unwrap().unwrap();
    // The user loads it by hand: a note in the chat, counted as a load.
    daemon
        .handle(formless_protocol::Request::LoadSkill {
            session_id: session.clone(),
            name: "report-writer".into(),
            args: Some("Q3 sheet".into()),
        })
        .await
        .unwrap();
    let note = store
        .list_messages(&session)
        .unwrap()
        .into_iter()
        .rev()
        .find(|m| m.role == "system-note")
        .unwrap();
    assert!(
        note.content.contains("Step 1: read the sheet.")
            && note.content.contains("Arguments: Q3 sheet")
    );
    assert!(note.content.contains("ELF magic") && note.content.contains("shebang header"));
    let after_manual = store.get_skill("report-writer").unwrap().unwrap();
    assert_eq!(after_manual.loads, 2);
    assert_eq!(after_manual.runs, before_manual.runs);
    let original = formless_protocol::Request::LoadSkill {
        session_id: "missing-session".into(),
        name: "report-writer".into(),
        args: None,
    };
    assert!(daemon
        .handle(original)
        .await
        .unwrap_err()
        .to_string()
        .contains("session not found"));
    assert_eq!(store.get_skill("report-writer").unwrap().unwrap().loads, 2);
    store.set_skill_enabled("report-writer", false).unwrap();
    for (name, message) in [
        ("report-writer", "disabled"),
        ("missing-skill", "no skill named"),
    ] {
        let error = daemon
            .handle(formless_protocol::Request::LoadSkill {
                session_id: session.clone(),
                name: name.into(),
                args: None,
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains(message));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn revocations_reach_only_sessions_with_affected_snapshots() {
    use std::sync::Arc;

    let (_fixture, paths) = temp_paths("revocations");
    formless_core::Config::default().save(&paths).unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    let src = paths.data_dir.join("src/revocable-skill");
    write_skill(&src, "revocable-skill", "Follow the local fixture steps.");
    install(&paths, &store, src.to_str().unwrap(), None, None, "user").unwrap();
    store.set_skill_enabled("revocable-skill", true).unwrap();

    let session_a = store.create_session(None).unwrap().id;
    let session_b = store.create_session(None).unwrap().id;
    let (memory, _) = store
        .add_memory(
            "Use tabs in local fixtures",
            "global",
            "user",
            Some(&session_a),
        )
        .unwrap();
    let (forgotten_memory, _) = store
        .add_memory(
            "Keep fixture output concise",
            "global",
            "user",
            Some(&session_a),
        )
        .unwrap();
    let skill = store.get_skill("revocable-skill").unwrap().unwrap();
    let memories = store.list_memories().unwrap();
    let snapshot_a = format!(
        "Skills\n{}{}",
        skill.description,
        formless_core::memory::prompt_block(&memories)
    );
    let snapshot_b = "Untouched Session snapshot".to_string();
    store
        .set_session_system_prompt(&session_a, &snapshot_a)
        .unwrap();
    store
        .set_session_system_prompt(&session_b, &snapshot_b)
        .unwrap();

    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    daemon
        .handle(formless_protocol::Request::LoadSkill {
            session_id: session_a.clone(),
            name: "revocable-skill".into(),
            args: None,
        })
        .await
        .unwrap();

    let inherited = store.fork_session(&session_a, None, None).unwrap().unwrap();
    let prefix = store
        .fork_session(&session_a, None, Some(0))
        .unwrap()
        .unwrap();
    assert_eq!(
        store.get_skill("revocable-skill").unwrap().unwrap().loads,
        1
    );
    let db = rusqlite::Connection::open(paths.db_file()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER abort_revocation BEFORE INSERT ON session_revocations
        BEGIN SELECT RAISE(ABORT, 'fixture revocation write failed'); END;",
    )
    .unwrap();
    assert!(daemon
        .handle(formless_protocol::Request::SetSkillEnabled {
            name: "revocable-skill".into(),
            enabled: false,
        })
        .await
        .is_err());
    assert!(store.get_skill("revocable-skill").unwrap().unwrap().enabled);
    assert!(store.session_revocations(&session_a).unwrap().is_empty());
    db.execute_batch("DROP TRIGGER abort_revocation").unwrap();

    let disabled_skill = daemon
        .handle(formless_protocol::Request::SetSkillEnabled {
            name: "revocable-skill".into(),
            enabled: false,
        })
        .await
        .unwrap();
    assert_eq!(disabled_skill["sessions_notified"], 2);
    assert!(!store.session_revocations(&inherited.id).unwrap().is_empty());
    assert!(store.session_revocations(&prefix.id).unwrap().is_empty());
    assert!(disabled_skill["confirmation"]
        .as_str()
        .unwrap()
        .contains("2 active Sessions now"));

    let edited_memory = daemon
        .handle(formless_protocol::Request::UpsertMemory {
            id: Some(memory.id.clone()),
            text: Some("Use spaces in local fixtures".into()),
            scope: None,
            enabled: None,
        })
        .await
        .unwrap();
    assert_eq!(edited_memory["sessions_notified"], 1);
    let disabled_memory = daemon
        .handle(formless_protocol::Request::UpsertMemory {
            id: None,
            text: Some("Use spaces in local fixtures".into()),
            scope: None,
            enabled: Some(false),
        })
        .await
        .unwrap();
    assert_eq!(disabled_memory["sessions_notified"], 1);
    let deleted_memory = daemon
        .handle(formless_protocol::Request::DeleteMemory {
            id: memory.id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(deleted_memory["sessions_notified"], 1);

    let forgotten = daemon
        .call_tool_direct(
            &session_a,
            "forget",
            serde_json::json!({"id": forgotten_memory.id}),
        )
        .await;
    assert!(forgotten.contains("\"sessions_notified\":1"), "{forgotten}");

    store.set_skill_enabled("revocable-skill", true).unwrap();
    let removed_skill = daemon
        .handle(formless_protocol::Request::RemoveSkill {
            name: "revocable-skill".into(),
        })
        .await
        .unwrap();
    assert_eq!(removed_skill["sessions_notified"], 2);

    let messages = store.list_messages(&session_a).unwrap();
    let notes: Vec<_> = messages
        .iter()
        .filter(|message| message.role == "system-note")
        .map(|message| message.content.as_str())
        .collect();
    assert!(notes.iter().any(|note| note.contains("disabled skill")));
    assert!(notes.iter().any(|note| note.contains("removed skill")));
    assert!(notes.iter().any(|note| note.contains("edited memory")));
    assert!(notes.iter().any(|note| note.contains("disabled memory")));
    assert!(notes.iter().any(|note| note.contains("removed memory")));
    assert_eq!(
        store.session_system_prompt(&session_a).unwrap().as_deref(),
        Some(snapshot_a.as_str())
    );
    assert_eq!(
        store.session_system_prompt(&session_b).unwrap().as_deref(),
        Some(snapshot_b.as_str())
    );
    assert!(store.list_messages(&session_b).unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn revocations_reach_provider_steps_and_survive_in_flight_compaction() {
    use formless_protocol::{Request, SendMode};
    use serde_json::{json, Value};

    let mut scenario = common::Scenario::new(0).await;
    let session_a = scenario.session.clone();
    let session_b = scenario.new_session();
    let (_fixture, source_paths) = temp_paths("revocation-provider");
    let source = source_paths.data_dir.join("src/revocable-skill");
    write_skill(
        &source,
        "revocable-skill",
        "Follow the local fixture steps.",
    );
    scenario
        .daemon
        .handle(Request::AddSkill {
            source: source.to_string_lossy().into_owned(),
            subdir: None,
            git_ref: None,
        })
        .await
        .unwrap();
    scenario
        .daemon
        .handle(Request::SetSkillEnabled {
            name: "revocable-skill".into(),
            enabled: true,
        })
        .await
        .unwrap();
    scenario
        .daemon
        .handle(Request::LoadSkill {
            session_id: session_a.clone(),
            name: "revocable-skill".into(),
            args: None,
        })
        .await
        .unwrap();

    let remembered = scenario
        .daemon
        .call_tool_direct(
            &session_a,
            "remember",
            json!({"text":"Use concise steps in local revocation fixtures"}),
        )
        .await;
    let memory_id = serde_json::from_str::<Value>(&remembered).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let skill = scenario
        .store
        .get_skill("revocable-skill")
        .unwrap()
        .unwrap();
    let memories = scenario.store.list_memories().unwrap();
    let snapshot_a = format!(
        "Skills\n{}{}",
        skill.description,
        formless_core::memory::prompt_block(&memories)
    );
    let snapshot_b = "Untouched Session snapshot".to_string();
    scenario
        .store
        .set_session_system_prompt(&session_a, &snapshot_a)
        .unwrap();
    scenario
        .store
        .set_session_system_prompt(&session_b, &snapshot_b)
        .unwrap();

    let active_run = scenario
        .send(
            &session_a,
            "Continue the local fixture task.",
            SendMode::Send,
        )
        .await;
    let in_flight_step = scenario.next_call().await;
    let disabled = scenario
        .daemon
        .handle(Request::SetSkillEnabled {
            name: "revocable-skill".into(),
            enabled: false,
        })
        .await
        .unwrap();
    let deleted = scenario
        .daemon
        .handle(Request::DeleteMemory {
            id: memory_id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(disabled["sessions_notified"], 1);
    assert_eq!(deleted["sessions_notified"], 1);

    in_flight_step.tool_call("find_tools", json!({"query":"revocation fixture"}));
    let next_step = scenario.next_call().await;
    let next_step_body = next_step.body.to_string();
    assert!(
        next_step_body.contains("The user disabled skill"),
        "{next_step_body}"
    );
    assert!(
        next_step_body.contains("revocable-skill"),
        "{next_step_body}"
    );
    assert!(next_step_body.contains(&format!("removed memory [{memory_id}]")));
    assert!(
        next_step_body.contains("find_tools"),
        "the tool step remains in the request"
    );
    next_step.text("I will ignore the revoked guidance.");
    scenario.finish(&session_a, &active_run).await;

    let new_run = scenario
        .send(&session_a, "Continue after the revocation.", SendMode::Send)
        .await;
    let new_run_call = scenario.next_call().await;
    let new_run_body = new_run_call.body.to_string();
    assert!(
        new_run_body.contains("The user disabled skill"),
        "{new_run_body}"
    );
    assert!(new_run_body.contains("revocable-skill"), "{new_run_body}");
    assert!(new_run_body.contains(&format!("removed memory [{memory_id}]")));
    new_run_call.text("The revocations remain in effect.");
    scenario.finish(&session_a, &new_run).await;

    let other_run = scenario
        .send(&session_b, "Start an unrelated task.", SendMode::Send)
        .await;
    let other_call = scenario.next_call().await;
    let other_body = other_call.body.to_string();
    assert!(!other_body.contains("The user disabled skill"));
    assert!(!other_body.contains(&format!("removed memory [{memory_id}]")));
    other_call.text("The untouched session is unchanged.");
    scenario.finish(&session_b, &other_run).await;
    assert_eq!(
        scenario
            .store
            .session_system_prompt(&session_b)
            .unwrap()
            .as_deref(),
        Some(snapshot_b.as_str())
    );

    let second_memory = scenario
        .daemon
        .call_tool_direct(
            &session_a,
            "remember",
            json!({"text":"Keep a stable second local fixture"}),
        )
        .await;
    let second_memory_id = serde_json::from_str::<Value>(&second_memory).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let snapshot_a_with_second_memory = format!("{snapshot_a}\n[{second_memory_id}]");
    scenario
        .store
        .set_session_system_prompt(&session_a, &snapshot_a_with_second_memory)
        .unwrap();

    let compact_daemon = scenario.daemon.clone();
    let compact_session = session_a.clone();
    let compaction = tokio::spawn(async move {
        compact_daemon
            .handle(Request::CompactSession {
                session_id: compact_session,
                focus: Some("the revocation instructions".into()),
            })
            .await
    });
    let compaction_call = scenario.next_call().await;
    let compaction_body = compaction_call.body.to_string();
    assert!(compaction_body.contains("The user disabled skill"));
    assert!(compaction_body.contains(&format!("removed memory [{memory_id}]")));

    let deleted_during_compaction = scenario
        .daemon
        .handle(Request::DeleteMemory {
            id: second_memory_id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(deleted_during_compaction["sessions_notified"], 1);
    let retained_summary = format!(
        "Earlier revocations: The user disabled skill \"revocable-skill\"; The user removed memory [{memory_id}]"
    );
    compaction_call.text(&retained_summary);
    assert_eq!(compaction.await.unwrap().unwrap()["started"], true);
    let (_, compacted_through) = scenario.wait_for_checkpoint(&session_a).await;
    let during_compaction_note = scenario
        .store
        .list_messages(&session_a)
        .unwrap()
        .into_iter()
        .find(|message| {
            message.role == "system-note" && message.content.contains(&second_memory_id)
        })
        .expect("revocation during compaction remains in the transcript");
    assert!(during_compaction_note.seq > compacted_through);

    let after_compaction_run = scenario
        .send(&session_a, "Continue after compaction.", SendMode::Send)
        .await;
    let after_compaction_call = scenario.next_call().await;
    let after_compaction_body = after_compaction_call.body.to_string();
    assert!(after_compaction_body.contains("The user disabled skill"));
    assert!(after_compaction_body.contains(&format!("removed memory [{second_memory_id}]")));
    after_compaction_call.text("The compaction retained the revocations.");
    scenario.finish(&session_a, &after_compaction_run).await;
    assert_eq!(
        scenario
            .store
            .session_system_prompt(&session_b)
            .unwrap()
            .as_deref(),
        Some(snapshot_b.as_str())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn forget_revocation_does_not_split_tool_call_from_result() {
    use formless_protocol::SendMode;
    use serde_json::json;

    let mut scenario = common::Scenario::new(0).await;
    let session_id = scenario.session.clone();
    let stale_guidance = "Always use the frozen archival procedure.";
    let (memory, _) = scenario
        .store
        .add_memory(stale_guidance, "global", "user", Some(&session_id))
        .unwrap();
    scenario
        .store
        .set_session_system_prompt(
            &session_id,
            &format!("Frozen guidance: [{}] {stale_guidance}", memory.id),
        )
        .unwrap();

    let run_id = scenario
        .send(&session_id, "Forget the saved guidance.", SendMode::Send)
        .await;
    let forget_call = scenario.next_call().await;
    forget_call.tool_call("forget", json!({"id": memory.id}));
    let after_forget = scenario.next_call().await;
    let messages = after_forget.body["messages"].as_array().unwrap().clone();
    let forget_index = messages
        .iter()
        .position(|message| {
            message["role"] == "assistant"
                && message["tool_calls"].as_array().is_some_and(|calls| {
                    calls
                        .iter()
                        .any(|call| call["function"]["name"] == "forget")
                })
        })
        .unwrap();
    let call_id = messages[forget_index]["tool_calls"][0]["id"]
        .as_str()
        .unwrap();
    let adjacent_tool_result = messages.get(forget_index + 1).is_some_and(|message| {
        message["role"] == "tool" && message["tool_call_id"].as_str() == Some(call_id)
    });
    let ui_notice_persisted = scenario
        .store
        .list_messages(&session_id)
        .unwrap()
        .iter()
        .any(|message| message.role == "system-note" && message.content.contains(&memory.id));
    let messages_dump = format!("{messages:?}");

    after_forget.text("The saved guidance has been removed.");
    scenario.finish(&session_id, &run_id).await;

    assert!(
        adjacent_tool_result,
        "revocation inserted a non-tool message between the assistant tool call and its result: {messages_dump}"
    );
    assert!(
        ui_notice_persisted,
        "revocation notice remains visible in the transcript"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn revocation_overlay_survives_edit_retry_and_fork() {
    use formless_protocol::{Request, SendMode};

    let mut scenario = common::Scenario::new(0).await;
    let session_id = scenario.session.clone();
    let stale_guidance = "Always use the frozen archival procedure.";
    let (memory, _) = scenario
        .store
        .add_memory(stale_guidance, "global", "user", Some(&session_id))
        .unwrap();
    let frozen_prompt = format!("Frozen guidance: [{}] {stale_guidance}", memory.id);
    scenario
        .store
        .set_session_system_prompt(&session_id, &frozen_prompt)
        .unwrap();

    let initial_run = scenario
        .send(&session_id, "Start a synthetic task.", SendMode::Send)
        .await;
    scenario.next_call().await.text("Initial answer.");
    scenario.finish(&session_id, &initial_run).await;
    let user_message_id = scenario
        .store
        .list_messages(&session_id)
        .unwrap()
        .into_iter()
        .find(|message| message.role == "user")
        .unwrap()
        .id;

    scenario
        .daemon
        .handle(Request::DeleteMemory {
            id: memory.id.clone(),
        })
        .await
        .unwrap();
    scenario
        .daemon
        .handle(Request::EditMessage {
            session_id: session_id.clone(),
            message_id: user_message_id,
            content: "Edit the synthetic task after revocation.".into(),
        })
        .await
        .unwrap();
    let note_was_truncated = !scenario
        .store
        .list_messages(&session_id)
        .unwrap()
        .iter()
        .any(|message| message.role == "system-note" && message.content.contains(&memory.id));
    let edit_call = scenario.next_call().await;
    let edit_system = edit_call.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "system")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    let overlay_survived_edit = edit_system.contains(&frozen_prompt)
        && edit_system.contains("Current user revocations")
        && edit_system.contains(&format!("removed memory [{}]", memory.id));
    edit_call.text("Edited answer.");
    let edit_run = scenario.store.last_run(&session_id).unwrap().unwrap().0;
    scenario.finish(&session_id, &edit_run).await;

    let retry_result = scenario
        .daemon
        .handle(Request::RetryRun {
            session_id: session_id.clone(),
            expected_run_id: Some(edit_run),
            model: None,
            keep_original: true,
        })
        .await
        .unwrap();
    let fork_id = retry_result["original_session"]
        .as_str()
        .unwrap()
        .to_string();
    let retry_call = scenario.next_call().await;
    let retry_system = retry_call.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "system")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    let overlay_survived_retry = retry_system.contains("Current user revocations")
        && retry_system.contains(&format!("removed memory [{}]", memory.id));
    retry_call.text("Retried answer.");
    let retry_run = scenario.store.last_run(&session_id).unwrap().unwrap().0;
    scenario.finish(&session_id, &retry_run).await;

    let fork_run = scenario
        .send(
            &fork_id,
            "Continue the original answer in its fork.",
            SendMode::Send,
        )
        .await;
    let fork_call = scenario.next_call().await;
    let fork_system = fork_call.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "system")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    let overlay_survived_fork = fork_system.contains("Current user revocations")
        && fork_system.contains(&format!("removed memory [{}]", memory.id));
    fork_call.text("The fork respects the revocation.");
    scenario.finish(&fork_id, &fork_run).await;

    assert!(
        note_was_truncated,
        "edit should remove the transcript notice"
    );
    assert!(
        overlay_survived_edit,
        "the system-level overlay should outrank the frozen prompt after edit; captured system message: {edit_system}"
    );
    assert!(
        overlay_survived_retry,
        "retry should keep the current Session overlay"
    );
    assert!(
        overlay_survived_fork,
        "retry's original-answer fork should inherit the overlay"
    );
    assert_eq!(
        scenario
            .store
            .session_system_prompt(&session_id)
            .unwrap()
            .as_deref(),
        Some(frozen_prompt.as_str()),
        "revocation must not rewrite the frozen snapshot"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reenabled_memory_clears_only_disabled_guidance_revocations() {
    use formless_protocol::{Request, SendMode};

    let mut scenario = common::Scenario::new(0).await;
    let session_id = scenario.session.clone();
    let (reenabled, _) = scenario
        .store
        .add_memory(
            "Current stable guidance.",
            "global",
            "user",
            Some(&session_id),
        )
        .unwrap();
    let (edited, _) = scenario
        .store
        .add_memory("Old edited guidance.", "global", "user", Some(&session_id))
        .unwrap();
    let frozen = format!(
        "Frozen guidance: [{}] Current stable guidance. [{}] Old edited guidance.",
        reenabled.id, edited.id
    );
    scenario
        .store
        .set_session_system_prompt(&session_id, &frozen)
        .unwrap();

    for request in [
        Request::UpsertMemory {
            id: Some(reenabled.id.clone()),
            text: None,
            scope: None,
            enabled: Some(false),
        },
        Request::UpsertMemory {
            id: Some(reenabled.id.clone()),
            text: None,
            scope: None,
            enabled: Some(true),
        },
        Request::UpsertMemory {
            id: Some(edited.id.clone()),
            text: None,
            scope: None,
            enabled: Some(false),
        },
        Request::UpsertMemory {
            id: Some(edited.id.clone()),
            text: Some("Latest edited guidance.".into()),
            scope: None,
            enabled: Some(true),
        },
        Request::UpsertMemory {
            id: Some(edited.id.clone()),
            text: None,
            scope: None,
            enabled: Some(true),
        },
    ] {
        scenario.daemon.handle(request).await.unwrap();
    }

    let run_id = scenario
        .send(&session_id, "Use the current guidance.", SendMode::Send)
        .await;
    let request = scenario.next_call().await;
    let system = request.body["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_string();
    request.text("Done.");
    scenario.finish(&session_id, &run_id).await;

    assert!(system.contains(&frozen));
    assert!(system.contains(&format!("memory [{}]", edited.id)));
    assert!(system.contains("Disregard the old version"));
    assert!(system.contains("if the current text appears after a natural prompt refresh when enabled, it may be followed."));
    assert!(
        !system.contains(&format!("The user disabled memory [{}]", reenabled.id)),
        "explicit re-enable should remove only the disable overlay"
    );
    assert!(
        !system.contains(&format!("The user disabled memory [{}]", edited.id)),
        "editing and re-enabling together should clear the prior disable overlay"
    );
    assert!(
        !system.contains("Current stable guidance. Disregard it"),
        "the re-enabled current guidance must not retain its disabled notice"
    );
}

#[test]
fn skill_reenable_clears_disable_overlay_through_shared_store_mutation() {
    let (_fixture, paths) = temp_paths("skill-reenable-overlay");
    let store = Store::open(&paths.db_file()).unwrap();
    let src = paths.data_dir.join("src/reviewed-skill");
    write_skill(&src, "reviewed-skill", "Reviewed skill guidance.");
    install(&paths, &store, src.to_str().unwrap(), None, None, "user").unwrap();
    let session = store.create_session(None).unwrap();
    store
        .add_session_revocation(
            &session.id,
            "skill:disabled:reviewed-skill",
            "The user disabled skill reviewed-skill.",
        )
        .unwrap();

    assert!(store.set_skill_enabled("reviewed-skill", false).unwrap());
    assert!(store
        .set_skill_enabled_by_user("reviewed-skill", true)
        .unwrap());
    assert!(store.session_revocations(&session.id).unwrap().is_empty());
}

#[test]
fn automatic_skill_replacement_preserves_user_disable_and_overlay() {
    use formless_core::skills::install_text;

    let (_fixture, paths) = temp_paths("auto-skill-disabled-replacement");
    let store = Store::open(&paths.db_file()).unwrap();
    let original = install_text(
        &paths,
        &store,
        "---\nname: auto-review\ndescription: \"Review generated reports.\"\n---\n# Auto review\nOld instructions.\n",
        "auto:run first",
        "auto",
    )
    .unwrap();
    assert!(original.enabled);
    let session = store.create_session(None).unwrap();
    assert!(store.set_skill_enabled("auto-review", false).unwrap());
    store
        .add_session_revocation(
            &session.id,
            "skill:disabled:auto-review",
            "The user disabled skill auto-review.",
        )
        .unwrap();

    let updated = install_text(
        &paths,
        &store,
        "---\nname: auto-review\ndescription: \"Review generated reports.\"\n---\n# Auto review\nNew instructions.\n",
        "auto:run second",
        "auto",
    )
    .unwrap();

    assert_eq!(updated.version, original.version + 1);
    assert!(!updated.enabled);
    assert_eq!(
        store.session_revocations(&session.id).unwrap(),
        vec![(
            "skill:disabled:auto-review".into(),
            "The user disabled skill auto-review.".into()
        )]
    );
}

#[test]
fn skills_export_and_import_bundles() {
    use base64::Engine;
    use formless_core::skills::{commit, export, prepare_bundle};
    let (_fixture, paths) = temp_paths("skbundle");
    let store = Store::open(&paths.db_file()).unwrap();
    let src = paths.data_dir.join("src/report-writer");
    write_skill(&src, "report-writer", "Step 1: read the sheet.");
    install(&paths, &store, src.to_str().unwrap(), None, None, "user").unwrap();
    store.set_skill_enabled("report-writer", true).unwrap();

    let bundle = export(&store, "report-writer").unwrap();
    assert_eq!(bundle["format"], "formless.skill/1");
    assert!(bundle.get("loads").is_none(), "no metrics in a bundle");

    // Into a fresh install: author import, disabled, same files.
    let (_other_fixture, other) = temp_paths("skbundle2");
    let store2 = Store::open(&other.db_file()).unwrap();
    let staged = prepare_bundle(&other, &bundle).unwrap();
    let info = commit(&other, &store2, &staged, "import").unwrap();
    assert_eq!(
        (info.version, info.enabled, info.has_scripts),
        (1, false, true)
    );
    assert_eq!(
        (info.author.as_str(), info.source.as_str()),
        ("import", "import")
    );
    assert_eq!(
        read_file(&store2, "report-writer", "scripts/run").unwrap(),
        "#!\n"
    );

    let mut invalid_bundle = bundle.clone();
    let skill_file = invalid_bundle["files"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|file| file["path"] == "SKILL.md")
        .unwrap();
    skill_file["content_b64"] = base64::engine::general_purpose::STANDARD
        .encode("---\nname: report-writer\ndescription: \"hi\" there\n---\nBody\n")
        .into();
    let error = prepare_bundle(&other, &invalid_bundle)
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("on line 3"), "{error}");

    // Paths that leave the folder are refused.
    let mut evil = bundle.clone();
    evil["files"][0]["path"] = "../escape.md".into();
    assert!(prepare_bundle(&other, &evil).is_err());
}

#[test]
fn distilled_skills_parse_and_install_as_auto() {
    use formless_core::skills::{distil_input, install_text, parse_distilled};
    let example = formless_core::skills::DISTIL_PROMPT
        .split_once("Reply with the SKILL.md only, in this exact form:\n")
        .unwrap()
        .1
        .split_once("\nRules:\n")
        .unwrap()
        .0;
    assert!(parse_skill_md(example).is_ok());
    assert!(parse_distilled("NONE").is_none());
    assert!(parse_distilled("Sure! here is a skill").is_none());
    let reply = "```markdown\n---\nname: csv-cleanup\ndescription: Clean a CSV before analysis.\n---\n# CSV cleanup\n## Steps\n1. Read it.\n```";
    let (meta, text) = parse_distilled(reply).unwrap();
    assert_eq!(meta.name, "csv-cleanup");
    assert!(text.starts_with("---\nname: csv-cleanup") && !text.contains("```"));

    let calls = vec![(
        "read_file".to_string(),
        "{\"path\":\"x\"}".to_string(),
        "success".to_string(),
    )];
    let input = distil_input("tidy the sheet", &calls, "done", &[]);
    assert!(input.contains("1. read_file [success]") && input.contains("(none)"));

    let (_fixture, paths) = temp_paths("autoskill");
    let store = Store::open(&paths.db_file()).unwrap();
    let info = install_text(&paths, &store, &text, "auto:run r1", "auto").unwrap();
    assert_eq!((info.author.as_str(), info.version), ("auto", 1));
    let again = install_text(&paths, &store, &text, "auto:run r2", "auto").unwrap();
    assert_eq!(again.version, 2, "a repeat becomes a new version");
}

#[test]
fn auto_skills_are_measured_and_retired() {
    use formless_core::skills::install_text;
    let (_fixture, paths) = temp_paths("retire");
    let store = Store::open(&paths.db_file()).unwrap();
    let md = |n: &str| format!("---\nname: {n}\ndescription: d\n---\nbody\n");
    install_text(&paths, &store, &md("idle-skill"), "auto", "auto").unwrap();
    install_text(&paths, &store, &md("bad-skill"), "auto", "auto").unwrap();
    install_text(&paths, &store, &md("user-skill"), "x", "user").unwrap();
    for n in ["idle-skill", "bad-skill", "user-skill"] {
        store.set_skill_enabled(n, true).unwrap();
    }
    // bad-skill: one of two finished Runs completed successfully.
    let session = store.create_session(None).unwrap().id;
    for status in ["completed", "failed"] {
        let run = store.create_run(&session).unwrap();
        store.set_run_status(&run, status).unwrap();
        store
            .record_skill_load("bad-skill", &session, &run)
            .unwrap();
        assert!(store.run_loaded_skill(&run).unwrap());
    }
    let bad = store.get_skill("bad-skill").unwrap().unwrap();
    assert_eq!((bad.loads, bad.runs, bad.runs_completed), (2, 2, 1));

    // Nothing is idle yet against an old cutoff; 50% < 60% retires bad-skill.
    let retired = store
        .retire_auto_skills(Some("2000-01-01T00:00:00+00:00"), 0.6, 2)
        .unwrap();
    assert_eq!(retired, vec!["bad-skill".to_string()]);
    let bad = store.get_skill("bad-skill").unwrap().unwrap();
    assert_eq!(
        bad.retire_reason.as_deref(),
        Some("unhelpful: 1 of 2 finished Runs that loaded it completed without follow-up")
    );
    // A cutoff in the future: idle-skill was never loaded; user skills are
    // never auto-retired.
    let retired = store
        .retire_auto_skills(Some("2999-01-01T00:00:00+00:00"), 0.0, 2)
        .unwrap();
    assert_eq!(retired, vec!["idle-skill".to_string()]);
    let idle = store.get_skill("idle-skill").unwrap().unwrap();
    assert!(idle.retired && !idle.enabled);
    assert!(idle.retire_reason.as_deref().unwrap().starts_with("unused"));
    // Retired skills are restorable.
    store.set_skill_enabled("idle-skill", true).unwrap();
    let restored = store.get_skill("idle-skill").unwrap().unwrap();
    assert!(!restored.retired && restored.retire_reason.is_none());
    let updated = install_text(&paths, &store, &md("bad-skill"), "auto", "auto").unwrap();
    assert_eq!(updated.version, 2);
    assert!(!updated.retired && updated.retire_reason.is_none());
}

#[test]
fn auto_skill_retirement_judges_finished_runs_and_counts_followups_as_failures() {
    use formless_core::skills::install_text;
    let (_fixture, paths) = temp_paths("retire-unfinished");
    let store = Store::open(&paths.db_file()).unwrap();
    let md = |n: &str| format!("---\nname: {n}\ndescription: d\n---\nbody\n");
    for name in ["mostly-unfinished", "too-few-finished", "unhelpful-mixed"] {
        install_text(&paths, &store, &md(name), "auto", "auto").unwrap();
        store.set_skill_enabled(name, true).unwrap();
    }
    let session = store.create_session(None).unwrap().id;
    for (name, statuses) in [
        (
            "mostly-unfinished",
            vec![
                ("completed", false),
                ("completed", false),
                ("completed", false),
                ("completed", false),
                ("completed", false),
                ("interrupted", false),
                ("interrupted", false),
                ("interrupted", false),
                ("interrupted", false),
                ("interrupted", false),
                ("running", false),
                ("paused", false),
                ("abandoned", false),
            ],
        ),
        (
            "too-few-finished",
            vec![
                ("failed", false),
                ("interrupted", false),
                ("interrupted", false),
                ("interrupted", false),
                ("interrupted", false),
                ("running", false),
            ],
        ),
        (
            "unhelpful-mixed",
            vec![
                ("completed", false),
                ("completed", true),
                ("failed", false),
                ("failed", false),
                ("failed", false),
                ("failed", false),
                ("interrupted", false),
                ("running", false),
                ("paused", false),
                ("abandoned", false),
            ],
        ),
    ] {
        for (status, corrective_followup) in statuses {
            let run = store.create_run(&session).unwrap();
            if status != "running" {
                store.set_run_status(&run, status).unwrap();
            }
            store.record_skill_load(name, &session, &run).unwrap();
            if corrective_followup {
                store.mark_last_run_followup(&session, "corrected").unwrap();
            }
        }
    }

    assert_eq!(
        store.retire_auto_skills(None, 0.5, 5).unwrap(),
        vec!["unhelpful-mixed".to_string()]
    );
    for name in ["mostly-unfinished", "too-few-finished"] {
        let skill = store.get_skill(name).unwrap().unwrap();
        assert!(!skill.retired, "{name} should remain active");
        assert!(skill.retire_reason.is_none());
    }
    let unhelpful = store.get_skill("unhelpful-mixed").unwrap().unwrap();
    assert!(unhelpful.retired && !unhelpful.enabled);
    assert_eq!(
        unhelpful.retire_reason.as_deref(),
        Some("unhelpful: 1 of 6 finished Runs that loaded it completed without follow-up")
    );
}

#[tokio::test]
async fn manual_loads_and_legacy_blank_run_ids_do_not_trigger_unhelpful_retirement() {
    use formless_core::skills::install_text;
    let (_fixture, paths) = temp_paths("manual-retire");
    let store = Store::open(&paths.db_file()).unwrap();
    let name = "manual-skill";
    install_text(
        &paths,
        &store,
        "---\nname: manual-skill\ndescription: d\n---\nbody\n",
        "auto",
        "auto",
    )
    .unwrap();
    store.set_skill_enabled(name, true).unwrap();
    let session = store.create_session(None).unwrap().id;
    let raw = rusqlite::Connection::open(paths.db_file()).unwrap();
    raw.execute(
        "INSERT INTO skill_loads(skill_id,session_id,run_id,created_at) SELECT id,?1,'','2000-01-01T00:00:00Z' FROM skills WHERE name=?2",
        rusqlite::params![session, name],
    ).unwrap();
    let daemon = std::sync::Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let load = || formless_protocol::Request::LoadSkill {
        session_id: session.clone(),
        name: name.into(),
        args: None,
    };
    assert_eq!(daemon.handle(load()).await.unwrap()["loaded"], name);
    let skill = store.get_skill(name).unwrap().unwrap();
    assert_eq!((skill.loads, skill.runs, skill.runs_completed), (2, 0, 0));
    assert!(store.retire_auto_skills(None, 0.9, 1).unwrap().is_empty());
    assert_eq!(
        raw.query_row(
            "SELECT COUNT(*) FROM skill_loads WHERE run_id IS NULL",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(
        store
            .retire_auto_skills(Some("2999-01-01T00:00:00Z"), 0.0, 1)
            .unwrap(),
        vec![name]
    );
    assert!(daemon
        .handle(load())
        .await
        .unwrap_err()
        .to_string()
        .contains("is retired"));
    assert_eq!(store.get_skill(name).unwrap().unwrap().loads, 2);
}

#[test]
fn run_tool_sequences_are_compared_across_sessions() {
    let (_fixture, paths) = temp_paths("toolseq");
    let store = Store::open(&paths.db_file()).unwrap();
    let caps = formless_runtime::Capabilities::parse(&[]).unwrap();
    let mut ids = Vec::new();
    for n in ["fetch_page", "summarize"] {
        let (t, v) = store
            .create_tool_version(
                n,
                "d",
                "{}",
                "{}",
                "function run(i){return i;}",
                &caps,
                64,
                "agent",
            )
            .unwrap();
        ids.push((t.id, v));
    }
    let run_in = |session: &str| {
        let run = store.create_run(session).unwrap();
        for (id, v) in &ids {
            store
                .start_invocation(id, *v, Some(session), Some(&run), None, "{}")
                .unwrap();
        }
        store.set_run_status(&run, "completed").unwrap();
        run
    };
    let (a, b) = (
        store.create_session(None).unwrap().id,
        store.create_session(None).unwrap().id,
    );
    let run_b = run_in(&b);
    let seq: Vec<String> = store
        .run_invocations(&run_b)
        .unwrap()
        .into_iter()
        .map(|(n, _, _)| n)
        .collect();
    assert_eq!(seq, ["fetch_page", "summarize"]);
    assert!(!store.tool_sequence_seen_elsewhere(&b, &seq).unwrap());
    run_in(&a);
    assert!(store.tool_sequence_seen_elsewhere(&b, &seq).unwrap());
}

/// A zip of `(name, bytes)` entries, deflated, written in-process.
fn write_zip(path: &std::path::Path, entries: &[(String, Vec<u8>)]) {
    use std::io::Write;
    let mut w = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, bytes) in entries {
        w.start_file(name.as_str(), opts).unwrap();
        w.write_all(bytes).unwrap();
    }
    w.finish().unwrap();
}

#[test]
fn zip_executable_metadata_is_flagged_without_changing_file_permissions() {
    use std::io::Write;
    let (_fixture, paths) = temp_paths("zip-executable-mode");
    let archive = paths.data_dir.join("inert.zip");
    let mut writer = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
    let skill_options = zip::write::SimpleFileOptions::default();
    writer.start_file("SKILL.md", skill_options).unwrap();
    writer
        .write_all(b"---\nname: zip-evidence\ndescription: inert fixture\n---\n\nInert.\n")
        .unwrap();
    let options = zip::write::SimpleFileOptions::default().unix_permissions(0o700);
    writer.start_file("metadata.txt", options).unwrap();
    writer.write_all(b"inert fixture data\n").unwrap();
    writer.finish().unwrap();

    let extracted = paths.data_dir.join("extracted");
    std::fs::create_dir_all(&extracted).unwrap();
    formless_core::skills::extract_zip(&archive, &extracted).unwrap();
    let files = formless_core::skills::files(&extracted).unwrap();
    assert!(script_flags(&extracted, &files).unwrap().is_empty());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(extracted.join("metadata.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111,
            0
        );
    }

    let store = Store::open(&paths.db_file()).unwrap();
    let info = install(
        &paths,
        &store,
        archive.to_str().unwrap(),
        None,
        None,
        "user",
    )
    .unwrap();
    let zip_flag = info
        .script_flags
        .iter()
        .find(|flag| flag.path == "metadata.txt")
        .unwrap();
    assert_eq!(
        zip_flag.reasons,
        vec!["executable permission bits in ZIP metadata".to_string()]
    );
    let installed = paths.data_dir.join("skills/zip-evidence/v1");
    let installed_files = formless_core::skills::files(&installed).unwrap();
    assert!(script_flags(&installed, &installed_files)
        .unwrap()
        .contains(zip_flag));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(installed.join("metadata.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111,
            0
        );
    }
}

/// Archives are extracted in-process with caps enforced while writing:
/// a zip bomb, too many entries, escaping paths and links are refused by
/// name and leave nothing behind (#856).
#[test]
fn hostile_skill_zips_are_refused_and_leave_nothing() {
    use std::io::Write;
    let (_fixture, paths) = temp_paths("zipbomb");
    let store = Store::open(&paths.db_file()).unwrap();
    let skill_md = b"---\nname: bomb\ndescription: d\n---\nbody".to_vec();
    let staging = paths.data_dir.join("skills/.staging");
    let refused = |zip: &std::path::Path, want: &str| {
        let err = install(&paths, &store, zip.to_str().unwrap(), None, None, "user")
            .err()
            .unwrap_or_else(|| panic!("{} installed", zip.display()));
        assert!(format!("{err:#}").contains(want), "{err:#}");
        let left = std::fs::read_dir(&staging).map(|d| d.count()).unwrap_or(0);
        assert_eq!(left, 0, "staging removed");
        assert!(store
            .list_skills()
            .unwrap()
            .iter()
            .all(|s| s.name != "bomb"));
    };

    // 11 MB of zeros compresses to a few KB.
    let bomb = paths.data_dir.join("bomb.zip");
    write_zip(
        &bomb,
        &[
            ("SKILL.md".into(), skill_md.clone()),
            ("zeros.bin".into(), vec![0u8; 11_000_000]),
        ],
    );
    assert!(std::fs::metadata(&bomb).unwrap().len() < 100_000);
    refused(&bomb, "more than 10 MB");

    let many = paths.data_dir.join("many.zip");
    let mut entries = vec![("SKILL.md".to_string(), skill_md.clone())];
    entries.extend((0..2001).map(|i| (format!("f{i}.txt"), Vec::new())));
    write_zip(&many, &entries);
    refused(&many, "at most 2000");

    let dots = paths.data_dir.join("dots.zip");
    write_zip(
        &dots,
        &[
            ("SKILL.md".into(), skill_md.clone()),
            ("../escape.txt".into(), b"x".to_vec()),
        ],
    );
    refused(&dots, "'../escape.txt' would be written outside");
    assert!(!paths.data_dir.join("skills/escape.txt").exists());

    let abs = paths.data_dir.join("abs.zip");
    write_zip(
        &abs,
        &[
            ("SKILL.md".into(), skill_md.clone()),
            ("/tmp/fl-abs-escape.txt".into(), b"x".to_vec()),
        ],
    );
    refused(&abs, "would be written outside");

    let link = paths.data_dir.join("link.zip");
    let mut w = zip::ZipWriter::new(std::fs::File::create(&link).unwrap());
    let opts = zip::write::SimpleFileOptions::default();
    w.start_file("SKILL.md", opts).unwrap();
    w.write_all(&skill_md).unwrap();
    w.add_symlink("hosts", "/etc/hosts", opts).unwrap();
    w.finish().unwrap();
    refused(&link, "'hosts' is a symbolic link");
}

#[test]
fn local_skill_directory_with_git_suffix_is_not_treated_as_a_git_url() {
    let (_fixture, paths) = temp_paths("skill-git-name");
    let store = Store::open(&paths.db_file()).unwrap();
    let src = paths.data_dir.join("vendor/notes.git");
    write_skill(&src, "git-named-folder", "Local working files.");
    // The directory is intentionally not a Git repository. Both spellings
    // must read its actual files rather than invoking clone.
    for source in [
        src.to_string_lossy().into_owned(),
        format!("{}/", src.display()),
    ] {
        let error = install(&paths, &store, &source, None, None, "user")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("does not match source directory 'notes.git'"),
            "{error}"
        );
    }
}
