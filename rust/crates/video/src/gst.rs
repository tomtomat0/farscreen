//! Small GStreamer helpers.

use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use parking_lot::Mutex;

use crate::device::Device;
use crate::error::{Result, VideoError};

/// GStreamer, which stays loaded until the process ends once somebody needed it.
pub(crate) struct Runtime(());

impl Runtime {
    /// The first call in a process can take a second or more, as GStreamer looks for its plugins.
    pub fn enter() -> Result<Self> {
        static STARTED: OnceLock<std::result::Result<(), String>> = OnceLock::new();
        let started = STARTED.get_or_init(|| gst::init().map_err(|err| err.to_string()));
        match started {
            Ok(()) => Ok(Self(())),
            Err(detail) => Err(VideoError::NoEncoder(format!(
                "GStreamer does not start: {detail}"
            ))),
        }
    }
}

/// Windows shares its graphics device with the encoder. Here there is nothing to share.
#[derive(Clone)]
pub(crate) struct DeviceManager(());

pub(crate) fn device_manager(_: &Device) -> Result<DeviceManager> {
    Ok(DeviceManager(()))
}

/// An element by the name of its factory, with what to do about a missing one.
pub(crate) fn element(factory: &str) -> Result<gst::Element> {
    gst::ElementFactory::make(factory).build().map_err(|err| {
        tracing::debug!(%err, factory, "no such element");
        VideoError::NoEncoder(format!(
            "GStreamer has no working \"{factory}\"; its {} have to be installed",
            package_of(factory)
        ))
    })
}

/// In words that fit every distribution.
fn package_of(factory: &str) -> &'static str {
    match factory {
        "x264enc" => "\"ugly\" plugins",
        "openh264enc" => "\"bad\" plugins or its plugin for OpenH264",
        "nvh264enc" | "vah264enc" | "vah264lpenc" => "\"bad\" plugins",
        "vaapih264enc" => "VA-API plugins",
        _ => "\"base\" plugins",
    }
}

/// Sets a property if the element has it and knows the value. Properties come and go between
/// versions of GStreamer, and none of those set this way is essential. Numbers are brought into
/// the range of the property, enums are given by nickname.
pub(crate) fn set(element: &gst::Element, name: &str, value: &str) -> bool {
    let Some(property) = element.find_property(name) else {
        return false;
    };
    let kind = property.value_type();
    let limited = value
        .parse::<i64>()
        .ok()
        .map(|number| within(&property, number).to_string());
    let value = limited.as_deref().unwrap_or(value);
    match glib::Value::deserialize(value, kind) {
        Ok(value) if property.flags().contains(glib::ParamFlags::WRITABLE) => {
            element.set_property_from_value(name, &value);
            true
        }
        _ => {
            tracing::debug!(element = %element.name(), name, value, %kind, "encoder ignores a setting");
            false
        }
    }
}

fn within(property: &glib::ParamSpec, number: i64) -> i64 {
    if let Some(spec) = property.downcast_ref::<glib::ParamSpecInt>() {
        return number.clamp(spec.minimum().into(), spec.maximum().into());
    }
    if let Some(spec) = property.downcast_ref::<glib::ParamSpecUInt>() {
        return number.clamp(spec.minimum().into(), spec.maximum().into());
    }
    if let Some(spec) = property.downcast_ref::<glib::ParamSpecInt64>() {
        return number.clamp(spec.minimum(), spec.maximum());
    }
    if let Some(spec) = property.downcast_ref::<glib::ParamSpecUInt64>() {
        let limit = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
        return number.clamp(limit(spec.minimum()), limit(spec.maximum()));
    }
    number
}

/// Pipelines that did not shut down in time, by name. Each is there as long as its thread.
static HANGING: Mutex<Vec<(String, Weak<()>)>> = Mutex::new(Vec::new());

/// How many pipelines with this name still try to shut down.
pub(crate) fn hanging(name: &str) -> usize {
    let mut hanging = HANGING.lock();
    hanging.retain(|(_, thread)| thread.strong_count() > 0);
    hanging.iter().filter(|(other, _)| other == name).count()
}

/// Ends a pipeline. A driver or a service that never returns must not hang the whole app, so another
/// thread does it, which is left behind after `limit`.
pub(crate) fn shut(pipeline: &gst::Pipeline, name: &str, limit: Duration) {
    let ending = pipeline.clone();
    let (running, ended) = crossbeam_channel::bounded::<()>(0);
    let alive = Arc::new(());
    let hangs = Arc::downgrade(&alive);
    let thread = std::thread::Builder::new().name("farscreen-close".into());
    let thread = thread.spawn(move || {
        let _ = ending.set_state(gst::State::Null);
        drop(ending);
        drop(alive);
        drop(running);
    });
    match thread {
        Ok(thread) => {
            let waited = ended.recv_timeout(limit);
            if waited == Err(crossbeam_channel::RecvTimeoutError::Disconnected) {
                let _ = thread.join();
            } else {
                tracing::error!(name, "this did not shut down");
                HANGING.lock().push((name.to_owned(), hangs));
            }
        }
        Err(err) => {
            tracing::warn!(%err, name, "closing this without a thread");
            let _ = pipeline.set_state(gst::State::Null);
        }
    }
}

/// Whether a property can be changed while pictures go through the element.
pub(crate) fn is_live(element: &gst::Element, name: &str) -> bool {
    element
        .find_property(name)
        .is_some_and(|property| property.flags().contains(gst::PARAM_FLAG_MUTABLE_PLAYING))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_that_do_not_fit_are_left_out() {
        let _runtime = Runtime::enter().unwrap();
        let element = element("queue").unwrap();
        assert!(set(&element, "max-size-buffers", "7"));
        assert_eq!(element.property::<u32>("max-size-buffers"), 7);
        assert!(set(&element, "max-size-buffers", "-5"));
        assert_eq!(element.property::<u32>("max-size-buffers"), 0);
        assert!(set(&element, "leaky", "downstream"));
        assert!(!set(&element, "leaky", "sideways"));
        assert!(!set(&element, "no-such-property", "1"));
        assert!(!set(&element, "current-level-buffers", "1"));
    }

    #[test]
    fn a_missing_plugin_is_named() {
        let _runtime = Runtime::enter().unwrap();
        let err = element("no-such-element").unwrap_err().to_string();
        assert!(
            err.contains("no-such-element") && err.contains("installed"),
            "{err}"
        );
    }
}
