# Opinion: ActiveSlot / Rust–JS FFI conformance gates

**Verdict: conditionally sound architecture; not yet conformance-proven.** The recent implementation hardens generation-scoped configuration, scopes JS reference access to the owning environment/thread, avoids retaining long-lived `FunctionRef` values across generation retirement, and adds demand-driven SSE writes. Those are directionally correct. They do not establish the full boundary contract without deterministic cross-language fixtures and end-to-end cancellation tests.

> **Scope note.** The repository branch audited for this review did not contain the referenced `spec-draft.md`. The Gate A/B/C meanings below are therefore a proposed, explicit test contract inferred from the requested concerns and the implementation—not a claim about missing spec clauses. If the canonical spec defines different gate names or semantics, map these test IDs to it before treating this matrix as normative.

## 1. Gate model and pass criteria

| Gate                     | Boundary                                                      | Required invariant                                                                                                                                                                                                        | Pass condition                                                                                                                                                       |
| ------------------------ | ------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| A — FFI ownership        | Rust ↔ JS values, references, buffers, callbacks, promises    | Every JS handle is rooted while reachable from Rust; every N-API operation occurs on the owning live environment/thread; borrowed lifetimes do not escape their scope; copied bytes are independent of transient JS views | All A fixtures produce identical normalized outcomes in Rust and TypeScript; no invalid access, use-after-free, stale-env call, detached rejection, or data aliasing |
| B — ActiveSlot lifecycle | Active generation, leases, replacement, cancellation, timeout | A request observes one immutable generation/config snapshot; retirement waits for leases; cancellation/timeout/disconnect settle once; stale generations cannot mutate current state                                      | Every event schedule has one allowed terminal outcome and no cross-generation state bleed                                                                            |
| C — streaming            | PullSource / ReadableStream / HTTP response                   | Demand controls production; queued bytes remain within a declared bound; HEAD and cancellation stop source work; terminal/error paths release resources; timeout and disconnect races settle deterministically            | Observed byte high-water mark stays within budget, no post-cancel production, and one terminal result per stream                                                     |

A gate is **not** passed by a successful happy-path test alone. Each gate must pass its deterministic fixtures, stress profile, leak checks, and adapter parity checks. A skipped or unsupported fixture is reported as `UNSUPPORTED`, never silently counted as pass.

## 2. Language-independent conformance matrix

Use these outcome labels across both runners: `PASS`, `FAIL`, `UNSUPPORTED`, `SKIP_ENVIRONMENT`. Each case emits structured observations (see runner contract below).

### Gate A — FFI ownership and lifetime

| ID    | Scenario                                | Schedule / stimulus                                                                                            | Required assertion                                                                                          |
| ----- | --------------------------------------- | -------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| A-001 | Scoped borrow                           | Obtain JS value inside an environment scope; attempt to retain only a Rust borrow after scope exit             | Adapter rejects/does not compile; no widened lifetime is accepted as safe                                   |
| A-002 | Explicit root keeps value alive         | Create rooted reference, drop all JS-side strong locals, force GC repeatedly, then dereference on owner thread | Value remains reachable and callable until explicit unref                                                   |
| A-003 | Unroot after final owner                | Drop final Rust root, force GC, then attempt weak observation                                                  | Finalizer/weak ref may observe collection; no stale strong reference is used                                |
| A-004 | Clone/refcount balance                  | Clone root N times; drop clones in shuffled order; force GC after final drop                                   | Exactly one logical root per live owner; no early unroot and no leaked root                                 |
| A-005 | Off-thread Drop                         | Create root on JS thread; move/drop final Rust owner on worker thread                                          | No N-API call on worker; release is queued to owner thread; queue drains exactly once                       |
| A-006 | Environment shutdown before queued Drop | Queue release, shut down environment before drain, then drain/Drop                                             | Cleanup detects dead environment and performs no N-API call after teardown                                  |
| A-007 | Wrong environment                       | Pass a reference created by env X to env Y                                                                     | Deterministic environment-mismatch error; no dereference                                                    |
| A-008 | Wrong thread                            | Attempt dereference from non-owner thread                                                                      | Deterministic thread-affinity error; no N-API operation                                                     |
| A-009 | Byte view offset                        | Pass a Uint8Array/DataView with non-zero byteOffset and sentinel bytes before/after view                       | Copied bytes equal exactly the view window, not the backing buffer                                          |
| A-010 | Buffer copy independence                | Copy view into Rust-owned bytes; mutate/release source ArrayBuffer                                             | Rust bytes remain unchanged and valid                                                                       |
| A-011 | Promise rejection observed              | Return a rejected promise to a joining caller                                                                  | Caller receives the original rejection exactly once; no process-level unhandled rejection                   |
| A-012 | Abandoned promise                       | Explicitly detach a rejecting task                                                                             | Rejection reaches configured sink once; no unhandled-rejection event                                        |
| A-013 | Promise completion vs shutdown          | Promise settles while env shutdown begins                                                                      | Completion is either delivered before shutdown or rejected as environment-closed; never calls into dead env |
| A-014 | Callback reentrancy                     | JS callback synchronously re-enters Rust registration/dispatch                                                 | No RefCell/lock deadlock; generation and ownership invariants hold                                          |
| A-015 | Finalizer reentrancy                    | Finalizer runs while cleanup queue is draining                                                                 | Queue remains consistent; no double free or recursive unsafe N-API access                                   |

