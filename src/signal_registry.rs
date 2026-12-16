use serde::{Deserialize, Serialize};

use crate::NanonisError;
use crate::spm_controller::SpmController;
use crate::spm_error::SpmError;
use std::{collections::HashMap, fmt, ops::Deref};

/// Index of a signal slot on the controller, as used by every signal-read
/// command.
///
/// A dedicated type rather than a bare `u32` so a signal index cannot be
/// confused with the two other coordinate systems around the data stream:
/// the TCP channel number (0-23) and the position inside a streamed frame.
/// Obtain one from the [`SignalRegistry`] via [`Signal::signal_index`] so
/// the index is always backed by a name the hardware actually reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SignalIndex(pub u32);

impl fmt::Display for SignalIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<u32> for SignalIndex {
    fn from(index: u32) -> Self {
        SignalIndex(index)
    }
}

/// Generate common aliases for signal names
fn generate_signal_aliases(name: &str) -> Vec<String> {
    let mut aliases = Vec::new();
    let name_lower = name.to_lowercase();

    // Common signal name patterns and their aliases
    let alias_patterns = [
        // Current signal variations
        ("current", vec!["i", "cur", "amp"]),
        ("bias", vec!["u", "voltage", "v"]),
        // Position signals
        ("x", vec!["x pos", "x position", "xpos"]),
        ("y", vec!["y pos", "y position", "ypos"]),
        ("z", vec!["z pos", "z position", "zpos", "height"]),
        // Frequency shift signals (common in AFM)
        (
            "oc m1 freq. shift",
            vec!["freq shift", "frequency shift", "df", "oc freq shift"],
        ),
        ("oc m1 amplitude", vec!["amplitude", "amp", "oc amp"]),
        ("oc m1 phase", vec!["phase", "oc phase"]),
        // Lock-in amplifier signals
        ("li demod 1 x", vec!["li1x", "demod1x", "x1"]),
        ("li demod 1 y", vec!["li1y", "demod1y", "y1"]),
        ("li demod 2 x", vec!["li2x", "demod2x", "x2"]),
        ("li demod 2 y", vec!["li2y", "demod2y", "y2"]),
        // Z controller
        ("z ctrl shift", vec!["z shift", "zshift"]),
        // Generic patterns
        ("frequency", vec!["freq", "f"]),
        ("amplitude", vec!["amp", "a"]),
        ("phase", vec!["ph"]),
        ("shift", vec!["sh"]),
    ];

    // Check for exact matches and add their aliases
    for (pattern, pattern_aliases) in &alias_patterns {
        if name_lower == *pattern {
            aliases.extend(pattern_aliases.iter().map(|s| s.to_string()));
        }
    }

    // Check for partial matches and create shortened versions
    for (pattern, pattern_aliases) in &alias_patterns {
        if name_lower.contains(pattern) {
            aliases.extend(pattern_aliases.iter().map(|s| s.to_string()));
        }
    }

    // Create abbreviated versions by removing common words
    let words_to_remove = ["the", "signal", "channel", "ch", "ctrl", "control"];
    let mut abbreviated = name_lower.clone();
    for word in &words_to_remove {
        abbreviated = abbreviated.replace(word, "").trim().to_string();
    }
    if abbreviated != name_lower && !abbreviated.is_empty() {
        aliases.push(abbreviated);
    }

    // Create initials-based aliases for multi-word signals
    let words: Vec<&str> = name_lower.split_whitespace().collect();
    if words.len() > 1 {
        let initials: String = words
            .iter()
            .map(|w| w.chars().next().unwrap_or('_'))
            .collect();
        if initials.len() > 1 {
            aliases.push(initials);
        }
    }

    // Remove duplicates and empty strings
    aliases.retain(|s| !s.is_empty());
    aliases.sort();
    aliases.dedup();

    aliases
}

/// Signal registry with case-insensitive lookup and TCP/Nanonis index mapping
#[derive(Debug, Clone, Default)]
pub struct SignalRegistry(HashMap<String, Signal>);

impl Deref for SignalRegistry {
    type Target = HashMap<String, Signal>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
/// Signal representation with both Nanonis index and optional TCP channel
///
/// This struct replaces the old SignalIndex/NanonisIndex/ChannelIndex wrapper types.
/// It carries both the Nanonis signal index (0-127) and the optional TCP channel
/// mapping (0-23) in one place, eliminating the need for verbose conversions.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct Signal {
    /// Original Name from Machine
    pub name: String,
    /// Nanonis signal index (0-127)
    pub index: u8,
    /// TCP channel index (0-23) if this signal has TCP logger mapping
    pub tcp_channel: Option<u8>,
}

