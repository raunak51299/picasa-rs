//! "Check for updates" against the GitHub Releases API.
//!
//! Manual only: the caller runs this on a worker thread when the user
//! clicks the button in Settings → About. Fetching is WinINet (no new
//! dependency); parsing and version comparison are pure and unit-tested.

use anyhow::{Context, Result, bail};

const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/raunak51299/picasa-rs/releases/latest";
/// Fallback page when the API response carries no `html_url`.
const RELEASES_PAGE_URL: &str = "https://github.com/raunak51299/picasa-rs/releases";
/// Cap on the API response we are willing to read.
const MAX_RESPONSE_BYTES: usize = 256 * 1024;

/// A newer release found by the check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReleaseInfo {
    /// Tag as published, e.g. `v0.5.0`.
    pub tag: String,
    /// Browser URL of the release page.
    pub url: String,
}

/// Fetch the latest release and return it when it is newer than
/// `current_version`; `Ok(None)` means already up to date.
pub(crate) fn check_latest(current_version: &str) -> Result<Option<ReleaseInfo>> {
    let body = fetch_latest_release_json()?;
    let tag =
        parse_release_tag(&body).context("the release response did not include a version tag")?;
    if !is_newer(&tag, current_version) {
        return Ok(None);
    }
    let url = parse_release_url(&body).unwrap_or_else(|| RELEASES_PAGE_URL.to_string());
    Ok(Some(ReleaseInfo { tag, url }))
}

/// `"tag_name"` of the latest-release response, e.g. `v0.5.0`.
pub(crate) fn parse_release_tag(json: &str) -> Option<String> {
    json_string_field(json, "tag_name")
}

/// `"html_url"` of the latest-release response.
pub(crate) fn parse_release_url(json: &str) -> Option<String> {
    json_string_field(json, "html_url")
}

/// Extract a JSON string field by key. Deliberately minimal (no JSON
/// parser dependency): finds `"key"`, skips to the opening quote of the
/// value, and reads until the matching unescaped quote, decoding the
/// common one-character escapes.
fn json_string_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let after_key = json.find(&needle)? + needle.len();
    let rest = &json[after_key..];
    let colon = rest.find(':')?;
    let rest = rest[colon + 1..].trim_start();
    let mut chars = rest.strip_prefix('"')?.chars();
    let mut value = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some(value),
            '\\' => match chars.next()? {
                '"' => value.push('"'),
                '\\' => value.push('\\'),
                '/' => value.push('/'),
                'n' => value.push('\n'),
                't' => value.push('\t'),
                'r' => value.push('\r'),
                other => {
                    value.push(other);
                }
            },
            _ => value.push(ch),
        }
    }
    None
}

/// Numeric dotted parts of a version/tag (`v1.2.3` → `[1, 2, 3]`).
/// `None` when any part is not a plain non-negative integer.
pub(crate) fn parse_version_parts(version: &str) -> Option<Vec<u64>> {
    let version = version
        .trim()
        .strip_prefix(['v', 'V'])
        .unwrap_or(version.trim());
    if version.is_empty() {
        return None;
    }
    version
        .split('.')
        .map(|part| {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            part.parse().ok()
        })
        .collect()
}

/// Whether `latest` (tag, `v` prefix optional) is a newer version than
/// `current`. Missing trailing parts count as zero; unparseable inputs
/// are never newer.
pub(crate) fn is_newer(latest: &str, current: &str) -> bool {
    let (Some(latest), Some(current)) = (parse_version_parts(latest), parse_version_parts(current))
    else {
        return false;
    };
    let len = latest.len().max(current.len());
    for index in 0..len {
        let a = latest.get(index).copied().unwrap_or(0);
        let b = current.get(index).copied().unwrap_or(0);
        match a.cmp(&b) {
            std::cmp::Ordering::Greater => return true,
            std::cmp::Ordering::Less => return false,
            std::cmp::Ordering::Equal => {}
        }
    }
    false
}

