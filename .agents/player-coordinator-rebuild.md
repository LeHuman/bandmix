# Player Coordinator Rebuild

Historical design and validation record. The staged proposals below describe how the coordinator evolved; they are not current implementation instructions. Later sections refine earlier ones, and current behavior is defined by the source and tests.

## Purpose

Replace the player loop's overlapping request epoch, natural epoch, commit
gate, loop-local request ID, and `Previous` rollback with one monotonic
revision authority. This closes arrival-versus-completion races and reduces
the coordination complexity that caused repeated fixes.

## Baseline

- `Player` is owned directly by `run_player`.
- `process_navigation` is synchronous.
- Existing preparation-task abort/reap and source identity behavior remain.

## Invariants

1. One authoritative freshness value: `RevisionCoordinator::revision`.
2. Revisions only increase; they never roll back.
3. The coordinator mutex is the arrival-versus-commit linearization point.
4. If both locks are needed, acquire coordinator before inbox state.
5. No standard mutex guard crosses an `.await`.
6. A superseding control invalidates work when it arrives, not only when the
   player loop dequeues it.
7. Natural advance requires the current revision and source ID and is removed
   by later user input.
8. EOF cannot mark a track heard after a pause, seek, or navigation arrival.
9. EOF emitted from the active segment while a seek replacement is being
   prepared is withheld. After failed or panicked preparation, that EOF can be
   recovered only if the same seek request and source remain current, loaded,
   and Playing. Successful replacement or superseding control discards it.

## Stage 2: single coordinator revision

### `src/main.rs`

Add `RevisionCoordinator { revision: u64 }` with `advance`, `current`, and
`accepts`, shared as `Arc<Mutex<RevisionCoordinator>>`.

Change `ControlInbox`:

- remove `epoch`, `natural_epoch`, and `commit_gate`;
- add the shared coordinator;
- retain the existing inbox-state mutex and seek-priority behavior;
- rename `seek_epoch` to `seek_revision`;
- advance revision at arrival for Pause, Toggle, Next, Previous, Stop, Quit,
  and every seek form;
- clear queued natural actions when a superseding control arrives;
- queue Play without advancing the revision.

Simplify `PlaybackState` to playback intent plus the shared coordinator. Remove
the duplicate latest request ID, atomic epoch, commit gate, observation and
locked/unlocked acceptance helpers, previous-epoch payloads, and all rollback.

Use `PendingNaturalAdvance { revision, source_id }`. A natural action is valid
only when its revision equals the coordinator revision, its source ID matches,
intent is Playing, and no later control has removed it.

Completion protocol:

1. Await preparation without holding a standard mutex.
2. Lock the coordinator.
3. Accept only if the request revision is current.
4. Commit synchronously to the loop-owned `Player`.
5. Drop the guard.
6. Publish TUI and media-control metadata asynchronously.

EOF protocol:

1. Read the loop-owned Player's current source ID.
2. Lock the coordinator.
3. Require finished source ID and source revision to match current authority,
   the track to be loaded, and intent to be Playing.
4. Only then mark heard, request refill, and queue a natural token.
5. Drop the coordinator before external or asynchronous work.

Failed `Previous` never restores a revision. It may invalidate and abort an
in-flight preparation and let normal retry reload the unchanged current track.

### `src/bandmix/stream.rs`

Stage 2 temporarily carried per-source request freshness. Stage 3 removes it;
resume and failed `Previous` preserve segment identity without rewriting the
request revision. User seek creates a replacement segment after pre-seek.

### Deliberately unchanged

- `src/tui.rs`
- `src/bandmix/discovery.rs`
- `src/audio_manager.rs`
- provider and network code
- settings persistence

## Stage 3: source segment identity

Treat `source_id` solely as playback-segment identity, with no per-source epoch
state. `request_revision` remains the coordinator-backed control freshness
stamp captured when `FinishedSource` emits EOF. Seek arrival advances that
fence immediately and remains active while replacement preparation runs. EOF
emitted before arrival is stale and cannot be recovered. EOF emitted after seek
arrival from the still-active old segment is marked `emitted_during_seek` and
withheld. If preparation succeeds, or any newer control supersedes the seek,
the withheld EOF is discarded. If preparation fails or panics, recovery is
allowed only while the same seek revision and old source remain current, loaded,
and Playing. Recovery consumes the withheld observation directly, so it does
not depend on another EOF notification from the exhausted source. EOF events
are retained in a durable source-side queue; the capacity-one channel is only a
wakeup signal. Replacement sources are pre-seeked before append and receive a
fresh segment ID only at accepted commit. Cached restore and reset-to-zero are
likewise applied to an uncommitted source before append. No application path
uses `Sink::try_seek`, whose queued seek orders are not source-identifiable.

## Automated tests

Add deterministic tests for:

