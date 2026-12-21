//! The caller owns only the reply. A row's worker owns its predecessor,
//! publication, and any retiring process until cleanup has been confirmed.
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::{
    ActorCommand, Change, Deadline, Inner, ManagerError, Retirement, RouteState, RuntimeHandle,
    RuntimeSnapshot, TunnelManager, TunnelState, stop_handle, wait_closing,
};
use crate::model::{Tunnel, TunnelInput, validate_unique_enabled_port};
use crate::store::StoreError;

#[derive(Default)]
pub(super) struct Operations {
    tails: HashMap<Uuid, JoinHandle<()>>,
    // Admission order, independent of the order Tokio schedules workers.
    pending: VecDeque<(Uuid, PortIntent)>,
}

enum PortIntent {
    Route { port: u16, enabled: bool },
    Enable,
    None,
}

impl Operations {
    fn admit(&mut self, id: Uuid, action: &Change) -> Option<JoinHandle<()>> {
        let intent = match action {
            Change::Create(row) | Change::Update(row) => PortIntent::Route {
                port: row.local_port,
                enabled: row.enabled,
            },
            Change::SetEnabled(true) => PortIntent::Enable,
            Change::SetEnabled(false) | Change::Delete | Change::Retry | Change::Recheck => {
                PortIntent::None
            }
        };
        self.pending.push_back((id, intent));
        self.tails.retain(|_, task| !task.is_finished());
        self.tails.remove(&id)
    }

    fn finish(&mut self, id: Uuid) {
        // Each worker awaits its predecessor, so it is always its row's head.
        let head = self
            .pending
            .iter()
            .position(|(owner, _)| *owner == id)
            .unwrap();
        self.pending.remove(head);
    }

    fn reserved_before(&self, id: Uuid, port: u16, rows: &[Tunnel]) -> bool {
        // An enable uses its row's eventual port. Until earlier edits commit
        // or fail, both the published and proposed ports are possible.
        let mut proposed = HashSet::new();
        for (owner, intent) in &self.pending {
            if *owner == id {
                break;
            }
            match intent {
                PortIntent::Route {
                    port: target,
                    enabled,
                } if *target == port => {
                    if *enabled {
                        return true;
                    }
                    proposed.insert(*owner);
                }
                PortIntent::Enable
                    if proposed.contains(owner)
                        || rows
                            .iter()
                            .any(|row| row.id == *owner && row.local_port == port) =>
                {
                    return true;
                }
                _ => {}
            }
        }
        false
    }
}

impl TunnelManager {
    pub async fn create(self: &Arc<Self>, input: TunnelInput) -> Result<Uuid, ManagerError> {
        let id = Uuid::new_v4();
        self.change(id, None, Change::Create(input)).await?;
        Ok(id)
    }

    pub async fn update(
        self: &Arc<Self>,
        id: Uuid,
        input: TunnelInput,
    ) -> Result<(), ManagerError> {
        self.change(id, None, Change::Update(input)).await
    }

    pub async fn set_enabled(
        self: &Arc<Self>,
        id: Uuid,
        enabled: bool,
    ) -> Result<(), ManagerError> {
        self.change(id, None, Change::SetEnabled(enabled)).await
    }

    pub async fn retry(self: &Arc<Self>, id: Uuid) -> Result<(), ManagerError> {
        self.change(id, None, Change::Retry).await
    }

    pub async fn delete(self: &Arc<Self>, id: Uuid) -> Result<(), ManagerError> {
        self.change(id, None, Change::Delete).await
    }

    pub(crate) async fn change(
        self: &Arc<Self>,
        id: Uuid,
        expected: Option<String>,
        action: Change,
    ) -> Result<(), ManagerError> {
        let (reply, result) = oneshot::channel();
        {
            // Register before the first await. Shutdown cannot miss a worker:
            // it closes admission under the same gate, then waits for all
            // subscriptions (including queued workers) to be dropped.
            let _gate = self.lifecycle.shutdown_started.lock().unwrap();
            self.check_admission()?;
            let mut closing = self.lifecycle.closing.subscribe();
            let mut operations = self.operations.lock().unwrap();
            let previous = operations.admit(id, &action);
            let manager = self.clone();
            let task = tokio::spawn(async move {
                if let Some(previous) = previous {
                    let _ = previous.await;
                }
                let result = manager
                    .execute(id, expected.as_deref(), action, &mut closing)
                    .await;
                manager.operations.lock().unwrap().finish(id);
                if let Err(
                    error @ (ManagerError::Apply(_)
                    | ManagerError::Store(_)
                    | ManagerError::Internal(_)),
                ) = &result
                {
                    tracing::error!(tunnel = %id, %error, "tunnel mutation failed");
                }
                let _ = reply.send(result);
            });
            operations.tails.insert(id, task);
        }
        result
            .await
            .map_err(|_| ManagerError::Internal("mutation worker failed".into()))?
    }

