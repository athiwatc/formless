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

/// Generate a one-layer, three-token Qwen2 fixture. This exercises the real
/// GGUF loader, tokenizer and CPU inference path, not title quality.
#[cfg(feature = "embedded-llm")]
#[test]
fn embedded_naming_runs_offline_inference() -> anyhow::Result<()> {
    use candle_core::{
        quantized::{gguf_file, gguf_file::Value, GgmlDType, QTensor},
        Device, Tensor,
    };

    let root = std::env::temp_dir().join(format!("fl-naming-gguf-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("data"), root.join("config"))?;
    std::fs::create_dir_all(namer::models_dir(&paths))?;
    let mut spec = ModelSpec {
        id: "offline-inference-fixture",
        ..namer::QWEN2_5_0_5B
    };
    // The tokenizer maps any prompt to [UNK]. Zero attention and MLP
    // projections leave the embeddings intact: [UNK] -> Travel -> stop.
    std::fs::write(
        spec.tokenizer_path(&paths),
        r#"{"model":{"type":"WordLevel","unk_token":"[UNK]","vocab":{"[UNK]":0,"Travel":1,"<|im_end|>":2}}}"#,
    )?;
    let f32_weights = |t: Tensor| QTensor::quantize(&t, GgmlDType::F32);
    let a = [1f32, 0., 0., 0.];
    let b = [0f32, 1., 0., 0.];
    let zero = [0f32; 4];
    let embeddings = f32_weights(Tensor::new(&[a, b, zero], &Device::Cpu)?)?;
    let output = f32_weights(Tensor::new(&[zero, a, b], &Device::Cpu)?)?;
    let norm = f32_weights(Tensor::new(&[1f32; 4], &Device::Cpu)?)?;
    let bias = f32_weights(Tensor::new(&zero, &Device::Cpu)?)?;
    let matrix = f32_weights(Tensor::new(&[zero; 4], &Device::Cpu)?)?;
    let mut weights = std::fs::File::create(spec.gguf_path(&paths))?;
    gguf_file::write(
        &mut weights,
        &[
            ("qwen2.attention.head_count", &Value::U32(1)),
            ("qwen2.attention.head_count_kv", &Value::U32(1)),
            ("qwen2.embedding_length", &Value::U32(4)),
            ("qwen2.context_length", &Value::U32(32)),
            ("qwen2.block_count", &Value::U32(1)),
            ("qwen2.attention.layer_norm_rms_epsilon", &Value::F32(1e-6)),
        ],
        &[
            ("token_embd.weight", &embeddings),
            ("output_norm.weight", &norm),
            ("output.weight", &output),
            ("blk.0.attn_norm.weight", &norm),
            ("blk.0.ffn_norm.weight", &norm),
            ("blk.0.attn_q.bias", &bias),
            ("blk.0.attn_k.bias", &bias),
            ("blk.0.attn_v.bias", &bias),
            ("blk.0.attn_q.weight", &matrix),
            ("blk.0.attn_k.weight", &matrix),
            ("blk.0.attn_v.weight", &matrix),
            ("blk.0.attn_output.weight", &matrix),
            ("blk.0.ffn_gate.weight", &matrix),
            ("blk.0.ffn_down.weight", &matrix),
            ("blk.0.ffn_up.weight", &matrix),
        ],
    )?;
    spec.gguf_bytes = weights.metadata()?.len();
    drop(weights);
    let title = namer::title(&paths, Some(&spec), "Plan a trip");
    std::fs::remove_dir_all(root)?;
    assert_eq!(title, Some(("Travel".into(), TitleSource::Model)));
    Ok(())
}
