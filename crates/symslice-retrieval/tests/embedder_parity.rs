use symslice_retrieval::embedder::Embedder;

#[test]
fn potion_vectors_match_frozen_fixture() {
    let fixture_path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/potion_embed_1k.json");
    let raw = std::fs::read_to_string(fixture_path).expect("fixture missing");
    let doc: serde_json::Value = serde_json::from_str(&raw).expect("fixture json");
    let strings: Vec<String> = doc["strings"]
        .as_array()
        .expect("strings array")
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let expected: Vec<Vec<f32>> = doc["vectors"]
        .as_array()
        .expect("vectors array")
        .iter()
        .map(|row| {
            row.as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_f64().unwrap() as f32)
                .collect()
        })
        .collect();
    assert_eq!(strings.len(), expected.len());
    assert!(strings.len() >= 1000, "expected >=1000 strings");

    let embedder = Embedder::load().expect("load embedder");
    let got = embedder.encode(&strings).expect("encode");
    assert_eq!(got.len(), expected.len());
    let mut worst = 0.0f32;
    for (a, b) in got.iter().zip(expected.iter()) {
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(b.iter()) {
            worst = worst.max((x - y).abs());
        }
    }
    assert!(
        worst < 1e-5,
        "max abs diff {worst} exceeds 1e-5 vs model2vec fixture"
    );
}
