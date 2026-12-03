# PLAYR-1: Encrypt what goes through "Via server" with AES-256

Status: In progress

## Goal
Nobody between this computer and the user's server can read which link is played, even inside SSH.

## Done when
1. playr makes a random AES-256 key when there is none, and never overwrites one. A damaged key file is an error that names the file.
   - Windows: `%LOCALAPPDATA%\playr\via-aes.key`
   - Linux: `$XDG_CONFIG_HOME/playr/via-aes.key`, else `~/.config/playr/via-aes.key`, mode 0600
2. "Encrypt links with AES-256" in the server window turns it on or off. It starts on and is remembered. Settings saved before it existed count as on.
3. The server gets the key through SSH, only when it lacks it, never in a command line. It keeps it in `~/.config/playr/keys/<id>.key` (under `$XDG_CONFIG_HOME` if the server sets that), mode 0600, folder 0700.
4. Addresses and all data are sealed (files, streams, yt-dlp). Changed, cut-off or replayed data is refused.
5. When encryption cannot start, opening fails with a clear reason. Nothing is sent unencrypted.
6. With it off, everything works as before.

## Not covered
The way from the server to the website: its host name, and a whole `http://` link, are visible there.

## Files
`src/via_relay.rs`, `src/via_relay.py`, `src/via.rs`, `src/ui_via.rs`