1. monotonic coordinator revision;
2. Pause arrival rejecting a load before dequeue;
3. seek arrival rejecting stale load/seek completion before dequeue;
4. EOF rejection after pause/seek arrival before dequeue;
5. user control removing a queued natural action;
6. natural acceptance requiring current revision, source, and Playing intent;
7. failed `Previous` never decreasing revision;
8. seek coalescing retaining the latest revision;
9. coordinator mutex linearizing control push against old completion;
10. cleanup aborting/reaping outer preparation tasks on every player exit.

Run:

```bash
cargo fmt -- --check
cargo test revision_
cargo test natural_
cargo test previous_
cargo test seek_
cargo test finished_source
cargo test
cargo test -- --test-threads=1
cargo clippy --all-targets -- -D clippy::await_holding_lock
git diff --check
```

## Manual Windows verification

After automated validation and review, build and deploy the Windows release.
Keep the new log from:

```text
%APPDATA%\bandmix\logs\
```

Exercise:

- rapid Next three times: only the final load commits;
- Pause at track end: no heard mark or natural Next after pause arrival;
- seek at track end: pre-seek EOF is rejected and later EOF can advance;
- repeated seeks: only the final coalesced target commits;
- Previous at the first item: no revision rollback or cursor corruption;
- Stop and Quit during load: no later source or metadata commit.

Review logs for stale-load rejection, unexpected natural advance, a heard mark
after pause/seek, lock poisoning, panic, or media-control initialization errors.

## Acceptance criteria

- exactly one request freshness authority;
- no revision rollback;
- one explicit arrival-versus-commit boundary;
- EOF checks current coordinator authority before marking heard;
- user input cancels natural advance;
- no mutex guard crosses await;
- normal and serialized tests pass;
- targeted Clippy lint passes;
- Windows runtime scenarios and logs show no stale commit or unwanted advance.

## Refined implementation contract

This section supersedes any less-specific Stage 2 language above.

### Arrival-stamped events

Every queued user event carries the revision assigned while `ControlInbox::push`
holds the coordinator lock:

```rust
enum QueuedControl {
    User {
        event: MediaControlEvent,
        revision: u64,
    },
    Natural(PendingNaturalAdvance),
}

enum InboxEvent {
    Durable {
        event: MediaControlEvent,
        revision: u64,
    },
    Seek {
        request: SeekRequest,
        revision: u64,
    },
    Natural(PendingNaturalAdvance),
}
```

Superseding controls advance first and receive the new revision. Play receives
the current revision without advancing it. A dequeued event never advances the
revision again. Autoplay retry snapshots the current revision without advancing
it. Coalesced seeks retain the latest arriving seek revision.

### Intent-only playback state

`PlaybackState` contains only `PlaybackIntent` and `apply_intent`. It has no
coordinator handle or revision field. Delete `RequestCause`, `supersede`,
`observe`, acceptance helpers, and restoration helpers. Revision access occurs
only through `ControlInbox` coordinator operations.

### Canonical natural ownership

`RevisionCoordinator` owns both values:

```rust
struct RevisionCoordinator {
    revision: u64,
    pending_natural: Option<PendingNaturalAdvance>,
}
```

Remove loop-local pending-natural authority. A superseding arrival advances the
revision, clears `pending_natural`, and removes queued natural controls while
holding coordinator then inbox state. EOF sets the canonical pending token and
queues the same token under that lock order. Natural dequeue validates and
clears the canonical token, then commits synchronous navigation while retaining
the coordinator guard. `process_navigation` must accept the event revision and
must not acquire or advance the coordinator recursively.

### Stale queued-event policy

- Navigation events always apply FIFO cursor movement, even when their revision
  is stale. Only the event whose revision is current may start preparation.
- Intent events apply FIFO intent changes. Only a current event may rebase a
  source, resume playback, or start preparation.
- Stop and Quit terminate when processed; their arrival has already invalidated
  earlier asynchronous work.
- Metadata and source commits always require a current revision.

This ensures three rapid Next events move three positions while only the final
event starts a load.

### Deferred seek token

Carry the arrival revision through deferred execution:

```rust
struct DeferredSeek {
    request: SeekRequest,
    revision: u64,
}
```

Before player mutation, lock the coordinator and reject a stale deferred seek.
A current seek immediately stamps the EOF freshness fence and marks the old
segment as emitting during a pending seek. Prepare and seek a replacement
source asynchronously, then commit it only if the request is still current.
There is no `Sink::try_seek` order. If preparation fails, preserve the active
source and segment; clear the pending marker and conditionally recover EOF
withheld during preparation only while the same request/source remains current,
loaded, and Playing. Successful replacement and superseding controls discard
withheld EOF. Drop guards before any await.

### Failed Previous

Never restore or decrement revision. For a current failed Previous, abort older
normal and hard-seek preparation, clear deferred seek, and rebase a preserved
loaded source to the current revision. If no source is loaded, retry may reload
the unchanged current track at the current revision. A stale failed Previous
does not rebase or start work.

### Temporary source revision call sites

Stage 2 retains the source revision cell and adds
`Player::set_current_source_revision(revision)`. Call it only for a current
event that preserves a source:

