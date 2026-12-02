# PLAYR-2: Mute must do nothing while the Spotify app is being stopped

Status: Done (test passed 2026-12-02)

**Problem:** pressing mute during a stop still set Spotify's volume to 0.
**Fix:** mute is ignored until the stop finishes (`src/spotify_remote.rs`).
**Test:** `mute_does_nothing_while_the_app_is_being_stopped` in `tests/spotify_app.rs`
