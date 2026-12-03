//! What GitHub says about Sonora's releases: the newest one this copy can
//! update to, and what's new in it.

use std::cmp::Ordering;
use std::fmt;

/// A version like `0.1.0-alpha.9`, ordered as SemVer orders them: a
/// pre-release comes before its release, and the parts of a pre-release
/// compare as numbers where they're numbers (`alpha.10` is after `alpha.9`).
#[derive(Debug, Clone)]
pub struct Version {
    core: [u64; 3],
    pre: Vec<String>,
}

impl Version {
    /// Parses `1.2.3`, `1.2.3-alpha.4` or a tag like `v1.2.3`; build
    /// metadata (`+...`) is ignored, as SemVer says.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let text = text.strip_prefix('v').unwrap_or(text);
        let text = text.split('+').next()?;
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (text, None),
        };
        let mut numbers = core.split('.').map(|part| part.parse::<u64>().ok());
        let core = [numbers.next()??, numbers.next()??, numbers.next()??];
        if numbers.next().is_some() {
            return None;
        }
        let pre: Vec<String> = pre.map_or_else(Vec::new, |pre| pre.split('.').map(str::to_string).collect());
        if pre.iter().any(String::is_empty) {
            return None;
        }
        Some(Self { core, pre })
    }

    /// This copy of Sonora's version.
    pub fn current() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).expect("the package version is a version")
    }

    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let [major, minor, patch] = self.core;
        write!(f, "{major}.{minor}.{patch}")?;
        if self.is_prerelease() {
            write!(f, "-{}", self.pre.join("."))?;
        }
        Ok(())
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.core.cmp(&other.core).then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                for (a, b) in self.pre.iter().zip(&other.pre) {
                    let order = match (a.parse::<u64>(), b.parse::<u64>()) {
                        (Ok(a), Ok(b)) => a.cmp(&b),
                        (Ok(_), Err(_)) => Ordering::Less,
                        (Err(_), Ok(_)) => Ordering::Greater,
                        (Err(_), Err(_)) => a.cmp(b),
                    };
                    if order != Ordering::Equal {
                        return order;
                    }
                }
                self.pre.len().cmp(&other.pre.len())
            }
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Version {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Version {}

/// The systems Sonora publishes a package for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    /// `Sonora.exe`: the whole app in one file.
    Windows,
    /// `sonora-<version>-linux-x86_64.tar.gz`, holding the `sonora` program.
    LinuxX64,
    /// No package: never updates.
    Other,
}

impl Platform {
    pub const THIS: Platform = if cfg!(windows) {
        Platform::Windows
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Platform::LinuxX64
    } else {
        Platform::Other
    };

    fn is_package(self, name: &str) -> bool {
        match self {
            Platform::Windows => name.eq_ignore_ascii_case("Sonora.exe"),
            Platform::LinuxX64 => name.starts_with("sonora-") && name.ends_with("-linux-x86_64.tar.gz"),
            Platform::Other => false,
        }
    }
}

/// A published release with a package for this system.
#[derive(Debug, Clone)]
pub struct Release {
    pub version: Version,
    pub tag: String,
    /// The release's page on GitHub.
    pub page: String,
    pub package: Package,
    /// The release's own notes (Markdown), for when the changelog can't be
    /// fetched.
    pub body: String,
}

/// The file to download.
#[derive(Debug, Clone)]
pub struct Package {
    pub name: String,
    pub url: String,
    pub size: u64,
    /// GitHub's SHA-256 of the file, where it gives one.
    pub sha256: Option<[u8; 32]>,
}

/// The newest release after `current` with a package for `platform`, from
/// GitHub's list of releases (`GET /repos/{owner}/{repo}/releases`), whose
/// packages must come from `repository`'s own releases. Drafts never count,
/// and pre-releases only for a copy that's a pre-release itself: someone on
/// a release stays on releases.
pub fn newest(json: &str, current: &Version, repository: &str, platform: Platform) -> Result<Option<Release>, String> {
    let releases: serde_json::Value =
        serde_json::from_str(json).map_err(|error| format!("GitHub's list of releases didn't make sense ({error})"))?;
    let releases = releases.as_array().ok_or("GitHub's list of releases wasn't a list")?;
    let downloads = format!("{}/releases/download/", repository.trim_end_matches('/'));

    let mut newest: Option<Release> = None;
    for release in releases {
        let text = |key: &str| release[key].as_str().unwrap_or_default().to_string();
        if release["draft"].as_bool() != Some(false) {
            continue;
        }
        let tag = text("tag_name");
        let Some(version) = Version::parse(&tag) else { continue };
        if version <= *current || (version.is_prerelease() && !current.is_prerelease()) {
            continue;
        }
        if newest.as_ref().is_some_and(|newest| newest.version >= version) {
            continue;
        }
        let assets = release["assets"].as_array().map(Vec::as_slice).unwrap_or_default();
        let package = assets.iter().find_map(|asset| {
            let name = asset["name"].as_str()?;
            let url = asset["browser_download_url"].as_str()?;
            if !platform.is_package(name) || !url.starts_with(&downloads) {
                return None;
            }
            Some(Package {
                name: name.to_string(),
                url: url.to_string(),
                size: asset["size"].as_u64()?,
                sha256: asset["digest"].as_str().and_then(|digest| digest.strip_prefix("sha256:")).and_then(parse_hex),
            })
        });
        let Some(package) = package else { continue };
        newest = Some(Release { version, tag, page: text("html_url"), package, body: text("body") });
    }
    Ok(newest)
}

