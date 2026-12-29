//! The services of both kernels, seen on both sides of a session.
//!
//! Export: every service a plugin (not a platform one) provides by name
//! here (`host_key(name)`, outside any instance or isolated scope) is
//! announced to the far end, unless it came over this same session; one
//! child per name follows its provider ([`ExportOne`]).
//!
//! Import: what the far end announces is provided here by the remote
//! plugin `<id>:<plugin>` its `plugin` names, one per plugin; a name taken
//! here already fails that plugin, as the kernel refuses the later
//! provider. When the announcement names the provider's row, that plugin
//! is marked as the row, so what it provides here is the row's. A plugin
//! whose services are all withdrawn unloads. Services of a row this end
//! runs there ([`super::run`]) are that row's.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use rutis::host::diagnostics::{ServiceChange, ServiceChanged};
use rutis::host::{BoxFuture, CtxHost, DynPlugin, Effect, ErrorKind, FiberView, TypeKey};
use rutis::internal::CtxInternal;
use rutis::{Ctx, Disposer, Error as RutisError};

use crate::channel::PeerId;
use crate::peer::Peer;
use crate::runtime::Process;
use crate::services::{provider, Announcement, ExportOne};
use crate::session::rpc::{Connection, Reply, Value};
use crate::session::{host_key, Error};

/// The name of the host service `key` is, if it is one a session shares:
/// `host_key(name)` outside any instance.
fn shared_name(key: &TypeKey) -> Option<&str> {
    let name = key.name()?;
    (key.instance_id().is_none() && host_key(name).erase() == *key).then_some(name)
}

/// The names a session exports, each followed by an [`ExportOne`].
pub(super) struct Exports {
    ctx: Ctx,
    peer: Arc<Peer>,
    names: Mutex<HashSet<String>>,
}

impl Exports {
    /// Follow every shared service from now on, starting with those there
    /// are. Returns what stops following.
    pub(super) fn follow(ctx: &Ctx, peer: Arc<Peer>) -> Result<Disposer, RutisError> {
        let exports = Arc::new(Self {
            ctx: ctx.clone(),
            peer,
            names: Mutex::default(),
        });
        // Listening first, then what is provided already: a service
        // provided in between is seen twice, and followed once.
        let following = exports.clone();
        let listening = ctx.root_ctx().on::<ServiceChanged>(
            move |changed: Arc<ServiceChanged>, _call: rutis::events::Call<ServiceChanged>| {
                if changed.change == ServiceChange::Provided && changed.scope.is_none() {
                    following.export(&changed.key);
                }
                async { Ok(None) }
            },
        )?;
        for binding in ctx.diagnostics().bindings {
            if binding.scope.is_none() && !binding.removing {
                exports.export(&binding.key);
            }
        }
        Ok(listening)
    }

    fn export(&self, key: &TypeKey) {
        let Some(name) = shared_name(key) else {
            return;
        };
        if self.names.lock().unwrap().insert(name.to_owned()) {
            self.ctx.plugin(ExportOne::shared(name, self.peer.clone()));
        }
    }
}

/// A mounted remote plugin, owned by [`Imports`] outside the fiber so the
/// plugin itself holds no strong reference back to its own [`FiberView`].
struct RemoteTarget {
    view: FiberView,
    /// Its fiber's context while active; `None` once it failed so further
    /// announcements for this plugin are ignored.
    ctx: Option<Ctx>,
}

/// A plugin of the far end, here: what it provides is provided from its
/// fiber, marked as the row the far end named (if it named one).
struct RemotePlugin {
    name: String,
    /// The provider's row, when it has one.
    row: Option<String>,
    /// One-shot handoff of the fiber's context back to [`Imports::announce`],
    /// taken as soon as the mount settles.
    ctx: Arc<Mutex<Option<Ctx>>>,
}

