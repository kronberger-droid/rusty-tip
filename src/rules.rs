//! The rules the library comes with: what is never done to a tip.
//!
//! They bound what is sent, and cannot promise that the tip survives it.

use crate::controllers::{ZLoopInput, ZQuantity};
use crate::limits::Limits;
use crate::machine_state::{
    Command, Contact, Engagement, Facts, Feedback, MachineState, Rule, RuleSet, TowardSurface,
};

/// Lowest bias under a loop that may regulate on current, in volts, unless
/// [`Limits::min_bias_v`] says otherwise.
pub const MIN_BIAS_V: f64 = 0.1;

/// All of them, for a machine whose Z counts `toward` the surface.
pub fn standard(limits: &Limits, toward: TowardSurface) -> RuleSet {
    let mut rules = bounds(limits, toward);
    // Ahead of the dip limit, so that a dip in contact is refused as contact.
    rules.insert(1, Box::new(NotInContact));
    rules.push(Box::new(CoarseWithdrawn));
    rules.push(Box::new(LoopAtRest));
    rules.push(Box::new(HomeBacksOff));
    RuleSet::new(rules)
}

/// Those that bound a value, which can be asked before a run starts. The
/// others go by where the machine is at that moment.
pub(crate) fn bounds(limits: &Limits, toward: TowardSurface) -> Vec<Box<dyn Rule>> {
    vec![
        Box::new(limits.clone()),
        Box::new(BiasForCurrent::new(limits)),
        Box::new(DipLimit {
            max_m: limits.max_dip_m,
            toward,
        }),
    ]
}

/// No pulse, no dip and no opening the loop while the tip may be touching
/// the surface.
struct NotInContact;

impl NotInContact {
    fn concerns(command: &Command) -> bool {
        matches!(
            command,
            Command::Pulse { .. } | Command::Dip { .. } | Command::FeedbackOff
        )
    }
}

impl Rule for NotInContact {
    fn name(&self) -> &str {
        "contact"
    }

    fn needs(&self, command: &Command) -> Facts {
        Facts {
            contact: Self::concerns(command),
            ..Facts::NONE
        }
    }

    fn check(&self, command: &Command, state: &MachineState) -> Result<(), String> {
        let open_already =
            *command == Command::FeedbackOff && state.feedback == Some(Feedback::Off);
        if !Self::concerns(command) || open_already {
            return Ok(());
        }
        match state.contact {
            Contact::Clear | Contact::NotChecked => Ok(()),
            Contact::Suspected => Err("the tip seems to be in contact".into()),
            Contact::Unknown => Err("cannot tell whether the tip is in contact".into()),
        }
    }

    fn suspects_contact(&self, state: &MachineState) -> bool {
        state.contact == Contact::Suspected
    }
}

/// A current loop pushes the tip into the surface when there is no bias to
/// draw a current with.
struct BiasForCurrent {
    min_v: f64,
}

impl BiasForCurrent {
    fn new(limits: &Limits) -> Self {
        Self {
            min_v: limits.min_bias_v.unwrap_or(MIN_BIAS_V),
        }
    }
}

impl Rule for BiasForCurrent {
    fn name(&self) -> &str {
        "bias_for_current"
    }

    fn needs(&self, command: &Command) -> Facts {
        match command {
            // Enough for any loop, so which one it is need not be read. A
            // sweep sets the bias a thousand times.
            Command::SetBias { volts } if volts.abs() >= self.min_v => Facts::NONE,
            Command::SetBias { .. } => Facts {
                loop_input: true,
                ..Facts::NONE
            },
            Command::Approach | Command::FeedbackOn => Facts {
                loop_input: true,
                bias: true,
                ..Facts::NONE
            },
            _ => Facts::NONE,
        }
    }

    fn check(&self, command: &Command, state: &MachineState) -> Result<(), String> {
        let bias_v = match command {
            Command::SetBias { volts } if state.feedback != Some(Feedback::Off) => Some(*volts),
            Command::Approach | Command::FeedbackOn => state.bias_v,
            _ => return Ok(()),
        };
        if !state.loop_input.is_none_or(needs_bias) {
            return Ok(());
        }
        match bias_v {
            Some(v) if v.abs() >= self.min_v => Ok(()),
            Some(v) => Err(format!(
                "{v} V is under the {} V a loop on current needs",
                self.min_v
            )),
            None => Err("the bias is unknown, and a loop on current needs one".into()),
        }
    }
}

