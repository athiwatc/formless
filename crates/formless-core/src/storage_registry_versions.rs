//! Registry history projections: filter at the indexed lookup, not after
//! decoding a potentially large history. No schema migration is needed.
use super::*;
use formless_protocol::{ModuleDetail, ModuleVersionInfo, RegistryVersionSummary};

fn tool_version_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ToolVersionInfo> {
    Ok(ToolVersionInfo {
        version: r.get(0)?,
        author: r.get(1)?,
        created_at: r.get(2)?,
        capabilities: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
        memory_mb: r.get::<_, i64>(4)? as u32,
        input_schema: r.get(5)?,
        output_schema: r.get(6)?,
        code: r.get(7)?,
    })
}

fn summary_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RegistryVersionSummary> {
    Ok(RegistryVersionSummary {
        version: r.get(0)?,
        author: r.get(1)?,
        created_at: r.get(2)?,
        size_bytes: r.get(3)?,
        calls: r.get(4)?,
        success_rate: r.get(5)?,
    })
}

impl Store {
    pub(crate) fn selected_tool_version(
        &self,
        id: &str,
        version: i64,
    ) -> Result<Option<ToolVersionInfo>> {
        Ok(self.ps("SELECT version,author,created_at,capabilities,memory_mb,input_schema,output_schema,code
                        FROM tool_versions WHERE tool_id=?1 AND version=?2")?
            .query_row(params![id, version], tool_version_row).optional()?)
    }

    pub(super) fn project_tool_versions(
        &self,
        tool: &ToolInfo,
        selection: RegistryVersions,
    ) -> Result<Vec<ToolVersionInfo>> {
        let version = match selection {
            RegistryVersions::All => {
                let mut stmt = self.ps("SELECT version,author,created_at,capabilities,memory_mb,input_schema,output_schema,code
                    FROM tool_versions WHERE tool_id=?1 ORDER BY version")?;
                let rows = stmt
                    .query_map([&tool.id], tool_version_row)?
                    .collect::<rusqlite::Result<_>>()?;
                return Ok(rows);
            }
            RegistryVersions::Summaries => return Ok(Vec::new()),
            RegistryVersions::Current | RegistryVersions::History => tool.current_version,
            RegistryVersions::Version(v) => v,
        };
        Ok(self
            .selected_tool_version(&tool.id, version)?
            .into_iter()
            .collect())
    }

    /// The agent's read_tool labels predate the interactive history UI.
    /// Do not aggregate invocations or read the other versions' source here.
    pub(crate) fn tool_version_labels(&self, id: &str) -> Result<Vec<(i64, String, String)>> {
        let mut stmt = self.ps(
            "SELECT version, author, created_at FROM tool_versions WHERE tool_id=?1 ORDER BY version",
        )?;
        let rows = stmt
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub(super) fn tool_version_summaries(&self, id: &str) -> Result<Vec<RegistryVersionSummary>> {
        // SQLite can read octet_length(column) from the record header without
        // pulling the source into memory. Match tool_metrics' denominator:
        // denied and cancelled calls count toward total, not success rate.
        let mut stmt = self.ps("WITH counts AS (
                SELECT version, COUNT(*) AS calls, SUM(status='success') AS successes,
                       SUM(status IN ('success','failure')) AS attempts
                FROM invocations WHERE tool_id=?1 GROUP BY version
             )
             SELECT v.version, v.author, v.created_at, octet_length(v.code),
                    COALESCE(c.calls,0), 1.0*c.successes/NULLIF(c.attempts,0)
             FROM tool_versions v LEFT JOIN counts c ON v.version=c.version
             WHERE v.tool_id=?1 ORDER BY v.version")?;
        let rows = stmt
            .query_map([id], summary_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub(crate) fn selected_module_version(
        &self,
        id: &str,
        version: i64,
    ) -> Result<Option<ModuleVersionInfo>> {
        Ok(self.ps("SELECT version,author,created_at,code FROM module_versions WHERE module_id=?1 AND version=?2")?
            .query_row(params![id, version], |r| Ok(ModuleVersionInfo {
                version: r.get(0)?,
                author: r.get(1)?,
                created_at: r.get(2)?,
                code: r.get(3)?,
            })).optional()?)
    }

    /// Select module source bodies at read time. An absent module returns
    /// None; an absent exact version leaves versions empty, never current.
    pub fn module_detail_for(
        &self,
        id: &str,
        selection: RegistryVersions,
    ) -> Result<Option<ModuleDetail>> {
        let Some(module) = self.find_module(id)? else {
            return Ok(None);
        };
        let versions = self.project_module_versions(&module, selection)?;
        if matches!(selection, RegistryVersions::Version(_)) {
            // Source selection doesn't need to scan dependent Tools.
            return Ok(Some(ModuleDetail {
                module,
                current_source_missing: false,
                versions,
                version_summaries: Vec::new(),
                used_by: Vec::new(),
                description_review: Default::default(),
                description_reviews: Vec::new(),
            }));
        }
        let version_summaries = if matches!(
            selection,
            RegistryVersions::History | RegistryVersions::Summaries
        ) {
            self.module_version_summaries(&module.id)?
        } else {
            Vec::new()
        };
        let mut used_by = self.module_dependents(&module.name)?;
        used_by.sort();
        // Summaries omit all bodies. Only the absence of the current version
        // from both the requested source and the saved inventory signals loss.
        let current_source_missing = !versions.iter().any(|v| v.version == module.current_version)
            && !version_summaries
                .iter()
                .any(|v| v.version == module.current_version);
        Ok(Some(ModuleDetail {
            current_source_missing,
            description_review: crate::descriptions::screen(&module.description),
            description_reviews: self.description_reviews(
                Some("module"),
                Some(&module.name),
                20,
            )?,
            module,
            versions,
            version_summaries,
            used_by,
        }))
    }

    fn project_module_versions(
        &self,
        module: &ModuleInfo,
        selection: RegistryVersions,
    ) -> Result<Vec<ModuleVersionInfo>> {
        let version = match selection {
            RegistryVersions::All => {
                return Ok(self
                    .module_versions(&module.id)?
                    .into_iter()
                    .map(|(version, code, author, created_at)| ModuleVersionInfo {
                        version,
                        author,
                        created_at,
                        code,
                    })
                    .collect())
            }
            RegistryVersions::Summaries => return Ok(Vec::new()),
            RegistryVersions::Current | RegistryVersions::History => module.current_version,
            RegistryVersions::Version(v) => v,
        };
        Ok(self
            .selected_module_version(&module.id, version)?
            .into_iter()
            .collect())
    }

    fn module_version_summaries(&self, id: &str) -> Result<Vec<RegistryVersionSummary>> {
        let mut stmt = self.ps(
            "SELECT version, author, created_at, octet_length(code), NULL, NULL
             FROM module_versions WHERE module_id=?1 ORDER BY version",
        )?;
        let rows = stmt
            .query_map([id], summary_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }
}