### Gate B — ActiveSlot generation, leases, cancellation

| ID    | Scenario                          | Schedule / stimulus                                               | Required assertion                                                                                    |
| ----- | --------------------------------- | ----------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------- |
| B-001 | Snapshot consistency              | Begin request; replace routes/config while request is in flight   | Request sees one generation and its matching config throughout                                        |
| B-002 | Lease retirement                  | Hold lease on generation G; publish G+1; release lease            | G remains usable until release, then retires once                                                     |
| B-003 | Concurrent publishers             | Two publishers race with distinct route/config updates            | Commit order is serialized; no torn route/config pair                                                 |
| B-004 | Stale server handle               | Register through stale Server clone after another clone publishes | Update applies to latest committed generation or is explicitly rejected; never rolls config backwards |
| B-005 | Timeout wins                      | Timeout fires before disconnect/cancel                            | One timeout terminal result; resources released once                                                  |
| B-006 | Disconnect wins                   | Disconnect arrives before timeout                                 | One disconnect terminal result; timeout task is cancelled/ignored                                     |
| B-007 | Timeout/disconnect same tick      | Barrier releases both events concurrently                         | Exactly one terminal transition; loser is idempotently ignored                                        |
| B-008 | Cancel during handler             | Cancel while JS handler is pending                                | Abort signal observed; request lease released after handler completion/abort policy                   |
| B-009 | Cancel before handler starts      | Cancel after dispatch accepted but before callback invocation     | Handler is not invoked, or invocation is explicitly documented as unavoidable; no leaked lease        |
| B-010 | Replacement during cancellation   | Replace generation while request cancellation is in flight        | Cancellation applies to request's generation only; new generation remains live                        |
| B-011 | Not-found config snapshot         | Replace not-found handler during request                          | Request uses not-found handler from its leased generation                                             |
| B-012 | Panic/throw cleanup               | Rust panic or JS throw in handler                                 | Lease and timer cleanup occur; error maps to one terminal outcome                                     |
| B-013 | Reload during listener transition | Race address reload against `Binding` and `Stopping`              | Behavior matches the declared lifecycle contract; listener metadata and generation remain consistent  |

**B-013 status: NON-CONFORMING / OPEN.** `CoreServer::reload` currently returns `TransitionInProgress` in `Binding` or `Stopping` (`src/active_slot.rs`), and neither interleaving has a deterministic regression test. Do not count this rejection as a Gate B pass: the expected lifecycle behavior must be specified, implemented, and tested for both states before Gate B can be claimed conformant.

### Gate C — streaming and transport

