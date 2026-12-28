//! In-memory state kept across `quantum-agent dev` restarts and reloads (`QUANTUM_AGENT_DEV_STATE`, a JSON
//! file), as upstream's in-memory runtime pickles its records, checkpoints and store into
//! `.langgraph_api` (every 10 s and at shutdown) and loads them at start. Runs left `running` are
//! retried at start (the run recovery of [`crate::runs::recover`]), as upstream's.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use quantum_agent::checkpoint::base::{Checkpoint, CheckpointConfig, Saver};
use quantum_agent::checkpoint::serde::Typed;
use quantum_agent::store::base::{IndexSpec, Store};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::meta::MetaStore;
use crate::model::{Assistant, AssistantVersion};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

fn typed_json(t: &Typed) -> Value {
    json!([t.kind, B64.encode(&t.data)])
}

fn typed_from(v: &Value) -> Option<Typed> {
    let a = v.as_array()?;
    Some(Typed::new(a.first()?.as_str()?.to_string(), B64.decode(a.get(1)?.as_str()?).ok()?))
}

/// A JSON array written element by element.
struct Seq {
    first: bool,
}

impl Seq {
    fn open<W: Write>(w: &mut W, key: &str, first_key: bool) -> std::io::Result<Seq> {
        write!(w, "{}{}:[", if first_key { "{" } else { "," }, Value::String(key.into()))?;
        Ok(Seq { first: true })
    }

    fn item<W: Write, T: serde::Serialize + ?Sized>(&mut self, w: &mut W, v: &T) -> std::io::Result<()> {
        if !std::mem::take(&mut self.first) {
            w.write_all(b",")?;
        }
        serde_json::to_writer(&mut *w, v).map_err(std::io::Error::other)
    }

