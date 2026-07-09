# Watch streaming RPC Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add a server-streaming `Watch` RPC and `machinectl watch <Type>` that stream resource create/update/destroy events over the existing mTLS API, reusing the resource store's `State::watch()` broadcast.

**Architecture:** A new `Watch` RPC on `MachineService` returns a server stream. The producer subscribes to the store broadcast *first*, emits a `CREATED` snapshot of current matching resources, then forwards live `Created/Updated/Destroyed` events — skipping the subscribe↔snapshot overlap by resource `version`, and re-snapshotting on broadcast lag. `machinectl watch` consumes the stream and prints one line per event.

**Tech Stack:** Rust, tonic (gRPC, server streaming), prost, tokio (broadcast + mpsc), `tokio-stream` (`ReceiverStream`).

## Global Constraints

- Reuse existing types: `ResourceEntry` / `KeyValue` (proto), `mapping::resource_to_fields`, `mapping::parse_resource_type`.
- `State` is `#[derive(Clone)]` (Arc-backed); clone it into the producer task.
- Resource identity is `(metadata.namespace, metadata.id)` — there is **no** separate `name` field; `id` is the name.
- `metadata.version: u64` is monotonic per resource; use it for overlap dedup.
- `namespace = ""` in a `WatchRequest` means **all namespaces**; a non-empty `type` is **required** (empty/unknown → `Status::invalid_argument`).
- No `ci/Dockerfile` change → normal CI (no two-phase). Root-free tests only; no boot-test required.
- Commit style: end every commit message with `Co-Authored-By: Claude Opus 4.8 (1M context) <noreply@anthropic.com>`.
- Run `cargo fmt --all` and `cargo test --workspace` before each commit (proto/trait changes ripple workspace-wide).

---

### Task 1: Proto Watch RPC + store `list_by_type` + shared entry helper (compiling stub)

Adds the wire contract, the store capability the snapshot needs, and a shared object→entry helper (DRY with `list_resources`). Leaves `watch` as an explicit `unimplemented` stub so the workspace compiles; Task 2 fills the real producer.

**Files:**
- Modify: `crates/apiserver/proto/machine.proto`
- Modify: `crates/apiserver/Cargo.toml` (add `tokio-stream`)
- Modify: `crates/runtime-core/src/state.rs` (add `list_by_type`)
- Modify: `crates/apiserver/src/mapping.rs` (add `object_to_entry`)
- Modify: `crates/apiserver/src/service.rs` (import, refactor `list_resources`, stub `watch`)

**Interfaces:**
- Produces: `State::list_by_type(&self, typ: ResourceType) -> Vec<ResourceObject>` (all namespaces).
- Produces: `mapping::object_to_entry(obj: &ResourceObject) -> crate::pb::ResourceEntry`.
- Produces (proto/generated): `pb::WatchRequest { namespace: String, r#type: String }`, `pb::WatchEvent { kind: i32, entry: Option<pb::ResourceEntry> }`, `pb::WatchEventKind` (`Created=0, Updated=1, Destroyed=2`), and the trait method `watch` with associated type `WatchStream`.

- [ ] **Step 1: Write the failing test for `list_by_type`**

In `crates/runtime-core/src/state.rs` tests module, add:

```rust
#[test]
fn list_by_type_spans_all_namespaces() {
    use machined_resources::{Resource, ServiceState, ServiceStatusSpec, ResourceObject, ResourceType};
    let state = State::new();
    let mk = |ns: &str, id: &str| ResourceObject::new(
        ns, id,
        Resource::ServiceStatus(ServiceStatusSpec {
            service_id: id.into(),
            state: ServiceState::Running,
            healthy: true,
            last_message: "ok".into(),
        }),
    );
    state.create(mk("runtime", "a")).unwrap();
    state.create(mk("block", "b")).unwrap();
    let all = state.list_by_type(ResourceType::ServiceStatus);
    assert_eq!(all.len(), 2);
    // list() still filters by namespace
    assert_eq!(state.list("runtime", ResourceType::ServiceStatus).len(), 1);
}
```

(If `ResourceObject::new` / `create` signatures differ, match the existing `list_filters_by_namespace_and_type` test in the same file.)

- [ ] **Step 2: Run it, verify it fails**

Run: `cargo test -p machined-runtime-core list_by_type_spans_all_namespaces`
Expected: FAIL — `no method named list_by_type`.

