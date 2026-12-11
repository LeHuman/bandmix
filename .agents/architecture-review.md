# Architectural Review & Improvement Plan

Historical review of the navigation, discovery, player, and TUI design. The state descriptions and unchecked items below record the original findings and proposals, not the current implementation or backlog.

## Priority Order

1. Establish lifecycle and cancellation invariants before changing individual workers.
2. Make navigation state valid for empty and partially loaded queues.
3. Make asynchronous loading obey current user intent.
4. Simplify and unify TUI row construction after navigation semantics are fixed.
5. Add focused tests and diagnostics around each invariant.

## 1. Navigation Logic
**Current State:** Directional movement is mostly correct, but boundary transitions are unsafe and state is overly exposed.

### Issues
- **Invalid Cursors:** Transitions between 'Seen' and 'New' lists are unconditional, creating invalid cursors when the target list is empty.
- **Invariant Leaks:** Public fields allow external code to set indices that exceed queue lengths.
- **Overflow Risk:** Use of `index + 1` can overflow if `index == usize::MAX`.

### Plan
- [ ] **Fallible Transitions:** Update `next()` and `prev()` to return `Option<Self>`, ensuring transitions only occur if the target list is non-empty.
- [ ] **Encapsulation:** Make `NavigationCursor` fields private and provide a constructor/validator to maintain the invariant `index < length`.
- [ ] **Safe Arithmetic:** Replace `index + 1 < len` with `index < len.saturating_sub(1)` or `checked_add`.
- [ ] **Explicit Empty State:** Consider `Option<NavigationCursor>` or a `None` cursor variant so an empty queue is not represented by an invalid `Unheard(0)` cursor.
- [ ] **Normalize After Mutation:** Revalidate or normalize the cursor whenever either queue changes, including during discovery and restoration.
- [ ] **Preserve Data Indices:** Keep cursor indices tied to the underlying queue, not to rendered rows. Document that the heard list is traversed in reverse visual order.
- [ ] **Boundary Tests:** Test both directions at every boundary, including empty heard, empty unheard, both empty, one-item lists, invalid persisted indices, and queue growth during loading.

---

## 2. Discovery Pipeline
**Current State:** Primitive locking is safe, but the system is not "lifecycle-safe." Global state and polling lead to stale data and inefficiency.

### Issues
- **Stale Work:** Global static queues and maps persist across runs. Generation checks are non-atomic with publication, allowing stale data to reach the final queues.
- **Silent Data Loss:** `ArrayQueue::push` failures discard URLs/IDs instead of applying backpressure.
- **Lock-Order Hazard:** `DashMap` guards are held while acquiring the `NAVIGATION` lock, risking deadlocks.
- **Inefficient Polling:** `ArrayQueue` + `sleep` loops introduce latency and waste CPU cycles.

### Plan
- [ ] **Per-Run State:** Move from global statics to owned state created per discovery session.
- [ ] **Blocking Channels:** Replace `ArrayQueue` + polling with bounded blocking channels (e.g., `crossbeam_channel`) for natural backpressure.
- [ ] **Generation Tagging:** Tag every queued payload with its `generation`. Reject any work whose tag does not match the current active generation at every consumer and the final sink.
- [ ] **Guard Scoping:** Ensure `DashMap` guards are dropped before acquiring any other locks (e.g., by collecting into a `Vec` first).
- [ ] **Error Handling:** Stop discarding provider errors; implement bounded retries with backoff.
- [ ] **Clear or Replace Run Data:** Ensure URL queues, album queues, maps, and navigation output from an old run cannot be consumed by a new run. Prefer replacing a complete run state over clearing shared statics piecemeal.
- [ ] **Close the Lifecycle Race:** Check cancellation and generation immediately after provider I/O and immediately before every downstream insertion or navigation mutation. Treat final consumers as the last stale-work defense.
- [ ] **Reliable Queue Publication:** Never discard an item after a failed `push`. Retry, block, or explicitly classify the item as dropped and record it in metrics.
- [ ] **Use Owned Stage Payloads:** Prefer passing owned, generation-tagged work objects between stages instead of storing an object in a map and passing only its ID.
- [ ] **Avoid Queue Polling:** Remove `is_empty`, `is_full`, and queue-length-based coordination where possible. Use blocking receives and sends that can also observe cancellation.
- [ ] **Separate Rate Limiting:** If the remote service requires a delay, implement an explicit request rate limiter. Do not infer rate limiting from downstream queue length.
- [ ] **Provider Timeouts:** Add request deadlines or timeouts. An atomic cancellation flag cannot interrupt a synchronous provider call already in progress.
- [ ] **Retry Classification:** Retry only transient provider failures with bounded attempts, exponential backoff, and jitter. Preserve source URL and error details. Do not retry clearly permanent failures.
- [ ] **Worker Shutdown:** Define ownership of worker handles, make shutdown idempotent, join or reap workers during stop and restart, and ensure cancellation unblocks every stage.
- [ ] **Lock Ordering Audit:** Search all paths that touch navigation and album state, establish one lock order, and avoid holding map guards while doing unrelated work or acquiring another lock.
- [ ] **Metrics:** Track retries, provider failures, queue saturation, dropped or stale work, cancellations, worker exits, and active generation.

