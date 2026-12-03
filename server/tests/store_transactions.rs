//! Exercises pooled SQLite connections after cancellation, rollback, and commit.
#[path = "support/fixtures.rs"]
mod fixtures;

use std::{
    future::Future,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use futures_util::task::{waker, ArcWake};
use sqlx::{Connection, SqliteConnection};
use tokio::sync::Notify;

struct BeginWake(Notify);

impl ArcWake for BeginWake {
    fn wake_by_ref(arc_self: &Arc<Self>) {
        arc_self.0.notify_one();
    }
}

/// Cancel after SQLx acknowledges BEGIN but before its custom-statement check
/// returns a Transaction. At this point no Transaction drop guard exists yet.
async fn cancel_immediate_begin(connection: &mut SqliteConnection) {
    for _ in 0..100 {
        let signal = Arc::new(BeginWake(Notify::new()));
        let waker = waker(signal.clone());
        let mut begin = Box::pin(connection.begin_with("BEGIN IMMEDIATE"));
        match begin.as_mut().poll(&mut Context::from_waker(&waker)) {
            Poll::Ready(result) => result.unwrap().rollback().await.unwrap(),
            Poll::Pending => {
                tokio::time::timeout(Duration::from_secs(2), signal.0.notified())
                    .await
                    .expect("SQLite worker did not wake the BEGIN future");
                // Acknowledge BEGIN, then stop if its validation suspends.
                if let Poll::Ready(result) = begin.as_mut().poll(&mut Context::from_waker(&waker)) {
                    result.unwrap().rollback().await.unwrap();
                }
            }
        }
        drop(begin);
        connection.ping().await.unwrap();
        if connection.is_in_transaction() {
            return;
        }
    }
    panic!("could not reach the cancellation window after BEGIN");
}

#[tokio::test]
async fn cancelled_custom_begin_without_cleanup_reproduces_the_depth_error() {
    let directory = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("test.db").display()
    );
    // Isolate the driver's cancellation behavior from Store's pool protection.
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let mut connection = pool.acquire().await.unwrap();
    cancel_immediate_begin(&mut connection).await;
    drop(connection);
    let error = match pool.begin_with("BEGIN IMMEDIATE").await {
        Ok(transaction) => {
            transaction.rollback().await.unwrap();
            panic!("the unprotected pool unexpectedly cleaned up the cancelled BEGIN");
        }
        Err(error) => error,
    };
    assert!(matches!(error, sqlx::Error::InvalidSavePointStatement));
    assert_eq!(
        error.to_string(),
        "attempted to call begin_with at non-zero transaction depth"
    );
    pool.close().await;
}

#[tokio::test]
async fn cancelled_immediate_begin_does_not_poison_later_call_recording() {
    let (_directory, store) = fixtures::temp_store().await;
    store.set_detailed_logging(true).await.unwrap();

    // Hold the other connections so the next call must reuse or replace the
    // connection affected by cancellation rather than happen to get a clean one.
    let mut held = Vec::new();
    for _ in 1..store.pool().options().get_max_connections() {
        held.push(store.pool().acquire().await.unwrap());
    }
    let mut connection = store.pool().acquire().await.unwrap();
    cancel_immediate_begin(&mut connection).await;
    sqlx::query(
        "INSERT INTO service_settings(setting_key, value_json, updated_at_ms)
         VALUES ('cancelled-transaction', 'true', 0)",
    )
    .execute(&mut *connection)
    .await
    .unwrap();
    drop(connection);

    // This is the same BEGIN IMMEDIATE path used to record a model test.
    store
        .record_llm_request(
            "missing-call",
            &serde_json::json!({}),
            &serde_json::json!({}),
            false,
        )
        .await
        .expect("a cancelled BEGIN must not leave a nested transaction in the pool");
    let cancelled_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM service_settings WHERE setting_key = 'cancelled-transaction'",
    )
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(cancelled_rows, 0, "unfinished writes must be rolled back");
    assert!(
        store.detailed_logging().await.unwrap(),
        "committed data must survive"
    );
}

#[tokio::test]
async fn dropping_a_transaction_rolls_back_and_keeps_the_connection_reusable() {
    let (_directory, store) = fixtures::temp_store().await;
    let mut held = Vec::new();
    for _ in 1..store.pool().options().get_max_connections() {
        held.push(store.pool().acquire().await.unwrap());
    }
    let mut connection = store.pool().acquire().await.unwrap();
    sqlx::query("CREATE TEMP TABLE connection_marker(value INTEGER)")
        .execute(&mut *connection)
        .await
        .unwrap();
    let mut transaction = connection.begin_with("BEGIN IMMEDIATE").await.unwrap();
    sqlx::query("INSERT INTO connection_marker VALUES (1)")
        .execute(&mut *transaction)
        .await
        .unwrap();
    drop(transaction);
    drop(connection);

    let mut connection = store.pool().acquire().await.unwrap();
    assert!(!connection.is_in_transaction());
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM connection_marker")
        .fetch_one(&mut *connection)
        .await
        .expect("a normal queued rollback must not discard the connection");
    assert_eq!(rows, 0);
    connection
        .begin_with("BEGIN IMMEDIATE")
        .await
        .unwrap()
        .commit()
        .await
        .unwrap();
}

#[tokio::test]
async fn committed_data_and_healthy_connections_are_preserved() {
    let (_directory, store) = fixtures::temp_store().await;
    let mut held = Vec::new();
    for _ in 1..store.pool().options().get_max_connections() {
        held.push(store.pool().acquire().await.unwrap());
    }
    let mut connection = store.pool().acquire().await.unwrap();
    sqlx::query("CREATE TEMP TABLE connection_marker(value INTEGER)")
        .execute(&mut *connection)
        .await
        .unwrap();
    let mut transaction = connection.begin_with("BEGIN IMMEDIATE").await.unwrap();
    sqlx::query("INSERT INTO connection_marker VALUES (42)")
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();
    drop(connection);

    let mut connection = store.pool().acquire().await.unwrap();
    assert!(!connection.is_in_transaction());
    let value: i64 = sqlx::query_scalar("SELECT value FROM connection_marker")
        .fetch_one(&mut *connection)
        .await
        .expect("healthy connections must remain pooled after commit");
    assert_eq!(value, 42);
}
