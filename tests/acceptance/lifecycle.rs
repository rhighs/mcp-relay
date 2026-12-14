use std::time::{Duration, Instant};

use rmcp::model::CallToolRequestParams;

use crate::support::Relay;

#[tokio::test]
async fn bounds_concurrency_times_out_without_replaying_and_recovers() {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;

    let client = relay.client().await;
    client.list_all_tools().await.unwrap();

    let peer = client.peer().clone();
    let first = tokio::spawn(async move {
        peer.call_tool(CallToolRequestParams::new("stdio__slow"))
            .await
    });
    let peer = client.peer().clone();
    let second = tokio::spawn(async move {
        peer.call_tool(CallToolRequestParams::new("stdio__slow"))
            .await
    });
    tokio::time::sleep(Duration::from_millis(150)).await;

    let started = Instant::now();
    assert!(
        client
            .call_tool(CallToolRequestParams::new("stdio__echo"))
            .await
            .is_err(),
        "overload must be rejected rather than queued"
    );
    assert!(started.elapsed() < Duration::from_secs(1));

    assert!(first.await.unwrap().is_err());
    assert!(second.await.unwrap().is_err());

    assert!(
        client
            .call_tool(CallToolRequestParams::new("stdio__echo"))
            .await
            .is_ok(),
        "timeouts must release permits"
    );

    client.cancel().await.unwrap();
}

#[tokio::test]
async fn cancelled_clients_release_capacity_before_the_request_timeout() {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;

    let client = relay.client().await;
    client.list_all_tools().await.unwrap();

    let mut pending = Vec::new();
    for _ in 0..2 {
        let peer = client.peer().clone();
        pending.push(tokio::spawn(async move {
            peer.call_tool(CallToolRequestParams::new("stdio__slow"))
                .await
        }));
    }
    tokio::time::sleep(Duration::from_millis(150)).await;

    for task in pending {
        task.abort();
        let _ = task.await;
    }

    let started = Instant::now();
    loop {
        if client
            .call_tool(CallToolRequestParams::new("stdio__echo"))
            .await
            .is_ok()
        {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "cancellation must not wait for the two-second deadline"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    client.cancel().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_drains_in_flight_requests_before_exiting() {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;

    let client = relay.client().await;
    client.list_all_tools().await.unwrap();

    let peer = client.peer().clone();
    let pending = tokio::spawn(async move {
        peer.call_tool(crate::support::tool_call(
            "stdio__echo",
            serde_json::json!({"delay_ms": 700}),
        ))
        .await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;

    let started = Instant::now();
    let mut child = relay.terminate();

    let response = pending
        .await
        .unwrap()
        .expect("in-flight call must complete");
    assert!(
        serde_json::to_string(&response)
            .unwrap()
            .contains("delay_ms")
    );

    let status = tokio::task::spawn_blocking(move || child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success(), "graceful shutdown must exit cleanly");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "drain must not wait for the forced shutdown deadline"
    );
}
