//! Correlate each source response with its exact registry entry and view.
//! Old daemons can ignore the selector and send all versions. Never show a
//! different version (especially a new current version) for an approval.
use super::*;

#[derive(Clone, PartialEq)]
pub(super) enum Review {
    Approval(String),
    Tool,
    Changes(i64),
    Module,
}

#[derive(Clone, PartialEq)]
pub(super) struct Source {
    review: Review,
    id: String,
    version: i64,
    serial: u64,
}

impl App {
    pub(super) fn inspect_source(&mut self, review: Review, id: String, version: i64) {
        let versions = RegistryVersions::Version(version);
        let request = if matches!(review, Review::Module) {
            Request::GetModule {
                id: id.clone(),
                versions,
            }
        } else {
            Request::GetTool {
                id: id.clone(),
                versions,
            }
        };
        self.source_serial = self.source_serial.wrapping_add(1);
        self.request(
            Pending::Source(Source {
                review,
                id,
                version,
                serial: self.source_serial,
            }),
            request,
        );
    }

    pub(super) fn show_source(&mut self, source: Source, result: serde_json::Value) {
        let Source {
            review,
            id,
            version,
            serial,
        } = source;
        if serial != self.source_serial || self.pager.is_some() {
            return;
        }
        let approval = self.approvals.front().or(self.promotions.front());
        let relevant = match &review {
            Review::Approval(approval_id) => approval.is_some_and(|a| {
                &a.approval_id == approval_id
                    && a.tool_id.as_ref() == Some(&id)
                    && a.version == version
            }),
            Review::Module => approval.is_none() && self.modules.iter().any(|m| m.id == id),
            Review::Tool | Review::Changes(_) => {
                approval.is_none()
                    && self.view == View::Tools
                    && self.selected_tool().is_some_and(|t| t.id == id)
                    && self.tool_detail.as_ref().is_some_and(|d| d.tool.id == id)
            }
        };
        if !relevant {
            return;
        }
        let (title, code) = if review == Review::Module {
            let body = serde_json::from_value::<ModuleDetail>(result)
                .ok()
                .filter(|d| d.module.id == id)
                .and_then(|d| {
                    d.versions
                        .into_iter()
                        .find(|v| v.version == version)
                        .map(|v| (format!("{} v{version} code", d.module.name), v.code))
                });
            let Some(body) = body else {
                self.notes
                    .push(format!("Module v{version} source unavailable"));
                return;
            };
            body
        } else {
            let body = serde_json::from_value::<ToolDetail>(result)
                .ok()
                .filter(|d| d.tool.id == id)
                .and_then(|d| {
                    d.versions
                        .into_iter()
                        .find(|v| v.version == version)
                        .map(|v| (d.tool.name, v))
                });
            let Some((name, selected)) = body else {
                self.notes
                    .push(format!("Tool v{version} source unavailable"));
                return;
            };
            if let Review::Changes(current) = review {
                let Some(cur) = self
                    .tool_detail
                    .as_ref()
                    .filter(|d| d.tool.current_version == current)
                    .and_then(|d| d.versions.iter().find(|v| v.version == current))
                else {
                    self.notes
                        .push("Current version changed; reopen history".into());
                    return;
                };
                (
                    format!("{name} changes v{version} → v{current}"),
                    formless_core::diff::version_diff(&selected, cur),
                )
            } else {
                (format!("{name} v{version} code"), selected.code)
            }
        };
        self.pager = Some(code_pager(
            &text::escape_approval_controls(&title),
            &text::escape_approval_controls(&code),
            self.color,
        ));
    }
}
