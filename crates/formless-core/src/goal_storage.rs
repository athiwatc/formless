use super::{now, Store};
use anyhow::{bail, Context, Result};
use formless_protocol::{GoalInfo, GoalSubtaskInfo};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};

#[cfg(test)]
pub(super) fn create_goal_schema_draft(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS goals (
           id TEXT PRIMARY KEY,
           title TEXT NOT NULL,
           acceptance_criteria TEXT NOT NULL DEFAULT '',
           status TEXT NOT NULL DEFAULT 'open' CHECK(status IN ('open','closed')),
           created_at TEXT NOT NULL,
           updated_at TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS goal_sessions (
           goal_id TEXT NOT NULL REFERENCES goals(id) ON DELETE CASCADE,
           session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
           linked_at TEXT NOT NULL,
           PRIMARY KEY(goal_id,session_id)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS idx_goal_sessions_session
           ON goal_sessions(session_id,goal_id);
         CREATE TABLE IF NOT EXISTS goal_jobs (
           goal_id TEXT NOT NULL REFERENCES goals(id) ON DELETE CASCADE,
           job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
           linked_at TEXT NOT NULL,
           PRIMARY KEY(goal_id,job_id)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS idx_goal_jobs_job ON goal_jobs(job_id,goal_id);
         CREATE TABLE IF NOT EXISTS goal_subtasks (
           id TEXT PRIMARY KEY,
           goal_id TEXT NOT NULL REFERENCES goals(id) ON DELETE CASCADE,
           title TEXT NOT NULL,
           status TEXT NOT NULL DEFAULT 'todo'
             CHECK(status IN ('todo','doing','blocked','done')),
           dependencies TEXT NOT NULL DEFAULT '[]',
           due_at TEXT,
           run_id TEXT,
           invocation_id TEXT,
           artifact_id TEXT,
           created_at TEXT NOT NULL,
           updated_at TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_goal_subtasks_goal
           ON goal_subtasks(goal_id,created_at,id);",
    )?;
    Ok(())
}

fn valid_text(name: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        bail!("{name} must not be empty");
    }
    Ok(())
}

fn validate_goal_status(status: &str) -> Result<()> {
    if !matches!(status, "open" | "closed") {
        bail!("goal status must be open or closed");
    }
    Ok(())
}

fn validate_subtask_status(status: &str) -> Result<()> {
    if !matches!(status, "todo" | "doing" | "blocked" | "done") {
        bail!("subtask status must be todo, doing, blocked, or done");
    }
    Ok(())
}

fn validate_due_at(due_at: Option<&str>) -> Result<()> {
    if let Some(value) = due_at.filter(|value| !value.is_empty()) {
        if chrono::DateTime::parse_from_rfc3339(value).is_err()
            && chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").is_err()
        {
            bail!("due_at must be an RFC 3339 timestamp or YYYY-MM-DD date");
        }
    }
    Ok(())
}

impl Store {
    fn goal_schema_available(&self) -> Result<bool> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type='table' AND name IN ('goals','goal_sessions','goal_jobs','goal_subtasks')",
            [],
            |row| row.get(0),
        )?;
        Ok(count == 4)
    }

    fn require_goal_schema(&self) -> Result<()> {
        if !self.goal_schema_available()? {
            bail!("Persistent Goals are unavailable on this database until a merged migration is assigned and released");
        }
        Ok(())
    }

    pub fn list_goals(
        &self,
        session_id: Option<&str>,
        include_closed: bool,
    ) -> Result<Vec<GoalInfo>> {
        if !self.goal_schema_available()? {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT g.id,g.title,g.acceptance_criteria,g.status,g.created_at,g.updated_at
             FROM goals g
             WHERE (?1 IS NULL OR
               EXISTS(SELECT 1 FROM goal_sessions gs
                      WHERE gs.goal_id=g.id AND gs.session_id=?1) OR
               EXISTS(SELECT 1 FROM goal_jobs gj JOIN jobs j ON j.id=gj.job_id
                      WHERE gj.goal_id=g.id AND
                        (j.session_id=?1 OR EXISTS(
                          SELECT 1 FROM job_runs jr
                          WHERE jr.job_id=j.id AND jr.session_id=?1))))
               AND (?2 OR g.status='open')
             ORDER BY g.created_at,g.id",
        )?;
        let rows = stmt
            .query_map(params![session_id, include_closed], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let current_topic = session_id.map(|id| self.goal_topic_scope(id)).transpose()?;
        let mut goals = Vec::new();
        for row in rows {
            if let Some(current_topic) = current_topic.as_ref() {
                if self.linked_goal_topic_scope(&row.0)?.as_ref() != Some(current_topic) {
                    continue;
                }
            }
            goals.push(self.load_goal(row)?);
        }
        Ok(goals)
    }

    pub fn get_goal(&self, id: &str) -> Result<Option<GoalInfo>> {
        if !self.goal_schema_available()? {
            return Ok(None);
        }
        let row = self
            .conn
            .query_row(
                "SELECT id,title,acceptance_criteria,status,created_at,updated_at
                 FROM goals WHERE id=?1",
                params![id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                },
            )
            .optional()?;
        row.map(|row| self.load_goal(row)).transpose()
    }

    fn load_goal(
        &self,
        (id, title, acceptance_criteria, status, created_at, updated_at): (
            String,
            String,
            String,
            String,
            String,
            String,
        ),
    ) -> Result<GoalInfo> {
        let mut subtasks_stmt = self.conn.prepare_cached(
            "SELECT id,goal_id,title,status,dependencies,due_at,run_id,invocation_id,artifact_id,
                    created_at,updated_at
             FROM goal_subtasks WHERE goal_id=?1 ORDER BY created_at,id",
        )?;
        let subtasks = subtasks_stmt
            .query_map(params![id], |row| {
                let encoded: String = row.get(4)?;
                let dependencies = serde_json::from_str(&encoded).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        encoded.len(),
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?;
                Ok(GoalSubtaskInfo {
                    id: row.get(0)?,
                    goal_id: row.get(1)?,
                    title: row.get(2)?,
                    status: row.get(3)?,
                    dependencies,
                    due_at: row.get(5)?,
                    run_id: row.get(6)?,
                    invocation_id: row.get(7)?,
                    artifact_id: row.get(8)?,
                    created_at: row.get(9)?,
                    updated_at: row.get(10)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let session_ids = self.list_goal_links("goal_sessions", "session_id", &id)?;
        let job_ids = self.list_goal_links("goal_jobs", "job_id", &id)?;
        Ok(GoalInfo {
            id,
            title,
            acceptance_criteria,
            status,
            subtasks,
            session_ids,
            job_ids,
            created_at,
            updated_at,
        })
    }

    fn list_goal_links(&self, table: &str, column: &str, goal_id: &str) -> Result<Vec<String>> {
        let sql = format!("SELECT {column} FROM {table} WHERE goal_id=?1 ORDER BY {column}");
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let links = stmt
            .query_map(params![goal_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(links)
    }

    fn goal_topic(&self, goal_id: &str) -> Result<HashSet<String>> {
        self.linked_goal_topic_scope(goal_id)?
            .context("Goal has no linked Session or its linked Sessions crossed Topic scopes")
    }

    fn linked_goal_topic_scope(&self, goal_id: &str) -> Result<Option<HashSet<String>>> {
        let session_ids = self.list_goal_links("goal_sessions", "session_id", goal_id)?;
        let mut expected: Option<HashSet<String>> = None;
        for session_id in session_ids {
            let topic = self.goal_topic_scope(&session_id)?;
            if let Some(known) = expected.as_ref() {
                if known != &topic {
                    return Ok(None);
                }
            }
            expected.get_or_insert(topic);
        }
        Ok(expected)
    }

    fn goal_topic_scope(&self, session_id: &str) -> Result<HashSet<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id FROM topics WHERE topic_session_id=?1
             UNION SELECT topic_id FROM topic_attempts WHERE conversation_session_id=?1",
        )?;
        let topics = stmt
            .query_map(params![session_id], |row| row.get(0))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        Ok(topics)
    }

    fn ensure_goal_session(&self, goal_id: &str, session_id: &str) -> Result<()> {
        let linked: bool = self.conn.query_row(
            "SELECT EXISTS(
               SELECT 1 FROM goal_sessions WHERE goal_id=?1 AND session_id=?2
               UNION ALL
               SELECT 1 FROM goal_jobs gj JOIN jobs j ON j.id=gj.job_id
               WHERE gj.goal_id=?1 AND (j.session_id=?2 OR EXISTS(
                 SELECT 1 FROM job_runs jr WHERE jr.job_id=j.id AND jr.session_id=?2)))",
            params![goal_id, session_id],
            |row| row.get(0),
        )?;
        if !linked {
            bail!("Goal is not explicitly linked to this Session");
        }
        let current_topic = self.goal_topic_scope(session_id)?;
        if self.linked_goal_topic_scope(goal_id)?.as_ref() != Some(&current_topic) {
            bail!("Goal is not available from a Session in a different Topic scope");
        }
        Ok(())
    }

    pub fn create_goal(
        &self,
        session_id: &str,
        title: &str,
        acceptance_criteria: &str,
    ) -> Result<GoalInfo> {
        self.require_goal_schema()?;
        valid_text("title", title)?;
        let created_at = now();
        let id = uuid::Uuid::new_v4().to_string();
        self.transaction(|store| {
            let exists: bool = store.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
                params![session_id],
                |row| row.get(0),
            )?;
            if !exists {
                bail!("Session not found");
            }
            store.conn.execute(
                "INSERT INTO goals(id,title,acceptance_criteria,status,created_at,updated_at)
                 VALUES(?1,?2,?3,'open',?4,?4)",
                params![id, title, acceptance_criteria, created_at],
            )?;
            store.conn.execute(
                "INSERT INTO goal_sessions(goal_id,session_id,linked_at) VALUES(?1,?2,?3)",
                params![id, session_id, created_at],
            )?;
            store
                .rewrites
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            store.get_goal(&id)?.context("Goal vanished after creation")
        })
    }

    pub fn update_goal(
        &self,
        session_id: Option<&str>,
        goal_id: &str,
        title: Option<&str>,
        acceptance_criteria: Option<&str>,
        status: Option<&str>,
    ) -> Result<GoalInfo> {
        self.require_goal_schema()?;
        if let Some(title) = title {
            valid_text("title", title)?;
        }
        if let Some(status) = status {
            validate_goal_status(status)?;
        }
        if title.is_none() && acceptance_criteria.is_none() && status.is_none() {
            bail!("provide a Goal title, acceptance criteria, or status to update");
        }
        self.transaction(|store| {
            if store.get_goal(goal_id)?.is_none() {
                bail!("Goal not found");
            }
            if let Some(session_id) = session_id {
                store.ensure_goal_session(goal_id, session_id)?;
            }
            store.conn.execute(
                "UPDATE goals SET title=COALESCE(?2,title),
                   acceptance_criteria=COALESCE(?3,acceptance_criteria),
                   status=COALESCE(?4,status),updated_at=?5 WHERE id=?1",
                params![goal_id, title, acceptance_criteria, status, now()],
            )?;
            store
                .rewrites
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            store
                .get_goal(goal_id)?
                .context("Goal vanished after update")
        })
    }

    pub fn link_goal_session(&self, goal_id: &str, session_id: &str) -> Result<GoalInfo> {
        self.require_goal_schema()?;
        self.transaction(|store| {
            if store.get_goal(goal_id)?.is_none() {
                bail!("Goal not found");
            }
            let exists: bool = store.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
                params![session_id],
                |row| row.get(0),
            )?;
            if !exists {
                bail!("Session not found");
            }
            let expected_topic = store.goal_topic(goal_id)?;
            let actual_topic = store.goal_topic_scope(session_id)?;
            if expected_topic != actual_topic {
                bail!("Goal links cannot cross Topic boundaries");
            }
            let inserted = store.conn.execute(
                "INSERT OR IGNORE INTO goal_sessions(goal_id,session_id,linked_at)
                 VALUES(?1,?2,?3)",
                params![goal_id, session_id, now()],
            )?;
            if inserted != 0 {
                store.conn.execute(
                    "UPDATE goals SET updated_at=?2 WHERE id=?1",
                    params![goal_id, now()],
                )?;
                store
                    .rewrites
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            store.get_goal(goal_id)?.context("Goal vanished after link")
        })
    }

    pub fn link_goal_job(&self, goal_id: &str, job_id: &str) -> Result<GoalInfo> {
        self.require_goal_schema()?;
        self.transaction(|store| {
            if store.get_goal(goal_id)?.is_none() {
                bail!("Goal not found");
            }
            let job_sessions = store
                .conn
                .query_row(
                    "SELECT session_id,source_session_id FROM jobs WHERE id=?1",
                    params![job_id],
                    |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, Option<String>>(1)?,
                        ))
                    },
                )
                .optional()?
                .context("Job not found")?;
            let expected_topic = store.goal_topic(goal_id)?;
            if job_sessions.0.is_none() && job_sessions.1.is_none() && !expected_topic.is_empty() {
                bail!("a Topic Goal requires its linked Job to have a Session in the same Topic");
            }
            for session_id in [job_sessions.0, job_sessions.1].into_iter().flatten() {
                let actual_topic = store.goal_topic_scope(&session_id)?;
                if expected_topic != actual_topic {
                    bail!("Goal links cannot cross Topic boundaries");
                }
            }
            let inserted = store.conn.execute(
                "INSERT OR IGNORE INTO goal_jobs(goal_id,job_id,linked_at) VALUES(?1,?2,?3)",
                params![goal_id, job_id, now()],
            )?;
            if inserted != 0 {
                store.conn.execute(
                    "UPDATE goals SET updated_at=?2 WHERE id=?1",
                    params![goal_id, now()],
                )?;
                store
                    .rewrites
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            store.get_goal(goal_id)?.context("Goal vanished after link")
        })
    }

    pub fn add_goal_subtask(
        &self,
        session_id: Option<&str>,
        goal_id: &str,
        title: &str,
        dependencies: &[String],
        due_at: Option<&str>,
    ) -> Result<GoalInfo> {
        self.require_goal_schema()?;
        valid_text("subtask title", title)?;
        validate_due_at(due_at)?;
        let id = uuid::Uuid::new_v4().to_string();
        self.transaction(|store| {
            if store.get_goal(goal_id)?.is_none() {
                bail!("Goal not found");
            }
            if let Some(session_id) = session_id {
                store.ensure_goal_session(goal_id, session_id)?;
            }
            store.validate_dependencies(goal_id, &id, dependencies)?;
            let timestamp = now();
            store.conn.execute(
                "INSERT INTO goal_subtasks(id,goal_id,title,status,dependencies,due_at,created_at,updated_at)
                 VALUES(?1,?2,?3,'todo',?4,?5,?6,?6)",
                params![id, goal_id, title, serde_json::to_string(dependencies)?,
                    due_at.filter(|value| !value.is_empty()), timestamp],
            )?;
            store.conn.execute(
                "UPDATE goals SET updated_at=?2 WHERE id=?1",
                params![goal_id, timestamp],
            )?;
            store.rewrites.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            store.get_goal(goal_id)?.context("Goal vanished after subtask creation")
        })
    }

    pub fn update_goal_subtask(
        &self,
        session_id: Option<&str>,
        subtask_id: &str,
        title: Option<&str>,
        status: Option<&str>,
        dependencies: Option<&[String]>,
        due_at: Option<&str>,
        run_id: Option<&str>,
        invocation_id: Option<&str>,
        artifact_id: Option<&str>,
    ) -> Result<GoalInfo> {
        self.require_goal_schema()?;
        if let Some(title) = title {
            valid_text("subtask title", title)?;
        }
        if let Some(status) = status {
            validate_subtask_status(status)?;
        }
        validate_due_at(due_at)?;
        if title.is_none()
            && status.is_none()
            && dependencies.is_none()
            && due_at.is_none()
            && run_id.is_none()
            && invocation_id.is_none()
            && artifact_id.is_none()
        {
            bail!("provide a subtask field to update");
        }
        self.transaction(|store| {
            let mut subtask = store
                .load_subtask(subtask_id)?
                .context("Subtask not found")?;
            if let Some(session_id) = session_id {
                store.ensure_goal_session(&subtask.goal_id, session_id)?;
            }
            if let Some(title) = title {
                subtask.title = title.to_string();
            }
            if let Some(status) = status {
                subtask.status = status.to_string();
            }
            if let Some(dependencies) = dependencies {
                subtask.dependencies = dependencies.to_vec();
            }
            store.validate_dependencies(&subtask.goal_id, &subtask.id, &subtask.dependencies)?;
            let update_due_at = due_at.is_some();
            let due_at = due_at.filter(|value| !value.is_empty());
            if let Some(run_id) = run_id.filter(|value| !value.is_empty()) {
                store.ensure_reference_linked(&subtask.goal_id, "runs", run_id)?;
                subtask.run_id = Some(run_id.to_string());
            } else if run_id.is_some() {
                subtask.run_id = None;
            }
            if let Some(invocation_id) = invocation_id.filter(|value| !value.is_empty()) {
                store.ensure_reference_linked(&subtask.goal_id, "invocations", invocation_id)?;
                subtask.invocation_id = Some(invocation_id.to_string());
            } else if invocation_id.is_some() {
                subtask.invocation_id = None;
            }
            if let Some(artifact_id) = artifact_id.filter(|value| !value.is_empty()) {
                store.ensure_reference_linked(&subtask.goal_id, "artifacts", artifact_id)?;
                subtask.artifact_id = Some(artifact_id.to_string());
            } else if artifact_id.is_some() {
                subtask.artifact_id = None;
            }
            let timestamp = now();
            store.conn.execute(
                "UPDATE goal_subtasks SET title=?2,status=?3,dependencies=?4,
                   due_at=CASE WHEN ?5 THEN ?6 ELSE due_at END,
                   run_id=?7,invocation_id=?8,artifact_id=?9,updated_at=?10 WHERE id=?1",
                params![
                    subtask.id,
                    subtask.title,
                    subtask.status,
                    serde_json::to_string(&subtask.dependencies)?,
                    update_due_at,
                    due_at,
                    subtask.run_id,
                    subtask.invocation_id,
                    subtask.artifact_id,
                    timestamp
                ],
            )?;
            store.conn.execute(
                "UPDATE goals SET updated_at=?2 WHERE id=?1",
                params![subtask.goal_id, timestamp],
            )?;
            store
                .rewrites
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            store
                .get_goal(&subtask.goal_id)?
                .context("Goal vanished after subtask update")
        })
    }

    fn load_subtask(&self, id: &str) -> Result<Option<GoalSubtaskInfo>> {
        let row = self
            .conn
            .query_row(
                "SELECT id,goal_id,title,status,dependencies,due_at,run_id,invocation_id,artifact_id,
                        created_at,updated_at FROM goal_subtasks WHERE id=?1",
                params![id],
                |row| {
                    let encoded: String = row.get(4)?;
                    let dependencies = serde_json::from_str(&encoded).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            encoded.len(),
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?;
                    Ok(GoalSubtaskInfo {
                        id: row.get(0)?,
                        goal_id: row.get(1)?,
                        title: row.get(2)?,
                        status: row.get(3)?,
                        dependencies,
                        due_at: row.get(5)?,
                        run_id: row.get(6)?,
                        invocation_id: row.get(7)?,
                        artifact_id: row.get(8)?,
                        created_at: row.get(9)?,
                        updated_at: row.get(10)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    fn validate_dependencies(
        &self,
        goal_id: &str,
        subtask_id: &str,
        dependencies: &[String],
    ) -> Result<()> {
        let mut edges = HashMap::<String, Vec<String>>::new();
        let mut stmt = self
            .conn
            .prepare_cached("SELECT id,goal_id,dependencies FROM goal_subtasks WHERE goal_id=?1")?;
        let rows = stmt
            .query_map(params![goal_id], |row| {
                let id: String = row.get(0)?;
                let row_goal: String = row.get(1)?;
                let encoded: String = row.get(2)?;
                let dependencies = serde_json::from_str(&encoded).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        encoded.len(),
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?;
                Ok((id, row_goal, dependencies))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, row_goal, edges_for_id) in rows {
            if row_goal == goal_id {
                edges.insert(id, edges_for_id);
            }
        }
        let mut unique = HashSet::new();
        for dependency in dependencies {
            if dependency == subtask_id || !unique.insert(dependency.as_str()) {
                bail!("subtask dependencies must be unique and cannot include itself");
            }
            let dependency_goal: Option<String> = self
                .conn
                .query_row(
                    "SELECT goal_id FROM goal_subtasks WHERE id=?1",
                    params![dependency],
                    |row| row.get(0),
                )
                .optional()?;
            if dependency_goal.as_deref() != Some(goal_id) {
                bail!("each dependency must be another subtask in this Goal");
            }
        }
        edges.insert(subtask_id.to_string(), dependencies.to_vec());
        let mut visiting = HashSet::new();
        let mut visited = HashSet::new();
        fn visit(
            id: &str,
            edges: &HashMap<String, Vec<String>>,
            visiting: &mut HashSet<String>,
            visited: &mut HashSet<String>,
        ) -> Result<()> {
            if visited.contains(id) {
                return Ok(());
            }
            if !visiting.insert(id.to_string()) {
                bail!("subtask dependencies cannot contain a cycle");
            }
            if let Some(dependencies) = edges.get(id) {
                for dependency in dependencies {
                    visit(dependency, edges, visiting, visited)?;
                }
            }
            visiting.remove(id);
            visited.insert(id.to_string());
            Ok(())
        }
        for id in edges.keys() {
            visit(id, &edges, &mut visiting, &mut visited)?;
        }
        Ok(())
    }

    fn ensure_reference_linked(&self, goal_id: &str, table: &str, id: &str) -> Result<()> {
        let sql = match table {
            "runs" => "SELECT session_id FROM runs WHERE id=?1",
            "invocations" => "SELECT session_id FROM invocations WHERE id=?1",
            "artifacts" => "SELECT session_id FROM artifacts WHERE id=?1",
            _ => bail!("unsupported Goal reference"),
        };
        let session_id = self
            .conn
            .query_row(sql, params![id], |row| row.get::<_, Option<String>>(0))
            .optional()?
            .flatten()
            .context("linked Run, Invocation, or artifact was not found")?;
        self.ensure_goal_session(goal_id, &session_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::ContextCache;
    use std::path::{Path, PathBuf};

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("formless-goals-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn store_at(path: &std::path::Path) -> Store {
        let store = Store::open(path).unwrap();
        create_goal_schema_draft(&store.conn).unwrap();
        store
    }

    fn context_for(store: &Store, session_id: &str) -> String {
        let mut cache = ContextCache::default();
        let (context, _, _) = cache
            .build(store, session_id, "synthetic system prompt", 128_000, 0.75)
            .unwrap();
        context[0]["content"].as_str().unwrap().to_owned()
    }

    fn goal_block(prompt: &str) -> &str {
        prompt
            .split_once("Persistent shared Goals (exact stored data; resume without rewriting):\n")
            .map(|(_, block)| block.trim())
            .unwrap_or("")
    }

    fn projected_goals(prompt: &str) -> serde_json::Value {
        let frame: serde_json::Value = serde_json::from_str(goal_block(prompt)).unwrap();
        serde_json::from_str(frame["content"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn linked_sessions_and_job_run_keep_exact_goals_after_restart_and_compaction() {
        let directory = TestDirectory::new();
        let path = directory.path().join("goals.sqlite");
        let title = "  Persistent Goal λ  ";
        let criteria = "Exact acceptance bytes:\n  keep this line — ✓";
        let goal_id;
        let session_a;
        let session_b;
        let job_session;
        let expected;
        let mut blocks_before_compaction = Vec::new();
        {
            let store = store_at(&path);
            session_a = store.create_session(Some("synthetic A".into())).unwrap().id;
            session_b = store.create_session(Some("synthetic B".into())).unwrap().id;
            job_session = store
                .create_session(Some("synthetic job Run".into()))
                .unwrap()
                .id;

            let goal = store
                .create_goal(&session_a, "Initial synthetic Goal", "Initial criteria")
                .unwrap();
            goal_id = goal.id.clone();
            assert!(store
                .list_goals(Some(&session_b), false)
                .unwrap()
                .is_empty());
            store.link_goal_session(&goal_id, &session_b).unwrap();
            store
                .update_goal(Some(&session_b), &goal_id, Some(title), None, None)
                .unwrap();
            let first = store
                .add_goal_subtask(Some(&session_a), &goal_id, "Verified result", &[], None)
                .unwrap()
                .subtasks[0]
                .id
                .clone();
            let blocked = store
                .add_goal_subtask(
                    Some(&session_a),
                    &goal_id,
                    "Dependent check",
                    std::slice::from_ref(&first),
                    Some("2000-01-01"),
                )
                .unwrap()
                .subtasks
                .into_iter()
                .find(|subtask| subtask.title == "Dependent check")
                .unwrap()
                .id;
            let clear_due = store
                .add_goal_subtask(
                    Some(&session_a),
                    &goal_id,
                    "Cleared due date",
                    &[],
                    Some("2000-01-01"),
                )
                .unwrap()
                .subtasks
                .into_iter()
                .find(|subtask| subtask.title == "Cleared due date")
                .unwrap()
                .id;
            let run_id = store.create_run(&session_a).unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO tools(id,name,name_lower,created_at,updated_at)
                     VALUES('synthetic-goal-tool','Synthetic goal tool','synthetic-goal-tool',?1,?1)",
                    params![now()],
                )
                .unwrap();
            let invocation_id = store
                .record_invocation(
                    "synthetic-goal-tool",
                    1,
                    Some(&session_a),
                    Some(&run_id),
                    None,
                    "success",
                    "goal-test",
                    "",
                    "",
                    "",
                    0,
                    100,
                )
                .unwrap();
            let artifact_id = store
                .save_artifact(Some(&session_a), "synthetic.txt", "synthetic", 9)
                .unwrap();
            store
                .update_goal_subtask(
                    Some(&session_a),
                    &first,
                    None,
                    Some("done"),
                    None,
                    None,
                    Some(&run_id),
                    Some(&invocation_id),
                    Some(&artifact_id),
                )
                .unwrap();
            store
                .update_goal_subtask(
                    Some(&session_a),
                    &blocked,
                    None,
                    Some("blocked"),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
            store
                .update_goal_subtask(
                    Some(&session_a),
                    &clear_due,
                    None,
                    None,
                    None,
                    Some(""),
                    None,
                    None,
                    None,
                )
                .unwrap();
            let cycle = vec![blocked.clone()];
            assert!(store
                .update_goal_subtask(
                    Some(&session_a),
                    &first,
                    None,
                    None,
                    Some(&cycle),
                    None,
                    None,
                    None,
                    None,
                )
                .is_err());

            let job = store
                .create_job(
                    "synthetic scheduled Goal check",
                    None,
                    None,
                    "2099-01-01T00:00:00Z",
                    true,
                    "user",
                )
                .unwrap();
            store
                .job_run_start(
                    &job.id,
                    Some(&job_session),
                    "manual",
                    "running",
                    "synthetic",
                )
                .unwrap();
            assert!(store
                .list_goals(Some(&job_session), false)
                .unwrap()
                .is_empty());
            store.link_goal_job(&goal_id, &job.id).unwrap();
            store
                .update_goal(Some(&job_session), &goal_id, None, Some(criteria), None)
                .unwrap();
            assert!(!store
                .list_goals(Some(&session_b), false)
                .unwrap()
                .is_empty());
            assert!(store
                .list_goals(Some(&job_session), false)
                .unwrap()
                .iter()
                .any(|goal| goal.id == goal_id));

            for session_id in [&session_a, &session_b, &job_session] {
                let before = context_for(&store, session_id);
                let before_block = goal_block(&before).to_owned();
                let before_goals = projected_goals(&before);
                assert_eq!(before_goals.as_array().unwrap().len(), 1);
                assert_eq!(before_goals[0]["acceptance_criteria"], criteria);
                assert_eq!(before_goals[0]["title"], title);
                let message = store
                    .append_message(session_id, "user", "Synthetic pre-compaction transcript")
                    .unwrap();
                let messages = store.list_messages(session_id).unwrap();
                let summary_input = crate::daemon::compaction_text(messages.iter());
                assert!(!summary_input.contains(title));
                assert!(!summary_input.contains(criteria));
                store
                    .save_checkpoint(session_id, "Synthetic compacted summary", message.seq)
                    .unwrap();
                let after = context_for(&store, session_id);
                assert_eq!(goal_block(&after), before_block);
                blocks_before_compaction.push(before_block);
            }
            expected = store.get_goal(&goal_id).unwrap().unwrap();
            let cleared = expected
                .subtasks
                .iter()
                .find(|subtask| subtask.title == "Cleared due date")
                .unwrap();
            assert_eq!(cleared.due_at, None);
            let verified = expected
                .subtasks
                .iter()
                .find(|subtask| subtask.id == first)
                .unwrap();
            assert_eq!(verified.status, "done");
            assert_eq!(verified.run_id.as_deref(), Some(run_id.as_str()));
            assert_eq!(
                verified.invocation_id.as_deref(),
                Some(invocation_id.as_str())
            );
            assert_eq!(verified.artifact_id.as_deref(), Some(artifact_id.as_str()));
        }

        let store = store_at(&path);
        let resumed = store.get_goal(&goal_id).unwrap().unwrap();
        assert_eq!(resumed, expected);
        let expected_bytes = serde_json::to_string(&expected).unwrap();
        for (index, session_id) in [&session_a, &session_b, &job_session]
            .into_iter()
            .enumerate()
        {
            assert_eq!(
                serde_json::to_string(&store.list_goals(Some(session_id), false).unwrap()[0])
                    .unwrap(),
                expected_bytes
            );
            let context = context_for(&store, session_id);
            assert_eq!(
                projected_goals(&context)[0],
                serde_json::to_value(&expected).unwrap()
            );
            assert_eq!(goal_block(&context), blocks_before_compaction[index]);
        }
        let mut cache = ContextCache::default();
        let (before_close, _, _) = cache
            .build(&store, &session_b, "synthetic system prompt", 128_000, 0.75)
            .unwrap();
        assert!(before_close[0]["content"].as_str().unwrap().contains(title));
        store
            .update_goal(Some(&session_a), &goal_id, None, None, Some("closed"))
            .unwrap();
        let (after_close, _, _) = cache
            .build(&store, &session_b, "synthetic system prompt", 128_000, 0.75)
            .unwrap();
        assert!(!after_close[0]["content"].as_str().unwrap().contains(title));
        assert!(store.list_goals(None, false).unwrap().is_empty());
        assert_eq!(store.list_goals(None, true).unwrap()[0].status, "closed");
    }

    #[test]
    fn goal_links_cannot_cross_topic_scopes() {
        let store = Store::open_in_memory().unwrap();
        create_goal_schema_draft(&store.conn).unwrap();
        let topic_a = store.create_session(Some("topic A".into())).unwrap();
        let topic_b = store.create_session(Some("topic B".into())).unwrap();
        for (id, session) in [("topic-a", &topic_a.id), ("topic-b", &topic_b.id)] {
            store
                .conn
                .execute(
                    "INSERT INTO topics(id,name,workspace_kind,source_session_id,topic_session_id,status,created_at,updated_at)
                     VALUES(?1,?2,'directory',?3,?3,'running',?4,?4)",
                    params![id, id, session, now()],
                )
                .unwrap();
        }
        let goal = store
            .create_goal(&topic_a.id, "Topic-scoped Goal", "")
            .unwrap();
        assert!(store
            .list_goals(Some(&topic_b.id), false)
            .unwrap()
            .is_empty());
        assert!(store.link_goal_session(&goal.id, &topic_b.id).is_err());
        let other_topic_job = store
            .create_job(
                "other topic job",
                Some(&topic_b.id),
                None,
                "2099-01-01T00:00:00Z",
                true,
                "user",
            )
            .unwrap();
        assert!(store.link_goal_job(&goal.id, &other_topic_job.id).is_err());
        let same_topic_job = store
            .create_job(
                "same topic job",
                Some(&topic_a.id),
                None,
                "2099-01-01T00:00:00Z",
                true,
                "user",
            )
            .unwrap();
        assert!(store.link_goal_job(&goal.id, &same_topic_job.id).is_ok());
        store
            .conn
            .execute(
                "UPDATE jobs SET session_id=?2 WHERE id=?1",
                params![same_topic_job.id, topic_b.id],
            )
            .unwrap();
        assert!(store
            .list_goals(Some(&topic_b.id), false)
            .unwrap()
            .is_empty());
        assert!(store
            .update_goal(
                Some(&topic_b.id),
                &goal.id,
                Some("must not cross"),
                None,
                None
            )
            .is_err());

        let linked = store
            .create_session(Some("linked before move".into()))
            .unwrap();
        let moved = store
            .create_session(Some("moved into Topic".into()))
            .unwrap();
        let moved_goal = store.create_goal(&linked.id, "Session move", "").unwrap();
        store.link_goal_session(&moved_goal.id, &moved.id).unwrap();
        store
            .conn
            .execute(
                "INSERT INTO topics(id,name,workspace_kind,source_session_id,topic_session_id,status,created_at,updated_at)
                 VALUES('topic-moved','moved','directory',?1,?1,'running',?2,?2)",
                params![moved.id, now()],
            )
            .unwrap();
        assert!(store.list_goals(Some(&moved.id), false).unwrap().is_empty());
        assert!(store
            .update_goal(
                Some(&moved.id),
                &moved_goal.id,
                Some("must not cross"),
                None,
                None
            )
            .is_err());

        let attempt_session = store
            .create_session(Some("topic attempt conversation".into()))
            .unwrap();
        let timestamp = now();
        store
            .conn
            .execute(
                "INSERT INTO topic_features(id,topic_id,source_message_id,source_seq,request,status,created_at,updated_at)
                 VALUES('feature-attempt','topic-a','source-message',1,'synthetic feature','open',?1,?1)",
                params![timestamp],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO topic_attempts(id,topic_id,feature_id,step_title,access,harness_kind,inputs,outputs,status,conversation_session_id,capability_hash,created_at,updated_at)
                 VALUES('attempt-topic-a','topic-a','feature-attempt','synthetic step','read','test','[]','[]','running',?1,'hash',?2,?2)",
                params![attempt_session.id, timestamp],
            )
            .unwrap();
        let attempt_goal = store
            .create_goal(&topic_a.id, "Topic-attempt Goal", "")
            .unwrap();
        store
            .link_goal_session(&attempt_goal.id, &attempt_session.id)
            .unwrap();
        assert!(store
            .list_goals(Some(&attempt_session.id), false)
            .unwrap()
            .iter()
            .any(|listed| listed.id == attempt_goal.id));
    }

    #[test]
    fn old_schema_keeps_context_readable_and_reports_goal_mutations_unavailable() {
        let store = Store::open_in_memory().unwrap();
        let session = store.create_session(Some("old-schema".into())).unwrap();
        assert!(store.list_goals(None, false).unwrap().is_empty());
        assert!(store.get_goal("not-created").unwrap().is_none());
        let (context, _, _) = crate::storage::build_context(
            &store,
            &session.id,
            "synthetic system prompt",
            128_000,
            0.75,
        )
        .unwrap();
        assert!(!context[0]["content"]
            .as_str()
            .unwrap()
            .contains("Persistent shared Goals"));
        let error = store
            .create_goal(&session.id, "unavailable", "")
            .unwrap_err()
            .to_string();
        assert!(error.contains("Persistent Goals are unavailable"));
    }
}
