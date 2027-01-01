//! Embedded Lucide stroke icons, tinted with a theme role.
//!
//! Icons are Lucide 1.72.0 (https://lucide.dev), unmodified, except the two sidebar
//! toggles (a panel with a short bar, drawn in Lucide's style). Lucide is ISC-licensed; the notice is `assets/icons/LICENSE` and ships in the app
//! bundle's Resources.

use std::borrow::Cow;
use std::path::Path;

use crow_theme::Theme;
use gpui::{AssetSource, Result, Rgba, SharedString, Svg, prelude::*, px, svg};

use crate::style::color;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Glyph {
    Back,
    Forward,
    /// The sidebar toggles: a panel with a short bar on the side it hides or shows.
    SidebarLeft,
    SidebarRight,
    Grid,
    List,
    Split,
    Columns,
    Gallery,
    /// The Space view: bars of decreasing length.
    Space,
    Search,
    GoTo,
    ChevronDown,
    ChevronRight,
    AlertCircle,
    Trash,
    Pencil,
    Folder,
    Tag,
    Clock,
    Cloud,
    CloudOff,
    Lock,
    Home,
    Desktop,
    Documents,
    Downloads,
    Applications,
    Movies,
    Music,
    Pictures,
    Public,
    Library,
    Developer,
    /// The startup disk in Locations.
    Drive,
    /// Any other volume in Locations.
    ExternalDrive,
    /// The sidebar's Trash place while it holds items (`Trash` when empty).
    TrashFull,
    /// The toolbar's folder-menu button.
    More,
    NewFolder,
    NewFile,
    Paste,
    CopyPath,
    Reveal,
    Terminal,
    /// Share…: a box with an arrow up.
    Share,
    Settings,
    Palette,
    Eye,
    Keyboard,
    Puzzle,
    FileCode,
    Play,
    Pause,
}

impl Glyph {
    #[cfg(test)]
    pub const ALL: &'static [Glyph] = &[
        Glyph::Back,
        Glyph::Forward,
        Glyph::SidebarLeft,
        Glyph::SidebarRight,
        Glyph::Grid,
        Glyph::List,
        Glyph::Split,
        Glyph::Columns,
        Glyph::Gallery,
        Glyph::Space,
        Glyph::Search,
        Glyph::GoTo,
        Glyph::ChevronDown,
        Glyph::ChevronRight,
        Glyph::AlertCircle,
        Glyph::Trash,
        Glyph::Pencil,
        Glyph::Folder,
        Glyph::Tag,
        Glyph::Clock,
        Glyph::Cloud,
        Glyph::CloudOff,
        Glyph::Lock,
        Glyph::Home,
        Glyph::Desktop,
        Glyph::Documents,
        Glyph::Downloads,
        Glyph::Applications,
        Glyph::Movies,
        Glyph::Music,
        Glyph::Pictures,
        Glyph::Public,
        Glyph::Library,
        Glyph::Developer,
        Glyph::Drive,
        Glyph::ExternalDrive,
        Glyph::TrashFull,
        Glyph::More,
        Glyph::NewFolder,
        Glyph::NewFile,
        Glyph::Paste,
        Glyph::CopyPath,
        Glyph::Reveal,
        Glyph::Terminal,
        Glyph::Share,
        Glyph::Settings,
        Glyph::Palette,
        Glyph::Eye,
        Glyph::Keyboard,
        Glyph::Puzzle,
        Glyph::FileCode,
        Glyph::Play,
        Glyph::Pause,
    ];

    pub fn path(self) -> &'static str {
        match self {
            Glyph::Back => "icons/chevron-left.svg",
            Glyph::Forward => "icons/chevron-right.svg",
            Glyph::SidebarLeft => "icons/panel-left-bar.svg",
            Glyph::SidebarRight => "icons/panel-right-bar.svg",
            Glyph::Grid => "icons/layout-grid.svg",
            Glyph::List => "icons/list.svg",
            Glyph::Split => "icons/split.svg",
            Glyph::Columns => "icons/columns-3.svg",
            Glyph::Gallery => "icons/gallery-vertical.svg",
            Glyph::Space => "icons/space-bars.svg",
            Glyph::Search => "icons/search.svg",
            Glyph::GoTo => "icons/arrow-right-to-line.svg",
            Glyph::ChevronDown => "icons/chevron-down.svg",
            Glyph::ChevronRight => "icons/chevron-right.svg",
            Glyph::AlertCircle => "icons/alert-circle.svg",
            Glyph::Trash => "icons/trash-2.svg",
            Glyph::Pencil => "icons/pencil.svg",
            Glyph::Folder => "icons/folder.svg",
            Glyph::Tag => "icons/tag.svg",
            Glyph::Clock => "icons/clock.svg",
            Glyph::Cloud => "icons/cloud.svg",
            Glyph::CloudOff => "icons/cloud-off.svg",
            Glyph::Lock => "icons/lock.svg",
            Glyph::Home => "icons/house.svg",
            Glyph::Desktop => "icons/monitor.svg",
            Glyph::Documents => "icons/file-text.svg",
            Glyph::Downloads => "icons/circle-arrow-down.svg",
            Glyph::Applications => "icons/app-window.svg",
            Glyph::Movies => "icons/clapperboard.svg",
            Glyph::Music => "icons/music.svg",
            Glyph::Pictures => "icons/image.svg",
            Glyph::Public => "icons/users.svg",
            Glyph::Library => "icons/library.svg",
            Glyph::Developer => "icons/hammer.svg",
            Glyph::Drive | Glyph::ExternalDrive => "icons/hard-drive.svg",
            Glyph::TrashFull => "icons/trash-2.svg",
            Glyph::More => "icons/ellipsis.svg",
            Glyph::NewFolder => "icons/folder-plus.svg",
            Glyph::NewFile => "icons/file-plus.svg",
            Glyph::Paste => "icons/clipboard-paste.svg",
            Glyph::CopyPath => "icons/link.svg",
            Glyph::Reveal => "icons/external-link.svg",
            Glyph::Terminal => "icons/terminal.svg",
            Glyph::Share => "icons/share.svg",
            Glyph::Settings => "icons/settings.svg",
            Glyph::Palette => "icons/palette.svg",
            Glyph::Eye => "icons/eye.svg",
            Glyph::Keyboard => "icons/keyboard.svg",
            Glyph::Puzzle => "icons/puzzle.svg",
            Glyph::FileCode => "icons/file-code.svg",
            Glyph::Play => "icons/play.svg",
            Glyph::Pause => "icons/pause.svg",
        }
    }
}

