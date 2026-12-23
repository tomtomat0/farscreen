//! Where the sound of the computer comes from.

#[cfg_attr(windows, path = "endpoint/windows.rs")]
#[cfg_attr(target_os = "linux", path = "endpoint/linux.rs")]
mod system;

pub(super) use system::{Devices, Endpoint};

/// The sample rate asked for with [`SoundSource::Programs`].
pub(super) const PROGRAMS_RATE: u32 = 48_000;

/// Where the sound is taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SoundSource {
    /// What the programs play, before the volume and the effects of the sound device. Sound of
    /// this process is left out. Needs Windows 10 2004, otherwise `Device` is used.
    ///
    /// Linux has only the monitor of the default output, which is what `Device` captures. On
    /// PipeWire it is before the volume and the mute switch of the device; on PulseAudio it is
    /// behind the switch and behind a volume that the device cannot set itself. Sound of this
    /// process would be part of it.
    #[default]
    Programs,
    /// The signal on its way to the default device. Depending on the driver, the volume, the mute
    /// switch and effects for small loudspeakers are part of it.
    Device,
}