impl Signal {
    /// The index to pass to signal-read commands for this signal.
    pub fn signal_index(&self) -> SignalIndex {
        SignalIndex(self.index as u32)
    }

    /// Create a new Signal with validation
    pub fn new(name: String, index: u8, tcp_channel: Option<u8>) -> Result<Self, NanonisError> {
        if index > 127 {
            return Err(NanonisError::Protocol(format!(
                "Nanonis index {index} out of range (0-127)"
            )));
        }

        if let Some(ch) = tcp_channel
            && ch > 23
        {
            return Err(NanonisError::Protocol(format!(
                "TCP Channel {ch} is out of range (0-23) "
            )));
        }

        Ok(Self {
            name,
            index,
            tcp_channel,
        })
    }

    pub fn new_unchecked(name: &str, index: u8, tcp_channel: Option<u8>) -> Self {
        let name = String::from(name);

        Signal {
            name,
            index,
            tcp_channel,
        }
    }

    /// Create a Signal with only Nanonis index (no TCP mapping)
    pub fn index_only(name: &str, index: u8) -> Self {
        let name = String::from(name);
        Signal {
            name,
            index,
            tcp_channel: None,
        }
    }

    /// Create a Signal with both Nanonis index and TCP channel
    pub fn with_tcp(name: &str, index: u8, tcp_channel: u8) -> Result<Self, NanonisError> {
        let name = String::from(name);
        Self::new(name, index, Some(tcp_channel))
    }
}

#[derive(Default)]
pub struct SignalRegistryBuilder {
    signals: HashMap<String, Signal>,
    nanonis_to_tcp: HashMap<u8, u8>,
}

impl SignalRegistryBuilder {
    /// Stream `nanonis_index` on `tcp_channel`. A channel carries one
    /// signal, so whichever index held it before, say from the standard
    /// map, loses it: two indices on one channel would read the same data
    /// under two names.
    pub fn add_tcp_mapping(mut self, nanonis_index: u8, tcp_channel: u8) -> Self {
        self.nanonis_to_tcp.retain(|_, ch| *ch != tcp_channel);
        self.nanonis_to_tcp.insert(nanonis_index, tcp_channel);

        self
    }

    pub fn add_tcp_map(self, nanonis_to_tcp: &[(u8, u8)]) -> Self {
        nanonis_to_tcp
            .iter()
            .fold(self, |b, &(n, t)| b.add_tcp_mapping(n, t))
    }

    pub fn with_standard_map(mut self) -> Self {
        let standard_map: HashMap<u8, u8> = [
            (0, 0),
            (1, 1),
            (2, 2),
            (3, 3),
            (4, 4),
            (5, 5),
            (6, 6),
            (7, 7),
            (24, 8),
            (25, 9),
            (26, 10),
            (27, 11),
            (28, 12),
            (29, 13),
            (30, 14),
            (31, 15),
            (74, 16),
            (75, 17),
            (76, 18),
            (77, 19),
            (78, 20),
            (79, 21),
            (80, 22),
            (81, 23),
        ]
        .iter()
        .cloned()
        .collect();

        self.nanonis_to_tcp.extend(standard_map);

        self
    }

    pub fn from_signal_names(mut self, signal_names: &[String]) -> Self {
        for (index, name) in signal_names.iter().enumerate() {
            let clean_name = name.split('(').next().unwrap().trim();
            let tcp_channel = self.nanonis_to_tcp.get(&(index as u8)).copied();

            let signal = Signal {
                name: name.clone(),
                index: index as u8,
                tcp_channel,
            };
            self.signals.insert(name.to_lowercase(), signal.clone());

            if clean_name != name {
                self.signals
                    .insert(clean_name.to_lowercase(), signal.clone());
            }
        }
        self
    }

    pub fn add_signal(mut self, name: String, index: u8) -> Self {
        let tcp_channel = self.nanonis_to_tcp.get(&index).copied();
        let clean_name = name.split('(').next().unwrap().trim();

        let signal = Signal {
            name: name.clone(),
            index,
            tcp_channel,
        };

        self.signals.insert(name.to_lowercase(), signal.clone());

        if clean_name != name {
            self.signals
                .insert(clean_name.to_lowercase(), signal.clone());
        };

        self
    }