/// The line glyph Finder's sidebar draws for a special folder (house for Home, a monitor for
/// Desktop…), so a native sidebar looks the way Finder's does. `None` for any other folder.
pub fn special_folder_glyph(path: &Path, home: &Path) -> Option<Glyph> {
    if path == home {
        return Some(Glyph::Home);
    }
    if path == Path::new("/Applications") {
        return Some(Glyph::Applications);
    }
    if path == Path::new("/Library") {
        return Some(Glyph::Library);
    }
    if path.parent() != Some(home) {
        return None;
    }
    Some(match path.file_name()?.to_str()? {
        "Desktop" => Glyph::Desktop,
        "Documents" => Glyph::Documents,
        "Downloads" => Glyph::Downloads,
        "Applications" => Glyph::Applications,
        "Movies" => Glyph::Movies,
        "Music" => Glyph::Music,
        "Pictures" => Glyph::Pictures,
        "Public" => Glyph::Public,
        "Library" => Glyph::Library,
        "Developer" => Glyph::Developer,
        _ => return None,
    })
}

/// The outline glyph for any folder: its special glyph, a drive for the startup disk or a
/// mounted volume, else a plain folder.
pub fn outline_folder_glyph(path: &Path, home: &Path) -> Glyph {
    special_folder_glyph(path, home).unwrap_or_else(|| {
        if path == Path::new("/") {
            Glyph::Drive
        } else if path.parent() == Some(Path::new("/Volumes")) {
            Glyph::ExternalDrive
        } else {
            Glyph::Folder
        }
    })
}

/// The SF Symbol Finder's sidebar draws for `glyph`, for the glyphs that have one.
fn symbol_name(glyph: Glyph) -> Option<&'static str> {
    Some(match glyph {
        Glyph::Folder => "folder",
        Glyph::Home => "house",
        Glyph::Desktop => "dock.rectangle",
        Glyph::Documents => "doc",
        Glyph::Downloads => "arrow.down.circle",
        Glyph::Applications => "a.square",
        Glyph::Movies => "film",
        Glyph::Music => "music.note",
        Glyph::Pictures => "photo.fill",
        Glyph::Public => "figure.walk.diamond",
        Glyph::Library => "building.columns",
        Glyph::Developer => "hammer",
        Glyph::Drive => "internaldrive",
        Glyph::ExternalDrive => "externaldrive",
        Glyph::Trash => "trash",
        Glyph::TrashFull => "trash.fill",
        Glyph::Clock => "clock",
        _ => return None,
    })
}

