//! Scheduler failure states use only private stores and no provider requests.
use super::*;

struct Fixture {
    daemon: Option<Arc<Daemon>>,
    root: std::path::PathBuf,
    events: mpsc::Receiver<ServerMessage>,
}

impl Fixture {
    fn new(env: &crate::credential_env::EnvGuard) -> Self {
        env.set("FORMLESS_BASE_URL", "http://127.0.0.1:9");
        env.set("FORMLESS_MODEL", "fixture-model");
        env.set("FORMLESS_API_KEY", "fixture-key");
        let root = std::env::temp_dir().join(format!("fl-job-state-{}", uuid::Uuid::new_v4()));
        let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
        let mut cfg = Config::default();
        cfg.naming.enabled = false;
        cfg.provider.max_retries = 0;
        cfg.provider.fallback_models.clear();
        cfg.save(&paths).unwrap();
        let daemon = Arc::new(Daemon::new(paths).unwrap());
        let (tx, events) = mpsc::channel(128);
        daemon.subs.locked().push(Subscriber {
            conn: 948,
            tx: tx.into(),
            filter: Arc::new(StdMutex::new(EventFilter::default())),
            kick: CancellationToken::new(),
            gaps: Default::default(),
        });
        Self {
            daemon: Some(daemon),
            root,
            events,
        }
    }

    fn daemon(&self) -> &Arc<Daemon> {
        self.daemon
            .as_ref()
            .expect("fixture daemon is present until drop")
    }

    fn session(&self) -> String {
        self.daemon()
            .with_store(|st| Ok(st.create_session(None)?.id))
            .unwrap()
    }

    fn due(&self, target: Option<&str>, cron: Option<&str>) -> JobInfo {
        self.daemon()
            .with_store(|st| {
                st.create_job(
                    "fixture prompt",
                    target,
                    cron,
                    &(chrono::Utc::now() - chrono::Duration::seconds(1)).to_rfc3339(),
                    true,
                    "user",
                )
            })
            .unwrap()
    }

    fn job(&self, id: &str) -> JobInfo {
        self.daemon()
            .with_store(|st| st.get_job(id))
            .unwrap()
            .unwrap()
    }

    fn assert_paused(&mut self, job: &JobInfo, action: &str, reason: &str) {
        let after = self.job(&job.id);
        assert!(!after.enabled);
        assert!(after.last_run.is_some());
        assert_eq!(
            after.next_run, job.next_run,
            "failure must retain the occurrence"
        );
        assert_eq!(after.session_id, job.session_id);
        assert!(after.last_status.starts_with("paused: "), "{after:?}");
        assert!(after.last_status.contains(reason), "{after:?}");
        let runs = self
            .daemon()
            .with_store(|st| st.job_runs(&job.id, 20))
            .unwrap();
        assert!(!runs.is_empty());
        assert!(runs
            .iter()
            .all(|r| r.status == "failed" && r.finished_at.is_some()));
        assert!(self
            .daemon()
            .with_store(|st| st.recent_audit(Some(action), 20))
            .unwrap()
            .iter()
            .any(|(_, a, detail, _)| a == action
                && detail.contains(&job.id)
                && detail.contains(reason)));
        let mut note = false;
        let mut changed = false;
        while let Ok(message) = self.events.try_recv() {
            match message {
                ServerMessage::Event(Event::Note {
                    session_id: None,
                    text,
                }) => {
                    note |= text.contains(&job.id) && text.contains(reason);
                }
                ServerMessage::Event(Event::JobsChanged) => changed = true,
                _ => {}
            }
        }
        assert!(
            note && changed,
            "scheduler failure must be visible to connected clients"
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        assert_eq!(
            Arc::strong_count(self.daemon()),
            1,
            "fixture spawned unexpected async work"
        );
        // Release the sole daemon (DB, readers, profile lock) before removal.
        drop(self.daemon.take());
        std::fs::remove_dir_all(&self.root)
            .expect("remove job-state fixture root after daemon shutdown");
    }
}

#[tokio::test]
async fn natural_schedule_source_is_retained_and_can_be_edited() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env);
    let created = f
        .daemon()
        .handle(Request::AddJob {
            prompt: "synthetic schedule fixture".into(),
            session_id: None,
            cron: Some("weekly".into()),
            at: None,
            overlap: None,
            deliver: None,
        })
        .await
        .unwrap();
    assert_eq!(created["schedule_text"], "weekly");
    assert_eq!(created["cron"], "0 0 * * 1");

    let id = created["id"].as_str().unwrap().to_string();
    let updated = f
        .daemon()
        .handle(Request::UpdateJobSchedule {
            id: id.clone(),
            schedule: "every weekday evening".into(),
        })
        .await
        .unwrap();
    assert_eq!(updated["schedule_text"], "every weekday evening");
    assert_eq!(updated["cron"], "0 18 * * 1-5");
    let next = chrono::DateTime::parse_from_rfc3339(updated["next_run"].as_str().unwrap())
        .unwrap()
        .with_timezone(&chrono::Utc);
    assert!(next > chrono::Utc::now());
    let stored = f.job(&id);
    assert_eq!(
        stored.schedule_text.as_deref(),
        Some("every weekday evening")
    );
    assert_eq!(stored.cron.as_deref(), Some("0 18 * * 1-5"));
}