impl DynPlugin for RemotePlugin {
    fn name(&self) -> &str {
        &self.name
    }

    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, Result<Effect, RutisError>> {
        Box::pin(async move {
            if let Some(row) = &self.row {
                ctx.mark_row(row)?;
            }
            *self.ctx.lock().unwrap() = Some(ctx.clone());
            Ok(Effect::Done)
        })
    }
}

/// The newest the far end said of a name: provided at `version` by
/// `plugin`, or, with no `provided`, withdrawn at it.
struct Imported {
    version: u64,
    plugin: String,
    provided: Option<Disposer>,
    /// Given to the row of this end's process that `plugin` is.
    routed: bool,
}

#[derive(Default)]
struct ImportState {
    services: HashMap<String, Imported>,
    /// The remote plugins, by the far end's name for them.
    plugins: HashMap<String, RemoteTarget>,
    /// Every row of this end's process whose services came: a late
    /// announcement of one that is gone is not another plugin.
    rows: HashSet<String>,
}

/// What the far end provides, provided here.
pub(super) struct Imports {
    ctx: Ctx,
    far: PeerId,
    session: Connection,
    state: tokio::sync::Mutex<ImportState>,
    /// What runs this end's rows there, once it does.
    process: Mutex<Option<Arc<Process>>>,
}

impl Imports {
    pub(super) fn new(ctx: &Ctx, far: PeerId, session: Connection) -> Arc<Self> {
        Arc::new(Self {
            ctx: ctx.clone(),
            far,
            session,
            state: tokio::sync::Mutex::default(),
            process: Mutex::default(),
        })
    }

    /// This end's rows there run on `process`.
    pub(super) fn process(&self, process: Arc<Process>) {
        *self.process.lock().unwrap() = Some(process);
    }

    /// Who provides `name` here, in a refusal.
    fn holder(&self, name: &str) -> String {
        let key = host_key(name);
        match provider(&self.ctx, &key.erase()) {
            Some(provider) => match provider.row {
                Some(row) => format!("row {row}"),
                None => match self.ctx.get_at(&key).and_then(|service| service.provider()) {
                    Some(by) => by,
                    None => format!("plugin {}", provider.plugin),
                },
            },
            None => "another plugin".to_owned(),
        }
    }

    async fn announce(self: Arc<Self>, announced: Announcement) -> Result<(), Error> {
        let mut state = self.state.lock().await;
        let (name, version, plugin, row) = (
            announced.name.clone(),
            announced.version,
            announced.plugin.clone(),
            announced.row.clone(),
        );
        if state
            .services
            .get(&name)
            .is_some_and(|current| current.version >= version)
        {
            return Ok(());
        }
        let previous = state.services.remove(&name);
        let process = self.process.lock().unwrap().clone();
        // A row of this end's: its projection takes it.
        if let Some(process) = process.clone().filter(|process| process.has_row(&plugin)) {
            if let Some(provided) = previous.and_then(|previous| previous.provided) {
                let _ = provided.dispose().await;
            }
            state.rows.insert(plugin.clone());
            let handle = format!("{}:{name}", super::rows::ROW_FAMILY);
            let routed =
                process.announce_row_service(&plugin, &name, &announced.shape(), handle, version);
            state.services.insert(
                name,
                Imported {
                    version,
                    plugin,
                    provided: None,
                    routed,
                },
            );
            return Ok(());
        }
        // A replacement: the old one goes first, as the kernel has one
        // provider per name.
        if let Some(previous) = previous {
            if let Some(provided) = previous.provided {
                let _ = provided.dispose().await;
            }
            if previous.routed {
                if let Some(process) = &process {
                    process.withdraw_row_service(&name, version);
                }
            }
        }
        let entry = Imported {
            version,
            plugin: plugin.clone(),
            provided: None,
            routed: false,
        };
        let ctx = match state.plugins.get(&plugin) {
            // A row of this end's that is gone: nothing of it comes back.
            _ if state.rows.contains(&plugin) => None,
            Some(target) => target.ctx.clone(),
            None => {
                let handoff = Arc::new(Mutex::new(None));
                let view = self.ctx.plugin(RemotePlugin {
                    name: format!("{}:{plugin}", self.far),
                    row: row.clone(),
                    ctx: handoff.clone(),
                });
                let _ = (&view).await;
                let ctx = handoff.lock().unwrap().take();
                state.plugins.insert(
                    plugin.clone(),
                    RemoteTarget {
                        view,
                        ctx: ctx.clone(),
                    },
                );
                ctx
            }
        };
        let provided = match ctx {
            None => None,
            Some(ctx) => {
                let service = announced.service(
                    self.session.clone(),
                    format!("row {}:{plugin}", self.far),
                    Some(self.session.tag().to_owned()),
                );
                match ctx.provide_at(host_key(&name), Arc::new(service)) {
                    Ok(provided) => Some(provided),
                    Err(error) => {
                        let why = match &*error {
                            ErrorKind::ServiceExists(_) => format!(
                                "{}:{plugin}: {name} is provided here by {}: not registered from {}",
                                self.far,
                                self.holder(&name),
                                self.far
                            ),
                            other => format!("{}:{plugin}: {name}: {other}", self.far),
                        };
                        if let Some(remote) = state.plugins.get_mut(&plugin) {
                            remote.ctx = None;
                        }
                        let _ =
                            ctx.fail_self(RutisError::from(ErrorKind::PluginFailed(why.into())));
                        None
                    }
                }
            }
        };
        state.services.insert(name, Imported { provided, ..entry });
        Ok(())
    }

