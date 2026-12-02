# PLAYR-3: Tests fail on a Linux server

Status: To do

The 2026-12-02 run of `441fd17` on the Linux server failed in 12 test groups: bitrate, history, hls_play, lists, player, privacy, resume, sites, tray, via, youtube_lists, ytdlp_offline.

- Many say `audio device: The requested audio device is not available`: the server has no sound device.
- Not explained yet: the `tray` windows, and in `via`: `paths_are_written_as_ssh_reads_them`, `the_ssh_arguments_open_a_local_socks_port_and_run_cat`.

**Done when:** each failure has a known cause, and the tests pass or are skipped there with a reason.