- [ ] **Step 3: Implement `list_by_type`**

In `crates/runtime-core/src/state.rs`, right after `list`:

```rust
    /// List all resources of a type across every namespace.
    pub fn list_by_type(&self, typ: ResourceType) -> Vec<ResourceObject> {
        let inner = self.inner.lock().unwrap();
        inner
            .objects
            .values()
            .filter(|o| o.metadata.typ == typ)
            .cloned()
            .collect()
    }
```

- [ ] **Step 4: Run it, verify it passes**

Run: `cargo test -p machined-runtime-core list_by_type_spans_all_namespaces`
Expected: PASS.

- [ ] **Step 5: Add the proto contract**

In `crates/apiserver/proto/machine.proto`, add the RPC inside `service MachineService`:

```proto
  rpc Watch(WatchRequest) returns (stream WatchEvent);
```

and, after the existing messages:

```proto
message WatchRequest {
  string namespace = 1;   // "" = all namespaces
  string type = 2;        // required
}
enum WatchEventKind {
  CREATED = 0;
  UPDATED = 1;
  DESTROYED = 2;
}
message WatchEvent {
  WatchEventKind kind = 1;
  ResourceEntry entry = 2;
}
```

- [ ] **Step 6: Add the `tokio-stream` dependency**

In `crates/apiserver/Cargo.toml` `[dependencies]`:

```toml
tokio-stream = { workspace = true }
```

- [ ] **Step 7: Add `object_to_entry` and refactor `list_resources` (DRY)**

In `crates/apiserver/src/mapping.rs`, add (adjust imports for `crate::pb`):

```rust
/// Render a stored object as the wire `ResourceEntry` (id + flattened fields).
pub fn object_to_entry(obj: &machined_resources::ResourceObject) -> crate::pb::ResourceEntry {
    let fields = resource_to_fields(&obj.spec)
        .into_iter()
        .map(|(key, value)| crate::pb::KeyValue { key, value })
        .collect();
    crate::pb::ResourceEntry {
        id: obj.metadata.id.clone(),
        fields,
    }
}
```

Then in `crates/apiserver/src/service.rs` `list_resources`, replace the inline `.map(|obj| { ... })` closure body with:

```rust
        let entries = self
            .state
            .list(&r.namespace, typ)
            .iter()
            .map(crate::mapping::object_to_entry)
            .collect();
```

- [ ] **Step 8: Add the compiling `watch` stub + `WatchStream` type**

In `crates/apiserver/src/service.rs`, extend imports:

```rust
use std::pin::Pin;
use tokio_stream::Stream;
use crate::pb::{WatchEvent, WatchRequest};
```

Inside `impl MachineService for Machine`, add:

```rust
    type WatchStream = Pin<Box<dyn Stream<Item = Result<WatchEvent, Status>> + Send>>;

    async fn watch(
        &self,
        _req: Request<WatchRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        Err(Status::unimplemented("watch: implemented in Task 2"))
    }
```

- [ ] **Step 9: Build the whole workspace**

Run: `cargo build --workspace`
Expected: compiles (the generated `MachineService` trait now has `watch` + `WatchStream`, both satisfied by the stub). Fix any missing-method errors in other `MachineService` impls if the trait is implemented elsewhere (search `impl MachineService`).

- [ ] **Step 10: fmt + workspace tests + commit**

```bash
cargo fmt --all
cargo test --workspace
git add crates/apiserver/proto/machine.proto crates/apiserver/Cargo.toml Cargo.lock \
        crates/runtime-core/src/state.rs crates/apiserver/src/mapping.rs crates/apiserver/src/service.rs
git commit -m "feat(api): Watch RPC contract + store list_by_type + object_to_entry

Adds the Watch server-streaming RPC + messages, State::list_by_type (all
namespaces), and a shared object_to_entry helper (list_resources reuses it).
watch is a compiling unimplemented stub; the producer lands in the next commit.

Co-Authored-By: Claude Opus 4.8 (1M context) <noreply@anthropic.com>"
```

---

### Task 2: Watch producer — snapshot-then-live, gap-free, lag-resync

Replaces the stub with the real streaming producer and its pure helpers, fully tested against a real `State`.

**Files:**
- Modify: `crates/apiserver/src/service.rs` (real `watch` + producer + helpers + tests)