---

## 3. TUI Rendering Logic
**Current State:** Centering logic is functional, but the implementation is prone to "drift" and has minor visual bugs.

### Issues
- **Calculation Drift:** The double-pass approach (calculate positions $\to$ render) duplicates logic and is prone to inconsistencies between measurement and drawing.
- **Album Tracking:** `last_album` must be reset between lists and updated according to visual (not data) order.
- **UI Polish:** The list separator renders even when lists are empty.
- **Viewport Arithmetic:** Uses signed conversions and `visual_positions.len()` instead of the explicit `pos` counter.

### Plan
- [ ] **Unified Model:** Refactor to a single-pass approach using a `VisualRow` enum. Build the list once, locate the cursor, and render the slice.
- [ ] **Correct Album Headers:** Ensure `last_album` is reset before the 'New' list and updated strictly in visual order.
- [ ] **Conditional Separator:** Render the separator only if both 'Seen' and 'New' lists have content.
- [ ] **Robust Centering:** Use `pos` and saturating arithmetic for viewport calculations.
- [ ] **Shared Source of Truth:** If a two-pass design is retained, centralize row construction so measurement and rendering cannot disagree about headers, tracks, or separators.
- [ ] **Explicit Invalid-Cursor Behavior:** Do not silently treat a missing or invalid selection as visual row zero without diagnostics. Define an empty-state rendering policy.
- [ ] **Visual-Order Album Tracking:** For the reversed heard list, compare each album with the previous item in visual order. Reset the album tracker at the section boundary.
- [ ] **Separator Policy Tests:** Test empty, heard-only, unheard-only, and both-populated states, including identical album names at the section boundary.
- [ ] **Rendering Tests:** Add cases for cursor highlighting, reverse data-index mapping, viewport start and end clamping, album headers, and narrow terminal heights.

---

## 4. Async Player Loop
**Current State:** Background preparation and request IDs reduce blocking and stale commits, but the loop uses polling and does not model playback intent explicitly.

### Issues
- **Indirect Request Validation:** Comparing with `current_request_id - 1` relies on an implicit counter invariant and can underflow if the flow changes.
- **Incomplete Invalidation:** Only some events invalidate a pending load. Previous, stop, shutdown, source changes, and playback-state changes may also supersede it.
- **Event Ordering:** Completed loads are handled before already queued controls, so an obsolete result can briefly commit and start playback.
- **Polling Latency:** Repeated `is_finished()` checks and 100 ms sleeps add response latency and unnecessary wakeups.
- **Cancellation Is Not Reaping:** `abort()` requests cancellation but the handle is dropped without observing completion. Blocking or CPU-heavy preparation may not stop promptly.
- **Unconditional Playback:** A successful load calls `play()` even if the user paused or stopped while it was loading.
- **Unknown Blocking Work:** `tokio::spawn` does not make synchronous I/O, decoding, or CPU-heavy preparation non-blocking.

