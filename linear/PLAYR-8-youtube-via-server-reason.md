# PLAYR-8: YouTube refusing the server is told as "no H.264 or AAC stream"

Status: Done (tests passed 2026-12-03; YouTube through the server not played since, needs fresh cookies)

- Without cookies: says to set a cookies file. With cookies that no longer work: says to export fresh ones.
- yt-dlp's message was dropped when it was not UTF-8.

A cookies file that cannot be read, or has no YouTube cookies, is named with the reason when YouTube refuses the server.
