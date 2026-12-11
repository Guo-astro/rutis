//! A dispatch over a remote run the batch does not take: every entry of the
//! run is called once and counted once (`Entry::calls`, #1506).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use super::EventName;
use crate::events::{
    Event, EventOptions, ListenerInfo, ListenerKind, Payload, RemoteCall, RemoteEntry,
    RemoteListener, RemoteSyncCall, Value,
};
use crate::host::CtxHost;
use crate::internal::CtxInternal;
use crate::{Ctx, Disposer};

const NAME: &str = "t/batch";

#[derive(serde::Serialize, serde::Deserialize)]
struct Ev;
impl Event for Ev {
    const NAME: &'static str = NAME;
    type Value = u64;
}

/// A listener of another process that shares a batch key with its neighbour
/// and never takes a batch, as a far end without `events-batch` does.
struct Unbatched {
    id: &'static str,
    kind: ListenerKind,
    calls: Arc<AtomicU64>,
}

impl RemoteListener for Unbatched {
    fn kind(&self) -> ListenerKind {
        self.kind
    }

    fn call<'a>(
        &'a self,
        _call: RemoteCall<'a>,
    ) -> crate::BoxFuture<'a, Result<Option<Value>, crate::Error>> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok(None) })
    }

    fn call_sync(&self, _call: RemoteSyncCall<'_>) -> Result<Option<Value>, crate::Error> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(None)
    }

    fn id(&self) -> Option<&str> {
        Some(self.id)
    }

    fn batch_key(&self) -> Option<u64> {
        Some(1)
    }
}

/// Two contiguous remote entries of one origin, `kind` each: a batch is
/// offered to the first and not taken.
fn rig(kind: ListenerKind) -> (Ctx, Vec<Arc<AtomicU64>>, Vec<Disposer>) {
    let root = Ctx::root().unwrap();
    let mut calls = Vec::new();
    let mut disposers = Vec::new();
    for id in ["a", "b"] {
        let count = Arc::new(AtomicU64::new(0));
        calls.push(count.clone());
        let listener = Unbatched {
            id,
            kind,
            calls: count,
        };
        disposers.push(
            root.events()
                .on_remote(
                    &root,
                    RemoteEntry {
                        name: NAME.to_owned(),
                        prefix: false,
                        info: ListenerInfo {
                            name: NAME.to_owned(),
                            prefix: false,
                            plugin: "probe".to_owned(),
                            row: None,
                            runtime: None,
                            node: None,
                            scope: Vec::new(),
                            global: false,
                        },
                        options: EventOptions {
                            once: false,
                            prepend: false,
                            global: false,
                        },
                        origin: 1,
                    },
                    Arc::new(listener),
                )
                .unwrap(),
        );
    }
    (root, calls, disposers)
}

fn assert_each_once(calls: &[Arc<AtomicU64>]) {
    for count in calls {
        assert_eq!(
            count.load(Ordering::SeqCst),
            1,
            "each listener is called once"
        );
    }
}

#[tokio::test]
async fn a_serial_run_that_is_not_batched_calls_each_entry_once() {
    let (root, calls, _disposers) = rig(ListenerKind::Async);
    let out = root
        .events()
        .serial_erased(
            &root,
            EventName::from(NAME),
            Payload::new(Arc::new(Ev)),
            super::Opts::default(),
        )
        .await
        .unwrap();
    assert!(out.is_none());
    assert_each_once(&calls);
}

#[tokio::test]
async fn a_bail_run_that_is_not_batched_calls_each_entry_once() {
    let (root, calls, _disposers) = rig(ListenerKind::Sync);
    let payload = Payload::new(Arc::new(Ev));
    let out = root
        .events()
        .bail_erased(
            &root,
            EventName::from(NAME),
            payload.as_ref(),
            super::Opts::default(),
        )
        .unwrap();
    assert!(out.is_none());
    assert_each_once(&calls);
}
