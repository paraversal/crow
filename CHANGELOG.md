# Changelog

All notable changes to Crow are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and Crow uses
[semantic versioning](https://semver.org/).

## [Unreleased]

### Added
- **Text previews scroll through the whole file** and color far more languages, `just` included,
  found by file name, extension or first line. Long lines shrink to fit the preview, then wrap;
  View ▸ Fit Preview Text to Width turns that off and scrolls sideways.
- **An audio player in the preview** of every format macOS can play: play and pause, a bar to click
  or drag, the time and the length. It never starts by itself and stops when the preview goes away.

### Changed
- **Search is faster.** Searching names takes about half as long, because only results have
  their details read. Searching contents reads less too, and uses up to 12 threads instead of 8.
- **Folder sizes update many times faster.** When something changes, Crow reads only the folders
  that changed and takes the rest from what it already measured, also after a relaunch. A first
  measurement uses several threads.
- Crow starts no new folder-size walk while the Mac is busy or running hot, and says so in the
  bottom bar. Calculate Folder Sizes still measures.

### Fixed
- The window no longer freezes while folder sizes are on and much is changing on disk.
- Folder sizes no longer all go out of date at once when the disk is busy or after Crow was closed
  for a while: changes macOS dropped are looked up in its history instead of measuring everything again.
- The folder-size cache is written every few minutes instead of every few seconds.
- Deleting every hard link to a file outside Crow removes the last one's row within about a
  second. macOS sends no event for that delete, so the row stayed until the folder was reloaded.

## [0.3.0] - 2026-12-14

Paired panes, Finder tags, the Trash and Recents, editable Info, Connect to Server, Compress,
aliases and sharing.

### Added
- **Paired panes:** ⌘\ splits a tab into two folders side by side. ⇧Return opens a folder or
  reveals a file on the right, ⌥Return switches panes, ⇧⌘\ swaps their sides, and ⇧⌘C and ⇧⌘M
  copy or move the selection to the right pane. Drag the divider to resize; ⌘W closes the
  focused pane first.
- **Finder tags:** Tags… adds and removes them with Finder's colours, the right-click menu has
  Finder's row of colour dots, one Undo reverses the change, and rows and the sidebar show the
  dots.
- **The Trash as a place** in the sidebar and Go menu, showing every volume's Trash with Date
  Trashed and Original Location; **Put Back** (Cmd-Delete there) returns items where they came
  from. Reading the Trash needs Full Disk Access.
- **Recents** (Shift-Cmd-F) lists the documents in your home folder you have opened, newest
  first, and narrows by name as you type.
- **Date Created** and **Date Last Opened** columns and sorts in List view.
- **Editing in Info:** permissions (with Apply to Enclosed Items), Locked, Hide extension and
  Open with, including Change All….
- **Connect to Server…** mounts SMB, AFP, NFS and WebDAV shares through macOS, which signs you
  in; favorite and recent servers are listed.
- **Compress** the selection to a ZIP beside it, as Finder makes it ("a.txt.zip", "dir.zip",
  "Archive.zip" for several items), with tags and extended attributes kept. It runs in the copy
  queue, can be cancelled without leaving a partial archive, and Undo trashes the archive.
- **Make Alias** (Ctrl-Cmd-A) and **Make Symbolic Link** put an alias or a link beside each
  selected item; **Show Original** (Cmd-R) goes to the item an alias or link points at, and an
  alias to a folder opens in Crow.
- **Show Package Contents** opens an application, `.rtfd` document or other package as a folder.
- **Share…** sends the selection by AirDrop, Mail, Messages or any other service, from a popover
  beside the row, the File menu, the palette or a toolbar pin.
- **Force Eject:** a disk that is in use names what is using it and offers to eject it anyway.
- **Open With** in the right-click menu lists the default app first, then the other apps for the
  selected files; Other… and File > Open With… pick from every installed app by typing.

### Changed
- **Settings** has a Finder-style sidebar that runs to the top of the window, with the search
  field inside it.
- Activity labels wrap instead of squeezing file names to nothing; very long names are cut
  in the middle. A running or waiting job's buttons sit under its label.
- The buttons that hide and show the two sidebars are panel icons with a bar on their side,
  instead of chevrons.
- Locked items behave as in Finder: moving one to the Trash asks first, rename and move say it
  is locked, Copy and Duplicate make a locked copy, and permanent delete names them.
- Crow follows Finder's package rule: folders whose type macOS calls a package (applications,
  `.rtfd`, Logic and Xcode projects, sparse bundles…) open as single items instead of as folders.
- **System** follows what mood-engine applied, not only the selection in
  `~/.local/state/themes/current.json`: a scheduled mood and a fade between a dark and a light
  theme never write that selection, so Crow stayed on the previous theme. It reads
  `~/.local/state/mood-engine/applied.json` now, and a theme picked in Crow still wins.

### Fixed
- Eject works on network shares.
- Edits to config files that are symlinks, as dotfile managers make them, reload live, and
  Crow's own changes keep the link.
- Tabs showing a volume that is ejected or unmounted go to your home folder instead of showing
  an error.

## [0.2.0] - 2026-12-10

Space, iCloud downloads, a History you can read and open, safer Undo and copies, and the
folder-size fixes that were planned as 0.1.1.