#[tokio::test]
async fn export_all_preserves_original_job_schedule_text() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env);
    f.daemon()
        .handle(Request::AddJob {
            prompt: "synthetic export fixture".into(),
            session_id: None,
            cron: Some("every weekday at 9am".into()),
            at: None,
            overlap: None,
            deliver: None,
        })
        .await
        .unwrap();

    let bundle = f
        .daemon()
        .handle(Request::ExportAll { sessions: false })
        .await
        .unwrap();
    assert_eq!(bundle["jobs"][0]["schedule_text"], "every weekday at 9am");
}

#[tokio::test]
async fn import_all_round_trips_schedule_text_and_accepts_legacy_bundles() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env);
    let created = f
        .daemon()
        .handle(Request::AddJob {
            prompt: "synthetic import fixture".into(),
            session_id: None,
            cron: Some("every weekday at 9am".into()),
            at: None,
            overlap: None,
            deliver: None,
        })
        .await
        .unwrap();
    let id = created["id"].as_str().unwrap().to_string();
    let mut bundle = f
        .daemon()
        .handle(Request::ExportAll { sessions: false })
        .await
        .unwrap();
    bundle["jobs"][0]["schedule_text"] = serde_json::Value::String("every weekday at 9am".into());
    f.daemon().handle(Request::DeleteJob { id }).await.unwrap();

    f.daemon()
        .handle(Request::ImportAll {
            bundle: bundle.clone(),
        })
        .await
        .unwrap();
    let imported = f.daemon().with_store(|st| st.list_jobs()).unwrap();
    assert_eq!(
        imported[0].schedule_text.as_deref(),
        Some("every weekday at 9am")
    );

    f.daemon()
        .handle(Request::DeleteJob {
            id: imported[0].id.clone(),
        })
        .await
        .unwrap();
    bundle["jobs"][0]
        .as_object_mut()
        .unwrap()
        .remove("schedule_text");
    f.daemon()
        .handle(Request::ImportAll { bundle })
        .await
        .unwrap();
    let legacy = f.daemon().with_store(|st| st.list_jobs()).unwrap();
    assert_eq!(legacy[0].schedule_text.as_deref(), Some("0 9 * * 1-5"));
}

#[tokio::test]
async fn schedule_preview_and_rejected_edits_leave_jobs_unchanged() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env);
    let preview = f
        .daemon()
        .handle(Request::PreviewSchedule {
            schedule: "weekly".into(),
        })
        .await
        .unwrap();
    assert_eq!(preview["cron"], "0 0 * * 1");
    assert!(f
        .daemon()
        .with_store(|st| st.list_jobs())
        .unwrap()
        .is_empty());

    let recurring = f
        .daemon()
        .handle(Request::AddJob {
            prompt: "recurring fixture".into(),
            session_id: None,
            cron: Some("weekly".into()),
            at: None,
            overlap: None,
            deliver: None,
        })
        .await
        .unwrap();
    let one_shot = f
        .daemon()
        .handle(Request::AddJob {
            prompt: "one-shot fixture".into(),
            session_id: None,
            cron: None,
            at: Some("in 1h".into()),
            overlap: None,
            deliver: None,
        })
        .await
        .unwrap();

    let recurring_id = recurring["id"].as_str().unwrap();
    let one_shot_id = one_shot["id"].as_str().unwrap();
    let recurring_before = f.job(recurring_id);
    let one_shot_before = f.job(one_shot_id);
    let invalid = f
        .daemon()
        .handle(Request::UpdateJobSchedule {
            id: recurring_id.into(),
            schedule: "daily at 25:00".into(),
        })
        .await
        .unwrap_err()
        .to_string();
    assert!(invalid.contains("time:"), "{invalid}");

    for id in [one_shot_id, "missing-job"] {
        let error = f
            .daemon()
            .handle(Request::UpdateJobSchedule {
                id: id.into(),
                schedule: "daily".into(),
            })
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("no recurring job"), "{error}");
    }

    let recurring_after = f.job(recurring_id);
    let one_shot_after = f.job(one_shot_id);
    assert_eq!(
        recurring_after.schedule_text,
        recurring_before.schedule_text
    );
    assert_eq!(recurring_after.cron, recurring_before.cron);
    assert_eq!(recurring_after.next_run, recurring_before.next_run);
    assert_eq!(one_shot_after.schedule_text, one_shot_before.schedule_text);
    assert_eq!(one_shot_after.cron, None);
    assert_eq!(one_shot_after.next_run, one_shot_before.next_run);
    assert_eq!(f.daemon().with_store(|st| st.list_jobs()).unwrap().len(), 2);
}

