//! The walk and the download against a release server on 127.0.0.1: what is refused, and what
//! reaches the pending folder.

mod support;

use farscreen_core::testing::TempFolder;
use farscreen_net::Client;
use farscreen_update::manifest::ManifestError;
use farscreen_update::{FeedOptions, GitHub, Release, UpdateError};
use semver::Version;
use std::cell::RefCell;
use std::fs;
use std::path::Path;
use support::{PATH, Route, Server, latest_yml};

fn github(server: &Server, pending: &Path) -> GitHub {
    let options = FeedOptions {
        releases: server.releases(),
        https_only: false,
        ..FeedOptions::default()
    };
    GitHub::new(Client::new("Farscreen-test"), options, pending.to_owned())
}

fn v(text: &str) -> Version {
    Version::parse(text).expect("a version")
}

fn files_in(folder: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    let names = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned());
    let mut names: Vec<_> = names.collect();
    names.sort();
    names
}

/// A feed of the given tags on this server, newest first.
fn feed_of(server: &Server, tags: &[&str]) {
    let entries: String = tags
        .iter()
        .map(|tag| {
            format!(
                "<entry><link rel=\"alternate\" href=\"{}/tag/{tag}\"/></entry>",
                server.releases()
            )
        })
        .collect();
    server.feed_text(&format!("<feed>{entries}</feed>"));
}

const INSTALLER: &[u8] = b"MZ pretend this is an NSIS installer of Farscreen";

#[tokio::test(flavor = "local")]
async fn a_release_without_latest_yml_is_passed_over() {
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
    let missing = format!("{PATH}/download/v0.2.0-alpha.1/latest.yml");
    assert_eq!(asked[1], missing, "the newest was tried first: {asked:?}");
    assert_eq!(
        found.url,
        server.url(&format!("{PATH}/download/v0.1.0-rust.3/{}", found.file))
    );
    assert_eq!(found.size, INSTALLER.len() as u64);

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
    let latest = format!("{PATH}/download/v0.2.1/latest.yml");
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
    let options = FeedOptions {
        releases: format!("http://127.0.0.1:{port}{PATH}"),
        https_only: false,
        ..FeedOptions::default()
    };
    let gone = GitHub::new(Client::default(), options, folder.path().into());
    let found = gone.find(&v("0.1.0")).await;
    assert!(matches!(found, Err(UpdateError::Http { .. })), "{found:?}");
}

