//! Correlated routing receipts. No timestamp join to the billing ledger and no
//! fabricated identity/cost backfill for historical model_events/task_stats.
use super::*;
use crate::{
    routing_observation::{Identity, Outcome, Record},
    routing_policy::{usage_usd, Stat},
    routing_recorder::Receipt,
    routing_task_observation::{Event, TaskOutcome, TaskRecord},
};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RoutingGc {
    pub calls: u64,
    pub tasks: u64,
    pub links: u64,
    pub fully_orphaned_links: u64,
    pub payload_bytes: u64,
    pub link_id_bytes: u64,
}

impl RoutingGc {
    pub fn items(self) -> u64 {
        self.calls + self.tasks + self.links
    }

    pub fn logical_bytes(self) -> u64 {
        self.payload_bytes + self.link_id_bytes
    }
}

#[derive(Default)]
struct RoutingRetentionPlan {
    calls: Vec<String>,
    tasks: Vec<String>,
    links: Vec<(String, String)>,
    fully_orphaned_links: u64,
    payload_bytes: u64,
    link_id_bytes: u64,
}

impl RoutingRetentionPlan {
    fn summary(&self) -> RoutingGc {
        RoutingGc {
            calls: self.calls.len() as u64,
            tasks: self.tasks.len() as u64,
            links: self.links.len() as u64,
            fully_orphaned_links: self.fully_orphaned_links,
            payload_bytes: self.payload_bytes,
            link_id_bytes: self.link_id_bytes,
        }
    }
}

fn retention_cutoffs(cfg: &crate::Config, now_ms: i64) -> Result<(String, bool)> {
    let now = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(now_ms)
        .ok_or_else(|| anyhow::anyhow!("routing retention time is out of range"))?;
    let mut cutoffs = BTreeMap::new();
    for (provider, pcfg) in std::iter::once((crate::config::DEFAULT_PROVIDER, &cfg.provider)).chain(
        cfg.providers
            .iter()
            .filter(|(name, _)| {
                !name.is_empty() && name.as_str() != crate::config::DEFAULT_PROVIDER
            })
            .map(|(name, pcfg)| (name.as_str(), pcfg)),
    ) {
        let Some(retention_days) = pcfg.routing_retention_days else {
            continue;
        };
        if retention_days == 0 {
            if provider == crate::config::DEFAULT_PROVIDER {
                anyhow::bail!("provider.routing_retention_days must be positive when set");
            }
            anyhow::bail!("providers.{provider}.routing_retention_days must be positive when set");
        }
        let days = retention_days.max(pcfg.routing_window_days);
        let cutoff = crate::routing_policy::window_start(now, days)?.timestamp_millis();
        cutoffs.insert(provider.to_owned(), cutoff);
    }
    let enabled = !cutoffs.is_empty();
    Ok((serde_json::to_string(&cutoffs)?, enabled))
}

const EXPIRED_TASKS_CTE: &str = "WITH limits AS (
 SELECT key AS provider, CAST(value AS INTEGER) AS cutoff FROM json_each(?1)),
 expired_tasks AS (
 SELECT t.id FROM routing_tasks t JOIN limits l ON l.provider=t.provider
 WHERE t.final=1 AND
 CASE WHEN json_valid(t.payload) THEN
   CASE WHEN json_type(t.payload,'$.routing_recorded_at_ms')='integer'
     THEN MAX(t.finished_at_ms,json_extract(t.payload,'$.routing_recorded_at_ms'))
     ELSE t.finished_at_ms END
 ELSE t.finished_at_ms END < l.cutoff)";

const CALL_RETENTION_PROVIDER_CTES: &str = "call_attempts AS (
 SELECT c.id,
   CASE WHEN a.type='object' THEN
     CASE WHEN json_type(a.value,'$.identity.provider')='text'
       THEN json_extract(a.value,'$.identity.provider') END
   END AS provider
 FROM routing_calls c
 JOIN json_each(
   CASE WHEN json_valid(c.payload) THEN
     CASE WHEN json_type(c.payload,'$.resource_only')='true'
           AND json_type(c.payload,'$.attempts')='array'
       THEN json_extract(c.payload,'$.attempts')
       ELSE '[]' END
   ELSE '[]' END
 ) AS a
 WHERE c.provider IS NULL
), call_providers AS (
 SELECT c.id,c.provider FROM routing_calls c WHERE c.provider IS NOT NULL
 UNION ALL
 SELECT id,MIN(provider) FROM call_attempts
 GROUP BY id
 HAVING COUNT(*)=COUNT(provider)
    AND COUNT(DISTINCT provider)=1
    AND MIN(provider)<>''
)";

pub(super) const SCHEMA: &str = "
CREATE TABLE routing_calls (
 id TEXT PRIMARY KEY, finished_at_ms INTEGER NOT NULL,
 provider TEXT, endpoint TEXT, model TEXT, payload TEXT NOT NULL);
CREATE INDEX routing_calls_window ON routing_calls(provider,endpoint,finished_at_ms);
CREATE TABLE routing_tasks (
 id TEXT PRIMARY KEY, finished_at_ms INTEGER NOT NULL, role TEXT,
 provider TEXT, endpoint TEXT, model TEXT, final INTEGER NOT NULL CHECK(final IN(0,1)),
 payload TEXT NOT NULL);
CREATE INDEX routing_tasks_window ON routing_tasks(role,provider,endpoint,finished_at_ms);
CREATE TABLE routing_call_tasks (
 call_id TEXT NOT NULL, task_id TEXT NOT NULL, PRIMARY KEY(call_id,task_id));
CREATE INDEX routing_calls_for_task ON routing_call_tasks(task_id,call_id);
";

fn routing_payload<T: serde::Serialize>(record: &T, recorded_at_ms: i64) -> Result<String> {
    let mut payload = serde_json::to_value(record)?;
    let object = payload
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("routing receipt payload must be an object"))?;
    object.insert(
        "routing_recorded_at_ms".into(),
        serde_json::json!(recorded_at_ms),
    );
    Ok(payload.to_string())
}
fn eligible(record: &Record) -> Option<(&Identity, bool)> {
    if record.truncated {
        return None;
    }
    match &record.outcome {
        Outcome::Success(identity) => Some((identity, true)),
        Outcome::ContractFailure(identity) => Some((identity, false)),
        Outcome::Neutral(_) => None,
    }
}
const ROUTING_TASK_BATCH: usize = 64;

struct Repricing<'a> {
    cfg: &'a crate::Config,
    endpoints: HashMap<String, Option<String>>,
}

impl<'a> Repricing<'a> {
    fn new(cfg: &'a crate::Config, provider: &str, endpoint: String) -> Self {
        Self {
            cfg,
            endpoints: [(provider.to_owned(), Some(endpoint))].into(),
        }
    }

    fn matches_endpoint(&mut self, identity: &Identity) -> bool {
        let provider = &identity.provider;
        if let Some(endpoint) = self.endpoints.get(provider) {
            return endpoint.as_deref() == Some(identity.endpoint.as_str());
        }
        let endpoint = self
            .cfg
            .provider_cfg_ref(Some(provider))
            .ok()
            .map(|cfg| crate::tokens::provider_key(provider, cfg));
        let matches = endpoint.as_deref() == Some(identity.endpoint.as_str());
        self.endpoints.insert(provider.clone(), endpoint);
        matches
    }
}

#[derive(Clone, Copy)]
struct TaskCost {
    calls: u64,
    cost: Cost,
}

struct TaskCandidate {
    id: String,
    identity: Identity,
    good: bool,
    elapsed_ms: u64,
    expected_calls: u64,
}

#[derive(Clone, Copy, Default)]
struct Cost {
    usd: Option<f64>,
    tokens: Option<f64>,
}
impl Cost {
    fn zero() -> Self {
        Self {
            usd: Some(0.0),
            tokens: Some(0.0),
        }
    }
    fn add_call(&mut self, record: &Record, pricing: &mut Repricing<'_>) {
        if record.truncated {
            self.usd = None;
            self.tokens = None;
        }
        for attempt in record.attempts.iter().filter(|a| a.sent) {
            let usage = attempt.usage.as_ref();
            let usd = usage.filter(|_| attempt.response_complete).and_then(|u| {
                // Reported money survives endpoint removal; token repricing
                // needs the same current endpoint identity, not just a name.
                if let Some(cost) = u.cost.filter(|c| c.is_finite() && *c >= 0.0) {
                    return Some(cost);
                }
                pricing
                    .matches_endpoint(&attempt.identity)
                    .then(|| {
                        usage_usd(
                            pricing.cfg,
                            &attempt.identity.provider,
                            &attempt.identity.model,
                            u,
                        )
                    })
                    .flatten()
            });
            self.usd = self
                .usd
                .zip(usd)
                .map(|(a, b)| a + b)
                .filter(|n| n.is_finite());
            let tokens = usage
                .filter(|u| attempt.response_complete && u.reported & 3 == 3)
                .and_then(|u| u.prompt_tokens.checked_add(u.completion_tokens))
                .map(|n| n as f64);
            self.tokens = self
                .tokens
                .zip(tokens)
                .map(|(a, b)| a + b)
                .filter(|n| n.is_finite());
        }
    }
}
fn accumulate(
    stats: &mut BTreeMap<String, Stat>,
    identity: &Identity,
    good: bool,
    ms: Option<u64>,
    cost: Cost,
) {
    let stat = stats.entry(identity.model.clone()).or_insert_with(|| Stat {
        model: identity.model.clone(),
        usd: Some(0.0),
        total_tokens: Some(0.0),
        ..Default::default()
    });
    stat.samples += 1;
    stat.good += i64::from(good);
    stat.total_ms += ms.unwrap_or_default() as f64;
    stat.total_tokens = stat.total_tokens.zip(cost.tokens).map(|(a, b)| a + b);
    stat.usd = stat.usd.zip(cost.usd).map(|(a, b)| a + b);
}
impl Store {
    pub(crate) fn routing_receipt_usage(&self) -> Result<serde_json::Value> {
        let table = |sql: &str| -> Result<(i64, i64)> {
            Ok(self
                .conn
                .query_row(sql, [], |row| Ok((row.get(0)?, row.get(1)?)))?)
        };
        let (calls, call_payload_bytes) = table(
            "SELECT COUNT(*),COALESCE(SUM(length(CAST(payload AS BLOB))),0) FROM routing_calls",
        )?;
        let (tasks, task_payload_bytes) = table(
            "SELECT COUNT(*),COALESCE(SUM(length(CAST(payload AS BLOB))),0) FROM routing_tasks",
        )?;
        let (links, link_id_bytes) = table(
            "SELECT COUNT(*),COALESCE(SUM(length(CAST(call_id AS BLOB))+length(CAST(task_id AS BLOB))),0) FROM routing_call_tasks",
        )?;
        Ok(serde_json::json!({
            "calls": {"rows": calls, "payload_bytes": call_payload_bytes},
            "tasks": {"rows": tasks, "payload_bytes": task_payload_bytes},
            "links": {"rows": links, "id_bytes": link_id_bytes},
        }))
    }