fn parse_hex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut bytes = [0u8; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(bytes)
}

/// One line of what's new.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    /// Its heading: New, Changed, Fixed…
    pub kind: String,
    /// The change in a few words.
    pub title: String,
    /// The rest of what the changelog says about it (may be empty).
    pub detail: String,
}

/// What's new after `after`, up to and including `upto`, from a changelog
/// in Sonora's format (`## <version> (<date>)`, then `### New` and the like
/// over a list), newest first. Covers versions that were never published
/// on their own, which the newest release's notes only mention.
pub fn changelog_notes(changelog: &str, after: &Version, upto: &Version) -> Vec<Note> {
    let mut wanted = false;
    notes(changelog, |heading| {
        if let Some(version) = heading {
            wanted = Version::parse(version.split_whitespace().next().unwrap_or_default())
                .is_some_and(|version| version > *after && version <= *upto);
        }
        wanted
    })
}

/// What's new from one release's own notes.
pub fn release_notes(body: &str) -> Vec<Note> {
    notes(body, |_| true)
}

/// Each top-level item of the lists in `markdown`; `wanted` is told each
/// `## ` heading as it comes (`Some`), and asked about each item (`None`).
fn notes(markdown: &str, mut wanted: impl FnMut(Option<&str>) -> bool) -> Vec<Note> {
    let mut notes = Vec::new();
    let mut kind = String::new();
    for line in markdown.lines() {
        let line = line.trim_end();
        if let Some(heading) = line.strip_prefix("## ") {
            wanted(Some(heading));
            kind.clear();
        } else if let Some(heading) = line.strip_prefix("### ") {
            kind = heading.trim().to_string();
        } else if let Some(item) = line.strip_prefix("- ") {
            if wanted(None) {
                let (title, detail) = split_title(item);
                notes.push(Note { kind: kind.clone(), title, detail });
            }
        }
    }
    notes
}

/// An item's bold start is its title (`**Share to Discord**: right-click…`);
/// one without is all title.
fn split_title(item: &str) -> (String, String) {
    if let Some((title, rest)) = item.strip_prefix("**").and_then(|bold| bold.split_once("**")) {
        let title = plain(title).trim().trim_end_matches(['.', ':']).to_string();
        let detail = plain(rest.trim_start_matches(['.', ':']).trim());
        return (title, detail);
    }
    (plain(item).trim().to_string(), String::new())
}