**Interfaces:**
- Consumes: `State::watch()`, `State::list_by_type`, `mapping::object_to_entry`, `mapping::parse_resource_type`, `pb::{WatchEvent, WatchEventKind, WatchRequest}`, `machined_runtime_core::{Event, EventKind}`.
- Produces: `fn proto_kind(k: EventKind) -> WatchEventKind`; `fn ev_matches(ev: &Event, ns: &str, typ: ResourceType) -> bool`; the working `watch` stream.

- [ ] **Step 1: Write failing unit tests for the pure helpers**

In `crates/apiserver/src/service.rs` tests module (create one if absent, `#[cfg(test)] mod tests`):

```rust
#[test]
fn proto_kind_is_total() {
    use machined_runtime_core::EventKind;
    use crate::pb::WatchEventKind;
    assert_eq!(super::proto_kind(EventKind::Created), WatchEventKind::Created);
    assert_eq!(super::proto_kind(EventKind::Updated), WatchEventKind::Updated);
    assert_eq!(super::proto_kind(EventKind::Destroyed), WatchEventKind::Destroyed);
}

#[test]
fn ev_matches_filters_type_and_namespace() {
    use machined_resources::{Resource, ServiceState, ServiceStatusSpec, ResourceObject, ResourceType};
    use machined_runtime_core::{Event, EventKind};
    let obj = ResourceObject::new("runtime", "x",
        Resource::ServiceStatus(ServiceStatusSpec {
            service_id: "x".into(), state: ServiceState::Running,
            healthy: true, last_message: "ok".into() }));
    let ev = Event { kind: EventKind::Created, object: obj };
    assert!(super::ev_matches(&ev, "", ResourceType::ServiceStatus));       // all ns
    assert!(super::ev_matches(&ev, "runtime", ResourceType::ServiceStatus)); // exact ns
    assert!(!super::ev_matches(&ev, "block", ResourceType::ServiceStatus));  // wrong ns
    assert!(!super::ev_matches(&ev, "", ResourceType::PodStatus));           // wrong type
}
```

- [ ] **Step 2: Run them, verify they fail**

Run: `cargo test -p machined-apiserver proto_kind_is_total ev_matches_filters`
Expected: FAIL — `proto_kind` / `ev_matches` not found.

- [ ] **Step 3: Implement the helpers + producer, replace the stub**

In `crates/apiserver/src/service.rs`, add imports:

```rust
use std::collections::HashMap;
use tokio::sync::broadcast::error::RecvError;
use tokio_stream::wrappers::ReceiverStream;
use machined_resources::{ResourceObject, ResourceType};
use machined_runtime_core::{Event, EventKind};
use crate::pb::{WatchEvent, WatchEventKind};
```

Add free functions (module scope, below the `impl`):

```rust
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

/// Emit a CREATED snapshot of matching resources; return the version seen per key.
async fn emit_snapshot(
    state: &State,
    ns: &str,
    typ: ResourceType,
    tx: &mpsc::Sender<Result<WatchEvent, Status>>,
) -> HashMap<(String, String), u64> {
    let mut seen = HashMap::new();
    for obj in state.list_by_type(typ) {
        if !ns.is_empty() && obj.metadata.namespace != ns {
            continue;
        }
        seen.insert(
            (obj.metadata.namespace.clone(), obj.metadata.id.clone()),
            obj.metadata.version,
        );
        let _ = tx.send(Ok(to_watch_event(EventKind::Created, &obj))).await;
    }
    seen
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
    let mut seen = emit_snapshot(&state, &ns, typ, &tx).await;
    loop {
        match rx.recv().await {
            Ok(ev) => {
                if !ev_matches(&ev, &ns, typ) {
                    continue;
                }
                let key = (
                    ev.object.metadata.namespace.clone(),
                    ev.object.metadata.id.clone(),
                );
                let v = ev.object.metadata.version;
                if let Some(&sv) = seen.get(&key) {
                    if v <= sv {
                        continue; // already reflected in the snapshot / an earlier emit
                    }
                }
                if ev.kind == EventKind::Destroyed {
                    seen.remove(&key);
                } else {
                    seen.insert(key, v);
                }
                if tx.send(Ok(to_watch_event(ev.kind, &ev.object))).await.is_err() {
                    return; // client gone
                }
            }
            Err(RecvError::Lagged(n)) => {
                tracing::warn!("watch stream lagged by {n}; re-snapshotting");
                seen = emit_snapshot(&state, &ns, typ, &tx).await;
            }
            Err(RecvError::Closed) => return,
        }
    }
}
```