    async fn execute(
        &self,
        id: Uuid,
        expected: Option<&str>,
        action: Change,
        closing: &mut watch::Receiver<bool>,
    ) -> Result<(), ManagerError> {
        // Take this before checking admission. Even if the outer deadline
        // expires, a queued/running blocking save must pin the instance.
        let instance = self.lifecycle.instance.upgrade();
        self.check_admission()?;
        if matches!(action, Change::Retry | Change::Recheck) {
            return self
                .retry_actor(id, expected, matches!(action, Change::Recheck), closing)
                .await;
        }

        // Serialize snapshot construction through publication. Reservations
        // already cover workers waiting on another operation for the same row.
        let writer = tokio::select! {
            biased;
            _ = wait_closing(closing) => return Err(ManagerError::ShuttingDown),
            guard = self.writer.lock() => guard,
        };
        let (config, old, next, rename_only, paused) = {
            let inner = self.inner.lock().await;
            self.check_admission()?;
            let (mut old, next) = inner.plan(id, expected, action)?;
            if old == next {
                return inner.check_cleanup(id);
            }
            if let Some(row) = &next {
                self.check_port(&inner, old.as_ref(), row)?;
            }
            let mut config = inner.config.clone();
            match &next {
                None => config.tunnels.retain(|row| row.id != id),
                Some(row) => match config.tunnels.iter_mut().find(|row| row.id == id) {
                    Some(current) => *current = row.clone(),
                    None => config.tunnels.push(row.clone()),
                },
            }
            // Compare all persisted fields except the name. A rename must not
            // interrupt even a retry that falls due during a slow save.
            if let (Some(before), Some(after)) = (&mut old, &next) {
                before.name.clone_from(&after.name);
            }
            let rename_only = old == next;
            let paused = inner
                .handles
                .get(&id)
                .filter(|_| !rename_only)
                .map(|handle| {
                    // persist() makes the new JSON visible before sync_parent()
                    // finishes. Order this change against the actual OS spawn.
                    handle.route.send_replace(RouteState::Publishing);
                    handle.route.clone()
                });
            (config, old, next, rename_only, paused)
        };

        let store = self.store.clone();
        let (config, published) = tokio::task::spawn_blocking(move || {
            let _instance = instance;
            let published = match store.save(&config) {
                Ok(()) => Ok(()),
                Err(error @ StoreError::Durability(_)) => Err(ManagerError::Store(error)),
                Err(error) => return Err(error),
            };
            Ok((config, published))
        })
        .await
        .unwrap_or_else(|error| Err(StoreError::Unverified(error.to_string())))
        .inspect_err(|error| {
            let next_state = if let StoreError::Unverified(reason) = error {
                // Latch before releasing the writer: even already queued edits
                // must never overwrite a publication using our stale snapshot.
                let _ = self.unverified.set(reason.clone());
                RouteState::Unverified
            } else {
                RouteState::Active
            };
            if let Some(route) = &paused {
                route.send_if_modified(|state| state.resolve_publication(next_state));
            }
        })?;

        let applied = async {
            let mut inner = self.inner.lock().await;
            inner.config = config;
            if next.is_none() {
                inner.deleted_ids.insert(id);
            }
            inner.check_cleanup(id)?;
            if rename_only {
                return Ok(());
            }
            let Some(handle) = old.as_ref().and_then(|row| inner.retire(row)) else {
                // Shutdown can take the handle while sync_parent is blocked.
                // Its join is then owned by shutdown; we cannot attest to it.
                if paused.is_some() {
                    return Err(ManagerError::Apply(
                        "Сервис завершает работу. Остановка прежнего процесса ещё не подтверждена."
                            .into(),
                    ));
                }
                if let Some(tunnel) = next.filter(|row| row.enabled) {
                    self.start_actor(&mut inner, &tunnel)?;
                }
                return Ok(());
            };
            drop(inner);
            drop(writer);
            self.finish_change(id, handle, next.as_ref()).await
        }
        .await;
        match (published, applied) {
            (Err(sync), Err(ManagerError::Apply(reason))) => {
                Err(ManagerError::Apply(format!("{reason}; {sync}")))
            }
            (Err(sync), Err(error)) => Err(ManagerError::Apply(format!("{error}; {sync}"))),
            (published, applied) => published.and(applied),
        }
    }

    fn check_port(
        &self,
        inner: &Inner,
        old: Option<&Tunnel>,
        row: &Tunnel,
    ) -> Result<(), ManagerError> {
        if !row.enabled {
            return Ok(());
        }
        let rows = &inner.config.tunnels;
        validate_unique_enabled_port(rows, row, Some(row.id))
            .map_err(|_| ManagerError::Conflict)?;
        if inner
            .retiring
            .iter()
            .any(|(owner, retiring)| *owner != row.id && retiring.port == row.local_port)
        {
            return Err(ManagerError::Conflict);
        }
        // Pending claims order new acquisitions; they cannot displace an
        // enabled owner that keeps its port through a rename or route edit.
        let retains_port = old.is_some_and(|old| old.enabled && old.local_port == row.local_port);
        if !retains_port
            && self
                .operations
                .lock()
                .unwrap()
                .reserved_before(row.id, row.local_port, rows)
        {
            return Err(ManagerError::Conflict);
        }
        Ok(())
    }

