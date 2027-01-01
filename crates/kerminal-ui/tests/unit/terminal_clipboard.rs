//! Priority of terminal clipboard text, rejection criteria for targets with invalid escape sequences or paths.
//!
//! @author kongweiguang

use std::path::PathBuf;

use gpui_kit::{ClipboardEntry, ClipboardItem, ClipboardString, ExternalPaths};
use kerminal_core::model::connections::RemoteShellDialect;

use super::*;

/// As long as there is any non-empty Unicode text, GPUI and the terminal should prioritize preserving that text, while ignoring any path entries associated with it.
#[test]
fn nonempty_text_takes_precedence_over_external_paths() {
    let item = ClipboardItem {
        entries: vec![
            ClipboardEntry::ExternalPaths(ExternalPaths(
                [PathBuf::from("/ignored/file")].into_iter().collect(),
            )),
            ClipboardEntry::String(ClipboardString::new("literal clipboard text".to_owned())),
        ],
    };

    assert!(!requires_shell_dialect(&item));
    assert_eq!(
        terminal_paste_text(&item, RemoteShellDialect::Unknown),
        Ok(Some("literal clipboard text".to_owned()))
    );
}

/// GPUI directly combines multiple strings together; this behavior remains unchanged to avoid altering the standard clipboard contract.
#[test]
fn string_entries_keep_gpui_concatenation_order() {
    let item = ClipboardItem {
        entries: vec![
            ClipboardEntry::String(ClipboardString::new("first".to_owned())),
            ClipboardEntry::String(ClipboardString::new(" second".to_owned())),
        ],
    };

    assert_eq!(
        terminal_paste_text(&item, RemoteShellDialect::Unknown),
        Ok(Some("first second".to_owned()))
    );
}

/// When empty text and path coexist, the fallback rule of GPUI for empty text is applied. The file path will still be referenced by the target shell.
#[test]
fn empty_text_falls_back_to_external_paths() {
    let item = ClipboardItem {
        entries: vec![
            ClipboardEntry::String(ClipboardString::new(String::new())),
            ClipboardEntry::ExternalPaths(ExternalPaths(
                [PathBuf::from("/tmp/work file")].into_iter().collect(),
            )),
        ],
    };

    assert!(requires_shell_dialect(&item));
    assert_eq!(
        terminal_paste_text(&item, RemoteShellDialect::Posix),
        Ok(Some("'/tmp/work file'".to_owned()))
    );
}

/// The file path is encoded according to the rules of the target shell’s single-parameter syntax. The paths are separated by spaces, without any additional line breaks inserted during concatenation.
#[test]
fn multiple_paths_are_quoted_individually_and_space_separated() {
    let item = paths(&["/tmp/one file", "/tmp/two's file"]);

    assert_eq!(
        terminal_paste_text(&item, RemoteShellDialect::Posix),
        Ok(Some("'/tmp/one file' '/tmp/two'\\''s file'".to_owned()))
    );
}

/// The Shell expansion symbol should remain within single-quoted parameters. It cannot be converted into command substitutions or used in syntax highlighting during pasting.
#[test]
fn shell_metacharacters_remain_literal_path_data() {
    let item = paths(&["/tmp/$(touch marker); $HOME"]);

    assert_eq!(
        terminal_paste_text(&item, RemoteShellDialect::Posix),
        Ok(Some("'/tmp/$(touch marker); $HOME'".to_owned()))
    );
    assert_eq!(
        terminal_paste_text(&item, RemoteShellDialect::PowerShell),
        Ok(Some("'/tmp/$(touch marker); $HOME'".to_owned()))
    );
}

/// Fish and PowerShell use the same quotation mark rules as existing command encoders. They don’t try to guess the local operating system’s conventions based on remote systems.
#[test]
fn paths_use_the_explicit_fish_or_powershell_dialect() {
    let fish = paths(&[r"/tmp/a\b'c"]);
    let powershell = paths(&[r"C:\Users\O'Reilly\file.txt"]);

    assert_eq!(
        terminal_paste_text(&fish, RemoteShellDialect::Fish),
        Ok(Some(r"'/tmp/a\\b\'c'".to_owned()))
    );
    assert_eq!(
        terminal_paste_text(&powershell, RemoteShellDialect::PowerShell),
        Ok(Some("'C:\\Users\\O''Reilly\\file.txt'".to_owned()))
    );
}

/// The unknown shell only prevents structured path encoding. Ordinary Unicode text can still be used through the original bracketed-paste channel.
#[test]
fn unknown_dialect_rejects_paths_but_not_plain_text() {
    let item = paths(&["/tmp/file"]);
    assert_eq!(
        terminal_paste_text(&item, RemoteShellDialect::Unknown),
        Err(TerminalClipboardError::UnknownShellDialect)
    );

    let text = ClipboardItem::new_string("plain text".to_owned());
    assert_eq!(
        terminal_paste_text(&text, RemoteShellDialect::Unknown),
        Ok(Some("plain text".to_owned()))
    );
}

/// Unrepresentable system paths must be rejected. They cannot be altered using alternative characters, thereby preventing users from successfully pasting those paths.
#[cfg(unix)]
#[test]
fn non_unicode_paths_are_rejected_without_lossy_conversion() {
    use std::os::unix::ffi::OsStringExt;

    let path = PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/bad-\xff".to_vec()));
    let item = ClipboardItem {
        entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
            [path].into_iter().collect(),
        ))],
    };

    assert_eq!(
        terminal_paste_text(&item, RemoteShellDialect::Posix),
        Err(TerminalClipboardError::NonUnicodePath)
    );
}

/// Any control character can alter the way terminal input is interpreted. In such cases, the entire input is rejected, and no partial results are sent.
#[test]
fn control_characters_in_path_reject_the_whole_paste() {
    for control in ['\0', '\t', '\n', '\x03', '\x1b', '\x7f'] {
        let invalid = format!("/tmp/bad{control}name");
        let item = paths(&["/tmp/good", &invalid]);
        assert_eq!(
            terminal_paste_text(&item, RemoteShellDialect::Posix),
            Err(TerminalClipboardError::ControlCharacterInPath),
            "control character {control:?} must reject every path"
        );
    }
}

/// Path-based rejection only applies to structured file names. Ordinary text files are still processed according to the original paste protocol used by the terminal.
#[test]
fn control_characters_in_plain_text_are_not_rejected_by_path_validation() {
    let text = ClipboardItem::new_string("line\n\x1b[201~\x03".to_owned());
    assert_eq!(
        terminal_paste_text(&text, RemoteShellDialect::Unknown),
        Ok(Some("line\n\x1b[201~\x03".to_owned()))
    );
}

/// clipboard entries that consist of only images or empty fields, without any actual text or files, will not generate any empty terminal inputs.
#[test]
fn empty_or_non_text_items_produce_no_paste() {
    assert_eq!(
        terminal_paste_text(
            &ClipboardItem { entries: vec![] },
            RemoteShellDialect::Unknown
        ),
        Ok(None)
    );
}

/// Create a clipboard entry for the file path used to construct GPUI. Keep the order of input for use in independent coding tests.
fn paths(values: &[&str]) -> ClipboardItem {
    ClipboardItem {
        entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
            values.iter().map(PathBuf::from).collect(),
        ))],
    }
}
