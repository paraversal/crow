# Crow

**Everything you like about Finder. Nothing you’ve learned to put up with.**

<picture>
  <source srcset="docs/media/hero-dark.webp" media="(prefers-color-scheme: dark)">
  <img src="docs/media/hero-light.webp" alt="Crow in column view, previewing a photo">
</picture>

Crow is a finder-style file manager for macOS that keeps Finder's general layout philosophy but adds speed, predictability, a plugin system, a keyboard-first layer, split-pane view, and tons of customisability.

[Download](https://github.com/paraversal/crow/releases/latest) · [Install guide](docs/install.md) · [Website](https://paraversal.github.io/crow/) · [Manual](https://paraversal.github.io/crow/manual/) · [All features](docs/features.md)

## What it does

<table>
<tr>
<td colspan="2"><picture><source srcset="docs/media/space-dark.webp" media="(prefers-color-scheme: dark)"><img src="docs/media/space-light.webp" alt="Space view of a home folder: Movies at 6 GB on top, then Pictures and Music, each with a bar and its share"></picture><br><b>Space view shows sizes of subfolders</b> - ⌘5, on any folder or drive.</td>
</tr>
<tr>
<td colspan="2"><picture><source srcset="docs/media/split-dark.webp" media="(prefers-color-scheme: dark)"><img src="docs/media/split-light.webp" alt="Split view: a folder of photos as icons on the left, Documents in column view on the right"></picture><br><b>Split view</b> - ⌘\, two folders side by side, with keys to copy or move across</td>
</tr>
<tr>
<td width="50%"><picture><source srcset="docs/media/palette-dark.webp" media="(prefers-color-scheme: dark)"><img src="docs/media/palette-light.webp" alt="The command palette listing folders"></picture><br><b>Palette</b> - ⌘K, for Folders, files and every command</td>
<td width="50%"><picture><source srcset="docs/media/search-dark.webp" media="(prefers-color-scheme: dark)"><img src="docs/media/search-light.webp" alt="Search results with content hits"></picture><br><b>Search as you type</b> - Names and contents, while skipping the junk</td>
</tr>
<tr>
<td><picture><source srcset="docs/media/view-gallery-dark.webp" media="(prefers-color-scheme: dark)"><img src="docs/media/view-gallery-light.webp" alt="Gallery view"></picture><br><b>Four views, remembered per folder.</b> Icons, list, columns and gallery, with Preview and Info beside them.</td>
<td><picture><source srcset="docs/media/git-rows-dark.webp" media="(prefers-color-scheme: dark)"><img src="docs/media/git-rows-light.webp" alt="Three files in a list: a ? badge on a new file, an ignored file tinted, an M badge and the lines changed on a modified one"></picture><br><b>Git, in the listing.</b> Badges, lines changed and a diff beside the file, from an optional bundled plugin.</td>
</tr>
<tr>
<td><picture><source srcset="docs/media/persona-developer-dark.webp" media="(prefers-color-scheme: dark)"><img src="docs/media/persona-developer-light.webp" alt="Crow set up for a developer"></picture><br><b>Make it yours.</b> Themes, icon packs, five sidebar styles, a Vim layer, rebindable keys.</td>
<td><picture><source srcset="docs/media/persona-photographer-dark.webp" media="(prefers-color-scheme: dark)"><img src="docs/media/persona-photographer-light.webp" alt="Crow set up for a photographer"></picture><br><b>Same app, another look.</b> A photographer’s setup: a floating-panel sidebar, Lucide icons and Rosé Pine, all from settings.</td>
</tr>
<tr>
<td><picture><source srcset="docs/media/sidebars-closed-dark.webp" media="(prefers-color-scheme: dark)"><img src="docs/media/sidebars-closed-light.webp" alt="Both sidebars closed"></picture><br><b>Two sidebars, both closable.</b> A button at each edge (or ⌃⌘S and ⇧⌘P) hides favorites on the left and Preview, Info and Git Diff on the right.</td>
<td><picture><source srcset="docs/media/info-dark.webp" media="(prefers-color-scheme: dark)"><img src="docs/media/info-light.webp" alt="The Info tab for two selected photos"></picture><br><b>Details on demand.</b> Preview, Info and a Git diff in the right sidebar, with totals and shared tags for a multi-selection.</td>
</tr>
</table>

## Crow vs Finder

**What works as in Finder**
Sidebar, tabs, Quick Look, Recents, spring-loaded folders, iCloud status, and drag and drop. Trash by default, with Put Back. Permissions, Locked and default apps editable in Info. Connect to Server for SMB, AFP, NFS and WebDAV shares. AirDrop and Share…, Open With, Compress to ZIP, Make Alias and Show Original. Apps and other packages open as single items, with Show Package Contents. Date Created and Date Last Opened columns. Finder tags: colour dots on rows and in the sidebar, the colour row in the right-click menu, and Tags… to add or remove any tag.

**What Crow adds**
- A ⌘K Palette for folders, files and all commands; `/` to filter the folder you’re in.
- Two folders side by side in one tab (⌘\), with a key to copy or move across.
- Content search with live results and visible skip rules.
- Undo for every file operation, trash and batch rename included; a pausable copy queue, with conflict resolution *before* the copy starts.
- A Vim layer, and every key rebindable.
- Space View (⌘5): what takes the room in a folder or on a drive.
- Consistent, predictable views that follow the folder, explicitly edited in `views.toml`.
- Git badges, lines changed, a diff tab and a review sheet; a Projects section for the sidebar that shows all repositories in one folder.
- An editable path bar (like in Windows Explorer).
- Open Terminal Here, New File, Create Symlink options in the context menu.
- Themes and looks that go far past light, dark and an accent colour: ten built-in themes plus any Base24 theme; five sidebar styles; icon packs layered over Outline or Finder icons; your own font, size and translucency; motion and sound.
- A Shelf in the sidebar for carrying files between folders, saved searches that become sidebar places, and a gallery view that compares two files side by side.
- Plain-text config with live reload.
- Plugins for new columns, previews and sidebar sections.

**What Finder does that Crow doesn’t (yet)**
iCloud sharing, Quick Actions and Services, Spotlight smart folders, extracting archives inside Crow, Time Machine, Finder extensions such as Dropbox badges. The full list is in [docs/features.md](docs/features.md).

## Fast

<!-- Speed clips: upload docs/media/big-folder.mp4 and docs/media/search-speed.mp4 through GitHub's web editor and put the two user-attachments links here, one per line (a committed .mp4 only shows as a link). -->

https://github.com/user-attachments/assets/03e0eb23-7d59-47d6-9f4c-9fa4c1afc616

https://github.com/user-attachments/assets/a8f2a428-3096-4e81-90f6-41163c87e90f

Rendering is on the GPU: a folder of 100,000 files paints its first rows in about 10 ms and scrolls with a 99th-percentile frame of about 9 ms at 120 Hz (the project’s own bench, [docs/testing.md](docs/testing.md#performance)). Search walks 200,000 nested files in about 1.5 s with the first hit in a millisecond or two. Matching uses ripgrep’s libraries and an fzf-style matcher, in-process.

## Install

Crow needs macOS 14 or later. It is not currently signed or notarized, so macOS asks you to approve the first open; the [install guide](docs/install.md) has the steps in case you need them. Alternatively, you can build from source.

```bash
brew install --cask paraversal/tap/crow    # or download the DMG from Releases
```

From source:

```bash
./scripts/fetch-gpui.sh && ./scripts/bundle.sh --install    # Crow.app in /Applications and `crow` on your PATH
```

`crow ~/Downloads` opens a folder, `crow notes.txt` reveals a file, `crow` alone brings Crow to the front.

## Documentation

| | |
| --- | --- |
| [Manual](https://paraversal.github.io/crow/manual/) | Getting started and every task, with screenshots |
| [Features](docs/features.md) | Everything Crow does today |
| [Keys](docs/keys.md) | Every shortcut, Finder and Vim layers |
| [Configuration](docs/configuration.md) | The TOML files and every key; a [commented sidebar example](docs/examples/sidebar.toml) |
| [Themes and icon packs](docs/themes.md) | Built-in themes, the global index, writing your own |
| [Plugins](docs/plugins.md) | Writing a package |
| [Motion](docs/motion.md) | What moves, and in which mode |
| [Architecture](docs/architecture.md) | Crates, threads, file operations |
| [Testing](docs/testing.md) | Tests, fuzzing, bench, hand checks |
| [Changelog](CHANGELOG.md) | What shipped |

## Status

Version 0.3.0. Crow is a daily driver for its author, but young: expect rough edges, and please [open an issue](https://github.com/paraversal/crow/issues) for any you find.

## Development

```bash
cargo fmt --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
```

See [CONTRIBUTING.md](CONTRIBUTING.md) and [AGENTS.md](AGENTS.md).

## Licence

[GPL-3.0-or-later](LICENSE). Third-party notices are in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).
