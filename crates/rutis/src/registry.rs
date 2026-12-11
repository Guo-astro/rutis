use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crate::diagnostics::{BindingDiagnostics, DependencyStatus};
use crate::error::{Error, ErrorKind};
use crate::fiber::{FiberInner, FiberState, Intent, Owner, PluginId};
use crate::hash::FxHashMap;
use crate::key::{ScopeId, TypeKey};

/// Type-erased service value stored behind a single `Arc<dyn Any + Send + Sync>`
/// carrying the inner `Arc<T>` so `T` may be unsized (trait-object registrations).
#[derive(Clone)]
pub(crate) struct StoredValue(Arc<dyn Any + Send + Sync>);

impl StoredValue {
    #[inline]
    pub(crate) fn new<T: ?Sized + Send + Sync + 'static>(value: Arc<T>) -> Self {
        Self(Arc::new(value) as Arc<dyn Any + Send + Sync>)
    }

    #[inline]
    pub(crate) fn downcast<T: ?Sized + Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        (*self.0).downcast_ref::<Arc<T>>().cloned()
    }
}

/// A service binding. The registry stores `Arc<Binding>`, so every observer
/// (lookup, dependency resolution, removal) shares the same instance and sees
/// `removing` as soon as it is set.
pub(crate) struct Binding {
    /// Monotonic identifier assigned on `insert_binding` (non-zero in registry).
    pub id: u64,
    pub value: ValueSlot,
    pub provider: Weak<FiberInner>,
    /// Owner handle of the provider fiber for lock-free `Active` checks without
    /// `Weak::upgrade` (None only in synthetic registry prop tests).
    pub provider_owner: Option<Arc<Owner>>,
    pub provider_id: PluginId,
    pub provider_gen: u64,
    /// Removal has started: strict reads fail at once. The binding stays until its
    /// consumers have drained, so the provider's subtree can still read it.
    pub removing: AtomicBool,
}

/// Who holds `binding`, as a message names it: the row providing it, `the
/// host` for what the root provides, else the plugin's own name.
pub(crate) fn holder(binding: &Binding) -> String {
    let Some(fiber) = binding.provider.upgrade() else {
        return "another plugin".to_owned();
    };
    match fiber.row.get() {
        Some(row) => row.to_string(),
        None if fiber.parent_fiber.is_none() => "the host".to_owned(),
        None => fiber.name.clone(),
    }
}

/// Ordinary bindings remain immutable; only `provide_mut_as` pays a value lock.
pub(crate) enum ValueSlot {
    Fixed(StoredValue),
    Mutable(Mutex<StoredValue>),
}

impl ValueSlot {
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> StoredValue {
        match self {
            Self::Fixed(value) => value.clone(),
            Self::Mutable(value) => value.lock().unwrap().clone(),
        }
    }

    #[inline]
    pub(crate) fn downcast<T: ?Sized + Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        match self {
            Self::Fixed(value) => value.downcast::<T>(),
            Self::Mutable(value) => value.lock().unwrap().downcast::<T>(),
        }
    }

    fn replace_mutable(&self, value: StoredValue) -> Option<StoredValue> {
        match self {
            Self::Fixed(_) => None,
            Self::Mutable(slot) => {
                let old = std::mem::replace(&mut *slot.lock().unwrap(), value);
                Some(old)
            }
        }
    }
}

#[derive(Default)]
struct BindingsTable {
    /// Unqualified, non-instanced, unscoped bindings keyed directly by `TypeId`.
    plain: FxHashMap<TypeId, (TypeKey, Arc<Binding>)>,
    /// Qualified, instanced, or isolate-scoped bindings.
    scoped: FxHashMap<(TypeKey, Option<ScopeId>), Arc<Binding>>,
}

impl BindingsTable {
    #[inline]
    fn get(&self, key: &TypeKey, scope: Option<&ScopeId>) -> Option<&Arc<Binding>> {
        if scope.is_none() {
            if let Some(tid) = key.plain_type_id() {
                return self.plain.get(&tid).map(|(_, b)| b);
            }
        }
        self.scoped.get(&(key.clone(), scope.cloned()))
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.plain.len() + self.scoped.len()
    }

    #[cfg(test)]
    fn capacity(&self) -> usize {
        self.plain.capacity() + self.scoped.capacity()
    }
}

pub(crate) enum PlainGet<T: ?Sized> {
    Hit(Option<Arc<T>>),
    Slow,
}

