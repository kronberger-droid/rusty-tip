//! What the pickup does next, decided without a controller.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::PickupConfig;

/// What the routine is doing. Everything the next decision needs is in here,
/// counted from 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum State {
    /// Scan and look for bands, in this many-th area.
    Overview { area: usize },
    /// Dip at one of the `of` spots the overview gave.
    Dip { site: usize, of: usize, dip: usize },
    /// Scan again with the tip the dip made.
    Check,
}

/// What came of it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Seen {
    /// The tip touches the surface. From any state.
    Contact,
    /// Spots to dip at, from [`State::Overview`].
    Sites(usize),
    /// By how much the frequency shift changed, from [`State::Dip`].
    Change { hz: f64 },
    /// Mean frequency shift of the scan, from [`State::Check`].
    Mean { hz: f64 },
}

/// How a pickup ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PickupEnd {
    /// A dip changed the tip, and it is still good enough to scan with.
    Passed,
    /// In contact, which only tip prep gets out of.
    Contact,
    /// A dip changed the tip to one out of range.
    OutOfRange,
    /// No dip changed the tip, at any spot and depth.
    NoChange,
    /// No band in any area, or none long enough for the dips at a spot.
    NoBands,
}

impl PickupEnd {
    /// Whether tip prep is what the tip needs next. Without a band it is the
    /// sample that has to change.
    pub fn needs_tip_prep(self) -> bool {
        matches!(self, Self::Contact | Self::OutOfRange | Self::NoChange)
    }

    /// Whether tip prep has to pulse even if it finds the tip sharp, since it
    /// would hand the same tip back.
    pub fn needs_pulse(self) -> bool {
        match self {
            Self::OutOfRange | Self::NoChange => true,
            Self::Passed | Self::Contact | Self::NoBands => false,
        }
    }

    /// In words, for the log.
    pub fn reason(self) -> &'static str {
        match self {
            Self::Passed => "the dip changed the tip, and its frequency shift is in range",
            Self::Contact => "the tip is in contact",
            Self::OutOfRange => "the frequency shift is out of range after the dip",
            Self::NoChange => "no dip changed the frequency shift",
            Self::NoBands => "no CuOx band found that is long enough to dip into",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Go(State),
    End(PickupEnd),
}

/// What follows from having `seen` this in `state`.
///
/// # Panics
///
/// If `state` cannot see that, which is a mistake in the runner.
pub fn next(state: State, seen: Seen, config: &PickupConfig) -> Step {
    use Step::{End, Go};
    match (state, seen) {
        (_, Seen::Contact) => End(PickupEnd::Contact),

        (State::Overview { area }, Seen::Sites(0)) => {
            if area + 1 < config.max_areas {
                Go(State::Overview { area: area + 1 })
            } else {
                End(PickupEnd::NoBands)
            }
        }
        (State::Overview { .. }, Seen::Sites(of)) => Go(State::Dip {
            site: 0,
            of,
            dip: 0,
        }),

        (State::Dip { .. }, Seen::Change { hz }) if hz.abs() >= config.min_change_hz => {
            Go(State::Check)
        }
        (State::Dip { site, of, dip }, Seen::Change { .. }) => {
            if dip + 1 < config.dips_per_spot() {
                Go(State::Dip {
                    site,
                    of,
                    dip: dip + 1,
                })
            } else if site + 1 < of {
                Go(State::Dip {
                    site: site + 1,
                    of,
                    dip: 0,
                })
            } else {
                End(PickupEnd::NoChange)
            }
        }

        (State::Check, Seen::Mean { hz }) => {
            let [low, high] = config.freq_shift_bounds;
            End(if (low..=high).contains(&hz) {
                PickupEnd::Passed
            } else {
                PickupEnd::OutOfRange
            })
        }

        (state, seen) => unreachable!("{state:?} does not see {seen:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::Step::{End, Go};
    use super::*;

    /// Two dips at a spot, two areas.
    fn config() -> PickupConfig {
        PickupConfig {
            max_areas: 2,
            first_depth_m: 400e-12,
            deeper_by_m: 100e-12,
            max_depth_m: 500e-12,
            min_change_hz: 0.2,
            freq_shift_bounds: [-5.0, 0.0],
            ..PickupConfig::default()
        }
    }

    fn dip(site: usize, dip: usize) -> State {
        State::Dip { site, of: 2, dip }
    }

    #[test]
    fn every_transition() {
        let nothing = Seen::Change { hz: 0.1 };
        for (state, seen, expected) in [
            (
                State::Overview { area: 0 },
                Seen::Sites(0),
                Go(State::Overview { area: 1 }),
            ),
            (
                State::Overview { area: 1 },
                Seen::Sites(0),
                End(PickupEnd::NoBands),
            ),
            (State::Overview { area: 1 }, Seen::Sites(2), Go(dip(0, 0))),
            (dip(0, 0), nothing, Go(dip(0, 1))),
            (dip(0, 1), nothing, Go(dip(1, 0))),
            (dip(1, 1), nothing, End(PickupEnd::NoChange)),
            (dip(0, 0), Seen::Change { hz: 0.2 }, Go(State::Check)),
            (dip(1, 1), Seen::Change { hz: -3.0 }, Go(State::Check)),
            (
                State::Check,
                Seen::Mean { hz: -2.0 },
                End(PickupEnd::Passed),
            ),
            (
                State::Check,
                Seen::Mean { hz: -9.0 },
                End(PickupEnd::OutOfRange),
            ),
            (
                State::Check,
                Seen::Mean { hz: f64::NAN },
                End(PickupEnd::OutOfRange),
            ),
        ] {
            assert_eq!(next(state, seen, &config()), expected, "{state:?} {seen:?}");
        }
    }

    #[test]
    fn contact_ends_it_from_anywhere() {
        for state in [State::Overview { area: 0 }, dip(0, 0), State::Check] {
            assert_eq!(
                next(state, Seen::Contact, &config()),
                End(PickupEnd::Contact)
            );
        }
    }

    #[test]
    fn dips_go_as_deep_as_allowed_and_no_deeper() {
        let config = PickupConfig::default();
        let deepest = config.depth_m(config.dips_per_spot() - 1);
        assert!((deepest - config.max_depth_m).abs() < 1e-15);
        let uneven = PickupConfig {
            max_depth_m: 780e-12,
            ..config
        };
        assert!((uneven.depth_m(uneven.dips_per_spot() - 1) - 700e-12).abs() < 1e-15);
    }
}
