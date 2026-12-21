//! A feed fixture for every row of the channel table in `ARCHITECTURE.md` 7.1, each walked over
//! HTTP on 127.0.0.1. Each fixture is made so that the channel rule decides, not the version
//! alone: the copy always sees a higher version it must not take.

mod support;

use farscreen_net::Client;
use farscreen_update::{FeedOptions, GitHub, feed};
use semver::Version;
use support::{GITHUB, Server};

fn github(server: &Server, pending: &std::path::Path) -> GitHub {
    let options = FeedOptions {
        releases: server.releases(),
        https_only: false,
        ..FeedOptions::default()
    };
    GitHub::new(Client::new("Farscreen-test"), options, pending.to_owned())
}

/// Every tag of the fixture published with its `latest.yml`; returns what `own` takes.
async fn walk(fixture: &str, own: &str) -> Option<String> {
    let server = Server::start().await;
    server.feed(fixture);
    let text = std::fs::read_to_string(format!(
        "{}/tests/data/{fixture}.atom",
        env!("CARGO_MANIFEST_DIR")
    ))
    .expect("the fixture exists");
    for tag in feed::tags(&text, GITHUB) {
        server.publish(&tag, tag.as_bytes());
    }
    let pending = std::env::temp_dir();
    let own = Version::parse(own).expect("a version");
    let found = github(&server, &pending).find(&own).await;
    found
        .expect("the walk works")
        .map(|r| r.version.to_string())
}

#[tokio::test(flavor = "local")]
async fn opt_in_rust_copies_take_rust_alpha_beta_and_stable() {
    assert_eq!(
        walk("rust-optin", "0.1.0-rust.2").await.as_deref(),
        Some("0.2.0-alpha.1")
    );
    assert_eq!(
        walk("alpha2-electron", "0.1.0-rust.1").await.as_deref(),
        Some("0.1.0-rust.3")
    );
    // The highest of all here is a rust build (semver puts rc below rust).
    assert_eq!(
        walk("alpha", "0.2.0-rust.1").await.as_deref(),
        Some("0.3.0-rust.1")
    );
    assert_eq!(walk("alpha", "0.3.0-rust.1").await.as_deref(), None);
}

#[tokio::test(flavor = "local")]
async fn alpha_copies_take_alpha_beta_and_stable_and_skip_rust() {
    assert_eq!(
        walk("alpha", "0.2.0-alpha.1").await.as_deref(),
        Some("0.2.0-beta.1")
    );
    // Higher rust builds stand first in this feed.
    assert_eq!(
        walk("alpha2-electron", "0.1.0-alpha.2").await.as_deref(),
        Some("0.1.0-alpha.3")
    );
    assert_eq!(walk("only-rust", "0.1.0-alpha.2").await.as_deref(), None);
}

#[tokio::test(flavor = "local")]
async fn beta_copies_never_go_back_to_alpha() {
    assert_eq!(
        walk("beta", "0.2.0-beta.1").await.as_deref(),
        Some("0.2.0-beta.2")
    );
    assert_eq!(walk("beta", "0.2.0-beta.2").await.as_deref(), None);
}

#[tokio::test(flavor = "local")]
async fn stable_copies_take_stable_only() {
    assert_eq!(walk("stable", "0.2.0").await.as_deref(), Some("0.2.1"));
    assert_eq!(walk("stable", "0.2.1").await.as_deref(), None);
    assert_eq!(walk("stable", "0.3.0").await.as_deref(), None);
}

#[tokio::test(flavor = "local")]
async fn the_newest_version_wins_whatever_the_order_of_the_feed() {
    assert_eq!(
        walk("unordered", "0.1.0-alpha.3").await.as_deref(),
        Some("0.2.0-alpha.1")
    );
    assert_eq!(walk("unordered", "0.1.4").await.as_deref(), Some("0.1.5"));
}

