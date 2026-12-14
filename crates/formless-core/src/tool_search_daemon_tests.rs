//! Synthetic registry only. No fixture Tool, provider or external server runs.
use super::*;

fn fixture() -> (std::path::PathBuf, Arc<Daemon>, String) {
    let root = std::env::temp_dir().join(format!("fl-index-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("d"), root.join("c")).unwrap();
    let mut cfg = Config::default();
    cfg.naming.enabled = false;
    cfg.save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    let session = daemon.with_store(|st| st.create_session(None)).unwrap().id;
    (root, daemon, session)
}

#[tokio::test]
async fn find_tools_reuses_the_index_and_notices_other_writers_and_changed_versions() {
    let _environment = crate::credential_env::EnvGuard::isolated();
    let (root, daemon, session) = fixture();
    let add = |desc: &str| {
        daemon
            .with_store(|st| {
                st.create_tool_version(
                    "fixture_pond",
                    desc,
                    "{}",
                    "{}",
                    "function run() {}",
                    &Default::default(),
                    64,
                    "test",
                )
            })
            .unwrap()
            .0
    };
    let tool = add("น้ำปลา 水果");
    let find = |query: &str| -> Value {
        serde_json::from_str(
            &daemon
                .find_tools_impl(&session, &json!({"query":query}))
                .unwrap(),
        )
        .unwrap()
    };
    let cached = || daemon.tool_search.locked().as_ref().unwrap().index.clone();
    assert!(find("unrelatedfixture")["tools"]
        .as_array()
        .unwrap()
        .is_empty());
    let cold = cached();
    assert!(cold.duplicates.get().is_none());
    for term in ["水", "น้ำปลา", "水果", "水"] {
        assert_eq!(find(term)["tools"][0]["name"], "fixture_pond");
        assert!(Arc::ptr_eq(&cold, &cached()));
    }
    assert!(cold.duplicates.get().is_some());
    daemon
        .with_store(|st| {
            st.record_invocation(
                &tool.id,
                1,
                Some(&session),
                None,
                None,
                "success",
                "",
                "{}",
                "{}",
                "",
                1,
                10,
            )?;
            st.pin_definition(&session, &tool.id, 1, "{}")
        })
        .unwrap();
    assert_eq!(find("水")["tools"][0]["invocations"], 1);
    assert!(Arc::ptr_eq(&cold, &cached()));
    let other = Store::open(&daemon.paths.db_file()).unwrap();
    other.set_tool_title(&tool.id, "externalneedle").unwrap();
    assert_eq!(find("externalneedle")["tools"][0]["name"], "fixture_pond");
    assert!(!Arc::ptr_eq(&cold, &cached()));
    drop(other);
    daemon
        .with_store(|st| st.pin_definition(&session, &tool.id, 1, "{}"))
        .unwrap();
    add("updatedneedle");
    let result = find("updatedneedle");
    assert!(result["upgraded"][0].as_str().unwrap().contains("v1 to v2"));
    assert!(find("水")["tools"].as_array().unwrap().is_empty());
    daemon
        .with_store(|st| st.set_tool_disabled(&tool.id, true))
        .unwrap();
    assert!(find("updatedneedle")["tools"]
        .as_array()
        .unwrap()
        .is_empty());
    drop(daemon);
    std::fs::remove_dir_all(root).unwrap();
}

fn seed_registry(st: &Store) {
    let padding = "x".repeat(2_000);
    for i in 0..500 {
        st.create_tool_version(
            &format!("invoice{i}"),
            &format!("Lookup invoice fixture{i}"),
            r#"{"type":"object","properties":{"id":{"type":"string"}}}"#,
            "{}",
            &format!("function run() {{ return {i}; }} /*{padding}*/"),
            &Default::default(),
            64,
            "test",
        )
        .unwrap();
    }
}

/// Isolate index time from Session writes, MCP history, JSON and other
/// handler costs; this number alone is not an end-to-end timing.
#[test]
#[ignore = "manual component timings; compare with measure_find_tools_500"]
fn measure_tool_index_500() {
    let store = Store::open_in_memory().unwrap();
    seed_registry(&store);
    let start = std::time::Instant::now();
    let index = toolreg::ToolSearchIndex::load(&store).unwrap();
    let signatures = store.tool_duplicate_signatures().unwrap();
    let search = || {
        std::hint::black_box(store.tool_search_fingerprint().unwrap());
        let usage = store.tool_search_usage().unwrap();
        let hits = index.rank("invoice lookup", 8, "bm25", Some(&usage));
        assert_eq!(hits.len(), 8);
        for hit in hits {
            std::hint::black_box(crate::dupes::similar_names(&signatures, &hit.name));
        }
    };
    search();
    eprintln!(
        "500 Tool corpus, signatures and first search: {:?}",
        start.elapsed()
    );
    let mut warm: Vec<_> = (0..100)
        .map(|_| {
            let start = std::time::Instant::now();
            search();
            start.elapsed()
        })
        .collect();
    warm.sort_unstable();
    eprintln!(
        "500 Tool index warm: median {:?}, p95 {:?}",
        warm[49], warm[94]
    );
}

/// cargo test --release -p formless-core --lib measure_find_tools_500 -- --ignored --nocapture
#[tokio::test]
#[ignore = "manual performance measurement; no noisy wall-clock threshold in CI"]
async fn measure_find_tools_500() {
    let _environment = crate::credential_env::EnvGuard::isolated();
    let (root, daemon, session) = fixture();
    daemon
        .with_store(|st| {
            seed_registry(st);
            Ok(())
        })
        .unwrap();
    let args = json!({"query": "invoice lookup", "limit": 8});
    let mut warm = Vec::new();
    for iteration in 0..=100 {
        let start = std::time::Instant::now();
        let result = daemon.find_tools_impl(&session, &args).unwrap();
        let elapsed = start.elapsed();
        let parsed: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(parsed["tools"].as_array().unwrap().len(), 8);
        if iteration == 0 {
            eprintln!("find_tools 500 cold (including index build): {elapsed:?}");
        } else {
            warm.push(elapsed);
        }
    }
    warm.sort_unstable();
    eprintln!(
        "find_tools 500 warm: median {:?}, p95 {:?}",
        warm[49], warm[94]
    );
    drop(daemon);
    std::fs::remove_dir_all(root).unwrap();
}
