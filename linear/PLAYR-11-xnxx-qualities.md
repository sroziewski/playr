# PLAYR-11: Only 240p and 360p offered on xnxx

Status: Done

The page links only to its small files. The better qualities (480p, 720p, 1080p) are an HLS playlist whose signed address the site's own player asks for at `/html5player/getvideo/<id>/<cdn>`.

## Done when
1. The quality menu has all qualities the site offers; the default is the best one up to 1080p, as on other sites. While Via server is on, all web pages (not YouTube) start at 720p at most; more can still be chosen.
2. Everything is asked for only by the route in use (via the server or not), and not at all once it is switched.
3. When the player's address or the playlist fails, the direct links still play; without any, yt-dlp's reason is told.
4. Only a letters-and-digits id, a numeric cdn and https addresses are used. A single file wins over HLS of the same height.
