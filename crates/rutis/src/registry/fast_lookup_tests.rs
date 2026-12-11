//! Ctx-level tests for `PlainInjectSlot`, `require_plain_fast`, and
//! `get_plain_active` equivalence across provider restarts, `Removing`
//! transitions, and root vs isolate boundaries.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use crate::ctx::Ctx;
use crate::diagnostics::DependencyStatus;
use crate::error::{Error, ServiceReadFailure};
use crate::host::CtxHost;
use crate::key::{Key, TypeKey};
use crate::{BoxFuture, DynPlugin, Effect};

#[derive(Debug, PartialEq, Eq)]
struct Svc(u32);

#[derive(Debug, PartialEq, Eq)]
struct OtherSvc(u32);

struct GenProvider {
    next: Arc<AtomicU32>,
}

impl DynPlugin for GenProvider {
    fn name(&self) -> &str {
        "gen-provider"
    }

    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, Result<Effect, Error>> {
        Box::pin(async move {
            let gen = self.next.fetch_add(1, Ordering::SeqCst) + 1;
            ctx.provide(Svc(gen))?;
            Ok(Effect::Done)
        })
    }
}

struct CaptureConsumer {
    injects: Vec<TypeKey>,
    ctxs: Arc<Mutex<Vec<Ctx>>>,
}

impl DynPlugin for CaptureConsumer {
    fn name(&self) -> &str {
        "capture-consumer"
    }

    fn injects(&self) -> Vec<TypeKey> {
        self.injects.clone()
    }

    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, Result<Effect, Error>> {
        Box::pin(async move {
            let first = ctx.require::<Svc>().unwrap();
            let second = ctx.require::<Svc>().unwrap();
            assert_eq!(first.0, second.0);
            self.ctxs.lock().unwrap().push(ctx.clone());
            Ok(Effect::Done)
        })
    }
}

#[tokio::test]
async fn plain_inject_slot_never_hits_stale_binding_after_provider_restart() {
    let root = Ctx::root().unwrap();
    let provider_view = root.plugin(GenProvider {
        next: Arc::new(AtomicU32::new(0)),
    });
    (&provider_view).await.unwrap();

    let ctxs = Arc::new(Mutex::new(Vec::new()));
    let consumer_view = root.plugin(CaptureConsumer {
        injects: vec![TypeKey::of::<Svc>()],
        ctxs: ctxs.clone(),
    });
    (&consumer_view).await.unwrap();

    let gen1_ctx = ctxs.lock().unwrap()[0].clone();
    // Warm PlainInjectSlot while Active, then verify fast-path hit returns gen 1.
    assert_eq!(gen1_ctx.require::<Svc>().unwrap().0, 1);
    assert_eq!(gen1_ctx.require::<Svc>().unwrap().0, 1);

    let old_binding = root
        .shared()
        .registry
        .lookup(&TypeKey::of::<Svc>(), None)
        .expect("gen 1 binding exists");
    assert!(root
        .shared()
        .registry
        .require_plain_fast::<Svc>(old_binding.id)
        .is_some());

    // Restart provider: gen 1 binding is replaced by gen 2 with a new binding.id,
    // and consumer reloads into a fresh generation.
    provider_view.restart().await.unwrap();
    (&consumer_view).await.unwrap();

    assert_eq!(
        root.shared()
            .registry
            .require_plain_fast::<Svc>(old_binding.id)
            .map(|v| v.0),
        None,
        "old binding.id must never hit require_plain_fast after provider restart"
    );

    let gen2_ctx = {
        let captured = ctxs.lock().unwrap();
        assert!(
            captured.len() >= 2,
            "consumer must reload after provider restart"
        );
        captured.last().unwrap().clone()
    };

    // Slow path populates new recorded_binding, subsequent call takes fast path,
    // and both observe gen 2 rather than stale gen 1.
    assert_eq!(gen2_ctx.require::<Svc>().unwrap().0, 2);
    assert_eq!(gen2_ctx.require::<Svc>().unwrap().0, 2);

    root.shutdown().await.unwrap();
}