/// The service registry, with an index of the fibers that declare each key as
/// a dependency.
pub(crate) struct Registry {
    bindings: crate::sync::RwLock<BindingsTable>,
    next_binding_id: AtomicU64,
    /// Injection index: `TypeKey` → the fibers that declare a dependency on it.
    inject_index: Mutex<FxHashMap<TypeKey, Vec<Weak<FiberInner>>>>,
}

/// Shrinks a map after entries were removed, so its capacity does not stay at
/// its peak. It shrinks when the capacity exceeds 64 slots and the length is
/// under a quarter of it; this leaves small tables alone and spreads the cost
/// over the times the threshold is crossed.
fn shrink_if_sparse<K: Eq + std::hash::Hash, V, S: BuildHasher>(map: &mut HashMap<K, V, S>) {
    if map.capacity() > 64 && map.len() * 4 < map.capacity() {
        map.shrink_to_fit();
    }
}

/// The same rule for one key's entry list: a list left with few entries after
/// a peak does not keep its peak capacity. The threshold is the one of
/// `shrink_if_sparse`; after shrinking, a list has to grow fourfold before it
/// shrinks again, so alternating inserts and removals do not turn quadratic.
fn shrink_vec_if_sparse<T>(list: &mut Vec<T>) {
    if list.capacity() > 64 && list.len() * 4 < list.capacity() {
        list.shrink_to_fit();
    }
}
impl Registry {
    pub(crate) fn new() -> Self {
        Self {
            bindings: crate::sync::RwLock::new(BindingsTable::default()),
            next_binding_id: AtomicU64::new(1),
            inject_index: Mutex::new(FxHashMap::default()),
        }
    }

    #[cfg(test)]
    pub(crate) fn table_counts(&self) -> (usize, usize) {
        (
            self.bindings.read().unwrap().len(),
            self.inject_index.lock().unwrap().len(),
        )
    }

    /// Allocated slots of the same two tables, for the capacity checks.
    #[cfg(test)]
    pub(crate) fn table_capacities(&self) -> (usize, usize) {
        (
            self.bindings.read().unwrap().capacity(),
            self.inject_index.lock().unwrap().capacity(),
        )
    }

    /// The largest allocated length of one key's consumer list.
    #[cfg(test)]
    pub(crate) fn max_list_capacity(&self) -> usize {
        let index = self.inject_index.lock().unwrap();
        index.values().map(Vec::capacity).max().unwrap_or(0)
    }

    pub(crate) fn insert_binding(
        &self,
        key: TypeKey,
        scope: Option<ScopeId>,
        mut binding: Binding,
        name: &str,
    ) -> Result<Arc<Binding>, Error> {
        let mut bindings = self.bindings.write().unwrap();
        if let Some(existing) = bindings.get(&key, scope.as_ref()) {
            if !existing.removing.load(Ordering::SeqCst) {
                return Err(ErrorKind::ServiceExists(crate::service::taken_message(
                    name,
                    &holder(existing),
                ))
                .into());
            }
            // 摘除进行中的绑定可被同键新 provide 替换(TS dispose 同步释放
            // 注册表槽位;旧绑定由驱逐方按 Arc 身份 finalize,不误伤新绑定)
        }
        binding.id = self.next_binding_id.fetch_add(1, Ordering::Relaxed);
        let stored = Arc::new(binding);
        if scope.is_none() {
            if let Some(tid) = key.plain_type_id() {
                bindings.plain.insert(tid, (key, stored.clone()));
                return Ok(stored);
            }
        }
        bindings.scoped.insert((key, scope), stored.clone());
        Ok(stored)
    }

    pub(crate) fn lookup(&self, key: &TypeKey, scope: Option<&ScopeId>) -> Option<Arc<Binding>> {
        let bindings = self.bindings.read().unwrap();
        bindings.get(key, scope).cloned()
    }