/// Markdown as plain text: links become their text, emphasis and code
/// marks go.
fn plain(markdown: &str) -> String {
    let mut out = String::new();
    let mut rest = markdown;
    while let Some(open) = rest.find('[') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let link = after.find("](").and_then(|close| Some((close, close + 2 + after[close + 2..].find(')')?)));
        match link {
            Some((close, end)) => {
                out.push_str(&after[..close]);
                rest = &after[end + 1..];
            }
            None => {
                out.push('[');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out.replace("**", "").replace('`', "")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[test]
    fn versions_order_as_semver_does() {
        let ordered = ["0.1.0-alpha.2", "0.1.0-alpha.9", "0.1.0-alpha.10", "0.1.0-beta", "0.1.0-beta.1", "0.1.0-rc.1", "0.1.0", "0.1.1", "0.2.0", "1.0.0"];
        for pair in ordered.windows(2) {
            assert!(v(pair[0]) < v(pair[1]), "{} < {}", pair[0], pair[1]);
        }
        assert_eq!(v("v0.1.0-alpha.9"), v("0.1.0-alpha.9+build.5"));
        assert_eq!(v("v0.1.0-alpha.9").to_string(), "0.1.0-alpha.9");
        for bad in ["", "1.2", "1.2.3.4", "1.2.x", "1.2.3-", "1.2.3-alpha..1", "alpha"] {
            assert!(Version::parse(bad).is_none(), "{bad}");
        }
        assert!(Version::current().to_string() == env!("CARGO_PKG_VERSION"));
    }

    const REPOSITORY: &str = "https://github.com/HI-moogy/Sonora";

    fn release(tag: &str, draft: bool, assets: &[(&str, &str)]) -> serde_json::Value {
        serde_json::json!({
            "tag_name": tag,
            "draft": draft,
            "prerelease": tag.contains('-'),
            "html_url": format!("{REPOSITORY}/releases/tag/{tag}"),
            "body": "### New\n\n- **A thing**: it does it.",
            "assets": assets.iter().map(|(name, url)| serde_json::json!({
                "name": name,
                "size": 1234,
                "browser_download_url": url,
                "digest": "sha256:a1350d5ea33f6bc8eb5e22e5bbc2efc0d79f621e93beae40f278681624a4e13b",
            })).collect::<Vec<_>>(),
        })
    }

    /// A release with the Windows package.
    fn with_exe(tag: &str, draft: bool) -> serde_json::Value {
        release(tag, draft, &[("Sonora.exe", &format!("{REPOSITORY}/releases/download/{tag}/Sonora.exe"))])
    }

    fn newest_tag(releases: &[serde_json::Value], current: &str, platform: Platform) -> Option<String> {
        let json = serde_json::Value::Array(releases.to_vec()).to_string();
        newest(&json, &v(current), REPOSITORY, platform).unwrap().map(|release| release.tag)
    }

    #[test]
    fn picks_the_newest_published_release_with_a_package_for_this_system() {
        let linux = (
            "sonora-0.1.0-alpha.12-linux-x86_64.tar.gz",
            "https://github.com/HI-moogy/Sonora/releases/download/v0.1.0-alpha.12/sonora-0.1.0-alpha.12-linux-x86_64.tar.gz",
        );
        let releases = [
            release("v0.1.0-alpha.12", false, &[linux]),
            with_exe("v0.1.0-alpha.11", true),
            with_exe("v0.1.0-alpha.9", false),
            with_exe("v0.1.0-alpha.10", false),
            with_exe("alpha", false),
        ];
        assert_eq!(newest_tag(&releases, "0.1.0-alpha.8", Platform::Windows).as_deref(), Some("v0.1.0-alpha.10"));
        assert_eq!(newest_tag(&releases, "0.1.0-alpha.8", Platform::LinuxX64).as_deref(), Some("v0.1.0-alpha.12"));
        assert_eq!(newest_tag(&releases, "0.1.0-alpha.10", Platform::Windows), None);
        assert_eq!(newest_tag(&releases, "0.1.0-alpha.8", Platform::Other), None);
    }

    #[test]
    fn a_release_stays_on_releases() {
        let releases = [with_exe("v0.2.0-beta.1", false), with_exe("v0.1.1", false)];
        assert_eq!(newest_tag(&releases, "0.1.0", Platform::Windows).as_deref(), Some("v0.1.1"));
        assert_eq!(newest_tag(&releases, "0.1.0-alpha.9", Platform::Windows).as_deref(), Some("v0.2.0-beta.1"));
    }

    #[test]
    fn packages_from_anywhere_else_are_ignored() {
        let releases = [release("v0.1.0-alpha.10", false, &[("Sonora.exe", "https://example.com/Sonora.exe")])];
        assert_eq!(newest_tag(&releases, "0.1.0-alpha.9", Platform::Windows), None);
    }

    #[test]
    fn a_package_carries_githubs_digest() {
        let json = serde_json::Value::Array(vec![with_exe("v0.1.0-alpha.10", false)]).to_string();
        let found = newest(&json, &v("0.1.0-alpha.9"), REPOSITORY, Platform::Windows).unwrap().unwrap();
        assert_eq!(found.package.size, 1234);
        assert_eq!(found.package.sha256.unwrap()[..3], [0xa1, 0x35, 0x0d]);
        assert_eq!(found.page, format!("{REPOSITORY}/releases/tag/v0.1.0-alpha.10"));
        assert!(newest("not json", &v("0.1.0"), REPOSITORY, Platform::Windows).is_err());
    }

    #[test]
    fn whats_new_covers_every_version_since_yours() {
        let changelog = include_str!("../../../../CHANGELOG.md");
        let notes = changelog_notes(changelog, &v("0.1.0-alpha.7"), &v("0.1.0-alpha.9"));
        let titles: Vec<&str> = notes.iter().map(|note| note.title.as_str()).collect();
        // 0.1.0-alpha.9's, then 0.1.0-alpha.8's (never published on its own).
        assert_eq!(titles[0], "Change a clip's game");
        assert!(titles.contains(&"Radeon clips wouldn't open"));
        assert!(titles.contains(&"A 10-band EQ like SteelSeries Sonar's"));
        assert!(titles.contains(&"Virtual surround is hidden for now"));
        // Not yours already, nor what isn't released yet.
        assert!(!titles.contains(&"Virtual surround for headphones"));
        assert!(notes.iter().all(|note| ["New", "Fixed", "Changed"].contains(&note.kind.as_str())));
        let discord = notes.iter().find(|note| note.title == "Share to Discord").unwrap();
        assert_eq!(discord.kind, "New");
        assert!(discord.detail.starts_with("right-click a clip and pick Share to Discord…"));
    }

    #[test]
    fn a_releases_own_notes_work_too() {
        let body = "Also brings [more](https://example.com).\r\n\r\n### Fixed\r\n\r\n- **Windows 10**: adding an app failed (#1).\r\n  - a detail\r\n- A plain `fix`; see [the changelog](https://example.com).\r\n";
        assert_eq!(
            release_notes(body),
            [
                Note { kind: "Fixed".into(), title: "Windows 10".into(), detail: "adding an app failed (#1).".into() },
                Note { kind: "Fixed".into(), title: "A plain fix; see the changelog.".into(), detail: String::new() },
            ]
        );
    }
}