/// An outline sidebar icon: the system's SF Symbol in `tint`, so it follows the macOS version
/// like Finder's sidebar; the shipped Lucide glyph when the symbol is missing or off the main
/// thread.
pub fn outline_glyph(name: Glyph, size: f32, tint: Rgba) -> gpui::AnyElement {
    let rgba = [tint.r, tint.g, tint.b, tint.a].map(|channel| (channel.clamp(0., 1.) * 255.0).round() as u8);
    let image = symbol_name(name)
        .and_then(|symbol| crow_macos::symbol_png(symbol, size.round() as u32, rgba))
        .and_then(|(png, width, height)| Some((crate::style::image_from_png(png)?, width, height)));
    match image {
        // Drawn at the symbol's own size and proportions, in points.
        Some((image, width, height)) => gpui::img(image).w(px(width)).h(px(height)).flex_none().into_any_element(),
        None => glyph_color(name, size, tint).into_any_element(),
    }
}

pub struct Assets;

const FILES: &[(&str, &[u8])] = &[
    ("icons/chevron-left.svg", include_bytes!("../assets/icons/chevron-left.svg")),
    ("icons/chevron-right.svg", include_bytes!("../assets/icons/chevron-right.svg")),
    ("icons/panel-left-bar.svg", include_bytes!("../assets/icons/panel-left-bar.svg")),
    ("icons/panel-right-bar.svg", include_bytes!("../assets/icons/panel-right-bar.svg")),
    ("icons/layout-grid.svg", include_bytes!("../assets/icons/layout-grid.svg")),
    ("icons/list.svg", include_bytes!("../assets/icons/list.svg")),
    ("icons/split.svg", include_bytes!("../assets/icons/split.svg")),
    ("icons/columns-3.svg", include_bytes!("../assets/icons/columns-3.svg")),
    ("icons/gallery-vertical.svg", include_bytes!("../assets/icons/gallery-vertical.svg")),
    ("icons/search.svg", include_bytes!("../assets/icons/search.svg")),
    ("icons/arrow-right-to-line.svg", include_bytes!("../assets/icons/arrow-right-to-line.svg")),
    ("icons/chevron-down.svg", include_bytes!("../assets/icons/chevron-down.svg")),
    ("icons/alert-circle.svg", include_bytes!("../assets/icons/alert-circle.svg")),
    ("icons/trash-2.svg", include_bytes!("../assets/icons/trash-2.svg")),
    ("icons/pencil.svg", include_bytes!("../assets/icons/pencil.svg")),
    ("icons/folder.svg", include_bytes!("../assets/icons/folder.svg")),
    ("icons/tag.svg", include_bytes!("../assets/icons/tag.svg")),
    ("icons/clock.svg", include_bytes!("../assets/icons/clock.svg")),
    ("icons/cloud.svg", include_bytes!("../assets/icons/cloud.svg")),
    ("icons/cloud-off.svg", include_bytes!("../assets/icons/cloud-off.svg")),
    ("icons/lock.svg", include_bytes!("../assets/icons/lock.svg")),
    ("icons/house.svg", include_bytes!("../assets/icons/house.svg")),
    ("icons/monitor.svg", include_bytes!("../assets/icons/monitor.svg")),
    ("icons/file-text.svg", include_bytes!("../assets/icons/file-text.svg")),
    ("icons/circle-arrow-down.svg", include_bytes!("../assets/icons/circle-arrow-down.svg")),
    ("icons/app-window.svg", include_bytes!("../assets/icons/app-window.svg")),
    ("icons/clapperboard.svg", include_bytes!("../assets/icons/clapperboard.svg")),
    ("icons/music.svg", include_bytes!("../assets/icons/music.svg")),
    ("icons/image.svg", include_bytes!("../assets/icons/image.svg")),
    ("icons/users.svg", include_bytes!("../assets/icons/users.svg")),
    ("icons/library.svg", include_bytes!("../assets/icons/library.svg")),
    ("icons/hammer.svg", include_bytes!("../assets/icons/hammer.svg")),
    ("icons/hard-drive.svg", include_bytes!("../assets/icons/hard-drive.svg")),
    ("icons/ellipsis.svg", include_bytes!("../assets/icons/ellipsis.svg")),
    ("icons/folder-plus.svg", include_bytes!("../assets/icons/folder-plus.svg")),
    ("icons/file-plus.svg", include_bytes!("../assets/icons/file-plus.svg")),
    ("icons/clipboard-paste.svg", include_bytes!("../assets/icons/clipboard-paste.svg")),
    ("icons/link.svg", include_bytes!("../assets/icons/link.svg")),
    ("icons/external-link.svg", include_bytes!("../assets/icons/external-link.svg")),
    ("icons/terminal.svg", include_bytes!("../assets/icons/terminal.svg")),
    ("icons/share.svg", include_bytes!("../assets/icons/share.svg")),
    ("icons/settings.svg", include_bytes!("../assets/icons/settings.svg")),
    ("icons/palette.svg", include_bytes!("../assets/icons/palette.svg")),
    ("icons/eye.svg", include_bytes!("../assets/icons/eye.svg")),
    ("icons/keyboard.svg", include_bytes!("../assets/icons/keyboard.svg")),
    ("icons/puzzle.svg", include_bytes!("../assets/icons/puzzle.svg")),
    ("icons/file-code.svg", include_bytes!("../assets/icons/file-code.svg")),
    ("icons/play.svg", include_bytes!("../assets/icons/play.svg")),
    ("icons/pause.svg", include_bytes!("../assets/icons/pause.svg")),
    ("icons/space-bars.svg", include_bytes!("../assets/icons/space-bars.svg")),
    ("icons/LICENSE", include_bytes!("../assets/icons/LICENSE")),
];

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        Ok(FILES.iter().find(|(name, _)| *name == path).map(|(_, bytes)| Cow::Borrowed(*bytes)))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        Ok(FILES.iter().filter(|(name, _)| name.starts_with(path)).map(|(name, _)| SharedString::from(*name)).collect())
    }
}

