//! Which releases a copy may take (`ARCHITECTURE.md` 7.1, "Channels").
//!
//! | Copy | Takes |
//! |---|---|
//! | `rust` (opt-in) | rust, alpha, beta, stable |
//! | alpha | alpha, beta, stable |
//! | beta | beta, stable |
//! | stable | stable |
//! | any other name | that name and stable |
//!
//! Always only a version higher than its own. The last row is not in the table of 7.1: a copy
//! with an unknown channel should still reach the next stable version.

use semver::Version;

/// The first word of the pre-release part (`alpha`, `beta`, `rust`), or `None` for a stable
/// version.
pub fn channel(version: &Version) -> Option<&str> {
    let pre = version.pre.as_str();
    (!pre.is_empty()).then(|| pre.split('.').next().unwrap_or(pre))
}

/// Whether a copy of version `own` may install `candidate`: a channel it follows, and higher.
/// Build metadata does not count.
pub fn takes(own: &Version, candidate: &Version) -> bool {
    candidate.cmp_precedence(own).is_gt() && follows(channel(own), channel(candidate))
}

/// The channel rule alone: whether a copy on channel `own` takes releases of `candidate`.
pub fn follows(own: Option<&str>, candidate: Option<&str>) -> bool {
    let Some(candidate) = candidate else {
        return true; // every copy takes stable versions
    };
    match own {
        None => false,
        Some("rust") => matches!(candidate, "rust" | "alpha" | "beta"),
        Some("alpha") => matches!(candidate, "alpha" | "beta"),
        // Never back from beta to alpha.
        Some("beta") => candidate == "beta",
        Some(own) => own == candidate,
    }
}

/// The version of a tag such as `v0.2.0-alpha.1`. A leading `v` is optional.
pub fn version_of_tag(tag: &str) -> Option<Version> {
    Version::parse(tag.strip_prefix('v').unwrap_or(tag)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        Version::parse(text).expect("a valid version")
    }

    #[test]
    fn versions_compare_by_semver_so_opt_in_copies_move_on() {
        assert!(v("0.1.0-alpha.2") < v("0.1.0-rust.1"));
        assert!(v("0.1.0-rust.1") < v("0.2.0-alpha.1"));
        assert!(v("0.1.0-alpha.10") > v("0.1.0-alpha.9"));
        assert!(takes(&v("0.1.0-rust.7"), &v("0.2.0-alpha.1")));
        // Why 7.1 says not to plan a 0.1.0-beta.1: it is lower than any rust.N.
        assert!(!takes(&v("0.1.0-rust.1"), &v("0.1.0-beta.1")));
    }

    #[test]
    fn channels_of_versions() {
        assert_eq!(channel(&v("0.1.0-alpha.2")), Some("alpha"));
        assert_eq!(channel(&v("0.1.0-rust.1")), Some("rust"));
        assert_eq!(channel(&v("1.0.0")), None);
        assert_eq!(channel(&v("1.0.0+build.5")), None);
    }

    #[test]
    fn the_table_of_channels() {
        let all = [None, Some("rust"), Some("alpha"), Some("beta"), Some("rc")];
        let expect = |own: Option<&str>| -> Vec<Option<&str>> {
            match own {
                Some("rust") => vec![None, Some("rust"), Some("alpha"), Some("beta")],
                Some("alpha") => vec![None, Some("alpha"), Some("beta")],
                Some("beta") => vec![None, Some("beta")],
                Some("rc") => vec![None, Some("rc")],
                _ => vec![None],
            }
        };
        for own in all {
            let taken: Vec<_> = all.into_iter().filter(|c| follows(own, *c)).collect();
            assert_eq!(taken, expect(own), "a copy on {own:?}");
        }
    }

    #[test]
    fn never_the_same_or_a_lower_version() {
        assert!(!takes(&v("0.2.0"), &v("0.2.0")));
        assert!(!takes(&v("0.2.0"), &v("0.1.9")));
        assert!(!takes(&v("0.2.0-alpha.3"), &v("0.2.0-alpha.2")));
        assert!(!takes(&v("0.2.0"), &v("0.2.0+rebuilt")));
        assert!(takes(&v("0.2.0-beta.1"), &v("0.2.0")));
    }

    #[test]
    fn tags_with_and_without_v() {
        assert_eq!(version_of_tag("v0.2.0-alpha.1"), Some(v("0.2.0-alpha.1")));
        assert_eq!(version_of_tag("0.2.0"), Some(v("0.2.0")));
        assert_eq!(version_of_tag("release-7"), None);
        assert_eq!(version_of_tag("v1.2"), None);
    }
}