/// Whether a loop on `input` goes by the bias. One this code cannot name may.
fn needs_bias(input: ZLoopInput) -> bool {
    match input.quantity {
        ZQuantity::Current | ZQuantity::Conductance | ZQuantity::Unknown => true,
        ZQuantity::Frequency | ZQuantity::Phase | ZQuantity::Excitation | ZQuantity::Amplitude => {
            false
        }
    }
}

/// No nearer to the surface than `max_m` past the height the loop held, and
/// not at all while no limit is set.
struct DipLimit {
    max_m: Option<f64>,
    toward: TowardSurface,
}

impl Rule for DipLimit {
    fn name(&self) -> &str {
        "dip_limit"
    }

    fn needs(&self, _: &Command) -> Facts {
        Facts::NONE
    }

    fn check(&self, command: &Command, state: &MachineState) -> Result<(), String> {
        let depth_now = match state.feedback {
            Some(Feedback::On) => Some(0.0),
            _ => state.z_m.and_then(|z| state.depth_of(z, self.toward)),
        };
        let depth_m = match *command {
            Command::Dip { depth_m, .. } => depth_now.map(|now| now + depth_m),
            Command::MoveZ { z_m } => {
                let nearer = state
                    .z_m
                    .is_none_or(|now| self.toward.nearer_by(z_m - now) > 0.0);
                // Backing off needs no limit, and a NaN is no way back.
                if !nearer && z_m.is_finite() {
                    return Ok(());
                }
                state.depth_of(z_m, self.toward)
            }
            _ => return Ok(()),
        };
        let Some(max_m) = self.max_m else {
            return Err("no max_dip_m is set, so nothing goes nearer than the loop".into());
        };
        match depth_m {
            // An f32 off the wire is good to about 1e-7 of the limit.
            Some(depth) if depth <= max_m * (1.0 + 1e-6) => Ok(()),
            Some(depth) => Err(format!(
                "{:.0} pm past the height the loop held, and the limit is {:.0} pm",
                depth * 1e12,
                max_m * 1e12
            )),
            None => Err("the height the loop last held is unknown".into()),
        }
    }
}

/// Coarse steps only with the tip withdrawn, except straight back.
struct CoarseWithdrawn;

impl Rule for CoarseWithdrawn {
    fn name(&self) -> &str {
        "coarse_withdrawn"
    }

    fn needs(&self, _: &Command) -> Facts {
        Facts::NONE
    }

    fn check(&self, command: &Command, state: &MachineState) -> Result<(), String> {
        let back_only = match *command {
            Command::CoarseMove { x, y, z } => x == 0 && y == 0 && z <= 0,
            Command::CoarseMoveTo => false,
            _ => return Ok(()),
        };
        if back_only || state.engagement == Some(Engagement::Withdrawn) {
            return Ok(());
        }
        Err("the tip is not known to be withdrawn".into())
    }
}

/// What the loop regulates on, and everything a settings file holds, changes
/// only while the loop does not hold the tip at the surface.
struct LoopAtRest;

impl Rule for LoopAtRest {
    fn name(&self) -> &str {
        "loop_at_rest"
    }

    fn needs(&self, _: &Command) -> Facts {
        Facts::NONE
    }

    fn check(&self, command: &Command, state: &MachineState) -> Result<(), String> {
        let concerned = matches!(command, Command::SwitchLoopInput | Command::LoadSettings);
        let at_rest = matches!(
            state.engagement,
            Some(Engagement::Homed | Engagement::Withdrawn)
        );
        if concerned && !at_rest {
            return Err("the tip is not known to be off the surface; go home or withdraw".into());
        }
        Ok(())
    }
}

/// An absolute Z home is a height, and may lie behind the surface.
struct HomeBacksOff;

impl Rule for HomeBacksOff {
    fn name(&self) -> &str {
        "home_backs_off"
    }

    fn needs(&self, _: &Command) -> Facts {
        Facts::NONE
    }