    pub(crate) fn routing_receipt_gc(
        &self,
        cfg: &crate::Config,
        now_ms: i64,
        dry_run: bool,
    ) -> Result<RoutingGc> {
        let (cutoffs, retention_enabled) = retention_cutoffs(cfg, now_ms)?;
        if dry_run {
            return self
                .read_transaction(|store| store.routing_retention_plan(&cutoffs, retention_enabled))
                .map(|plan| plan.summary());
        }
        self.transaction(|store| {
            let plan = store.routing_retention_plan(&cutoffs, retention_enabled)?;
            store.delete_routing_retention_plan(&plan)?;
            Ok(plan.summary())
        })
    }

    fn routing_retention_plan(
        &self,
        cutoffs: &str,
        retention_enabled: bool,
    ) -> Result<RoutingRetentionPlan> {
        let mut plan = RoutingRetentionPlan::default();
        let task_sql = format!(
            "{EXPIRED_TASKS_CTE} SELECT t.id,length(CAST(t.payload AS BLOB)) FROM routing_tasks t JOIN expired_tasks e ON e.id=t.id ORDER BY t.id"
        );
        let mut tasks = self.ps(&task_sql)?;
        for row in tasks.query_map([cutoffs], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })? {
            let (id, bytes) = row?;
            plan.tasks.push(id);
            plan.payload_bytes = plan.payload_bytes.saturating_add(bytes.max(0) as u64);
        }

