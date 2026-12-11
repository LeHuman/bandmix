# Bipolar Cursor Navigation Architecture

## 1. Conceptual Model

The system manages two categories of tracks: **Unheard (New)** and **Heard
(Archive)**. It maintains two independently growing sequences rather than a
single list that is filtered and shifted.

### The Dual-Queue Structure

- **Unheard Queue (F)**: Tracks not yet listened to, appended at the tail.
- **Heard Queue (T)**: Tracks already listened to, appended at the tail.

### The Cursor

The live `NavigationCursor` contains a queue, an index, and a validity flag.
The persisted compatibility cursor is an `isize`: nonnegative values identify
an index in Unheard; negative values identify an index in Heard using
`index = abs(value) - 1`.

**Visual Layout:**
`... T[2] | T[1] | T[0] || F[0] | F[1] | F[2] ...`

## 2. Technical Implementation

### State Management

Navigation state is protected by one mutex so discovery workers and user
navigation can update the selection and queues atomically. The simplified
shape is:

```rust
struct NavigationState {
    selected_id: Option<u32>,
    cursor: NavigationCursor,
    unheard_queue: Vec<u32>,
    heard_queue: Vec<u32>,
}
```

### Discovery Pipeline

1. **Album admission**: Apply the session-only CLI blacklist and saved genre
   policy to album tags before the album enters track processing. CLI
   exclusions take priority. Confirmed saved-policy changes apply only to
   albums admitted afterward; current and queued songs are not re-filtered.
2. **Track validation**: Keep valid tracks from admitted albums.
3. **Deduplication**: Use the track-location map to avoid duplicate queue
   insertion.
4. **Classification**:
   - If `is_heard`, append to `heard_queue`.
   - Otherwise, append to `unheard_queue`.
5. **Stability**: Appending to the tail preserves the meaning of existing
   positions in each queue.

### Navigation Rules

Navigation also updates listening history:

- **Next**: Mark the loaded player's track ID as heard, then select the next
  discovery entry. Natural completion marks the finished source's track ID.
- **Previous**:
  1. Snapshot the departing and arriving track IDs before changing either
     queue.
  2. Update both tracks' persisted heard/unheard classification without
     changing either live queue's membership or order.
  3. Select the arriving track at its existing queue position and persist the
     updated listen state and selected identity.
  4. If there is no previous item, leave the selection and listen state
     unchanged.

An explicit `--seek-back` request can move the initial selection backward
from the first unheard track into the heard section.

### Persistence and Restore

The discovery cache (`TrackCache` v3) stores heard track IDs, the selected ID,
and a signed compatibility cursor. The live navigation code uses
`NavigationCursor` for queue, index, and validity.

At startup, discovery rebuilds queues in provider order using persisted heard
classification. It skips heard tracks and selects the first eligible unheard
track. If that track is the saved selection and its URL matches the cached
player URL, the player attempts to resume its cached position. Otherwise, it
starts the chosen track from the beginning. Cached seeking is best-effort and
can fail if the source does not support it. A change of calendar date does not
clear the saved selection or heard history.

Provider order means Bandcamp's page and album order, followed by track number
within each album. It does not imply a separate release-date sort. If discovery
ends without an eligible unheard track, startup has no playable selection; it
does not fall back to a heard track. A track selected by Previous is persisted
as unheard. The cache does not persist full historical queue order, so a
restart rebuilds ordering from discovery input order and classification.

If `did_reset` is true, the player applies a best-effort seek to `0:00` on the
prepared source before appending it to the player. This prevents a stale
`PlayerCache` timestamp for the same URL from being restored.

## 3. Key Properties

- **Complexity**: Next and Previous are O(1) for cursor movement. Previous
  also updates the two tracks' persisted classification. Startup scans until
  the first eligible unheard track or discovery ends.
- **Stability**: Background appends to the tail do not shift the meaning of
  existing cursor positions.
- **UX**: Heard tracks remain available for navigation without deleting
  discovery content.
- **Concurrency**: Mutex-protected state ensures atomic cursor and persistence
  updates. Previous does not reorder either live queue.