    pub fn create_aliases(mut self) -> Self {
        let mut new_aliases = Vec::new();

        // Create aliases for existing signals
        for (existing_key, signal) in &self.signals {
            let name = &signal.name;
            let clean_name = name.split('(').next().unwrap_or(name).trim();

            // Create common aliases based on signal patterns
            let aliases = generate_signal_aliases(clean_name);

            for alias in aliases {
                let alias_key = alias.to_lowercase();
                // Only add if it doesn't already exist
                if !self.signals.contains_key(&alias_key) && alias_key != *existing_key {
                    new_aliases.push((alias_key, signal.clone()));
                }
            }
        }

        // Insert all new aliases
        for (alias_key, signal) in new_aliases {
            self.signals.insert(alias_key, signal);
        }

        self
    }

    /// Pull the signal-name list from any controller.
    ///
    /// The registry's index-for-name answers are only correct if the names
    /// come from the controller that will serve the reads, so prefer this
    /// over `from_signal_names` with a hand-carried list. Add TCP mappings
    /// (`with_standard_map`, `add_tcp_map`) BEFORE calling it, since each
    /// signal's `tcp_channel` is resolved as names are added.
    pub fn from_controller(self, controller: &mut dyn SpmController) -> Result<Self, SpmError> {
        let names = controller.signal_names()?;
        Ok(self.from_signal_names(&names))
    }

    pub fn build(self) -> SignalRegistry {
        SignalRegistry(self.signals)
    }
}

impl SignalRegistry {
    pub fn builder() -> SignalRegistryBuilder {
        SignalRegistryBuilder::default()
    }

    /// Build a registry (with aliases, no TCP mappings) straight from a
    /// controller's reported signal names. Works against any
    /// [`SpmController`]; controllers with a TCP data stream should go
    /// through [`SignalRegistry::builder`] to add channel mappings first.
    pub fn from_controller(controller: &mut dyn SpmController) -> Result<Self, SpmError> {
        Ok(Self::builder()
            .from_controller(controller)?
            .create_aliases()
            .build())
    }

    pub fn with_hardcoded_tcp_mapping(signal_names: &[String]) -> Self {
        Self::builder()
            .with_standard_map()
            .from_signal_names(signal_names)
            .create_aliases()
            .build()
    }

    pub fn all_names(&self) -> Vec<String> {
        self.0
            .values()
            .map(|s| s.name.clone())
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect()
    }

    pub fn tcp_signals(&self) -> Vec<&Signal> {
        self.0
            .values()
            .filter(|s| s.tcp_channel.is_some())
            .collect()
    }

    pub fn find_signals_like(&self, query: &str) -> Vec<&Signal> {
        let query_lower = query.to_lowercase();
        self.0
            .values()
            .filter(|s| s.name.to_lowercase().contains(&query_lower))
            .collect()
    }

    /// Get signal by name, matched case-insensitively against registered
    /// aliases. Nanonis firmware has returned differing capitalizations
    /// across versions (e.g. "freq shift" vs "Freq Shift"), so lookup
    /// tolerates both.
    pub fn get_by_name(&self, name: &str) -> Option<&Signal> {
        if let Some(signal) = self.get(name) {
            return Some(signal);
        }
        self.0
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
    }

    /// [`get_by_name`](Self::get_by_name) for a signal one cannot do without.
    pub fn require(&self, name: &str) -> Result<SignalIndex, SpmError> {
        self.get_by_name(name)
            .map(Signal::signal_index)
            .ok_or_else(|| SpmError::Workflow(format!("the controller has no {name} signal")))
    }

    /// Get signal by Nanonis index, returning the new Signal type
    pub fn get_by_index(&self, index: u8) -> Option<&Signal> {
        self.0.values().find(|signal| signal.index == index)
    }

    /// The name of the signal at `index`, for an index as wide as any the
    /// controller hands back; `None` when there is none.
    pub fn name_of(&self, index: u32) -> Option<&str> {
        u8::try_from(index)
            .ok()
            .and_then(|i| self.get_by_index(i))
            .map(|s| s.name.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lab streams the frequency shift (76) on channel 19, which the
    /// standard map gives to the excitation (77). The excitation must lose
    /// the channel, or it reads the frequency shift under its own name.
    #[test]
    fn a_mapped_channel_leaves_the_index_that_held_it() {
        let names: Vec<String> = (0..=80).map(|i| format!("signal {i}")).collect();
        let registry = SignalRegistry::builder()
            .with_standard_map()
            .add_tcp_map(&[(76, 19)])
            .from_signal_names(&names)
            .build();
        assert_eq!(registry.get_by_index(76).unwrap().tcp_channel, Some(19));
        assert_eq!(registry.get_by_index(77).unwrap().tcp_channel, None);
        assert_eq!(registry.get_by_index(75).unwrap().tcp_channel, Some(17));
    }
}
