//! One video pipeline and the outputs it feeds. `Packets` outputs with equal settings share a
//! unit; every WebRTC connection and every Mirror has one of its own (3.2, rule 1).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use farscreen_core::{EncodedPicture, H264Config, MediaPacket, MediaTime, VideoWriter};
use farscreen_rtc::rtc::MediaSender;
use farscreen_rtc::rtc::VideoFrame;
use farscreen_rtc::rtc::h264::H264Framing;
use farscreen_video::{Timestamp, VideoEvent};
use parking_lot::Mutex;
use tokio::sync::mpsc;

use crate::backend::RealBackend;
use crate::clock;
use crate::control::{Id, Post};

/// Names a unit for the life of the engine.
pub(crate) type UnitId = u64;

/// Where the pictures of one pipeline go.
pub(crate) enum TargetOut {
    Rtc(MediaSender),
    Packets(mpsc::Sender<MediaPacket>),
    Mirror(MirrorWriter),
}

/// The picture writer of a Mirror, kept by its pipeline across units.
pub(crate) type MirrorWriter = Arc<Mutex<Box<dyn VideoWriter>>>;

/// One pipeline's share of a unit.
pub(crate) struct Target {
    pub id: Id,
    pub out: TargetOut,
    /// This consumer is paused. Alone or with every other member paused, video freezes the
    /// picture and the repeats still go out; beside a live member it gets nothing.
    pub paused: AtomicBool,
    /// Drops pictures up to the next key frame: after a full queue, when joining late, and after
    /// pictures were held back for a pause.
    pub need_key: AtomicBool,
    /// Serializes the final Packets write with removal from a shared unit.
    attached: Mutex<bool>,
    pub delivered: AtomicU64,
    pub dropped: AtomicU64,
}

impl Target {
    pub(crate) fn new(id: Id, out: TargetOut) -> Arc<Self> {
        Arc::new(Self {
            id,
            out,
            paused: AtomicBool::new(false),
            need_key: AtomicBool::new(true),
            attached: Mutex::new(true),
            delivered: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        })
    }

