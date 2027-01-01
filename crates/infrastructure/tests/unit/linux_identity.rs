//! @author kongweiguang

use super::parse_linux_identity_output;

/// Fixed field keys keep machine and release independent; empty values stay empty instead of borrowing from adjacent fields.
///
/// @author kongweiguang
#[test]
fn linux_identity_output_keeps_platform_distribution_and_release_distinct() {
    assert_eq!(
        parse_linux_identity_output(
            "os=Linux\ndistribution=\"Ubuntu 22.04.5 LTS\"\n\narchitecture=x86_64\n\nkernel=5.15.167.4-microsoft-standard-WSL2\n"
        ),
        (
            Some("Linux".to_owned()),
            Some("Ubuntu 22.04.5 LTS".to_owned()),
            Some("x86_64".to_owned()),
            Some("5.15.167.4-microsoft-standard-WSL2".to_owned()),
        )
    );
    assert_eq!(
        parse_linux_identity_output("os=Linux\n\narchitecture=\n\nkernel=5.15.0\n"),
        (
            Some("Linux".to_owned()),
            None,
            None,
            Some("5.15.0".to_owned()),
        )
    );
}
