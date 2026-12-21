//! Cookie jar in the Netscape format that yt-dlp reads with `--cookies`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use url::Url;

/// Cookies that only a signed-in Google session has.
pub const SESSION_COOKIES: [&str; 2] = ["__Secure-1PSID", "__Secure-3PSID"];

const HTTP_ONLY_PREFIX: &str = "#HttpOnly_";

/// One cookie, as one line of a Netscape cookie file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cookie {
    /// Host or domain; a leading dot matches subdomains too.
    pub domain: String,
    pub path: String,
    pub name: String,
    pub value: String,
    pub secure: bool,
    pub http_only: bool,
    /// Unix time in seconds; 0 marks a session cookie.
    pub expires: i64,
}

/// Whether a cookie domain such as `.youtube.com` is `site` or one of its subdomains.
pub(crate) fn in_site(domain: &str, site: &str) -> bool {
    let bare = domain.trim_start_matches('.');
    bare == site || bare.strip_suffix(site).is_some_and(|h| h.ends_with('.'))
}

impl Cookie {
    fn matches(&self, host: &str, path: &str, now: i64) -> bool {
        let bare = self.domain.trim_start_matches('.');
        let domain_ok = host == bare
            || (self.domain.starts_with('.')
                && host.strip_suffix(bare).is_some_and(|h| h.ends_with('.')));
        domain_ok && path.starts_with(&self.path) && (self.expires == 0 || self.expires > now)
    }
}

/// Cookies keyed by domain, path and name, as browsers key them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Jar {
    cookies: BTreeMap<(String, String, String), Cookie>,
}

impl Jar {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Parses a Netscape cookie file and skips the lines it cannot read.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut jar = Self::new();
        for line in text.lines() {
            let (line, http_only) = match line.strip_prefix(HTTP_ONLY_PREFIX) {
                Some(rest) => (rest, true),
                None if line.trim().is_empty() || line.starts_with('#') => continue,
                None => (line, false),
            };
            let fields: Vec<&str> = line.split('\t').collect();
            let [domain, _, path, secure, expires, name, value] = fields[..] else {
                continue;
            };
            jar.insert(Cookie {
                domain: domain.to_owned(),
                path: path.to_owned(),
                name: name.to_owned(),
                value: value.to_owned(),
                secure: secure == "TRUE",
                http_only,
                expires: expires.parse().unwrap_or(0),
            });
        }
        jar
    }

    /// Writes the jar in the Netscape format.
    #[must_use]
    pub fn to_netscape(&self) -> String {
        let mut out = String::from("# Netscape HTTP Cookie File\n");
        for c in self.cookies.values() {
            let prefix = if c.http_only { HTTP_ONLY_PREFIX } else { "" };
            let flag = |b: bool| if b { "TRUE" } else { "FALSE" };
            let _ = writeln!(
                out,
                "{prefix}{}\t{}\t{}\t{}\t{}\t{}\t{}",
                c.domain,
                flag(c.domain.starts_with('.')),
                c.path,
                flag(c.secure),
                c.expires,
                c.name,
                c.value
            );
        }
        out
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        Ok(Self::parse(&fs::read_to_string(path)?))
    }

    /// Replaces the file at `path` in one rename, with mode 0600 on Unix.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let dir = path.parent().unwrap_or(Path::new("."));
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(self.to_netscape().as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(path).map_err(|e| e.error)?;
        Ok(())
    }

    pub fn insert(&mut self, cookie: Cookie) {
        let key = (
            cookie.domain.clone(),
            cookie.path.clone(),
            cookie.name.clone(),
        );
        self.cookies.insert(key, cookie);
    }

    pub fn iter(&self) -> impl Iterator<Item = &Cookie> {
        self.cookies.values()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.cookies.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cookies.is_empty()
    }

    /// Whether the jar holds a signed-in session for youtube.com.
    #[must_use]
    pub fn has_session(&self) -> bool {
        self.iter().any(|c| {
            SESSION_COOKIES.contains(&c.name.as_str()) && in_site(&c.domain, "youtube.com")
        })
    }

    /// The `Cookie` header a browser sends to `url` at Unix time `now`.
    #[must_use]
    pub fn header_for(&self, url: &Url, now: i64) -> String {
        let host = url.host_str().unwrap_or_default();
        self.iter()
            .filter(|c| c.matches(host, url.path(), now))
            .map(|c| format!("{}={}", c.name, c.value))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_match_stops_at_a_label_boundary() {
        assert!(in_site(".youtube.com", "youtube.com"));
        assert!(in_site("www.youtube.com", "youtube.com"));
        assert!(in_site("youtube.com", "youtube.com"));
        assert!(!in_site(".notyoutube.com", "youtube.com"));
        assert!(!in_site("youtube.com.evil.example", "youtube.com"));
    }

    const NOW: i64 = 1_800_000_000;
    const TEXT: &str = "# Netscape HTTP Cookie File\n\
        #HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t1900000000\t__Secure-3PSID\tpsid\n\
        .youtube.com\tTRUE\t/\tTRUE\t1900000000\t__Secure-3PSIDTS\tts0\n\
        .google.com\tTRUE\t/\tTRUE\t1900000000\tSID\tsid\n\
        www.youtube.com\tFALSE\t/\tFALSE\t0\tPREF\thl=en\n\
        .youtube.com\tTRUE\t/\tTRUE\t1000\tOLD\tgone\n\
        broken line\n";

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap_or_else(|e| panic!("{s}: {e}"))
    }

    #[test]
    fn round_trip() {
        let jar = Jar::parse(TEXT);
        assert_eq!(jar.len(), 5);
        assert!(
            jar.iter()
                .any(|c| c.name == "__Secure-3PSID" && c.http_only)
        );
        assert_eq!(Jar::parse(&jar.to_netscape()), jar);
    }

    #[test]
    fn session_needs_youtube_domain() {
        assert!(Jar::parse(TEXT).has_session());
        let google_only = TEXT.replace("#HttpOnly_.youtube.com", "#HttpOnly_.google.com");
        assert!(!Jar::parse(&google_only).has_session());
    }

    #[test]
    fn header_matches_domain_path_and_expiry() {
        let jar = Jar::parse(TEXT);
        let h = jar.header_for(&url("https://accounts.youtube.com/RotateCookies"), NOW);
        assert_eq!(h, "__Secure-3PSID=psid; __Secure-3PSIDTS=ts0");
        let h = jar.header_for(&url("https://www.youtube.com/account"), NOW);
        assert!(h.contains("PREF=hl=en"));
        assert!(!h.contains("SID=sid") && !h.contains("OLD"));
        assert_eq!(jar.header_for(&url("https://notyoutube.com/"), NOW), "");
    }

    #[test]
    fn save_replaces_file_with_private_mode() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cookies.txt");
        fs::write(&path, "old")?;
        let jar = Jar::parse(TEXT);
        jar.save(&path)?;
        assert_eq!(Jar::load(&path)?, jar);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        }
        Ok(())
    }
}