/// One icon at `size` points, tinted with `role`.
pub fn glyph(name: Glyph, size: f32, role: &str, theme: &Theme) -> Svg {
    glyph_color(name, size, color(theme.role(role)))
}

/// One icon in an explicit color, for a row whose own color is a palette slot
/// rather than a theme role (a sidebar favorite's `color`).
pub fn glyph_color(name: Glyph, size: f32, tint: Rgba) -> Svg {
    svg().path(name.path()).w(px(size)).h(px(size)).flex_none().text_color(tint)
}

/// One packed glyph from already-validated, in-memory bytes. GPUI hashes the
/// bytes for its cache key and paints from memory, so a theme change reuses the
/// alpha mask and no file is read at render time.
pub fn pack_glyph(icon: &crate::icon_packs::ResolvedIcon, size: f32, tint: Rgba) -> gpui::AnyElement {
    match &icon.image {
        // A PNG glyph is a full-color picture: no tint, scaled to the icon box.
        Some(image) => gpui::img(image.clone())
            .w(px(size))
            .h(px(size))
            .flex_none()
            .debug_selector(|| "pack-glyph".into())
            .into_any_element(),
        None => svg()
            .data(&icon.asset)
            .w(px(size))
            .h(px(size))
            .flex_none()
            .text_color(tint)
            .debug_selector(|| "pack-glyph".into())
            .into_any_element(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn special_folders_get_finders_sidebar_glyphs() {
        let home = Path::new("/Users/me");
        assert_eq!(special_folder_glyph(home, home), Some(Glyph::Home));
        assert_eq!(special_folder_glyph(Path::new("/Users/me/Downloads"), home), Some(Glyph::Downloads));
        assert_eq!(special_folder_glyph(Path::new("/Applications"), home), Some(Glyph::Applications));
        assert_eq!(special_folder_glyph(Path::new("/Users/me/Projects"), home), None);
        assert_eq!(special_folder_glyph(Path::new("/Users/me/Projects/Downloads"), home), None);
    }

    #[test]
    fn every_glyph_resolves() {
        for glyph in Glyph::ALL {
            let bytes = Assets
                .load(glyph.path())
                .expect("the asset source is infallible")
                .unwrap_or_else(|| panic!("{} is embedded", glyph.path()));
            let text = std::str::from_utf8(&bytes).unwrap_or_else(|_| panic!("{} is UTF-8", glyph.path()));
            assert!(text.contains("<svg"), "{} is an SVG", glyph.path());
            assert!(text.contains("viewBox=\"0 0 24 24\""), "{} uses the 24 px grid", glyph.path());
        }
    }

    #[test]
    fn assets_list_icons() {
        let listed = Assets.list("icons/").expect("the asset source is infallible");
        for glyph in Glyph::ALL {
            assert!(listed.iter().any(|name| name == glyph.path()), "{} is listed", glyph.path());
        }
        assert!(Assets.load("icons/missing.svg").expect("infallible").is_none());
    }
}
