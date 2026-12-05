//! Cloud placeholder metadata and the automatic-read policy shared by the app,
//! search and plugins.
//!
//! The cached `CloudStatus` is for display; `ReadDecision` is checked afresh
//! immediately before an automatic content read. The cheap signal is the
//! `SF_DATALESS` file flag, which macOS also returns in the bulk listing Crow
//! already uses. Foundation is only consulted for paths under a known provider
//! root (or a symlink whose target is), never for an ordinary local entry.

use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// What iCloud reports for one item. `Downloading` wins over every other state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CloudStatus {
    /// A positively ordinary local item, or a cloud item with no current cloud
    /// metadata to report.
    Local,
    /// No local payload is present (the file is a placeholder).
    NotDownloaded,
    /// The provider is actively fetching the payload.
    Downloading,
    /// A current or prior version is present locally.
    Downloaded,
    /// The item is under cloud ambiguity and no trustworthy classification was
    /// obtained. Automatic reads are refused.
    #[default]
    Unknown,
}

impl CloudStatus {
    /// Whether cached metadata is enough to paint a normal local item.
    pub fn is_local(self) -> bool {
        matches!(self, Self::Local | Self::Downloaded)
    }

    /// The Info row's value. `None` for an ordinary local item.
    pub fn info_text(self) -> Option<&'static str> {
        match self {
            Self::Local => None,
            Self::NotDownloaded => Some("Not downloaded"),
            Self::Downloading => Some("Downloading…"),
            Self::Downloaded => Some("Downloaded"),
            Self::Unknown => Some("Status unavailable"),
        }
    }

    /// What VoiceOver says after a row's name.
    pub fn spoken_suffix(self) -> Option<&'static str> {
        match self {
            Self::Local => None,
            Self::NotDownloaded => Some("not downloaded from iCloud"),
            Self::Downloading => Some("downloading from iCloud"),
            Self::Downloaded => Some("downloaded from iCloud"),
            Self::Unknown => Some("iCloud status unavailable"),
        }
    }
}

/// The fresh gate's answer for one automatic read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadDecision {
    Readable,
    /// A verified placeholder: skip the open and keep metadata/name results.
    SkipCloud,
    /// Cloud membership or downloading state cannot be ruled out: fail closed.
    SkipAmbiguous,
}

/// Cheap, no-follow metadata for the read gate. `target_*` is filled only for a
/// symlink, because the link's own `SF_DATALESS` bit describes the link, not the
/// file a reader would open.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadHint {
    pub dataless: bool,
    pub is_symlink: bool,
    pub target_dataless: Option<bool>,
    pub cloud_candidate: bool,
    pub target_cloud: Option<bool>,
}

impl ReadHint {
    /// Read the hint for `path` now. Runs in a background consumer, never in a
    /// row renderer: a symlink costs one target stat and one canonicalize.
    pub fn for_path(path: &Path) -> Self {
        let meta = std::fs::symlink_metadata(path).ok();
        Self::from_metadata(path, meta.as_ref())
    }

    /// The hint from metadata the walker already has. A symlink's target is
    /// resolved here only when the linkage matters to the gate.
    pub fn from_metadata(path: &Path, meta: Option<&Metadata>) -> Self {
        let is_symlink = meta.is_some_and(|meta| meta.file_type().is_symlink());
        let cloud_candidate = is_cloud_candidate(path);
        let (target_dataless, target_cloud) = if is_symlink {
            match std::fs::metadata(path) {
                Ok(target) => {
                    let target_cloud = std::fs::canonicalize(path).ok().map(|path| is_cloud_candidate(&path));
                    (Some(dataless_metadata(&target)), target_cloud)
                }
                Err(_) => (None, None),
            }
        } else {
            (None, None)
        };
        Self {
            dataless: meta.is_some_and(dataless_metadata),
            is_symlink,
            target_dataless,
            cloud_candidate,
            target_cloud,
        }
    }

    /// The policy that needs no Foundation call.
    pub fn cheap_decision(&self) -> ReadDecision {
        if self.dataless || self.target_dataless == Some(true) {
            return ReadDecision::SkipCloud;
        }
        if self.is_symlink && self.target_cloud.unwrap_or(self.cloud_candidate) {
            return ReadDecision::SkipAmbiguous;
        }
        ReadDecision::Readable
    }
}

/// The app supplies this to every automatic reader (preview, search, plugins).
/// Implementations must be cheap and thread-safe; the gate runs on a background
/// consumer immediately before an open.
pub trait ReadGate: Send + Sync {
    fn check(&self, path: &Path, hint: ReadHint) -> ReadDecision;
}

/// For tests and non-cloud consumers: every ordinary local read is allowed.
pub struct AllowAll;

