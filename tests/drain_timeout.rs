//! Behavioral coverage for the native Axum server's graceful-drain policy.

use std::sync::Arc;
use std::time::Duration;

use alloy_net::Context;
use alloy_net::native::Server;
use alloy_net::net::{Next, Stack};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Notify, oneshot};

async fn bound_port(server: &Server<()>) -> u16 {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let port = server.port();
            if port != 0 {
                break port;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("server should bind")
}

async fn request(port: u16) -> Vec<u8> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect to test server");
    stream
        .write_all(b"GET /wait HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("write request");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("read response");
    response
}

#[tokio::test]
async fn native_server_drains_active_request_before_deadline() {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let stack = Stack::<()>::new();
    let handler_entered = entered.clone();
    let handler_release = release.clone();
    stack.get("/wait", move |c: Context<()>, _next: Next<()>| {
        let entered = handler_entered.clone();
        let release = handler_release.clone();
        async move {
            entered.notify_one();
            release.notified().await;
            Ok(c.text("drained", 200))
        }
    });

    let server = Arc::new(
        Server::new(stack, (), "127.0.0.1", 0)
            .drain_timeout(Duration::from_millis(500)),
    );
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let running_server = server.clone();
    let mut server_task = tokio::spawn(async move {
        running_server
            .start_with_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await
    });
    let port = bound_port(&server).await;
    let request_task = tokio::spawn(request(port));
    entered.notified().await;

    let _ = shutdown_tx.send(());
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut server_task)
            .await
            .is_err(),
        "server must keep draining while the active handler is unfinished",
    );

    release.notify_one();
    let response = tokio::time::timeout(Duration::from_secs(1), request_task)
        .await
        .expect("request should finish inside the drain window")
        .expect("request task should not panic");
    let response = String::from_utf8_lossy(&response);
    assert!(response.contains("200 OK"), "unexpected response: {response}");
    assert!(response.contains("drained"), "unexpected response: {response}");
    tokio::time::timeout(Duration::from_secs(1), server_task)
        .await
        .expect("server should finish after the request drains")
        .expect("server task should not panic")
        .expect("server should stop cleanly");
}

#[tokio::test]
async fn native_server_enforces_drain_deadline_for_stuck_request() {
    let entered = Arc::new(Notify::new());
    let stack = Stack::<()>::new();
    let handler_entered = entered.clone();
    stack.get("/wait", move |c: Context<()>, _next: Next<()>| {
        let entered = handler_entered.clone();
        async move {
            entered.notify_one();
            std::future::pending::<()>().await;
            #[allow(unreachable_code)]
            Ok(c.text("unreachable", 200))
        }
    });

    let server = Arc::new(
        Server::new(stack, (), "127.0.0.1", 0)
            .drain_timeout(Duration::from_millis(40)),
    );
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let running_server = server.clone();
    let server_task = tokio::spawn(async move {
        running_server
            .start_with_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await
    });
    let port = bound_port(&server).await;
    let request_task = tokio::spawn(request(port));
    entered.notified().await;
    let _ = shutdown_tx.send(());

    tokio::time::timeout(Duration::from_millis(500), server_task)
        .await
        .expect("server should stop at the configured drain deadline")
        .expect("server task should not panic")
        .expect("server should stop cleanly");
    tokio::time::timeout(Duration::from_secs(1), request_task)
        .await
        .expect("stuck request connection should be closed at the deadline")
        .expect("request task should not panic")
        .expect("client read should complete");
}

#[tokio::test]
async fn native_server_zero_drain_timeout_skips_grace_period() {
    let entered = Arc::new(Notify::new());
    let stack = Stack::<()>::new();
    let handler_entered = entered.clone();
    stack.get("/wait", move |c: Context<()>, _next: Next<()>| {
        let entered = handler_entered.clone();
        async move {
            entered.notify_one();
            std::future::pending::<()>().await;
            #[allow(unreachable_code)]
            Ok(c.text("unreachable", 200))
        }
    });

    let server = Arc::new(Server::new(stack, (), "127.0.0.1", 0).drain_timeout(Duration::ZERO));
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let running_server = server.clone();
    let server_task = tokio::spawn(async move {
        running_server
            .start_with_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await
    });
    let port = bound_port(&server).await;
    let request_task = tokio::spawn(request(port));
    entered.notified().await;
    let _ = shutdown_tx.send(());

    tokio::time::timeout(Duration::from_millis(250), server_task)
        .await
        .expect("zero drain timeout should stop without a grace period")
        .expect("server task should not panic")
        .expect("server should stop cleanly");
    tokio::time::timeout(Duration::from_secs(1), request_task)
        .await
        .expect("zero drain timeout should close the stuck request")
        .expect("request task should not panic")
        .expect("client read should complete");
}
