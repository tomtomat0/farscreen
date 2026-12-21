// Defects found by the review of WP7; each test failed before its fix.
use super::*;
use futures_util::future::join_all;

// stop() clears the media first, so a full request table must not swallow the STOP.
#[tokio::test(flavor = "local")]
async fn stop_sends_on_full_request_table() {
    let mut limits = timings();
    limits.request = WAIT;
    limits.sync = WAIT;
    let (peer, files, opened) = setup(
        Options {
            hold_pause: true,
            ..Options::default()
        },
        limits,
    )
    .await;
    opened
        .handle
        .load(request(files.url("movie.mp4"), false))
        .await
        .unwrap();
    let controls = tokio::task::spawn_local(join_all((0..128).map(|_| opened.handle.pause())));
    until(|| count(&peer, MEDIA, "PAUSE") == 128).await;
    opened.handle.stop().await.unwrap();
    assert_eq!(count(&peer, MEDIA, "STOP"), 1);
    assert!(peer.state().media.is_null());
    controls.abort();
}

// TypeScript close() cancels the waiting load with this sentence.
#[tokio::test(flavor = "local")]
async fn explicit_close_cancels_pending_load_with_plain_error() {
    let (peer, files, mut opened) = setup(
        Options {
            hold_load: true,
            ..Options::default()
        },
        timings(),
    )
    .await;
    let load = tokio::task::spawn_local(opened.handle.load(request(files.url("movie.mp4"), false)));
    until(|| peer.state().deferred == 1).await;
    opened.handle.close().await;
    let err = load.await.unwrap().unwrap_err();
    assert_eq!(err.code, ErrorCode::Cancelled);
    assert_eq!(err.message, "The connection was closed.");
    closed(&mut opened, false, "closed").await;
}
