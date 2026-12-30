//! What a pickup is configured with. How a reading is judged stable and what
//! counts as landed come from the tip-prep config.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::sites::{MARK_M, shortest_band};
use crate::fingerprint::FingerprintConfig;

/// Units are SI. Depths count from the height the Z loop holds at `bias_v`
/// and `z_setpoint_a`, positive past it toward the surface.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct PickupConfig {
    /// Bias for the scans and the dips.
    #[schemars(extend("x-unit" = "V"))]
    pub bias_v: f64,
    /// Current the Z loop holds for the scans and the dips.
    #[schemars(extend("x-unit" = "A"))]
    pub z_setpoint_a: f64,
    /// Width and height of the scans.
    #[schemars(extend("x-unit" = "m"))]
    pub scan_size_m: f64,
    /// Pixels in a line and lines in a scan.
    pub scan_pixels: u16,
    /// Speed along the lines of the scans, in m/s both ways. Unset, the one
    /// the controller is set to.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(extend("x-unit" = "m/s"))]
    pub scan_speed_m_s: Option<f64>,
    /// Coarse steps in X and Y to a new area.
    pub area_steps: [i16; 2],
    /// Areas to look for a band in before giving up.
    pub max_areas: usize,
    /// Spots on the bands of one area to dip at before giving up. Unset, as
    /// many as the bands have room for: every spot has a circle around its
    /// dips, and no two overlap.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_spots: Option<usize>,
    /// How far the tip backs off before it plunges.
    #[schemars(extend("x-unit" = "m", "x-display-unit" = "pm"))]
    pub retract_m: f64,
    /// Depth of the first dip at a spot.
    #[schemars(extend("x-unit" = "m", "x-display-unit" = "pm"))]
    pub first_depth_m: f64,
    /// How much deeper every next one goes.
    #[schemars(extend("x-unit" = "m", "x-display-unit" = "pm"))]
    pub deeper_by_m: f64,
    /// Depth no dip goes past. `max_dip_m` of the limits file has to allow
    /// it.
    #[schemars(extend("x-unit" = "m", "x-display-unit" = "pm"))]
    pub max_depth_m: f64,
    /// How far along the band every next dip at a spot moves, away from the
    /// mark of the one before. 0 dips into that mark.
    #[schemars(extend("x-unit" = "m"))]
    pub step_along_m: f64,
    /// Time for each of the two Z ramps of a dip.
    #[schemars(extend("x-unit" = "ms"))]
    pub ramp_ms: u64,
    /// Wait after moving to a spot and after a dip, before the frequency
    /// shift is read.
    #[schemars(extend("x-unit" = "ms"))]
    pub settle_ms: u64,
    /// Change of the frequency shift from which a dip has done something to
    /// the tip, between the nearest of two readings before and two after.
    #[schemars(extend("x-unit" = "Hz"))]
    pub min_change_hz: f64,
    /// Mean frequency shift of a scan, lowest and highest, for a tip that
    /// survived. Wide on purpose.
    #[schemars(extend("x-unit" = "Hz"))]
    pub freq_shift_bounds: [f64; 2],
    /// Length of the close-up along the rows. Its width is that of the band
    /// and a margin to either side.
    #[schemars(extend("x-unit" = "m"))]
    pub close_up_height_m: f64,
    /// Bare surface to either side of the band in the close-up.
    #[schemars(extend("x-unit" = "m"))]
    pub close_up_margin_m: f64,
    /// How to take a fingerprint of a tip the check passed, in that close-up
    /// and with the tip still landed. Unset, none is taken and the place for
    /// it is only logged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<FingerprintConfig>,
    /// Fingerprints of one run. Another is taken when the tip changed in
    /// one, after a check scan of the new tip.
    pub max_fingerprints: usize,
    /// Time limit for the run. Unset, there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(extend("x-unit" = "s"))]
    pub max_duration_secs: Option<u64>,
}

