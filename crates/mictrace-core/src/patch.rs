//! Patch model (spec/04-data-model.md §Patch): physical device input → logical
//! channel mapping, freely reorderable so logical channel 1 can be physical
//! input 37. Unpatched device inputs are ignored; channels without a patch
//! entry show "unpatched" and produce silence + no alerts. Editing the patch
//! is safe live: input rings stay indexed by device input, and the patch is
//! applied at the engine-tick fan-out.

use serde::{Deserialize, Serialize};

pub type ChannelId = u16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchEntry {
    pub device_input: u16,
    pub channel: ChannelId,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Patch {
    entries: Vec<PatchEntry>,
}

impl Patch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn entries(&self) -> &[PatchEntry] {
        &self.entries
    }

    /// The logical channel fed by `device_input`, if patched.
    pub fn channel_for_input(&self, device_input: u16) -> Option<ChannelId> {
        self.entries
            .iter()
            .find(|e| e.device_input == device_input)
            .map(|e| e.channel)
    }

    /// The device input feeding `channel`, if patched.
    pub fn input_for_channel(&self, channel: ChannelId) -> Option<u16> {
        self.entries
            .iter()
            .find(|e| e.channel == channel)
            .map(|e| e.device_input)
    }

    /// Sets (or replaces) the mapping `device_input -> channel`. A device
    /// input feeds at most one channel and a channel is fed by at most one
    /// input, so any existing entry claiming either side is dropped first.
    pub fn set(&mut self, device_input: u16, channel: ChannelId) {
        self.entries
            .retain(|e| e.device_input != device_input && e.channel != channel);
        self.entries.push(PatchEntry {
            device_input,
            channel,
        });
    }

    /// Removes any mapping for `channel`, leaving it unpatched.
    pub fn unpatch_channel(&mut self, channel: ChannelId) {
        self.entries.retain(|e| e.channel != channel);
    }

    /// Bulk "map 1:1" tool (spec/05-desktop-ui.md §5.9): device input `i` ->
    /// channel `i` for `0..count`, replacing the whole patch.
    pub fn map_one_to_one(&mut self, count: u16) {
        self.entries.clear();
        self.entries.extend((0..count).map(|i| PatchEntry {
            device_input: i,
            channel: i,
        }));
    }

    /// The lowest-numbered device input in `0..device_input_count` with no
    /// channel patched to it, if any — used to pick a spare input for the
    /// latency loopback test (TODO M1.10/M1.12) so it doesn't read from a
    /// ring the engine tick thread is concurrently draining for a live
    /// monitored channel (see `mictrace-server::latency`'s module doc for why
    /// that race must be avoided).
    pub fn first_unpatched_input(&self, device_input_count: u16) -> Option<u16> {
        (0..device_input_count).find(|&i| self.channel_for_input(i).is_none())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpatched_channel_and_input_are_none() {
        let patch = Patch::new();
        assert_eq!(patch.channel_for_input(3), None);
        assert_eq!(patch.input_for_channel(3), None);
    }

    #[test]
    fn set_maps_both_directions() {
        let mut patch = Patch::new();
        patch.set(37, 1);
        assert_eq!(patch.channel_for_input(37), Some(1));
        assert_eq!(patch.input_for_channel(1), Some(37));
    }

    #[test]
    fn set_replaces_conflicting_entries_on_either_side() {
        let mut patch = Patch::new();
        patch.set(37, 1);
        patch.set(38, 1); // channel 1 now fed by input 38 instead
        assert_eq!(patch.input_for_channel(1), Some(38));
        assert_eq!(patch.channel_for_input(37), None);

        patch.set(38, 2); // input 38 now feeds channel 2 instead of channel 1
        assert_eq!(patch.channel_for_input(38), Some(2));
        assert_eq!(patch.input_for_channel(1), None);
    }

    #[test]
    fn unpatch_channel_removes_only_that_entry() {
        let mut patch = Patch::new();
        patch.set(1, 1);
        patch.set(2, 2);
        patch.unpatch_channel(1);
        assert_eq!(patch.channel_for_input(1), None);
        assert_eq!(patch.channel_for_input(2), Some(2));
    }

    #[test]
    fn map_one_to_one_replaces_whole_patch() {
        let mut patch = Patch::new();
        patch.set(99, 5);
        patch.map_one_to_one(4);
        assert_eq!(patch.entries().len(), 4);
        for i in 0..4 {
            assert_eq!(patch.channel_for_input(i), Some(i));
        }
        assert_eq!(patch.channel_for_input(99), None);
    }

    #[test]
    fn first_unpatched_input_skips_patched_inputs() {
        let mut patch = Patch::new();
        patch.map_one_to_one(4);
        assert_eq!(patch.first_unpatched_input(4), None);
        patch.unpatch_channel(2);
        assert_eq!(patch.first_unpatched_input(4), Some(2));
        assert_eq!(patch.first_unpatched_input(2), None); // out of range
    }

    #[test]
    fn serde_round_trips() {
        let mut patch = Patch::new();
        patch.map_one_to_one(3);
        let json = serde_json::to_string(&patch).expect("serialize");
        let restored: Patch = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(patch, restored);
    }
}
