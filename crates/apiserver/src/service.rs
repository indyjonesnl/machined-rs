//! `MachineService` gRPC implementation over the COSI store.

use std::collections::HashMap;
use std::pin::Pin;

use machined_resources::{ResourceObject, ResourceType};
use machined_runtime_core::{Event, EventKind, State};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::Stream;
use tonic::{Request, Response, Status};

use crate::pb::machine_service_server::MachineService;
use crate::pb::{
    Empty, ListResourcesRequest, ListResourcesResponse, UpgradeRequest, VersionResponse,
    WatchEvent, WatchEventKind, WatchRequest,
};

/// A node lifecycle action requested via the API, handed to the daemon main loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeAction {
    Reboot,
    Shutdown,
    Reset,
    Upgrade { url: String, sha256: String },
}

/// gRPC service backed by the resource store.
pub struct Machine {
    state: State,
    version: String,
    image_id: String,
    actions: mpsc::Sender<NodeAction>,
}

impl Machine {
    pub fn new(
        state: State,
        version: impl Into<String>,
        image_id: impl Into<String>,
        actions: mpsc::Sender<NodeAction>,
    ) -> Self {
        Self {
            state,
            version: version.into(),
            image_id: image_id.into(),
            actions,
        }
    }
}

#[tonic::async_trait]
impl MachineService for Machine {
    async fn version(&self, _req: Request<Empty>) -> Result<Response<VersionResponse>, Status> {
        Ok(Response::new(VersionResponse {
            version: self.version.clone(),
            image_id: self.image_id.clone(),
        }))
    }