| ID    | Scenario                   | Schedule / stimulus                                             | Required assertion                                                                          |
| ----- | -------------------------- | --------------------------------------------------------------- | ------------------------------------------------------------------------------------------- |
| C-001 | Demand pull                | Reader requests one chunk at a time                             | Source produces no chunk without demand, subject to documented prefetch                     |
| C-002 | Byte budget                | Producer emits maximum-sized chunks while consumer stalls       | Buffered + in-flight bytes never exceed configured bound                                    |
| C-003 | Many small chunks          | Stall consumer while producer attempts thousands of tiny writes | Count and byte bounds both hold; no unbounded promise queue                                 |
| C-004 | Oversized chunk            | Single chunk exceeds max chunk/queue budget                     | Rejected or split according to contract; never silently exceeds bound                       |
| C-005 | Non-zero byteOffset        | Stream a view into a larger ArrayBuffer                         | Only view bytes are copied/enqueued                                                         |
| C-006 | HEAD cancellation          | HEAD response is selected                                       | Body source is cancelled before first pull; no producer work starts                         |
| C-007 | Reader cancel              | Consumer cancels after chunk K                                  | Source receives cancel once; no chunk K+1 is produced                                       |
| C-008 | HTTP disconnect            | Client disconnects while source is pending                      | Disconnect reaches source AbortSignal/cancel path; pending work is settled                  |
| C-009 | Timeout while stalled      | Timeout fires with no reader demand                             | Source is cancelled; timers and queued buffers are released                                 |
| C-010 | Timeout vs disconnect race | Both occur at same barrier                                      | One terminal reason wins according to explicit precedence; one cleanup                      |
| C-011 | Producer error             | Source errors between pulls                                     | Reader sees one error; queue and lease are released                                         |
| C-012 | Close vs cancel race       | Close and cancel concurrently                                   | One terminal state; no enqueue after close/cancel                                           |
| C-013 | Slow consumer soak         | Fixed low read rate over long duration                          | RSS/heap and queued-byte high-water plateau within declared budget                          |
| C-014 | Abandoned write promise    | Producer fails to await a write and it rejects                  | Diagnostic rejection sink reports it; no unhandled rejection; contract violation is visible |
| C-015 | Backpressure recovery      | Consumer resumes after stall                                    | Producer resumes without duplicate, reordered, or lost chunks                               |

## 3. Targeted stress profiles

Stress tests complement—not replace—the deterministic schedules above.

| Profile                 | Parameters                                                                  | Run shape                                                       | Invariant / metric                                                                                                      |
| ----------------------- | --------------------------------------------------------------------------- | --------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------- |
| GC unrooting            | 10k–100k roots; 1–8 clones each; forced GC where runtime permits            | Randomized create/clone/drop/weak-observe; deterministic seed   | No premature collection while rooted; all eligible objects collectible after final drop; root count returns to baseline |
| Off-thread Drop         | 1–32 worker threads; 100k releases; shutdown at 0/25/50/75/100% queue drain | Randomized drop order with owner-thread drain barriers          | Zero off-thread N-API calls; each release queued at most once; no post-shutdown N-API calls                             |
| Byte-bound stress       | maxQueuedBytes B; maxChunkBytes C; producer 4× faster than reader           | 1-byte, C-byte, and irregular chunk distributions; pause reader | `queuedBytes + inFlightBytes <= B + documented single-chunk allowance`; record high-water mark                          |
| Timeout/disconnect      | timeout offsets -2, -1, 0, +1, +2 scheduling ticks from disconnect          | Barrier-controlled race repeated 10k times                      | Exactly one terminal state and one cleanup; winner follows declared precedence                                          |
| Slot churn              | 2–32 publishers; 1k–100k requests; generation replacement under load        | Publish while requests hold leases                              | Every request reports one generation ID; no config mismatch or premature retirement                                     |
| Promise rejection storm | 1k–100k detached tasks with mixed fulfill/reject                            | Mix observed, joined, and explicitly detached promises          | Every detached rejection reaches sink once; no global unhandled rejection; joined rejection reaches caller              |

Record seed, runtime version, OS, GC mode, worker count, queue limits, and peak metrics. Stress failure must print the smallest reproducible event trace when possible.

## 4. Fixture format: language-independent JSON with YAML authoring option

JSON is the canonical interchange format because both Rust and TypeScript can consume it without YAML parser differences. YAML may be used for hand-authored fixtures, but CI should normalize YAML to this JSON shape before either runner executes. Do not encode executable code in fixtures.

### 4.1 Schema (v1)

Top-level fields:

