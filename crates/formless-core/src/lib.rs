//! # Unsafe code inventory
//!
//! The following modules cross native API boundaries.
//!
//! - `win_pipe` builds owner-only descriptors and reads the process token.
//!   `daemon` creates named pipes, detaches processes and checks the effective UID.
//!   `logs` redirects standard streams and handles platform console resources.
//!   On Windows it uses `SetFileInformationByHandle` to remove a log name
//!   with extended disposition or to rename it and mark it for deletion on close.
//! - `local_harness/pi` checks executable access and supervises child processes.
//!   `mcp` sets the Linux parent-death signal before exec. `topic_orchestrator`
//!   signals a child process group. `service` looks up the Unix account and
//!   `url_opener` invokes the Windows shell.
//! - `artifact_delete`, `artifact_delete_windows_directory`, `attachment_access`,
//!   `paths`, `profile_lock` and `user_commands` use native directory, file
//!   identity, descriptor and ownership APIs. `pipeline_output` and
//!   `pipeline_output_windows` handle output permissions.
//! - `review_file_io`, `review_file_windows`, `review_journal`,
//!   `review_retained_windows`, `review_unix_metadata` and `review_windows_namespace`
//!   check file identity and metadata, preserve attributes, and publish reviewed files.
//! - `forecast_snapshot` and `forecast_snapshot_macos` read SQLite files through
//!   the native VFS and check platform locking behavior.
//! - `housekeeping` queries the space available on a snapshot's volume.
//!
//! Test-only sites:
//!
//! - `storage::statement_counts` installs and removes the SQLite trace callback.
//!   `forecast_snapshot_tests` exercises the SQLite VFS.
//! - `artifact_delete_tests` and `artifact_delete_windows_tests` use native
//!   filesystem fixtures. `run_files_windows` sets a fixture's DACL.
//! - `local_harness/opencode_tests` and `topic_orchestrator_tests` check child
//!   processes. `tests/mcp` sets a Unix signal disposition, probes process
//!   liveness and terminates fixture processes on Unix and Windows.
//! - `tests/prepared_file_search` and `tests/storage_perf` instrument the system
//!   allocator. `tests/windows_pipe` inspects the pipe DACL.

pub mod anthropic;
mod approval_preview;
mod artifact_delete;
mod artifact_text;
pub mod artifacts;
mod attachment_access;
mod audit_cursor;
pub mod auth;
pub mod backup_verification;
mod budget;
pub mod bundle_json;
mod canvas;
pub mod capability;
pub mod config;
pub mod daemon;
pub mod descriptions;
pub mod diff;
pub mod docs;
pub mod dupes;
pub mod errors;
pub mod files;
pub mod forecast;
mod frontmatter;
pub mod fuzzy;
mod hook_grants;
pub mod hooks;
pub mod housekeeping;
pub mod hunk_review;
pub mod import_url;
mod invocation_progress;
pub mod jobs;
pub mod local_harness;
pub mod local_servers;
pub mod logs;
mod main_topic_suggestions;
pub mod mcp;
pub mod mcp_auth;
pub mod mcp_catalog;
mod mcp_log;
mod mcp_prompt;
pub mod memory;
mod model_test_cache;
pub mod namer;
mod office_documents;
pub mod onboarding;
pub mod optimiser;
mod optimiser_statistics;
pub mod path_scope;
pub mod paths;
mod photo_metadata;
pub mod pipeline;
mod pipeline_budget;
mod pipeline_policy;
pub mod presets;
mod probe_policy;
pub mod profile_lock;
pub mod profile_setup;
pub mod profile_transfer;
pub mod provenance;
pub mod provider;
mod rate_limits;
pub(crate) mod registry_impact;
pub mod relay;
mod relay_buffers;
mod relay_input;
pub mod relay_preflight;
pub mod restore_references;
mod review_file_io;
mod review_journal;
mod review_retained;
mod review_unix_metadata;
#[cfg(windows)]
mod review_windows_namespace;
pub mod routing;
mod routing_observation;
pub mod routing_policy;
mod routing_recorder;
mod routing_task_observation;
pub mod runs;
pub mod schema_compatibility;
pub mod scripts;
pub mod secrets;
mod sensitive_reads;
pub mod service;
pub mod session_import;
pub mod setup_draft;
pub mod skills;
pub mod storage;
pub mod success_rate;
mod summary_search;
pub mod tokens;
pub mod tool_compatibility;
pub mod tools;
pub mod transcript;
pub mod url_opener;
pub mod user_commands;
pub mod webui;
#[cfg(windows)]
pub mod win_pipe;

pub use config::Config;
pub use paths::Paths;
pub use storage::Store;

#[cfg(test)]
#[path = "../tests/support/env.rs"]
mod credential_env;