impl ReadGate for AllowAll {
    fn check(&self, _: &Path, hint: ReadHint) -> ReadDecision {
        hint.cheap_decision()
    }
}

/// iCloud Drive and File Provider roots. These are the paths where a dataless
/// bit alone does not distinguish an active download; Foundation is consulted
/// only there.
pub fn is_cloud_candidate(path: &Path) -> bool {
    static ROOTS: LazyLock<Vec<PathBuf>> = LazyLock::new(|| {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else { return Vec::new() };
        vec![home.join("Library/Mobile Documents"), home.join("Library/CloudStorage")]
    });
    ROOTS.iter().any(|root| path.starts_with(root))
}

/// `SF_DATALESS` from `<sys/stat.h>`; not exported by libc.
pub const SF_DATALESS: u32 = 0x4000_0000;

pub fn dataless_flags(flags: u32) -> bool {
    flags & SF_DATALESS != 0
}

#[cfg(target_os = "macos")]
pub fn dataless_metadata(meta: &Metadata) -> bool {
    use std::os::macos::fs::MetadataExt;
    dataless_flags(meta.st_flags())
}

#[cfg(not(target_os = "macos"))]
pub fn dataless_metadata(_: &Metadata) -> bool {
    false
}

/// A status cache entry must not authorize a read: this is only for deciding
/// how long to keep painting a glyph.
pub fn status_age_limit(status: CloudStatus) -> std::time::Duration {
    match status {
        CloudStatus::Downloading => std::time::Duration::from_millis(500),
        CloudStatus::NotDownloaded | CloudStatus::Unknown => std::time::Duration::from_secs(2),
        CloudStatus::Downloaded | CloudStatus::Local => std::time::Duration::from_secs(30),
    }
}

/// The folder iCloud Drive syncs into. It exists only while iCloud Drive is on.
pub fn icloud_drive(home: &Path) -> PathBuf {
    home.join("Library/Mobile Documents/com~apple~CloudDocs")
}

/// One selected item as the iCloud commands see it: its cached status and
/// whether it is a folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CloudItem {
    pub status: CloudStatus,
    pub is_dir: bool,
    /// Marked Keep Downloaded.
    pub pinned: bool,
}

/// Which iCloud commands a selection offers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CloudCommands {
    pub download_now: bool,
    pub remove_download: bool,
    /// Keep Downloaded applies: the selection holds an item that is in iCloud.
    pub keep_downloaded: bool,
    /// A downloaded item is kept (Keep Downloaded), so Remove Download skips it: the
    /// system would answer Ok and leave the copy. True when such an item is selected.
    pub remove_blocked_by_keep: bool,
    /// Every item Keep Downloaded applies to is already pinned: the command is on,
    /// and running it turns it off.
    pub kept: bool,
}

/// The availability rule. Download Now when any item is `NotDownloaded`;
/// Remove Download when any is `Downloaded` and not kept. A folder's own status says nothing
/// about its contents (a folder with only placeholders reads `Downloaded`), so a
/// folder that is part of iCloud, in either state, offers both. Local, unknown
/// and mid-download items offer neither.
pub fn cloud_commands(items: &[CloudItem]) -> CloudCommands {
    let mut commands = CloudCommands::default();
    let (mut in_icloud, mut pinned) = (0usize, 0usize);
    for item in items {
        if !matches!(item.status, CloudStatus::Local | CloudStatus::Unknown) {
            in_icloud += 1;
            pinned += usize::from(item.pinned);
        }
        match (item.status, item.is_dir) {
            (CloudStatus::NotDownloaded, _) => commands.download_now = true,
            (CloudStatus::Downloaded, is_dir) => {
                commands.download_now |= is_dir;
                if item.pinned {
                    commands.remove_blocked_by_keep = true;
                } else {
                    commands.remove_download = true;
                }
            }
            (CloudStatus::Local | CloudStatus::Downloading | CloudStatus::Unknown, _) => {}
        }
    }
    commands.keep_downloaded = in_icloud > 0;
    commands.kept = in_icloud > 0 && pinned == in_icloud;
    commands
}

/// The files below `root` (or `root` itself, when it is a file) that `is_placeholder`
/// says have no local data. Needed because the system's download request does not
/// recurse into a folder. Symlinks are not followed and nothing is opened; listing
/// a placeholder folder downloads nothing. Unreadable folders are skipped.
pub fn placeholder_files(root: &Path, is_placeholder: &dyn Fn(&Metadata) -> bool) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if meta.is_dir() {
            if let Ok(children) = std::fs::read_dir(&path) {
                stack.extend(children.flatten().map(|child| child.path()));
            }
        } else if meta.is_file() && is_placeholder(&meta) {
            found.push(path);
        }
    }
    found.sort();
    found
}