- `schema_version`: required integer, currently `1`.
- `suite`: stable suite identifier.
- `gate`: `A`, `B`, or `C`.
- `defaults`: optional limits and runtime-independent policy.
- `cases`: ordered array of cases.

Each case has `id`, `title`, `purpose`, `setup`, `events`, `expect`, and optional `stress`, `requires`, `tags`.

Event records are declarative: `at` is a logical tick (not wall-clock milliseconds), `op` is a closed vocabulary implemented by each adapter, and `args` contains JSON values only. Events with equal `at` execute as one concurrency group; the runner uses a barrier and does not infer an ordering within that group.

Example fixture:

```json
{
  "schema_version": 1,
  "suite": "ffi-boundary-core",
  "gate": "A",
  "defaults": {
    "gc_cycles": 8,
    "settle_ticks": 2,
    "limits": {
      "max_roots": 10000,
      "max_queue_bytes": 65536,
      "max_chunk_bytes": 16384
    }
  },
  "cases": [
    {
      "id": "A-009",
      "title": "Typed view copies only its byte window",
      "purpose": "Catch backing-buffer over-read when byteOffset is non-zero.",
      "setup": {
        "buffers": [
          {
            "id": "backing",
            "bytes_hex": "aabb01020304ccdd"
          },
          {
            "id": "view",
            "from": "backing",
            "byte_offset": 2,
            "byte_length": 4,
            "view_type": "Uint8Array"
          }
        ]
      },
      "events": [
        { "at": 0, "op": "copy_view", "args": { "view": "view", "as": "rust_owned" } },
        {
          "at": 1,
          "op": "mutate_buffer",
          "args": { "buffer": "backing", "offset": 2, "bytes_hex": "ffffffff" }
        },
        { "at": 2, "op": "read_bytes", "args": { "value": "rust_owned" } }
      ],
      "expect": {
        "terminal": "completed",
        "observations": [
          { "name": "copied_bytes_hex", "equals": "01020304" },
          { "name": "copy_is_independent", "equals": true }
        ],
        "invariants": ["no_out_of_view_bytes", "no_alias_to_js_buffer"]
      },
      "tags": ["byte-offset", "copy", "ffi"]
    }
  ]
}
```

### 4.2 Canonical event vocabulary

Adapters may implement more operations, but these names and meanings are fixed for shared fixtures:

- Ownership: `create_js_value`, `root`, `clone_root`, `drop_root`, `force_gc`, `weak_alive`, `deref_on_owner`, `deref_off_owner`, `shutdown_env`, `drain_cleanup`.
- Bytes: `make_view`, `copy_view`, `mutate_buffer`, `read_bytes`.
- Promises: `create_promise`, `resolve_promise`, `reject_promise`, `join_promise`, `detach_promise`, `flush_microtasks`.
- Slot: `acquire_lease`, `publish_generation`, `release_lease`, `dispatch`, `cancel`, `timeout`, `disconnect`.
- Streams: `stream_start`, `reader_pull`, `reader_cancel`, `source_enqueue`, `source_close`, `source_error`, `head_response`, `stall_reader`, `resume_reader`.

Unknown operations are fixture-schema errors, not runtime skips.

### 4.3 Expectations and normalization

Expected observations must be semantic, not runtime-specific error strings. Normalize errors to codes such as `ENV_MISMATCH`, `WRONG_THREAD`, `ENV_CLOSED`, `CANCELLED`, `TIMED_OUT`, `BACKPRESSURE_LIMIT`, and `SOURCE_ERROR`. Compare byte arrays as lowercase hex. Compare event traces as ordered arrays except within a same-tick concurrency group, where the fixture must assert a set or terminal-state invariant.

## 5. Runner contract: same fixtures in Rust and TypeScript

Both runners implement the same conceptual interface:

```text
load_suite(path) -> Suite
validate_suite(suite) -> SchemaErrors[]
run_case(case, Adapter, seed) -> CaseResult
normalize(CaseResult) -> CanonicalResult
```

Canonical result shape:

