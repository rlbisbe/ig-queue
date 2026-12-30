//! Turns a file name into a string that sorts the way people expect when
//! DynamoDB compares it byte by byte: `2.jpg` before `10.jpg`, case ignored.

/// Each run of digits is stripped of leading zeros and prefixed with its length.
/// The id makes the order stable when two images share a name.
pub fn pending(name: &str, id: &str) -> String {
    let lower = name.to_lowercase();
    let mut out = String::with_capacity(lower.len() + 48);
    let mut rest = lower.as_str();
    while let Some(c) = rest.chars().next() {
        if c.is_ascii_digit() {
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            let digits = rest[..end].trim_start_matches('0');
            out.push_str(&format!("{:03}{}", digits.len(), digits));
            rest = &rest[end..];
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out.push('\u{1}');
    out.push_str(id);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(names: &[&str]) -> Vec<String> {
        let mut v: Vec<_> = names.iter().map(|n| n.to_string()).collect();
        v.sort_by_key(|n| pending(n, "x"));
        v
    }

    #[test]
    fn numbers_sort_by_value() {
        assert_eq!(
            sorted(&["10.jpg", "2.jpg", "1.jpg", "100.jpg"]),
            ["1.jpg", "2.jpg", "10.jpg", "100.jpg"]
        );
        assert_eq!(
            sorted(&["img12b", "img2z", "img012a"]),
            ["img2z", "img012a", "img12b"]
        );
    }

    #[test]
    fn zero_padded_and_plain_numbers_mix() {
        assert_eq!(
            sorted(&["010.jpg", "9.jpg", "003.jpg"]),
            ["003.jpg", "9.jpg", "010.jpg"]
        );
    }

    #[test]
    fn dates_and_case() {
        assert_eq!(
            sorted(&["2027-01-10", "2027-01-9", "2026-12-31"]),
            ["2026-12-31", "2027-01-9", "2027-01-10"]
        );
        assert_eq!(
            sorted(&["b.jpg", "A.jpg", "C.jpg"]),
            ["A.jpg", "b.jpg", "C.jpg"]
        );
    }

    #[test]
    fn shorter_name_first_and_unicode_ok() {
        assert_eq!(sorted(&["foto 1 b", "foto 1"]), ["foto 1", "foto 1 b"]);
        assert_eq!(sorted(&["ñu 2", "ñu 1"]), ["ñu 1", "ñu 2"]);
    }
}
