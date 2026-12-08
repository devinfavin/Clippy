/// Strip the directory from a path so logs never contain the user's home
/// directory or other path components. Returns the filename only.
pub(crate) fn basename(path: &str) -> &str {
    std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
}

/// Truncate a string to at most `max` bytes for log entries, appending "…" if
/// cut. The cut backs up to a character boundary: ffmpeg's stderr quotes file
/// names, and slicing through a multi-byte character panics.
pub(crate) fn trunc(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// Escape a path for ffmpeg's concat-demuxer text format ("file '...'").
/// Rejects paths containing newline/CR — without this, a crafted filename
/// like `evil\nfile '/etc/passwd'` would let the attacker inject additional
/// concat directives and exfiltrate or substitute files into the output.
pub(crate) fn escape_concat_path(p: &str) -> Result<String, String> {
    if p.contains('\n') || p.contains('\r') {
        return Err("path contains newline/CR characters".into());
    }
    Ok(p.replace('\\', "/").replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trunc_never_splits_a_character() {
        assert_eq!(trunc("short", 10), "short");
        assert_eq!(trunc("abcdef", 3), "abc…");
        // "é" is two bytes: a cut at byte 2 lands inside it.
        assert_eq!(trunc("aéb", 2), "a…");
        assert_eq!(trunc("日本語のファイル.mp4", 4), "日…");
        assert_eq!(trunc("日本", 0), "…");
    }
}
