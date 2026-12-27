//! Pure source URI parsing and nested Blob-style range resolution.
//! This module performs no I/O and does not grant capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceUriError { InvalidUri, UnsupportedScheme, InvalidAuthority, InvalidPath, InvalidGitUri, RangeOverflow }
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedSourceUri {
    File { uri: String, path: String },
    Https { uri: String },
    GitHttps { repository: String, reference: Option<String>, path: String },
}
fn hex(b: u8) -> bool { b.is_ascii_hexdigit() }
fn decode_component(raw: &str, error: SourceUriError) -> Result<String, SourceUriError> {
    let bytes = raw.as_bytes(); let mut out = Vec::with_capacity(bytes.len()); let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() || !hex(bytes[i+1]) || !hex(bytes[i+2]) { return Err(error); }
            let h = (bytes[i+1] as char).to_digit(16).ok_or(error)?;
            let l = (bytes[i+2] as char).to_digit(16).ok_or(error)?;
            out.push(((h << 4) | l) as u8); i += 3;
        } else { out.push(bytes[i]); i += 1; }
    }
    let value = String::from_utf8(out).map_err(|_| error)?;
    if value.chars().any(|c| c == '\0' || c.is_control()) { return Err(error); }
    Ok(value)
}
fn validate_path(raw: &str, absolute: bool, error: SourceUriError) -> Result<Vec<String>, SourceUriError> {
    let lower = raw.to_ascii_lowercase();
    if raw.contains('\\') || raw.contains('\0') || lower.contains("%2f") || lower.contains("%5c") { return Err(error); }
    if absolute && !raw.starts_with('/') { return Err(error); }
    let parts = raw.split('/').map(|p| decode_component(p, error)).collect::<Result<Vec<_>,_>>()?;
    if parts.iter().any(|p| p == "." || p == "..") { return Err(error); }
    Ok(parts)
}
fn valid_git_ref(value: &str) -> bool {
    !value.is_empty() && !value.starts_with('-') && !value.starts_with('/') &&
    !value.ends_with('/') && !value.ends_with('.') && !value.contains("..") &&
    !value.contains("@{") &&
    !value.chars().any(|c| c.is_control() || c == ' ' || c == '~' || c == '^' || c == ':' || c == '?' || c == '*' || c == '[' || c == '\\') &&
    value.split('/').all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}