    fn check(&self, command: &Command, state: &MachineState) -> Result<(), String> {
        if *command == Command::GoHome && state.home_backs_off != Some(true) {
            return Err("Z home was not set to back off in this run".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engaged_on(name: &str) -> MachineState {
        MachineState {
            feedback: Some(Feedback::On),
            loop_input: Some(ZLoopInput::from_name(name)),
            bias_v: Some(0.5),
            z_m: Some(0.0),
            last_feedback_z_m: Some(0.0),
            engagement: Some(Engagement::Engaged),
            contact: Contact::Clear,
            home_backs_off: Some(true),
            ..Default::default()
        }
    }

    fn refused_by(limits: &Limits, command: Command, state: &MachineState) -> Option<String> {
        standard(limits, TowardSurface::Decreasing)
            .check(&command, state)
            .err()
            .map(|r| r.rule)
    }

    #[track_caller]
    fn ok(command: Command, state: &MachineState) {
        assert_eq!(refused_by(&Limits::default(), command, state), None);
    }

    #[track_caller]
    fn refused(by: &str, command: Command, state: &MachineState) {
        assert_eq!(
            refused_by(&Limits::default(), command, state).as_deref(),
            Some(by)
        );
    }

    #[test]
    fn no_pulse_and_no_open_loop_in_contact_or_when_nobody_knows() {
        let pulse = Command::Pulse { volts: 4.0 };
        for command in [pulse, Command::FeedbackOff] {
            let mut state = engaged_on("log Current");
            ok(command, &state);
            state.contact = Contact::NotChecked;
            ok(command, &state);
            for contact in [Contact::Suspected, Contact::Unknown] {
                state.contact = contact;
                refused("contact", command, &state);
                // The ways out.
                ok(Command::GoHome, &state);
                ok(Command::Withdraw, &state);
                ok(Command::FeedbackOn, &state);
            }
        }
    }

    #[test]
    fn a_current_loop_needs_a_bias_and_a_frequency_loop_does_not() {
        let near_zero = Command::SetBias { volts: -0.01 };
        refused("bias_for_current", near_zero, &engaged_on("log Current"));
        refused("bias_for_current", near_zero, &engaged_on("My Own"));
        ok(near_zero, &engaged_on("Frequency"));

        let mut open = engaged_on("log Current");
        open.feedback = Some(Feedback::Off);
        ok(near_zero, &open);
        for bias_v in [Some(0.01), None] {
            open.bias_v = bias_v;
            refused("bias_for_current", Command::Approach, &open);
            refused("bias_for_current", Command::FeedbackOn, &open);
        }
    }

    #[test]
    fn a_dip_counts_from_the_height_the_loop_held() {
        let limits = Limits {
            max_dip_m: Some(5e-10),
            ..Default::default()
        };
        let dip = |depth_m| Command::Dip {
            depth_m,
            peak_bias_v: 0.1,
        };
        let by = Some("dip_limit".to_string());
        let mut state = engaged_on("log Current");
        assert_eq!(refused_by(&limits, dip(4e-10), &state), None);
        assert_eq!(refused_by(&limits, dip(6e-10), &state), by);
        refused("dip_limit", dip(1e-12), &state);

        // Already 3 Å in: 4 more are 7.
        state.feedback = Some(Feedback::Off);
        state.z_m = Some(-3e-10);
        assert_eq!(refused_by(&limits, dip(4e-10), &state), by);

        let to = |z_m| Command::MoveZ { z_m };
        assert_eq!(refused_by(&limits, to(-5e-10), &state), None);
        assert_eq!(refused_by(&limits, to(-6e-10), &state), by);
        ok(to(2e-9), &state);
        state.last_feedback_z_m = None;
        assert_eq!(refused_by(&limits, to(-4e-10), &state), by);
        ok(to(2e-9), &state);
    }

    #[test]
    fn coarse_steps_need_a_withdrawn_tip_unless_they_go_back() {
        let step = |x, z| Command::CoarseMove { x, y: 0, z };
        let mut state = engaged_on("log Current");
        ok(step(0, -3), &state);
        for command in [step(1, 0), step(1, -3), step(0, 1), Command::CoarseMoveTo] {
            refused("coarse_withdrawn", command, &state);
        }
        state.engagement = Some(Engagement::Withdrawn);
        ok(step(1, -3), &state);
    }

    #[test]
    fn the_loop_is_changed_over_only_off_the_surface() {
        let mut state = engaged_on("log Current");
        for command in [Command::SwitchLoopInput, Command::LoadSettings] {
            state.engagement = Some(Engagement::Engaged);
            refused("loop_at_rest", command, &state);
            state.engagement = None;
            refused("loop_at_rest", command, &state);
            state.engagement = Some(Engagement::Homed);
            ok(command, &state);
        }
    }

    #[test]
    fn home_has_to_be_a_way_back() {
        let mut state = engaged_on("log Current");
        for unsafe_home in [Some(false), None] {
            state.home_backs_off = unsafe_home;
            refused("home_backs_off", Command::GoHome, &state);
        }
    }
}
