<p align="center"><img src="assets/linkmover.png" width="128" alt="LinkMover"></p>

<h1 align="center">LinkMover</h1>

**English** · [Français](README.fr.md)

[![Latest release](https://img.shields.io/github/v/release/FurTorie/LinkMover?label=download)](https://github.com/FurTorie/LinkMover/releases/latest)
[![Release](https://github.com/FurTorie/LinkMover/actions/workflows/release.yml/badge.svg)](https://github.com/FurTorie/LinkMover/actions/workflows/release.yml)
![Windows 10/11](https://img.shields.io/badge/Windows-10%20%7C%2011-0078D4)

Free up space on `C:` without breaking anything. LinkMover moves a folder to another drive and leaves a
**junction** in its place: Windows and your apps keep finding the folder at its usual path, while its
content now lives on the other drive.

Made for a `C:` drive that's always full: games, Windows and app caches (NVIDIA, Docker, Discord…), videos,
downloads. LinkMover shows what takes the space, then sends it elsewhere in one click.

> The app's interface is in French.

![Analyze: the whole drive as a tree sorted by size](docs/captures/analyser.png)

## Screenshots

| | |
| --- | --- |
| ![Right-click: move, open, delete](docs/captures/clic-droit.png) | ![Move: verified copy, then a junction](docs/captures/deplacer.png) |
| Right-click: move, open, delete | Move: verified copy, then a junction |

![Links: every moved folder, by drive](docs/captures/liaisons.png)

## Download

Get **`LinkMover-Setup-X.Y.Z.exe`** from the [latest release](https://github.com/FurTorie/LinkMover/releases/latest)
and run it. No administrator rights needed: LinkMover installs for your user only, in
`%LOCALAPPDATA%\Programs\LinkMover`, with a Start menu entry and an uninstaller.

A portable `.exe` is also attached to each release if you'd rather not install anything.

The installer isn't signed with a paid certificate, so Windows SmartScreen may warn you the first time:
click **More info → Run anyway**.

## Features

**Analyze**: see what takes up space

- Scans a whole drive or folder in one pass, in parallel, and shows it as a tree sorted by size (like TreeSize).
- Size, share of the parent folder, file count and last modification for every folder; the biggest files are listed too.
- Shortcuts to each drive and to the usual suspects (`AppData\Local`, `AppData\Roaming`, `ProgramData`…).
- Right-click: show only this folder, move it, open it in Explorer, copy its path, **delete it**.

**Move**: send a folder to another drive

- Verified copy, then the original is replaced by a junction.
- Optional backup before moving.
- Closes the apps that use the folder, can stop a Windows service during the operation.
- **Force** mode: closes any program that locks the folder (optionally Explorer and other parts of Windows too).
- An interrupted copy resumes where it stopped.

**Links**: every junction, by drive

- Space freed on each source drive, links grouped by destination drive.
- **Restore** a folder to its original place, **move it again** to another drive, restore from a backup.
- Junctions created outside the app are imported (automatically on first launch, or with one button).

**Delete**: from the tree, on any file, folder or link

- To the Recycle Bin by default, or permanently.
- Protected files: LinkMover asks for administrator rights (UAC prompt) only for that deletion, like `sudo`,
  and takes ownership of the content if Windows still refuses.
- For a junction, only the link is removed, never what it points to.

**Updates**

- The app checks for a new version at startup and every 6 hours. One click on **Mettre à jour** downloads the
  installer, checks its SHA-256 fingerprint, installs it silently and restarts LinkMover.

## Good to know

- **Run LinkMover normally**, not from inside a packaged (MSIX) app such as Claude: junctions created in
  `AppData` from there would be invisible to other apps. LinkMover detects it and blocks the operations.
- Stopping a Windows service or touching `ProgramData` requires **Relancer en admin** (restart as administrator).
- Settings and link history are stored in `%APPDATA%\LinkMover\`.

## Building from source

Requires Rust (stable, edition 2024) on Windows.

```powershell
cargo build --release
```

The executable is `target\release\linkmover.exe`. To build the installer as well, install
[Inno Setup 6](https://jrsoftware.org/isinfo.php) and run:

```powershell
& "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe" /DAppVersion=0.1.0 installer\linkmover.iss
```

## Releasing a new version

1. Bump `version` in `Cargo.toml`.
2. Push (or merge) to `main`.

The [Release workflow](.github/workflows/release.yml) builds the app and the installer, then publishes the
`vX.Y.Z` release with the installer, the portable exe and their `.sha256` files. Installed apps pick it up on
their own. Only a version change triggers a build: other pushes (code, docs, workflow) don't start the workflow at
all, or stop after a few seconds' check if `Cargo.toml` changed without a new version. To test the installer without
publishing, run the workflow by hand (**Actions → Release → Run workflow**) on another branch than `main`.

## Code layout

| Path | Role |
| --- | --- |
| `src/main.rs` | Interface and settings |
| `src/tree.rs` | Drive/folder analysis (tree sorted by size) |
| `src/jobs.rs` | Long tasks: move, restore, relocate |
| `src/ops.rs` | Disk operations: copy, junctions, free space |
| `src/procs.rs` | Finding and closing the programs that lock a folder |
| `src/delete.rs` | Deletion from the tree, with elevation when needed |
| `src/update.rs` | Update check and install |
| `src/history.rs` | Link history |
| `assets/` | Logo (`make_icon.py` regenerates `linkmover.ico` and `linkmover.png`) |
| `build.rs` | Embeds the logo in the exe |
| `installer/linkmover.iss` | Inno Setup installer script |
| `vendor/winit` | Patched winit (window growing in a loop between two screens, see `vendor/winit/LINKMOVER.md`) |