fn parse_fragment(raw: &str) -> Result<(Option<String>, String), SourceUriError> {
    let mut reference = None; let mut path = None;
    for pair in raw.split('&') {
        let (key, raw_value) = pair.split_once('=').ok_or(SourceUriError::InvalidGitUri)?;
        let lower = raw_value.to_ascii_lowercase();
        if lower.contains("%2f") || lower.contains("%5c") { return Err(SourceUriError::InvalidGitUri); }
        let key = decode_component(key, SourceUriError::InvalidGitUri)?;
        let value = decode_component(raw_value, SourceUriError::InvalidGitUri)?;
        match key.as_str() {
            "ref" if reference.is_none() && valid_git_ref(&value) => reference = Some(value),
            "path" if path.is_none() && !value.is_empty() => path = Some(value),
            "ref" | "path" => return Err(SourceUriError::InvalidGitUri),
            _ => return Err(SourceUriError::InvalidGitUri),
        }
    }
    let path = path.ok_or(SourceUriError::InvalidGitUri)?;
    if path.starts_with('/') || path.contains('\\') || path.split('/').any(|p| p.is_empty() || p == "." || p == "..") { return Err(SourceUriError::InvalidGitUri); }
    Ok((reference, path))
}
fn valid_authority(authority: &str) -> bool {
    if authority.is_empty() || authority.contains('@') || authority.contains('%') || authority.contains('\\') || authority.chars().any(|c| c.is_whitespace() || c.is_control()) { return false; }
    let (host, port) = if authority.starts_with('[') {
        let Some(end) = authority.find(']') else { return false; };
        let host = &authority[1..end];
        if host.parse::<std::net::Ipv6Addr>().is_err() { return false; }
        let suffix = &authority[end + 1..];
        let port = if suffix.is_empty() { None } else if let Some(p) = suffix.strip_prefix(':') { Some(p) } else { return false; };
        (host, port)
    } else {
        let mut pieces = authority.split(':');
        let host = pieces.next().unwrap_or("");
        let port = pieces.next();
        if pieces.next().is_some() || host.is_empty() { return false; }
        if host.starts_with('.') || host.ends_with('.') || host.split('.').any(|label| label.is_empty() || label.starts_with('-') || label.ends_with('-') || !label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')) { return false; }
        // WHATWG URL treats all-numeric/dotted hosts as IPv4, not DNS names.
        // Reject invalid IPv4 forms instead of letting the Rust and TS parsers
        // disagree about the authority that a capability will contact.
        if host.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            && host.parse::<std::net::Ipv4Addr>().is_err() { return false; }
        (host, port)
    };
    if host.is_empty() { return false; }
    match port { None => true, Some(p) => p.parse::<u16>().map(|n| n > 0).unwrap_or(false) }
}
fn rest_after_scheme<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    input.get(..prefix.len()).filter(|p| p.eq_ignore_ascii_case(prefix)).map(|_| &input[prefix.len()..])
}
fn valid_percent_encoding(input: &str) -> bool {
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() || !hex(bytes[i + 1]) || !hex(bytes[i + 2]) { return false; }
            i += 3;
        } else { i += 1; }
    }
    true
}
pub fn parse_source_uri(input: &str) -> Result<ParsedSourceUri, SourceUriError> {
    if input.is_empty() || input.trim() != input || input.chars().any(|c| c.is_control() || c == ' ') || !valid_percent_encoding(input) || input.to_ascii_lowercase().contains("%00") { return Err(SourceUriError::InvalidUri); }
    let (scheme, _) = input.split_once(':').ok_or(SourceUriError::InvalidUri)?;
    match scheme.to_ascii_lowercase().as_str() {
        "file" => {
            let rest = rest_after_scheme(input, "file://").ok_or(SourceUriError::InvalidAuthority)?;
            let (authority, path) = rest.split_once('/').ok_or(SourceUriError::InvalidPath)?;
            if !authority.is_empty() || path.contains('?') || path.contains('#') { return Err(SourceUriError::InvalidAuthority); }
            let parts = validate_path(&format!("/{path}"), true, SourceUriError::InvalidPath)?;
            let decoded = format!("/{}", parts.iter().skip(1).cloned().collect::<Vec<_>>().join("/"));
            Ok(ParsedSourceUri::File { uri: input.to_string(), path: decoded })
        }
        "https" => {
            let rest = rest_after_scheme(input, "https://").ok_or(SourceUriError::InvalidUri)?;
            let authority_end = rest.find(|c| c == '/' || c == '?' || c == '#').unwrap_or(rest.len());
            let authority = &rest[..authority_end];
            if !valid_authority(authority) { return Err(SourceUriError::InvalidAuthority); }
            let suffix = &rest[authority_end..];
            let raw_path = if suffix.starts_with('/') { suffix.split(|c| c == '?' || c == '#').next().unwrap_or("") } else { "/" };
            validate_path(raw_path, true, SourceUriError::InvalidPath)?;
            if let Some((_, query_and_fragment)) = suffix.split_once('?') {
                let query = query_and_fragment.split('#').next().unwrap_or("");
                decode_component(query, SourceUriError::InvalidUri)?;
            }
            Ok(ParsedSourceUri::Https { uri: input.to_string() })
        }
        "git+https" => {
            let rest = rest_after_scheme(input, "git+https://").ok_or(SourceUriError::InvalidGitUri)?;
            let (tail, fragment) = rest.split_once('#').ok_or(SourceUriError::InvalidGitUri)?;
            if fragment.contains('#') || tail.contains('?') { return Err(SourceUriError::InvalidGitUri); }
            let authority = tail.split('/').next().unwrap_or("");
            if !valid_authority(authority) { return Err(SourceUriError::InvalidAuthority); }
            let repo_path = &tail[authority.len()..];
            let repo_parts = validate_path(repo_path, true, SourceUriError::InvalidGitUri)?;
            if repo_parts.len() < 3 || !repo_parts[0].is_empty() || repo_parts.iter().skip(1).any(|p| p.is_empty()) { return Err(SourceUriError::InvalidGitUri); }
            let (reference, path) = parse_fragment(fragment)?;
            Ok(ParsedSourceUri::GitHttps { repository: format!("https://{tail}"), reference, path })
        }
        _ => Err(SourceUriError::UnsupportedScheme),
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SliceStep { pub start: Option<i64>, pub end: Option<i64> }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange { pub start: u64, pub end: u64 }
impl ByteRange { pub fn len(self) -> u64 { self.end - self.start } pub fn is_empty(self) -> bool { self.start == self.end } }
fn relative(value: Option<i64>, default: u64, len: u64) -> u64 {
    match value { None => default, Some(v) if v >= 0 => (v as u64).min(len), Some(v) => len.saturating_sub(v.unsigned_abs()) }
}
/// Resolve nested Blob.slice() calls. All ranges are half-open and clamped.
pub fn resolve_slice_steps(size: u64, steps: &[SliceStep]) -> Result<ByteRange, SourceUriError> {
    const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
    if size > MAX_SAFE_INTEGER { return Err(SourceUriError::RangeOverflow); }
    let mut base = 0_u64; let mut len = size;
    for step in steps {
        let start = relative(step.start, 0, len);
        let end = relative(step.end, len, len);
        let next_end = start.max(end);
        base = base.checked_add(start).ok_or(SourceUriError::RangeOverflow)?;
        len = next_end - start;
    }
    let end = base.checked_add(len).ok_or(SourceUriError::RangeOverflow)?;
    if end > size { return Err(SourceUriError::RangeOverflow); }
    Ok(ByteRange { start: base, end })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn uri_hostile_vectors() {
        for good in ["file:///tmp/a%20b", "https://example.test/a?x=1", "https://example.test?x=1", "git+https://example.test/org/repo.git#ref=main&path=src/lib.rs"] { assert!(parse_source_uri(good).is_ok(), "{good}"); }
        for bad in ["ftp://example.test/a", "file://remote/tmp/a", "file:///tmp/%2e%2e/secret", "https://user:pass@example.test/a", "https://example.test/%2fetc", "https://example.test/%zz", "https://example.test:99999/a", "https://example.test/?q=%zz", "https://example.test/?q=%00", "https://example.test:0/a", "https://example.test./a", "https://éxample.test/a", "https://999.999.999.999/a", "git+https://example.test//org/repo.git#path=a", "git+https://example.test/org/repo.git#ref=bad..ref&path=a", "git+https://example.test/org/repo.git#path=../secret", "git+https://example.test/org/repo.git#path=a%2fb", "git+https://example.test/org/repo.git#path=a&path=b", "git+https://example.test/org/repo.git#path=a&other=x"] { assert!(parse_source_uri(bad).is_err(), "accepted {bad}"); }
    }
    #[test]
    fn slice_vectors() {
        assert_eq!(resolve_slice_steps(100, &[SliceStep { start: Some(10), end: Some(80) }, SliceStep { start: Some(5), end: Some(15) }]).unwrap(), ByteRange { start: 15, end: 25 });
        assert_eq!(resolve_slice_steps(10, &[SliceStep { start: Some(-3), end: None }]).unwrap(), ByteRange { start: 7, end: 10 });
        assert_eq!(resolve_slice_steps(10, &[SliceStep { start: Some(8), end: Some(2) }]).unwrap(), ByteRange { start: 8, end: 8 });
        assert_eq!(resolve_slice_steps(10, &[SliceStep { start: Some(99), end: None }]).unwrap(), ByteRange { start: 10, end: 10 });
        assert_eq!(resolve_slice_steps(0, &[]).unwrap(), ByteRange { start: 0, end: 0 });
        assert_eq!(resolve_slice_steps(10, &[SliceStep { start: Some(i64::MIN), end: None }]).unwrap(), ByteRange { start: 0, end: 10 });
        assert_eq!(resolve_slice_steps(u64::MAX, &[]), Err(SourceUriError::RangeOverflow));
    }
}