//! In which layouts the desktop can handle pictures inside the GPU, asked through linux-dmabuf.
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::time::Duration;

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_dmabuf_feedback_v1::{Event, ZwpLinuxDmabufFeedbackV1},
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};

use super::screen::XRGB8888;
use super::wait_for_events;
use crate::video::Result;

#[derive(Default)]
struct State {
    device: Option<u64>,
    /// Entries of 16 bytes: the format, nothing, the modifier.
    table: Vec<u8>,
    modifiers: Vec<u64>,
    done: bool,
}

/// The entries the desktop points to that are about our format.
fn pick(table: &[u8], indices: &[u8]) -> Vec<u64> {
    let entry = |index: &[u8; 2]| {
        let entry = table.as_chunks::<16>().0.get(usize::from(u16::from_ne_bytes(*index)))?;
        let format = u32::from_ne_bytes(entry[..4].try_into().ok()?);
        (format == XRGB8888).then_some(u64::from_ne_bytes(entry[8..].try_into().ok()?))
    };
    indices.as_chunks::<2>().0.iter().filter_map(entry).collect()
}

/// The device number of its GPU, and the layouts, best first.
pub fn of_the_desktop() -> Result<(u64, Vec<u64>)> {
    let text = |error: &dyn std::fmt::Display| error.to_string();
    let connection = Connection::connect_to_env().map_err(|error| text(&error))?;
    let (globals, mut queue) = registry_queue_init::<State>(&connection).map_err(|error| text(&error))?;
    let handle = queue.handle();
    let dmabuf: ZwpLinuxDmabufV1 = globals.bind(&handle, 4..=5, ()).map_err(|error| text(&error))?;
    let _feedback = dmabuf.get_default_feedback(&handle, ());
    let mut state = State::default();
    wait_for_events(&mut queue, &mut state, Duration::from_secs(2), |state| state.done)?;
    let device = state.device.ok_or("the desktop does not say which GPU it uses")?;
    let mut modifiers = Vec::new();
    state.modifiers.into_iter().for_each(|modifier| {
        if !modifiers.contains(&modifier) {
            modifiers.push(modifier);
        }
    });
    Ok((device, modifiers))
}

impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxDmabufFeedbackV1,
        event: Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            Event::MainDevice { device } => state.device = device.try_into().ok().map(u64::from_ne_bytes),
            Event::FormatTable { fd, size } => {
                // 65536 entries at most, because the desktop counts them with 16 bits.
                state.table = vec![0; (size as usize).min(16 << 16)];
                if File::from(fd).read_exact_at(&mut state.table, 0).is_err() {
                    state.table.clear();
                }
            }
            Event::TrancheFormats { indices } => state.modifiers.extend(pick(&state.table, &indices)),
            Event::Done => state.done = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(State: ignore ZwpLinuxDmabufV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_entries_of_our_format_that_exist_are_taken() {
        let entry = |format: u32, modifier: u64| [u64::from(format).to_ne_bytes(), modifier.to_ne_bytes()].concat();
        let table = [entry(XRGB8888, 5), entry(1, 6), entry(XRGB8888, 7)].concat();
        let indices: Vec<u8> = [2_u16, 1, 0, 9, u16::MAX].into_iter().flat_map(u16::to_ne_bytes).collect();
        assert_eq!(pick(&table, &indices), [7, 5]);
        assert!(pick(&table[..20], &indices[..4]).is_empty(), "a table that is too short");
    }
}