#[tokio::test(flavor = "local")]
async fn a_lower_version_or_a_latest_yml_of_another_version_is_refused() {
    let server = Server::start().await;
    server.feed("stable");
    for tag in ["v0.2.1", "v0.2.0", "v0.3.0-alpha.1"] {
        server.publish(tag, INSTALLER);
    }
    let folder = TempFolder::new();
    let gh = github(&server, folder.path());
    assert_eq!(gh.find(&v("0.2.1")).await.expect("works"), None);
    assert_eq!(gh.find(&v("9.0.0")).await.expect("works"), None);

    // The release v0.2.1 whose latest.yml offers an older build.
    let yml = latest_yml(
        "0.1.0",
        "Farscreen-Setup-0.1.0.exe",
        INSTALLER,
        INSTALLER.len() as u64,
    );
    server.route(
        &format!("{PATH}/download/v0.2.1/latest.yml"),
        Route::File(yml.into()),
    );
    let found = gh.find(&v("0.2.0")).await;
    assert!(
        matches!(found, Err(UpdateError::WrongVersion { .. })),
        "{found:?}"
    );
    assert!(!server.requests().iter().any(|r| r.ends_with(".exe")));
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
    // latest.yml of v1.0.1 names an installer on the other host.
    let url = other.url(&format!("{PATH}/download/v9.0.0/Farscreen-Setup-9.0.0.exe"));
    let yml = latest_yml("1.0.1", &url, INSTALLER, INSTALLER.len() as u64);
    server.route(
        &format!("{PATH}/download/v1.0.1/latest.yml"),
        Route::File(yml.into()),
    );
    let folder = TempFolder::new();
    let found = github(&server, folder.path()).find(&v("1.0.0")).await;
    assert!(
        matches!(found, Err(UpdateError::Manifest(ManifestError::BadName(_)))),
        "{found:?}"
    );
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

async fn found(server: &Server, pending: &Path, own: &str) -> Release {
    let found = github(server, pending).find(&v(own)).await;
    found.expect("the walk works").expect("an update")
}

#[tokio::test(flavor = "local")]
async fn a_wrong_hash_is_refused_and_nothing_stays_behind() {
    let server = Server::start().await;
    feed_of(&server, &["v1.0.1"]);
    let file = server.publish("v1.0.1", INSTALLER);
    // Same size, other bytes.
    let mut changed = INSTALLER.to_vec();
    changed[0] ^= 1;
    let path = format!("{PATH}/download/v1.0.1/{file}");
    server.route(&path, Route::File(changed.into()));
    let folder = TempFolder::new();
    let pending = folder.path().join("pending");
    let release = found(&server, &pending, "1.0.0").await;
    let done = github(&server, &pending)
        .download(&release, &|_, _| {})
        .await;
    assert!(matches!(done, Err(UpdateError::Hash)), "{done:?}");
    assert!(files_in(&pending).is_empty(), "{:?}", files_in(&pending));
}

#[tokio::test(flavor = "local")]
async fn a_wrong_size_is_refused_before_the_body() {
    let server = Server::start().await;
    feed_of(&server, &["v1.0.1"]);
    let file = server.publish("v1.0.1", INSTALLER);
    let size = INSTALLER.len() as u64 + 1;
    let yml = latest_yml("1.0.1", &file, INSTALLER, size);
    server.route(
        &format!("{PATH}/download/v1.0.1/latest.yml"),
        Route::File(yml.into()),
    );
    let folder = TempFolder::new();
    let pending = folder.path().join("pending");
    let release = found(&server, &pending, "1.0.0").await;
    assert_eq!(release.size, size);
    let done = github(&server, &pending)
        .download(&release, &|_, _| {})
        .await;
    assert!(matches!(done, Err(UpdateError::Size { .. })), "{done:?}");
    assert!(files_in(&pending).is_empty(), "{:?}", files_in(&pending));
}

#[tokio::test(flavor = "local")]
async fn downloads_through_a_redirect_into_the_pending_folder_once() {
    let server = Server::start().await;
    feed_of(&server, &["v1.0.1"]);
    let file = server.publish("v1.0.1", INSTALLER);
    // GitHub answers release downloads with a redirect to another host.
    let path = format!("{PATH}/download/v1.0.1/{file}");
    let cdn = format!("/cdn/{file}");
    server.route(&cdn, Route::File(INSTALLER.into()));
    server.route(&path, Route::Redirect(server.url(&cdn)));
    let folder = TempFolder::new();
    let pending = folder.path().join("pending");
    fs::create_dir_all(&pending).expect("writable");
    fs::write(pending.join("Farscreen-Setup-0.9.0.exe"), b"old").expect("writable");
    fs::write(pending.join("update-info.json"), b"{}").expect("writable");

    let release = found(&server, &pending, "1.0.0").await;
    let seen = RefCell::new(Vec::new());
    let progress = |got, total| seen.borrow_mut().push((got, total));
    let gh = github(&server, &pending);
    let done = gh.download(&release, &progress).await.expect("downloaded");
    let size = INSTALLER.len() as u64;
    assert_eq!(done.path, pending.join(&file));
    assert_eq!(done.size, size);
    assert_eq!(fs::read(&done.path).expect("there"), INSTALLER);
    assert_eq!(
        files_in(&pending),
        std::slice::from_ref(&file),
        "older files are gone"
    );
    assert_eq!(seen.borrow().last(), Some(&(size, size)));

    let before = server.requests().len();
    let again = gh.download(&release, &|_, _| {}).await.expect("kept");
    assert_eq!(again, done);
    assert_eq!(
        server.requests().len(),
        before,
        "a checked file is not fetched again"
    );

    // A file changed in the meantime is fetched again.
    fs::write(&done.path, b"tampered").expect("writable");
    gh.download(&release, &|_, _| {})
        .await
        .expect("downloaded again");
    assert_eq!(fs::read(&done.path).expect("there"), INSTALLER);
}

#[test]
fn the_pending_folder_is_the_one_of_electron_updater() {
    if let Some(dir) = GitHub::default_pending_dir() {
        assert!(dir.ends_with("farscreen-updater/pending"), "{dir:?}");
    }
}

/// Real time: these wait on sockets. A regression fails here instead of hanging for hours.
async fn within_10s<T>(work: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(10), work)
        .await
        .expect("gave up in time")
}