    /// Fast path for `Ctx::get::<T>()` when the caller has no isolate and is `Active`.
    #[inline]
    pub(crate) fn get_plain_active<T: ?Sized + Send + Sync + 'static>(&self) -> PlainGet<T> {
        let bindings = self.bindings.read().unwrap();
        let Some((_, binding)) = bindings.plain.get(&TypeId::of::<T>()) else {
            return PlainGet::Hit(None);
        };
        if !binding.removing.load(Ordering::SeqCst)
            && binding
                .provider_owner
                .as_ref()
                .is_some_and(|owner| owner.is_active_alive())
        {
            PlainGet::Hit(binding.value.downcast::<T>())
        } else {
            PlainGet::Slow
        }
    }

    /// Fast path for `Ctx::require::<T>()` when the caller has no isolate, is
    /// `Active`, and already recorded strict access to `expected_id` in this generation.
    #[inline]
    pub(crate) fn require_plain_fast<T: ?Sized + Send + Sync + 'static>(
        &self,
        expected_id: u64,
    ) -> Option<Arc<T>> {
        let bindings = self.bindings.read().unwrap();
        let (_, binding) = bindings.plain.get(&TypeId::of::<T>())?;
        if binding.id == expected_id
            && !binding.removing.load(Ordering::SeqCst)
            && binding
                .provider_owner
                .as_ref()
                .is_some_and(|owner| owner.is_active_alive())
        {
            binding.value.downcast::<T>()
        } else {
            None
        }
    }

    /// Commit a mutable value only while this exact binding still occupies
    /// its key/scope slot. The caller holds the provider transition lock.
    ///
    /// Returns the old value on success, or the *candidate* value on failure
    /// so the caller can drop it outside any framework lock.
    pub(crate) fn replace_mutable_if_current(
        &self,
        key: &TypeKey,
        scope: Option<&ScopeId>,
        expected: &Arc<Binding>,
        value: StoredValue,
    ) -> Result<StoredValue, StoredValue> {
        let bindings = self.bindings.read().unwrap();
        let Some(current) = bindings.get(key, scope) else {
            return Err(value);
        };
        if !Arc::ptr_eq(current, expected) || current.removing.load(Ordering::SeqCst) {
            return Err(value);
        }
        match &current.value {
            ValueSlot::Mutable(_) => {
                // Safety: Mutable slot always returns Some.
                Ok(current.value.replace_mutable(value).unwrap())
            }
            ValueSlot::Fixed(_) => Err(value),
        }
    }

    /// Linearize service removal with mutable value commits.
    ///
    /// The write lock reads nothing, but it must exclude
    /// [`Self::replace_mutable_if_current`]'s read section: that one commits a
    /// mutable value after seeing `removing` clear, so a shared lock here
    /// would let the two overlap and let a commit land behind a removal.
    #[allow(clippy::readonly_write_lock)]
    pub(crate) fn mark_removing_if(
        &self,
        key: &TypeKey,
        scope: Option<&ScopeId>,
        expected: &Arc<Binding>,
    ) {
        let bindings = self.bindings.write().unwrap();
        if bindings
            .get(key, scope)
            .is_some_and(|current| Arc::ptr_eq(current, expected))
        {
            expected.removing.store(true, Ordering::SeqCst);
        }
    }

    pub(crate) fn bindings_snapshot(&self) -> Vec<BindingDiagnostics> {
        let bindings = self.bindings.read().unwrap();
        let plain = bindings
            .plain
            .values()
            .map(|(key, binding)| BindingDiagnostics {
                key: key.clone(),
                scope: None,
                provider: binding.provider_id,
                generation: binding.provider_gen,
                removing: binding.removing.load(Ordering::SeqCst),
            });
        let scoped = bindings
            .scoped
            .iter()
            .map(|((key, scope), binding)| BindingDiagnostics {
                key: key.clone(),
                scope: scope.as_ref().map(|s| s.to_string()),
                provider: binding.provider_id,
                generation: binding.provider_gen,
                removing: binding.removing.load(Ordering::SeqCst),
            });
        plain.chain(scoped).collect()
    }

    pub(crate) fn dependency_status(
        &self,
        key: &TypeKey,
        scope: Option<&ScopeId>,
    ) -> DependencyStatus {
        let Some(binding) = self.lookup(key, scope) else {
            return DependencyStatus::Missing;
        };
        Self::binding_status(&binding)
    }

    /// Status of one binding snapshot.
    #[inline]
    pub(crate) fn binding_status(binding: &Binding) -> DependencyStatus {
        if binding.removing.load(Ordering::SeqCst) {
            return DependencyStatus::Removing;
        }
        if let Some(owner) = &binding.provider_owner {
            if owner.is_active_alive() {
                return DependencyStatus::Ready;
            }
        }
        let Some(provider) = binding.provider.upgrade() else {
            return DependencyStatus::Missing;
        };
        let state = provider.state();
        if state != FiberState::Active {
            return DependencyStatus::ProviderInactive(state);
        }
        DependencyStatus::Ready
    }

    /// Removes the binding for good; until now the provider's cleanup could still
    /// read it. Removes it only if the slot still holds `expected`: a slot that a
    /// new provide took over during removal is left alone, as TypeScript's
    /// dispose frees the slot at once. Returns whether it removed the binding.
    pub(crate) fn finalize_binding_if(
        &self,
        key: TypeKey,
        scope: Option<ScopeId>,
        expected: &Arc<Binding>,
    ) -> bool {
        let mut bindings = self.bindings.write().unwrap();
        if scope.is_none() {
            if let Some(tid) = key.plain_type_id() {
                let still_old = bindings
                    .plain
                    .get(&tid)
                    .is_some_and(|(_, b)| Arc::ptr_eq(b, expected));
                if still_old {
                    bindings.plain.remove(&tid);
                    shrink_if_sparse(&mut bindings.plain);
                }
                return still_old;
            }
        }
        let still_old = bindings
            .scoped
            .get(&(key.clone(), scope.clone()))
            .is_some_and(|b| Arc::ptr_eq(b, expected));
        if still_old {
            bindings.scoped.remove(&(key, scope));
            shrink_if_sparse(&mut bindings.scoped);
        }
        still_old
    }

    /// The current consumers of the dependency `quad` (provider, generation, key,
    /// scope). Each fiber's `last_deps` is the only record: a fiber that declares
    /// an injection of `key` and whose `last_deps` contains `quad` is bound to the
    /// binding. This matches the load and unload windows exactly: `last_deps` is
    /// set before a load's apply, cleared when the fiber unloads, and after a
    /// failed load holds the dependencies of the failed generation. A failed fiber
    /// counts as a consumer: removal checks it again, and it stays Failed if the
    /// dependency is missing. Because `quad` includes the scope, a consumer of one
    /// scope's binding is not a consumer of the same provider's binding of that
    /// key in another scope.
    pub(crate) fn consumers_of(
        &self,
        key: &TypeKey,
        quad: (PluginId, u64, TypeKey, Option<ScopeId>),
    ) -> Vec<Arc<FiberInner>> {
        let index = self.inject_index.lock().unwrap();
        let Some(list) = index.get(key) else {
            return Vec::new();
        };
        list.iter()
            .filter_map(|weak| {
                let fiber = weak.upgrade()?;
                let bound = fiber
                    .last_deps
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|deps| deps.contains(&quad));
                bound.then_some(fiber)
            })
            .collect()
    }

    pub(crate) fn register_inject(&self, key: TypeKey, fiber: &Arc<FiberInner>) {
        self.inject_index
            .lock()
            .unwrap()
            .entry(key)
            .or_default()
            .push(Arc::downgrade(fiber));
    }

    /// Removes the dependency declarations of a fiber that has finished: a fiber
    /// whose driver has exited takes no further part in gated resolution or
    /// re-check notifications. Keys left with no entries are removed, so keyed
    /// declarations (one qualified name per instance) do not accumulate under a
    /// long-lived root.
    pub(crate) fn unregister_injects(&self, fiber: &Arc<FiberInner>, keys: &[TypeKey]) {
        let weak = Arc::downgrade(fiber);
        let mut index = self.inject_index.lock().unwrap();
        for key in keys {
            let mut empty = false;
            if let Some(list) = index.get_mut(key) {
                list.retain(|w| !Weak::ptr_eq(w, &weak));
                empty = list.is_empty();
                shrink_vec_if_sparse(list);
            }
            if empty {
                index.remove(key);
            }
        }
        shrink_if_sparse(&mut index);
    }

    /// Asks every fiber that injects `key` to re-check its dependencies.
    pub(crate) fn notify_key_changed(&self, key: &TypeKey) {
        let fibers: Vec<Arc<FiberInner>> = {
            let index = self.inject_index.lock().unwrap();
            index
                .get(key)
                .map(|list| list.iter().filter_map(|w| w.upgrade()).collect())
                .unwrap_or_default()
        };
        for fiber in fibers {
            fiber.post(Intent::RefreshDeps);
        }
    }

    /// Gated resolution: the binding exists, is not being removed and its
    /// provider is active. Returns the provider and its generation.
    pub(crate) fn resolve_dep(
        &self,
        key: &TypeKey,
        scope: Option<&ScopeId>,
    ) -> Option<(PluginId, u64)> {
        let bindings = self.bindings.read().unwrap();
        let binding = bindings.get(key, scope)?;
        if binding.removing.load(Ordering::SeqCst) {
            return None;
        }
        if let Some(owner) = &binding.provider_owner {
            if owner.is_active_alive() {
                return Some((binding.provider_id, binding.provider_gen));
            }
            return None;
        }
        let provider = binding.provider.upgrade()?;
        if provider.state() != FiberState::Active {
            return None;
        }
        Some((binding.provider_id, binding.provider_gen))
    }
}

#[cfg(test)]
mod fast_lookup_tests;
#[cfg(test)]
mod prop_tests;
#[cfg(test)]
mod transient_tests;
