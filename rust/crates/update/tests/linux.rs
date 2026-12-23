//! The updater with the real backend against a release server on 127.0.0.1, on Linux: it tells of
//! a version and opens its page, and fetches nothing but the feed and the manifests.

#![cfg(target_os = "linux")]

mod support;

use farscreen_core::testing::{TempFolder, fake_deps};
use farscreen_model::{Command, CommandOrigin, UpdateStatus};
use farscreen_update::{CHECK_INTERVAL, FIRST_CHECK, OwnProgram, UpdateDeps, Updater};
use std::cell::RefCell;
use std::future::ready;
use std::rc::Rc;
use support::{INSTALLER, PATH, Route, Server, feed_of, files_in, github, latest_yml};

#[tokio::test(flavor = "local")]
async fn check_now_tells_of_the_newest_version_for_linux_and_install_opens_its_page() {
    let server = Server::start().await;
    feed_of(&server, &["v1.2.5", "v1.2.4"]);
    // The newest release has only an installer for Windows.
    let size = INSTALLER.len() as u64;
    let yml = latest_yml("1.2.5", "Farscreen-Setup-1.2.5.exe", INSTALLER, size);
    let windows = format!("{PATH}/download/v1.2.5/latest.yml");
    server.route(&windows, Route::File(yml.into()));
    server.publish("v1.2.4", INSTALLER);

    let folder = TempFolder::new();
    let pending = folder.path().join("pending");
    let (base, _store, _clock) = fake_deps(); // version 1.2.3, autoUpdate off
    let opened = Rc::new(RefCell::new(Vec::new()));
    let updater = Updater::new(UpdateDeps {
        base: base.clone(),
        install_dir: Some("/usr/bin".into()),
        github: github(&server, &pending),
        open_page: {
            let opened = opened.clone();
            Rc::new(move |page| {
                opened.borrow_mut().push(page);
                Box::pin(ready(Ok(())))
            })
        },
        program: Rc::new(OwnProgram),
        quit: Rc::new(|| {}),
        first_check: FIRST_CHECK,
        interval: CHECK_INTERVAL,
    });
    assert_eq!(updater.info().status, UpdateStatus::Idle);
    let check = Command::AppCheckForUpdates;
    let result = base.bus.execute(check, CommandOrigin::Panel).await;
    assert!(result.ok, "{result:?}");
    let info = updater.info();
    assert_eq!(info.status, UpdateStatus::Ready, "{info:?}");
    assert_eq!(info.version.as_deref(), Some("1.2.4"));

    let install = Command::AppInstallUpdate;
    let result = base.bus.execute(install, CommandOrigin::Panel).await;
    assert!(result.ok, "{result:?}");
    let page = format!("{}/tag/v1.2.4", server.releases());
    assert_eq!(*opened.borrow(), [page]);

    assert_eq!(
        server.requests(),
        [
            format!("{PATH}.atom"),
            format!("{PATH}/download/v1.2.5/latest-linux.yml"),
            format!("{PATH}/download/v1.2.4/latest-linux.yml"),
        ]
    );
    assert!(files_in(folder.path()).is_empty(), "nothing on disk");
}
