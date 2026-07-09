# machined-rs Watch streaming RPC — design

**Date:** 2026-07-09
**Status:** approved
**Builds on:** v0.1.0 (`main`). First streaming RPC on `MachineService`.

## Goal

Add a server-streaming `Watch` RPC and `machinectl watch <Type>` so an operator
can observe resource changes live over the existing mTLS API — the equivalent of
Talos's COSI `get --watch`. It reuses the resource store's existing change
broadcast (`State::watch()`), so this is plumbing on an existing backbone, not a
new subsystem.

### Prior art (Talos)

Talos keeps three independent streaming surfaces: **Watch** (COSI resource
create/update/delete, backed by the resource store), **Events** (a heavyweight
sequence-numbered lifecycle bus with a persistent ring buffer and resumable
`tail_events`/`tail_id`), and **Logs** (per-service circular log buffers). Our
`State::watch()` maps directly onto Talos's **Watch**. This milestone builds only
that. The lifecycle **Events bus** and service **Logs** are explicit non-goals.

## Non-goals (deferred)

- Service **Logs** streaming (needs new supervisor stdout/stderr capture infra — its own milestone).
- Talos's sequence-ID lifecycle **Events bus** (ring buffer, resumable tail) — YAGNI for now.
- Watching multiple resource types in one stream (type is required, one type per stream).
- Resume-after-disconnect tokens / cursors. A dropped client reconnects and re-snapshots.

## API (`crates/apiserver/proto/machine.proto`)

```proto
service MachineService {
  // ... existing unary RPCs ...
  rpc Watch(WatchRequest) returns (stream WatchEvent);
}

message WatchRequest {
  string namespace = 1;   // "" = all namespaces
  string type = 2;        // required; resource type name (same vocabulary as ListResources)
}

enum WatchEventKind {
  CREATED = 0;
  UPDATED = 1;
  DESTROYED = 2;
}

message WatchEvent {
  WatchEventKind kind = 1;
  ResourceEntry entry = 2;   // reuses the existing ResourceEntry { id, repeated KeyValue fields }
}
```

`WatchRequest` mirrors `ListResourcesRequest` (namespace + type) so the filter
vocabulary and the `parse_resource_type` mapping are shared. `WatchEvent` reuses
`ResourceEntry`/`KeyValue`, so the field rendering is identical to `ListResources`.

An empty/unparseable `type` is an `InvalidArgument` status (type is required).

## Server (`crates/apiserver/src/service.rs`)

`Watch` returns a server stream built so no change is missed between the initial
snapshot and the live tail, and duplicates from that overlap are dropped:

1. **Subscribe first:** `let mut rx = state.watch();` — obtain the broadcast
   receiver *before* listing, so any change concurrent with the snapshot is
   captured in `rx`.
2. **Snapshot:** `let snapshot = state.list(&ns, typ);`. For each object, emit a
   `WatchEvent { CREATED, entry }` and record `metadata.version` keyed by the
   object's `(namespace, name)`.
3. **Live tail:** loop on `rx.recv()`:
   - **Filter:** keep only events whose `resource_type() == typ` and, when `ns`
     is non-empty, whose `namespace() == ns`.
   - **Dedup the overlap:** skip any event whose `(key, version)` is `<=` the
     version recorded for that key in the snapshot. A later `Updated`
     (higher version) or a `Destroyed` passes through. Update the recorded
     version as live events flow so the guard stays correct.
   - **Map:** `EventKind::Created|Updated|Destroyed` → `CREATED|UPDATED|DESTROYED`,
     `mapping::resource_to_fields` → `ResourceEntry`, send downstream.
   - **`RecvError::Lagged(n)`:** the client fell behind the 1024-slot broadcast.
     Recover exactly as controllers do — re-list, re-emit the snapshot (as
     `CREATED`), reset the recorded versions, and resume the tail. Logged at warn.
   - **`RecvError::Closed`:** the store is gone (shutdown) — end the stream cleanly.

The stream is surfaced as a tonic response via an `mpsc` channel +
`tokio_stream::wrappers::ReceiverStream` (or `async_stream`), whichever fits the
existing service style. If the client disconnects, the send half errors and the
producer task exits (dropping `rx`).

mTLS already authenticates and authorizes every RPC at the transport/interceptor
layer; `Watch` inherits it unchanged.

## machinectl (`crates/machinectl/src/main.rs`)

New subcommand:

```
machinectl watch <Type> [--namespace <ns>]
```

- Connects with the existing `connect()` mTLS client.
- Calls `Watch`, then consumes the response stream, printing one line per event:

  ```
  CREATED     <id>   field=val field=val …
  UPDATED     <id>   field=val field=val …
  DESTROYED   <id>
  ```

  The kind is a fixed-width prefix; the `<id> field=val …` tail reuses the exact
  rendering `Get` already uses for a `ResourceEntry`. `DESTROYED` may carry the
  pre-removal fields (the broadcast includes the last-known object) — render them
  the same way.
- Runs until the server closes the stream or the user interrupts (Ctrl-C). A
  stream error prints a diagnostic and exits non-zero.

## Testing

Root-free, against the fake/in-memory store:

- **Unit (server helpers):**
  - filter match by type and by namespace (empty ns = all).
  - version-skip dedup: a snapshot at version *v* suppresses a buffered event at
    version `<= v` for the same key; lets `> v` through.
  - `EventKind` → `WatchEventKind` mapping is total.
- **Server integration:** with a real `State`, subscribe via `Watch`, then
  `create`/`update`/`destroy` resources and assert: snapshot emitted first as
  `CREATED`, then live `UPDATED`/`DESTROYED` in order, no duplicate for the
  create that raced the snapshot, and a forced `Lagged` triggers a re-snapshot.
- **machinectl:** the per-kind line rendering (pure formatting function), incl.
  `DESTROYED` with fields.

No new boot-test is required — this is an API-level feature fully exercised by the
fake store. Optionally, extend an existing boot-test to `machinectl watch
ServiceStatus` and assert one live event; decide at plan time (keep the core
milestone boot-test-free).

## Files touched

- `crates/apiserver/proto/machine.proto` — `Watch` RPC + messages.
- `crates/apiserver/src/service.rs` — `watch` streaming impl + helpers.
- `crates/apiserver/src/mapping.rs` — reused as-is (possibly a small shared
  `object_to_entry` helper if `list_resources` and `watch` can share it).
- `crates/machinectl/src/main.rs` — `watch` subcommand + line renderer.
- Tests colocated in the above crates.

## Rollout

Pure additive API change (new RPC, new subcommand). No image, imager, or boot
changes. Lands behind the normal `check` + full suite gate; no `ci/Dockerfile`
change, so no two-phase CI. Merges to `main` after review.