    async fn retry_actor(
        &self,
        id: Uuid,
        expected: Option<&str>,
        recheck: bool,
        closing: &mut watch::Receiver<bool>,
    ) -> Result<(), ManagerError> {
        let (tunnel, tx) = {
            let mut inner = self.inner.lock().await;
            self.check_admission()?;
            let tunnel = inner.current(id, expected)?.clone();
            if !tunnel.enabled {
                return Err(ManagerError::Disabled);
            }
            inner.check_cleanup(id)?;
            // Stale status (as opposed to stale config) is harmless. Never
            // create a missing actor or restart a child for a readiness check.
            if recheck && !inner.with_snapshot(id, |s| s.state == TunnelState::Unconfirmed) {
                return Ok(());
            }
            let Some(handle) = inner.handles.get(&id) else {
                return self.start_actor(&mut inner, &tunnel);
            };
            (tunnel, handle.tx.clone())
        };
        let command = if recheck {
            ActorCommand::Recheck
        } else {
            ActorCommand::Retry
        };
        tokio::select! {
            biased;
            _ = wait_closing(closing) => return Err(ManagerError::ShuttingDown),
            result = tx.send(command) => {
                if result.is_ok() { return Ok(()); }
                if recheck {
                    return Err(ManagerError::Internal("Проверка недоступна: задача проброса завершилась".into()));
                }
            }
        }
        // A closed channel alone isn't evidence that group cleanup succeeded.
        let handle = self
            .inner
            .lock()
            .await
            .retire(&tunnel)
            .ok_or(ManagerError::ShuttingDown)?;
        self.finish_change(id, handle, Some(&tunnel)).await
    }

    async fn finish_change(
        &self,
        id: Uuid,
        mut handle: RuntimeHandle,
        next: Option<&Tunnel>,
    ) -> Result<(), ManagerError> {
        let result = stop_handle(&mut handle, Deadline::now() + self.cleanup_budget()).await;
        let mut inner = self.inner.lock().await;
        if let Err(error) = result {
            self.lifecycle.record_error(&error);
            let error = ManagerError::Apply(error.to_string());
            let snapshot = &mut inner.retiring.get_mut(&id).unwrap().snapshot;
            snapshot.state = TunnelState::Error;
            snapshot.last_error = Some(error.to_string());
            return Err(error);
        }
        inner.retiring.remove(&id);
        if let Some(tunnel) = next.filter(|row| row.enabled) {
            self.start_actor(&mut inner, tunnel)?;
        }
        Ok(())
    }
}

impl Inner {
    fn plan(
        &self,
        id: Uuid,
        expected: Option<&str>,
        action: Change,
    ) -> Result<(Option<Tunnel>, Option<Tunnel>), ManagerError> {
        if let Change::Create(input) = action {
            if expected.is_some()
                || self.deleted_ids.contains(&id)
                || self.retiring.contains_key(&id)
                || self.config.tunnels.iter().any(|row| row.id == id)
            {
                return Err(ManagerError::Stale);
            }
            return Ok((None, Some(input.into_tunnel(id))));
        }
        let old = self.current(id, expected)?;
        let next = match action {
            Change::Update(input) => Some(input.into_tunnel(id)),
            Change::SetEnabled(enabled) => Some(Tunnel {
                enabled,
                ..old.clone()
            }),
            Change::Delete => None,
            Change::Retry | Change::Recheck | Change::Create(_) => unreachable!(),
        };
        Ok((Some(old.clone()), next))
    }

    fn current(&self, id: Uuid, expected: Option<&str>) -> Result<&Tunnel, ManagerError> {
        let row = self
            .config
            .tunnels
            .iter()
            .find(|row| row.id == id)
            .ok_or(ManagerError::NotFound)?;
        if expected.is_some_and(|tag| tag != row.config_tag()) {
            return Err(ManagerError::Stale);
        }
        Ok(row)
    }

    fn check_cleanup(&self, id: Uuid) -> Result<(), ManagerError> {
        if let Some(retiring) = self.retiring.get(&id) {
            return Err(ManagerError::Apply(format!(
                "Остановка прежнего процесса на порту {} не подтверждена",
                retiring.port
            )));
        }
        Ok(())
    }

    fn retire(&mut self, row: &Tunnel) -> Option<RuntimeHandle> {
        let handle = self.handles.remove(&row.id)?;
        handle.route.send_replace(RouteState::Retired);
        self.retiring.insert(
            row.id,
            Retirement {
                port: row.local_port,
                snapshot: RuntimeSnapshot {
                    state: TunnelState::Starting,
                    ..Default::default()
                },
            },
        );
        Some(handle)
    }
}
