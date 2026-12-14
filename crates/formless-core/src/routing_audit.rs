//! Bounded, Run-owned primary selection evidence. Independent of routing
//! quality receipts: this table is never used for selection, billing or retry.
use super::*;
use crate::routing_observation::Switch;
use crate::routing_policy::{audit_label, Selection};
use serde_json::{json, Value};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS run_routing_decisions (
  id INTEGER PRIMARY KEY,
  run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
  at TEXT NOT NULL,
  is_switch INTEGER NOT NULL CHECK (is_switch IN (0, 1)),
  report TEXT NOT NULL CHECK(length(report) <= 16384),
  served_model TEXT, failover INTEGER CHECK (failover IN (0, 1)));
CREATE INDEX IF NOT EXISTS run_routing_owner ON run_routing_decisions(run_id, is_switch);
CREATE TRIGGER IF NOT EXISTS run_routing_retention AFTER INSERT ON run_routing_decisions
BEGIN
  DELETE FROM run_routing_decisions WHERE id <=
    (SELECT id FROM run_routing_decisions ORDER BY id DESC LIMIT 1 OFFSET 200);
END;";

/// A database stamped at an earlier version may already have these objects.
/// Leave matching rows and definitions intact; do not advance the version
/// over an incompatible table, index or retention rule.
pub(super) fn migrate_v90(conn: &Connection) -> Result<()> {
    let existing = conn
        .prepare(
            "SELECT type, name, sql FROM sqlite_master WHERE name COLLATE NOCASE IN
             ('run_routing_decisions','run_routing_owner','run_routing_retention')",
        )?
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !existing.is_empty() {
        // Use SQLite's own stored definitions, including CHECK and FK clauses.
        let expected = Connection::open_in_memory()?;
        expected.execute_batch(SCHEMA)?;
        for (kind, name, sql) in existing {
            let matches: bool = expected.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type=?1 AND name=?2 AND sql=?3)",
                params![kind, name, sql],
                |r| r.get(0),
            )?;
            anyhow::ensure!(matches, "incompatible routing schema object {name}");
        }
    }
    conn.execute_batch(SCHEMA)?;
    Ok(())
}

impl Store {
    /// Called inside the same admission transaction as Run creation. There
    /// is no durable decision for previews, rejected consent or rollback.
    pub(crate) fn record_admitted_forecast(
        &self,
        run_id: &str,
        forecast: &formless_protocol::RunForecast,
        selection: Option<Selection>,
    ) -> Result<()> {
        self.record_forecast(run_id, forecast)?;
        if let Some(choice) = selection {
            anyhow::ensure!(
                forecast.routing_pick.as_deref() == Some(forecast.basis.model.as_str())
                    && choice.report["picked"] == audit_label(&forecast.basis.model),
                "routing selection does not match the admitted forecast"
            );
            let rows = self.ex(
                "INSERT INTO run_routing_decisions(run_id,at,is_switch,report)
                 SELECT id,?2,0,?3 FROM runs WHERE id=?1 AND session_id=?4",
                params![
                    run_id,
                    now(),
                    choice.report.to_string(),
                    forecast.basis.session_id
                ],
            )?;
            anyhow::ensure!(rows == 1, "routing selection does not belong to this Run");
        }
        Ok(())
    }

    /// Record only typed transport evidence from this Run's own primary
    /// loop. An attempted model is not proof that the model answered.
    pub(crate) fn record_primary_routing_result(
        &self,
        run_id: &str,
        requested: &str,
        served: Option<(&str, bool)>,
        switches: &[Switch],
    ) -> Result<()> {
        self.transaction(|st| {
            let failed_over = !switches.is_empty() || served.is_some_and(|(_, used)| used);
            if served.is_some() || failed_over {
                st.ex(
                    "UPDATE run_routing_decisions
                     SET served_model=COALESCE(?2,served_model),
                         failover=CASE WHEN failover=1 THEN 1 ELSE ?3 END
                     WHERE run_id=?1 AND is_switch=0",
                    params![run_id, served.map(|(id, _)| audit_label(id)), failed_over],
                )?;
            }
            let append = |from: &str, to: &str, class: &str, answered: bool| -> Result<()> {
                let report = json!({
                    "kind": "fallback", "requested":audit_label(from), "picked":audit_label(to),
                    "reason_kind": "fallback", "provider_error_class": class,
                    "reason":format!("{} → {} · {class}", audit_label(from), audit_label(to)),
                    "candidates":[]
                });
                st.ex(
                    "INSERT INTO run_routing_decisions
                        (run_id,at,is_switch,report,served_model,failover)
                     SELECT id,?2,1,?3,?4,1 FROM runs WHERE id=?1",
                    params![
                        run_id,
                        now(),
                        report.to_string(),
                        answered.then(|| audit_label(to))
                    ],
                )?;
                Ok(())
            };
            for (index, switch) in switches.iter().enumerate() {
                let answered = index + 1 == switches.len()
                    && served.is_some_and(|(id, used)| used && id == switch.to);
                append(&switch.from, &switch.to, switch.class, answered)?;
            }
            if let Some((actual, true)) = served {
                if actual != requested && switches.last().is_none_or(|s| s.to != actual) {
                    // The transport reported fallback, but there was no
                    // classified physical predecessor (e.g. an open circuit).
                    append(requested, actual, "unknown", true)?;
                }
            }
            Ok(())
        })
    }