```json
{
  "case_id": "A-009",
  "status": "PASS",
  "seed": 12345,
  "terminal": "completed",
  "observations": {
    "copied_bytes_hex": "01020304",
    "copy_is_independent": true
  },
  "trace": [{ "tick": 0, "event": "copy_view", "result": "ok" }],
  "metrics": {
    "roots_peak": 1,
    "queued_bytes_peak": 0,
    "cleanup_calls": 0
  },
  "errors": []
}
```

Contract requirements:

1. **One fixture source.** Rust `cargo test` and TypeScript tests read the same checked-in JSON files; neither duplicates expected values in source code.
2. **Adapter isolation.** Runtime-specific operations live behind an adapter. Fixture semantics and normalization live in shared runner logic.
3. **Deterministic time.** Use logical ticks/barriers and a fake clock for timeout tests. Wall-clock sleeps are prohibited in conformance cases.
4. **Deterministic concurrency.** Same-tick events rendezvous at a barrier. The runner must not impose a stable winner unless the fixture specifies precedence.
5. **Explicit capabilities.** Adapters declare capabilities (e.g. `forced_gc`, `weak_refs`, `worker_threads`, `http_disconnect`). Missing capability yields `UNSUPPORTED` with a reason.
6. **GC semantics.** A GC test may assert survival while rooted. Collection after unrooting is eventual unless the runtime offers a deterministic collection hook; otherwise assert weak reachability after bounded GC attempts and mark unsupported if no reliable observation exists.
7. **No silent test filtering.** Every fixture produces exactly one result. CI fails on `FAIL`; policy decides whether `UNSUPPORTED` is allowed.
8. **Parity.** A parity job compares normalized Rust and TS results for all portable A fixtures. Ignore runtime-specific trace metadata only; do not ignore semantic observations.
9. **Process safety.** Install unhandled-rejection and panic/error collectors before executing a case; fail the case if an unhandled rejection or unexpected panic occurs.
10. **Artifacts.** Emit canonical JSON result per case plus a summary JUnit report. Include fixture hash, adapter version, runtime version, and seed.

### Rust invocation

```sh
cargo test -p <ffi-crate> --test conformance -- --suite fixtures/conformance --gate A
```

The integration test should deserialize fixtures, validate schema version/operations, instantiate the Rust adapter, execute each case under a single-threaded JS environment owner, and use worker threads only for explicit off-thread-drop events. Do not use `'static` lifetime coercions to make the harness compile; test the actual safe API boundary.

### TypeScript invocation

```sh
npm test -- --run conformance --suite fixtures/conformance --gate A
```

The TS runner uses the same JSON files and canonical result schema. Its adapter simulates Rust ownership explicitly (root tokens/refcounts/owner queue) for semantic parity; integration tests against the native addon remain a separate required layer. A pure TS simulation cannot prove N-API safety.

## 6. Minimal PullSource JS/TS adapter sketch

This adapter makes demand explicit. The producer's `pull` must resolve only after it has supplied at most the demand permitted by the stream controller. Byte copies use the view's exact byte window. HEAD cancels before pulling.

```ts
export interface PullSource {
  pull(signal: AbortSignal): Promise<Uint8Array | null>;
  cancel(reason?: unknown): Promise<void> | void;
}

export function toReadableStream(
  source: PullSource,
  options: { highWaterMark?: number; maxChunkBytes: number },
): ReadableStream<Uint8Array> {
  const controllerAbort = new AbortController();
  let ended = false;
  let cancelling: Promise<void> | undefined;

  const cancelOnce = (reason?: unknown): Promise<void> => {
    if (!cancelling) {
      controllerAbort.abort(reason);
      cancelling = Promise.resolve(source.cancel(reason)).then(() => {
        ended = true;
      });
    }
    return cancelling;
  };

  return new ReadableStream<Uint8Array>(
    {
      async pull(controller) {
        if (ended || controllerAbort.signal.aborted) return;
        try {
          const view = await source.pull(controllerAbort.signal);
          if (view === null) {
            ended = true;
            controller.close();
            return;
          }
          // Copy only [byteOffset, byteOffset + byteLength); do not expose
          // a pooled/backing ArrayBuffer whose surrounding bytes are unrelated.
          if (view.byteLength > options.maxChunkBytes) {
            throw new RangeError("chunk exceeds maxChunkBytes");
          }
          const owned = new Uint8Array(view.byteLength);
          owned.set(new Uint8Array(view.buffer, view.byteOffset, view.byteLength));
          if (!controllerAbort.signal.aborted) controller.enqueue(owned);
        } catch (error) {
          if (!controllerAbort.signal.aborted) {
            ended = true;
            controller.error(error);
            await cancelOnce(error);
          }
        }
      },
      async cancel(reason) {
        await cancelOnce(reason);
      },
    },
    {
      // Byte-size strategy, not chunk-count strategy.
      highWaterMark: options.highWaterMark ?? 1,
      size(chunk) {
        return chunk.byteLength;
      },
    },
  );
}

export async function respondToHead(source: PullSource): Promise<void> {
  // A HEAD response has no body: do not construct/pull the stream.
  await source.cancel("HEAD response");
}
```

