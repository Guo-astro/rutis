//! Small host-facing additions: boxed plugins, `Ctx::view`, `ServiceChanged`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rutis::host::diagnostics::{ServiceChange, ServiceChanged};
use rutis::host::{
    BoxFuture, CtxHost, DynPlugin, Effect, ErrorKind, FiberState, FiberStatusChanged, PluginId,
    TypeKey,
};
use rutis::internal::CtxInternal;
use rutis::{Ctx, Error};
use rutis_test_support::until;

struct Named(&'static str);

impl DynPlugin for Named {
    fn name(&self) -> &str {
        self.0
    }

    fn apply<'a>(&'a self, _ctx: &'a Ctx) -> BoxFuture<'a, Result<Effect, Error>> {
        Box::pin(async { Ok(Effect::Done) })
    }
}

struct Provides(u32);

impl DynPlugin for Provides {
    fn name(&self) -> &str {
        "provides"
    }

    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, Result<Effect, Error>> {
        Box::pin(async move {
            ctx.provide(self.0)?;
            Ok(Effect::Done)
        })
    }
}

/// Mounts a child plugin from inside apply.
struct Parent;

impl DynPlugin for Parent {
    fn name(&self) -> &str {
        "parent"
    }

    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, Result<Effect, Error>> {
        Box::pin(async move {
            ctx.plugin(Named("child"));
            Ok(Effect::Done)
        })
    }
}

#[tokio::test]
async fn boxed_plugins_mount() {
    let root = Ctx::root().unwrap();
    let chosen: Vec<Box<dyn DynPlugin>> = vec![Box::new(Named("a")), Box::new(Provides(7))];
    let mut views = Vec::new();
    for plugin in chosen {
        views.push(root.plugin(plugin));
    }
    for view in &views {
        view.await.unwrap();
    }
    assert_eq!(views[0].name(), "a");
    assert_eq!(*root.get::<u32>().unwrap(), 7);
}

/// guarantee: core/D10
#[tokio::test]
async fn view_finds_a_fiber_by_id() {
    let root = Ctx::root().unwrap();
    let parent = root.plugin(Parent);
    (&parent).await.unwrap();
    let child = root
        .diagnostics()
        .plugins
        .into_iter()
        .find(|p| p.name == "child")
        .unwrap()
        .id;
    let view = root.view(child).unwrap();
    assert_eq!(view.name(), "child");
    assert_eq!(root.view(parent.id).unwrap().id, parent.id);
    assert!(root.view(PluginId(u64::MAX)).is_none());

    parent.dispose().await.unwrap();
    drop(view);
    assert!(root.view(child).is_none());
}

#[derive(Clone, Default)]
struct Changes(Arc<Mutex<Vec<(TypeKey, PluginId, ServiceChange)>>>);

impl Changes {
    fn record(&self, e: &ServiceChanged) {
        self.0
            .lock()
            .unwrap()
            .push((e.key.clone(), e.provider, e.change));
    }
}

#[tokio::test]
async fn service_changes_are_announced() {
    let root = Ctx::root().unwrap();
    let changes = Changes::default();
    let listener = changes.clone();
    root.on::<ServiceChanged>(move |e, _| {
        listener.record(&e);
        std::future::ready(Ok(None))
    })
    .unwrap();

    let provider = root.plugin(Provides(1));
    (&provider).await.unwrap();
    until(|| !changes.0.lock().unwrap().is_empty(), "a service change").await;
    provider.dispose().await.unwrap();
    until(
        || changes.0.lock().unwrap().len() >= 2,
        "a second service change",
    )
    .await;

    let seen = changes.0.lock().unwrap().clone();
    assert_eq!(
        seen,
        vec![
            (TypeKey::of::<u32>(), provider.id, ServiceChange::Provided),
            (TypeKey::of::<u32>(), provider.id, ServiceChange::Removed),
        ]
    );
}

/// Disposes itself during apply when told to.
struct Quitter;

impl DynPlugin for Quitter {
    fn name(&self) -> &str {
        "quitter"
    }

    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, Result<Effect, Error>> {
        Box::pin(async move {
            ctx.dispose_self()?;
            Ok(Effect::Done)
        })
    }
}

#[tokio::test]
async fn a_plugin_can_dispose_itself() {
    let root = Ctx::root().unwrap();
    let sibling = root.plugin(Named("sibling"));
    let quitter = root.plugin(Quitter);
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut watch = quitter.watch();
        while watch.borrow().state != rutis::host::FiberState::Disposed {
            watch.changed().await.unwrap();
        }
    })
    .await
    .expect("disposed");
    (&sibling).await.unwrap();
    assert_eq!(sibling.state().state, rutis::host::FiberState::Active);
    assert!(root.dispose_self().is_err(), "the root shuts down instead");
}

