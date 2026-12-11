# Same-album lookahead

Bandmix prepares one candidate while a track is playing. It uses that result
only if the normal automatic advance selects the exact prepared successor and
both tracks belong to the same album. The candidate stays outside the audio
queue until then. Manual skips, album changes, and unfinished or failed
preparation use the ordinary load path. No listening history is changed by
lookahead itself.

This can shorten the gap between tracks, but it is not gapless playback. The
player still handles the end-of-track event before starting the next song. It
prepares early, so a skip can discard preparation that had already started.

## Windows playback check

After installing a test build, open the session log under
`%APPDATA%\bandmix\logs`. Use a multi-track album and let a track finish
naturally. Look for `lookahead_attempt`, then `lookahead_used` at the handoff,
and confirm that the expected next track plays. If the preparation misses its
deadline or fails, confirm that playback continues via normal loading instead.

Repeat with a manual Next, a manual Previous, and an automatic album change.
Those transitions must not log `lookahead_used`. During another same-album
track, pause and resume, seek, and change audio outputs. Verify that no old
prepared track plays and that later eligible transitions can use lookahead.
Avoid sharing raw logs without redacting URLs and query strings.