#[tokio::test]
async fn plain_inject_slot_removing_binding_falls_back_to_slow_path_reporting_removing() {
    let root = Ctx::root().unwrap();
    let _disp = root.provide(Svc(42)).unwrap();

    let ctxs = Arc::new(Mutex::new(Vec::new()));
    let consumer_view = root.plugin(CaptureConsumer {
        injects: vec![TypeKey::of::<Svc>()],
        ctxs: ctxs.clone(),
    });
    (&consumer_view).await.unwrap();
    let consumer_ctx = ctxs.lock().unwrap()[0].clone();

    // Warm PlainInjectSlot while consumer is Active.
    assert_eq!(consumer_ctx.require::<Svc>().unwrap().0, 42);
    assert_eq!(consumer_ctx.require::<Svc>().unwrap().0, 42);

    let key = TypeKey::of::<Svc>();
    let binding = root
        .shared()
        .registry
        .lookup(&key, None)
        .expect("binding exists");
    assert_eq!(
        root.shared()
            .registry
            .require_plain_fast::<Svc>(binding.id)
            .map(|v| v.0),
        Some(42)
    );

    // Simulate the removal window: binding is marked Removing while consumer is
    // still Active with recorded_binding == binding.id.
    root.shared()
        .registry
        .mark_removing_if(&key, None, &binding);
    assert!(
        root.shared()
            .registry
            .require_plain_fast::<Svc>(binding.id)
            .is_none(),
        "require_plain_fast must return None once binding is Removing"
    );

    let err = consumer_ctx.require::<Svc>().unwrap_err();
    assert_eq!(
        err.reason,
        ServiceReadFailure::Unavailable(DependencyStatus::Removing),
        "fallback slow path must report Removing"
    );

    root.shutdown().await.unwrap();
}

#[tokio::test]
async fn get_plain_active_matches_read_optional_across_root_and_isolate_boundaries() {
    let root = Ctx::root().unwrap();
    let plain_key = Key::<Svc>::of();

    // Empty root: get_plain_active returns Hit(None), matching read_optional (get_at).
    assert!(!root.has_isolate());
    assert!(root.get::<Svc>().is_none());
    assert!(root.get_at::<Svc>(&plain_key).is_none());

    // Provide on root: both fast path and read_optional see Svc(10).
    let _root_disp = root.provide(Svc(10)).unwrap();
    assert_eq!(root.get::<Svc>().map(|v| v.0), Some(10));
    assert_eq!(root.get_at::<Svc>(&plain_key).map(|v| v.0), Some(10));

    // Isolate for Svc: has_isolate is true, so get() bypasses get_plain_active
    // and never leaks root's Svc(10).
    let iso_svc = root.isolate(TypeKey::of::<Svc>(), "iso-a");
    assert!(iso_svc.has_isolate());
    assert_eq!(iso_svc.get::<Svc>().map(|v| v.0), None);
    assert_eq!(iso_svc.get_at::<Svc>(&plain_key).map(|v| v.0), None);

    // Provide inside iso_svc: root keeps Svc(10), isolate sees Svc(20).
    let _iso_disp = iso_svc.provide(Svc(20)).unwrap();
    assert_eq!(iso_svc.get::<Svc>().map(|v| v.0), Some(20));
    assert_eq!(iso_svc.get_at::<Svc>(&plain_key).map(|v| v.0), Some(20));
    assert_eq!(root.get::<Svc>().map(|v| v.0), Some(10));

    // Child plugin mounted under iso_svc inherits has_isolate and reads Svc(20)
    // on repeated require() and get() calls.
    let iso_ctxs = Arc::new(Mutex::new(Vec::new()));
    let iso_consumer = iso_svc.plugin(CaptureConsumer {
        injects: vec![TypeKey::of::<Svc>()],
        ctxs: iso_ctxs.clone(),
    });
    (&iso_consumer).await.unwrap();
    let child_ctx = iso_ctxs.lock().unwrap()[0].clone();
    assert!(child_ctx.has_isolate());
    assert_eq!(child_ctx.get::<Svc>().map(|v| v.0), Some(20));
    assert_eq!(child_ctx.require::<Svc>().unwrap().0, 20);
    assert_eq!(child_ctx.require::<Svc>().unwrap().0, 20);

    // Isolate for an unrelated type still resolves root's Svc(10) via read_optional,
    // and returns None for the isolated OtherSvc.
    let iso_other = root.isolate(TypeKey::of::<OtherSvc>(), "iso-b");
    assert!(iso_other.has_isolate());
    assert_eq!(iso_other.get::<Svc>().map(|v| v.0), Some(10));
    assert_eq!(iso_other.get_at::<Svc>(&plain_key).map(|v| v.0), Some(10));
    assert_eq!(iso_other.get::<OtherSvc>().map(|v| v.0), None);

    root.shutdown().await.unwrap();
}
