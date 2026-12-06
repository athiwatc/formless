use anyhow::{Context, Result};
use formless_protocol::{
    RegistryImpactAction, RegistryImpactDependency, RegistryImpactInvocationCount,
    RegistryImpactPreview, RegistryImpactSession, RegistryImpactStoreNamespace,
    RegistryImpactTarget,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use crate::storage::Store;

pub(crate) fn preview(
    store: &Store,
    id: &str,
    target: RegistryImpactTarget,
    action: RegistryImpactAction,
) -> Result<RegistryImpactPreview> {
    let (name, mut dependents, affected_tools) = match target {
        RegistryImpactTarget::Tool => {
            let tool = store.tool_info(id)?.context("tool not found")?;
            let active = store.current_tools()?;
            let active_by_name = active
                .iter()
                .map(|(tool, _)| (tool.name.to_lowercase(), tool.id.clone()))
                .collect::<HashMap<_, _>>();
            let active_by_id = active
                .iter()
                .map(|(tool, version)| (tool.id.clone(), (tool, version)))
                .collect::<HashMap<_, _>>();
            let mut edges: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
            for (caller, version) in &active {
                for called in crate::tools::code_dependencies(&version.code).0 {
                    if let Some(called_id) =
                        active_by_name.get(&called.to_lowercase()).or_else(|| {
                            (called.to_lowercase() == tool.name.to_lowercase()).then_some(&tool.id)
                        })
                    {
                        if caller.id != *called_id {
                            edges
                                .entry((caller.id.clone(), called_id.clone()))
                                .or_default()
                                .insert("code_reference".into());
                        }
                    }
                }
            }
            for (caller, caller_version, called) in store.lifecycle_nested_invocation_edges()? {
                if caller != called
                    && active_by_id
                        .get(&caller)
                        .is_some_and(|(_, version)| version.version == caller_version)
                    && (called == tool.id || active_by_id.contains_key(&called))
                {
                    edges
                        .entry((caller, called))
                        .or_default()
                        .insert("recorded_invocation".into());
                }
            }

            let mut reverse_edges: BTreeMap<String, Vec<(String, BTreeSet<String>)>> =
                BTreeMap::new();
            for ((caller_id, called_id), causes) in edges {
                reverse_edges
                    .entry(called_id)
                    .or_default()
                    .push((caller_id, causes));
            }
            for callers in reverse_edges.values_mut() {
                callers.sort_by(|(left_id, _), (right_id, _)| {
                    let left = &active_by_id[left_id].0.name;
                    let right = &active_by_id[right_id].0.name;
                    left.to_lowercase()
                        .cmp(&right.to_lowercase())
                        .then_with(|| left.cmp(right))
                        .then_with(|| left_id.cmp(right_id))
                });
            }

            let mut dependents: BTreeMap<String, RegistryImpactDependency> = BTreeMap::new();
            let mut queue = VecDeque::from([(
                tool.id.clone(),
                vec![tool.name.clone()],
                Vec::<Vec<String>>::new(),
            )]);
            let mut visited = HashSet::from([tool.id.clone()]);
            while let Some((called_id, path_to_target, provenance_to_target)) = queue.pop_front() {
                for (caller_id, causes) in reverse_edges.get(&called_id).into_iter().flatten() {
                    if visited.contains(caller_id) {
                        continue;
                    }
                    let Some((caller, version)) = active_by_id.get(caller_id) else {
                        continue;
                    };
                    let mut path = Vec::with_capacity(path_to_target.len() + 1);
                    path.push(caller.name.clone());
                    path.extend(path_to_target.iter().cloned());
                    let mut path_provenance = Vec::with_capacity(path.len() - 1);
                    path_provenance.push(causes.iter().cloned().collect::<Vec<_>>());
                    path_provenance.extend(provenance_to_target.iter().cloned());
                    let derived_from = path_provenance
                        .iter()
                        .flatten()
                        .cloned()
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect();
                    dependents.insert(
                        caller_id.clone(),
                        RegistryImpactDependency {
                            id: caller_id.clone(),
                            name: caller.name.clone(),
                            versions: vec![version.version],
                            paths: vec![path.clone()],
                            path_provenance: vec![path_provenance.clone()],
                            derived_from,
                        },
                    );
                    visited.insert(caller_id.clone());
                    queue.push_back((caller_id.clone(), path, path_provenance));
                }
            }
            let affected = std::iter::once((tool.id.clone(), tool.name.clone()))
                .chain(
                    dependents
                        .values()
                        .map(|dependent| (dependent.id.clone(), dependent.name.clone())),
                )
                .collect();
            (tool.name, dependents.into_values().collect(), affected)
        }
        RegistryImpactTarget::Module => {
            let module = store.find_module(id)?.context("module not found")?;
            let mut by_tool: BTreeMap<String, RegistryImpactDependency> = BTreeMap::new();
            for (tool_id, tool_name, version, _, _) in
                store.lifecycle_module_dependency_versions(&module.name)?
            {
                let dependent =
                    by_tool
                        .entry(tool_id.clone())
                        .or_insert_with(|| RegistryImpactDependency {
                            id: tool_id,
                            name: tool_name.clone(),
                            versions: Vec::new(),
                            paths: vec![vec![tool_name, module.name.clone()]],
                            path_provenance: vec![vec![vec!["code_reference".into()]]],
                            derived_from: vec!["code_reference".into()],
                        });
                dependent.versions.push(version);
            }
            let affected = by_tool
                .values()
                .map(|dependent| (dependent.id.clone(), dependent.name.clone()))
                .collect::<Vec<_>>();
            let dependents: Vec<_> = by_tool.into_values().collect();
            (module.name, dependents, affected)
        }
    };

    dependents.sort_by(|left, right| {
        left.name
            .to_lowercase()
            .cmp(&right.name.to_lowercase())
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.id.cmp(&right.id))
    });

    let affected_ids = affected_tools
        .iter()
        .map(|(id, _)| id.clone())
        .collect::<HashSet<_>>();
    let mut sessions: BTreeMap<String, RegistryImpactSession> = BTreeMap::new();
    for (session_id, session_name, tool_id, tool_name, listed, pinned) in
        store.lifecycle_session_tools()?
    {
        if !affected_ids.contains(&tool_id) || (!listed && !pinned) {
            continue;
        }
        let session = sessions
            .entry(session_id.clone())
            .or_insert_with(|| RegistryImpactSession {
                id: session_id,
                name: session_name,
                listed_tools: Vec::new(),
                pinned_tools: Vec::new(),
            });
        if listed {
            session.listed_tools.push(tool_name.clone());
        }
        if pinned {
            session.pinned_tools.push(tool_name);
        }
    }

    let global_pins = store
        .current_tools()?
        .into_iter()
        .filter(|(tool, _)| affected_ids.contains(&tool.id) && tool.pinned)
        .map(|(tool, _)| (tool.id, tool.name))
        .collect::<Vec<_>>();
    if !global_pins.is_empty() {
        for session in store.list_sessions()? {
            let entry =
                sessions
                    .entry(session.id.clone())
                    .or_insert_with(|| RegistryImpactSession {
                        id: session.id,
                        name: session.name,
                        listed_tools: Vec::new(),
                        pinned_tools: Vec::new(),
                    });
            for (tool_id, tool_name) in &global_pins {
                if affected_ids.contains(tool_id) {
                    entry.pinned_tools.push(tool_name.clone());
                    entry.listed_tools.push(tool_name.clone());
                }
            }
        }
    }
    for session in sessions.values_mut() {
        session.listed_tools.sort();
        session.listed_tools.dedup();
        session.pinned_tools.sort();
        session.pinned_tools.dedup();
    }

    let cutoff = (chrono::Utc::now() - chrono::Duration::days(30)).to_rfc3339();
    let counts = store
        .lifecycle_invocation_counts(&cutoff)?
        .into_iter()
        .collect::<HashMap<_, _>>();
    let mut recent_invocations = affected_tools
        .iter()
        .map(|(tool_id, tool_name)| RegistryImpactInvocationCount {
            tool: tool_name.clone(),
            count: counts.get(tool_id).copied().unwrap_or_default(),
        })
        .collect::<Vec<_>>();
    recent_invocations.sort_by(|left, right| left.tool.cmp(&right.tool));

    let namespace_stats = store
        .lifecycle_store_namespaces()?
        .into_iter()
        .map(|(namespace, key_count, bytes)| (namespace, (key_count, bytes)))
        .collect::<HashMap<_, _>>();
    let mut namespace_users: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut relevant_namespaces = BTreeSet::new();
    for (tool_id, tool_name) in &affected_tools {
        let own = format!("tool:{tool_id}");
        if namespace_stats.contains_key(&own) {
            relevant_namespaces.insert(own);
        }
        for (_, code) in store.lifecycle_tool_version_code(tool_id)? {
            for namespace in crate::tools::store_namespace_dependencies(&code) {
                let key = format!("shared:{namespace}");
                if namespace_stats.contains_key(&key) {
                    relevant_namespaces.insert(key.clone());
                    namespace_users
                        .entry(key)
                        .or_default()
                        .insert(tool_name.clone());
                }
            }
        }
    }
    for (tool, version) in store.current_tools()? {
        for namespace in crate::tools::store_namespace_dependencies(&version.code) {
            let key = format!("shared:{namespace}");
            if relevant_namespaces.contains(&key) {
                namespace_users
                    .entry(key)
                    .or_default()
                    .insert(tool.name.clone());
            }
        }
    }
    let mut store_namespaces = relevant_namespaces
        .into_iter()
        .filter_map(|namespace| {
            let (key_count, bytes) = namespace_stats.get(&namespace).copied()?;
            let deleted = target == RegistryImpactTarget::Tool
                && action == RegistryImpactAction::Purge
                && namespace == format!("tool:{id}");
            Some(RegistryImpactStoreNamespace {
                name: namespace.clone(),
                key_count,
                bytes,
                deleted,
                used_by: namespace_users
                    .remove(&namespace)
                    .unwrap_or_default()
                    .into_iter()
                    .collect(),
            })
        })
        .collect::<Vec<_>>();
    store_namespaces.sort_by(|left, right| left.name.cmp(&right.name));

    Ok(RegistryImpactPreview {
        target,
        action,
        id: id.to_string(),
        name,
        dependents,
        sessions: sessions.into_values().collect(),
        recent_invocations,
        store_namespaces,
    })
}
