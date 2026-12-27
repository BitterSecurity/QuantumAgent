use quantum_agent_checkpoint::base::{CheckpointConfig, Saver, empty_checkpoint};
use quantum_agent_checkpoint::serde::Typed;
use quantum_agent_checkpoint::value::CVal;
use quantum_agent_checkpoint_postgres::PgSaver;
use serde_json::json;

#[tokio::test]
async fn postgres_transcript_excludes_unrelated_channels_and_detects_presence() {
    let Ok(uri) = std::env::var("LG_PG_URI") else {
        eprintln!("LG_PG_URI not set: skipped");
        return;
    };
    let pg = PgSaver::connect(&uri, 2).await.unwrap().with_server_json();
    pg.setup().await.unwrap();
    let saver = Saver::new(pg);
    let thread = format!(
        "transcript-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let config = CheckpointConfig::new(&thread, "", None);
    let mut checkpoint = empty_checkpoint();
    checkpoint.channel_values.insert(
        "messages".into(),
        Typed::channel(
            "messages",
            &CVal::json(json!([{"type":"human","content":"hello"}])),
        ),
    );
    checkpoint.channel_values.insert(
        "files".into(),
        Typed::channel(
            "files",
            &CVal::json(json!({"secret":"SENTINEL".repeat(1_100_000)})),
        ),
    );
    checkpoint
        .channel_versions
        .insert("messages".into(), json!(1));
    checkpoint.channel_versions.insert("files".into(), json!(1));
    let versions = checkpoint.channel_versions.clone();
    saver
        .put_checkpoint(&config, checkpoint, &json!({}), &versions)
        .await
        .unwrap();
    assert!(saver.has_checkpoint(&config).await.unwrap());
    let projected = saver
        .messages_view(Vec::new())
        .get_tuple(&config)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(projected.checkpoint.channel_values.len(), 1);
    assert!(projected.checkpoint.channel_values.contains_key("messages"));
    assert!(!projected.checkpoint.channel_values.contains_key("files"));
    saver.delete_thread(&thread).await.unwrap();
    assert!(!saver.has_checkpoint(&config).await.unwrap());
}
