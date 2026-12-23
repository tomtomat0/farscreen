//! The walk against a release server on 127.0.0.1: what is found and what is refused.

mod support;

use farscreen_core::testing::TempFolder;
use farscreen_net::Client;
use farscreen_update::manifest::{MANIFEST, ManifestError};
use farscreen_update::{FeedOptions, GitHub, UpdateError};
use support::{
    INSTALLER, PATH, Route, Server, feed_of, github, latest_yml, plain_http, v, within_10s,
};

#[tokio::test(flavor = "local")]
async fn a_release_without_a_manifest_is_passed_over() {
    let server = Server::start().await;
    server.feed("rust-optin");
    server.publish("v0.1.0-rust.3", INSTALLER);
    let folder = TempFolder::new();
    let found = github(&server, folder.path())
        .find(&v("0.1.0-rust.2"))
        .await;
    let found = found.expect("the walk works").expect("an update");
    assert_eq!(found.version, v("0.1.0-rust.3"));
    let asked = server.requests();
    let missing = format!("{PATH}/download/v0.2.0-alpha.1/{MANIFEST}");
    assert_eq!(asked[1], missing, "the newest was tried first: {asked:?}");
    #[cfg(windows)]
    assert_eq!(
        (found.url, found.size),
        (
            server.url(&format!("{PATH}/download/v0.1.0-rust.3/{}", found.file)),
            INSTALLER.len() as u64
        )
    );
    #[cfg(target_os = "linux")]
    assert_eq!(
        found.page,
        format!("{}/tag/v0.1.0-rust.3", server.releases())
    );

    // Nothing published at all: no update, and no error.
    let empty = Server::start().await;
    empty.feed("rust-optin");
    let found = github(&empty, folder.path()).find(&v("0.1.0-rust.2")).await;
    assert_eq!(found.expect("the walk works"), None);
}

#[tokio::test(flavor = "local")]
async fn other_failures_end_the_walk() {
    let server = Server::start().await;
    server.feed("stable");
    server.publish("v0.2.0", INSTALLER);
    let latest = format!("{PATH}/download/v0.2.1/{MANIFEST}");
    server.route(&latest, Route::Status(500));
    let folder = TempFolder::new();
    let found = github(&server, folder.path()).find(&v("0.1.0")).await;
    assert!(
        matches!(found, Err(UpdateError::Status { status: 500, .. })),
        "{found:?}"
    );

    let no_feed = Server::start().await;
    let found = github(&no_feed, folder.path()).find(&v("0.1.0")).await;
    assert!(
        matches!(found, Err(UpdateError::Status { status: 404, .. })),
        "{found:?}"
    );

    // Nobody listens on this port any more.
    let port = no_feed.port;
    drop(no_feed);
    let options = plain_http(format!("http://127.0.0.1:{port}{PATH}"));
    let gone = GitHub::new(Client::default(), options, folder.path().into());
    let found = gone.find(&v("0.1.0")).await;
    assert!(matches!(found, Err(UpdateError::Http { .. })), "{found:?}");
}

#[tokio::test(flavor = "local")]
async fn a_lower_version_or_a_manifest_of_another_version_is_refused() {
    let server = Server::start().await;
    server.feed("stable");
    for tag in ["v0.2.1", "v0.2.0", "v0.3.0-alpha.1"] {
        server.publish(tag, INSTALLER);
    }
    let folder = TempFolder::new();
    let gh = github(&server, folder.path());
    assert_eq!(gh.find(&v("0.2.1")).await.expect("works"), None);
    assert_eq!(gh.find(&v("9.0.0")).await.expect("works"), None);

    // The release v0.2.1 whose manifest offers an older build.
    let yml = latest_yml(
        "0.1.0",
        "Farscreen-Setup-0.1.0.exe",
        INSTALLER,
        INSTALLER.len() as u64,
    );
    server.route(
        &format!("{PATH}/download/v0.2.1/{MANIFEST}"),
        Route::File(yml.into()),
    );
    let found = gh.find(&v("0.2.0")).await;
    assert!(
        matches!(found, Err(UpdateError::WrongVersion { .. })),
        "{found:?}"
    );
    assert!(
        !server
            .requests()
            .iter()
            .any(|r| r.ends_with(".exe") || r.ends_with(".deb"))
    );
}

#[tokio::test(flavor = "local")]
async fn another_host_is_never_asked() {
    let server = Server::start().await;
    let other = Server::start().await;
    other.publish("v9.0.0", INSTALLER);
    // A feed entry whose link points to another host.
    let foreign = format!("http://127.0.0.1:{}{PATH}/tag/v9.0.0", other.port);
    let feed = format!(
        "<feed><entry><link rel=\"alternate\" href=\"{foreign}\"/></entry>\
         <entry><link rel=\"alternate\" href=\"{}/tag/v1.0.1\"/></entry></feed>",
        server.releases()
    );
    server.feed_text(&feed);
    // The manifest of v1.0.1 names an installer on the other host.
    let url = other.url(&format!("{PATH}/download/v9.0.0/Farscreen-Setup-9.0.0.exe"));
    let yml = latest_yml("1.0.1", &url, INSTALLER, INSTALLER.len() as u64);
    server.route(
        &format!("{PATH}/download/v1.0.1/{MANIFEST}"),
        Route::File(yml.into()),
    );
    let folder = TempFolder::new();
    let found = github(&server, folder.path()).find(&v("1.0.0")).await;
    #[cfg(windows)]
    let refused = matches!(found, Err(UpdateError::Manifest(ManifestError::BadName(_))));
    #[cfg(target_os = "linux")]
    let refused = matches!(
        found,
        Err(UpdateError::Manifest(ManifestError::NoInstaller))
    );
    assert!(refused, "{found:?}");
    assert!(other.requests().is_empty(), "{:?}", other.requests());
}

#[tokio::test(flavor = "local")]
async fn the_release_build_refuses_plain_http() {
    let server = Server::start().await;
    server.feed("stable");
    let options = FeedOptions {
        releases: server.releases(),
        ..FeedOptions::default()
    };
    let folder = TempFolder::new();
    let gh = GitHub::new(Client::default(), options, folder.path().into());
    let found = gh.find(&v("0.1.0")).await;
    assert!(matches!(found, Err(UpdateError::Http { .. })), "{found:?}");
    assert!(server.requests().is_empty());
    assert!(FeedOptions::default().https_only);
    assert_eq!(
        FeedOptions::default().releases,
        "https://github.com/tomtomat0/farscreen/releases"
    );
}

#[tokio::test(flavor = "local")]
async fn the_walk_tries_only_a_few_releases() {
    let server = Server::start().await;
    // A huge feed of higher versions, none of them with a manifest.
    let tags: Vec<String> = (0..60).rev().map(|n| format!("v1.0.{}", n + 1)).collect();
    let tags: Vec<&str> = tags.iter().map(String::as_str).collect();
    feed_of(&server, &tags);
    let folder = TempFolder::new();
    let found = within_10s(github(&server, folder.path()).find(&v("1.0.0"))).await;
    assert_eq!(found.expect("the walk works"), None);
    let asked = server.requests();
    assert!(asked.len() <= 1 + 10, "{} requests", asked.len());
    assert_eq!(asked[1], format!("{PATH}/download/v1.0.60/{MANIFEST}"));
}