impl Default for PickupConfig {
    fn default() -> Self {
        Self {
            bias_v: -0.2,
            z_setpoint_a: 100e-12,
            scan_size_m: 25e-9,
            scan_pixels: 320,
            scan_speed_m_s: None,
            area_steps: [5, 5],
            max_areas: 5,
            max_spots: None,
            retract_m: 300e-12,
            first_depth_m: 400e-12,
            deeper_by_m: 100e-12,
            max_depth_m: 800e-12,
            step_along_m: 1e-9,
            ramp_ms: 200,
            settle_ms: 500,
            min_change_hz: 0.4,
            freq_shift_bounds: [-5.0, 0.0],
            close_up_height_m: 6e-9,
            close_up_margin_m: 2e-9,
            fingerprint: None,
            max_fingerprints: 3,
            max_duration_secs: None,
        }
    }
}

impl PickupConfig {
    pub fn validate(&self) -> Result<(), String> {
        for (name, value) in [
            ("z_setpoint_a", self.z_setpoint_a),
            ("scan_size_m", self.scan_size_m),
            ("first_depth_m", self.first_depth_m),
            ("deeper_by_m", self.deeper_by_m),
            ("min_change_hz", self.min_change_hz),
            ("close_up_height_m", self.close_up_height_m),
        ]
        .into_iter()
        .chain(self.scan_speed_m_s.map(|speed| ("scan_speed_m_s", speed)))
        {
            if !value.is_finite() || value <= 0.0 {
                return Err(format!("pickup.{name} has to be positive, not {value}"));
            }
        }
        // A negative retract would plunge first.
        for (name, value) in [
            ("retract_m", self.retract_m),
            ("step_along_m", self.step_along_m),
            ("close_up_margin_m", self.close_up_margin_m),
        ] {
            if !value.is_finite() || value < 0.0 {
                return Err(format!("pickup.{name} has to be 0 or more, not {value}"));
            }
        }
        if !self.max_depth_m.is_finite() || self.max_depth_m < self.first_depth_m {
            return Err("pickup.max_depth_m has to reach first_depth_m".into());
        }
        if shortest_band(self.reach_m()) > self.scan_size_m {
            return Err(format!(
                "the dips at one spot go {:.1} nm along the band, which does not fit into \
                 pickup.scan_size_m",
                self.reach_m() * 1e9
            ));
        }
        let [low, high] = self.freq_shift_bounds;
        if low.is_nan() || high.is_nan() || low >= high {
            return Err("pickup.freq_shift_bounds has to be [lowest, highest]".into());
        }
        if let Some(fingerprint) = &self.fingerprint {
            fingerprint.validate()?;
            let needed = fingerprint.frame_height_m();
            if self.close_up_height_m < needed {
                return Err(format!(
                    "a fingerprint to {:.0} pm in steps of {:.0} pm needs \
                     pickup.close_up_height_m of {:.1} nm or more",
                    fingerprint.max_approach_m * 1e12,
                    fingerprint.step_m * 1e12,
                    needed * 1e9,
                ));
            }
            if self.max_fingerprints == 0 {
                return Err("pickup.max_fingerprints has to be 1 or more".into());
            }
        }
        if self.scan_pixels == 0 || self.max_areas == 0 || self.max_spots == Some(0) {
            return Err("pickup.scan_pixels, max_areas and max_spots have to be 1 or more".into());
        }
        Ok(())
    }

    /// Length of a band that stays free of dips for the fingerprint: the
    /// close-up, with a bit to spare over the distance it keeps from a mark.
    pub(super) fn keep_free_m(&self) -> f64 {
        match self.fingerprint {
            Some(_) => self.close_up_height_m + 1.25 * MARK_M,
            None => 0.0,
        }
    }

    /// Length a band needs for the dips of one spot and the fingerprint
    /// after them. On a shorter one the dips leave no room, and the
    /// fingerprint needs a second band in the scan.
    pub fn band_for_both_m(&self) -> f64 {
        self.keep_free_m() + shortest_band(self.reach_m())
    }

    /// How deep dip number `dip` at a spot goes, counted from 0.
    pub fn depth_m(&self, dip: usize) -> f64 {
        self.first_depth_m + dip as f64 * self.deeper_by_m
    }

    /// How far along the band the dips at one spot go, first to last.
    pub fn reach_m(&self) -> f64 {
        (self.dips_per_spot() - 1) as f64 * self.step_along_m
    }

    /// Dips at one spot until the next would go past `max_depth_m`.
    pub fn dips_per_spot(&self) -> usize {
        // What rounding leaves of an exact fit still counts as one.
        ((self.max_depth_m - self.first_depth_m) / self.deeper_by_m + 1e-6) as usize + 1
    }
}