        let link_sql = format!(
            "{EXPIRED_TASKS_CTE} SELECT l.call_id,l.task_id,
             length(CAST(l.call_id AS BLOB))+length(CAST(l.task_id AS BLOB)),
             (NOT EXISTS(SELECT 1 FROM routing_calls c WHERE c.id=l.call_id)
                AND NOT EXISTS(SELECT 1 FROM routing_tasks t WHERE t.id=l.task_id))
             FROM routing_call_tasks l
             WHERE EXISTS(SELECT 1 FROM expired_tasks e WHERE e.id=l.task_id)
                OR (?2=1
                    AND NOT EXISTS(SELECT 1 FROM routing_calls c WHERE c.id=l.call_id)
                    AND NOT EXISTS(SELECT 1 FROM routing_tasks t WHERE t.id=l.task_id))
             ORDER BY l.call_id,l.task_id"
        );
        let mut links = self.ps(&link_sql)?;
        for row in links.query_map(params![cutoffs, retention_enabled], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, bool>(3)?,
            ))
        })? {
            let (call_id, task_id, bytes, orphan) = row?;
            plan.links.push((call_id, task_id));
            if orphan {
                plan.fully_orphaned_links += 1;
            }
            plan.link_id_bytes = plan.link_id_bytes.saturating_add(bytes.max(0) as u64);
        }

        let call_sql = format!(
            "{EXPIRED_TASKS_CTE}, {CALL_RETENTION_PROVIDER_CTES}
             SELECT c.id,length(CAST(c.payload AS BLOB)) FROM routing_calls c
             JOIN call_providers cp ON cp.id=c.id
             JOIN limits l ON l.provider=cp.provider
             WHERE CASE WHEN json_valid(c.payload) THEN
               CASE WHEN json_type(c.payload,'$.routing_recorded_at_ms')='integer'
                 THEN MAX(c.finished_at_ms,json_extract(c.payload,'$.routing_recorded_at_ms'))
                 ELSE c.finished_at_ms END
             ELSE c.finished_at_ms END < l.cutoff
             AND NOT EXISTS(
               SELECT 1 FROM routing_call_tasks lnk
               LEFT JOIN routing_tasks t ON t.id=lnk.task_id
               WHERE lnk.call_id=c.id
                 AND (t.id IS NULL
                   OR NOT EXISTS(SELECT 1 FROM expired_tasks e WHERE e.id=t.id)))
             ORDER BY c.id"
        );
        let mut calls = self.ps(&call_sql)?;
        for row in calls.query_map([cutoffs], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })? {
            let (id, bytes) = row?;
            plan.calls.push(id);
            plan.payload_bytes = plan.payload_bytes.saturating_add(bytes.max(0) as u64);
        }
        Ok(plan)
    }

    fn delete_routing_retention_plan(&self, plan: &RoutingRetentionPlan) -> Result<()> {
        for (call_id, task_id) in &plan.links {
            self.ex(
                "DELETE FROM routing_call_tasks WHERE call_id=?1 AND task_id=?2",
                params![call_id, task_id],
            )?;
        }
        for id in &plan.calls {
            self.ex("DELETE FROM routing_calls WHERE id=?1", params![id])?;
        }
        for id in &plan.tasks {
            self.ex("DELETE FROM routing_tasks WHERE id=?1", params![id])?;
        }
        Ok(())
    }

    /// Current provider-scoped choice and the windowed evidence used to pick it.
    pub fn routing_auto_choice(
        &self,
        cfg: &crate::Config,
        provider: &str,
        complex: bool,
    ) -> Result<Option<crate::routing_policy::Choice>> {
        let pcfg = cfg.provider_cfg(Some(provider))?;
        let now = chrono::Utc::now();
        let stats = self.routing_call_stats(cfg, provider, now)?;
        let mut choice = crate::routing_policy::select_auto(&pcfg, &stats, complex)?;
        if let Some(choice) = &mut choice {
            choice.explanation["provider"] = serde_json::json!(provider);
            choice.explanation["window_days"] = serde_json::json!(pcfg.routing_window_days);
            choice.explanation["as_of"] = serde_json::json!(now.to_rfc3339());
        }
        Ok(choice)
    }
    pub(crate) fn routing_role_choice(
        &self,
        cfg: &crate::Config,
        role: &str,
        provider: &str,
        candidates: &[String],
        explore: bool,
    ) -> Result<Option<crate::routing_policy::Choice>> {
        let pcfg = cfg.provider_cfg(Some(provider))?;
        let now = chrono::Utc::now();
        let stats = self.routing_task_stats(cfg, role, provider, now)?;
        let mut choice = crate::routing_policy::select_task(
            &pcfg,
            candidates,
            &stats,
            cfg.tools.task_min_samples,
            cfg.tools.task_quality_bar,
            explore,
        )?;
        if let Some(choice) = &mut choice {
            choice.explanation["provider"] = serde_json::json!(provider);
            choice.explanation["window_days"] = serde_json::json!(pcfg.routing_window_days);
            choice.explanation["as_of"] = serde_json::json!(now.to_rfc3339());
        }
        Ok(choice)
    }
    #[cfg(test)]
    pub(crate) fn routing_task_final_persisted(&self, task_id: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM routing_tasks WHERE id=?1 AND final=1)",
            params![task_id],
            |row| row.get(0),
        )?)
    }

    /// Called with a detached serialized batch. Callbacks never hold this Store
    /// or execute SQL; an error leaves the caller's exact receipts retryable.
    pub(crate) fn record_routing(&self, receipts: &[Receipt]) -> Result<()> {
        let recorded_at_ms = chrono::Utc::now().timestamp_millis();
        self.transaction(|st| {
            for receipt in receipts {
                match receipt {
                    Receipt::Call(record)=> {
                        let identity=eligible(record).map(|(id,_)|id);
                        st.ex("INSERT OR IGNORE INTO routing_calls(id,finished_at_ms,provider,endpoint,model,payload) VALUES(?1,?2,?3,?4,?5,?6)",params![record.id,record.finished_at_ms,identity.map(|i|&i.provider),identity.map(|i|&i.endpoint),identity.map(|i|&i.model),routing_payload(record, recorded_at_ms)?])?;
                        for task_id in &record.task_ids {
                            st.ex("INSERT OR IGNORE INTO routing_call_tasks(call_id,task_id) VALUES(?1,?2)",params![record.id,task_id])?;
                        }
                    }
                    Receipt::Task(event)=>{
                        let (record,finalized)=match event{Event::Closed(r)=>(r,false),Event::Final(r)=>(r,true)};
                        let identity=record.responsible.as_ref();
                        st.ex("INSERT INTO routing_tasks(id,finished_at_ms,role,provider,endpoint,model,final,payload) VALUES(?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(id) DO UPDATE SET finished_at_ms=excluded.finished_at_ms,role=excluded.role,provider=excluded.provider,endpoint=excluded.endpoint,model=excluded.model,final=excluded.final,payload=excluded.payload WHERE routing_tasks.final=0 AND excluded.final=1",params![record.id,record.finished_at_ms,record.role,identity.map(|i|&i.provider),identity.map(|i|&i.endpoint),identity.map(|i|&i.model),finalized,routing_payload(record, recorded_at_ms)?])?;
                    }
                }
            }
            Ok(())
        })
    }
    pub(crate) fn routing_call_stats(
        &self,
        cfg: &crate::Config,
        provider: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<Stat>> {
        let pcfg = cfg.provider_cfg_ref(Some(provider))?;
        let since =
            crate::routing_policy::window_start(now, pcfg.routing_window_days)?.timestamp_millis();
        let endpoint = crate::tokens::provider_key(provider, pcfg);
        let mut query=self.ps("SELECT payload FROM routing_calls WHERE provider=?1 AND endpoint=?2 AND finished_at_ms>=?3 AND finished_at_ms<=?4 ORDER BY id")?;
        let mut rows = query.query(params![provider, endpoint, since, now.timestamp_millis()])?;
        let mut pricing = Repricing::new(cfg, provider, endpoint);
        let mut stats = BTreeMap::new();
        while let Some(row) = rows.next()? {
            let record: Record = serde_json::from_str(row.get_ref(0)?.as_str()?)?;
            let Some((identity, good)) = eligible(&record) else {
                continue;
            };
            // Unstopped logical clocks are not zero-latency successes.
            if record.elapsed_ms.is_none() {
                continue;
            }
            let identity = identity.clone();
            let mut cost = Cost::zero();
            cost.add_call(&record, &mut pricing);
            accumulate(&mut stats, &identity, good, record.elapsed_ms, cost);
        }
        Ok(stats.into_values().collect())
    }
    pub(crate) fn routing_task_stats(
        &self,
        cfg: &crate::Config,
        role: &str,
        provider: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<Stat>> {
        self.read_transaction(|store| {
            let pcfg = cfg.provider_cfg_ref(Some(provider))?;
            let since =
                crate::routing_policy::window_start(now, pcfg.routing_window_days)?.timestamp_millis();
            let endpoint = crate::tokens::provider_key(provider, pcfg);
            let mut query=store.ps("SELECT r.payload,t.outcome,run.rating,run.followup FROM routing_tasks r JOIN task_stats t ON t.id=r.id LEFT JOIN runs run ON run.id=t.run_id WHERE r.role=?1 AND r.provider=?2 AND r.endpoint=?3 AND r.final=1 AND r.finished_at_ms>=?4 AND r.finished_at_ms<=?5 ORDER BY r.id")?;
            let mut rows = query.query(params![
                role,
                provider,
                endpoint,
                since,
                now.timestamp_millis()
            ])?;
            let mut pricing = Repricing::new(cfg, provider, endpoint);
            let mut stats = BTreeMap::new();
            let mut tasks = Vec::with_capacity(ROUTING_TASK_BATCH);
            while let Some(row) = rows.next()? {
                let record: TaskRecord = serde_json::from_str(row.get_ref(0)?.as_str()?)?;
                if record.mixed || !record.capture_complete {
                    continue;
                }
                let (Some(identity), Some(elapsed_ms)) =
                    (record.responsible, record.elapsed_ms)
                else {
                    continue;
                };
                let mut good = match record.outcome {
                    TaskOutcome::Completed => true,
                    TaskOutcome::ContractFailure => false,
                    TaskOutcome::Neutral(_) => continue,
                };
                let feedback: Option<String> = row.get(1)?;
                let rating: Option<String> = row.get(2)?;
                let followup: Option<String> = row.get(3)?;
                if rating.as_deref() == Some("bad")
                    || matches!(followup.as_deref(), Some("edited" | "corrected"))
                    || matches!(
                        feedback.as_deref(),
                        Some("respawned" | "rated_bad" | "edited" | "corrected")
                    )
                {
                    good = false;
                }
                tasks.push(TaskCandidate {
                    id: record.id,
                    identity,
                    good,
                    elapsed_ms,
                    expected_calls: record.expected_calls,
                });
                if tasks.len() == ROUTING_TASK_BATCH {
                    store.routing_task_batch(&mut tasks, &mut pricing, &mut stats)?;
                }
            }
            if !tasks.is_empty() {
                store.routing_task_batch(&mut tasks, &mut pricing, &mut stats)?;
            }
            Ok(stats.into_values().collect())
        })
    }

    fn routing_task_batch(
        &self,
        tasks: &mut Vec<TaskCandidate>,
        pricing: &mut Repricing<'_>,
        stats: &mut BTreeMap<String, Stat>,
    ) -> Result<()> {
        let ids = serde_json::to_string(&tasks.iter().map(|task| &task.id).collect::<Vec<_>>())?;
        let mut calls = self.ps("SELECT t.task_id,r.payload FROM routing_call_tasks t
             JOIN routing_calls r ON r.id=t.call_id
             WHERE t.task_id IN (SELECT value FROM json_each(?1))
             ORDER BY t.task_id,t.call_id")?;
        let mut rows = calls.query([ids])?;
        let mut costs = BTreeMap::<String, TaskCost>::new();
        while let Some(row) = rows.next()? {
            let task_id = row.get_ref(0)?.as_str()?;
            let record: Record = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
            let aggregate = match costs.get_mut(task_id) {
                Some(aggregate) => aggregate,
                None => costs.entry(task_id.to_owned()).or_insert_with(|| TaskCost {
                    calls: 0,
                    cost: Cost::zero(),
                }),
            };
            aggregate.calls = aggregate.calls.saturating_add(1);
            aggregate.cost.add_call(&record, pricing);
        }
        // Accumulate in the original task order and only use complete
        // evidence, even when one call contributes to several tasks.
        for task in tasks.drain(..) {
            if let Some(total) = costs.get(&task.id) {
                if total.calls == task.expected_calls {
                    accumulate(
                        stats,
                        &task.identity,
                        task.good,
                        Some(task.elapsed_ms),
                        total.cost,
                    );
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        provider::Usage,
        routing_observation::{AttemptRecord, Neutral},
    };
    fn identity(cfg: &crate::Config, model: &str) -> Identity {
        Identity::new("default", &cfg.provider, model)
    }
    #[test]
    fn alias_and_target_share_observation_identity() {
        let mut cfg = crate::Config::default();
        cfg.provider.aliases.insert("fast".into(), "middle".into());
        cfg.provider
            .aliases
            .insert("middle".into(), "real-model".into());

        assert_eq!(identity(&cfg, "fast"), identity(&cfg, "real-model"));
    }
    fn record(cfg: &crate::Config, model: &str, cost: Option<f64>, time: i64) -> Record {
        let id = identity(cfg, model);
        Record {
            id: uuid::Uuid::new_v4().to_string(),
            outcome: Outcome::Success(id.clone()),
            attempts: vec![AttemptRecord {
                id: uuid::Uuid::new_v4().to_string(),
                identity: id,
                sent: true,
                status: Some(200),
                neutral: None,
                usage: Some(Usage {
                    prompt_tokens: 3,
                    completion_tokens: 2,
                    reported: 3,
                    cost,
                    ..Default::default()
                }),
                response_complete: true,
            }],
            task_ids: vec![],
            resource_only: false,
            truncated: false,
            started_at_ms: time - 50,
            finished_at_ms: time,
            elapsed_ms: Some(50),
        }
    }
    fn set_record_model(record: &mut Record, model: &str) {
        match &mut record.outcome {
            Outcome::Success(identity) | Outcome::ContractFailure(identity) => {
                identity.model = model.into();
            }
            Outcome::Neutral(_) => unreachable!(),
        }
        for attempt in &mut record.attempts {
            attempt.identity.model = model.into();
        }
    }
    fn task_record(record: &Record, id: &str) -> TaskRecord {
        TaskRecord {
            id: id.into(),
            role: Some("worker".into()),
            parent_ids: vec![],
            outcome: TaskOutcome::Completed,
            responsible: eligible(record).map(|(id, _)| id.clone()),
            mixed: false,
            expected_calls: 1,
            capture_complete: true,
            started_at_ms: record.started_at_ms,
            finished_at_ms: record.finished_at_ms,
            elapsed_ms: Some(100),
        }
    }
    fn legacy(st: &Store, id: &str) {
        st.record_task_with_id(
            id,
            "worker",
            "fixture-actual",
            "",
            "",
            "",
            100,
            5,
            1,
            "completed",
        )
        .unwrap();
    }
    #[test]
    fn direct_routing_stats_reads_preserve_legacy_physical_models() {
        let st = Store::open_in_memory().unwrap();
        let mut cfg = crate::Config::default();
        cfg.provider.aliases.insert("fast".into(), "middle".into());
        cfg.provider
            .aliases
            .insert("middle".into(), "real-model".into());
        let now = chrono::Utc::now();
        let time = now.timestamp_millis();

        let mut alias_call = record(&cfg, "real-model", Some(0.02), time);
        set_record_model(&mut alias_call, "middle");
        let target_call = record(&cfg, "real-model", Some(0.03), time);
        st.record_routing(&[Receipt::Call(alias_call), Receipt::Call(target_call)])
            .unwrap();

        let call_stats = st.routing_call_stats(&cfg, "default", now).unwrap();
        assert_eq!(call_stats.len(), 2);
        assert!(call_stats
            .iter()
            .any(|stat| stat.model == "middle" && stat.samples == 1));
        assert!(call_stats
            .iter()
            .any(|stat| stat.model == "real-model" && stat.samples == 1));

        let alias_id = "legacy-alias-task";
        let target_id = "target-task";
        let mut alias_task_call = record(&cfg, "real-model", Some(0.04), time);
        set_record_model(&mut alias_task_call, "middle");
        alias_task_call.task_ids.push(alias_id.into());
        let alias_task = task_record(&alias_task_call, alias_id);
        let mut target_task_call = record(&cfg, "real-model", Some(0.05), time);
        target_task_call.task_ids.push(target_id.into());
        let target_task = task_record(&target_task_call, target_id);
        legacy(&st, alias_id);
        legacy(&st, target_id);
        st.record_routing(&[
            Receipt::Call(alias_task_call),
            Receipt::Task(Event::Final(alias_task)),
            Receipt::Call(target_task_call),
            Receipt::Task(Event::Final(target_task)),
        ])
        .unwrap();

        let task_stats = st
            .routing_task_stats(&cfg, "worker", "default", now)
            .unwrap();
        assert_eq!(task_stats.len(), 2);
        assert!(task_stats
            .iter()
            .any(|stat| stat.model == "middle" && stat.samples == 1));
        assert!(task_stats
            .iter()
            .any(|stat| stat.model == "real-model" && stat.samples == 1));
    }
    #[test]
    fn window_and_endpoint_scope_do_not_backfill_legacy_rows_or_count_neutral_spend() {
        let st = Store::open_in_memory().unwrap();
        let cfg = crate::Config::default();
        let now = chrono::Utc::now();
        st.record_model_outcome("legacy", true, 1).unwrap();
        let good = record(&cfg, "served", Some(0.2), now.timestamp_millis());
        let mut old = good.clone();
        old.id = "old".into();
        old.finished_at_ms = (now - chrono::Duration::days(31)).timestamp_millis();
        let mut other = good.clone();
        other.id = "other-endpoint".into();
        if let Outcome::Success(id) = &mut other.outcome {
            id.endpoint = "different".into();
        }
        let mut neutral = good.clone();
        neutral.id = "neutral".into();
        neutral.outcome = Outcome::Neutral(Neutral::Auth);
        st.record_routing(&[
            Receipt::Call(good.clone()),
            Receipt::Call(old),
            Receipt::Call(other),
            Receipt::Call(neutral),
        ])
        .unwrap();
        let stats = st.routing_call_stats(&cfg, "default", now).unwrap();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].model, "served");
        assert_eq!(stats[0].samples, 1);
        assert_eq!(stats[0].usd, Some(0.2));
        let mut changed = cfg.clone();
        changed.provider.base_url = "https://other.invalid".into();
        assert!(st
            .routing_call_stats(&changed, "default", now)
            .unwrap()
            .is_empty());
        let mut invalid = cfg;
        invalid.provider.routing_window_days = 0;
        assert!(st.routing_call_stats(&invalid, "default", now).is_err());
    }
    #[test]
    fn eligible_fallback_uses_all_attempt_spend_unknown_is_not_free_and_unsent_is_not_billed() {
        let st = Store::open_in_memory().unwrap();
        let cfg = crate::Config::default();
        let now = chrono::Utc::now();
        let mut call = record(&cfg, "served", Some(0.006), now.timestamp_millis());
        let mut failed = call.attempts[0].clone();
        failed.id = "failed".into();
        failed.identity.model = "requested".into();
        failed.status = Some(404);
        failed.neutral = Some(Neutral::Unavailable);
        failed.usage.as_mut().unwrap().cost = Some(0.004);
        call.attempts.insert(0, failed);
        let mut unsent = call.attempts[0].clone();
        unsent.id = "unsent".into();
        unsent.sent = false;
        unsent.usage = None;
        call.attempts.push(unsent);
        st.record_routing(&[Receipt::Call(call.clone()), Receipt::Call(call.clone())])
            .unwrap();
        let stats = st.routing_call_stats(&cfg, "default", now).unwrap();
        assert_eq!(stats[0].samples, 1);
        assert!((stats[0].usd.unwrap() - 0.01).abs() < 1e-12);
        assert_eq!(stats[0].total_tokens, Some(10.0));
        let mut partial = call;
        partial.id = "partial".into();
        partial.attempts[0].response_complete = false;
        st.record_routing(&[Receipt::Call(partial)]).unwrap();
        let stats = st.routing_call_stats(&cfg, "default", now).unwrap();
        assert_eq!(stats[0].samples, 2);
        assert_eq!(stats[0].usd, None);
        assert_eq!(stats[0].total_tokens, None);
    }
    #[test]
    fn exact_task_links_require_finalization_and_all_receipts_then_follow_exact_feedback_id() {
        let st = Store::open_in_memory().unwrap();
        let cfg = crate::Config::default();
        let now = chrono::Utc::now();
        let mut call = record(&cfg, "actual", Some(0.1), now.timestamp_millis());
        call.task_ids = vec!["task-exact".into()];
        let task = task_record(&call, "task-exact");
        legacy(&st, "task-exact");
        st.record_routing(&[
            Receipt::Task(Event::Closed(task.clone())),
            Receipt::Call(call.clone()),
        ])
        .unwrap();
        assert!(st
            .routing_task_stats(&cfg, "worker", "default", now)
            .unwrap()
            .is_empty());
        st.record_routing(&[Receipt::Task(Event::Final(task.clone()))])
            .unwrap();
        assert_eq!(
            st.routing_task_stats(&cfg, "worker", "default", now)
                .unwrap()[0]
                .good,
            1
        );
        // An unrelated legacy task at the same timestamp/model cannot rate it.
        st.ex("INSERT INTO task_stats(id,role,model,task_hash,ms,tokens,turns,outcome,created_at) VALUES(?1,'worker','actual','',1,1,1,'rated_bad',?2)",params!["unrelated",now.to_rfc3339()]).unwrap();
        assert_eq!(
            st.routing_task_stats(&cfg, "worker", "default", now)
                .unwrap()[0]
                .good,
            1
        );
        st.ex(
            "UPDATE task_stats SET outcome='rated_bad' WHERE id='task-exact'",
            [],
        )
        .unwrap();
        assert_eq!(
            st.routing_task_stats(&cfg, "worker", "default", now)
                .unwrap()[0]
                .good,
            0
        );
        // A duplicate Final cannot rewrite immutable serving/outcome evidence.
        let mut altered = task.clone();
        altered.responsible.as_mut().unwrap().model = "forged".into();
        st.record_routing(&[Receipt::Task(Event::Final(altered))])
            .unwrap();
        assert_eq!(
            st.routing_task_stats(&cfg, "worker", "default", now)
                .unwrap()[0]
                .model,
            "actual"
        );
        // A delayed retry of Closed never overwrites a finalized receipt.
        st.record_routing(&[Receipt::Task(Event::Closed(task))])
            .unwrap();
        assert_eq!(
            st.routing_task_stats(&cfg, "worker", "default", now)
                .unwrap()[0]
                .samples,
            1
        );
        let mut missing = call.clone();
        missing.id = "another-call".into();
        missing.task_ids = vec!["late-task".into()];
        let late = task_record(&missing, "late-task");
        legacy(&st, "late-task");
        st.record_routing(&[Receipt::Task(Event::Final(late))])
            .unwrap();
        assert_eq!(
            st.routing_task_stats(&cfg, "worker", "default", now)
                .unwrap()[0]
                .samples,
            1
        );
        st.record_routing(&[Receipt::Call(missing)]).unwrap();
        assert_eq!(
            st.routing_task_stats(&cfg, "worker", "default", now)
                .unwrap()[0]
                .samples,
            2
        );
    }
    #[test]
    fn task_cost_includes_incidental_models_without_relabeling_responsible_identity() {
        let st = Store::open_in_memory().unwrap();
        let cfg = crate::Config::default();
        let now = chrono::Utc::now();
        let mut responsible = record(&cfg, "agent", Some(0.1), now.timestamp_millis());
        responsible.task_ids = vec!["parent".into()];
        let mut resource = record(&cfg, "tool-model", Some(0.3), now.timestamp_millis());
        resource.task_ids = vec!["child".into(), "parent".into()];
        resource.resource_only = true;
        resource.outcome = Outcome::Neutral(Neutral::Unknown);
        let mut parent = task_record(&responsible, "parent");
        legacy(&st, "parent");
        parent.expected_calls = 2;
        st.record_routing(&[
            Receipt::Call(responsible),
            Receipt::Call(resource),
            Receipt::Task(Event::Final(parent)),
        ])
        .unwrap();
        let stats = st
            .routing_task_stats(&cfg, "worker", "default", now)
            .unwrap();
        assert_eq!(stats[0].model, "agent");
        assert!((stats[0].usd.unwrap() - 0.4).abs() < 1e-12);
    }
    #[test]
    fn routing_task_batches_share_calls_and_preserve_counts_and_costs() {
        use rusqlite::ffi;
        use std::{
            cell::Cell,
            ffi::{c_int, c_uint, c_void, CStr},
        };

        unsafe extern "C" fn count_batches(
            _: c_uint,
            data: *mut c_void,
            _: *mut c_void,
            sql: *mut c_void,
        ) -> c_int {
            // SAFETY: SQLITE_TRACE_STMT supplies a NUL-terminated SQL string.
            // The caller owns this Cell for the duration of the registered trace.
            let sql = unsafe { CStr::from_ptr(sql.cast()) };
            if sql.to_bytes().starts_with(b"SELECT t.task_id,r.payload") {
                let count = unsafe { &*data.cast::<Cell<usize>>() };
                count.set(count.get() + 1);
            }
            0
        }

        let count = Cell::new(0usize);
        let st = Store::open_in_memory().unwrap();
        let mut cfg = crate::Config::default();
        cfg.provider.prices.insert(
            "shared".into(),
            crate::config::ModelPrice {
                input: 250_000.0,
                ..Default::default()
            },
        );
        let now = chrono::Utc::now();
        let n = 2 * ROUTING_TASK_BATCH + 5;
        let mut shared = record(&cfg, "shared", None, now.timestamp_millis());
        let usage = shared.attempts[0].usage.as_mut().unwrap();
        usage.prompt_tokens = 1;
        usage.cached_tokens = 0;
        usage.cache_write_tokens = 0;
        let mut receipts = Vec::new();
        for i in 0..n {
            let id = format!("task-{i:04}");
            let mut own = record(&cfg, "agent", Some(0.125), now.timestamp_millis());
            own.task_ids.push(id.clone());
            let mut task = task_record(&own, &id);
            task.expected_calls = if i == n - 1 { 3 } else { 2 };
            legacy(&st, &id);
            if i == 0 {
                st.ex(
                    "UPDATE task_stats SET outcome='rated_bad' WHERE id=?1",
                    params![id],
                )
                .unwrap();
            }
            shared.task_ids.push(id);
            receipts.extend([Receipt::Call(own), Receipt::Task(Event::Final(task))]);
        }
        receipts.push(Receipt::Call(shared));
        st.record_routing(&receipts).unwrap();

        // SAFETY: this handle remains open throughout the trace; SQLite calls
        // the callback synchronously and we unregister before examining results.
        let handle = unsafe { st.conn.handle() };
        assert_eq!(
            unsafe {
                ffi::sqlite3_trace_v2(
                    handle,
                    ffi::SQLITE_TRACE_STMT as c_uint,
                    Some(count_batches),
                    (&count as *const Cell<usize>).cast_mut().cast(),
                )
            },
            ffi::SQLITE_OK
        );
        let result = st.routing_task_stats(&cfg, "worker", "default", now);
        unsafe { ffi::sqlite3_trace_v2(handle, 0, None, std::ptr::null_mut()) };
        let stats = result.unwrap();
        assert_eq!(
            count.get(),
            3,
            "one linked-call read per bounded task batch"
        );
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].model, "agent");
        assert_eq!(stats[0].samples, n as i64 - 1);
        assert_eq!(stats[0].good, n as i64 - 2);
        assert_eq!(stats[0].usd, Some((n - 1) as f64 * 0.375));
    }

    #[test]
    fn transaction_failure_keeps_no_partial_receipts_and_raw_usage_roundtrips() {
        let st = Store::open_in_memory().unwrap();
        let cfg = crate::Config::default();
        let time = chrono::Utc::now().timestamp_millis();
        let mut call = record(&cfg, "actual", Some(0.0), time);
        let usage = call.attempts[0].usage.as_mut().unwrap();
        usage.cost_unknown = true;
        usage.reported = 1;
        usage.cache_write_tokens = 9;
        usage.reasoning_tokens = 5;
        st.conn.execute_batch("CREATE TRIGGER refuse_routing BEFORE INSERT ON routing_call_tasks BEGIN SELECT RAISE(ABORT,'private failure'); END;").unwrap();
        call.task_ids = vec!["private-task".into()];
        assert!(st.record_routing(&[Receipt::Call(call.clone())]).is_err());
        assert_eq!(
            st.conn
                .query_row("SELECT COUNT(*) FROM routing_calls", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        st.conn
            .execute_batch("DROP TRIGGER refuse_routing")
            .unwrap();
        st.record_routing(&[Receipt::Call(call)]).unwrap();
        let raw: String = st
            .conn
            .query_row("SELECT payload FROM routing_calls", [], |r| r.get(0))
            .unwrap();
        let receipt: Record = serde_json::from_str(&raw).unwrap();
        let u = receipt.attempts[0].usage.unwrap();
        assert!(u.cost_unknown);
        assert_eq!(u.reported, 1);
        assert_eq!(u.cache_write_tokens, 9);
        assert_eq!(u.reasoning_tokens, 5);
        assert_eq!(u.cost, Some(0.0));
    }
    #[test]
    fn both_live_choice_helpers_use_correlated_usd_and_the_same_recent_window() {
        let st = Store::open_in_memory().unwrap();
        let mut cfg = crate::Config::default();
        cfg.provider.routing_models = vec!["premium".into(), "cheap".into()];
        cfg.provider.routing_min_samples = 1;
        cfg.tools.task_min_samples = 1;
        let now = chrono::Utc::now();
        for (model, cost, time) in [
            ("premium", 0.1, now.timestamp_millis()),
            (
                "cheap",
                0.01,
                (now - chrono::Duration::days(2)).timestamp_millis(),
            ),
        ] {
            let mut call = record(&cfg, model, Some(cost), time);
            let task_id = format!("task-{model}");
            call.task_ids = vec![task_id.clone()];
            let task = task_record(&call, &task_id);
            legacy(&st, &task_id);
            st.record_routing(&[Receipt::Call(call), Receipt::Task(Event::Final(task))])
                .unwrap();
        }
        let main = st
            .routing_auto_choice(&cfg, "default", false)
            .unwrap()
            .unwrap();
        let role = st
            .routing_role_choice(
                &cfg,
                "worker",
                "default",
                &cfg.provider.routing_models,
                false,
            )
            .unwrap()
            .unwrap();
        assert_eq!(main.model, "cheap");
        assert_eq!(role.model, "cheap");
        assert_eq!(main.reason, crate::routing_policy::Reason::KnownUsd);
        assert_eq!(role.reason, crate::routing_policy::Reason::KnownUsd);
        assert_eq!(main.explanation["window_days"], 30);
        assert_eq!(role.explanation["window_days"], 30);
        cfg.provider.routing_window_days = 1;
        let exploring = st
            .routing_auto_choice(&cfg, "default", false)
            .unwrap()
            .unwrap();
        assert_eq!(exploring.model, "cheap");
        assert_eq!(exploring.reason, crate::routing_policy::Reason::Explore);
        let expired = exploring.explanation["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["model"] == "cheap")
            .unwrap();
        assert_eq!(
            expired["samples"], 0,
            "expired cost must not qualify or survive the window"
        );
        assert_eq!(
            st.routing_role_choice(
                &cfg,
                "worker",
                "default",
                &cfg.provider.routing_models,
                false
            )
            .unwrap()
            .unwrap()
            .model,
            "premium"
        );
    }

    #[test]
    fn routing_usage_counts_utf8_payloads_and_link_ids() {
        let st = Store::open_in_memory().unwrap();
        let cfg = crate::Config::default();
        let mut call = record(
            &cfg,
            "模型",
            Some(0.01),
            chrono::Utc::now().timestamp_millis(),
        );
        call.id = "呼び出し".into();
        call.task_ids = vec!["task-雪".into()];
        let task = task_record(&call, "task-雪");
        st.record_routing(&[
            Receipt::Call(call.clone()),
            Receipt::Task(Event::Final(task)),
        ])
        .unwrap();

        let call_payload: String = st
            .conn
            .query_row(
                "SELECT payload FROM routing_calls WHERE id=?1",
                [&call.id],
                |row| row.get(0),
            )
            .unwrap();
        let task_payload: String = st
            .conn
            .query_row(
                "SELECT payload FROM routing_tasks WHERE id='task-雪'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let usage = st.routing_receipt_usage().unwrap();
        assert_eq!(usage["calls"]["rows"], 1);
        assert_eq!(usage["calls"]["payload_bytes"], call_payload.len() as u64);
        assert!(call_payload.len() > call_payload.chars().count());
        assert_eq!(usage["tasks"]["rows"], 1);
        assert_eq!(usage["tasks"]["payload_bytes"], task_payload.len() as u64);
        assert_eq!(
            usage["links"]["id_bytes"],
            (call.id.len() + "task-雪".len()) as u64
        );
        assert_eq!(st.content_bytes().unwrap()["routing"], usage);
    }

    #[test]
    fn gc_preview_and_collection_preserve_windows_and_task_dependencies() {
        let root = std::env::temp_dir().join(format!("fl-routing-gc-{}", uuid::Uuid::new_v4()));
        let paths = crate::Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
        let st = Store::open(&paths.db_file()).unwrap();
        let mut cfg = crate::Config::default();

        let day_ms = 86_400_000i64;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let active_at = now_ms - 45 * day_ms;
        let old_at = now_ms - 100 * day_ms;
        let old_recorded_at = now_ms - 120 * day_ms;

        let mut active_call = record(&cfg, "active", Some(0.01), old_at);
        active_call.task_ids = vec!["active-task".into()];
        let mut active_task = task_record(&active_call, "active-task");
        active_task.started_at_ms = active_at - 100;
        active_task.finished_at_ms = active_at;
        let active_direct_call = record(&cfg, "active-direct", Some(0.015), active_at);
        legacy(&st, "active-task");
        st.record_routing(&[
            Receipt::Call(active_call.clone()),
            Receipt::Call(active_direct_call.clone()),
            Receipt::Task(Event::Final(active_task)),
        ])
        .unwrap();

        let mut expired_call = record(&cfg, "expired", Some(0.02), old_at);
        expired_call.task_ids = vec!["expired-task".into()];
        let expired_task = task_record(&expired_call, "expired-task");
        legacy(&st, "expired-task");
        st.record_routing(&[
            Receipt::Call(expired_call.clone()),
            Receipt::Task(Event::Final(expired_task)),
        ])
        .unwrap();

        let stale_call = record(&cfg, "stale", Some(0.03), old_at);
        st.record_routing(&[Receipt::Call(stale_call.clone())])
            .unwrap();

        let delayed_call = record(&cfg, "delayed", Some(0.031), old_at);
        st.record_routing(&[Receipt::Call(delayed_call.clone())])
            .unwrap();

        let mut incomplete_call = record(&cfg, "incomplete", Some(0.04), old_at);
        incomplete_call.task_ids = vec!["incomplete-task".into()];
        let incomplete_task = task_record(&incomplete_call, "incomplete-task");
        st.record_routing(&[
            Receipt::Call(incomplete_call.clone()),
            Receipt::Task(Event::Closed(incomplete_task)),
        ])
        .unwrap();

        let mut late_call = record(&cfg, "late", Some(0.05), old_at);
        late_call.task_ids = vec!["late-task".into()];
        let late_task = task_record(&late_call, "late-task");
        st.record_routing(&[Receipt::Task(Event::Closed(late_task.clone()))])
            .unwrap();
        st.conn
            .execute(
                "UPDATE routing_tasks SET payload=json_set(payload,'$.routing_recorded_at_ms',?1) WHERE id='late-task'",
                [old_recorded_at],
            )
            .unwrap();
        st.record_routing(&[Receipt::Call(late_call.clone())])
            .unwrap();
        st.record_routing(&[Receipt::Task(Event::Final(late_task))])
            .unwrap();
        legacy(&st, "late-task");

        let unknown_provider = crate::config::ProviderCfg::default();
        let unknown_identity = Identity::new("unknown", &unknown_provider, "unknown-model");
        let mut unknown_call = record(&cfg, "unknown-model", Some(0.06), old_at);
        unknown_call.task_ids = vec!["unknown-task".into()];
        if let Outcome::Success(identity) = &mut unknown_call.outcome {
            *identity = unknown_identity.clone();
        }
        for attempt in &mut unknown_call.attempts {
            attempt.identity = unknown_identity.clone();
        }
        let unknown_task = task_record(&unknown_call, "unknown-task");
        st.record_routing(&[
            Receipt::Call(unknown_call.clone()),
            Receipt::Task(Event::Final(unknown_task)),
        ])
        .unwrap();

        let conn = rusqlite::Connection::open(paths.db_file()).unwrap();
        let backdate = |table: &str, id: &str, recorded_at_ms: i64| {
            conn.execute(
                &format!("UPDATE {table} SET payload=json_set(payload,'$.routing_recorded_at_ms',?1) WHERE id=?2"),
                rusqlite::params![recorded_at_ms, id],
            )
            .unwrap();
        };
        backdate("routing_calls", &active_call.id, old_at - day_ms);
        backdate("routing_calls", &active_direct_call.id, active_at - day_ms);
        backdate("routing_tasks", "active-task", active_at - day_ms);
        backdate("routing_calls", &expired_call.id, old_recorded_at);
        backdate("routing_tasks", "expired-task", old_recorded_at);
        backdate("routing_calls", &stale_call.id, old_recorded_at);
        backdate("routing_calls", &incomplete_call.id, old_recorded_at);
        backdate("routing_tasks", "incomplete-task", old_recorded_at);
        conn.execute(
            "INSERT INTO routing_call_tasks(call_id,task_id) VALUES('missing-call','missing-task')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO routing_call_tasks(call_id,task_id) VALUES('missing-call','active-task')",
            [],
        )
        .unwrap();
        drop(conn);

        let disabled = crate::housekeeping::gc_at(&paths, &st, &cfg, true, now_ms).unwrap();
        let disabled_routing = disabled["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == "routing receipts")
            .unwrap();
        assert_eq!(disabled_routing["calls"], 0);
        assert_eq!(disabled_routing["tasks"], 0);
        assert_eq!(disabled_routing["links"], 0);
        assert_eq!(disabled_routing["fully_orphaned_links"], 0);
        assert!(st.routing_task_final_persisted("expired-task").unwrap());
        assert_eq!(
            st.conn
                .query_row(
                    "SELECT COUNT(*) FROM routing_call_tasks WHERE call_id='missing-call' AND task_id='missing-task'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            1,
            "disabled retention leaves even fully orphaned links untouched"
        );
        let disabled_collection =
            crate::housekeeping::gc_at(&paths, &st, &cfg, false, now_ms).unwrap();
        let disabled_collection_row = disabled_collection["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == "routing receipts")
            .unwrap();
        assert_eq!(disabled_collection_row["links"], 0);
        assert_eq!(disabled_collection_row["fully_orphaned_links"], 0);
        assert_eq!(
            st.conn
                .query_row(
                    "SELECT COUNT(*) FROM routing_call_tasks WHERE call_id='missing-call' AND task_id='missing-task'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            1,
            "disabled collection also leaves fully orphaned links untouched"
        );

        cfg.provider.routing_window_days = 30;
        let window_now = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(now_ms).unwrap();
        assert!(st
            .routing_call_stats(&cfg, "default", window_now)
            .unwrap()
            .is_empty());
        cfg.provider.routing_window_days = 60;
        let calls_before = st.routing_call_stats(&cfg, "default", window_now).unwrap();
        let tasks_before = st
            .routing_task_stats(&cfg, "worker", "default", window_now)
            .unwrap();
        assert_eq!(calls_before.iter().map(|stat| stat.samples).sum::<i64>(), 1);
        assert_eq!(tasks_before.iter().map(|stat| stat.samples).sum::<i64>(), 1);
        cfg.provider.routing_retention_days = Some(7);

        let preview = crate::housekeeping::gc_at(&paths, &st, &cfg, true, now_ms).unwrap();
        let route_preview = preview["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == "routing receipts")
            .unwrap();
        assert_eq!(route_preview["calls"], 2);
        assert_eq!(route_preview["tasks"], 1);
        assert_eq!(route_preview["links"], 2);
        assert_eq!(route_preview["fully_orphaned_links"], 1);
        assert!(route_preview["logical_bytes"].as_u64().unwrap() > 0);
        assert_eq!(route_preview["bytes"], 0);
        assert!(st.routing_task_final_persisted("expired-task").unwrap());

        let collected = crate::housekeeping::gc_at(&paths, &st, &cfg, false, now_ms).unwrap();
        let route_collected = collected["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == "routing receipts")
            .unwrap();
        assert_eq!(route_preview["calls"], route_collected["calls"]);
        assert_eq!(route_preview["tasks"], route_collected["tasks"]);
        assert_eq!(route_preview["links"], route_collected["links"]);
        assert_eq!(
            route_preview["fully_orphaned_links"],
            route_collected["fully_orphaned_links"]
        );
        assert_eq!(
            route_preview["logical_bytes"],
            route_collected["logical_bytes"]
        );

        let exists = |table: &str, id: &str| -> bool {
            st.conn
                .query_row(
                    &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE id=?1)"),
                    [id],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert!(!exists("routing_calls", &expired_call.id));
        assert!(!exists("routing_calls", &stale_call.id));
        assert!(exists("routing_calls", &delayed_call.id));
        assert!(!exists("routing_tasks", "expired-task"));
        assert!(exists("routing_tasks", "active-task"));
        assert!(exists("routing_calls", &active_call.id));
        assert!(exists("routing_calls", &active_direct_call.id));
        assert!(exists("routing_tasks", "incomplete-task"));
        assert!(exists("routing_calls", &incomplete_call.id));
        assert!(exists("routing_tasks", "late-task"));
        assert!(exists("routing_calls", &late_call.id));
        assert!(exists("routing_tasks", "unknown-task"));
        assert!(exists("routing_calls", &unknown_call.id));
        assert!(st
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM routing_call_tasks WHERE call_id='missing-call' AND task_id='active-task')",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap());
        assert!(st.routing_task_final_persisted("late-task").unwrap());
        assert_eq!(
            st.conn
                .query_row(
                    "SELECT COUNT(*) FROM task_stats WHERE id='expired-task'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            1,
            "routing collection must preserve independent task statistics"
        );
        assert_eq!(
            st.conn
                .query_row(
                    "SELECT COUNT(*) FROM routing_call_tasks WHERE call_id='missing-call' AND task_id='missing-task'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            0,
            "fully orphaned links are removed only when retention is enabled"
        );
        assert_eq!(
            st.routing_call_stats(&cfg, "default", window_now).unwrap(),
            calls_before
        );
        assert_eq!(
            st.routing_task_stats(&cfg, "worker", "default", window_now)
                .unwrap(),
            tasks_before
        );

        drop(st);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn gc_preserves_call_before_task_across_delayed_close_final_and_retries() {
        let root =
            std::env::temp_dir().join(format!("fl-routing-unresolved-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let paths = crate::Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
        let st = Store::open(&paths.db_file()).unwrap();
        let mut cfg = crate::Config::default();
        cfg.provider.routing_window_days = 7;
        cfg.provider.routing_retention_days = Some(7);
        let now_ms = chrono::Utc::now().timestamp_millis();
        let day_ms = 24 * 60 * 60 * 1000;
        let old_at = now_ms - 60 * day_ms;

        let mut call = record(&cfg, "delayed-model", Some(0.1), old_at);
        call.task_ids = vec!["late-task".into()];
        st.record_routing(&[Receipt::Call(call.clone())]).unwrap();
        st.conn
            .execute(
                "UPDATE routing_calls SET payload=json_set(payload,'$.routing_recorded_at_ms',?1) WHERE id=?2",
                rusqlite::params![old_at, call.id],
            )
            .unwrap();
        st.record_routing(&[Receipt::Call(call.clone())]).unwrap();
        assert_eq!(
            st.conn
                .query_row(
                    "SELECT json_extract(payload,'$.routing_recorded_at_ms') FROM routing_calls WHERE id=?1",
                    [&call.id],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            old_at,
            "retrying an existing call batch does not duplicate or refresh its receipt"
        );

        let preview = crate::housekeeping::gc_at(&paths, &st, &cfg, true, now_ms).unwrap();
        let preview_row = preview["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == "routing receipts")
            .unwrap();
        assert_eq!(preview_row["calls"], 0);
        assert_eq!(preview_row["tasks"], 0);
        assert_eq!(preview_row["links"], 0);
        let collected = crate::housekeeping::gc_at(&paths, &st, &cfg, false, now_ms).unwrap();
        let collected_row = collected["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == "routing receipts")
            .unwrap();
        assert_eq!(preview_row["calls"], collected_row["calls"]);
        assert_eq!(preview_row["tasks"], collected_row["tasks"]);
        assert_eq!(preview_row["links"], collected_row["links"]);
        assert_eq!(
            preview_row["fully_orphaned_links"],
            collected_row["fully_orphaned_links"]
        );
        assert!(st
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM routing_calls WHERE id=?1)",
                [&call.id],
                |row| row.get::<_, bool>(0),
            )
            .unwrap());
        assert!(st
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM routing_call_tasks WHERE call_id=?1 AND task_id='late-task')",
                [&call.id],
                |row| row.get::<_, bool>(0),
            )
            .unwrap());

        let task = task_record(&call, "late-task");
        st.record_routing(&[
            Receipt::Call(call.clone()),
            Receipt::Task(Event::Closed(task.clone())),
        ])
        .unwrap();
        st.conn
            .execute(
                "UPDATE routing_tasks SET payload=json_set(payload,'$.routing_recorded_at_ms',?1) WHERE id='late-task'",
                [old_at],
            )
            .unwrap();
        st.record_routing(&[
            Receipt::Call(call.clone()),
            Receipt::Task(Event::Closed(task.clone())),
        ])
        .unwrap();
        assert_eq!(
            st.conn
                .query_row(
                    "SELECT json_extract(payload,'$.routing_recorded_at_ms') FROM routing_tasks WHERE id='late-task'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            old_at,
            "retrying an existing closed batch does not refresh its receipt"
        );
        let after_close = crate::housekeeping::gc_at(&paths, &st, &cfg, false, now_ms).unwrap();
        let after_close_row = after_close["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == "routing receipts")
            .unwrap();
        assert_eq!(after_close_row["calls"], 0);
        assert_eq!(after_close_row["tasks"], 0);
        assert_eq!(after_close_row["links"], 0);

        st.record_routing(&[
            Receipt::Call(call.clone()),
            Receipt::Task(Event::Final(task.clone())),
        ])
        .unwrap();
        let final_recorded_at = st
            .conn
            .query_row(
                "SELECT json_extract(payload,'$.routing_recorded_at_ms') FROM routing_tasks WHERE id='late-task'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        st.record_routing(&[
            Receipt::Call(call.clone()),
            Receipt::Task(Event::Final(task)),
        ])
        .unwrap();
        assert_eq!(
            st.conn
                .query_row(
                    "SELECT json_extract(payload,'$.routing_recorded_at_ms') FROM routing_tasks WHERE id='late-task'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            final_recorded_at,
            "retrying an existing final batch is idempotent"
        );
        let after_final = crate::housekeeping::gc_at(&paths, &st, &cfg, false, now_ms).unwrap();
        let after_final_row = after_final["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == "routing receipts")
            .unwrap();
        assert_eq!(after_final_row["calls"], 0);
        assert_eq!(after_final_row["tasks"], 0);
        assert_eq!(after_final_row["links"], 0);
        assert_eq!(
            st.conn
                .query_row("SELECT COUNT(*) FROM routing_calls", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            st.conn
                .query_row("SELECT COUNT(*) FROM routing_tasks", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            st.conn
                .query_row("SELECT COUNT(*) FROM routing_call_tasks", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert!(st.routing_task_final_persisted("late-task").unwrap());

        drop(st);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn gc_expires_attributed_compaction_receipts_but_keeps_legacy_ambiguous_and_unknown() {
        let root =
            std::env::temp_dir().join(format!("fl-routing-compaction-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let paths = crate::Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
        let st = Store::open(&paths.db_file()).unwrap();
        let mut cfg = crate::Config::default();
        cfg.provider.routing_window_days = 7;
        cfg.provider.routing_retention_days = Some(7);
        let now_ms = chrono::Utc::now().timestamp_millis();
        let now = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(now_ms).unwrap();
        let old_at = now_ms - 60 * 24 * 60 * 60 * 1000;

        let compaction = |id: &str| {
            let mut receipt = record(&cfg, "compact-helper", Some(0.002), old_at);
            receipt.id = id.into();
            receipt.resource_only = true;
            receipt.outcome = Outcome::Neutral(Neutral::Unknown);
            receipt
        };
        let new_compaction = compaction("new-compaction");
        let legacy_compaction = compaction("legacy-compaction");
        let mut mixed_compaction = compaction("mixed-compaction");
        let mut other_attempt = mixed_compaction.attempts[0].clone();
        other_attempt.id = "other-attempt".into();
        other_attempt.identity = Identity::new(
            "unconfigured",
            &crate::config::ProviderCfg::default(),
            "compact-helper",
        );
        mixed_compaction.attempts.push(other_attempt);
        let mut unknown_compaction = compaction("unknown-compaction");
        unknown_compaction.attempts[0].identity = Identity::new(
            "unconfigured",
            &crate::config::ProviderCfg::default(),
            "compact-helper",
        );

        st.record_routing(&[
            Receipt::Call(new_compaction),
            Receipt::Call(legacy_compaction),
            Receipt::Call(mixed_compaction),
            Receipt::Call(unknown_compaction),
        ])
        .unwrap();
        for id in ["new-compaction", "mixed-compaction", "unknown-compaction"] {
            st.conn
                .execute(
                    "UPDATE routing_calls SET payload=json_set(payload,'$.routing_recorded_at_ms',?1) WHERE id=?2",
                    rusqlite::params![old_at, id],
                )
                .unwrap();
        }
        st.conn
            .execute(
                "UPDATE routing_calls SET payload=json_remove(payload,'$.routing_recorded_at_ms') WHERE id='legacy-compaction'",
                [],
            )
            .unwrap();
        assert_eq!(
            st.conn
                .query_row(
                    "SELECT COUNT(*) FROM routing_calls WHERE provider IS NULL",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            4,
            "retention attribution must not make neutral compactions quality evidence"
        );
        assert!(st
            .routing_call_stats(&cfg, "default", now)
            .unwrap()
            .is_empty());

        let preview = crate::housekeeping::gc_at(&paths, &st, &cfg, true, now_ms).unwrap();
        let preview_row = preview["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == "routing receipts")
            .unwrap();
        assert_eq!(preview_row["calls"], 2);
        assert_eq!(preview_row["tasks"], 0);
        assert_eq!(preview_row["links"], 0);
        let collected = crate::housekeeping::gc_at(&paths, &st, &cfg, false, now_ms).unwrap();
        let collected_row = collected["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == "routing receipts")
            .unwrap();
        assert_eq!(preview_row["calls"], collected_row["calls"]);
        assert_eq!(preview_row["tasks"], collected_row["tasks"]);
        assert_eq!(preview_row["links"], collected_row["links"]);
        for (id, expected) in [
            ("new-compaction", false),
            ("legacy-compaction", false),
            ("mixed-compaction", true),
            ("unknown-compaction", true),
        ] {
            let exists: bool = st
                .conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM routing_calls WHERE id=?1)",
                    [id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(exists, expected, "unexpected retention for {id}");
        }
        assert!(st
            .routing_call_stats(&cfg, "default", now)
            .unwrap()
            .is_empty());

        drop(st);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn gc_uses_per_provider_windows_and_strict_call_and_task_cutoffs() {
        let root =
            std::env::temp_dir().join(format!("fl-routing-providers-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let paths = crate::Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
        let st = Store::open(&paths.db_file()).unwrap();
        let mut cfg = crate::Config::default();
        cfg.provider.routing_window_days = 7;
        cfg.provider.routing_retention_days = Some(7);
        let long_provider = crate::config::ProviderCfg {
            routing_window_days: 30,
            routing_retention_days: Some(7),
            ..Default::default()
        };
        cfg.providers.insert("long".into(), long_provider.clone());
        let long_identity = Identity::new("long", &long_provider, "long-model");
        let now_ms = chrono::Utc::now().timestamp_millis();
        let now = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(now_ms).unwrap();
        let short_cutoff = crate::routing_policy::window_start(now, 7)
            .unwrap()
            .timestamp_millis();
        let day_ms = 24 * 60 * 60 * 1000;
        let middle_at = now_ms - 15 * day_ms;

        let old_call = record(&cfg, "old-model", Some(0.1), short_cutoff - 1);
        let exact_call = record(&cfg, "exact-model", Some(0.1), short_cutoff);
        let mut exact_call = exact_call;
        exact_call.task_ids = vec!["exact-task".into()];
        let mut expired_task_call = record(&cfg, "expired-task-model", Some(0.1), short_cutoff - 1);
        expired_task_call.task_ids = vec!["expired-task".into()];
        let mut long_call = record(&cfg, "long-model", Some(0.1), middle_at);
        if let Outcome::Success(identity) = &mut long_call.outcome {
            *identity = long_identity.clone();
        }
        for attempt in &mut long_call.attempts {
            attempt.identity = long_identity.clone();
        }
        let mut cross_provider_call = record(&cfg, "cross-model", Some(0.1), middle_at);
        cross_provider_call.task_ids = vec!["long-task".into()];

        let exact_task = task_record(&exact_call, "exact-task");
        let expired_task = task_record(&expired_task_call, "expired-task");
        let mut long_task = task_record(&cross_provider_call, "long-task");
        long_task.responsible = Some(long_identity);
        st.record_routing(&[
            Receipt::Call(old_call.clone()),
            Receipt::Call(exact_call.clone()),
            Receipt::Call(expired_task_call.clone()),
            Receipt::Call(long_call.clone()),
            Receipt::Call(cross_provider_call.clone()),
            Receipt::Task(Event::Final(exact_task)),
            Receipt::Task(Event::Final(expired_task)),
            Receipt::Task(Event::Final(long_task)),
        ])
        .unwrap();
        for id in ["exact-task", "expired-task", "long-task"] {
            legacy(&st, id);
        }
        let backdate = |table: &str, id: &str, at: i64| {
            st.conn
                .execute(
                    &format!("UPDATE {table} SET payload=json_set(payload,'$.routing_recorded_at_ms',?1) WHERE id=?2"),
                    rusqlite::params![at, id],
                )
                .unwrap();
        };
        backdate("routing_calls", &old_call.id, short_cutoff - 1);
        backdate("routing_calls", &exact_call.id, short_cutoff);
        backdate("routing_calls", &expired_task_call.id, short_cutoff - 1);
        backdate("routing_calls", &long_call.id, middle_at);
        backdate("routing_calls", &cross_provider_call.id, middle_at);
        backdate("routing_tasks", "exact-task", short_cutoff);
        backdate("routing_tasks", "expired-task", short_cutoff - 1);
        backdate("routing_tasks", "long-task", middle_at);

        let default_calls = st.routing_call_stats(&cfg, "default", now).unwrap();
        let long_calls = st.routing_call_stats(&cfg, "long", now).unwrap();
        let default_tasks = st
            .routing_task_stats(&cfg, "worker", "default", now)
            .unwrap();
        let long_tasks = st.routing_task_stats(&cfg, "worker", "long", now).unwrap();
        assert_eq!(
            default_calls.iter().map(|stat| stat.samples).sum::<i64>(),
            1,
            "the default provider's exact cutoff is active"
        );
        assert_eq!(
            long_calls.iter().map(|stat| stat.samples).sum::<i64>(),
            1,
            "the long provider uses its 30-day window"
        );
        assert_eq!(
            default_tasks.iter().map(|stat| stat.samples).sum::<i64>(),
            1
        );
        assert_eq!(
            long_tasks.iter().map(|stat| stat.samples).sum::<i64>(),
            1,
            "role evidence for long uses the same provider window retention protects"
        );
        cfg.tools.task_min_samples = 1;
        let long_candidates = vec!["long-model".to_string()];
        let long_choice = st
            .routing_role_choice(&cfg, "worker", "long", &long_candidates, false)
            .unwrap()
            .unwrap();
        assert_eq!(long_choice.explanation["window_days"], 30);

        let preview = crate::housekeeping::gc_at(&paths, &st, &cfg, true, now_ms).unwrap();
        let preview_row = preview["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == "routing receipts")
            .unwrap();
        assert_eq!(preview_row["calls"], 2);
        assert_eq!(preview_row["tasks"], 1);
        assert_eq!(preview_row["links"], 1);
        assert_eq!(preview_row["fully_orphaned_links"], 0);
        let collected = crate::housekeeping::gc_at(&paths, &st, &cfg, false, now_ms).unwrap();
        let collected_row = collected["kinds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["kind"] == "routing receipts")
            .unwrap();
        assert_eq!(preview_row["calls"], collected_row["calls"]);
        assert_eq!(preview_row["tasks"], collected_row["tasks"]);
        assert_eq!(preview_row["links"], collected_row["links"]);
        assert_eq!(
            preview_row["fully_orphaned_links"],
            collected_row["fully_orphaned_links"]
        );

        let exists = |table: &str, id: &str| -> bool {
            st.conn
                .query_row(
                    &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE id=?1)"),
                    [id],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert!(!exists("routing_calls", &old_call.id));
        assert!(!exists("routing_calls", &expired_task_call.id));
        assert!(!exists("routing_tasks", "expired-task"));
        assert!(exists("routing_calls", &exact_call.id));
        assert!(exists("routing_tasks", "exact-task"));
        assert!(exists("routing_calls", &long_call.id));
        assert!(exists("routing_tasks", "long-task"));
        assert!(exists("routing_calls", &cross_provider_call.id));
        assert_eq!(
            st.routing_call_stats(&cfg, "default", now).unwrap(),
            default_calls
        );
        assert_eq!(
            st.routing_call_stats(&cfg, "long", now).unwrap(),
            long_calls
        );
        assert_eq!(
            st.routing_task_stats(&cfg, "worker", "default", now)
                .unwrap(),
            default_tasks
        );
        assert_eq!(
            st.routing_task_stats(&cfg, "worker", "long", now).unwrap(),
            long_tasks
        );
        assert_eq!(
            st.routing_role_choice(&cfg, "worker", "long", &long_candidates, false)
                .unwrap()
                .unwrap()
                .explanation["window_days"],
            30
        );

        drop(st);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod feedback_race_tests {
    use super::*;
    #[test]
    fn bad_run_rating_before_exact_task_metadata_is_not_lost_or_borrowed() {
        for feedback in ["bad", "corrected"] {
            let st = Store::open_in_memory().unwrap();
            let cfg = crate::Config::default();
            let sid = st.create_session(None).unwrap().id;
            let run = st.create_run(&sid).unwrap();
            st.set_run_status(&run, "completed").unwrap();
            if feedback == "bad" {
                st.rate_run(&sid, Some(&run), "bad", None).unwrap();
            } else {
                st.mark_last_run_followup(&sid, "corrected").unwrap();
            }
            let records = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = records.clone();
            let call = crate::routing_observation::Call::new(std::sync::Arc::new(move |r| {
                sink.lock().unwrap().push(r)
            }));
            let actual = Identity::new("default", &cfg.provider, "actual");
            let attempt = call.attempt(actual.clone());
            attempt.sent();
            attempt.status(200);
            attempt.returned();
            attempt.settle(
                Some(crate::provider::Usage {
                    cost: Some(0.1),
                    reported: 3,
                    ..Default::default()
                }),
                true,
            );
            call.finish(Outcome::Success(actual.clone()));
            drop(attempt);
            drop(call);
            let mut call = records.lock().unwrap().pop().unwrap();
            call.task_ids = vec!["task-exact".into()];
            let task = TaskRecord {
                id: "task-exact".into(),
                role: Some("worker".into()),
                parent_ids: vec![],
                outcome: TaskOutcome::Completed,
                responsible: Some(actual),
                mixed: false,
                expected_calls: 1,
                capture_complete: true,
                started_at_ms: call.started_at_ms,
                finished_at_ms: call.finished_at_ms,
                elapsed_ms: Some(1),
            };
            st.record_routing(&[Receipt::Call(call), Receipt::Task(Event::Final(task))])
                .unwrap();
            assert!(
                st.routing_task_stats(&cfg, "worker", "default", chrono::Utc::now())
                    .unwrap()
                    .is_empty(),
                "missing exact metadata stays unscored"
            );
            st.record_task_with_id(
                "task-exact",
                "worker",
                "actual",
                &sid,
                &run,
                "",
                1,
                0,
                1,
                "completed",
            )
            .unwrap();
            let stats = st
                .routing_task_stats(&cfg, "worker", "default", chrono::Utc::now())
                .unwrap();
            assert_eq!(stats[0].samples, 1);
            assert_eq!(
                stats[0].good, 0,
                "durable negative feedback predates row insertion"
            );
        }
    }
}