    async fn list_resources(
        &self,
        req: Request<ListResourcesRequest>,
    ) -> Result<Response<ListResourcesResponse>, Status> {
        let r = req.into_inner();
        let typ = crate::mapping::parse_resource_type(&r.r#type).ok_or_else(|| {
            Status::invalid_argument(format!("unknown resource type: {}", r.r#type))
        })?;
        let entries = self
            .state
            .list(&r.namespace, typ)
            .iter()
            .map(crate::mapping::object_to_entry)
            .collect();
        Ok(Response::new(ListResourcesResponse { entries }))
    }

    async fn reboot(&self, _req: Request<Empty>) -> Result<Response<Empty>, Status> {
        tracing::info!("reboot requested via API");
        self.actions
            .send(NodeAction::Reboot)
            .await
            .map_err(|_| Status::unavailable("daemon is shutting down"))?;
        Ok(Response::new(Empty {}))
    }

    async fn shutdown(&self, _req: Request<Empty>) -> Result<Response<Empty>, Status> {
        tracing::info!("shutdown requested via API");
        self.actions
            .send(NodeAction::Shutdown)
            .await
            .map_err(|_| Status::unavailable("daemon is shutting down"))?;
        Ok(Response::new(Empty {}))
    }

    async fn reset(&self, _req: Request<Empty>) -> Result<Response<Empty>, Status> {
        tracing::info!("reset requested via API");
        self.actions
            .send(NodeAction::Reset)
            .await
            .map_err(|_| Status::unavailable("daemon is shutting down"))?;
        Ok(Response::new(Empty {}))
    }

    async fn upgrade(&self, req: Request<UpgradeRequest>) -> Result<Response<Empty>, Status> {
        let r = req.into_inner();
        tracing::info!(url = %r.url, "upgrade requested via API");
        self.actions
            .send(NodeAction::Upgrade {
                url: r.url,
                sha256: r.sha256,
            })
            .await
            .map_err(|_| Status::unavailable("daemon is shutting down"))?;
        Ok(Response::new(Empty {}))
    }

    type WatchStream = Pin<Box<dyn Stream<Item = Result<WatchEvent, Status>> + Send>>;

    async fn watch(
        &self,
        req: Request<WatchRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        let r = req.into_inner();
        let typ = crate::mapping::parse_resource_type(&r.r#type).ok_or_else(|| {
            Status::invalid_argument(format!("unknown resource type: {}", r.r#type))
        })?;
        let (tx, rx) = mpsc::channel(128);
        let state = self.state.clone();
        tokio::spawn(produce_watch(state, r.namespace, typ, tx));
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}

fn proto_kind(k: EventKind) -> WatchEventKind {
    match k {
        EventKind::Created => WatchEventKind::Created,
        EventKind::Updated => WatchEventKind::Updated,
        EventKind::Destroyed => WatchEventKind::Destroyed,
    }
}

fn ev_matches(ev: &Event, ns: &str, typ: ResourceType) -> bool {
    ev.resource_type() == typ && (ns.is_empty() || ev.namespace() == ns)
}

fn to_watch_event(kind: EventKind, obj: &ResourceObject) -> WatchEvent {
    WatchEvent {
        kind: proto_kind(kind) as i32,
        entry: Some(crate::mapping::object_to_entry(obj)),
    }
}

/// Emit a CREATED snapshot of matching resources; return the version seen per
/// key, or `None` if the client disconnected mid-snapshot (send failed).
async fn emit_snapshot(
    state: &State,
    ns: &str,
    typ: ResourceType,
    tx: &mpsc::Sender<Result<WatchEvent, Status>>,
) -> Option<HashMap<(String, String), u64>> {
    let mut seen = HashMap::new();
    // Empty ns = all namespaces (list_by_type); otherwise let the store filter.
    let objs = if ns.is_empty() {
        state.list_by_type(typ)
    } else {
        state.list(ns, typ)
    };
    for obj in objs {
        seen.insert(
            (obj.metadata.namespace.clone(), obj.metadata.id.clone()),
            obj.metadata.version,
        );
        if tx
            .send(Ok(to_watch_event(EventKind::Created, &obj)))
            .await
            .is_err()
        {
            return None; // client gone
        }
    }
    Some(seen)
}

/// Decide whether a live event should be emitted, updating `seen` accordingly.
///
/// `Destroyed` always emits (and clears the key from `seen`): `destroy()`
/// does not bump `version`, so a Destroyed event carries the same version
/// last recorded for this key — the version-skip guard below would wrongly
/// treat it as already reflected by the snapshot, but removal is always new
/// information. `Created`/`Updated` are suppressed if their version is `<=`
/// the last recorded version for the key (already reflected in the snapshot
/// or an earlier emit), otherwise `seen` is updated and the event emits.
fn decide(seen: &mut HashMap<(String, String), u64>, ev: &Event) -> bool {
    let key = (
        ev.object.metadata.namespace.clone(),
        ev.object.metadata.id.clone(),
    );
    if ev.kind == EventKind::Destroyed {
        seen.remove(&key);
        return true;
    }
    let v = ev.object.metadata.version;
    if let Some(&sv) = seen.get(&key) {
        if v <= sv {
            return false; // already reflected in the snapshot / an earlier emit
        }
    }
    seen.insert(key, v);
    true
}

async fn produce_watch(
    state: State,
    ns: String,
    typ: ResourceType,
    tx: mpsc::Sender<Result<WatchEvent, Status>>,
) {
    // Subscribe BEFORE listing so a change concurrent with the snapshot is
    // captured in `rx` and (deduped by version) not lost.
    let mut rx = state.watch();
    let Some(mut seen) = emit_snapshot(&state, &ns, typ, &tx).await else {
        return; // client gone
    };
    loop {
        // Race the next change against the client hanging up, so a disconnect
        // is noticed promptly even when no matching events are flowing (rather
        // than lingering until the next event lets `tx.send` observe the close).
        let recv = tokio::select! {
            _ = tx.closed() => return, // client gone
            r = rx.recv() => r,
        };
        match recv {
            Ok(ev) => {
                if !ev_matches(&ev, &ns, typ) {
                    continue;
                }
                if !decide(&mut seen, &ev) {
                    continue;
                }
                if tx
                    .send(Ok(to_watch_event(ev.kind, &ev.object)))
                    .await
                    .is_err()
                {
                    return; // client gone
                }
            }
            Err(RecvError::Lagged(n)) => {
                tracing::warn!("watch stream lagged by {n}; re-snapshotting");
                let Some(new_seen) = emit_snapshot(&state, &ns, typ, &tx).await else {
                    return; // client gone
                };
                seen = new_seen;
            }
            Err(RecvError::Closed) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn proto_kind_is_total() {
        use crate::pb::WatchEventKind;
        use machined_runtime_core::EventKind;
        assert_eq!(
            super::proto_kind(EventKind::Created),
            WatchEventKind::Created
        );
        assert_eq!(
            super::proto_kind(EventKind::Updated),
            WatchEventKind::Updated
        );
        assert_eq!(
            super::proto_kind(EventKind::Destroyed),
            WatchEventKind::Destroyed
        );
    }

    #[test]
    fn ev_matches_filters_type_and_namespace() {
        use machined_resources::{
            Resource, ResourceObject, ResourceType, ServiceState, ServiceStatusSpec,
        };
        use machined_runtime_core::{Event, EventKind};
        let obj = ResourceObject::new(
            "runtime",
            "x",
            Resource::ServiceStatus(ServiceStatusSpec {
                service_id: "x".into(),
                state: ServiceState::Running,
                healthy: true,
                last_message: "ok".into(),
            }),
        );
        let ev = Event {
            kind: EventKind::Created,
            object: obj,
        };
        assert!(super::ev_matches(&ev, "", ResourceType::ServiceStatus)); // all ns
        assert!(super::ev_matches(
            &ev,
            "runtime",
            ResourceType::ServiceStatus
        )); // exact ns
        assert!(!super::ev_matches(
            &ev,
            "block",
            ResourceType::ServiceStatus
        )); // wrong ns
        assert!(!super::ev_matches(&ev, "", ResourceType::PodStatus)); // wrong type
    }

    #[test]
    fn decide_suppresses_stale_and_exempts_destroyed() {
        use machined_resources::{Resource, ResourceObject, ServiceState, ServiceStatusSpec};
        use machined_runtime_core::{Event, EventKind};
        use std::collections::HashMap;

        let mk_ev = |kind: EventKind, id: &str, version: u64| {
            let mut obj = ResourceObject::new(
                "runtime",
                id,
                Resource::ServiceStatus(ServiceStatusSpec {
                    service_id: id.into(),
                    state: ServiceState::Running,
                    healthy: true,
                    last_message: "m".into(),
                }),
            );
            obj.metadata.version = version;
            Event { kind, object: obj }
        };

        let key = ("runtime".to_string(), "a".to_string());
        let mut seen: HashMap<(String, String), u64> = HashMap::new();
        seen.insert(key.clone(), 2);

        // Stale Updated at the recorded version → suppressed, seen unchanged.
        let ev_stale = mk_ev(EventKind::Updated, "a", 2);
        assert!(!super::decide(&mut seen, &ev_stale));
        assert_eq!(seen.get(&key), Some(&2));

        // Newer Updated → emitted, seen bumped.
        let ev_new = mk_ev(EventKind::Updated, "a", 3);
        assert!(super::decide(&mut seen, &ev_new));
        assert_eq!(seen.get(&key), Some(&3));

        // Destroyed at a version <= recorded → always emitted AND removes the key.
        seen.insert(key.clone(), 2);
        let ev_destroy = mk_ev(EventKind::Destroyed, "a", 2);
        assert!(super::decide(&mut seen, &ev_destroy));
        assert_eq!(seen.get(&key), None);

        // Created for a brand-new key → emitted and inserted.
        let key_new = ("runtime".to_string(), "b".to_string());
        let ev_created = mk_ev(EventKind::Created, "b", 1);
        assert!(!seen.contains_key(&key_new));
        assert!(super::decide(&mut seen, &ev_created));
        assert_eq!(seen.get(&key_new), Some(&1));
    }

    #[tokio::test]
    async fn snapshot_then_live_no_dupe_and_destroy() {
        use machined_resources::{
            Resource, ResourceObject, ResourceType, ServiceState, ServiceStatusSpec,
        };
        use machined_runtime_core::State;
        use tokio::sync::mpsc;

        let state = State::new();
        let mk = |id: &str, msg: &str| {
            ResourceObject::new(
                "runtime",
                id,
                Resource::ServiceStatus(ServiceStatusSpec {
                    service_id: id.into(),
                    state: ServiceState::Running,
                    healthy: true,
                    last_message: msg.into(),
                }),
            )
        };

        // Pre-existing resource → must appear in the snapshot exactly once.
        state.create(mk("a", "v1")).unwrap();

        let (tx, mut rx) = mpsc::channel(64);
        let st = state.clone();
        let h = tokio::spawn(super::produce_watch(
            st,
            String::new(),
            ResourceType::ServiceStatus,
            tx,
        ));

        // First message = snapshot CREATED for "a".
        let e0 = rx.recv().await.unwrap().unwrap();
        assert_eq!(e0.kind, crate::pb::WatchEventKind::Created as i32);
        assert_eq!(e0.entry.unwrap().id, "a");

        // Live: update "a", create "b", destroy "b".
        let key_a = state.list("runtime", ResourceType::ServiceStatus)[0]
            .metadata
            .key();
        state
            .update(
                &key_a,
                1,
                Resource::ServiceStatus(ServiceStatusSpec {
                    service_id: "a".into(),
                    state: ServiceState::Running,
                    healthy: true,
                    last_message: "v2".into(),
                }),
            )
            .unwrap();
        state.create(mk("b", "b1")).unwrap();
        let key_b = state
            .list("runtime", ResourceType::ServiceStatus)
            .iter()
            .find(|o| o.metadata.id == "b")
            .unwrap()
            .metadata
            .key();
        state.destroy(&key_b, 1).unwrap(); // create() sets version = 1

        // Expect: UPDATED a, CREATED b, DESTROYED b — in order, no duplicate CREATED a.
        let e1 = rx.recv().await.unwrap().unwrap();
        assert_eq!(e1.kind, crate::pb::WatchEventKind::Updated as i32);
        assert_eq!(e1.entry.unwrap().id, "a");
        let e2 = rx.recv().await.unwrap().unwrap();
        assert_eq!(e2.kind, crate::pb::WatchEventKind::Created as i32);
        assert_eq!(e2.entry.unwrap().id, "b");
        let e3 = rx.recv().await.unwrap().unwrap();
        assert_eq!(e3.kind, crate::pb::WatchEventKind::Destroyed as i32);
        assert_eq!(e3.entry.unwrap().id, "b");

        h.abort();
    }

    // A client that falls > the broadcast capacity behind gets a RecvError::Lagged;
    // the producer must recover by re-snapshotting the current store rather than
    // dropping events or ending the stream.
    #[tokio::test]
    async fn lagged_triggers_resnapshot() {
        use machined_resources::{
            Resource, ResourceObject, ResourceType, ServiceState, ServiceStatusSpec,
        };
        use machined_runtime_core::State;
        use tokio::sync::mpsc;

        let state = State::new();
        let mk = |id: String| {
            ResourceObject::new(
                "runtime",
                id.clone(),
                Resource::ServiceStatus(ServiceStatusSpec {
                    service_id: id,
                    state: ServiceState::Running,
                    healthy: true,
                    last_message: "x".into(),
                }),
            )
        };

        // Tiny output channel: once full, the producer stops draining its
        // broadcast receiver — that backpressure is how we force the lag below.
        let (tx, mut rx) = mpsc::channel(1);
        let st = state.clone();
        let h = tokio::spawn(super::produce_watch(
            st,
            String::new(),
            ResourceType::ServiceStatus,
            tx,
        ));

        // Let the producer subscribe and finish its (empty) initial snapshot,
        // then park on recv — all before any resource exists.
        tokio::task::yield_now().await;

        // Flood past the 1024-slot broadcast capacity while the producer is
        // parked and not draining (single-threaded test runtime: no await here
        // means it cannot run), so its next recv() returns RecvError::Lagged.
        let n = 1100;
        for i in 0..n {
            state.create(mk(format!("r{i}"))).unwrap();
        }

        // Draining unblocks the producer: it hits Lagged and re-snapshots the
        // current store — one CREATED per live resource. The stale buffered
        // creates that follow carry the version the re-snapshot already
        // recorded, so `decide` suppresses them (no duplicates).
        let mut created = 0;
        while created < n {
            let ev = rx.recv().await.unwrap().unwrap();
            assert_eq!(ev.kind, crate::pb::WatchEventKind::Created as i32);
            created += 1;
        }
        assert_eq!(
            created, n,
            "re-snapshot must emit one CREATED per current resource"
        );

        h.abort();
    }
}