fn impatient(server: &Server, pending: &Path) -> GitHub {
    let options = FeedOptions {
        releases: server.releases(),
        https_only: false,
        download_limit: std::time::Duration::from_secs(60),
        stall_limit: std::time::Duration::from_millis(300),
    };
    GitHub::new(Client::new("Farscreen-test"), options, pending.to_owned())
}

#[tokio::test(flavor = "local")]
async fn an_installer_host_that_never_answers_counts_as_stalled() {
    let server = Server::start().await;
    feed_of(&server, &["v1.0.1"]);
    let file = server.publish("v1.0.1", INSTALLER);
    // GitHub's redirect leads to a host that takes the request and says nothing.
    let cdn = format!("/cdn/{file}");
    server.route(&cdn, support::Route::Hang);
    let path = format!("{PATH}/download/v1.0.1/{file}");
    server.route(&path, support::Route::Redirect(server.url(&cdn)));
    let folder = TempFolder::new();
    let pending = folder.path().join("pending");
    let release = found(&server, &pending, "1.0.0").await;
    let started = std::time::Instant::now();
    let done = within_10s(impatient(&server, &pending).download(&release, &|_, _| {})).await;
    assert!(matches!(done, Err(UpdateError::Stalled)), "{done:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
    assert!(files_in(&pending).is_empty(), "{:?}", files_in(&pending));
}

#[tokio::test(flavor = "local")]
async fn a_wrong_size_is_refused_without_waiting_for_the_body() {
    let server = Server::start().await;
    feed_of(&server, &["v1.0.1"]);
    let file = server.publish("v1.0.1", INSTALLER);
    // The head says one byte less than latest.yml, and no body ever comes.
    let length = INSTALLER.len() as u64 - 1;
    let path = format!("{PATH}/download/v1.0.1/{file}");
    server.route(&path, support::Route::HeadOnly(length));
    let folder = TempFolder::new();
    let pending = folder.path().join("pending");
    let release = found(&server, &pending, "1.0.0").await;
    let done = within_10s(github(&server, &pending).download(&release, &|_, _| {})).await;
    assert!(matches!(done, Err(UpdateError::Size { .. })), "{done:?}");
}

#[tokio::test(flavor = "local")]
async fn the_walk_tries_only_a_few_releases() {
    let server = Server::start().await;
    // A huge feed of higher versions, none of them with a latest.yml.
    let tags: Vec<String> = (0..60).rev().map(|n| format!("v1.0.{}", n + 1)).collect();
    let tags: Vec<&str> = tags.iter().map(String::as_str).collect();
    feed_of(&server, &tags);
    let folder = TempFolder::new();
    let found = within_10s(github(&server, folder.path()).find(&v("1.0.0"))).await;
    assert_eq!(found.expect("the walk works"), None);
    let asked = server.requests();
    assert!(asked.len() <= 1 + 10, "{} requests", asked.len());
    assert_eq!(asked[1], format!("{PATH}/download/v1.0.60/latest.yml"));
}

#[tokio::test(flavor = "local")]
async fn an_absurd_installer_size_is_refused_before_any_download() {
    let server = Server::start().await;
    feed_of(&server, &["v1.0.1"]);
    let file = server.publish("v1.0.1", INSTALLER);
    // As large as the head of the answer may claim; we would write it all before the hash.
    let size = 2_000_000_000_000;
    let yml = latest_yml("1.0.1", &file, INSTALLER, size);
    server.route(
        &format!("{PATH}/download/v1.0.1/latest.yml"),
        Route::File(yml.into()),
    );
    let folder = TempFolder::new();
    let found = github(&server, folder.path()).find(&v("1.0.0")).await;
    assert!(
        matches!(
            found,
            Err(UpdateError::Manifest(ManifestError::TooLarge(_)))
        ),
        "{found:?}"
    );
    assert!(!server.requests().iter().any(|r| r.ends_with(".exe")));
}
