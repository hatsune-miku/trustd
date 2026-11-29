//! Editing a Windows PATH value without disturbing the entries already in it.

/// The PATH value with `directory` appended, or `None` when an entry already
/// names that directory. `expand` resolves `%VAR%` references so that
/// `%ProgramFiles%\trustd` and `C:\Program Files\trustd\` count as the same.
pub fn with_directory(
    current: &str,
    directory: &str,
    expand: impl Fn(&str) -> String,
) -> Option<String> {
    let key = |entry: &str| {
        expand(entry.trim().trim_matches('"'))
            .trim_end_matches(['\\', '/'])
            .to_lowercase()
    };
    let wanted = key(directory);
    if current.split(';').any(|entry| key(entry) == wanted) {
        return None;
    }
    let kept = current.trim_end_matches(';');
    Some(if kept.is_empty() {
        directory.to_owned()
    } else {
        format!("{kept};{directory}")
    })
}

#[cfg(test)]
mod tests {
    use super::with_directory;

    fn expand(value: &str) -> String {
        value.replace("%ProgramFiles%", r"C:\Program Files")
    }

    #[test]
    fn appends_once_and_keeps_existing_entries_as_written() {
        let directory = r"C:\Program Files\trustd";
        assert_eq!(
            with_directory(r"%SystemRoot%\system32;C:\Tools;", directory, expand).as_deref(),
            Some(r"%SystemRoot%\system32;C:\Tools;C:\Program Files\trustd")
        );
        assert_eq!(
            with_directory("", directory, expand).as_deref(),
            Some(directory)
        );
        for present in [
            r"C:\Windows;C:\Program Files\trustd",
            r"c:\program files\TRUSTD\;C:\Windows",
            r#"C:\Windows;"C:\Program Files\trustd""#,
            r"%ProgramFiles%\trustd",
        ] {
            assert_eq!(
                with_directory(present, directory, expand),
                None,
                "{present}"
            );
        }
        assert!(with_directory(r"C:\Program Files\trustd-old", directory, expand).is_some());
    }
}
