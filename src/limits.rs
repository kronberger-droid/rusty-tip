//! The envelope routines and acting requests have to stay inside.
//!
//! A TOML file the operator writes and the agent cannot change. A config
//! names it under `[safety]`, and it is one of the [`rules`](crate::rules)
//! every command of a routine is checked against. A server reports it in
//! `describe` and `status`, so an agent plans inside it instead of finding
//! it by being refused. A field left out sets no limit, except for
//! `min_bias_v` and `max_dip_m`.

use std::path::Path;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::machine_state::{Command, Facts, MachineState, Rule};

/// Bounds on what may be done. See the [module docs](self).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    /// Largest bias magnitude to set, in volts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bias_v: Option<f64>,
    /// Smallest bias magnitude while the Z loop regulates on a current, in
    /// volts. Left out, it is 0.1 V.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_bias_v: Option<f64>,
    /// Largest magnitude of a bias pulse, or of the bias during a dip, in
    /// volts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_pulse_v: Option<f64>,
    /// Most coarse-motor steps to take at once on any axis. Straight back
    /// is not limited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_coarse_steps: Option<u32>,
    /// The range a Z-controller setpoint may be set within, `[low, high]`,
    /// in the unit of the loop's input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub z_setpoint: Option<[f64; 2]>,
    /// How far the tip may go past the height the Z loop last held, in
    /// metres. Left out, it may not go past it at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_dip_m: Option<f64>,
}

impl Limits {
    /// Read and check a limits file.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let limits: Limits =
            toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        limits
            .validate()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(limits)
    }

    /// Every bound positive and finite, and a range low to high.
    pub fn validate(&self) -> Result<(), String> {
        for (name, value) in [
            ("max_bias_v", self.max_bias_v),
            ("min_bias_v", self.min_bias_v),
            ("max_pulse_v", self.max_pulse_v),
            ("max_dip_m", self.max_dip_m),
        ] {
            if let Some(v) = value
                && (v.is_nan() || v <= 0.0 || v.is_infinite())
            {
                return Err(format!("{name} has to be positive and finite, not {v}"));
            }
        }
        if let Some([low, high]) = self.z_setpoint
            && (low.is_nan() || high.is_nan() || low > high)
        {
            return Err(format!(
                "z_setpoint has to run low to high, not [{low}, {high}]"
            ));
        }
        if let (Some(min), Some(max)) = (self.min_bias_v, self.max_bias_v)
            && min > max
        {
            return Err(format!("min_bias_v {min} lies above max_bias_v {max}"));
        }
        Ok(())
    }
}

impl Rule for Limits {
    fn name(&self) -> &str {
        "limits"
    }

    fn needs(&self, _: &Command) -> Facts {
        Facts::NONE
    }

    fn check(&self, command: &Command, _: &MachineState) -> Result<(), String> {
        let within = |what: &str, volts: f64, max: Option<f64>| {
            if !volts.is_finite() {
                return Err(format!("the {what} is not known"));
            }
            match max {
                Some(max) if volts.abs() > max => {
                    Err(format!("{what} of {volts} V, and the limit is {max} V"))
                }
                _ => Ok(()),
            }
        };
        match *command {
            Command::SetBias { volts } => within("bias", volts, self.max_bias_v),
            Command::Pulse { volts } => within("pulse", volts, self.max_pulse_v),
            Command::Dip { peak_bias_v, .. } => {
                within("bias during the dip", peak_bias_v, self.max_pulse_v)
            }
            Command::SetZSetpoint { setpoint } => match self.z_setpoint {
                _ if !setpoint.is_finite() => Err(format!("a setpoint of {setpoint}")),
                Some([low, high]) if !(low..=high).contains(&setpoint) => Err(format!(
                    "a setpoint of {setpoint:e}, and the range is {low:e} to {high:e}"
                )),
                _ => Ok(()),
            },
            Command::CoarseMove { x, y, z } => {
                let steps = x.unsigned_abs().max(y.unsigned_abs());
                let steps = steps.max(z.max(0).unsigned_abs());
                match self.max_coarse_steps {
                    Some(max) if steps > max => {
                        Err(format!("{steps} coarse steps, and the limit is {max}"))
                    }
                    _ => Ok(()),
                }
            }
            Command::CoarseMoveTo if self.max_coarse_steps.is_some() => {
                Err("nobody can tell how many coarse steps it takes".into())
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limits_file_parses_and_a_typo_is_an_error() {
        let limits: Limits =
            toml::from_str("max_bias_v = 2.0\nmax_coarse_steps = 5\nz_setpoint = [10e-12, 1e-9]\n")
                .unwrap();
        assert_eq!(limits.max_bias_v, Some(2.0));
        assert!(limits.validate().is_ok());
        assert!(
            toml::from_str::<Limits>("max_bias_volts = 2.0").is_err(),
            "a misspelt limit must not silently set none"
        );
    }

    #[test]
    fn nonsense_bounds_are_refused() {
        let bad = |l: Limits| assert!(l.validate().is_err(), "{l:?}");
        bad(Limits {
            max_bias_v: Some(-1.0),
            ..Limits::default()
        });
        bad(Limits {
            min_bias_v: Some(3.0),
            max_bias_v: Some(2.0),
            ..Limits::default()
        });
        bad(Limits {
            z_setpoint: Some([1e-9, 1e-12]),
            ..Limits::default()
        });
    }

    #[test]
    fn each_limit_bounds_the_command_it_is_for() {
        let limits = Limits {
            max_bias_v: Some(2.0),
            max_pulse_v: Some(6.0),
            max_coarse_steps: Some(5),
            z_setpoint: Some([1e-11, 1e-9]),
            ..Limits::default()
        };
        let state = MachineState::default();
        let step = |x, z| Command::CoarseMove { x, y: 0, z };
        for inside in [
            Command::SetBias { volts: -2.0 },
            Command::Pulse { volts: -6.0 },
            Command::SetZSetpoint { setpoint: 1e-10 },
            step(-5, -100),
        ] {
            assert_eq!(limits.check(&inside, &state), Ok(()), "{inside:?}");
        }
        for outside in [
            Command::SetBias { volts: -2.1 },
            Command::Pulse { volts: 6.1 },
            Command::SetZSetpoint { setpoint: 1e-8 },
            step(-6, 0),
            step(0, 6),
            Command::CoarseMoveTo,
        ] {
            assert!(limits.check(&outside, &state).is_err(), "{outside:?}");
            assert_eq!(
                Limits::default().check(&outside, &state),
                Ok(()),
                "{outside:?}"
            );
        }
        let nan = Command::SetBias { volts: f64::NAN };
        assert!(Limits::default().check(&nan, &state).is_err());
    }
}