    /// Resolve status/rating on read, never copy comments or provider errors.
    /// One authoritative FK supplies both owner IDs; deleted Sessions stay hidden.
    pub(crate) fn run_routing_decisions(&self) -> Result<Vec<Value>> {
        let mut q = self.ps("SELECT d.at,d.report,r.session_id,r.id,r.status,
            CASE WHEN r.rating IN ('good','bad') THEN r.rating END,d.served_model,d.failover
            FROM run_routing_decisions d JOIN runs r ON r.id=d.run_id
            JOIN sessions s ON s.id=r.session_id AND s.deleted_at IS NULL
            ORDER BY d.id DESC LIMIT 50")?;
        let mut rows = q.query([])?;
        let mut report = Vec::new();
        while let Some(row) = rows.next()? {
            let mut decision: Value = serde_json::from_str(&row.get::<_, String>(1)?)?;
            let status = row.get::<_, String>(4)?;
            decision["at"] = json!(row.get::<_, String>(0)?);
            decision["session_id"] = json!(row.get::<_, String>(2)?);
            decision["run_id"] = json!(row.get::<_, String>(3)?);
            decision["status"] = json!(status);
            decision["success"] = match status.as_str() {
                "completed" => json!(true),
                "failed" => json!(false),
                _ => Value::Null,
            };
            decision["rating"] = json!(row.get::<_, Option<String>>(5)?);
            decision["served_model"] = json!(row.get::<_, Option<String>>(6)?);
            decision["failover"] = json!(row.get::<_, Option<bool>>(7)?);
            report.push(decision);
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, forecast::estimate_with_selection};
    use formless_protocol::ForecastInput;

    fn admit(st: &Store, sid: &str) -> String {
        let mut cfg = Config::default();
        cfg.provider.model = "auto".into();
        cfg.provider.routing_models = vec!["picked".into()];
        cfg.provider.base_url = "https://endpoint.invalid/private".into();
        let input = ForecastInput {
            session_id: Some(sid.into()),
            draft: "private prompt never copied".into(),
            ..Default::default()
        };
        let (f, audit) = estimate_with_selection(st, &cfg, &input, None, None, true).unwrap();
        assert_eq!(f.routing_pick.as_deref(), Some("picked"));
        assert!(audit.is_some());
        st.transaction(|st| {
            let run = st.create_run(sid)?;
            st.record_admitted_forecast(&run, &f, audit)?;
            Ok(run)
        })
        .unwrap()
    }

    #[test]
    fn edit_retry_resume_preserve_their_projected_selection_without_committing_a_preview() {
        let st = Store::open_in_memory().unwrap();
        let sid = st.create_session(None).unwrap().id;
        let user = st.append_message(&sid, "user", "original").unwrap();
        st.append_message(&sid, "assistant", "original answer")
            .unwrap();
        let last = st.create_run(&sid).unwrap();
        st.set_run_status(&last, "paused").unwrap();
        let mut cfg = Config::default();
        cfg.provider.model = "auto".into();
        cfg.provider.routing_models = vec!["picked".into()];
        for i in 0..3 {
            let input = ForecastInput {
                session_id: Some(sid.clone()),
                draft: if i == 0 { "edit".into() } else { String::new() },
                edit_message_id: (i == 0).then(|| user.id.clone()),
                retry: i == 1,
                resume: i == 2,
                ..Default::default()
            };
            let (f, audit) = estimate_with_selection(&st, &cfg, &input, None, None, true).unwrap();
            assert_eq!(f.routing_pick.as_deref(), Some("picked"));
            assert_eq!(f.basis.session_id.as_deref(), Some(sid.as_str()));
            assert_eq!(audit.unwrap().report["picked"], "picked");
            // Supplying a previously chosen model must not fabricate new evidence for it.
            let (pinned, untouched) =
                estimate_with_selection(&st, &cfg, &input, None, Some("picked"), true).unwrap();
            assert_eq!(f.fingerprint, pinned.fingerprint);
            assert!(untouched.is_none());
        }
        assert!(st.run_routing_decisions().unwrap().is_empty());
        assert_eq!(
            st.last_run(&sid).unwrap(),
            Some((last, "paused".to_owned()))
        );
    }

    #[test]
    fn prior_schema_reopens_with_failed_run_provenance_and_no_private_text() {
        let dir = std::env::temp_dir().join(format!("formless-routing-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("formless.db");
        {
            let c = Connection::open(&path).unwrap();
            register_text_functions(&c).unwrap();
            for (target, step) in MIGRATIONS {
                if target <= 89 {
                    step(&c).unwrap();
                }
            }
            c.execute_batch("PRAGMA user_version=89;
              INSERT INTO sessions(id,name,created_at,updated_at) VALUES('s','private title','2025-01-01T00:00:00Z','2025-01-01T00:00:00Z');
              INSERT INTO runs(id,session_id,status,created_at,updated_at) VALUES('legacy','s','completed','2025-01-01T00:00:00Z','2025-01-01T00:00:00Z');").unwrap();
        }
        let st = Store::open(&path).unwrap();
        assert_eq!(
            st.conn
                .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
        assert!(
            st.run_routing_decisions().unwrap().is_empty(),
            "no fabricated historical records"
        );
        let run = admit(&st, "s");
        st.set_run_error(&run, "private transport details").unwrap();
        st.set_run_status(&run, "failed").unwrap();
        st.rate_run("s", Some(&run), "bad", Some("private rating comment"))
            .unwrap();
        drop(st);
        let st = Store::open(&path).unwrap();
        let report = st.run_routing_decisions().unwrap();
        assert_eq!(report.len(), 1);
        let row = &report[0];
        assert_eq!(row["run_id"], run);
        assert_eq!(row["session_id"], "s");
        assert_eq!(row["picked"], "picked");
        assert_eq!(row["status"], "failed");
        assert_eq!(row["success"], false);
        assert_eq!(row["rating"], "bad");
        assert!(row["served_model"].is_null() && row["failover"].is_null());
        assert!(!row.to_string().contains("private"));
        st.rate_run("s", Some(&run), "", None).unwrap();
        assert!(st.run_routing_decisions().unwrap()[0]["rating"].is_null());
        assert!(st.soft_delete_session("s").unwrap());
        assert!(st.run_routing_decisions().unwrap().is_empty());
        st.restore_session("s").unwrap().unwrap();
        assert_eq!(st.run_routing_decisions().unwrap().len(), 1);
        assert!(st.delete_session("s").unwrap());
        assert_eq!(
            st.conn
                .query_row("SELECT count(*) FROM run_routing_decisions", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        drop(st);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn v90_replay_preserves_rows_and_enforces_retention_and_owner() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("formless-replay-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("profile.db");
        let st = Store::open(&path)?;
        let sid = st.create_session(None)?.id;
        let run = admit(&st, &sid);
        let before = st.run_routing_decisions()?;
        assert_eq!(before.len(), 1);
        st.conn.execute_batch("PRAGMA user_version=89;")?;
        drop(st);
        let st = Store::open(&path)?;
        assert_eq!(
            st.conn
                .pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
            SCHEMA_VERSION
        );
        assert_eq!(st.run_routing_decisions()?, before);
        for n in 0..201 {
            st.record_primary_routing_result(
                &run,
                "picked",
                Some((&format!("fallback-{n}"), true)),
                &[],
            )?;
        }
        let count = || {
            st.conn
                .query_row("SELECT count(*) FROM run_routing_decisions", [], |r| {
                    r.get::<_, i64>(0)
                })
        };
        assert_eq!(count()?, 200);
        st.delete_session(&sid)?;
        assert_eq!(count()?, 0);
        drop(st);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn v90_rejects_an_incompatible_table_without_advancing_or_replacing_it() -> Result<()> {
        let c = schema_at(89)?;
        c.execute_batch(
            "PRAGMA user_version=89;
            CREATE TABLE run_routing_decisions(
              id INTEGER PRIMARY KEY, run_id TEXT, at TEXT, is_switch INTEGER,
              report TEXT, served_model TEXT, failover INTEGER);
            INSERT INTO run_routing_decisions(id) VALUES (42);",
        )?;
        let err = migrate(&c, None, &mut |_, _| {}).unwrap_err();
        assert!(format!("{err:#}").contains("incompatible routing schema object"));
        assert_eq!(
            c.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
            89
        );
        assert_eq!(
            c.query_row("SELECT id FROM run_routing_decisions", [], |r| r
                .get::<_, i64>(0))?,
            42
        );
        Ok(())
    }

    #[test]
    fn primary_results_use_exact_owner_and_attempts_are_not_answers() {
        let st = Store::open_in_memory().unwrap();
        let a = st.create_session(None).unwrap().id;
        let b = st.create_session(None).unwrap().id;
        let first = admit(&st, &a);
        let second = admit(&st, &b);
        let switches = [Switch {
            from: "picked".into(),
            to: "other".into(),
            class: "server",
        }];
        st.record_primary_routing_result(&second, "picked", None, &switches)
            .unwrap();
        st.record_primary_routing_result(&first, "picked", Some(("other", true)), &switches)
            .unwrap();
        st.record_primary_routing_result(&first, "picked", Some(("picked", false)), &[])
            .unwrap();
        st.set_run_status(&first, "completed").unwrap();
        st.set_run_status(&second, "failed").unwrap();
        let report = st.run_routing_decisions().unwrap();
        assert_eq!(report.len(), 4);
        for row in &report {
            assert_eq!(row["failover"], true);
            if row["run_id"] == first {
                assert_eq!(row["session_id"], a);
                assert_eq!(row["success"], true);
                assert_eq!(
                    row["served_model"],
                    if row["kind"] == "fallback" {
                        "other"
                    } else {
                        "picked"
                    }
                );
            } else {
                assert_eq!(row["run_id"], second);
                assert_eq!(row["session_id"], b);
                assert_eq!(row["success"], false);
                assert!(row["served_model"].is_null());
            }
            if row["kind"] == "fallback" {
                assert_eq!(row["requested"], "picked");
                assert_eq!(row["picked"], "other");
                assert_eq!(row["provider_error_class"], "server");
            }
        }
    }

    #[test]
    fn primary_selection_cannot_be_persisted_for_another_session() {
        let st = Store::open_in_memory().unwrap();
        let owner = st.create_session(None).unwrap().id;
        let other = st.create_session(None).unwrap().id;
        let mut cfg = Config::default();
        cfg.provider.model = "auto".into();
        cfg.provider.routing_models = vec!["chosen".into()];
        let input = ForecastInput {
            session_id: Some(owner),
            ..Default::default()
        };
        let (forecast, selection) =
            estimate_with_selection(&st, &cfg, &input, None, None, true).unwrap();
        assert!(selection.is_some());
        let err = st
            .transaction(|st| {
                let run = st.create_run(&other)?;
                st.record_admitted_forecast(&run, &forecast, selection)
            })
            .unwrap_err();
        assert!(err.to_string().contains("does not belong"));
        assert!(st.last_run(&other).unwrap().is_none());
        assert!(st.run_routing_decisions().unwrap().is_empty());
    }

    #[test]
    fn bounded_history_does_not_resurrect_rejected_or_deleted_runs() {
        let st = Store::open_in_memory().unwrap();
        let sid = st.create_session(None).unwrap().id;
        let result: Result<()> = st.transaction(|st| {
            admit(st, &sid);
            anyhow::bail!("rejected batch")
        });
        assert!(result.is_err());
        assert!(st.run_routing_decisions().unwrap().is_empty());
        let run = admit(&st, &sid);
        for i in 0..205 {
            st.record_primary_routing_result(
                &run,
                "picked",
                Some((&format!("fallback-{i}"), true)),
                &[],
            )
            .unwrap();
        }
        assert_eq!(
            st.conn
                .query_row("SELECT count(*) FROM run_routing_decisions", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            200
        );
        let rows = st.run_routing_decisions().unwrap();
        assert_eq!(rows.len(), 50);
        assert_eq!(rows[0]["picked"], "fallback-204");
        assert_eq!(rows[49]["picked"], "fallback-155");
        st.delete_session(&sid).unwrap();
        st.record_primary_routing_result(&run, "picked", Some(("other", true)), &[])
            .unwrap();
        assert!(st.run_routing_decisions().unwrap().is_empty());
    }
}
