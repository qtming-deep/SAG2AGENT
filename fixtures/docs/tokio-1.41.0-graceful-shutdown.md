# Graceful Shutdown in Tokio (1.41 documentation snapshot)

> Test fixture for SAG2Agent-MCP. Excerpt adapted from the Tokio tutorial topic
> "Graceful Shutdown" and `tokio-util` API documentation (Tokio 1.41, tokio-util 0.7).
> Used only for local parsing, indexing, and retrieval verification.

Tokio does not stop spawned tasks automatically when `main` returns. A graceful
shutdown coordinates a shutdown signal, asks background tasks to stop, and waits
for in-flight work to finish before the runtime is dropped.

## Listening for Ctrl+C

`tokio::signal::ctrl_c()` completes when the process receives Ctrl+C. It is an
async function returning `std::io::Result<()>` and requires the `signal` feature
of Tokio.

```rust
use tokio::signal;

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let shutdown = async {
        signal::ctrl_c().await.expect("failed to install Ctrl+C handler");
    };

    tokio::select! {
        _ = shutdown => println!("shutdown signal received"),
    }
    Ok(())
}
```

## CancellationToken and TaskTracker

`tokio_util::sync::CancellationToken` is a cheaply cloneable shutdown signal.
Calling `CancellationToken::cancel()` wakes every task awaiting `cancelled()` or
`cancelled_owned()`. Child tokens created with `child_token()` are cancelled when
their parent is cancelled.

`tokio_util::task::TaskTracker` tracks spawned tasks. Call `TaskTracker::close()`
after the shutdown signal, then `TaskTracker::wait().await` to wait until every
tracked task has finished.

```rust
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

let token = CancellationToken::new();
let tracker = TaskTracker::new();

let child = token.child_token();
tracker.spawn(async move {
    tokio::select! {
        () = child.cancelled() => {}
        () = do_work() => {}
    }
});

// On shutdown:
token.cancel();
tracker.close();
tracker.wait().await;
```

`CancellationToken::cancelled()` is cancel-safe: it can be used repeatedly in a
`tokio::select!` loop without losing a cancellation notification. In this
documentation snapshot, shutdown helpers are expected to prefer `TaskTracker`
over manually polling a `JoinSet` when tasks are spawned from multiple places.

## Draining with JoinSet

`tokio::task::JoinSet` owns a set of tasks and lets the caller observe their
completion. `JoinSet::join_next()` returns `None` once the set is empty, which
makes it convenient for draining tasks during shutdown.

```rust
let mut tasks = tokio::task::JoinSet::new();
tasks.spawn(async { /* connection handler */ });

while let Some(result) = tasks.join_next().await {
    if let Err(error) = result {
        eprintln!("task failed: {error}");
    }
}
```

## Common Mistakes

- Returning from `main` while tasks are still running drops the runtime and
  aborts them; always await task completion during shutdown.
- Calling `abort_all()` immediately cancels in-flight work instead of draining
  it; use it only as a last resort after a timeout.
- Forgetting to call `TaskTracker::close()` makes `TaskTracker::wait()` wait
  forever for tasks that have not been spawned yet.