/// A refusal from the system turned into a sentence about the item. The system's
/// own wording ("The file couldn't be saved.") does not say why.
pub fn describe_failure(action: CloudAction, name: &str, system_message: &str) -> String {
    let verb = match action {
        CloudAction::Download => "download",
        CloudAction::RemoveDownload => "remove the download of",
        CloudAction::Pin => "keep downloaded",
        CloudAction::Unpin => "stop keeping downloaded",
    };
    let lower = system_message.to_lowercase();
    let reason = if lower.contains("couldn’t be saved") || lower.contains("couldn't be saved") {
        match action {
            CloudAction::RemoveDownload => "it has changes that haven't been uploaded yet".to_owned(),
            CloudAction::Download | CloudAction::Pin | CloudAction::Unpin => {
                "it isn't in iCloud, or iCloud can't be reached".to_owned()
            }
        }
    } else if lower.contains("couldn’t be locked") || lower.contains("couldn't be locked") {
        "it is in use".to_owned()
    } else if lower.contains("not supported") {
        "this folder's provider doesn't support it".to_owned()
    } else if lower.contains("doesn’t exist") || lower.contains("doesn't exist") {
        "it no longer exists".to_owned()
    } else {
        system_message.trim_end_matches('.').to_owned()
    };
    format!("Couldn't {verb} '{name}': {reason}")
}

