use super::storage::Store;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

fn required<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args[key]
        .as_str()
        .filter(|value| !value.is_empty())
        .with_context(|| format!("{key} is required"))
}

fn ensure_access(store: &Store, session_id: Option<&str>, goal_id: &str) -> Result<()> {
    if let Some(session_id) = session_id {
        if !store
            .list_goals(Some(session_id), true)?
            .iter()
            .any(|goal| goal.id == goal_id)
        {
            bail!("Goal is not explicitly linked to this Session");
        }
    }
    Ok(())
}

pub(super) fn manage_goal(store: &Store, session_id: Option<&str>, args: &Value) -> Result<Value> {
    let action = required(args, "action")?;
    let goal_id = args["goal_id"].as_str();
    let result = match action {
        "list" => return Ok(json!(store.list_goals(session_id, false)?)),
        "create" => {
            let session_id = session_id.context("the creating Session is required")?;
            let title = required(args, "title")?;
            let criteria = args["acceptance_criteria"].as_str().unwrap_or_default();
            store.create_goal(session_id, title, criteria)?
        }
        "update" | "close" => {
            let goal_id = goal_id.context("goal_id is required")?;
            ensure_access(store, session_id, goal_id)?;
            store.update_goal(
                session_id,
                goal_id,
                args["title"].as_str(),
                args["acceptance_criteria"].as_str(),
                if action == "close" {
                    Some("closed")
                } else {
                    args["status"].as_str()
                },
            )?
        }
        "link_session" => {
            let goal_id = goal_id.context("goal_id is required")?;
            ensure_access(store, session_id, goal_id)?;
            let target = required(args, "target_session_id")?;
            store.link_goal_session(goal_id, target)?
        }
        "link_job" => {
            let goal_id = goal_id.context("goal_id is required")?;
            ensure_access(store, session_id, goal_id)?;
            let job_id = required(args, "job_id")?;
            store.link_goal_job(goal_id, job_id)?
        }
        "add_subtask" => {
            let goal_id = goal_id.context("goal_id is required")?;
            ensure_access(store, session_id, goal_id)?;
            let title = required(args, "title")?;
            let dependencies = args["dependencies"]
                .as_array()
                .map(|values| {
                    values
                        .iter()
                        .map(|value| {
                            value
                                .as_str()
                                .map(str::to_owned)
                                .context("dependencies must contain subtask IDs")
                        })
                        .collect::<Result<Vec<_>>>()
                })
                .transpose()?
                .unwrap_or_default();
            store.add_goal_subtask(
                session_id,
                goal_id,
                title,
                &dependencies,
                args["due_at"].as_str(),
            )?
        }
        "update_subtask" => {
            let subtask_id = required(args, "subtask_id")?;
            let dependencies = args["dependencies"]
                .as_array()
                .map(|values| {
                    values
                        .iter()
                        .map(|value| {
                            value
                                .as_str()
                                .map(str::to_owned)
                                .context("dependencies must contain subtask IDs")
                        })
                        .collect::<Result<Vec<_>>>()
                })
                .transpose()?;
            let goal = store.update_goal_subtask(
                session_id,
                subtask_id,
                args["title"].as_str(),
                args["status"].as_str(),
                dependencies.as_deref(),
                args["due_at"].as_str(),
                args["run_id"].as_str(),
                args["invocation_id"].as_str(),
                args["artifact_id"].as_str(),
            )?;
            goal
        }
        _ => bail!("unsupported Goal action '{action}'"),
    };
    Ok(serde_json::to_value(result)?)
}
