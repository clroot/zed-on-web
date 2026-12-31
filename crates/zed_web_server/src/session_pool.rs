use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use anyhow::{Result, bail};
use axum::extract::ws::WebSocket;
use tokio::time::Instant;

use crate::{
    directory_access::DirectoryAccess,
    remote_server::{RemoteServer, SessionRequest},
    rpc_bridge::{CLOSE_CODE_INTERNAL_ERROR, CLOSE_CODE_SESSION_LOST, RpcBridge, close_socket},
};

/// Identifies the session of clients that don't name one.
pub const SHARED_SESSION: &str = "shared";
const MAXIMUM_SESSIONS: usize = 16;
const CLEANUP_INTERVAL: Duration = Duration::from_secs(30);

/// Runs a separate `remote-server` for every session, so that projects in different tabs don't
/// affect each other.
pub struct SessionPool {
    binary: PathBuf,
    directory_access: Arc<DirectoryAccess>,
    state: Mutex<PoolState>,
}

#[derive(Default)]
struct PoolState {
    sessions: HashMap<String, Session>,
    is_stopped: bool,
}

struct Session {
    bridge: Arc<RpcBridge>,
    connection_count: usize,
    last_connected: Instant,
}

/// Keeps a session from being removed while it has a connection.
struct Lease<'a> {
    pool: &'a SessionPool,
    id: String,
    bridge: Arc<RpcBridge>,
}

impl SessionPool {
    pub fn new(binary: PathBuf, directory_access: Arc<DirectoryAccess>) -> Arc<Self> {
        let this = Arc::new(Self {
            binary,
            directory_access,
            state: Mutex::default(),
        });
        tokio::spawn({
            let this = Arc::downgrade(&this);
            async move {
                loop {
                    tokio::time::sleep(CLEANUP_INTERVAL).await;
                    let Some(this) = this.upgrade() else {
                        return;
                    };
                    this.remove_ended_sessions().await;
                }
            }
        });
        this
    }

    pub async fn serve(&self, mut socket: WebSocket, request: SessionRequest) {
        let (lease, evicted) = match self.acquire(&request) {
            Ok(Some(acquired)) => acquired,
            Ok(None) => {
                log::info!("RPC connection refused, because its session is gone");
                let reason = "the session has ended".to_string();
                return close_socket(&mut socket, CLOSE_CODE_SESSION_LOST, reason).await;
            }
            Err(error) => {
                log::warn!("RPC connection refused: {error:#}");
                let reason = format!("{error:#}");
                return close_socket(&mut socket, CLOSE_CODE_INTERNAL_ERROR, reason).await;
            }
        };
        if let Some(evicted) = evicted {
            stop(&evicted).await;
        }
        lease.bridge.serve(socket, request).await;
        drop(lease);
        self.remove_ended_sessions().await;
    }

    /// Finds the session, or creates it unless it is supposed to exist already. Also returns the
    /// session that had to make room for it. Returns `None` if the session to resume is gone.
    fn acquire(
        &self,
        request: &SessionRequest,
    ) -> Result<Option<(Lease<'_>, Option<Arc<RpcBridge>>)>> {
        let id = match request {
            SessionRequest::Shared => SHARED_SESSION,
            SessionRequest::New(id) | SessionRequest::Resume(id) => id,
        };
        let mut state = self.lock();
        if state.is_stopped {
            bail!("the server is shutting down");
        }
        let mut evicted = None;
        if !state.sessions.contains_key(id) {
            if matches!(request, SessionRequest::Resume(_)) {
                return Ok(None);
            }
            if state.sessions.len() >= MAXIMUM_SESSIONS {
                let oldest = state
                    .sessions
                    .iter()
                    .filter(|(_, session)| session.connection_count == 0)
                    .min_by_key(|(_, session)| session.last_connected)
                    .map(|(id, _)| id.clone());
                let Some(oldest) = oldest else {
                    bail!("{MAXIMUM_SESSIONS} projects are already open. Close one of their tabs");
                };
                log::info!("ending session {oldest} to make room for another one");
                evicted = state.sessions.remove(&oldest).map(|session| session.bridge);
            }
        }
        let session = state
            .sessions
            .entry(id.to_string())
            .or_insert_with(|| Session {
                bridge: Arc::new(RpcBridge::new(
                    RemoteServer::new(self.binary.clone()),
                    self.directory_access.clone(),
                )),
                connection_count: 0,
                last_connected: Instant::now(),
            });
        session.connection_count += 1;
        let lease = Lease {
            pool: self,
            id: id.to_string(),
            bridge: session.bridge.clone(),
        };
        Ok(Some((lease, evicted)))
    }

    /// Forgets sessions whose `remote-server` has exited, which it does on its own after ten
    /// minutes without a connection.
    async fn remove_ended_sessions(&self) {
        let disconnected = self
            .lock()
            .sessions
            .iter()
            .filter(|(_, session)| session.connection_count == 0)
            .map(|(id, session)| (id.clone(), session.bridge.clone()))
            .collect::<Vec<_>>();
        for (id, bridge) in disconnected {
            if bridge.is_running().await {
                continue;
            }
            {
                let mut state = self.lock();
                // It may have been connected to in the meantime.
                let is_unused = state.sessions.get(&id).is_some_and(|session| {
                    session.connection_count == 0 && Arc::ptr_eq(&session.bridge, &bridge)
                });
                if !is_unused {
                    continue;
                }
                state.sessions.remove(&id);
            }
            log::info!("session {id} has ended");
            stop(&bridge).await;
        }
    }

    /// Ends all sessions, and refuses new ones.
    pub async fn stop(&self) {
        let sessions = {
            let mut state = self.lock();
            state.is_stopped = true;
            std::mem::take(&mut state.sessions)
        };
        futures::future::join_all(sessions.values().map(|session| stop(&session.bridge))).await;
    }

    fn lock(&self) -> MutexGuard<'_, PoolState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if let Some(session) = self.pool.lock().sessions.get_mut(&self.id) {
            session.connection_count = session.connection_count.saturating_sub(1);
            session.last_connected = Instant::now();
        }
    }
}

async fn stop(bridge: &RpcBridge) {
    if let Err(error) = bridge.stop().await {
        log::error!("failed to end a session: {error:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;

    #[tokio::test]
    async fn test_oldest_disconnected_session_makes_room() -> Result<()> {
        let directory_access = Arc::new(DirectoryAccess::new(None, None)?);
        let pool = SessionPool::new(PathBuf::from("/missing"), directory_access);
        let connect = |index: usize| pool.acquire(&SessionRequest::New(index.to_string()));
        let resume =
            |index: usize| anyhow::Ok(pool.acquire(&SessionRequest::Resume(index.to_string()))?);
        assert!(resume(0)?.is_none());

        let mut leases = Vec::new();
        for index in 0..MAXIMUM_SESSIONS {
            leases.push(connect(index)?.context("no session")?.0);
        }
        assert!(connect(100).is_err());
        assert!(resume(0)?.is_some());

        tokio::time::sleep(Duration::from_millis(5)).await;
        drop(leases.remove(3));
        tokio::time::sleep(Duration::from_millis(5)).await;
        drop(leases.remove(1));
        let (_lease, evicted) = connect(100)?.context("no session")?;
        assert!(evicted.is_some());
        assert!(resume(3)?.is_none());
        assert!(resume(1)?.is_some());

        // Nothing runs for this one, so it doesn't have to be kept.
        pool.remove_ended_sessions().await;
        assert!(resume(1)?.is_none());
        pool.stop().await;
        assert!(connect(0).is_err());
        Ok(())
    }
}
