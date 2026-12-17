# Configuration reference

`tip-prep` and the workbench's Tip prep tool read a TOML file; see `configs/` in the repository for working examples.
Every field below that shows a value has that value as its default, so a config only needs the fields it wants to change.
Fields marked required have no default; the value shown for them is an example.

## `[nanonis]` — connection

```toml
[nanonis]
host_ip = "127.0.0.1"                 # required
control_ports = [6501, 6502, 6503, 6504]  # required; the first port is used
layout_file = "./layout.lyt"          # optional, loaded on connect, before the stream starts
settings_file = "./settings.ini"      # optional, loaded on connect, before the stream starts
motor_group = 1                       # coarse motor group, 1 to 6 as the Motor module numbers them
motor_z_approach = "plus"             # which coarse Z direction moves the tip toward the sample:
                                      # "plus" (Z+ approaches, Z- retracts) or "minus"
```

Every Z step count in the routine is signed against `motor_z_approach`: positive approaches, negative retracts.
The workbench edits these two on its Connection page, next to the TCP channel mapping.

## `[data_acquisition]` — TCP data stream

How the signal stream is acquired.
The thresholds a reading is *judged* against live in `[tip_prep.signal_stability]`, not here.

```toml
[data_acquisition]
data_port = 6590            # required; Nanonis TCP logger port
sample_rate = 1000          # required; stream rate to ask for (Hz)
stable_signal_samples = 100 # samples per batch of the landing gate
```

The TCP logger delivers its base rate divided by an integer, so the nearest such rate to `sample_rate` is what arrives: on a 2 kHz base, 1000 or 667 Hz but not 800.
The controller works out the divisor from the RT frequency, measures what the stream delivers, corrects the divisor once if the guess was off, and logs the result.
The rate it records, and the drift gate uses, is the nominal base over divisor once the measurement has confirmed it, since that is exact where the measurement carries packet-timing jitter.
A request that had to be rounded costs nothing but a warning at startup.

## `[safety]` — what keeps the tip safe