Replace the Task 1 stub `watch` body with:

```rust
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
```

- [ ] **Step 4: Run the helper tests, verify they pass**

Run: `cargo test -p machined-apiserver proto_kind_is_total ev_matches_filters`
Expected: PASS.

- [ ] **Step 5: Write the failing producer integration test**

Add to the same tests module. It drives `produce_watch` directly (no gRPC transport needed) through an `mpsc` channel:

```rust
#[tokio::test]
async fn snapshot_then_live_no_dupe_and_destroy() {
    use machined_resources::{Resource, ServiceState, ServiceStatusSpec, ResourceObject, ResourceType};
    use tokio::sync::mpsc;

    let state = State::new();
    let mk = |id: &str, msg: &str| ResourceObject::new("runtime", id,
        Resource::ServiceStatus(ServiceStatusSpec {
            service_id: id.into(), state: ServiceState::Running,
            healthy: true, last_message: msg.into() }));

    // Pre-existing resource → must appear in the snapshot exactly once.
    state.create(mk("a", "v1")).unwrap();

    let (tx, mut rx) = mpsc::channel(64);
    let st = state.clone();
    let h = tokio::spawn(super::produce_watch(st, String::new(), ResourceType::ServiceStatus, tx));

    // First message = snapshot CREATED for "a".
    let e0 = rx.recv().await.unwrap().unwrap();
    assert_eq!(e0.kind, crate::pb::WatchEventKind::Created as i32);
    assert_eq!(e0.entry.unwrap().id, "a");

    // Live: update "a", create "b", destroy "b".
    let key_a = state.list("runtime", ResourceType::ServiceStatus)[0].metadata.key();
    state.update(&key_a, 1, Resource::ServiceStatus(ServiceStatusSpec {
        service_id: "a".into(), state: ServiceState::Running, healthy: true, last_message: "v2".into() })).unwrap();
    state.create(mk("b", "b1")).unwrap();
    let key_b = state.list("runtime", ResourceType::ServiceStatus).iter()
        .find(|o| o.metadata.id == "b").unwrap().metadata.key();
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
```

