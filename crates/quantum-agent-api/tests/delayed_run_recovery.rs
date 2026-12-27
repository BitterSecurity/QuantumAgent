mod delayed_run_support;

use std::time::Duration;

use chrono::Utc;
use delayed_run_support::{graphs, json_call};
use quantum_agent_api::{AppState, ServerConfig};
use serde_json::json;

async fn recover_pending_run(due_in: chrono::Duration) {
    let config = ServerConfig::in_memory(graphs());
    let meta = config.meta.clone();
    let (old, routes) = AppState::build(config).await;
    let router = quantum_agent_api::api::router(old.clone(), routes);
    let thread = json_call(&router, "POST", "/threads", Some(json!({}))).await;
    let thread_id = thread["thread_id"].as_str().unwrap();
    let run = json_call(
        &router,
        "POST",
        &format!("/threads/{thread_id}/runs"),
        Some(json!({"assistant_id": "chain", "input": {"count": 0}, "after_seconds": 86_400})),
    )
    .await;
    let run_id = run["run_id"].as_str().unwrap();
    assert_eq!(run["status"], "pending");
    assert_eq!(
        run["kwargs"]["config"]["configurable"]["__after_seconds__"],
        86_400
    );

    let due = Utc::now() + due_in;
    meta.run_modify(run_id, &mut |stored| {
        stored.created_at = quantum_agent_api::crons::iso(due)
    })
    .await
    .unwrap()
    .unwrap();
    old.stop.send_replace(true);
    let handle = old.runs.handle(run_id).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !handle.released() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the old server released the pending run");
    assert_eq!(
        meta.run_get(run_id).await.unwrap().unwrap().status.as_str(),
        "pending"
    );

    let mut config = ServerConfig::in_memory(graphs());
    config.meta = meta;
    let (restarted, routes) = AppState::build(config).await;
    let router = quantum_agent_api::api::router(restarted.clone(), routes);
    quantum_agent_api::start_background(&restarted).await;

    if due_in > chrono::Duration::zero() {
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            json_call(
                &router,
                "GET",
                &format!("/threads/{thread_id}/runs/{run_id}"),
                None
            )
            .await["status"],
            "pending",
            "recovery must not execute before the stored due time"
        );
    }
    tokio::time::timeout(Duration::from_secs(2), async {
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
    .expect("recovered run missed its original due time");
    restarted.stop.send_replace(true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_run_keeps_its_due_time_after_restart() {
    recover_pending_run(chrono::Duration::milliseconds(700)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overdue_pending_run_starts_immediately_after_restart() {
    recover_pending_run(chrono::Duration::seconds(-2)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn newly_created_delayed_run_starts_at_its_due_time() {
    let (app, routes) = AppState::build(ServerConfig::in_memory(graphs())).await;
    let router = quantum_agent_api::api::router(app.clone(), routes);
    let thread = json_call(&router, "POST", "/threads", Some(json!({}))).await;
    let thread_id = thread["thread_id"].as_str().unwrap();
    let run = json_call(
        &router,
        "POST",
        &format!("/threads/{thread_id}/runs"),
        Some(json!({"assistant_id": "chain", "input": {"count": 0}, "after_seconds": 0.6})),
    )
    .await;
    let run_id = run["run_id"].as_str().unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        json_call(
            &router,
            "GET",
            &format!("/threads/{thread_id}/runs/{run_id}"),
            None
        )
        .await["status"],
        "pending"
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if json_call(
                &router,
                "GET",
                &format!("/threads/{thread_id}/runs/{run_id}"),
                None,
            )
            .await["status"]
                == "success"
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("new delayed run missed its due time");
    app.stop.send_replace(true);
}
