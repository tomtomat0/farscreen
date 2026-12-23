//! The download against a release server on 127.0.0.1: what is refused, and what reaches the
//! pending folder.

#![cfg(windows)]

mod support;

use farscreen_core::testing::TempFolder;
use farscreen_net::Client;
use farscreen_update::manifest::ManifestError;
use farscreen_update::{FeedOptions, GitHub, UpdateError};
use std::cell::RefCell;
use std::fs;
use std::path::Path;
use support::{
    INSTALLER, PATH, Route, Server, feed_of, files_in, found, github, latest_yml, v, within_10s,
};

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