### Plan
- [ ] **Explicit Active Request:** Make the stored ID mean the latest active request, increment it when a request is created, and accept only `prepared.request_id == active_request_id`.
- [ ] **Invalidate All Superseding Actions:** Increment or otherwise invalidate the request generation for every action that makes a pending result obsolete, including navigation, pause, stop, shutdown, source changes, and explicit replacement.
- [ ] **Event-Loop Authority:** Keep `active_request_id`, pending load, desired playback state, and auto-advance state in the event loop. Preparation tasks return data only and never decide whether to start playback.
- [ ] **Intent-Aware Commit:** On completion, first reject stale results, then commit, then call `play()` only when the current desired playback state is playing.
- [ ] **Unify Auto-Advance:** Treat end-of-track as another request source. User navigation and explicit pause or stop must supersede it through the same state machine.
- [ ] **Replace Polling:** Use `tokio::select!` or an equivalent event-driven mechanism to wait for control events and the active preparation task without periodic sleeps.
- [ ] **Bound Preparation:** Use async APIs for asynchronous work and `spawn_blocking` or a bounded worker pool for blocking or CPU-heavy preparation. Add cancellation checkpoints between expensive phases.
- [ ] **Reap Aborted Tasks:** Observe aborted task completion without blocking the event loop. Bound concurrent preparation work so rapid navigation cannot accumulate live cancelled tasks.
- [ ] **Cancellation-Safe Resources:** Verify decoder threads, temporary files, native handles, and other external resources are released when preparation is cancelled or dropped.
- [ ] **Await Safety Audit:** Confirm no mutex or map guard is held across `.await`, and that commit or playback callbacks cannot synchronously wait on the event loop.
- [ ] **Player Tests:** Test rapid next/previous input, pause during loading, stop during loading, stale completion, auto-advance followed by user navigation, task failure, task panic, and cancellation of blocking preparation.

## 5. Persistence and Recovery
**Current State:** Navigation is persisted through a cache and restored during discovery startup, but persisted cursor data can outlive the queue shape that produced it.

### Plan
- [ ] **Validate Persisted Selection:** Treat persisted IDs and cursor positions as untrusted input. Resolve by track ID first, then normalize to a valid cursor when queues are populated.
- [ ] **Define Reset Semantics:** Document date-based reset behavior and distinguish a deliberate reset from a missing or stale track.
- [ ] **Atomic Cache Writes:** Verify that cache saves are crash-safe and cannot leave partially written navigation data.
- [ ] **Reduce Save Contention:** Consider debouncing or batching frequent listen and cursor writes while preserving the required shutdown save.
- [ ] **Recovery Tests:** Test empty cache, corrupt or old-version cache, missing selected track, date rollover, interrupted save, and restart while discovery is active.

## 6. Provider Boundary and Testability
**Current State:** `DiscoveryProvider` separates source calls from the discovery engine, but the global provider and source-shaped types limit injection and lifecycle control.

### Plan
- [ ] **Inject the Provider:** Pass an `Arc<dyn DiscoveryProvider>` or equivalent into per-run state instead of relying on a global provider singleton.
- [ ] **Add Cancellation and Deadlines:** Let provider calls receive a cancellation token, deadline, or request context where practical.
- [ ] **Use Domain Locators:** Replace raw source URLs in engine-facing APIs with an opaque or domain-specific locator if source details should not leak.
- [ ] **Clarify Stage Names:** If tracks are embedded in an album response, call the final stage classification or publication rather than fetching. If tracks are fetched separately, add that operation to the provider boundary.
- [ ] **Avoid Forced Materialization:** If discovery results can be large, support pagination or incremental emission rather than requiring every URL in one `Vec`.
- [ ] **Provider Test Doubles:** Add deterministic providers for success, empty pages, transient failure, permanent failure, slow response, cancellation, duplicate IDs, and malformed data.

## 7. Verification and Rollout

- [ ] Add unit tests for cursor invariants and all empty-list transitions before refactoring the pipeline.
- [ ] Add deterministic integration tests for generation replacement and stale-work rejection.
- [ ] Add player state-machine tests before replacing polling with `select!`.
- [ ] Add TUI snapshot or buffer tests for all list and viewport states.
- [ ] Run formatting, compiler checks, unit tests, and relevant integration tests after each mechanism is changed.
- [ ] Use diagnostics and metrics to verify that worker shutdown, retries, stale-work rejection, and request cancellation behave as intended.
- [ ] Keep the changes staged by mechanism so regressions can be isolated and rolled back without mixing navigation, discovery, player, and TUI rewrites.
