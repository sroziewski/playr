# PLAYR-9: Video through the server lags

Status: Done (tests passed 2026-12-03; speed over a slow connection not measured again)

The connection's speed varies (about 30 to 800 KB/s measured). While Via server is on, up to 16 MiB per stream is downloaded ahead instead of 2, and after running dry reading waits for 1 MiB or 2.5 s. HLS recordings fetch 4 segments ahead instead of 2. Radio and other live streams keep the old buffer: they arrive only as fast as they play. Nothing changes without Via server.