    async fn withdraw(self: Arc<Self>, name: String, version: u64) -> Result<(), Error> {
        let mut state = self.state.lock().await;
        let plugin = match state.services.get_mut(&name) {
            Some(current) if current.version >= version => return Ok(()),
            Some(current) => {
                current.version = version;
                if let Some(provided) = current.provided.take() {
                    let _ = provided.dispose().await;
                }
                if std::mem::take(&mut current.routed) {
                    if let Some(process) = self.process.lock().unwrap().clone() {
                        process.withdraw_row_service(&name, version);
                    }
                }
                current.plugin.clone()
            }
            // Withdrawn at `version` before it was announced: an older
            // announcement is stale.
            None => {
                state.services.insert(
                    name,
                    Imported {
                        version,
                        plugin: String::new(),
                        provided: None,
                        routed: false,
                    },
                );
                return Ok(());
            }
        };
        // A remote plugin providing nothing any more has ended there.
        let providing = state
            .services
            .values()
            .any(|service| service.plugin == plugin && service.provided.is_some());
        if !providing {
            if let Some(target) = state.plugins.remove(&plugin) {
                drop(state);
                let _ = target.view.dispose().await;
            }
        }
        Ok(())
    }
}

/// `services.*` from the far end.
pub(super) struct Importing(pub(super) Arc<Imports>);

impl crate::peer::Handler for Importing {
    fn invoke(&self, _: &Connection, _: &str, method: &str, args: Value) -> Reply {
        let imports = self.0.clone();
        match method {
            "services.announce" => {
                let announced = Announcement::read(args)?;
                Ok(Value::future(async move {
                    imports.announce(announced).await?;
                    Ok(Value::Undefined)
                }))
            }
            "services.withdraw" => {
                let fields = args
                    .list()?
                    .into_iter()
                    .next()
                    .ok_or_else(|| Error::refused("services.withdraw needs its name".into()))?
                    .json()?;
                let name: String = crate::session::decode(fields["name"].clone())?;
                let version: u64 = crate::session::decode(fields["version"].clone())?;
                Ok(Value::future(async move {
                    imports.withdraw(name, version).await?;
                    Ok(Value::Undefined)
                }))
            }
            _ => Err(Error::refused(format!("{method} is not offered here"))),
        }
    }
}
