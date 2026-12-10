//! Finder aliases: writing one (Make Alias) and finding the original (Show Original,
//! opening an alias to a folder).
//!
//! An alias is a bookmark file: it records the original's identity, so it still finds
//! the original after it was moved or renamed. Resolution never mounts a volume and
//! never shows UI (a server alias would otherwise prompt): an original on a volume that
//! isn't mounted is simply not found. Both calls do disk I/O; run them off the main
//! thread.

use std::io;
use std::path::{Path, PathBuf};

use objc2::rc::autoreleasepool;
use objc2_foundation::{NSURL, NSURLBookmarkCreationOptions, NSURLBookmarkResolutionOptions};

use crate::ns_url;

/// Writes alias files through `NSURL`'s bookmark-file API, as Finder's Make Alias does.
pub struct AliasFiles;

impl crow_fs::ops::AliasWriter for AliasFiles {
    fn write_alias(&self, original: &Path, alias: &Path) -> io::Result<()> {
        if !crate::valid_path(original) || !crate::valid_path(alias) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a usable path"));
        }
        autoreleasepool(|_| {
            let data = ns_url(original)
                .bookmarkDataWithOptions_includingResourceValuesForKeys_relativeToURL_error(
                    NSURLBookmarkCreationOptions::SuitableForBookmarkFile,
                    None,
                    None,
                )
                .map_err(|e| io::Error::other(e.localizedDescription().to_string()))?;
            NSURL::writeBookmarkData_toURL_options_error(&data, &ns_url(alias), 0)
                .map_err(|e| io::Error::other(e.localizedDescription().to_string()))
        })
    }
}

/// The original an alias file points at, without mounting anything or showing UI.
/// `Ok(None)` when `path` is not an alias file; an error when its original can't be
/// found (deleted, or on a volume that isn't mounted).
pub fn resolve_alias(path: &Path) -> io::Result<Option<PathBuf>> {
    if !crate::valid_path(path) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a usable path"));
    }
    autoreleasepool(|_| {
        let url = ns_url(path);
        let options = NSURLBookmarkResolutionOptions::WithoutUI | NSURLBookmarkResolutionOptions::WithoutMounting;
        let resolved = NSURL::URLByResolvingAliasFileAtURL_options_error(&url, options)
            .map_err(|e| io::Error::new(io::ErrorKind::NotFound, e.localizedDescription().to_string()))?;
        let resolved = resolved
            .path()
            .map(|p| PathBuf::from(p.to_string()))
            .ok_or_else(|| io::Error::other("the alias did not resolve to a path"))?;
        // A plain file (or a symlink) resolves to itself.
        Ok((resolved != path).then_some(resolved))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crow_fs::ops::AliasWriter;

    #[test]
    fn an_alias_finds_its_original_after_the_original_is_renamed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let folder = root.join("folder");
        std::fs::create_dir(&folder).unwrap();
        let alias = root.join("folder alias");
        AliasFiles.write_alias(&folder, &alias).unwrap();
        assert_eq!(resolve_alias(&alias).unwrap(), Some(folder.clone()));

        // kIsAlias is set, so the bulk listing can tell it apart with no extra call.
        let entry = crow_fs::stat_entry(&alias).unwrap().unwrap();
        assert!(entry.is_alias, "the listing marks the alias");

        let renamed = root.join("renamed");
        std::fs::rename(&folder, &renamed).unwrap();
        assert_eq!(resolve_alias(&alias).unwrap(), Some(renamed.clone()), "it follows the original");

        std::fs::remove_dir(&renamed).unwrap();
        assert!(resolve_alias(&alias).is_err(), "a broken alias is an error");
    }

    #[test]
    fn a_plain_file_is_not_an_alias() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "a").unwrap();
        assert_eq!(resolve_alias(&file).unwrap(), None);
    }
}
