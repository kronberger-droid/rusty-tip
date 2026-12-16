//! What happens to the mock's tip when it goes into the surface.
//!
//! A touch begins when the tip passes
//! [`contact_depth_m`](DipRules::contact_depth_m) and is decided once, when it
//! comes back out, by the deepest point it reached. So the Tip Shaper and a
//! series of `set_z_position` follow the same rules.
//!
//! The odds are guesses. No run has been measured for them yet.

use nanonis_rs::Position;

use crate::machine_state::TipCondition;

/// The chance of something, growing in a straight line between two depths and
/// level outside them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DipOdds {
    /// Depth in metres and chance from 0 to 1.
    pub from: (f64, f64),
    pub to: (f64, f64),
}

impl DipOdds {
    /// The same chance at any depth.
    pub fn always(chance: f64) -> Self {
        Self {
            from: (0.0, chance),
            to: (1.0, chance),
        }
    }

    pub fn at(&self, depth_m: f64) -> f64 {
        let ((start, low), (end, high)) = (self.from, self.to);
        low + (high - low) * ((depth_m - start) / (end - start)).clamp(0.0, 1.0)
    }
}

/// Depths are past the height the loop held the tip at, as in
/// [`Command::Dip`](crate::machine_state::Command::Dip).
#[derive(Debug, Clone, PartialEq)]
pub struct DipRules {
    /// Where the tip touches the surface and the frequency shift rails.
    pub contact_depth_m: f64,
    /// A clean tip takes an O atom from a CuOx row.
    pub pickup: DipOdds,
    /// Any tip is damaged. Decided before everything else.
    pub damage: DipOdds,
    /// A clean tip comes back from bare Cu clean, but as another one.
    pub new_apex: f64,
    /// A tip with an O atom loses it.
    pub lose_oxygen: f64,
    /// A tip just damaged stays in contact after it retracts, until it is
    /// withdrawn or backs off a nanometre.
    pub stays_railed: f64,
}

impl Default for DipRules {
    fn default() -> Self {
        Self {
            contact_depth_m: 350e-12,
            pickup: DipOdds {
                from: (400e-12, 0.2),
                to: (700e-12, 0.6),
            },
            damage: DipOdds {
                from: (600e-12, 0.0),
                to: (1000e-12, 0.8),
            },
            new_apex: 0.3,
            lose_oxygen: 0.5,
            stays_railed: 0.5,
        }
    }
}

impl DipRules {
    /// What a touch turns the tip into, or `None` if it stays the tip it was.
    /// `dice` are two throws from 0 to 1.
    pub(super) fn outcome(
        &self,
        tip: TipCondition,
        in_band: bool,
        depth_m: f64,
        dice: [f64; 2],
    ) -> Option<TipCondition> {
        use TipCondition::{Damaged, Oxygen, Sharp};
        if dice[0] < self.damage.at(depth_m) {
            return Some(Damaged);
        }
        let (chance, to) = match tip {
            Sharp if in_band => (self.pickup.at(depth_m), Oxygen),
            Sharp => (self.new_apex, Sharp),
            Oxygen => (self.lose_oxygen, Sharp),
            Damaged => return None,
        };
        (dice[1] < chance).then_some(to)
    }
}

/// One dip, as it really went.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MockDip {
    pub position: Position,
    /// The deepest point, past the height the loop held.
    pub depth_m: f64,
    /// Whether that was deep enough to touch the surface.
    pub touched: bool,
    /// Whether there was a CuOx row with its oxygen still in place.
    pub in_band: bool,
    pub before: TipCondition,
    pub after: TipCondition,
    /// Whether it is another tip now, which it can be in the same condition.
    pub changed: bool,
}
