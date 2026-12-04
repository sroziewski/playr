# PLAYR-12: Title and link visible to other programs

Status: Done

## Done when
1. While Via server is on, the window title (taskbar, Alt+Tab) is only "playr"; off, it shows the title as before. Turning it on or off changes it at once.
2. The link is never in yt-dlp's command line: yt-dlp reads it from its standard input. The answer and the errors stay the same.
3. Left as before, in the command line: searches with non-English letters or " #", and links whose host has non-English letters, as yt-dlp would read those wrongly. Non-English letters later in a link are percent-encoded.
