// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The order files are shown in: case-insensitive, with runs of digits
//! compared by value so that `file2` comes before `file10`.

use std::cmp::Ordering;
#[cfg(test)]
use std::ffi::OsStr;

/// Compare two file names for display.
///
/// Letters compare without regard to case and digit runs by numeric value.
/// Names that are equal under those rules (`A` and `a`, `x01` and `x1`) fall
/// back to plain string order, so the result is a total order.
pub(crate) fn cmp_names(a: &str, b: &str) -> Ordering {
    natural(a, b).then_with(|| a.cmp(b))
}

/// [`cmp_names`] for names straight from the file system.
#[cfg(test)]
pub(crate) fn cmp_os_names(a: &OsStr, b: &OsStr) -> Ordering {
    match (a.to_str(), b.to_str()) {
        (Some(a), Some(b)) => cmp_names(a, b),
        _ => cmp_names(&a.to_string_lossy(), &b.to_string_lossy()).then_with(|| a.cmp(b)),
    }
}

/// Compare two `/`-separated relative paths component by component, so that
/// everything inside `src` sorts before `src-ui`, which a plain string
/// comparison gets wrong (`-` sorts before `/`).
///
/// This is the order in which a directory walk that sorts each directory
/// with [`cmp_names`] visits files.
pub(crate) fn cmp_paths(a: &str, b: &str) -> Ordering {
    let mut left = a.split('/');
    let mut right = b.split('/');
    loop {
        match (left.next(), right.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let ordering = cmp_names(x, y);
                if ordering != Ordering::Equal {
                    return ordering;
                }
            }
        }
    }
}

fn natural(a: &str, b: &str) -> Ordering {
    let (mut i, mut j) = (0, 0);
    loop {
        let (rest_a, rest_b) = (&a[i..], &b[j..]);
        let (Some(x), Some(y)) = (rest_a.chars().next(), rest_b.chars().next()) else {
            // At least one side is exhausted: the shorter name sorts first.
            return rest_a.len().cmp(&rest_b.len());
        };
        if x.is_ascii_digit() && y.is_ascii_digit() {
            let run_a = digit_run(rest_a);
            let run_b = digit_run(rest_b);
            let value_a = run_a.trim_start_matches('0');
            let value_b = run_b.trim_start_matches('0');
            // Without leading zeros the longer number is the larger one, and
            // numbers of equal length compare digit by digit.
            let ordering = value_a
                .len()
                .cmp(&value_b.len())
                .then_with(|| value_a.cmp(value_b));
            if ordering != Ordering::Equal {
                return ordering;
            }
            i += run_a.len();
            j += run_b.len();
        } else {
            let ordering = x.to_lowercase().cmp(y.to_lowercase());
            if ordering != Ordering::Equal {
                return ordering;
            }
            i += x.len_utf8();
            j += y.len_utf8();
        }
    }
}

/// The leading run of ASCII digits of `text`.
fn digit_run(text: &str) -> &str {
    let end = text
        .bytes()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(text.len());
    &text[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(mut names: Vec<&str>) -> Vec<&str> {
        names.sort_by(|a, b| cmp_names(a, b));
        names
    }

    #[test]
    fn digit_runs_compare_by_value() {
        assert_eq!(
            sorted(vec!["file10", "file2", "file1", "file20", "file3"]),
            ["file1", "file2", "file3", "file10", "file20"]
        );
        assert_eq!(
            sorted(vec!["v1.10.0", "v1.9.0", "v1.2.10", "v1.2.9"]),
            ["v1.2.9", "v1.2.10", "v1.9.0", "v1.10.0"]
        );
        // Longer than any integer type.
        assert_eq!(
            cmp_names(
                "a99999999999999999999999999998",
                "a99999999999999999999999999999"
            ),
            Ordering::Less
        );
    }

    #[test]
    fn case_is_ignored_but_the_order_stays_total() {
        assert_eq!(
            sorted(vec!["b.txt", "A.txt", "a.txt", "C.txt"]),
            ["A.txt", "a.txt", "b.txt", "C.txt"]
        );
        assert_eq!(cmp_names("README", "readme"), Ordering::Less);
        assert_eq!(cmp_names("readme", "readme"), Ordering::Equal);
        assert_eq!(cmp_names("Éa", "éb"), Ordering::Less);
    }

    #[test]
    fn leading_zeros_only_break_ties() {
        assert_eq!(sorted(vec!["x1", "x01", "x001"]), ["x001", "x01", "x1"]);
        assert_eq!(cmp_names("x02", "x1"), Ordering::Greater);
        assert_eq!(cmp_names("x0", "x00"), Ordering::Less);
    }

    #[test]
    fn prefixes_sort_first() {
        assert_eq!(sorted(vec!["ab", "a", "", "abc"]), ["", "a", "ab", "abc"]);
        assert_eq!(cmp_names("a1", "a"), Ordering::Greater);
        assert_eq!(cmp_names("a1", "ab"), Ordering::Less);
    }

    #[test]
    fn paths_compare_by_component() {
        let mut paths = vec![
            "src-ui/main.rs",
            "src/z.rs",
            "src/a/deep.rs",
            "Cargo.toml",
            "src/b10.rs",
            "src/b9.rs",
            "a.txt",
        ];
        paths.sort_by(|a, b| cmp_paths(a, b));
        assert_eq!(
            paths,
            [
                "a.txt",
                "Cargo.toml",
                "src/a/deep.rs",
                "src/b9.rs",
                "src/b10.rs",
                "src/z.rs",
                "src-ui/main.rs",
            ]
        );
        assert_eq!(cmp_paths("src", "src/a"), Ordering::Less);
        assert_eq!(cmp_paths("A/x", "a/x"), Ordering::Less);
    }

    #[test]
    fn os_names_fall_back_for_invalid_unicode() {
        assert_eq!(
            cmp_os_names(OsStr::new("b2"), OsStr::new("b10")),
            Ordering::Less
        );
    }
}