#[tokio::test]
async fn scheduler_completion_after_schedule_edit_keeps_edited_next_run() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env);
    let job = f.due(None, Some("0 9 * * *"));
    let stale_next = crate::jobs::Cron::parse(job.cron.as_deref().unwrap())
        .unwrap()
        .next_after(chrono::Local::now())
        .unwrap()
        .to_rfc3339();

    let updated = f
        .daemon()
        .handle(Request::UpdateJobSchedule {
            id: job.id.clone(),
            schedule: "daily at 10am".into(),
        })
        .await
        .unwrap();
    let edited_next = updated["next_run"].as_str().unwrap().to_string();
    assert_ne!(edited_next, stale_next);

    f.daemon()
        .with_store(|st| st.job_ran(&job, "started", Some(&stale_next)))
        .unwrap();

    assert_eq!(
        f.job(&job.id).next_run.as_deref(),
        Some(edited_next.as_str())
    );
}

#[tokio::test]
async fn queued_due_jobs_are_revalidated_after_an_earlier_dispatch_awaits() {
    for mutation in ["edit", "disable", "delete"] {
        let env = crate::credential_env::EnvGuard::isolated();
        let f = Fixture::new(&env);
        f.due(None, Some("* * * * *"));
        f.due(None, Some("* * * * *"));
        let due = f
            .daemon()
            .with_store(|st| st.due_jobs(chrono::Utc::now()))
            .unwrap();
        assert_eq!(due.len(), 2);
        let first = due[0].clone();
        let queued = due[1].clone();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let daemon = Arc::clone(f.daemon());
        let calls_in_dispatch = Arc::clone(&calls);
        let entered_in_dispatch = Arc::clone(&entered);
        let release_in_dispatch = Arc::clone(&release);
        let first_id = first.id.clone();
        let run = tokio::spawn(async move {
            daemon
                .run_due_jobs_with(move |job, _missed| {
                    let calls = Arc::clone(&calls_in_dispatch);
                    let entered = Arc::clone(&entered_in_dispatch);
                    let release = Arc::clone(&release_in_dispatch);
                    let first_id = first_id.clone();
                    async move {
                        calls.lock().unwrap().push(job.id.clone());
                        if job.id == first_id {
                            entered.notify_one();
                            release.notified().await;
                        }
                        Ok("started".to_string())
                    }
                })
                .await;
        });
        entered.notified().await;
        match mutation {
            "edit" => {
                f.daemon()
                    .handle(Request::UpdateJobSchedule {
                        id: queued.id.clone(),
                        schedule: "daily at 10am".into(),
                    })
                    .await
                    .unwrap();
            }
            "disable" => {
                f.daemon()
                    .with_store(|st| st.set_job_enabled(&queued.id, false))
                    .unwrap();
            }
            "delete" => {
                f.daemon()
                    .with_store(|st| st.delete_job(&queued.id))
                    .unwrap();
            }
            _ => unreachable!(),
        }
        release.notify_one();
        run.await.unwrap();
        assert_eq!(*calls.lock().unwrap(), vec![first.id]);
        assert!(f
            .daemon()
            .with_store(|st| st.job_runs(&queued.id, 20))
            .unwrap()
            .is_empty());
    }
}