Set once per machine, and used by every routine; the workbench has it on the Connection page.
[The rules](../library.md#what-a-routine-may-not-do) are always on, and this is what they go by.

```toml
[safety]
contact_check = "freq_shift"       # "freq_shift" (AFM), "current" (STM) or "none"
# contact_current_a = 5e-9         # for "current": what counts as contact (A)
z_toward_surface = "decreasing"    # which way Z goes toward the surface, or "increasing"
# limits_file = "limits.toml"      # see below
```

Contact is looked for at every site tip prep reads and right before every pulse.
A pulse in contact is refused, as is one when the check cannot tell, say with the PLL off.
`contact_current_a` has to lie under what the preamp can report, or it is never reached.
With `"none"` pulses are fired regardless.

The limits file is the one [the agent interface](../agent-cli.md#read-only-and-limits) takes.
Without one only the built-in limits hold.

## `[controllers]` — presets

```toml
[controllers]
presets_file = "./controllers.toml"  # the preset file, relative to the working directory
operating_points_file = "./operating_points.toml"  # saved operating points: every loop, the bias and the scan
```

A preset is one controller's parameters under a name, with the operating point they were tuned at.
The file is `[[presets]]` tables; the repo root's `controllers.toml`, where the default path finds it when the tools run from the checkout, ships two, a log-current loop for tip prep and a frequency loop for imaging:

```toml
[[presets]]
name = "tip-prep"
id = { kind = "z" }

[presets.params]
kind = "z"
active = "log Current"   # which of the Z-controllers Nanonis has defined
setpoint = 100e-12
p_gain_m = 1.5e-12
time_constant_s = 50e-6  # I = P / T

[presets.tuned_at]       # informative; a preset never writes these
setpoint = 100e-12
bias_v = 1.0
note = "CuOx, landings without a peak"
```

Applying a preset writes its parameters and keeps the setpoint the loop holds, so `setpoint` under `params` is what the gains were tuned at, not what gets written.
That matters by loop law: a log loop on the current has gains that do not depend on the setpoint or the bias, so its preset transfers; a linear loop's gain scales with the setpoint and a frequency loop's slope changes with distance, bias and amplitude, so those presets are only good near their `tuned_at`.
The workbench's Controllers page lists the file's presets for the selected controller, loads one into the form, applies it, deletes it, and saves the form as one with the live setpoint, bias and amplitude recorded.
The path is on its Connection page next to the log directory.

## `[tip_prep]` — the routine

```toml
[tip_prep]
sharp_tip_bounds = [-2.0, 0.0]  # required; freq-shift window that counts as sharp (Hz)
max_cycles = 10000              # optional; omit for unlimited
max_duration_secs = 12000       # optional; omit for unlimited
initial_bias_v = -0.5           # bias set before the first approach (V)
initial_z_setpoint_a = 100e-12  # z-controller setpoint before the first approach (A)
safe_tip_threshold = 1e-9       # safe-tip current threshold (A)
z_controller_preset = "tip-prep"  # optional; a Z preset from [controllers].presets_file,
                                  # written before the first approach with initial_z_setpoint_a
```

## `[tip_prep.timing]` — settle times and repositioning

```toml
[tip_prep.timing]
pulse_width_ms = 50
post_approach_settle_ms = 0       # extra wait after a landing; the landing gate
post_reposition_settle_ms = 0     # already waits for the loop, so none by default
landing_tolerance = 0.5           # a landing counts once the current reads within
                                  # this fraction of the setpoint, and holds still
landing_timeout_ms = 30000        # stop waiting for that and carry on, with a warning
post_pulse_settle_ms = 1000
buffer_clear_wait_ms = 500
reposition_steps = [1, 1]         # coarse motor steps (x, y) per reposition
status_interval = 10              # log a status line every N cycles
approach_timeout_ms = 600000      # approaches from a full withdraw (first
                                  # approach, around each stability sweep)
reposition_approach_timeout_ms = 300000  # the short approach inside a reposition
exit_retract_steps = 2            # coarse Z steps back after the final withdraw
```

An approach that overruns its budget is stopped, the run ends in an error, and the tip is withdrawn.
The two budgets differ because a reposition only retracts three coarse steps before re-approaching, while the first approach of a run starts wherever the tip was left.

There is no fixed settle between the coarse steps and the re-approach any more.
A stick-slip step leaves the stage creeping for a while, and a landing on that creep, or any landing the loop is still ringing from, shows as a current well off the setpoint for a moment.
The approach waits on that instead of on a clock: after each landing it reads batches of `stable_signal_samples` of the current until the mean sits within `landing_tolerance` of the setpoint and the batch's standard deviation and drift per second are within the same band.
`landing_timeout_ms` bounds the wait; when it runs out the landing is taken as done with a warning, which is what a fixed wait would have done.
Every batch is in the run log as a `landing` measurement.
One coarse step in x and y is enough to leave the last pulse's debris behind; every further step is more creep to wait out.

## `[tip_prep.signal_stability]` — when is a reading trusted

Gates a single frequency-shift measurement must pass before the routine believes it.
Loosen for noisier tips, tighten for cleaner ones.

```toml
[tip_prep.signal_stability]
data_collection_duration_ms = 500 # length of one batch (ms)
max_std_dev_hz = 1.5      # max standard deviation of the sample batch (Hz)
max_slope_hz_per_s = 0.5  # max drift rate of the batch (Hz/s)
read_retry_count = 3      # retries with exponential backoff before giving up
max_unstable_sites = 3    # sites read before an unstable reading ends a round
```

A batch is set in time, not in samples: the samples follow from the rate the stream actually arrives at, so the gates mean the same at any rate.
The drift gate is a fitted slope, and a slope's scatter grows steeply as the batch gets shorter; on a tenth of a second the 0.5 Hz/s gate rejected the noise of a steady signal more than half the time in the noisy regime, on half a second it passes it.

A batch that is mostly one exact value is refused whatever the gates say: that is a PLL at its rail or out of lock, not a reading, and the [contact guard](#tip_prepcontact_guard--what-to-do-in-contact) deals with it.
A read that finds no batch inside the gates within its retries is not used: tip prep moves to a fresh site and reads again, up to `max_unstable_sites` sites.
When none reads stable the tip is a bad one, so the method's hardest pulse fires once and the tip moves on.
A second round of noisy sites stops the run.

A signal off the stream, or any signal without one, is polled, one round trip each, so a batch is capped at 100 samples whatever the duration asks for.

`read_timeout_secs` is still accepted so v1-era configs parse, but the read path ignores it: a read is bounded by `read_retry_count`.

## `[tip_prep.contact_guard]` — what to do in contact

A frequency shift within 2 % of the PLL's limit, or a frozen one, is taken as the tip in contact, and so is what the `contact_check` under `[safety]` finds.
No pulse is fired there; [the algorithm page](algorithm.md#contact) has the steps.

```toml
[tip_prep.contact_guard]
enabled = true          # false: only a frozen reading is noticed, and it ends the run
max_contacts = 3        # sites in a row in contact before backing off and pulsing
back_off_nm = 10.0      # distance off the surface for that pulse (nm)
relock_wait_ms = 3000   # time the PLL gets to lock again off the surface (ms)
```

## `[tip_prep.stability]` — is the tip *stable*, not just sharp

Optional verification that a sharp tip survives bias sweeps while scanning.
When the check fails, the routine fires a maximum-voltage pulse and starts over.

```toml
[tip_prep.stability]
check_stability = true
stable_tip_allowed_change = 0.2  # max freq-shift drift across the sweep (Hz)
bias_range = [0.2, 2.0]          # sweep magnitude range (V), strictly positive
bias_steps = 1000
step_period_ms = 200
polarity_mode = "both"           # "positive", "negative", or "both"
scan_speed_m_s = 5e-9            # scan speed during the check; 5 nm/s if omitted
```

`bias_range` is magnitude-only; `polarity_mode` decides the sign.
Under a Z loop that regulates on current the sweep may not go below 0.1 V, or the loop would push the tip into the surface looking for its setpoint; the run ends before the first pulse if it would.
`"both"` runs a positive sweep followed by a negative one.

## `[pulse_method]` — how pulse voltages are chosen

Exactly one of the three variants.

**Fixed** — the same voltage every cycle:

```toml
[pulse_method]
type = "fixed"
voltage = 4.0          # required
polarity = "positive"  # or "negative"
```

**Stepping** — walk the voltage up when progress stalls:

```toml
[pulse_method]
type = "stepping"
voltage_bounds = [2.0, 6.0]  # required; start at 2.0 V, cap at 6.0 V
voltage_steps = 4            # required; number of steps across the range
cycles_before_step = 2       # required
threshold_value = 0.1        # required; freq-shift change that counts as progress (Hz)
polarity = "positive"
```

**Linear** — map the measured frequency shift onto a voltage range:

```toml
[pulse_method]
type = "linear"
voltage_bounds = [2.0, 7.0]  # required; [gentlest, hardest] pulse (V)
linear_clamp = [-20.0, 0.0]  # required; [far, near] freq-shift range (Hz)
polarity = "positive"
```

A blunter tip reads further below zero, so the clamp's second value is the end nearest the sharp window.
There the pulse is the gentlest, `voltage_bounds[0]`, and it rises linearly to the hardest, `voltage_bounds[1]`, at the clamp's first value.
Outside `linear_clamp` the hardest pulse is used, so there is no step at the far end.
Both pairs are rejected unless the first value is the smaller.
With the example, −1 Hz pulses at 2.25 V and −19 Hz at 6.75 V.

All three variants accept optional random polarity switching:

```toml
[pulse_method.random_polarity_switch]
enabled = true
switch_every_n_pulses = 5  # required
```

## `[experiment_logging]` and `[console]`

```toml
[experiment_logging]
enabled = true               # required section
output_path = "./experiments"  # required; one timestamped JSONL event log per run

[console]
verbosity = "info"  # required; trace | debug | info | warn | error
```

## `[[tcp_channel_mapping]]` — more signals to stream

The library streams a standard set of signals.
Add one by its Nanonis signal index:

```toml
[[tcp_channel_mapping]]
nanonis_index = 8  # signal index (0-127)
tcp_channel = 24   # a number the standard set (0 to 23) does not use
```

The TCP logger is asked for signals by index and announces which column each lands in, so `tcp_channel` no longer says where a signal goes.
A number the standard set uses takes that signal off the stream.

A signal without a TCP channel mapping can still be read one value at a time.
While the stream runs, a read of several samples from it (a stable read, `--samples`) is an error.
