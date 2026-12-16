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

    /// Assigns `channels[0] <- first_input`, `channels[1] <- first_input + 1`,
    /// and so on through `set`'s exclusive-on-both-sides semantics (so any
    /// entry displaced from a claimed input or channel is dropped).
    ///
    /// Stops at the first input `>= device_input_count`. Channels past that
    /// point are left exactly as they were (not unpatched): the operator
    /// asked to fill from here, and silently dropping working routes for
    /// cards that merely ran out of inputs would be the more surprising
    /// outcome.
    pub fn fill_sequential(
        &mut self,
        channels: &[ChannelId],
        first_input: u16,
        device_input_count: u16,
    ) {
        for (offset, &channel) in channels.iter().enumerate() {
            let input = u32::from(first_input) + offset as u32;
            if input >= u32::from(device_input_count) {
                break;
            }
            self.set(input as u16, channel);
        }
    }

    /// Patches any channel `i` in `0..count` that has no entry yet, leaving
    /// every existing entry (including deliberate non-1:1 remapping)
    /// untouched. Meant to be called whenever the exposed channel count
    /// grows, so newly-exposed channels get a sane default instead of
    /// sitting unpatched forever; unlike `map_one_to_one` this never resets
    /// a patch the operator has already hand-edited.
    ///
    /// A new channel continues the sequence: it takes the next free input
    /// after the previous channel's input (a patch on inputs 80..100 grows to
    /// 100, 101, ...). Only when the previous channel is unpatched does it
    /// fall back to input `i` (when that input is free). Inputs at or past
    /// `device_input_count` are never assigned; such channels stay unpatched.
    pub fn ensure_default_mapping(&mut self, count: u16, device_input_count: u16) {
        for i in 0..count {
            if self.input_for_channel(i).is_some() {
                continue;
            }
            let input = match i.checked_sub(1).and_then(|p| self.input_for_channel(p)) {
                Some(prev) => (u32::from(prev) + 1..u32::from(device_input_count))
                    .find(|&n| self.channel_for_input(n as u16).is_none()),
                None => (i < device_input_count && self.channel_for_input(i).is_none())
                    .then_some(u32::from(i)),
            };
            if let Some(input) = input {
                self.entries.push(PatchEntry {
                    device_input: input as u16,
                    channel: i,
                });
            }
        }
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

// ---------------------------------------------------------------------------
// Output patch (spec/05 §5.9's Patch editor → Output tab)
// ---------------------------------------------------------------------------

/// Which side of the stereo monitor bus feeds a physical device output.
///
/// The monitor mix the engine produces is stereo (`[l, r]` per frame); this
/// says where each side lands on the output device. Both sides may feed the
/// same output (a mono feed), and one side may feed several outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MonitorBus {
    Left,
    Right,
}

/// One routing: physical device output `device_output` carries `bus`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputPatchEntry {
    pub device_output: u16,
    pub bus: MonitorBus,
}

/// Where the monitor mix goes on the output device (spec/05 §5.9).
///
/// Exists because "the first two channels" is the wrong default on the
/// interfaces this tool is actually used with: on a 64-channel Dante card or
/// a DVS instance, outputs 1-2 are typically already spoken for, and an
/// operator needs to pick the pair their headphone amp is actually fed from.
/// Any output with no entry is driven to silence.
///
/// Deliberately *not* shaped like [`Patch`]: that one is exclusive on both
/// sides (an input feeds one channel, a channel is fed by one input), whereas
/// here fan-out is the point — the same bus can legitimately feed a Dante
/// pair and a local headphone jack at once. Only `device_output` is unique,
/// since one physical output can carry only one signal.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OutputPatch {
    entries: Vec<OutputPatchEntry>,
}

