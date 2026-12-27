#![cfg(feature = "postgres")]

mod delayed_run_support;

use std::time::Duration;

use delayed_run_support::{graphs, json_call};
use quantum_agent_api::{AppState, ServerConfig};
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_pending_run_keeps_absolute_due_time_across_server_rebuild() {
    let Ok(admin) = std::env::var("LG_PG_URI") else {
        return eprintln!("LG_PG_URI not set: skipped");
    };
    unsafe { std::env::set_var("QUANTUM_AGENT_CLUSTER", "false") };
    let name = format!("qa_delayed_{}", uuid::Uuid::new_v4().simple());
    let (client, connection) = tokio_postgres::connect(&admin, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    client
        .batch_execute(&format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    let uri = format!("{}/{name}", admin.rsplit_once('/').unwrap().0);

    let (old, routes) =
        AppState::build(ServerConfig::postgres(graphs(), &uri, 8).await.unwrap()).await;
    let router = quantum_agent_api::api::router(old.clone(), routes);
    let thread = json_call(&router, "POST", "/threads", Some(json!({}))).await;
    let thread_id = thread["thread_id"].as_str().unwrap().to_string();
    let run = json_call(
        &router,
        "POST",
        &format!("/threads/{thread_id}/runs"),
        Some(json!({"assistant_id": "chain", "input": {"count": 0}, "after_seconds": 86_400})),
    )
    .await;
    let run_id = run["run_id"].as_str().unwrap().to_string();
    let due = chrono::Utc::now() + chrono::Duration::seconds(3);
    old.meta
        .run_modify(&run_id, &mut |stored| {
            stored.created_at = quantum_agent_api::crons::iso(due)
        })
        .await
        .unwrap()
        .unwrap();
    old.stop.send_replace(true);
    let handle = old.runs.handle(&run_id).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !handle.released() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the old server released the pending run");
    drop(handle);
    drop(router);
    drop(old);

    let (restarted, routes) =
        AppState::build(ServerConfig::postgres(graphs(), &uri, 8).await.unwrap()).await;
    let router = quantum_agent_api::api::router(restarted.clone(), routes);
    quantum_agent_api::start_background(&restarted).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        json_call(
            &router,
            "GET",
            &format!("/threads/{thread_id}/runs/{run_id}"),
            None
        )
        .await["status"],
        "pending",
        "the new server must not execute before the persisted due time"
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = json_call(
                &router,
                "GET",
                &format!("/threads/{thread_id}/runs/{run_id}"),
                None,
            )
            .await["status"]
                .clone();
            if status == "success" {
                break;
            }
            assert!(
                status == "pending" || status == "running",
                "unexpected recovered run status: {status}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Postgres-recovered run missed its original due time");
    restarted.stop.send_replace(true);
}
