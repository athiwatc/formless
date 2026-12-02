use anyhow::Result;
use formless_core::{
    session_import::{self, Source},
    Paths, Store,
};
use std::path::Path;

pub(crate) fn run(path: &Path, source: Source, dry_run: bool, profile: Option<&str>) -> Result<()> {
    let preview = session_import::read(path, source)?;
    let messages: usize = preview.chats.iter().map(|chat| chat.messages.len()).sum();
    let sessions = if dry_run || preview.chats.is_empty() {
        Vec::new()
    } else {
        let paths = Paths::resolve_read_only(profile)?;
        super::with_offline_profile_owner(&paths, || {
            let paths = Paths::resolve(profile)?;
            Store::open(&paths.db_file())?
                .import_chats(&format!("import:{}", source.name()), &preview.chats)
        })?
    };
    let action = if dry_run { "would import" } else { "imported" };
    println!(
        "{action} {} conversation(s), {messages} message(s); skipped {} conversation(s), {} message(s)",
        preview.chats.len(), preview.skipped_chats, preview.empty_messages + preview.abandoned_messages
    );
    if source == Source::Chatgpt {
        println!(
            "discarded {} abandoned branch(es) with {} message(s) (included in skipped messages)",
            preview.abandoned_branches, preview.abandoned_messages
        );
    }
    for session in sessions {
        println!("  {}", session.id);
    }
    Ok(())
}