#[cfg(windows)]
fn fetch_latest_release_json() -> Result<String> {
    use std::ffi::c_void;

    use windows::Win32::Networking::WinInet::{
        INTERNET_FLAG_RELOAD, INTERNET_FLAG_SECURE, INTERNET_OPEN_TYPE_PRECONFIG,
        InternetCloseHandle, InternetOpenUrlW, InternetOpenW, InternetReadFile,
    };
    use windows::core::PCWSTR;

    // RAII close for WinINet handles (`*mut c_void`, null = failure).
    struct Handle(*mut c_void);
    impl Drop for Handle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is a live WinINet handle closed once here.
                let _ = unsafe { InternetCloseHandle(self.0) };
            }
        }
    }

    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain([0]).collect() };
    let agent = wide(concat!("picasa-rs/", env!("CARGO_PKG_VERSION")));
    // SAFETY: `agent` is NUL-terminated and outlives the call. PRECONFIG
    // uses the registry/system proxy settings; no proxy bypass needed.
    let session = unsafe {
        InternetOpenW(
            PCWSTR::from_raw(agent.as_ptr()),
            INTERNET_OPEN_TYPE_PRECONFIG.0,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    };
    if session.is_null() {
        bail!(
            "could not open an update session: {}",
            windows::core::Error::from_thread()
        );
    }
    let _session = Handle(session);

    let url = wide(LATEST_RELEASE_URL);
    let headers: Vec<u16> = "Accept: application/vnd.github+json\r\n"
        .encode_utf16()
        .collect();
    // SAFETY: `url` is NUL-terminated; `headers` is a valid header block
    // for the documented length.
    let request = unsafe {
        InternetOpenUrlW(
            session,
            PCWSTR::from_raw(url.as_ptr()),
            Some(&headers),
            INTERNET_FLAG_RELOAD | INTERNET_FLAG_SECURE,
            None,
        )
    };
    if request.is_null() {
        bail!(
            "could not reach the update server: {}",
            windows::core::Error::from_thread()
        );
    }
    let _request = Handle(request);

    let mut body: Vec<u8> = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let mut read = 0u32;
        // SAFETY: `buffer` is a valid writable region of `read` bytes max;
        // `read` is a valid out-pointer.
        unsafe {
            InternetReadFile(
                request,
                buffer.as_mut_ptr() as *mut c_void,
                buffer.len() as u32,
                &mut read,
            )
        }
        .map_err(|error| anyhow::anyhow!("could not read the update response: {error}"))?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&buffer[..read as usize]);
        if body.len() > MAX_RESPONSE_BYTES {
            bail!("the update response was unexpectedly large");
        }
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

#[cfg(not(windows))]
fn fetch_latest_release_json() -> Result<String> {
    bail!("update checks are only available on Windows")
}

#[cfg(test)]
mod tests {
    use super::{is_newer, parse_release_tag, parse_release_url, parse_version_parts};

    const SAMPLE: &str = r#"{
  "url": "https://api.github.com/repos/raunak51299/picasa-rs/releases/1",
  "html_url": "https://github.com/raunak51299/picasa-rs/releases/tag/v0.5.0",
  "tag_name": "v0.5.0",
  "name": "v0.5.0"
}"#;

    #[test]
    fn parses_tag_and_url_from_the_api_response() {
        assert_eq!(parse_release_tag(SAMPLE).as_deref(), Some("v0.5.0"));
        assert_eq!(
            parse_release_url(SAMPLE).as_deref(),
            Some("https://github.com/raunak51299/picasa-rs/releases/tag/v0.5.0")
        );
        assert_eq!(parse_release_tag("{}"), None);
        assert_eq!(parse_release_tag(r#"{"tag_name": 3}"#), None);
        assert_eq!(
            parse_release_tag(r#"{"tag_name": "v1\"2"}"#).as_deref(),
            Some("v1\"2")
        );
    }

    #[test]
    fn version_parts_strip_the_prefix_and_reject_junk() {
        assert_eq!(parse_version_parts("v0.4.0"), Some(vec![0, 4, 0]));
        assert_eq!(parse_version_parts("0.4.0"), Some(vec![0, 4, 0]));
        assert_eq!(parse_version_parts(" 1.2 "), Some(vec![1, 2]));
        assert_eq!(parse_version_parts("v1.x.0"), None);
        assert_eq!(parse_version_parts(""), None);
        assert_eq!(parse_version_parts("v"), None);
        assert_eq!(parse_version_parts("1..2"), None);
    }

    #[test]
    fn newer_comparison_covers_equal_older_and_padded() {
        assert!(is_newer("v0.5.0", "0.4.0"));
        assert!(is_newer("v0.4.1", "0.4.0"));
        assert!(is_newer("v1.0", "0.9.9"));
        assert!(is_newer("0.4.0.1", "0.4.0"));
        assert!(!is_newer("v0.4.0", "0.4.0"));
        assert!(!is_newer("v0.4", "0.4.0"));
        assert!(!is_newer("v0.3.9", "0.4.0"));
        assert!(!is_newer("not-a-version", "0.4.0"));
        assert!(!is_newer("v9.9.9", "junk"));
    }
}
