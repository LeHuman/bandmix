# Playback cache recovery

Bandmix keeps the playback position in `player_cache.bin` and the selected
track and listening history in `discovery_cache.bin`. On Windows, these files
are under `%APPDATA%\LeHuman\bandmix\data`. The binary format and existing
cache versions are unchanged.

A save writes and syncs a temporary file beside the destination before
replacing it. Before replacing a readable primary, Bandmix writes that
previous save to the `.bin.bak` sidecar. A missing or corrupt primary does not
replace a good backup. On startup, Bandmix loads the primary first, then tries
the backup if needed. A legacy file can supply the initial data if the
canonical file is absent and no usable backup takes precedence. Recovery reads
the files without deleting them. The next successful save writes the primary.

Recovery restores the last available good save, not changes that never made
it to disk. Playback position and listening history are separate files, not a
single transaction. The cache lock coordinates builds that use this save
protocol; do not run an older build concurrently against the same cache files.
If a cooperating writer holds the lock too long during startup, Bandmix tries
to load a read-only snapshot and disables cache writes for that session.
Atomic replacement reduces the risk of damage on abrupt exit. It does not
guarantee that every write survives a power failure on every filesystem.