    /// `frozen`: every member is paused, so what comes is the frozen picture for all.
    fn deliver(&self, picture: &EncodedPicture, time: Timestamp, frozen: bool) {
        if self.paused.load(Ordering::Relaxed) && !frozen {
            // Live pictures of the others; a decoder needs a key frame after the gap.
            self.need_key.store(true, Ordering::Relaxed);
            return;
        }
        if self.need_key.load(Ordering::Relaxed) {
            if !picture.key {
                return;
            }
            self.need_key.store(false, Ordering::Relaxed);
        }
        let taken = match &self.out {
            TargetOut::Rtc(media) => media.video(VideoFrame {
                data: picture.annex_b.to_vec(),
                framing: H264Framing::AnnexB,
                key: picture.key,
                captured: clock::instant(time),
            }),
            TargetOut::Packets(to) => {
                let attached = self.attached.lock();
                if !*attached {
                    return;
                }
                let sent = to.try_send(MediaPacket::Picture(picture.clone())).is_ok();
                if !sent {
                    self.need_key.store(true, Ordering::Relaxed);
                }
                sent
            }
            TargetOut::Mirror(writer) => {
                writer.lock().write(picture.clone());
                true
            }
        };
        let counter = if taken {
            &self.delivered
        } else {
            &self.dropped
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// Hands one picture to every target of a unit.
pub(crate) fn deliver_all(list: &[Arc<Target>], picture: &EncodedPicture, time: Timestamp) {
    let frozen = list.iter().all(|t| t.paused.load(Ordering::Relaxed));
    for target in list {
        target.deliver(picture, time, frozen);
    }
}

/// The targets of a unit, published for the video thread: the lock is held only to clone.
pub(crate) type Targets = Arc<Mutex<Arc<Vec<Arc<Target>>>>>;

fn remove_target(targets: &Targets, id: Id) {
    let mut list = targets.lock();
    if let Some(target) = list.iter().find(|t| t.id == id) {
        *target.attached.lock() = false;
    }
    let next = list.iter().filter(|t| t.id != id).cloned().collect();
    *list = Arc::new(next);
}

pub(crate) struct Unit {
    pub pipeline: farscreen_video::Pipeline,
    pub targets: Targets,
    pub members: Vec<Id>,
    /// Set for units that `Packets` outputs share.
    pub share: Option<crate::backend::ShareKey>,
    pub size: Option<(u32, u32)>,
    pub delivered: bool,
    pub paused: bool,
    /// What the desktop shares for it. None while it asks, and for every other source.
    #[cfg(target_os = "linux")]
    pub shared: Option<farscreen_video::portal::Share>,
}

impl Unit {
    pub(crate) fn add(&mut self, target: Arc<Target>) {
        self.members.push(target.id);
        let mut list = self.targets.lock();
        let mut next = (**list).clone();
        next.push(target);
        *list = Arc::new(next);
    }

    pub(crate) fn remove(&mut self, id: Id) {
        self.members.retain(|member| *member != id);
        remove_target(&self.targets, id);
    }

    pub(crate) fn target(&self, id: Id) -> Option<Arc<Target>> {
        self.targets.lock().iter().find(|t| t.id == id).cloned()
    }

    /// Freezes the picture when every consumer is paused, and only then.
    pub(crate) fn follow_pauses(&mut self) {
        let list = self.targets.lock().clone();
        let all = !list.is_empty() && list.iter().all(|t| t.paused.load(Ordering::Relaxed));
        if all != self.paused {
            self.paused = all;
            self.pipeline.set_paused(all);
            // Members that were held back beside a live one get pictures again.
            if list.iter().any(|t| t.need_key.load(Ordering::Relaxed)) {
                self.pipeline.request_key_frame();
            }
        }
    }
}

/// The callback of a video pipeline. Runs on video's threads: hands pictures on and tells the
/// control thread what happened.
pub(crate) fn sink(
    unit: UnitId,
    targets: Targets,
    post: Post<RealBackend>,
) -> impl FnMut(VideoEvent) + Send + 'static {
    let mut config: Option<Arc<H264Config>> = None;
    let mut first = true;
    move |event| match event {
        VideoEvent::Started { width, height, .. } => {
            post.job(move |backend| backend.unit_started(unit, width, height));
        }
        VideoEvent::Frame(access) => {
            if let Some(stream) = &access.config {
                config = Some(Arc::new(H264Config {
                    sps: stream.sps.clone(),
                    pps: stream.pps.clone(),
                    width: access.width,
                    height: access.height,
                }));
            }
            // Before the first key frame there is nothing a decoder could start with.
            let Some(config) = config.clone() else { return };
            let picture = EncodedPicture {
                annex_b: access.annex_b().clone(),
                config,
                key: access.key,
                captured: MediaTime(access.time.0),
                encoded: MediaTime(access.encoded.0),
            };
            let list = targets.lock().clone();
            deliver_all(&list, &picture, access.time);
            if first && picture.key {
                first = false;
                post.job(move |backend| backend.unit_delivered(unit));
            }
        }
        VideoEvent::SourceClosed => {
            post.job(move |backend| backend.unit_ended(unit, None));
        }
        #[cfg(target_os = "linux")]
        VideoEvent::SourceShared(choice, share) => {
            post.job(move |backend| backend.unit_shares(unit, choice, share));
        }
        VideoEvent::Failed(error) => {
            let error = crate::convert::video_error(error);
            post.job(move |backend| backend.unit_ended(unit, Some(error)));
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;

    fn picture(key: bool) -> EncodedPicture {
        EncodedPicture {
            annex_b: Bytes::from_static(&[0, 0, 0, 1, 0x41]),
            config: Arc::new(H264Config {
                sps: Bytes::from_static(&[0x67]),
                pps: Bytes::from_static(&[0x68]),
                width: 2,
                height: 2,
            }),
            key,
            captured: MediaTime(0),
            encoded: MediaTime(0),
        }
    }

    fn target(id: Id) -> (Arc<Target>, mpsc::Receiver<MediaPacket>) {
        let (to, from) = mpsc::channel(64);
        (Target::new(id, TargetOut::Packets(to)), from)
    }

    /// Key or not for each picture that arrived.
    fn arrived(from: &mut mpsc::Receiver<MediaPacket>) -> Vec<bool> {
        let mut keys = Vec::new();
        while let Ok(MediaPacket::Picture(picture)) = from.try_recv() {
            keys.push(picture.key);
        }
        keys
    }

    fn send(list: &[Arc<Target>], key: bool) {
        deliver_all(list, &picture(key), Timestamp::now());
    }

    #[test]
    fn a_stale_snapshot_of_targets_cannot_write_after_detach() {
        let (target, mut received) = target(1);
        let targets = Arc::new(Mutex::new(Arc::new(vec![target])));
        let stale = targets.lock().clone();
        remove_target(&targets, 1);
        send(&stale, true);
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn a_new_packets_consumer_never_starts_with_a_delta_picture() {
        let (target, mut received) = target(1);
        let list = [target];
        send(&list, false);
        send(&list, true);
        send(&list, false);
        assert_eq!(arrived(&mut received), [true, false]);
    }

    /// A consumer alone in its unit: pausing freezes the picture and the stream goes on with the
    /// repeats, as video's `set_paused` says and as the TypeScript's frozen snapshot did.
    #[test]
    fn a_paused_consumer_alone_gets_the_frozen_picture() {
        let (a, mut from_a) = target(1);
        let list = [a.clone()];
        send(&list, true);
        a.paused.store(true, Ordering::Relaxed);
        send(&list, false);
        send(&list, false);
        a.paused.store(false, Ordering::Relaxed);
        send(&list, false);
        assert_eq!(arrived(&mut from_a), [true, false, false, false]);
    }

    /// Beside a live consumer a paused one gets nothing, and when its pictures flow again,
    /// whether by resuming or because the unit froze for everybody, they begin with a key frame.
    #[test]
    fn a_paused_consumer_beside_a_live_one_comes_back_at_a_key_frame() {
        let (a, mut from_a) = target(1);
        let (b, mut from_b) = target(2);
        let list = [a.clone(), b.clone()];
        send(&list, true);
        a.paused.store(true, Ordering::Relaxed);
        send(&list, false);
        a.paused.store(false, Ordering::Relaxed);
        send(&list, false);
        send(&list, true);
        assert_eq!(arrived(&mut from_a), [true, true]);
        assert_eq!(arrived(&mut from_b), [true, false, false, true]);

        a.paused.store(true, Ordering::Relaxed);
        send(&list, false);
        // Now both are paused: video freezes and repeats for both.
        b.paused.store(true, Ordering::Relaxed);
        send(&list, false);
        send(&list, true);
        send(&list, false);
        assert_eq!(arrived(&mut from_a), [true, false]);
        assert_eq!(arrived(&mut from_b), [false, false, true, false]);
    }
}