    fn close<W: Write>(self, w: &mut W) -> std::io::Result<()> {
        w.write_all(b"]")
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedAssistant {
    #[serde(flatten)]
    a: Assistant,
    versions: Vec<AssistantVersion>,
}

fn io_err(e: std::io::Error) -> crate::meta::DbError {
    crate::meta::DbError::new(format!("writing dev state: {e}"), false)
}

/// Write the state of an in-memory server as JSON (`{"assistants", "threads", "runs", "crons",
/// "checkpoints", "store"}`). A custom checkpointer or store keeps its own data
/// (`checkpointer.path` / `store.path`), so only the built-in ones are saved.
///
/// Streamed record by record (a thread's checkpoints at a time) rather than built as one JSON
/// value first: the whole-state value and its serialized copy took several times the state's own
/// memory at every save, and the allocator kept that peak (L3 sat-w1: 12.7k runs, 4 GB killed).
/// Upstream pickles its dicts straight into the file the same way.
pub async fn write<W: Write + Send>(w: &mut W, meta: &dyn MetaStore, saver: Option<&Saver>, store: Option<&Store>) -> crate::meta::DbResult<()> {
    let mut seq = Seq::open(w, "assistants", true).map_err(io_err)?;
    for a in meta.assistant_list().await? {
        let Some(mut versions) = meta.assistant_versions(&a.assistant_id, &|_: &Assistant| true).await? else { continue };
        // Keep equal-version rows in their source order when saving an
        // API-ordered (version-descending) list for a later reload.
        versions.sort_by_key(|v| v.version);
        seq.item(w, &SavedAssistant { a, versions }).map_err(io_err)?;
    }
    seq.close(w).map_err(io_err)?;
    // one thread record at a time: a copy of every record (values included) was a peak of its own
    let mut ids = meta.thread_ids().await?;
    let mut seq = Seq::open(w, "threads", false).map_err(io_err)?;
    let mut kept = Vec::with_capacity(ids.len());
    for id in ids.drain(..) {
        // a thread deleted since the id list was taken is left out
        if let Some(t) = meta.thread_get(&id).await? {
            seq.item(w, &t).map_err(io_err)?;
            kept.push(id);
        }
    }
    let ids = kept;
    seq.close(w).map_err(io_err)?;
    let mut seq = Seq::open(w, "runs", false).map_err(io_err)?;
    for id in &ids {
        for r in meta.run_list(id).await? {
            seq.item(w, &r).map_err(io_err)?;
        }
    }
    seq.close(w).map_err(io_err)?;
    let mut seq = Seq::open(w, "crons", false).map_err(io_err)?;
    for c in meta.cron_list().await? {
        seq.item(w, &c).map_err(io_err)?;
    }
    seq.close(w).map_err(io_err)?;
    let mut seq = Seq::open(w, "checkpoints", false).map_err(io_err)?;
    if let Some(saver) = saver {
        for id in &ids {
            let cfg = CheckpointConfig { thread_id: id.clone(), any_ns: true, ..Default::default() };
            let mut tuples = saver.list_tuples(Some(&cfg), None, None, None).await?;
            tuples.reverse();
            for tp in tuples {
                let c = &tp.checkpoint;
                seq.item(
                    w,
                    &json!({
                        "thread_id": id, "ns": tp.config.checkpoint_ns,
                        "parent": tp.parent_config.as_ref().and_then(|p| p.checkpoint_id.clone()),
                        "checkpoint": {
                            "v": c.v, "id": c.id, "ts": c.ts,
                            "channel_values": c.channel_values.iter().map(|(k, v)| (k.clone(), typed_json(v))).collect::<Map<String, Value>>(),
                            "channel_versions": c.channel_versions, "versions_seen": c.versions_seen,
                            "updated_channels": c.updated_channels, "extra": c.extra,
                        },
                        "metadata": tp.metadata,
                        "writes": tp.pending_writes.iter().map(|w| json!([w.task_id, w.channel, typed_json(&w.value)])).collect::<Vec<_>>(),
                    }),
                )
                .map_err(io_err)?;
            }
        }
    }
    seq.close(w).map_err(io_err)?;
    let mut seq = Seq::open(w, "store", false).map_err(io_err)?;
    if let Some(store) = store {
        let nss = store.list_namespaces(None, None, None, i64::MAX / 2, 0).await
            .map_err(crate::meta::DbError::from)?;
        for ns in nss {
            let found = store.search(&ns, None, None, i64::MAX / 2, 0).await
                .map_err(crate::meta::DbError::from)?;
            for s in found.into_iter().filter(|s| s.item.namespace == ns) {
                seq.item(w, &json!({"namespace": s.item.namespace, "key": s.item.key, "value": s.item.value})).map_err(io_err)?;
            }
        }
    }
    seq.close(w).map_err(io_err)?;
    w.write_all(b"}").map_err(io_err)?;
    w.flush().map_err(io_err)
}

/// The state of an in-memory server as one JSON value ([`write()`] parsed back; tests).
pub async fn export(meta: &dyn MetaStore, saver: Option<&Saver>, store: Option<&Store>) -> crate::meta::DbResult<Value> {
    let mut buf = Vec::new();
    write(&mut buf, meta, saver, store).await?;
    serde_json::from_slice(&buf).map_err(|e| crate::meta::DbError::new(format!("dev state: {e}"), false))
}

fn invalid(path: &str, why: impl std::fmt::Display) -> crate::meta::DbError {
    crate::meta::DbError::new(format!("dev state {path}: {why}"), false)
}

fn parse<T: DeserializeOwned>(v: &Value, path: &str) -> crate::meta::DbResult<T> {
    serde_json::from_value(v.clone()).map_err(|e| invalid(path, e))
}

fn field<T: DeserializeOwned>(v: &Value, key: &str, path: &str) -> crate::meta::DbResult<T> {
    parse(v.get(key).ok_or_else(|| invalid(path, format!("missing {key}")))?, &format!("{path}.{key}"))
}

fn list<'a>(v: &'a Value, key: &str) -> crate::meta::DbResult<&'a [Value]> {
    v.get(key).and_then(Value::as_array).map(Vec::as_slice)
        .ok_or_else(|| invalid(key, "expected array"))
}

fn in_record(mut e: crate::meta::DbError, path: &str) -> crate::meta::DbError {
    e.message = format!("dev state {path}: {}", e.message);
    e
}