Adjust `state.update` / `state.destroy` / `metadata.key()` names to the real store API if they differ (check `state.rs`; `update` takes `(&Key, expected_version, Resource)`, destroy is the store's removal method — grep for `pub fn destroy`/`remove`/`delete`).

- [ ] **Step 6: Run it, verify it passes**

Run: `cargo test -p machined-apiserver snapshot_then_live_no_dupe_and_destroy`
Expected: PASS. If a duplicate `CREATED a` appears, the version-skip guard is wrong — verify the snapshot records `metadata.version` and the guard is `v <= sv`.

- [ ] **Step 7: fmt + workspace tests + commit**

```bash
cargo fmt --all
cargo test --workspace
git add crates/apiserver/src/service.rs
git commit -m "feat(api): Watch producer — snapshot-then-live, gap-free, lag-resync

Subscribe-first + CREATED snapshot + version-skip dedup of the overlap, live
Created/Updated/Destroyed forwarding filtered by type/namespace, and a
re-snapshot on broadcast Lagged. Streamed via ReceiverStream.

Co-Authored-By: Claude Opus 4.8 (1M context) <noreply@anthropic.com>"
```

---

### Task 3: `machinectl watch` subcommand

Client-side: a new subcommand that opens the stream and prints one line per event, reusing the `Get` field rendering.

**Files:**
- Modify: `crates/machinectl/src/main.rs`

**Interfaces:**
- Consumes: `MachineServiceClient::watch`, `pb::{WatchRequest, WatchEvent, WatchEventKind}`.
- Produces: `fn watch_line(kind: WatchEventKind, e: &pb::ResourceEntry) -> String` (pure, unit-tested).

- [ ] **Step 1: Write the failing renderer test**

In `crates/machinectl/src/main.rs`, add a `#[cfg(test)] mod tests`:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::pb::{KeyValue, ResourceEntry, WatchEventKind};

    #[test]
    fn watch_line_renders_kind_id_fields() {
        let e = ResourceEntry {
            id: "containerd".into(),
            fields: vec![
                KeyValue { key: "state".into(), value: "Running".into() },
                KeyValue { key: "healthy".into(), value: "true".into() },
            ],
        };
        assert_eq!(
            watch_line(WatchEventKind::Updated, &e),
            "UPDATED\tcontainerd\tstate=Running healthy=true"
        );
        // DESTROYED with fields still renders them.
        assert_eq!(
            watch_line(WatchEventKind::Destroyed, &ResourceEntry { id: "x".into(), fields: vec![] }),
            "DESTROYED\tx\t"
        );
    }
}
```

(Confirm the `pb` module path in `machinectl` — it may be `crate::pb` or a `mod` alias; match how `ListResourcesRequest` is imported at the top of `main.rs`.)

- [ ] **Step 2: Run it, verify it fails**

Run: `cargo test -p machinectl watch_line_renders`
Expected: FAIL — `watch_line` not found.

- [ ] **Step 3: Implement `watch_line`**

In `crates/machinectl/src/main.rs` (module scope):

```rust
fn watch_line(kind: crate::pb::WatchEventKind, e: &crate::pb::ResourceEntry) -> String {
    let k = match kind {
        crate::pb::WatchEventKind::Created => "CREATED",
        crate::pb::WatchEventKind::Updated => "UPDATED",
        crate::pb::WatchEventKind::Destroyed => "DESTROYED",
    };
    let fields = e
        .fields
        .iter()
        .map(|kv| format!("{}={}", kv.key, kv.value))
        .collect::<Vec<_>>()
        .join(" ");
    format!("{k}\t{}\t{fields}", e.id)
}
```

- [ ] **Step 4: Run it, verify it passes**

Run: `cargo test -p machinectl watch_line_renders`
Expected: PASS.

- [ ] **Step 5: Add the `Watch` subcommand + wiring**

In the `enum Command`, add (match the derive style of the existing `Get` variant):

```rust
    /// Stream resource changes (snapshot, then live).
    Watch {
        /// Resource type (e.g. ServiceStatus).
        resource_type: String,
        /// Namespace filter; omit to watch all namespaces.
        #[arg(long)]
        namespace: Option<String>,
    },
```

In the `match cli.command` block, add an arm (import `WatchRequest`, `WatchEventKind` alongside the existing `pb` imports):

```rust
        Command::Watch {
            resource_type,
            namespace,
        } => {
            let mut stream = client
                .watch(WatchRequest {
                    namespace: namespace.unwrap_or_default(),
                    r#type: resource_type,
                })
                .await?
                .into_inner();
            while let Some(ev) = stream.message().await? {
                let kind = WatchEventKind::try_from(ev.kind).unwrap_or(WatchEventKind::Updated);
                if let Some(entry) = ev.entry {
                    println!("{}", watch_line(kind, &entry));
                }
            }
        }
```

- [ ] **Step 6: Build + verify the CLI parses**

```bash
cargo build -p machinectl
```
Expected: compiles. (No live server here; behavior is covered by the apiserver tests + the renderer unit test.)

- [ ] **Step 7: fmt + workspace tests + commit**

```bash
cargo fmt --all
cargo test --workspace
git add crates/machinectl/src/main.rs
git commit -m "feat(machinectl): watch <Type> subcommand streams resource changes

Opens the Watch stream and prints one KIND\\tid\\tfields line per event,
reusing the Get field rendering. --namespace narrows; omitted = all.

Co-Authored-By: Claude Opus 4.8 (1M context) <noreply@anthropic.com>"
```

---

## Notes for the implementer

- **Store API names (verified):** `State::create(ResourceObject)`, `State::update(&Key, expected_version: u64, Resource)`, `State::destroy(&Key, expected_version: u64)`, `Metadata::key() -> Key`. `create()` sets `version = 1`; `update()` bumps it. Use these exactly.
- **`pb` module:** apiserver exposes generated code as `crate::pb` (see `service.rs`). machinectl imports specific types at the top of `main.rs`; follow that pattern for `WatchRequest`/`WatchEventKind`.
- **Other `MachineService` impls:** if `impl MachineService` exists outside `service.rs` (e.g. a test/fake in `crates/machined`), the new `watch` + `WatchStream` associated type must be added there too or the workspace won't compile. Grep `impl MachineService` before Task 1 Step 9.
- Do **not** add a boot-test; this milestone is API-level and fully covered by fake-store tests.
