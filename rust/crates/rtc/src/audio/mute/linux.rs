//! The mute switches of PulseAudio and PipeWire, or an output that nobody hears.

use super::super::pulse::{Connection, Outputs, Switch};
use super::Switches;
use crate::error::{SystemError, SystemResult};

pub(super) struct SystemSwitches;

fn is_muted(outputs: &Outputs, switch: &Switch) -> SystemResult<bool> {
    match switch {
        // Another port has another switch, and the one of this port cannot be reached now.
        Switch::Mute { sink, port } => (outputs.sink(sink))
            .filter(|sink| sink.port == *port)
            .map(|sink| sink.muted)
            .ok_or_else(|| SystemError::new("find a mute switch", "the device is not there")),
        Switch::Route { sink } => Ok(outputs.silent_for(sink).is_some()),
    }
}

impl Switches for SystemSwitches {
    fn is_muted(&self, device: &str) -> SystemResult<bool> {
        match Switch::parse(device) {
            Some(switch) => is_muted(&Connection::open()?.outputs()?, &switch),
            // Not one of our lines, so there is nothing to undo.
            None => Ok(false),
        }
    }

    fn set_muted(&self, device: &str, muted: bool) -> SystemResult<()> {
        let Some(switch) = Switch::parse(device) else {
            return Err(SystemError::new("find a mute switch", "unknown device"));
        };
        let mut server = Connection::open()?;
        match switch {
            Switch::Mute { ref sink, .. } => {
                is_muted(&server.outputs()?, &switch)?;
                server.set_muted(sink, muted)
            }
            Switch::Route { sink } if muted => server.silence_route(&sink),
            Switch::Route { sink } => server.restore_route(&sink),
        }
    }
}