/// Load a dev restart file into a fresh in-memory server. The format does not
/// retain PostgreSQL assistant-version ordinals or provide a multi-store transaction.
/// A failed import must not be followed by serving or saving its partial state.
pub async fn import(v: &Value, meta: &dyn MetaStore, saver: Option<&Saver>, store: Option<&Store>) -> crate::meta::DbResult<()> {
    if meta.is_postgres_runtime() {
        return Err(invalid("import", "PostgreSQL restore is unsupported; use a database backup with absolute version ordinals"));
    }
    if !meta.assistant_list().await?.is_empty() || !meta.thread_ids().await?.is_empty()
        || !meta.cron_list().await?.is_empty() || meta.run_count().await? != 0
    {
        return Err(invalid("import", "target is not empty"));
    }
    if let Some(saver) = saver
        && !saver.list_tuples(None, None, None, Some(1)).await.map_err(crate::meta::DbError::from)?.is_empty()
    {
        return Err(invalid("import", "target saver is not empty"));
    }
    if let Some(store) = store
        && !store.list_namespaces(None, None, None, 1, 0).await.map_err(crate::meta::DbError::from)?.is_empty()
    {
        return Err(invalid("import", "target store is not empty"));
    }
    let assistants = list(v, "assistants")?;
    let threads = list(v, "threads")?;
    let runs = list(v, "runs")?;
    let crons = list(v, "crons")?;
    let checkpoints = list(v, "checkpoints")?;
    let items = list(v, "store")?;
    if !checkpoints.is_empty() && saver.is_none() {
        return Err(invalid("checkpoints", "no owned saver is available"));
    }
    if !items.is_empty() && store.is_none() {
        return Err(invalid("store", "no owned store is available"));
    }
    for (i, row) in assistants.iter().enumerate() {
        let path = format!("assistants[{i}]");
        let SavedAssistant { a, versions } = parse(row, &path)?;
        // System assistants are registered from the current graph configuration.
        if a.metadata.get("created_by").and_then(Value::as_str) != Some("system") {
            meta.assistant_create(a, versions).await.map_err(|e| in_record(e, &path))?;
        }
    }
    for (i, row) in threads.iter().enumerate() {
        let path = format!("threads[{i}]");
        meta.thread_put(parse(row, &path)?).await.map_err(|e| in_record(e, &path))?;
    }
    for (i, row) in runs.iter().enumerate() {
        let path = format!("runs[{i}]");
        meta.run_put(parse(row, &path)?).await.map_err(|e| in_record(e, &path))?;
    }
    for (i, row) in crons.iter().enumerate() {
        let path = format!("crons[{i}]");
        meta.cron_put(parse(row, &path)?).await.map_err(|e| in_record(e, &path))?;
    }
    if let Some(saver) = saver {
        for (i, row) in checkpoints.iter().enumerate() {
            let path = format!("checkpoints[{i}]");
            let tid: String = field(row, "thread_id", &path)?;
            let ns: String = field(row, "ns", &path)?;
            let parent: Option<String> = field(row, "parent", &path)?;
            let metadata: Value = field(row, "metadata", &path)?;
            let ck = row.get("checkpoint").filter(|v| v.is_object())
                .ok_or_else(|| invalid(&format!("{path}.checkpoint"), "expected object"))?;
            let values = ck.get("channel_values").and_then(Value::as_object)
                .ok_or_else(|| invalid(&format!("{path}.checkpoint.channel_values"), "expected object"))?;
            let mut channel_values = indexmap::IndexMap::new();
            for (name, value) in values {
                channel_values.insert(name.clone(), typed_from(&value).ok_or_else(|| invalid(&format!("{path}.checkpoint.channel_values.{name}"), "invalid typed value"))?);
            }
            let checkpoint = Checkpoint {
                v: field(&ck, "v", &path)?,
                id: field(&ck, "id", &path)?,
                ts: field(&ck, "ts", &path)?,
                channel_values,
                channel_versions: field(&ck, "channel_versions", &path)?,
                versions_seen: field(&ck, "versions_seen", &path)?,
                updated_channels: field(&ck, "updated_channels", &path)?,
                extra: field(&ck, "extra", &path)?,
            };
            let writes: Vec<Value> = field(row, "writes", &path)?;
            let mut by_task: indexmap::IndexMap<String, Vec<(String, Typed)>> = indexmap::IndexMap::new();
            for (j, write) in writes.iter().enumerate() {
                let parts = write.as_array().filter(|a| a.len() == 3)
                    .ok_or_else(|| invalid(&format!("{path}.writes[{j}]"), "expected [task, channel, value]"))?;
                let task: String = parse(&parts[0], &format!("{path}.writes[{j}].task"))?;
                let channel: String = parse(&parts[1], &format!("{path}.writes[{j}].channel"))?;
                let value = typed_from(&parts[2]).ok_or_else(|| invalid(&format!("{path}.writes[{j}].value"), "invalid typed value"))?;
                by_task.entry(task).or_default().push((channel, value));
            }
            let versions = checkpoint.channel_versions.clone();
            let id = checkpoint.id.clone();
            saver.put_checkpoint(&CheckpointConfig::new(&tid, &ns, parent.as_deref()), checkpoint, &metadata, &versions)
                .await.map_err(crate::meta::DbError::from).map_err(|e| in_record(e, &path))?;
            let at = CheckpointConfig::new(&tid, &ns, Some(&id));
            for (task, writes) in by_task {
                saver.put_writes_typed(&at, &writes, &task, "").await
                    .map_err(crate::meta::DbError::from).map_err(|e| in_record(e, &path))?;
            }
        }
    }
    if let Some(store) = store {
        for (i, row) in items.iter().enumerate() {
            let path = format!("store[{i}]");
            let ns: Vec<String> = field(row, "namespace", &path)?;
            let key: String = field(row, "key", &path)?;
            let value: Map<String, Value> = field(row, "value", &path)?;
            store.put(&ns, &key, value, IndexSpec::Default, None).await
                .map_err(crate::meta::DbError::from).map_err(|e| in_record(e, &path))?;
        }
    }
    Ok(())
}