#[tokio::test]
async fn job_state_creation_checks_both_entry_points_and_current_target() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env);
    let current = f.session();
    let soft = f.session();
    let hard = f.session();
    f.daemon()
        .with_store(|st| {
            st.soft_delete_session(&soft)?;
            st.delete_session(&hard)?;
            Ok(())
        })
        .unwrap();
    for target in ["missing", "", &soft, &hard] {
        let error = f
            .daemon()
            .handle(Request::AddJob {
                prompt: "fixture".into(),
                session_id: Some(target.into()),
                cron: None,
                at: Some("in 1h".into()),
                overlap: None,
                deliver: None,
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("job target Session"), "{error}");
        // schedule_run historically treats an empty target as unpinned.
        if !target.is_empty() {
            let error = f
                .daemon()
                .call_tool_direct(
                    &current,
                    "schedule_run",
                    json!({"prompt":"fixture", "at":"in 1h", "session_id":target}),
                )
                .await;
            assert!(error.contains("job target Session"), "{error}");
        }
        assert!(f
            .daemon()
            .with_store(|st| st.list_jobs())
            .unwrap()
            .is_empty());
    }
    let out = f
        .daemon()
        .call_tool_direct(
            &current,
            "schedule_run",
            json!({"prompt":"fixture", "at":"in 1h", "session_id":"current"}),
        )
        .await;
    let out: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        f.job(out["id"].as_str().unwrap()).session_id.as_deref(),
        Some(current.as_str())
    );
    let out = f
        .daemon()
        .handle(Request::AddJob {
            prompt: "fixture".into(),
            session_id: Some(current.clone()),
            cron: None,
            at: Some("in 1h".into()),
            overlap: None,
            deliver: None,
        })
        .await
        .unwrap();
    assert_eq!(out["session_id"], current);
    f.daemon()
        .with_store(|st| {
            st.soft_delete_session(&current)?;
            Ok(())
        })
        .unwrap();
    let error = f
        .daemon()
        .call_tool_direct(
            &current,
            "schedule_run",
            json!({"prompt":"fixture", "at":"in 1h", "session_id":"current"}),
        )
        .await;
    assert!(error.contains("job target Session"), "{error}");
    assert_eq!(f.daemon().with_store(|st| st.list_jobs()).unwrap().len(), 2);
}

#[tokio::test]
async fn preview_schedule_reports_the_same_error_as_adding_a_never_matching_cron() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env);
    let schedule = "0 0 31 2 *";
    let add_error = f
        .daemon()
        .handle(Request::AddJob {
            prompt: "fixture".into(),
            session_id: None,
            cron: Some(schedule.into()),
            at: None,
            overlap: None,
            deliver: None,
        })
        .await
        .unwrap_err();
    let preview_error = f
        .daemon()
        .handle(Request::PreviewSchedule {
            schedule: schedule.into(),
        })
        .await
        .unwrap_err();
    assert_eq!(add_error.to_string(), "cron never matches");
    assert_eq!(preview_error.to_string(), add_error.to_string());
    assert!(f
        .daemon()
        .with_store(|st| st.list_jobs())
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn added_job_persists_the_next_run_returned_by_schedule_preview() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env);
    let schedule = "0 0 29 2 *";
    let added = f
        .daemon()
        .handle(Request::AddJob {
            prompt: "fixture".into(),
            session_id: None,
            cron: Some(schedule.into()),
            at: None,
            overlap: None,
            deliver: None,
        })
        .await
        .unwrap();
    let id = added["id"].as_str().unwrap();
    let stored = f.daemon().with_store(|st| st.get_job(id)).unwrap().unwrap();
    let stored_next_run = stored.next_run.as_deref().unwrap();
    assert_eq!(added["next_run"].as_str(), Some(stored_next_run));

    let preview = f
        .daemon()
        .handle(Request::PreviewSchedule {
            schedule: schedule.into(),
        })
        .await
        .unwrap();
    assert_eq!(preview["next"][0].as_str(), Some(stored_next_run));
}

#[tokio::test]
async fn job_state_deleted_target_never_falls_back_on_repeated_scheduled_or_manual_fire() {
    let env = crate::credential_env::EnvGuard::isolated();
    let mut f = Fixture::new(&env);
    for soft in [false, true] {
        let sid = f.session();
        let job = f.due(Some(&sid), Some("* * * * *"));
        f.daemon()
            .with_store(|st| {
                if soft {
                    st.soft_delete_session(&sid)?;
                } else {
                    st.delete_session(&sid)?;
                }
                Ok(())
            })
            .unwrap();
        let before = f
            .daemon()
            .with_store(|st| st.list_sessions())
            .unwrap()
            .len();
        f.daemon().run_due_jobs().await;
        f.daemon().run_due_jobs().await;
        assert_eq!(
            f.daemon()
                .with_store(|st| st.job_runs(&job.id, 20))
                .unwrap()
                .len(),
            1,
            "second scheduler pass must leave a paused job alone"
        );
        f.assert_paused(&job, "job.target_missing", &sid);
        for _ in 0..2 {
            let out = f
                .daemon()
                .handle(Request::RunJobNow { id: job.id.clone() })
                .await
                .unwrap();
            assert!(
                out["status"].as_str().unwrap().starts_with("paused: "),
                "{out}"
            );
        }
        assert_eq!(
            f.daemon()
                .with_store(|st| st.list_sessions())
                .unwrap()
                .len(),
            before
        );
        f.assert_paused(&job, "job.target_missing", &sid);
    }
}

