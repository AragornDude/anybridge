//! File names chosen by the *other* device are untrusted: reduce them to a single, harmless
//! path component before they get anywhere near a filesystem.

const MAX_BYTES: usize = 200;

/// A safe file name: last path component only, no control characters, no leading dots
/// (hidden files / `..`), no characters Windows-formatted drives reject, bounded length.
pub fn sanitize(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let mut s: String = base
        .chars()
        .map(|c| match c {
            c if c.is_control() => '_',
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            // Bidi overrides can disguise an extension ("txt.exe" shown as "exe.txt").
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => '_',
            c => c,
        })
        .collect();
    let trimmed = s.trim_matches(|c: char| c.is_whitespace() || c == '.');
    s = trimmed.to_string();
    if s.is_empty() {
        s = "file".into();
    }
    if s.len() > MAX_BYTES {
        let (stem, ext) = split_ext(&s);
        let ext = if ext.len() <= 16 { ext } else { "" };
        let mut end = MAX_BYTES - ext.len();
        while !stem.is_char_boundary(end) {
            end -= 1;
        }
        s = format!("{}{}", &stem[..end], ext);
    }
    s
}

/// ("archive.tar", ".gz") style split; the extension includes its dot.
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

/// `n`-th alternative for a name that is taken: "photo.jpg" -> "photo (1).jpg".
pub fn candidate(name: &str, n: u32) -> String {
    if n == 0 {
        return name.to_string();
    }
    let (stem, ext) = split_ext(name);
    format!("{stem} ({n}){ext}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_paths_and_traversal() {
        assert_eq!(sanitize("../../etc/passwd"), "passwd");
        assert_eq!(sanitize("..\\..\\evil.bat"), "evil.bat");
        assert_eq!(sanitize("/abs/path/x.txt"), "x.txt");
        assert_eq!(sanitize(".."), "file");
        assert_eq!(sanitize("."), "file");
        assert_eq!(sanitize(""), "file");
        assert_eq!(sanitize("dir/"), "file");
        assert_eq!(sanitize(".bashrc"), "bashrc");
    }

    #[test]
    fn removes_dangerous_characters() {
        assert_eq!(sanitize("a\0b\nc.txt"), "a_b_c.txt");
        assert_eq!(sanitize("photo\u{202e}gpj.exe"), "photo_gpj.exe");
        assert_eq!(sanitize("what?.txt"), "what_.txt");
        assert_eq!(sanitize("  spaced.txt  "), "spaced.txt");
    }

    #[test]
    fn bounds_length_and_keeps_extension() {
        let long = format!("{}.jpg", "é".repeat(300));
        let s = sanitize(&long);
        assert!(s.len() <= MAX_BYTES);
        assert!(s.ends_with(".jpg"));
    }

    #[test]
    fn candidates() {
        assert_eq!(candidate("a.txt", 0), "a.txt");
        assert_eq!(candidate("a.txt", 2), "a (2).txt");
        assert_eq!(candidate("noext", 1), "noext (1)");
        assert_eq!(candidate(".hidden", 1), ".hidden (1)");
    }
}
