use anyhow::{Context, Result};
use formless_protocol::{
    RegistryImpactAction, RegistryImpactDependency, RegistryImpactInvocationCount,
    RegistryImpactPreview, RegistryImpactSession, RegistryImpactStoreNamespace,
    RegistryImpactTarget,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use crate::storage::Store;

/// Include literal references in all modules a Tool can load. A module may
/// load itself or be shared by multiple parents.
fn tool_references(
    code: &str,
    modules: &HashMap<String, &str>,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut calls = BTreeSet::new();
    let mut namespaces = BTreeSet::new();
    let mut seen = HashSet::new();
    let mut pending = vec![code];
    while let Some(source) = pending.pop() {
        let (targets, loads) = crate::tools::code_dependencies(source);
        calls.extend(targets);
        namespaces.extend(crate::tools::store_namespace_dependencies(source));
        for load in loads {
            let key = load.to_ascii_lowercase();
            if let Some(&child) = modules.get(&key) {
                if seen.insert(key) {
                    pending.push(child);
                }
            }
        }
    }
    (calls, namespaces)
}

/// An incomplete scan can inform a reader, but cannot authorize a change.
pub(crate) fn mutation_preview(
    store: &Store,
    id: &str,
    target: RegistryImpactTarget,
    action: RegistryImpactAction,
) -> Result<RegistryImpactPreview> {
    let impact = preview(store, id, target, action)?;
    anyhow::ensure!(
        !impact.module_sources_incomplete,
        RegistryImpactPreview::INCOMPLETE_WARNING
    );
    Ok(impact)
}

pub(crate) fn preview(
    store: &Store,
    id: &str,
    target: RegistryImpactTarget,
    action: RegistryImpactAction,
) -> Result<RegistryImpactPreview> {
    let module_code = store.lifecycle_module_code()?;
    let modules = module_code
        .entries
        .iter()
        .map(|(name, code)| (name.to_ascii_lowercase(), code.as_str()))
        .collect();
    let active = store.current_tools()?;
    let current_versions = active
        .iter()
        .map(|(tool, version)| (tool.id.as_str(), version.version))
        .collect::<HashMap<_, _>>();
    let mut target_tool = None;
    let mut dependents: BTreeMap<String, RegistryImpactDependency> = BTreeMap::new();
    let mut queue = VecDeque::new();
    let name = match target {
        RegistryImpactTarget::Tool => {
            let tool = store.tool_info(id)?.context("tool not found")?;
            queue.push_back((
                tool.id.clone(),
                vec![tool.name.clone()],
                Vec::<Vec<String>>::new(),
            ));
            let name = tool.name.clone();
            target_tool = Some(tool);
            name
        }
        RegistryImpactTarget::Module => {
            let module = store.find_module(id)?.context("module not found")?;
            let mut reverse_modules: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (name, code) in &module_code.entries {
                for required in crate::tools::code_dependencies(code).1 {
                    reverse_modules
                        .entry(required.to_lowercase())
                        .or_default()
                        .push(name.clone());
                }
            }
            let mut module_paths = VecDeque::from([vec![module.name.clone()]]);
            let mut visited_modules = HashSet::from([module.name.to_lowercase()]);
            while let Some(path) = module_paths.pop_front() {
                for (tool_id, tool_name, version) in
                    store.lifecycle_module_dependency_versions(&path[0])?
                {
                    let mut tool_path = vec![tool_name.clone()];
                    tool_path.extend(path.iter().cloned());
                    let provenance = vec![vec!["code_reference".into()]; path.len()];
                    let dependent = dependents.entry(tool_id.clone()).or_insert_with(|| {
                        RegistryImpactDependency {
                            id: tool_id.clone(),
                            name: tool_name,
                            versions: Vec::new(),
                            paths: Vec::new(),
                            path_provenance: Vec::new(),
                            derived_from: vec!["code_reference".into()],
                        }
                    });
                    dependent.versions.push(version);
                    if !dependent.paths.contains(&tool_path) {
                        dependent.paths.push(tool_path.clone());
                        dependent.path_provenance.push(provenance.clone());
                    }
                    if current_versions.get(tool_id.as_str()) == Some(&version)
                        && !queue.iter().any(|(id, _, _)| id == &tool_id)
                    {
                        queue.push_back((tool_id, tool_path, provenance));
                    }
                }
                for name in reverse_modules
                    .get(&path[0].to_lowercase())
                    .into_iter()
                    .flatten()
                {
                    if visited_modules.insert(name.to_lowercase()) {
                        let mut next = vec![name.clone()];
                        next.extend(path.iter().cloned());
                        module_paths.push_back(next);
                    }
                }
            }
            module.name
        }
    };

    let active_by_name = active
        .iter()
        .map(|(tool, _)| (tool.name.to_lowercase(), tool.id.clone()))
        .collect::<HashMap<_, _>>();
    let active_by_id = active
        .iter()
        .map(|(tool, version)| (tool.id.clone(), (tool, version)))
        .collect::<HashMap<_, _>>();
    let mut edges: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    let mut current_namespaces = HashMap::new();
    for (caller, version) in &active {
        let (calls, namespaces) = tool_references(&version.code, &modules);
        current_namespaces.insert(caller.id.as_str(), namespaces);
        for called in calls {
            if let Some(called_id) = active_by_name.get(&called.to_lowercase()).or_else(|| {
                target_tool
                    .as_ref()
                    .filter(|tool| called.eq_ignore_ascii_case(&tool.name))
                    .map(|tool| &tool.id)
            }) {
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
            && (target_tool.as_ref().is_some_and(|tool| called == tool.id)
                || active_by_id.contains_key(&called))
        {
            edges
                .entry((caller, called))
                .or_default()
                .insert("recorded_invocation".into());
        }
    }

    let mut reverse_edges: BTreeMap<String, Vec<(String, BTreeSet<String>)>> = BTreeMap::new();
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

    let mut visited = queue
        .iter()
        .map(|(id, _, _)| id.clone())
        .collect::<HashSet<_>>();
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
            let derived_from: Vec<String> = path_provenance
                .iter()
                .flatten()
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let dependent =
                dependents
                    .entry(caller_id.clone())
                    .or_insert_with(|| RegistryImpactDependency {
                        id: caller_id.clone(),
                        name: caller.name.clone(),
                        versions: Vec::new(),
                        paths: Vec::new(),
                        path_provenance: Vec::new(),
                        derived_from: Vec::new(),
                    });
            dependent.versions.push(version.version);
            dependent.paths.push(path.clone());
            dependent.path_provenance.push(path_provenance.clone());
            dependent.derived_from.extend(derived_from);
            visited.insert(caller_id.clone());
            queue.push_back((caller_id.clone(), path, path_provenance));
        }
    }
    let affected_tools = target_tool
        .into_iter()
        .map(|tool| (tool.id, tool.name))
        .chain(
            dependents
                .values()
                .map(|dependent| (dependent.id.clone(), dependent.name.clone())),
        )
        .collect::<Vec<_>>();
    let mut dependents = dependents.into_values().collect::<Vec<_>>();
    for dependent in &mut dependents {
        dependent.versions.sort_unstable();
        dependent.versions.dedup();
        dependent.derived_from.sort();
        dependent.derived_from.dedup();
    }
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
        for (version, code) in store.lifecycle_tool_version_code(tool_id)? {
            let historical;
            let namespaces = if current_versions.get(tool_id.as_str()) == Some(&version) {
                &current_namespaces[tool_id.as_str()]
            } else {
                historical = tool_references(&code, &modules).1;
                &historical
            };
            for namespace in namespaces {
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
    for (tool, _) in &active {
        for namespace in &current_namespaces[tool.id.as_str()] {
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
        module_sources_incomplete: module_code.incomplete,
        dependents,
        sessions: sessions.into_values().collect(),
        recent_invocations,
        store_namespaces,
    })
}