/// Which iCloud command ran, for messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudAction {
    Download,
    RemoveDownload,
    /// Keep Downloaded on.
    Pin,
    /// Keep Downloaded off.
    Unpin,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(status: CloudStatus, is_dir: bool) -> CloudItem {
        CloudItem { status, is_dir, pinned: false }
    }

    fn pinned(status: CloudStatus) -> CloudItem {
        CloudItem { status, is_dir: false, pinned: true }
    }

    #[test]
    fn availability_follows_the_statuses_of_a_mixed_selection() {
        // (Download Now, Remove Download) for a selection.
        let pair = |items: &[CloudItem]| {
            let commands = cloud_commands(items);
            (commands.download_now, commands.remove_download)
        };
        assert_eq!(cloud_commands(&[]), CloudCommands::default());
        assert_eq!(pair(&[item(CloudStatus::Local, false), item(CloudStatus::Local, true)]), (false, false));
        assert_eq!(pair(&[item(CloudStatus::Downloading, false), item(CloudStatus::Unknown, false)]), (false, false));
        assert_eq!(pair(&[item(CloudStatus::NotDownloaded, false)]), (true, false));
        assert_eq!(pair(&[item(CloudStatus::Downloaded, false)]), (false, true));
        assert_eq!(
            pair(&[item(CloudStatus::NotDownloaded, false), item(CloudStatus::Downloaded, false)]),
            (true, true),
            "any placeholder offers Download Now, any local copy offers Remove Download"
        );
        assert_eq!(pair(&[item(CloudStatus::Local, false), item(CloudStatus::NotDownloaded, false)]), (true, false));
        // A folder's status doesn't describe its contents.
        assert_eq!(pair(&[item(CloudStatus::Downloaded, true)]), (true, true));
        assert_eq!(pair(&[item(CloudStatus::NotDownloaded, true)]), (true, false));
        assert_eq!(pair(&[item(CloudStatus::Local, true)]), (false, false), "a plain folder is not in iCloud");
        // A kept item is not removed: the system would say Ok and do nothing.
        let kept = cloud_commands(&[pinned(CloudStatus::Downloaded)]);
        assert!(!kept.remove_download && kept.remove_blocked_by_keep);
        let mixed = cloud_commands(&[pinned(CloudStatus::Downloaded), item(CloudStatus::Downloaded, false)]);
        assert!(mixed.remove_download && mixed.remove_blocked_by_keep, "the unkept one can still go");
    }

    #[test]
    fn keep_downloaded_is_a_toggle_over_the_items_in_icloud() {
        let kept = |items: &[CloudItem]| {
            let commands = cloud_commands(items);
            (commands.keep_downloaded, commands.kept)
        };
        assert_eq!(kept(&[]), (false, false));
        assert_eq!(kept(&[item(CloudStatus::Local, false), item(CloudStatus::Unknown, true)]), (false, false));
        assert_eq!(kept(&[item(CloudStatus::Downloaded, false)]), (true, false));
        assert_eq!(kept(&[item(CloudStatus::NotDownloaded, false)]), (true, false), "a placeholder can be pinned");
        assert_eq!(kept(&[pinned(CloudStatus::Downloaded)]), (true, true));
        assert_eq!(
            kept(&[pinned(CloudStatus::Downloaded), item(CloudStatus::Downloaded, false)]),
            (true, false),
            "one unpinned item makes the command pin them all"
        );
        assert_eq!(
            kept(&[pinned(CloudStatus::Downloaded), item(CloudStatus::Local, false)]),
            (true, true),
            "local items don't count against it"
        );
    }

    #[test]
    fn placeholder_walk_finds_files_without_following_links() {
        let dir = crate::test_support::TempDir::new("crow-fs-cloud-walk-");
        let root: &Path = &dir;
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/one.txt"), "1").unwrap();
        std::fs::write(root.join("a/b/two.txt"), "22").unwrap();
        std::fs::write(root.join("three.bin"), "333").unwrap();
        std::os::unix::fs::symlink(root.join("a"), root.join("link")).unwrap();
        // The test marks files by size, standing in for the dataless flag.
        let big = |meta: &Metadata| meta.len() >= 2;
        let found = placeholder_files(root, &big);
        assert_eq!(found, vec![root.join("a/b/two.txt"), root.join("three.bin")]);
        assert_eq!(placeholder_files(&root.join("three.bin"), &big), vec![root.join("three.bin")]);
        assert!(placeholder_files(&root.join("missing"), &big).is_empty());
    }

    #[test]
    fn failures_name_the_item_and_a_reason() {
        let message = describe_failure(CloudAction::RemoveDownload, "Report.pdf", "The file couldn’t be saved.");
        assert_eq!(
            message,
            "Couldn't remove the download of 'Report.pdf': it has changes that haven't been uploaded yet"
        );
        assert_eq!(
            describe_failure(CloudAction::RemoveDownload, "a", "The file couldn’t be locked."),
            "Couldn't remove the download of 'a': it is in use"
        );
        assert_eq!(
            describe_failure(CloudAction::Download, "a", "The operation couldn’t be completed. Offline."),
            "Couldn't download 'a': The operation couldn’t be completed. Offline"
        );
    }

    #[test]
    fn downloading_wins_in_the_status_contract() {
        assert_eq!(CloudStatus::Downloading.info_text(), Some("Downloading…"));
        assert_eq!(CloudStatus::Downloaded.info_text(), Some("Downloaded"));
        assert_eq!(CloudStatus::Local.info_text(), None);
        assert_eq!(CloudStatus::Unknown.spoken_suffix(), Some("iCloud status unavailable"));
    }

    #[test]
    fn dataless_flags_and_hints_fail_closed() {
        assert!(dataless_flags(0x4000_0000));
        assert!(dataless_flags(0x4000_0060));
        assert!(!dataless_flags(0x40));

        let cloud = ReadHint { dataless: true, cloud_candidate: true, ..ReadHint::default() };
        assert_eq!(cloud.cheap_decision(), ReadDecision::SkipCloud);

        let link =
            ReadHint { is_symlink: true, cloud_candidate: true, target_dataless: Some(false), ..ReadHint::default() };
        assert_eq!(link.cheap_decision(), ReadDecision::SkipAmbiguous, "a cloud symlink is ambiguous");
        let cloud_link_to_local = ReadHint { target_cloud: Some(false), ..link.clone() };
        assert_eq!(cloud_link_to_local.cheap_decision(), ReadDecision::Readable);
        let local_link_to_cloud = ReadHint { cloud_candidate: false, target_cloud: Some(true), ..link };
        assert_eq!(local_link_to_cloud.cheap_decision(), ReadDecision::SkipAmbiguous);

        let local_link = ReadHint { is_symlink: true, ..ReadHint::default() };
        assert_eq!(local_link.cheap_decision(), ReadDecision::Readable);

        let missing = ReadHint::for_path(Path::new("/definitely/not/here"));
        assert_eq!(missing.cheap_decision(), ReadDecision::Readable, "the open itself will fail");
    }

    #[test]
    fn ordinary_paths_are_not_cloud_candidates() {
        let dir = crate::test_support::TempDir::new("crow-fs-cloud-");
        assert!(!is_cloud_candidate(&dir));
        assert!(!is_cloud_candidate(Path::new("/tmp")));
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap();
        assert!(is_cloud_candidate(&home.join("Library/Mobile Documents/com~apple~CloudDocs/x")));
        assert!(is_cloud_candidate(&home.join("Library/CloudStorage/Provider/x")));
    }

    #[test]
    fn status_age_limits_are_bounded() {
        assert!(status_age_limit(CloudStatus::Downloading) < status_age_limit(CloudStatus::Downloaded));
        assert_eq!(status_age_limit(CloudStatus::Unknown), std::time::Duration::from_secs(2));
    }
}
