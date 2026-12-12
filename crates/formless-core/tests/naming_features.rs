//! Exercise the production naming API in both the normal workspace and
//! the isolated --no-default-features core job, without downloading a model.
use formless_core::{
    namer::{self, ModelSpec, TitleSource},
    Paths,
};

#[test]
fn naming_respects_the_compiled_feature_even_with_cached_files() {
    let root = std::env::temp_dir().join(format!("fl-naming-features-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
    let spec = ModelSpec {
        id: "naming-feature-fixture",
        gguf_bytes: 4,
        ..namer::QWEN2_5_0_5B
    };
    let message = "Plan a trip\nMore details";
    let heuristic = Some(("Plan a trip".into(), TitleSource::Heuristic));
    assert!(!namer::model_ready(&paths, Some(&spec)));
    assert_eq!(namer::title(&paths, Some(&spec), message), heuristic);

    // The readiness check only needs both paths and the pinned byte count.
    // Never try to load the fixture as actual weights.
    std::fs::create_dir_all(namer::models_dir(&paths)).unwrap();
    std::fs::write(spec.gguf_path(&paths), b"test").unwrap();
    std::fs::write(spec.tokenizer_path(&paths), b"{}").unwrap();
    assert!(spec.installed(&paths));
    assert_eq!(namer::embedded_available(), cfg!(feature = "embedded-llm"));
    assert_eq!(
        namer::model_ready(&paths, Some(&spec)),
        cfg!(feature = "embedded-llm")
    );
    #[cfg(not(feature = "embedded-llm"))]
    {
        assert_eq!(namer::title(&paths, Some(&spec), message), heuristic);
        assert!(namer::llm_title(&paths, &spec, message)
            .unwrap_err()
            .to_string()
            .contains("no embedded model support"));
    }
    std::fs::remove_dir_all(root).unwrap();
}