/// Keeps the context of every generation it applies in.
struct Keeper(Arc<Mutex<Vec<Ctx>>>);

impl DynPlugin for Keeper {
    fn name(&self) -> &str {
        "keeper"
    }

    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, Result<Effect, Error>> {
        self.0.lock().unwrap().push(ctx.clone());
        Box::pin(async { Ok(Effect::Done) })
    }
}

async fn settled(view: &rutis::host::FiberView, state: rutis::host::FiberState) {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut watch = view.watch();
        while watch.borrow().state != state {
            watch.changed().await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never reached {state:?}: {:?}", view.state()));
}

/// guarantee: core/D9
#[tokio::test]
async fn a_stale_context_cannot_dispose_the_next_generation() {
    let root = Ctx::root().unwrap();
    let kept = Arc::new(Mutex::new(Vec::new()));
    let view = root.plugin(Keeper(kept.clone()));
    (&view).await.unwrap();
    let first = kept.lock().unwrap()[0].clone();
    view.restart().await.unwrap();
    assert!(matches!(
        first.dispose_self().map_err(Error::into_kind),
        Err(ErrorKind::InactiveEffect)
    ));
    assert_eq!(view.state().state, rutis::host::FiberState::Active);

    // The current generation still can.
    let second = kept.lock().unwrap()[1].clone();
    second.dispose_self().unwrap();
    settled(&view, rutis::host::FiberState::Disposed).await;
}

#[tokio::test]
async fn dispose_self_during_a_restart_is_refused() {
    let root = Ctx::root().unwrap();
    let kept = Arc::new(Mutex::new(Vec::new()));
    let view = root.plugin(Keeper(kept.clone()));
    (&view).await.unwrap();
    let first = kept.lock().unwrap()[0].clone();
    let generation = view.state().generation;
    // The restart has cancelled the generation and is queued, not done.
    let restart = tokio::spawn(view.restart());
    tokio::task::yield_now().await;
    assert!(matches!(
        first.dispose_self().map_err(Error::into_kind),
        Err(ErrorKind::InactiveEffect)
    ));
    restart.await.unwrap().unwrap();
    assert_eq!(view.state().state, rutis::host::FiberState::Active);
    assert!(view.state().generation > generation);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dispose_self_racing_a_restart_is_all_or_nothing() {
    for _ in 0..200 {
        let root = Ctx::root().unwrap();
        let kept = Arc::new(Mutex::new(Vec::new()));
        let view = root.plugin(Keeper(kept.clone()));
        (&view).await.unwrap();
        let first = kept.lock().unwrap()[0].clone();
        let restart = tokio::spawn(view.restart());
        let disposed = tokio::task::spawn_blocking(move || first.dispose_self())
            .await
            .unwrap();
        let _ = restart.await.unwrap();
        // Accepted: the fiber ends disposed. Refused: the restart's
        // generation runs on.
        let expected = match disposed.map_err(Error::into_kind) {
            Ok(()) => rutis::host::FiberState::Disposed,
            Err(ErrorKind::InactiveEffect) => rutis::host::FiberState::Active,
            Err(other) => panic!("{other:?}"),
        };
        settled(&view, expected).await;
        root.shutdown().await.unwrap();
    }
}

/// Records each build's config.
struct Recording(Arc<Mutex<Vec<u32>>>);

impl rutis::host::PluginFactory<u32> for Recording {
    fn validate_config(&self, config: &u32) -> Result<(), Error> {
        if *config == 0 {
            return Err(rutis::Error::from(ErrorKind::Validation {
                issues: vec!["zero".into()],
            }));
        }
        Ok(())
    }

    fn build(&self, config: &u32) -> Result<Box<dyn DynPlugin>, Error> {
        self.0.lock().unwrap().push(*config);
        Ok(Box::new(Named("recorded")))
    }
}

/// guarantee: core/D12
#[tokio::test]
async fn set_config_stores_without_restarting() {
    let root = Ctx::root().unwrap();
    let builds = Arc::new(Mutex::new(Vec::new()));
    let view = root.plugin_with(Recording(builds.clone()), 1u32);
    (&view).await.unwrap();
    let generation = view.state().generation;

    view.set_config(2u32).unwrap();
    assert_eq!(*view.current_config::<u32>().unwrap(), 2);
    assert_eq!(view.state().generation, generation, "no restart");
    assert!(view.set_config(0u32).is_err(), "validated");
    assert!(view.set_config("wrong type").is_err());
    assert_eq!(*view.current_config::<u32>().unwrap(), 2);

    // The next load builds from it.
    view.restart().await.unwrap();
    assert_eq!(*builds.lock().unwrap(), [1, 2]);
    assert_ne!(view.instance(), root.instance());
}

/// Provides a service, registers a cleanup, and exposes its context so the
/// test can fail it after it is active.
struct ActiveFailer {
    kept: Arc<Mutex<Vec<Ctx>>>,
    cleaned: Arc<std::sync::atomic::AtomicUsize>,
    injects: Vec<TypeKey>,
}

impl DynPlugin for ActiveFailer {
    fn name(&self) -> &str {
        "active-failer"
    }

    fn injects(&self) -> Vec<TypeKey> {
        self.injects.clone()
    }

    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, Result<Effect, Error>> {
        let kept = self.kept.clone();
        let cleaned = self.cleaned.clone();
        Box::pin(async move {
            ctx.provide(42u32)?;
            let cleaned_effect = cleaned.clone();
            ctx.effect(move || async move {
                cleaned_effect.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })?;
            kept.lock().unwrap().push(ctx.clone());
            Ok(Effect::Done)
        })
    }
}

/// Fails itself from inside apply, after registering a service, an effect,
/// and returning a disposer.
struct ApplyFailer {
    cleaned: Arc<std::sync::atomic::AtomicUsize>,
}

impl DynPlugin for ApplyFailer {
    fn name(&self) -> &str {
        "apply-failer"
    }

    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, Result<Effect, Error>> {
        let cleaned = self.cleaned.clone();
        Box::pin(async move {
            ctx.provide(99u32)?;
            let cleaned_effect = cleaned.clone();
            ctx.effect(move || async move {
                cleaned_effect.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })?;
            ctx.fail_self(Error::msg("failed during apply"))?;
            let cleaned_apply = cleaned.clone();
            Ok(Effect::Disposer(Box::new(move || {
                cleaned_apply.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })))
        })
    }
}

#[tokio::test]
async fn a_plugin_can_fail_itself_while_active() {
    let reported: Arc<Mutex<Vec<Arc<ErrorKind>>>> = Arc::default();
    let sink_log = reported.clone();
    let root = Ctx::root_with_sink(
        tokio::runtime::Handle::current(),
        Arc::new(move |error| sink_log.lock().unwrap().push(error)),
    );
    let kept = Arc::new(Mutex::new(Vec::new()));
    let cleaned = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let transitions: Arc<Mutex<Vec<(u64, FiberState, FiberState)>>> = Arc::default();
    let view = root.plugin(ActiveFailer {
        kept: kept.clone(),
        cleaned: cleaned.clone(),
        injects: Vec::new(),
    });
    let id = view.id;
    let log = transitions.clone();
    root.on::<FiberStatusChanged>(move |ev, _| {
        if ev.plugin_id == id {
            log.lock().unwrap().push((ev.generation, ev.from, ev.to));
        }
        async { Ok(None) }
    })
    .unwrap();
    (&view).await.unwrap();
    assert_eq!(root.get::<u32>().as_deref(), Some(&42));
    let generation = view.state().generation;
    let ctx = kept.lock().unwrap()[0].clone();

    ctx.fail_self(Error::msg("runtime boom")).unwrap();
    // A second call on the same generation is refused; root cannot fail itself.
    assert!(matches!(
        ctx.fail_self(Error::msg("second"))
            .map_err(Error::into_kind),
        Err(ErrorKind::InactiveEffect)
    ));
    assert!(root.fail_self(Error::msg("root")).is_err());

    settled(&view, FiberState::Failed).await;
    let snapshot = view.state();
    assert_eq!(snapshot.generation, generation, "no synthetic restart");
    assert!(
        snapshot
            .error
            .as_ref()
            .is_some_and(|e| e.to_string().contains("runtime boom")),
        "{:?}",
        snapshot.error
    );
    assert!(root.get::<u32>().is_none(), "service withdrawn on fail");
    assert_eq!(
        cleaned.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "cleanup ran once"
    );
    until(
        || {
            transitions
                .lock()
                .unwrap()
                .iter()
                .any(|(_, _, to)| *to == FiberState::Failed)
        },
        "failed status event",
    )
    .await;
    let tail: Vec<_> = transitions
        .lock()
        .unwrap()
        .iter()
        .copied()
        .filter(|(_, from, to)| {
            (*from == FiberState::Active && *to == FiberState::Unloading)
                || (*from == FiberState::Unloading && *to == FiberState::Failed)
                || *to == FiberState::Pending
        })
        .collect();
    assert_eq!(
        tail,
        vec![
            (generation, FiberState::Active, FiberState::Unloading),
            (generation, FiberState::Unloading, FiberState::Failed),
        ]
    );
    assert!(
        reported.lock().unwrap().iter().any(|error| matches!(
            &**error,
            ErrorKind::StartFailed { plugin, error }
                if plugin == "active-failer" && error.to_string().contains("runtime boom")
        )),
        "{:?}",
        reported.lock().unwrap()
    );

    // Disposing the failed fiber still transitions cleanly to Disposed.
    view.dispose().await.unwrap();
    assert_eq!(view.state().state, FiberState::Disposed);
    root.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_plugin_can_fail_itself_during_apply() {
    let root = Ctx::root().unwrap();
    let cleaned = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let view = root.plugin(ApplyFailer {
        cleaned: cleaned.clone(),
    });
    let err = (&view).await.expect_err("self-failed during apply");
    assert!(err.to_string().contains("failed during apply"), "{err}");
    assert_eq!(view.state().state, FiberState::Failed);
    assert!(root.get::<u32>().is_none(), "service rolled back");
    assert_eq!(
        cleaned.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "both ctx.effect and apply's returned Effect::Disposer ran"
    );
    root.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_stale_context_cannot_fail_the_next_generation() {
    let root = Ctx::root().unwrap();
    let kept = Arc::new(Mutex::new(Vec::new()));
    let view = root.plugin(Keeper(kept.clone()));
    (&view).await.unwrap();
    let first = kept.lock().unwrap()[0].clone();
    view.restart().await.unwrap();
    assert!(matches!(
        first
            .fail_self(Error::msg("stale"))
            .map_err(Error::into_kind),
        Err(ErrorKind::InactiveEffect)
    ));
    assert_eq!(view.state().state, FiberState::Active);

    let second = kept.lock().unwrap()[1].clone();
    second.fail_self(Error::msg("current")).unwrap();
    settled(&view, FiberState::Failed).await;
    root.shutdown().await.unwrap();
}

struct DepProvider;

impl DynPlugin for DepProvider {
    fn name(&self) -> &str {
        "dep-provider"
    }

    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, Result<Effect, Error>> {
        Box::pin(async move {
            ctx.provide("dep")?;
            Ok(Effect::Done)
        })
    }
}

#[tokio::test]
async fn a_self_failed_plugin_stays_failed_until_a_dependency_changes() {
    let root = Ctx::root().unwrap();
    let provider = root.plugin(DepProvider);
    (&provider).await.unwrap();
    let kept = Arc::new(Mutex::new(Vec::new()));
    let cleaned = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let view = root.plugin(ActiveFailer {
        kept: kept.clone(),
        cleaned: cleaned.clone(),
        injects: vec![TypeKey::of::<&'static str>()],
    });
    (&view).await.unwrap();
    let first = kept.lock().unwrap()[0].clone();
    first.fail_self(Error::msg("transient")).unwrap();
    settled(&view, FiberState::Failed).await;

    // Replacing the provider (new generation) retries the failed plugin.
    provider.restart().await.unwrap();
    settled(&view, FiberState::Active).await;
    assert_eq!(root.get::<u32>().as_deref(), Some(&42));

    // Failing again, then disposing the provider leaves Failed sticky.
    let second = kept.lock().unwrap()[1].clone();
    second.fail_self(Error::msg("transient-2")).unwrap();
    settled(&view, FiberState::Failed).await;
    provider.dispose().await.unwrap();
    assert_eq!(view.state().state, FiberState::Failed);

    root.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fail_self_racing_a_restart_or_dispose_settles_cleanly() {
    for _ in 0..100 {
        let root = Ctx::root().unwrap();
        let kept = Arc::new(Mutex::new(Vec::new()));
        let view = root.plugin(Keeper(kept.clone()));
        (&view).await.unwrap();
        let first = kept.lock().unwrap()[0].clone();
        let restart = tokio::spawn(view.restart());
        let failed = tokio::task::spawn_blocking(move || first.fail_self(Error::msg("race")))
            .await
            .unwrap();
        let _ = restart.await.unwrap();
        assert!(
            matches!(
                failed.map_err(Error::into_kind),
                Ok(()) | Err(ErrorKind::InactiveEffect)
            ),
            "unexpected fail_self result"
        );
        // Restart queued after fail_self recovers the fiber to Active.
        settled(&view, FiberState::Active).await;
        root.shutdown().await.unwrap();
    }

    for _ in 0..100 {
        let root = Ctx::root().unwrap();
        let kept = Arc::new(Mutex::new(Vec::new()));
        let view = root.plugin(Keeper(kept.clone()));
        (&view).await.unwrap();
        let first = kept.lock().unwrap()[0].clone();
        let dispose = tokio::spawn(view.dispose());
        let failed = tokio::task::spawn_blocking(move || first.fail_self(Error::msg("race")))
            .await
            .unwrap();
        dispose.await.unwrap().unwrap();
        assert!(
            matches!(
                failed.map_err(Error::into_kind),
                Ok(()) | Err(ErrorKind::InactiveEffect)
            ),
            "unexpected fail_self result"
        );
        assert_eq!(view.state().state, FiberState::Disposed);
        root.shutdown().await.unwrap();
    }
}
