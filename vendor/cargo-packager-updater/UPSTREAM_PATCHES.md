<!-- @author kongweiguang -->
# Upstream source and local patch

This directory vendors the crates.io package `cargo-packager-updater` version `0.2.3`.

- Upstream repository: <https://github.com/crabnebula-dev/cargo-packager>
- Upstream tag: `cargo-packager-updater-v0.2.3`
- Upstream commit: `2e71af6d882157e706062b99f978c1723c9c5c64`
- Upstream crate path: `crates/updater`
- License: `Apache-2.0 OR MIT`; the original `LICENSE_APACHE-2.0` and `LICENSE_MIT` files are retained here.

The local source is copied from the exact 0.2.3 Cargo registry package. The following narrow patches harden installation without changing download or signature verification and without adding dependencies.

## Windows NSIS

The launcher passes one complete PowerShell script after `-Command`. Executable paths and installer arguments remain PowerShell single-quoted literals; apostrophes are doubled and Windows UTF-16 path units are preserved. Because PowerShell 5.1 `Start-Process -ArgumentList` flattens arrays, ordinary arguments also receive Windows command-line quoting. The NSIS `/D=` switch is validated as the final argument and retains its native, unquoted form.

Before `Start-Process`, the NSIS script can wait up to 15 seconds for the parent PID **and** its UTC creation FILETIME to disappear or mismatch. This prevents PID-reuse misidentification; polling uses PowerShell 5.1-compatible statements, a 100 ms interval, a deadline exit, and a 200 ms settle sleep. Installer spawn failures are returned as errors. The library no longer calls `std::process::exit(0)`; callers must perform orderly main-thread shutdown after `Ok(())`.

`tests/support/windows_install_script_unit.rs` covers quoting, the legacy no-wait contract, parent identity/deadline script generation, and the real current-process identity helper.

## Linux AppImage

`replace_appimage_atomically` creates a `.kerminal-update-*` staging directory inside the target parent, guaranteeing the same filesystem. It writes and syncs `new.AppImage`, applies the original mode bits plus owner-execute permission before renaming, moves the original to `old.AppImage`, and only then moves the staged file into place. A failed second rename attempts restoration; if restoration itself fails, the backup directory is retained and the error is logged. Unix directory sync is best-effort. Missing parents, missing targets, and unwritable parents return errors without intentionally deleting the original.

The old cross-directory fallback and direct `fs::write` to the live AppImage are removed. Cross-platform unit tests in `tests/support/macos_install_script_unit.rs` exercise successful cleanup, invalid paths, injected permission failure, and second-rename rollback; Unix-only assertions also check mode preservation.

## macOS `.app`

Staging directories prefer the application parent and fall back to the system temporary directory only on `PermissionDenied`. In the non-elevated branch, failure to move the staged app into place restores `current_app` instead of deleting the original. Restoration failure is logged and preserves the backup directory.

The elevated AppleScript now receives `source`, `staged`, and a unique sibling `backup` as three separate `osascript --` argv values, all quoted with `quoted form of`. Its shell command refuses a pre-existing backup, moves source to backup, moves staged to source, restores backup on failure, and removes backup only after success. It never runs `rm -rf source` before the staged move. Dynamic paths are not interpolated into script text.

`tests/support/macos_install_script_unit.rs` checks all three argv boundaries, hostile path text, backup/restore/cleanup script structure, and sibling backup construction. These are constructor and filesystem-helper tests only; they do not execute `osascript` or claim native macOS installation validation.

Apple documents argument passing in its [osascript example](https://developer.apple.com/documentation/security/customizing-the-xcode-archive-process?language=objc) and shell path quoting in its [Mac Automation Scripting Guide](https://developer.apple.com/library/archive/documentation/LanguagesUtilities/Conceptual/MacAutomationScriptingGuide/CallCommandLineUtilities.html).