#[tokio::test]
async fn job_state_bad_or_uncomputable_recurrence_is_flagged_before_delivery() {
    let env = crate::credential_env::EnvGuard::isolated();
    let mut f = Fixture::new(&env);
    for cron in ["invalid old cron", "0 0 31 2 *"] {
        let job = f.due(None, Some(cron));
        let before = f
            .daemon()
            .with_store(|st| st.list_sessions())
            .unwrap()
            .len();
        f.daemon().run_due_jobs().await;
        f.daemon().run_due_jobs().await;
        assert_eq!(
            f.daemon()
                .with_store(|st| st.list_sessions())
                .unwrap()
                .len(),
            before
        );
        f.assert_paused(&job, "job.reschedule_failed", "could not be rescheduled");
        assert_eq!(
            f.daemon()
                .with_store(|st| st.job_runs(&job.id, 20))
                .unwrap()
                .len(),
            1
        );
    }
}

#[tokio::test]
async fn job_state_delivery_failure_retains_one_shot_and_recurring_occurrences() {
    let env = crate::credential_env::EnvGuard::isolated();
    let mut f = Fixture::new(&env);
    let sid = f.session();
    let once = f.due(Some(&sid), None);
    let recurring = f.due(Some(&sid), Some("* * * * *"));
    // Private malformed config causes send admission to fail before provider IO.
    std::fs::write(
        f.daemon().paths.config_file(),
        b"[ intentionally malformed private fixture",
    )
    .unwrap();
    f.daemon().run_due_jobs().await;
    f.daemon().run_due_jobs().await;
    for job in [&once, &recurring] {
        // Drain per-job events independently by checking all notes below.
        let after = f.job(&job.id);
        assert!(!after.enabled);
        assert_eq!(after.next_run, job.next_run);
        assert!(
            after.last_status.contains("paused: prompt delivery failed"),
            "{after:?}"
        );
        let runs = f
            .daemon()
            .with_store(|st| st.job_runs(&job.id, 20))
            .unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "failed");
        assert!(runs[0].finished_at.is_some());
        assert!(f
            .daemon()
            .with_store(|st| st.recent_audit(Some("job.delivery_failed"), 10))
            .unwrap()
            .iter()
            .any(|(_, _, detail, _)| detail.contains(&job.id)));
    }
    let mut noted = std::collections::HashSet::new();
    while let Ok(message) = f.events.try_recv() {
        if let ServerMessage::Event(Event::Note { text, .. }) = message {
            for job in [&once, &recurring] {
                if text.contains(&job.id) && text.contains("delivery failed") {
                    noted.insert(job.id.clone());
                }
            }
        }
    }
    assert_eq!(noted.len(), 2);
    assert!(f
        .daemon()
        .with_store(|st| st.list_messages(&sid))
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn job_state_late_completion_cannot_erase_pause_but_normal_or_resumed_jobs_update() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env);
    let sid = f.session();
    let job = f.due(Some(&sid), Some("* * * * *"));
    let row = f
        .daemon()
        .with_store(|st| st.job_run_start(&job.id, Some(&sid), "schedule", "running", ""))
        .unwrap();
    f.daemon()
        .job_pending
        .locked()
        .insert(sid.clone(), (row.clone(), job.id.clone(), 0));
    let status = f.daemon().pause_job(
        &job,
        "job.target_missing",
        "target vanished",
        Some("schedule"),
    );
    f.daemon()
        .job_run_ended(&sid, "fixture-no-provider-run", "completed");
    assert_eq!(f.job(&job.id).last_status, status);
    assert!(f
        .daemon()
        .with_store(|st| st.job_runs(&job.id, 20))
        .unwrap()
        .iter()
        .any(|r| r.id == row && r.status == "completed"));
    f.daemon()
        .with_store(|st| {
            st.set_job_enabled(&job.id, true)?;
            st.job_ran_status(&job.id, "completed")
        })
        .unwrap();
    assert_eq!(f.job(&job.id).last_status, "completed");
    let once = f.due(None, None);
    f.daemon()
        .with_store(|st| {
            st.job_ran(&once, "started", None)?;
            st.job_ran_status(&once.id, "completed")
        })
        .unwrap();
    assert!(!f.job(&once.id).enabled);
    assert_eq!(f.job(&once.id).last_status, "completed");
}