**Important limit:** `highWaterMark` is a byte budget only when the strategy's `size` returns byte length, as above. It bounds queued bytes; a currently executing `pull` may hold one additional in-flight chunk. Therefore the enforceable bound is `queueBudget + maxChunkBytes` unless the source reserves byte credits before producing. If the spec requires a strict total cap B, pass a remaining-byte credit to `pull` and require the source to honor it; do not claim HWM alone bounds in-flight allocations.

A stricter source contract is:

```ts
interface CreditPullSource {
  pull(maxBytes: number, signal: AbortSignal): Promise<Uint8Array | null>;
  cancel(reason?: unknown): Promise<void> | void;
}
```

The stream adapter computes credits from `maxQueuedBytes - controller.desiredSize` and refuses to call the source when no positive credit exists. In a byte-stream implementation, use `ReadableByteStreamController` only if BYOB semantics are deliberately supported; do not mix byte-stream and default-stream assumptions.

## 7. Abandoned-promise rejection sink

JavaScript cannot reliably infer whether arbitrary code will later `await` a promise. Make detachment explicit. Joined promises retain their rejection for the caller; detached tasks are caught immediately and routed to a sink.

```ts
export interface RejectionSink {
  report(error: unknown, context: string): void;
}

export function detach(promise: Promise<unknown>, context: string, sink: RejectionSink): void {
  // Attach a rejection handler synchronously, before returning to the event loop.
  // This is the explicit equivalent of Rust's supervised task/error channel.
  void promise.catch((error) => {
    try {
      sink.report(error, context);
    } catch (sinkError) {
      // The sink itself must not create another unhandled rejection/throw.
      queueMicrotask(() => {
        try {
          console.error("rejection sink failed", sinkError);
        } catch {
          /* terminal */
        }
      });
    }
  });
}

// Joined path: caller owns the rejection and must await/catch it.
export async function join<T>(promise: Promise<T>): Promise<T> {
  return await promise;
}
```

Rules: every spawned promise is either joined or explicitly detached; no fire-and-forget promise is permitted. The sink should be non-throwing, bounded, and observable (counter + structured log). Do not attach a swallowing catch to joined promises, because that would hide the rejection from the owner. Do not rely solely on the global `unhandledrejection` event: it is late, runtime-dependent, and not a substitute for explicit task ownership.

## 8. Verdict and required closure work

### Opinion (initial review; superseded in part by §9)

The initial implementation was not proven conformant. The original cancellation, timeout, and stream-bound findings below describe the state before the adversarial follow-up; §9 records the later implementation and its remaining verification requirements.

1. Remaining `to_static` lifetime widenings must be reviewed individually and replaced with scoped borrows or rooted handles whose ownership is explicit.
2. HTTP disconnect and HEAD cancellation require runtime evidence that the source's `ReadableStream.cancel()` ran; the follow-up now wires these paths, but its integration tests remain unexecuted.
3. Timeout, disconnect, and HEAD abort notification use a shared terminal arbiter; deterministic race/stress fixtures are still required.
4. Streaming byte limits must account for queued and in-flight chunks, not only chunk count. The SSE adapter now imposes a per-frame cap, but producer-owned payloads and transport/runtime buffering remain outside that bound.
5. Off-thread final Drop must be tested through environment shutdown and cleanup-queue drain, not just normal worker-thread release.
6. GC tests must prove both sides: rooted values survive; unrooted values become collectible without stale Rust handles being dereferenced.

