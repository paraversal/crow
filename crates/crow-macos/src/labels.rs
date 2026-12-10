//! The system's names for Finder's colour tags.

use objc2_app_kit::NSWorkspace;

/// `NSWorkspace.fileLabels`: index 0 is "None", then Gray, Green, Purple, Blue,
/// Yellow, Red and Orange in the user's language. `None` when the system gives
/// a list of another length.
pub fn file_labels() -> Option<[String; 8]> {
    let labels = NSWorkspace::sharedWorkspace().fileLabels();
    let names: Vec<String> = labels.iter().map(|name| name.to_string()).collect();
    let mut names: [String; 8] = names.try_into().ok()?;
    // Crow's slot 0 means "no colour" and is never shown as a tag name.
    names[0] = String::new();
    Some(names)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_system_names_eight_labels() {
        let names = super::file_labels().expect("fileLabels has eight entries");
        assert!(names[1..].iter().all(|name| !name.is_empty()), "{names:?}");
    }
}
