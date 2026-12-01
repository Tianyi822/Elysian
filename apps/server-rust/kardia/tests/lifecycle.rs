use kardia::{Installation, Plugin, Result};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

struct FailedPlugin;
impl Plugin for FailedPlugin {
    const NAME: &'static str = "partial";
    const REQUIRES: &'static [&'static str] = &[];
    type Dependencies = Arc<Mutex<Vec<u32>>>;
    type Service = ();
    async fn activate(scope: &mut Installation, order: Self::Dependencies) -> Result<()> {
        for index in 1..=3 {
            let order = order.clone();
            scope.defer(move || async move {
                order.lock().unwrap().push(index);
                if index == 2 {
                    Err("cleanup".into())
                } else {
                    Ok(())
                }
            });
        }
        Err("initialization".into())
    }
}
struct NeedsProvider;
impl Plugin for NeedsProvider {
    const NAME: &'static str = "consumer";
    const REQUIRES: &'static [&'static str] = &["provider"];
    type Dependencies = ();
    type Service = ();
    async fn activate(_: &mut Installation, _: ()) -> Result<()> {
        panic!("missing dependency")
    }
}

#[tokio::test]
async fn missing_dependency_and_failed_activation_roll_back_in_reverse() {
    let mut scope = Installation::default();
    assert!(
        scope
            .install::<NeedsProvider>(())
            .await
            .unwrap_err()
            .contains("provider")
    );
    let order = Arc::new(Mutex::new(Vec::new()));
    assert_eq!(
        scope
            .install::<FailedPlugin>(order.clone())
            .await
            .unwrap_err(),
        "initialization"
    );
    assert!(!scope.generation().active());
    assert_eq!(scope.close().await.unwrap_err(), "cleanup");
    assert_eq!(*order.lock().unwrap(), [3, 2, 1]);
}

#[tokio::test]
async fn close_waits_for_actual_exit_after_call_waiter_is_aborted() {
    let scope = Installation::default();
    let owner = scope.generation();
    let started = Arc::new(Notify::new());
    let cancelled = Arc::new(Notify::new());
    let unblock = Arc::new(Notify::new());
    let args = (started.clone(), cancelled.clone(), unblock.clone());
    let call = tokio::spawn(async move {
        owner
            .run(CancellationToken::new(), move |token| async move {
                args.0.notify_one();
                token.cancelled().await;
                args.1.notify_one();
                args.2.notified().await;
                Ok(())
            })
            .await
    });
    started.notified().await;
    call.abort();
    cancelled.notified().await;
    let close = tokio::spawn(scope.close());
    tokio::task::yield_now().await;
    assert!(!close.is_finished());
    unblock.notify_one();
    close.await.unwrap().unwrap();
}