### Merge / release recommendation

**Do not claim Gate A/B/C conformance or merge as fully hardened until:**

- all portable Gate A fixtures pass in both Rust and TypeScript;
- native-addon integration verifies real N-API rooting, thread affinity, and environment teardown;
- Gate B race fixtures prove exactly-once terminal settlement and lease retirement;
- Gate C tests prove strict byte accounting, HEAD no-pull, and real client-disconnect cancellation;
- stress jobs report bounded memory and zero unexpected unhandled rejections.

This is an opinion/review verdict, not a certification report: the repository was not built or tested as part of authoring this document, and the missing canonical spec prevents clause-by-clause conformance claims.

---

## 9. Adversarial follow-up review (2026-12-27)

This follow-up inspected the implementation files on the feature branch, not just the earlier review text. It found additional defects and distinguishes code changes from risks that remain open.

### Fixed in the follow-up commits

| Area                | Defect                                                                                                                                                                                                                        | Change                                                                                                                                                                                                                                                                   |
| ------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `JsRef::unref`      | On an N-API unref/delete error, ordinary scope exit would run `JsRefInner::drop` and attempt to release the same reference again. The original `ManuallyDrop` fix also leaked the queue `Arc` on successful explicit release. | Suppress `Drop` during the N-API release attempt; on success mark the inner as released and drop its Rust fields normally. If either N-API operation fails, intentionally leak the wrapper rather than risk a second release.                                            |
| Typed-array copying | `copy_bytes` silently clamped an invalid `byteOffset + byteLength` to the backing buffer and returned truncated data.                                                                                                         | Use checked addition and reject views outside the backing ArrayBuffer. Valid views still copy exactly the view window.                                                                                                                                                   |
| SSE terminal error  | A producer error could error the ReadableStream while a writer was asleep on the capacity waiter; the writer then remained pending forever.                                                                                   | Store terminal error, abort the producer signal, wake the waiter, and make the blocked write reject.                                                                                                                                                                     |
| SSE cancellation    | A blocked writer needed a deterministic wakeup when the consumer cancelled.                                                                                                                                                   | Centralize capacity-waiter wakeup and invoke it on cancellation.                                                                                                                                                                                                         |
| SSE frame memory    | A one-chunk high-water mark was only a chunk-count bound; an arbitrarily large frame could occupy unbounded bytes. Concurrent rejected calls could also encode large frames before writer admission.                          | Cap frames at 16 KiB, perform single-writer admission before encoding, and retain a one-frame queue. This bounds adapter-controlled queued + in-flight encoded frame memory to at most two capped frames (plus the producer's input event data and JS/runtime overhead). |

### Still not fixed — do not claim full closure

1. **HTTP disconnect → JS source cancellation is now wired, but requires runtime verification.** The adopted response reader is wrapped in a Rust stream whose `Drop` calls `ReaderCancelHandle::cancel`; Axum drops that stream when the peer disconnects. The same per-dispatch atomic terminal flag ensures only one timeout/disconnect/HEAD path aborts `c.signal`. A real socket disconnect test was added, but has not yet been executed.
2. **HEAD source cancellation is now explicit, but requires runtime verification.** The response reader is created without issuing a read, then cancelled through `ReaderCancelHandle`; the HEAD path returns an empty body. A regression test asserts zero pulls and one cancellation, but has not yet been executed.
3. **Timeout cleanup is now scheduled on the JS owner thread after dispatch completion.** A threadsafe cleanup callback calls `clearTimeout` and releases the rooted timer. A regression test asserts that a successful request's signal remains un-aborted after the former deadline, but has not yet been executed.
4. **Timeout, disconnect, and HEAD now share a per-dispatch atomic terminal arbiter.** The first terminal event wins and only it aborts `c.signal`; transport teardown separately cancels the reader so the source is released. Runtime race stress is still required to prove the behavior under load.
5. **`to_static` remains.** The helper still transmutes N-API handles to `'static` in `server.rs`. Several inspected paths use the widened values immediately in the same callback, but this is not a complete lifetime audit and must not be described as eliminated.
6. **Explicit `JsRef::unref` previously leaked one `CleanupQueue` `Arc` on every successful unique release.** The first hardening prevented a double N-API release but never dropped the Rust wrapper after a successful unref. The latest patch adds a released flag, skips the second N-API release, and drops the queue Arc on success. Error paths intentionally retain the wrapper because the N-API reference state may be ambiguous. Each remaining call needs proof that it cannot escape the current N-API handle scope.
7. **Off-thread cleanup failure accounting remains weak.** A failed nonblocking TSFN enqueue abandons the `napi_ref`; this avoids an illegal cross-thread release but is not instrumented. The cleanup-hook registration failure path was hardened in this follow-up to release the TSFN and fail `JsRef` construction instead of retaining a stale environment key. The TSFN enqueue-failure path still needs metrics and a tested shutdown policy.
8. **Abandoned-promise sink is not a general task supervisor.** SSE write promises now get a synchronous rejection observer, but the implementation cannot determine whether a caller will later await a returned promise. A general explicit `join`/`detach` ownership API is still needed for arbitrary handler-created promises.
9. **Strict process-wide memory bound is not claimed.** The SSE adapter bounds its own queued and in-flight encoded frames. It cannot bound producer-owned event payloads, arbitrary promises, or transport/runtime buffering outside this adapter.

### Updated verdict

At the time of this 2026-12-27 follow-up, the response-reader cancellation, deadline cleanup, and terminal-arbiter changes were **unverified at runtime**. The later fix-branch verification is recorded in §10. The scoped N-API lifetime audit and other Gate A/B/C evidence remain open; status is **not yet Gate A/B/C conformant**. The highest-priority remaining work is the scoped N-API handle audit, cleanup-queue failure instrumentation, explicit promise join/detach ownership, and deterministic cross-runtime/stress conformance tests.

No Rust, TypeScript, native-addon, or stress test command was executed during that follow-up. Its attempted shallow clone was blocked because that execution environment could not resolve `github.com`; therefore `npm ci`, `npm run check`, and `npm test` could not start. This is a historical blocked result, not the current verification status. See [the verification run record](active-slot-test-results.md).

## 10. Fix-branch verification (2026-12-28)

The current work is on `fix/review-followups`, based on `6e3af2b`. That baseline is one commit atop `c4248338`, not a merge. The cited 31-format-failure count belongs to an earlier historical baseline; the current check reports all 72 files formatted.

### Verified implementation changes

- The 30-second default drain is a target enforced by per-listener cancellation. A never-ending response stream is cancelled at the configured cutoff in both the N-API listener test and native listener test.
- HEAD responses carry no body. A post-route Axum middleware restores an unknown-size empty body after Axum's HEAD normalization, preventing an inferred `Content-Length: 0`; explicit `Content-Length` is retained. Raw-wire regressions cover both listener adapters.
- Credentialed CORS rejects missing or wildcard origins at construction. Rust and TypeScript tests cover the fail-closed behavior.
- The Rust SSE producer uses a bounded one-slot channel and rejects writes when full; the TypeScript adapter enforces its frame and pending-write limits. These implementation tests do not replace shared fixture parity.
- The applicable PR #31 compile API naming is present as fallible `try_compile()` with `try_compile_ref()` kept as a compatibility alias. Its reload queue was not adopted: the reviewed reservation/deadlock concern remains unresolved.

### Verification and remaining gates

`cargo fmt --check`, `npm run check`, and `npm test` passed. The integrated `npm test` run reported 36 script tests, 149 TypeScript tests, 71 Rust tests, and one ignored doctest. The N-API native addon compiled; `npm run build` then stopped during `vp pack` because TypeScript Go (`tsgo`) is unavailable. Exact commands and outcomes are in the [verification run record](active-slot-test-results.md).

No shared Rust/TypeScript conformance fixture suite is checked in, so Gates A/B/C remain open despite these passing project tests. In particular, reload during `Binding`/`Stopping` remains open/non-conforming until the behavior is specified and shared fixtures pass in both languages. Ratification of direction does not close a gate, and no missing canonical v2 outcome table is invented here. The scoped N-API handle audit, cleanup-queue failure instrumentation, general promise ownership, and deterministic cross-runtime/stress fixtures also remain open.
