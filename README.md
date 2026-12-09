# playr

Light, fast media player for video files, audio files and internet radio, built on
pure-Rust demuxers and decoders. It ships as one executable with no codec DLLs.

## Install

Both installers work per-user and need no administrator rights or sudo. They build playr
with `cargo` (from [rustup](https://rustup.rs)), install it with its icon, and register it
for media files so that **right-click > Open with > playr** works. Run either one again to
update.

### Windows 11

Double-click `install\windows\install.cmd`, or:

```powershell
powershell -ExecutionPolicy Bypass -File install\windows\install.ps1
```

This installs to `%LOCALAPPDATA%\Programs\playr` and adds a Start menu entry. Windows 11 does
not let a program make itself the default player, so if you want playr as the default, choose
it under *Settings > Apps > Default apps > playr*. To uninstall, use *Settings > Apps >
Installed apps*, or run `install.cmd -Uninstall`.

### Linux (Ubuntu)

```sh
bash install/linux/install.sh --install-deps   # --install-deps apt-gets the build packages once (sudo)
```

This installs to `~/.local/bin` and adds a desktop entry and icons under `~/.local/share`.
To make playr the default for a file type, open the file's *Properties > Open With*. To
uninstall, pass `--uninstall`.

The build needs Rust 1.95 or later (`rustup update stable`). *To tray* (T) shows its icon on
KDE and on GNOME with the AppIndicator extension, which Ubuntu turns on by default. On Wayland,
or without a tray, the window is minimized instead.

Both scripts also accept a binary that is already built: `-Binary path\to\playr.exe` on
Windows, `--binary path/to/playr` on Linux.

## Decoding on the graphics card

H.264 video (and HEVC, where Windows has the HEVC Video Extensions) is decoded on the graphics
card where the system allows it. The information line then shows *GPU*. On Windows this uses
Windows' own Media Foundation decoder with Direct3D 11, so no DLLs ship with playr. On Linux
it uses Vulkan Video, which is built only with `--features hw-linux`. That feature compiles
C++ (the vk-mem allocator), so a default Linux build decodes in software. When the card cannot
decode a video, or stops part way through, playr decodes it on the processor instead. Set
`PLAYR_HWDEC=0` to always decode on the processor.

## Build and test

```sh
cargo build --release
cargo test
```

The icon is drawn by `assets/make_icon.py` (requires Pillow), which writes `playr.svg`,
`playr.png` and `playr.ico`.
