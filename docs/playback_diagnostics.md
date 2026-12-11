# Diagnosing a playback pause

On Windows, open the current session log under `%APPDATA%\bandmix\logs`.
Record the local time of the pause and whether audio, the terminal display,
or both stopped. Log timestamps use UTC.
Redact URLs and query strings before sharing logs; existing error messages and
dependency diagnostics can still contain them.

- For silence between songs, find `track_eof_handled`, `natural_consumed`,
  `natural_navigation`, and `load_complete`. The EOF event reports how long the
  player spent handling the notification, not how long it waited to receive it.
  Track IDs identify the destination when the same request revision spans
  several automatic transitions. `preparation_ms`
  includes task scheduling and result handling. `commit_ms` measures the
  time spent reaching and committing the new source, not its first audible
  sample. Look for `track_prepare_start`, `track_reader_ready`, and
  `track_prepare_complete` to narrow down the preparation cost.
  Reader setup time does not distinguish a slow network from slow cache access.
  `hard_seek_complete` reports preparation and commit timing for a seek.
- `preparation_pending` is emitted once per load or seek after two seconds
  without handling its result. `task_finished=true` means the task has already
  finished, even if the player loop has not processed it yet.
- `playback_position_stalled` means the player's reported position stayed
  unchanged for at least two seconds while playing. The warning includes
  `sink_empty` to help distinguish a drained queue from a source that is still
  present. `playback_position_resumed` records
  renewed movement on the same source. This is not an audio-device measurement.
- `player_loop_gap` or `tui_frame_slow` identifies a delay of at least 500 ms
  in the corresponding loop. Each loop emits at most one such warning per
  10 seconds. The terminal event breaks down time spent in
  snapshot, setup, draw, and input. A loop that never returns cannot emit its
  own gap event; preserve the log and note where it stops.