#[tokio::test]
async fn history_distinguishes_unknown_jobs_from_empty_and_populated_jobs() {
    let env = crate::credential_env::EnvGuard::isolated();
    let fixture = Fixture::new(&env);
    let daemon = fixture.daemon();
    let missing = "unknown-ไทย-日本語";
    let error = daemon
        .handle(Request::JobRuns {
            id: missing.into(),
            limit: None,
        })
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), format!("no job '{missing}'"));
    assert!(error.downcast_ref::<RequestFailure>().is_some());
    let job = daemon
        .with_store(|st| {
            st.create_job(
                "private history fixture",
                None,
                None,
                "2999-01-01T00:00:00Z",
                false,
                "user",
            )
        })
        .unwrap();
    assert_eq!(
        daemon
            .handle(Request::JobRuns {
                id: job.id.clone(),
                limit: None
            })
            .await
            .unwrap(),
        json!([])
    );
    daemon
        .with_store(|st| {
            st.job_run_start(&job.id, None, "schedule", "failed", "รายละเอียด 日本語")?;
            st.job_run_start(&job.id, None, "manual", "completed", "finished fixture")?;
            Ok(())
        })
        .unwrap();
    for limit in [None, Some(1), Some(0), Some(999)] {
        let expected = daemon
            .with_reader(|st| st.job_runs(&job.id, limit.unwrap_or(20).clamp(1, 500)))
            .unwrap();
        let actual = daemon
            .handle(Request::JobRuns {
                id: job.id.clone(),
                limit,
            })
            .await
            .unwrap();
        assert_eq!(actual, serde_json::to_value(expected).unwrap());
    }
    let unchanged = daemon
        .with_store(|st| st.get_job(&job.id))
        .unwrap()
        .unwrap();
    assert!(!unchanged.enabled);
    assert!(unchanged.last_run.is_none());
}

#[tokio::test]
async fn set_job_options_replaces_delivery_targets() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env);
    let job = f.due(None, None);
    f.daemon()
        .with_store(|st| {
            st.set_job_options(
                &job.id,
                None,
                Some(&json!({
                    "notify": true,
                    "webhook": "https://example.invalid/original"
                })),
            )
        })
        .unwrap();

    f.daemon()
        .handle(Request::SetJobOptions {
            id: job.id.clone(),
            overlap: None,
            deliver: Some(json!({"file": std::env::temp_dir().join("replacement.md")})),
        })
        .await
        .unwrap();
    assert_eq!(
        f.job(&job.id).deliver,
        Some(json!({"file": std::env::temp_dir().join("replacement.md")}))
    );

    f.daemon()
        .handle(Request::SetJobOptions {
            id: job.id.clone(),
            overlap: None,
            deliver: Some(json!({})),
        })
        .await
        .unwrap();
    assert!(f.job(&job.id).deliver.is_none());
}

#[tokio::test]
async fn concurrent_job_delivery_patches_do_not_restore_cleared_targets() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env);
    let job = f.due(None, None);
    f.daemon()
        .with_store(|st| {
            st.set_job_options(
                &job.id,
                None,
                Some(&json!({"webhook": "https://example.invalid/hook"})),
            )
        })
        .unwrap();

    let clear_webhook = f.daemon().handle(Request::PatchJobOptions {
        id: job.id.clone(),
        overlap: None,
        deliver: json!({"webhook": null}),
    });
    let enable_notify = f.daemon().handle(Request::PatchJobOptions {
        id: job.id.clone(),
        overlap: None,
        deliver: json!({"notify": true}),
    });
    let (clear_webhook, enable_notify) = tokio::join!(clear_webhook, enable_notify);
    clear_webhook.unwrap();
    enable_notify.unwrap();

    assert_eq!(f.job(&job.id).deliver, Some(json!({"notify": true})));

    f.daemon()
        .handle(Request::PatchJobOptions {
            id: job.id.clone(),
            overlap: None,
            deliver: json!({}),
        })
        .await
        .unwrap();
    assert!(f.job(&job.id).deliver.is_none());
}