/// The first row of the table is electron-updater 6 in alpha.2, not our code. This is a port of
/// the loop in `GitHubProvider.getLatestVersion` (`node_modules/electron-updater`, read, not run)
/// for a pre-release copy: the first entry whose channel is none, alpha or beta (a beta copy also
/// skips alpha), whatever its version.
fn electron_updater_pick(xml: &str, own: &str) -> Option<String> {
    let own = Version::parse(own).ok()?;
    let own_channel = own.pre.as_str().split('.').next().map(str::to_owned);
    feed::tags(xml, GITHUB).into_iter().find(|tag| {
        let Some(version) = Version::parse(tag.trim_start_matches('v')).ok() else {
            return false;
        };
        let channel = version
            .pre
            .as_str()
            .split('.')
            .next()
            .filter(|c| !c.is_empty());
        let should_fetch = matches!(own_channel.as_deref(), Some("alpha" | "beta"));
        let custom = channel.is_some_and(|c| c != "alpha" && c != "beta");
        let mismatch = own_channel.as_deref() == Some("beta") && channel == Some("alpha");
        let same = channel.is_some() && channel == own_channel.as_deref();
        (should_fetch && !custom && !mismatch) || same
    })
}

#[test]
fn alpha_2_of_electron_skips_rust_builds_and_needs_an_entry_it_accepts() {
    let read = |name: &str| {
        let path = format!("{}/tests/data/{name}.atom", env!("CARGO_MANIFEST_DIR"));
        std::fs::read_to_string(path).expect("the fixture exists")
    };
    let pick = electron_updater_pick(&read("alpha2-electron"), "0.1.0-alpha.2");
    assert_eq!(pick.as_deref(), Some("v0.1.0-alpha.3"));
    // What release-rust.mjs must prevent: only rust builds left in the feed.
    assert_eq!(
        electron_updater_pick(&read("only-rust"), "0.1.0-alpha.2"),
        None
    );
    // The rust copy and alpha.2 read the same feed differently.
    let rust = electron_updater_pick(&read("rust-optin"), "0.1.0-alpha.2");
    assert_eq!(rust.as_deref(), Some("v0.2.0-alpha.1"));
}

#[tokio::test(flavor = "local")]
async fn a_rust_copy_skips_a_higher_rc() {
    let server = Server::start().await;
    let entries: String = ["v0.3.0-rc.1", "v0.2.0-alpha.1"]
        .iter()
        .map(|tag| {
            server.publish(tag, tag.as_bytes());
            format!(
                "<entry><link rel=\"alternate\" href=\"{}/tag/{tag}\"/></entry>",
                server.releases()
            )
        })
        .collect();
    server.feed_text(&format!("<feed>{entries}</feed>"));
    let own = Version::parse("0.1.0-rust.1").expect("a version");
    let found = github(&server, &std::env::temp_dir()).find(&own).await;
    let found = found
        .expect("the walk works")
        .map(|r| r.version.to_string());
    assert_eq!(found.as_deref(), Some("0.2.0-alpha.1"));
}

/// Every prefix of each fixture, as a cut-off answer would give it: no panic.
#[test]
fn cut_off_feeds_and_manifests_never_panic() {
    let folder = format!("{}/tests/data", env!("CARGO_MANIFEST_DIR"));
    for entry in std::fs::read_dir(folder)
        .expect("the fixtures exist")
        .flatten()
    {
        let text = std::fs::read_to_string(entry.path()).expect("readable");
        for end in (0..=text.len()).filter(|&i| text.is_char_boundary(i)) {
            let _ = feed::tags(&text[..end], GITHUB);
        }
    }
    let yml = support::latest_yml("1.0.1", "Farscreen Setup 1.0.1.exe", b"MZ", 2);
    for end in (0..=yml.len()).filter(|&i| yml.is_char_boundary(i)) {
        if let Ok(manifest) = farscreen_update::manifest::Manifest::parse(&yml[..end]) {
            let _ = manifest.installer();
        }
    }
}