/// Write the state atomically (`<file>.tmp`, then rename).
pub async fn save(path: &Path, meta: &dyn MetaStore, saver: Option<&Saver>, store: Option<&Store>) {
    let tmp = path.with_extension("tmp");
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let written = match std::fs::File::create(&tmp) {
        Ok(f) => write(&mut std::io::BufWriter::with_capacity(1 << 16, f), meta, saver, store).await,
        Err(e) => Err(io_err(e)),
    };
    let ok = match written {
        Ok(()) => std::fs::rename(&tmp, path).is_ok(),
        Err(e) => {
            tracing::warn!(error = %e, "cannot export dev state");
            false
        }
    };
    if !ok {
        tracing::warn!(path = %path.display(), "cannot save dev state");
    }
}

/// Keeps the dev state of a server: loads it, then saves it every 10 s and when dropped via
/// [`Persister::finish`].
pub struct Persister {
    path: PathBuf,
    meta: Arc<dyn MetaStore>,
    saver: Option<Saver>,
    store: Option<Store>,
    task: tokio::task::JoinHandle<()>,
}

impl Persister {
    /// Load `path` and start saving only after every record was restored.
    /// An unreadable or rejected file stays at its original path for recovery.
    /// `saver`, `store`: the built-in ones the server owns (a user's keeps its own data).
    pub async fn start(path: PathBuf, meta: Arc<dyn MetaStore>, saver: Option<Saver>, store: Option<Store>) -> crate::meta::DbResult<Self> {
        match std::fs::symlink_metadata(&path) {
            Ok(info) => {
                if !info.file_type().is_file() {
                    return Err(invalid("file", "expected a regular file; symlinks and directories are unsupported"));
                }
                let bytes = std::fs::read(&path).map_err(|e| invalid("file", e))?;
                let state: Value = serde_json::from_slice(&bytes).map_err(|e| invalid("file", e))?;
                import(&state, meta.as_ref(), saver.as_ref(), store.as_ref()).await?;
                tracing::info!(path = %path.display(), "restored dev state");
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(invalid("file", e)),
        }
        let (p, m, s, st) = (path.clone(), meta.clone(), saver.clone(), store.clone());
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                save(&p, m.as_ref(), s.as_ref(), st.as_ref()).await;
            }
        });
        Ok(Persister { path, meta, saver, store, task })
    }

    /// Stop the periodic saves and save once more.
    pub async fn finish(self) {
        self.task.abort();
        save(&self.path, self.meta.as_ref(), self.saver.as_ref(), self.store.as_ref()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::{InMemoryMeta, MetaStore, SetLatest};
    use crate::model::{Run, RunStatus};
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[tokio::test]
    async fn duplicate_versions_keep_first_match_across_memory_save_and_reload() {
        let id = uuid::Uuid::new_v4().to_string();
        let assistant = crate::state::new_assistant(id.clone(), "graph".into(), json!({}), json!({}), serde_json::Map::new(), "current".into(), None);
        let mut first = assistant.current_version();
        first.name = "first-v1".into();
        let mut second = first.clone();
        second.version = 2;
        second.name = "v2".into();
        let mut third = first.clone();
        third.name = "later-v1".into();
        let original = InMemoryMeta::default();
        original.assistant_create(assistant, vec![first, second, third]).await.unwrap();
        let names = |rows: Vec<crate::model::AssistantVersion>| rows.into_iter().map(|v| v.name).collect::<Vec<_>>();
        assert_eq!(names(original.assistant_versions(&id, &|_| true).await.unwrap().unwrap()), vec!["v2", "first-v1", "later-v1"]);

        let saved = export(&original, None, None).await.unwrap();
        let reloaded = InMemoryMeta::default();
        import(&saved, &reloaded, None, None).await.unwrap();
        assert_eq!(names(reloaded.assistant_versions(&id, &|_| true).await.unwrap().unwrap()), vec!["v2", "first-v1", "later-v1"]);
        let SetLatest::Set(selected) = reloaded.assistant_set_latest(&id, 1, &|_| true).await.unwrap() else {
            panic!("first historical version was not selectable");
        };
        assert_eq!(selected.name, "first-v1");
    }

    /// The streamed save writes what loads back into the same state: records, checkpoints
    /// (history and writes) and store items survive a save → load → save unchanged.
    #[tokio::test]
    async fn streamed_save_round_trips() {
        let mut graphs = crate::GraphRegistry::new();
        graphs.register_factory("chain", crate::testing::counter(&["n0", "n1"], 0)).unwrap();
        let app = crate::AppState::new(crate::ServerConfig::in_memory(graphs)).await;
        let r = crate::api::router(app.clone(), None);
        let call = |method: &'static str, uri: String, body: Value| {
            let r = r.clone();
            async move {
                let req = Request::builder().method(method).uri(uri).header("content-type", "application/json").body(Body::from(body.to_string())).unwrap();
                let b = r.oneshot(req).await.unwrap().into_body().collect().await.unwrap().to_bytes();
                serde_json::from_slice::<Value>(&b).unwrap_or(Value::Null)
            }
        };
        for i in 0..3 {
            let t = call("POST", "/threads".into(), json!({"metadata": {"i": i}})).await;
            let tid = t["thread_id"].as_str().unwrap();
            for _ in 0..2 {
                call("POST", format!("/threads/{tid}/runs/wait"), json!({"assistant_id": "chain", "input": {"count": i}})).await;
            }
        }
        call("PUT", "/store/items".into(), json!({"namespace": ["a", "b"], "key": "k", "value": {"x": 0.5}})).await;
        let first = export(app.meta.as_ref(), Some(&app.saver), Some(&app.store)).await.unwrap();
        assert_eq!(first["threads"].as_array().unwrap().len(), 3);
        assert_eq!(first["runs"].as_array().unwrap().len(), 6);
        assert_eq!(first["checkpoints"].as_array().unwrap().len(), 3 * 2 * 4);
        assert_eq!(first["store"].as_array().unwrap().len(), 1);
        let (meta, saver, store) = (InMemoryMeta::default(), Saver::memory(), Store::memory());
        import(&first, &meta, Some(&saver), Some(&store)).await.unwrap();
        let second = export(&meta, Some(&saver), Some(&store)).await.unwrap();
        for k in ["threads", "runs", "crons", "checkpoints", "store"] {
            assert_eq!(first[k], second[k], "{k} changed across save and load");
        }
        // the file save writes the same document
        let dir = std::env::temp_dir().join(format!("lgdev-{}", uuid::Uuid::new_v4()));
        let path = dir.join("state.json");
        save(&path, app.meta.as_ref(), Some(&app.saver), Some(&app.store)).await;
        let on_disk: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(on_disk["checkpoints"], first["checkpoints"]);
        assert_eq!(on_disk["threads"], first["threads"]);
    }

    #[tokio::test]
    async fn malformed_restore_refuses_to_start_and_preserves_file() {
        let dir = std::env::temp_dir().join(format!("lgdev-failed-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        let id = uuid::Uuid::new_v4().to_string();
        let source = InMemoryMeta::default();
        let assistant = crate::state::new_assistant(id.clone(), "graph".into(), json!({}), json!({}), serde_json::Map::new(), "saved".into(), None);
        source.assistant_create(assistant.clone(), vec![assistant.current_version()]).await.unwrap();
        let mut state = export(&source, None, None).await.unwrap();
        state["assistants"].as_array_mut().unwrap().push(json!({"bad": "record"}));
        let bytes = serde_json::to_vec(&state).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let target = Arc::new(InMemoryMeta::default());
        let result = Persister::start(path.clone(), target.clone(), None, None).await;
        let error = match result {
            Ok(_) => panic!("malformed state started a saver"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("assistants[1]"), "{error}");
        assert!(target.assistant_get(&id).await.unwrap().is_some(), "first record was not imported before failure");
        tokio::time::sleep(Duration::from_secs(11)).await;
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(!path.with_extension("tmp").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dangling_dev_state_symlink_is_not_replaced() {
        let dir = std::env::temp_dir().join(format!("lgdev-link-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        std::os::unix::fs::symlink(dir.join("missing.json"), &path).unwrap();
        let result = Persister::start(path.clone(), Arc::new(InMemoryMeta::default()), None, None).await;
        assert!(result.is_err());
        assert!(std::fs::symlink_metadata(&path).unwrap().file_type().is_symlink());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn malformed_store_record_is_reported_instead_of_skipped() {
        let state = json!({
            "assistants": [], "threads": [], "runs": [], "crons": [],
            "checkpoints": [], "store": [{"namespace": ["user"], "key": "k"}]
        });
        let error = import(&state, &InMemoryMeta::default(), None, Some(&Store::memory()))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("store[0]"), "{error}");
    }

    #[tokio::test]
    async fn each_record_category_reports_malformed_input() {
        for category in ["assistants", "threads", "runs", "crons", "checkpoints", "store"] {
            let mut state = json!({
                "assistants": [], "threads": [], "runs": [], "crons": [],
                "checkpoints": [], "store": []
            });
            state[category] = json!([{"bad": "record"}]);
            let saver = Saver::memory();
            let store = Store::memory();
            let error = import(&state, &InMemoryMeta::default(), Some(&saver), Some(&store))
                .await
                .unwrap_err();
            assert!(error.to_string().contains(&format!("{category}[0]")), "{category}: {error}");
        }
    }

    #[tokio::test]
    async fn import_rejects_nonempty_memory_target() {
        let target = InMemoryMeta::default();
        let id = uuid::Uuid::new_v4().to_string();
        let existing = crate::state::new_assistant(id.clone(), "graph".into(), json!({}), json!({}), serde_json::Map::new(), "existing".into(), None);
        target.assistant_create(existing.clone(), vec![existing.current_version()]).await.unwrap();
        let state = json!({"assistants": [], "threads": [], "runs": [], "crons": [], "checkpoints": [], "store": []});
        let error = import(&state, &target, None, None).await.unwrap_err();
        assert!(error.to_string().contains("target is not empty"), "{error}");
        assert_eq!(target.assistant_get(&id).await.unwrap().unwrap().name, "existing");
    }

    #[tokio::test]
    async fn terminal_orphan_run_makes_memory_target_nonempty() {
        let target = InMemoryMeta::default();
        let id = uuid::Uuid::new_v4().to_string();
        let run = Run {
            run_id: id.clone(), thread_id: "deleted-thread".into(), assistant_id: "deleted-assistant".into(),
            metadata: Map::new(), status: RunStatus::Success, kwargs: json!({}),
            multitask_strategy: "reject".into(), created_at: "2026-12-28T00:00:00Z".into(),
            updated_at: "2026-12-28T00:00:00Z".into(), cancel_reason: None, cancel_action: None,
            attempt: 1, drains: 0, resume: false,
        };
        target.run_put(run).await.unwrap();
        assert!(target.assistant_list().await.unwrap().is_empty());
        assert!(target.thread_ids().await.unwrap().is_empty());
        assert!(target.run_list_active().await.unwrap().is_empty());
        let state = json!({"assistants": [], "threads": [], "runs": [], "crons": [], "checkpoints": [], "store": []});
        let error = import(&state, &target, None, None).await.unwrap_err();
        assert!(error.to_string().contains("target is not empty"), "{error}");
        assert!(target.run_get(&id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn store_backend_refusal_reaches_import_caller() {
        let state = json!({
            "assistants": [], "threads": [], "runs": [], "crons": [],
            "checkpoints": [], "store": [{"namespace": ["bad.label"], "key": "k", "value": {"x": 1}}]
        });
        let error = import(&state, &InMemoryMeta::default(), None, Some(&Store::memory()))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("store[0]"), "{error}");
        assert!(error.to_string().contains("periods"), "{error}");
    }
}