1. loaded Play before `player.play()`;
2. Toggle from paused to playing before `player.play()`;
3. current failed Previous preserving a loaded source.

User seek is implemented by pre-seeking the uncommitted replacement source.
Cached restoration and successful reset-to-zero are also performed before
append. Do not rebase on Pause.

### Atomic completion and natural transactions

Load success, hard-seek success, load failure/panic natural enqueue, EOF marking,
natural enqueue, and natural consume/navigation all use the coordinator as the
linearization boundary. When inbox state is also needed, lock coordinator first.
No helper may hide coordinator acquisition from a caller already holding it.
No coordinator or inbox guard crosses an await.

Before holding the coordinator across discovery marking or navigation, confirm
there is no reverse path where code holding a discovery mutex calls
`ControlInbox::push` or acquires the coordinator.

### Required diagnostics

Retain structured debug diagnostics for load completion, hard-seek completion,
EOF acceptance/rejection, and natural enqueue/consume/cancel. Include operation,
request revision, current revision, source ID, and accepted/rejected result so
Windows logs can establish ordering rather than only visible behavior.

### Required deterministic concurrency tests

In addition to the earlier tests, exercise both legal linearization orders:

1. Arrival wins: Pause/seek advances revision and returns before old completion
   attempts commit; assert the commit closure does not run.
2. Completion wins: hold coordinator in a synchronous completion transaction,
   start Pause push on another thread, prove push cannot finish, commit, release,
   then prove push advances revision.
3. EOF transaction seam: Pause/seek arrival wins before EOF handling; assert
   neither heard marking nor natural enqueue callback executes.
4. Seek coalescing: merged request carries the second arrival revision and a
   later Pause rejects it before player mutation.
5. Natural ownership: superseding input clears both canonical pending token and
   queued natural event.

Stage 3 treats `source_id` only as playback-segment identity and keeps the
coordinator request revision as a separate EOF freshness stamp. User seek
pre-seeks an uncommitted replacement source; accepted commit assigns its new
segment ID. Cached restoration and reset-to-zero pre-seek before append and
assign a segment ID reflecting the successful position change. No program path
uses `Sink::try_seek`, whose untagged queued orders cannot be safely attributed
to a source.

`PreparedTrack` carries `logical_start_position` independently from Rodio's
`Sink::get_pos()`, which starts elapsed timing at append even when the source
was pre-seeked. Update that offset only after a successful source seek (clamped
to known duration); logical position is the offset plus sink elapsed time,
bounded by known duration, and is the value persisted to the player cache. When
duration is unknown, the requested successful seek target is the best available
absolute position.

## Audio output integration

Playback seeds the saved output selection before the manager's first open and
waits for a ready candidate without blocking its runtime. Startup Stop/Quit
returns promptly; other dequeued controls are restored to the normal control
queue. Startup acceptance is fenced by the output selection/health gate, not by
the playback revision, so Pause/seek/navigation received during a delayed open
cannot discard a healthy candidate. Stale or unhealthy candidates are retried
when the readiness watch publishes a current candidate. Candidates are adopted
only under the playback coordinator followed by
the audio selection gate. Candidate sinks start paused and receive current
master volume before the prepared source is appended. The Player retains the
accepted stream lease until a later replacement has stopped the old sink.

For a loaded track, output migration prepares the same current entry while the
old sink plays. It captures logical position only after preparation succeeds,
temporarily suspends consumption, applies a seek to the uncommitted decoder on
a blocking worker, then revalidates playback revision, source ID, and output
generation before acceptance. Output migration does not advance the user-seek
EOF fence or discovery state. EOF publication holds the EOF stamp through the
retirement check and durable queue insertion, in stamp -> retirement -> events
order. Handoff takes playback coordinator -> inbox -> EOF stamp, drains under
that stamp, then retires the source; it holds no event-queue guard while waiting
for the stamp. Thus EOF either becomes durable before handoff drains it, or
source retirement suppresses its later publication. If a normal EOF wins before acceptance, migration
is discarded and normal navigation remains authoritative. Pending load, user
seek, or deferred seek delays migration. Failed or stale migration retains the
old sink and restores its latest queued intent under the coordinator/inbox
locks; Pause therefore wins a queued Play/then-Pause race. A seek cancellation
releases suspension independently of the seek result. An unchanged failed
attempt is not retried in a loop. Explicit new context may retry.

The migration worker handle is supervised along with its event channel. A
closed channel, panic, or failed result follows the same recovery path. A
cancelled worker remains owned until it has returned; this keeps an uninterruptible
blocking pre-seek bounded to one worker and prevents adoption of stale work.
Player exit paths reap the pending migration before returning. Output handoff
updates cache fields while guarded, then persists only after coordinator, EOF,
and output-selection guards have been released.

Volume is a separate watch mailbox: changing it does not advance playback
revision or interrupt migration. It is clamped to 0-100 and applied live and on
every accepted output. The TUI does not yet expose output runtime health; logs
report requested/resolved device names, generations, acceptance, and failure.
Automatic topology monitoring/restoration remains deferred.
