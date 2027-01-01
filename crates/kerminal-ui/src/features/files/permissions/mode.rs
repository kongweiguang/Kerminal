//! Input and display rules in POSIX mode; when permission metadata is missing, default values cannot be used.
//!
//! @author kongweiguang

/// Parses the three to four-digit octal mode input by the user. Common prefixes such as “0” and `0o` are accepted.
///
/// @author kongweiguang
pub(super) fn parse_octal_mode(value: &str) -> Option<u32> {
    let value = value.trim();
    let digits = value
        .strip_prefix("0o")
        .or_else(|| value.strip_prefix("0O"))
        .unwrap_or(value);
    let valid_width =
        (3..=4).contains(&digits.len()) || (digits.len() == 5 && digits.starts_with('0'));
    if !valid_width || !digits.bytes().all(|digit| matches!(digit, b'0'..=b'7')) {
        return None;
    }

    u32::from_str_radix(digits, 8)
        .ok()
        .filter(|mode| *mode <= 0o7777)
}

/// All special bits are represented in four-digit octal format. This ensures that the chmod information is not lost when only rwx is displayed.
///
/// @author kongweiguang
pub(super) fn format_octal_mode(mode: u32) -> String {
    format!("{:04o}", mode & 0o7777)
}

/// Displays the case sensitivity of setuid, setgid, and sticky bits according to POSIX ls conventions.
///
/// @author kongweiguang
pub(super) fn format_symbolic_mode(mode: u32) -> String {
    let bits = [
        0o400, 0o200, 0o100, 0o040, 0o020, 0o010, 0o004, 0o002, 0o001,
    ];
    let mut output = String::with_capacity(9);
    for (index, bit) in bits.into_iter().enumerate() {
        output.push(if mode & bit == 0 {
            '-'
        } else {
            ['r', 'w', 'x'][index % 3]
        });
    }

    let special_bits = [
        (0o4000, 2, 's', 'S'),
        (0o2000, 5, 's', 'S'),
        (0o1000, 8, 't', 'T'),
    ];
    for (bit, index, with_execute, without_execute) in special_bits {
        if mode & bit != 0 {
            let execute_bit = bits[index];
            output.replace_range(
                index..index + 1,
                &if mode & execute_bit == 0 {
                    without_execute.to_string()
                } else {
                    with_execute.to_string()
                },
            );
        }
    }
    output
}

#[cfg(test)]
#[path = "../../../../tests/support/files_permission_mode.rs"]
mod tests;
