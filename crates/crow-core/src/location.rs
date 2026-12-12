//! Where a tab is: a real folder or a virtual destination. History and tabs
//! store this type, never a path pretending to be a saved search.

use std::path::{Path, PathBuf};

use crate::saved_queries::{SavedQueryId, TagId};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Location {
    Folder(PathBuf),
    SavedQuery(SavedQueryId),
    Tag(TagId),
    /// The Trash: the home Trash and each mounted volume's, shown as one folder.
    Trash,
    /// Finder's Recents: the user's documents by when they were last opened.
    Recents,
}

/// A built-in place that isn't one folder: a sidebar.toml `{ place = "…" }` item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Place {
    Recents,
    Trash,
}

impl Place {
    pub const ALL: [Place; 2] = [Place::Recents, Place::Trash];

    /// The name sidebar.toml spells it with.
    pub fn key(self) -> &'static str {
        match self {
            Place::Recents => "recents",
            Place::Trash => "trash",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|place| place.key() == key)
    }

    /// Its label in the sidebar and the title bar.
    pub fn title(self) -> &'static str {
        match self {
            Place::Recents => "Recents",
            Place::Trash => "Trash",
        }
    }

    pub fn location(self) -> Location {
        match self {
            Place::Recents => Location::Recents,
            Place::Trash => Location::Trash,
        }
    }
}

impl Location {
    pub fn folder(path: impl Into<PathBuf>) -> Self {
        Self::Folder(path.into())
    }

    pub fn saved_query(id: SavedQueryId) -> Self {
        Self::SavedQuery(id)
    }

    /// The real folder this location shows, if it is one.
    pub fn as_folder(&self) -> Option<&Path> {
        match self {
            Location::Folder(path) => Some(path),
            Location::SavedQuery(_) | Location::Tag(_) | Location::Trash | Location::Recents => None,
        }
    }

    /// The built-in place this location is, if it is one.
    pub fn place(&self) -> Option<Place> {
        match self {
            Location::Trash => Some(Place::Trash),
            Location::Recents => Some(Place::Recents),
            Location::Folder(_) | Location::SavedQuery(_) | Location::Tag(_) => None,
        }
    }

    pub fn is_trash(&self) -> bool {
        matches!(self, Location::Trash)
    }

    pub fn saved_query_id(&self) -> Option<&SavedQueryId> {
        match self {
            Location::SavedQuery(id) => Some(id),
            Location::Folder(_) | Location::Tag(_) | Location::Trash | Location::Recents => None,
        }
    }

    pub fn tag_id(&self) -> Option<&TagId> {
        match self {
            Location::Tag(id) => Some(id),
            Location::Folder(_) | Location::SavedQuery(_) | Location::Trash | Location::Recents => None,
        }
    }

    pub fn is_recents(&self) -> bool {
        matches!(self, Location::Recents)
    }

    pub fn is_folder(&self) -> bool {
        matches!(self, Location::Folder(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_folders_expose_a_path() {
        let folder = Location::Folder(PathBuf::from("/tmp"));
        assert_eq!(folder.as_folder(), Some(Path::new("/tmp")));
        assert!(folder.is_folder());

        let id = SavedQueryId::new("recent-pdfs").unwrap();
        let saved = Location::SavedQuery(id.clone());
        assert_eq!(saved.as_folder(), None);
        assert_eq!(saved.saved_query_id(), Some(&id));
        assert!(!saved.is_folder());

        let tag = Location::Tag(TagId::new("work"));
        assert_eq!(tag.as_folder(), None);
        assert_eq!(tag.tag_id(), Some(&TagId::new("work")));

        let trash = Location::Trash;
        assert_eq!(trash.as_folder(), None);
        assert_eq!(trash.place(), Some(Place::Trash));
        assert_eq!(Place::from_key("trash").map(Place::location), Some(Location::Trash));
        assert_eq!(Place::from_key("Trash"), None, "keys are lowercase");
    }
}