impl OutputPatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// The conventional stereo pair — output 1 left, output 2 right. What the
    /// output callback hardcoded before this type existed, kept as the
    /// default so an upgraded project sounds the same as it did.
    pub fn stereo_front() -> Self {
        let mut patch = Self::new();
        patch.set(0, MonitorBus::Left);
        patch.set(1, MonitorBus::Right);
        patch
    }

    pub fn entries(&self) -> &[OutputPatchEntry] {
        &self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// What this physical output carries, if anything.
    pub fn bus_for_output(&self, device_output: u16) -> Option<MonitorBus> {
        self.entries
            .iter()
            .find(|e| e.device_output == device_output)
            .map(|e| e.bus)
    }

    /// Routes `bus` to `device_output`, replacing whatever that output
    /// carried. Only the output side is exclusive — see the type's own doc.
    pub fn set(&mut self, device_output: u16, bus: MonitorBus) {
        self.entries.retain(|e| e.device_output != device_output);
        self.entries.push(OutputPatchEntry { device_output, bus });
        self.entries.sort_by_key(|e| e.device_output);
    }

    /// Silences `device_output`.
    pub fn clear_output(&mut self, device_output: u16) {
        self.entries.retain(|e| e.device_output != device_output);
    }

    /// A per-output routing table for `device_output_count` outputs, indexed
    /// by output number — the shape an audio callback can read without
    /// searching. Entries beyond the device's channel count are dropped: a
    /// project saved against a 64-channel Dante card must not write past the
    /// end of a 2-channel laptop output.
    pub fn routing_table(&self, device_output_count: u16) -> Vec<Option<MonitorBus>> {
        let mut table = vec![None; usize::from(device_output_count)];
        for entry in &self.entries {
            if let Some(slot) = table.get_mut(usize::from(entry.device_output)) {
                *slot = Some(entry.bus);
            }
        }
        table
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_front_matches_the_pre_output_patch_hardcoding() {
        let patch = OutputPatch::stereo_front();
        assert_eq!(patch.bus_for_output(0), Some(MonitorBus::Left));
        assert_eq!(patch.bus_for_output(1), Some(MonitorBus::Right));
        assert_eq!(patch.bus_for_output(2), None, "everything else is silent");
    }

    #[test]
    fn an_output_carries_one_bus_but_a_bus_may_fan_out() {
        let mut patch = OutputPatch::new();
        patch.set(32, MonitorBus::Left);
        patch.set(33, MonitorBus::Right);
        // Same bus to a second pair — a headphone amp alongside a Dante feed.
        patch.set(0, MonitorBus::Left);
        patch.set(1, MonitorBus::Right);
        assert_eq!(patch.entries().len(), 4);

        // Re-routing one output replaces it rather than stacking.
        patch.set(32, MonitorBus::Right);
        assert_eq!(patch.bus_for_output(32), Some(MonitorBus::Right));
        assert_eq!(patch.entries().len(), 4);
    }

    #[test]
    fn clearing_an_output_silences_only_that_one() {
        let mut patch = OutputPatch::stereo_front();
        patch.clear_output(0);
        assert_eq!(patch.bus_for_output(0), None);
        assert_eq!(patch.bus_for_output(1), Some(MonitorBus::Right));
    }

    /// The guard that matters: a project saved against a 64-channel Dante
    /// card, opened on a 2-channel laptop, must not route past the end of the
    /// device's actual output buffer.
    #[test]
    fn routing_table_drops_outputs_the_device_does_not_have() {
        let mut patch = OutputPatch::new();
        patch.set(0, MonitorBus::Left);
        patch.set(48, MonitorBus::Right);
        let table = patch.routing_table(2);
        assert_eq!(table.len(), 2);
        assert_eq!(table[0], Some(MonitorBus::Left));
        assert_eq!(table[1], None, "output 48 does not exist here");
    }

    #[test]
    fn routing_table_is_indexed_by_output_number() {
        let table = OutputPatch::stereo_front().routing_table(4);
        assert_eq!(
            table,
            vec![Some(MonitorBus::Left), Some(MonitorBus::Right), None, None]
        );
    }

    #[test]
    fn output_patch_serde_round_trips() {
        let mut patch = OutputPatch::new();
        patch.set(33, MonitorBus::Right);
        let json = serde_json::to_string(&patch).expect("serialize");
        assert_eq!(
            serde_json::from_str::<OutputPatch>(&json).expect("deserialize"),
            patch
        );
    }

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
    fn ensure_default_mapping_fills_gaps_without_touching_existing_entries() {
        // Started life as a 2-channel device (channels 0-1 mapped 1:1), then
        // the operator switched to a bigger interface — channels 2..5 must
        // pick up a straight-through default rather than staying silent.
        let mut patch = Patch::new();
        patch.map_one_to_one(2);
        patch.ensure_default_mapping(6, 6);
        assert_eq!(patch.entries().len(), 6);
        for i in 0..6 {
            assert_eq!(patch.channel_for_input(i), Some(i));
        }
    }

    #[test]
    fn ensure_default_mapping_preserves_a_deliberate_non_1to1_remap() {
        let mut patch = Patch::new();
        patch.set(37, 0); // channel 0 deliberately fed by input 37, not 0
        patch.ensure_default_mapping(4, 128);
        assert_eq!(
            patch.input_for_channel(0),
            Some(37),
            "must not clobber an existing custom mapping"
        );
        // input 0 is free and channel 0 is already spoken for, so it stays
        // unpatched rather than being force-assigned to channel 0.
        assert_eq!(patch.channel_for_input(0), None);
        // New channels continue the sequence from channel 0's input 37.
        for i in 1..4u16 {
            assert_eq!(patch.input_for_channel(i), Some(37 + i));
        }
    }

    #[test]
    fn ensure_default_mapping_is_idempotent() {
        let mut patch = Patch::new();
        patch.ensure_default_mapping(4, 8);
        let first = patch.clone();
        patch.ensure_default_mapping(4, 8);
        assert_eq!(patch, first);
    }

    #[test]
    fn ensure_default_mapping_continues_the_sequence() {
        let mut patch = Patch::new();
        patch.fill_sequential(&(0..20).collect::<Vec<_>>(), 80, 128);
        patch.ensure_default_mapping(24, 128);
        for c in 0..24u16 {
            assert_eq!(patch.input_for_channel(c), Some(80 + c));
        }
    }

    #[test]
    fn ensure_default_mapping_never_patches_past_the_device() {
        let mut patch = Patch::new();
        patch.fill_sequential(&[0, 1], 2, 4);
        patch.ensure_default_mapping(6, 4);
        assert_eq!(patch.input_for_channel(2), None);
        assert_eq!(patch.input_for_channel(3), None);
        assert_eq!(patch.entries().len(), 2);
    }

    #[test]
    fn ensure_default_mapping_skips_claimed_inputs() {
        let mut patch = Patch::new();
        patch.set(5, 0);
        patch.set(6, 9);
        patch.ensure_default_mapping(2, 16);
        assert_eq!(patch.input_for_channel(1), Some(7));
    }

    #[test]
    fn fill_sequential_displaces_and_stops_at_the_last_input() {
        let mut patch = Patch::new();
        patch.map_one_to_one(6);
        patch.fill_sequential(&[0, 1, 2], 4, 6);
        assert_eq!(patch.input_for_channel(0), Some(4));
        assert_eq!(patch.input_for_channel(1), Some(5));
        // out of inputs: channel 2 keeps its old entry
        assert_eq!(patch.input_for_channel(2), Some(2));
        // channels 4 and 5 lost their inputs to the fill
        assert_eq!(patch.input_for_channel(4), None);
        assert_eq!(patch.input_for_channel(5), None);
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