### Added
- **Space** (Cmd-5, View > as Space, "Show Space Used"): what takes the room in a folder or on a
  volume, as bars sorted by size on disk. The scan reads metadata only (nothing is downloaded),
  counts hard links once, stays on one volume, says when it goes out of date, and can be
  stopped from its ring in the bottom bar or with Esc. Open a folder in it to drill in; Esc or
  any other view goes back.
- **iCloud**: an iCloud Drive section in the sidebar (only while iCloud Drive is on), and
  Download Now, Remove Download and Keep Downloaded in the context menu, File menu and palette.
  A folder download shows "Downloading n items" in the bottom bar.
- The favorites block can be moved among the other sidebar sections with `favorites` in
  `[sections] order`.
- **History rows open** (Right arrow or the chevron) to list their items: where each was and
  where it is now, size, date and a peek, with Quick Look (Space) and Show in Folder or Show in
  Trash (Cmd-R) on the item's current copy. Also in the View and Go menus and the palette.
- GitHub issue templates for bug reports and feature requests.

### Changed
- History rows name their items ("Trash “a.png”, “b.png” and 4 more") with the source folder,
  the target and the time underneath; rows that would read the same also show size or date.
- One quiet indicator in the bottom bar serves a Space scan, a folder download and folder sizing.
- The Git mark on a folder row is only a mark; Review is in the folder's context menu
  ("Review Git Changes…").
- Copies and moves between volumes stop at an item they cannot copy and name it, instead of
  skipping it. Named pipes and Unix sockets are skipped and counted in the status line; a move
  that skipped anything leaves the whole original in place and makes an undoable copy, and a
  complete move sends the original to its volume's Trash.

### Fixed
- Undo checks that a path still holds the file Crow acted on, and stops with "changed outside
  Crow" instead of moving or trashing a different file that took its name (for example a Trash
  slot reused after Finder's Put Back).
- An Undo that stops partway keeps what it already reversed: the entry shrinks to the items
  still done, the undone items get their own entry, and Redo puts them back.
- Folder sizes no longer flicker back to "--" or reset on their own: they survive dropped file
  events, are re-measured only for the folder that changed and at most every 30 seconds, and
  load from the cache before the first window paints. Rows waiting for a first size show a
  dimmed "…", and the bottom bar says "Sizing n of m folders".
- Deleting, trashing, copying or moving a folder together with its selected contents acts on the
  folder once, instead of failing or acting twice.
- Disk images and other read-only volumes no longer show free space.
- Activity: Undo names the entry to undo first when a later entry trashed the item; later
  entries follow a rename that was undone; a failed redo is dropped; Undo buttons show disabled
  while a job runs; Empty Trash failures say so once; a redone entry returns to its own row.
- The Git ahead/behind count stops when its refresh is cancelled, instead of running on in the
  background.

## [0.1.0] - 2026-11-24

The first public release: a Finder-style file explorer for macOS that is fast on very large
folders, keyboard-first, and themeable. Free software under the GPL-3.0-or-later.

### Browsing
- List, Columns, icon grid and Gallery views, with per-folder settings, tabs and a sidebar of
  favorites, Projects, tags and saved queries.
- Folders of 100,000 files open and scroll smoothly; a folder deleted while it is shown is handled.
- A path bar you can drag from and edit, Quick Look-style preview, and an Info pane.

### Search and navigation
- Command palette (Cmd-K) for commands, folders and files; filename and content search with
  Home, Folder and Spotlight scopes, in resizable columns; saved queries as live sidebar destinations.
- Finder's keys first, with an optional Vim layer on top; every command has a menu item, a
  palette entry and a rebindable key (Settings > Keyboard, `keys.toml`).

### File operations
- Copy, move, trash, rename and batch rename with preview, all undoable. Nothing is overwritten in
  place and deletes go to the Trash. Copies run in a resumable queue with pause and conflict choices.
- Drops from other apps, and spring-loaded folders.

### Look and feel
- Built-in themes (Finder Light/Dark, Catppuccin, Gruvbox, Solarized, Rosé Pine) plus any theme
  in `~/.config/themes`; icon packs (SVG or PNG, layered in order); motion and sound settings.
- Five sidebar styles (ledger lines, cards, accordion, floating panel, pills), group icons, and an
  opt-in Shelf for carrying files between folders.
- Settings window and plain-text config files in `~/.config/crow` with live reload.

### Integrations
- Read-only Git status and review, iCloud Drive download status, Finder tags, and Rhai plugins.

### Known limitations
- The app is **not signed or notarized** (no paid Developer ID). macOS blocks the first open;
  see [docs/install.md](docs/install.md). Permissions you grant (Full Disk Access, Desktop,
  Documents) may have to be granted again after each update.
- No AirDrop and no iCloud Drive sharing.
- The Intel half of the universal build is compiled but has not been run on an Intel Mac.

[Unreleased]: https://github.com/paraversal/crow/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/paraversal/crow/releases/tag/v0.3.0
[0.2.0]: https://github.com/paraversal/crow/releases/tag/v0.2.0
[0.1.0]: https://github.com/paraversal/crow/releases/tag/v0.1.0
