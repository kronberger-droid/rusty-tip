# How tip preparation works

The routine's premise: a voltage pulse changes the tip apex unpredictably, so condition by *pulse, move somewhere fresh, measure, repeat* until the frequency shift lands in the configured sharp window and provably stays there.

The overview below is the story.
The precise version, every state and exit the runner can take, is at the end of this page under [Every state and exit](#every-state-and-exit).
The code is `src/tip_prep/runner.rs`; every knob named here is in the [configuration reference](config.md).

```mermaid
flowchart TB
    init["Initialize: set bias + setpoint, calibrated approach"] --> presharp{"already sharp?"}
    presharp -- yes --> confirm
    presharp -- no --> pulse
    pulse["bias pulse (voltage from pulse method)"] --> settle["settle"]
    settle --> repos["reposition: withdraw, motor step, re-approach"]
    repos --> measure["stable freq-shift read (noise + drift gated)"]
    measure --> sharp{"in sharp window?"}
    sharp -- no --> update["update pulse voltage strategy"] --> pulse
    sharp -- yes --> confirm["confirm: 3x reposition + measure"]
    confirm -- "not confirmed" --> update
    confirm -- confirmed --> stab{"stability check enabled?"}
    stab -- no --> done["Completed"]
    stab -- yes --> sweep["bias sweeps while scanning"]
    sweep --> drift{"freq-shift drift within threshold?"}
    drift -- yes --> done
    drift -- no --> maxpulse["max-voltage pulse, reset strategy"] --> pulse
```

## The pulse loop

Each cycle, in order:

1. **Pulse** with the voltage the pulse method chose from the last reading (see the [configuration reference](config.md) for the three strategies), with the z-controller held.
   The reading behind the first pulse is the one taken after the initial approach; behind the first pulse after a stability reset, one taken at the fresh site the reset repositioned to.
   With `TipPrep::pulse_first` the first pulse fires even at a sharp tip.
   The `o-tip` job asks for it after a pickup in which no dip changed the tip, which would come back as it was otherwise.
2. **Settle**, then **reposition immediately**: withdraw, step the coarse motors, re-approach.
   The tip leaves the pulse site as fast as possible, since continued interaction with the pulsed spot can change the apex again.
3. **Measure** the frequency shift at the fresh position.
   A measurement is a batch of stream samples that must pass the noise gate (standard deviation) and the drift gate (regression slope in Hz/s); failing batches are retried with exponential backoff.
4. If the value is inside `sharp_tip_bounds`, run **confirmation**; else feed it to the pulse strategy and loop.

The loop ends by cycle limit, time budget, Ctrl+C (all reported as distinct outcomes, not errors), or by passing the checks below.

A config sent while the run is going (the workbench's Apply to run button) is taken between two cycles, before the budgets are checked for the next, so a lowered limit ends the run without another pulse.
Never inside a confirmation or stability check, and nothing is written to the controller for it: the initial bias and setpoint, the Z preset, the safe-tip threshold and the connection tables stay as the run started and apply from the next run.
A changed pulse method starts over from its own first voltage.
The log records each switch as `tip_prep/config_reloaded`.

### One cycle, layer by layer

The participants are the layers a call passes through (see the [architecture](../architecture.md)).
The runner works through `Rt` handles (`src/routine/subsystems.rs`), which run actions (`src/action/`), which call the `SpmController` trait.
In production that is `NanonisController` over TCP, with Δf arriving on the separate data stream (`BufferedTCPReader`).

```mermaid
sequenceDiagram
    autonumber
    participant R as TipPrep (runner)
    participant Rt as Rt / Cycles
    participant H as Handles<br/>(Bias, ZCtrl, Motor, Signals)
    participant C as SpmController<br/>(Nanonis TCP)
    participant S as Data stream
    participant E as EventBus

    R->>Rt: take_reload, cycles.next()
    Rt-->>R: Continue | StoppedByUser | TimedOut | CycleLimit
    R->>R: pulse.signed_voltage()
    R->>H: bias.pulse(v, pulse_width_ms)
    H->>C: bias_pulse (Z held)
    R->>Rt: settle(post_pulse_settle_ms)

    Note over R,C: reposition
    R->>H: motor.reposition()
    H->>C: withdraw
    H->>C: move_motor_3d(x, y, z=-3)
    H->>C: auto_approach (poll 100 ms)
    H->>S: landing gate on current
    H->>C: safe-tip on, Z-home −50 nm, center Δf
    H->>C: Z loop on, safe-tip restored
    H->>S: landing gate again

    Note over R,S: measure
    R->>H: signals.read_stable()
    H->>S: batches of data_collection_duration_ms
    S-->>H: Δf samples
    H-->>R: Δf (or contact / next site / max pulse / Err)
    R->>E: tip_prep/cycle {Δf, voltage, ...}
    alt Δf in sharp window
        R->>R: handle_stability (confirm, sweep)
    else out of window
        R->>R: pulse.update_voltage(Δf)
    end
```

## Measuring

Every Δf reading in the routine is a *stable read* (`read_stable`).
A reading is a batch of stream samples, and a batch is trusted only if it passes three gates: noise (standard deviation), slope (regression slope in Hz/s), and not frozen (less than half of the samples are one exact value).
A failing batch is retried with backoff at the same site.
A site that never gives a stable batch is abandoned for a fresh one, and when every site fails the routine rescues the tip once with a maximum pulse, and gives up with an error if that did not help.
Contact is looked for before the gates and counted on its own:

```mermaid
stateDiagram-v2
    direction LR
    [*] --> Site
    Site: ReadStableSignal at site k<br/>noise + slope + not-frozen gates,<br/>retries with backoff
    Site --> [*]: stable batch → Δf
    Site --> NextSite: contact, fewer than<br/>max_contacts in a row
    Site --> Contact: contact, max_contacts<br/>in a row
    Contact: back off in<br/>the next cycle
    Contact --> [*]
    Site --> NextSite: unstable, k < max_unstable_sites
    NextSite: reposition
    NextSite --> Site
    Site --> AllFailed: every site unstable
    AllFailed --> Rescue: first time
    Rescue: max pulse (no strategy reset),<br/>reposition
    Rescue --> Site
    AllFailed --> Error: second time
```

### Contact

A frequency shift within 2 % of the PLL's limit, or a frozen one, means the PLL has lost the resonance, most likely with the tip in contact.
A pulse there would short the bias through the tip, so none is fired.
The limit is read from the controller at the start of the run and logged; without it only the frozen reading counts.
The machine's own [contact check](config.md#safety--what-keeps-the-tip-safe) is asked at every site too, and contact by either counts: with `contact_check = "current"` it can see what the frequency shift does not.

The tip moves to a fresh site.
After `max_contacts` sites in a row the next cycle backs off instead of pulsing where the tip is:

1. Go home, `back_off_nm` off the surface, and read again.
2. No shift yet: wait `relock_wait_ms` and read again.
3. A shift at either read, and no contact by the check: fire the method's hardest pulse there.
4. Still in contact: withdraw, wait and read; then switch the PLL's loops off and on, wait and read.
   If that helps, the tip moves on without a pulse.
5. Still in contact with the tip withdrawn: it is not contact but the PLL, the sensor or the setting of the check, and the run ends in an error.
   It also ends there if somebody switched one of the loops off.

It is a cycle like any other, so a tip that stays in contact ends at the cycle limit or the time budget.
The check is asked once more right before every pulse.
If the tip has touched since the reading, the pulse is not fired and the tip moves on to a fresh site.
A check that cannot tell, say with the PLL off, ends the run.

With `contact_guard.enabled = false` a frozen reading or a pulse refused for contact ends the run, and a shift at the limit is not looked for.

## Confirmation

Sharp once could be luck: a fortunate spot, a metastable apex.
The routine repositions and re-measures three times; any out-of-window reading sends it back to pulsing.

## Stability check

Sharp is not enough if the apex rearranges under field stress.
With `check_stability` enabled the routine:

1. Records the confirmed frequency shift as the baseline.
2. Starts a continuous scan (optionally at a configured slow speed) and sweeps the bias across the configured range, positive and/or negative.
3. Stops the scan, withdraws, re-approaches, and measures again.
4. Compares against the baseline: within `stable_tip_allowed_change`, the run is **Completed**.
   Beyond it, the apex moved: the routine fires a maximum-voltage pulse, with the tip still engaged from the measurement, to deliberately reshape it, then repositions and starts the loop over.

Scan properties and scan speed are restored and the bias is put back to the sweep's starting value no matter how the sweep ends, and the tip is withdrawn before any error propagates, so a failure mid-sweep never leaves the tip engaged on the surface.

## Approaching

Every approach in the routine is a *calibrated* approach: auto-approach, wait for the landing, back off 50 nm (a relative Z-home), centre the frequency shift there, then land again by switching the Z loop on and waiting for that landing too.

A landing is judged on the loop's input, not on a clock.
The auto-approach reports done the moment the setpoint is first crossed, while the loop is still riding its own step response and, after coarse steps, the stage's creep; the current sits well off the setpoint for a moment either way.
So the routine reads batches of the current until the mean is within `landing_tolerance` of the setpoint and the batch holds still, or `landing_timeout_ms` runs out, after which it carries on with a warning.
The second landing is made on the loop itself rather than the auto-approach's ramp, since the integrator walks the 50 nm in on its own and lands softly.

Safe-tip protection is switched on only for the backed-off part, after the first landing has settled and before the second begins, and the Z controller's status is checked after each step there.
If safe-tip has fired, the approach aborts and so does the run, rather than approaching again into whatever tripped it.
The hardware retracts the tip on a trip by itself; the check is there so the software never undoes that.

An approach can be stopped while it runs: Ctrl+C or the GUI's stop button lands within a poll interval (100 ms), switches the auto-approach off so the controller stops stepping, and the run ends as stopped by the user with the usual cleanup.
An approach that overruns its budget is switched off the same way and ends the run in an error.

## Cleanup

Whatever the outcome — success, limits, Ctrl+C, or a hardware error — the routine withdraws the tip, backs the coarse motor off by `exit_retract_steps` (two by default; 0.2.3 used ten), puts safe-tip back the way it was before the run, and tears the controller down before returning.
The withdraw alone only parks the tip at the top of the piezo range; the coarse retract is what puts real distance behind it.
The connection and the data stream stay up: they belong to whoever owns the controller, not to the run.

## Every state and exit

There is no state enum in the code.
The states below follow the control flow in `src/tip_prep/runner.rs` and the `PhaseEvent`s it logs (`src/tip_prep/events.rs`), so this is the diagram to check a log against.
Every "Read Δf" is the stable read from [Measuring](#measuring).

```mermaid
stateDiagram-v2
    direction TB
    [*] --> Init: both loops of the PLL on
    [*] --> Failed: one is off
    Init: Init<br/>bias, setpoint, Z preset,<br/>calibrated approach
    Init --> InitialRead
    Init --> Failed: approach timeout,<br/>safe-tip trip, bad Z preset

    InitialRead: Read Δf<br/>(read_stable)
    InitialRead --> Confirming: Δf in sharp window
    InitialRead --> Pulsing: otherwise

    state Pulsing {
        direction TB
        [*] --> Budget
        Budget: take reload,<br/>cycles.next()
        Budget --> Pulse: budget left
        Budget --> BackOff: budget left,<br/>tip in contact
        BackOff: back off, read,<br/>max pulse off the surface
        BackOff --> Settle
        Pulse: bias pulse<br/>(voltage from strategy, Z held)
        Pulse --> Settle
        Settle --> Reposition
        Reposition: withdraw, coarse step,<br/>calibrated approach
        Reposition --> Read
        Read: Read Δf<br/>(read_stable)
        Read --> Update: out of window
        Read --> Budget: in contact
        Update: pulse.update_voltage
        Update --> Budget
    }
    Pulsing --> Ended: cycle limit,<br/>timeout, Ctrl+C
    Pulsing --> Confirming: Δf in sharp window
    Pulsing --> Failed: no Δf even withdrawn

    Confirming: Confirming<br/>3× (reposition + read_stable)
    Confirming --> Pulsing: a read out of window or in contact<br/>(NotSharp, no strategy reset)
    Confirming --> Completed: check_stability off
    Confirming --> StabilityCheck: all 3 in window

    StabilityCheck: StabilityCheck<br/>bias sweeps while scanning,<br/>re-approach, read final Δf
    StabilityCheck --> Completed: |Δf_final − baseline|<br/>≤ stable_tip_allowed_change
    StabilityCheck --> Reshape: drift too large
    StabilityCheck --> Pulsing: in contact<br/>(strategy reset, no pulse here)
    StabilityCheck --> Failed: scan does not start in 5 s

    Reshape: Unstable<br/>max pulse (tip engaged),<br/>reposition, read, strategy reset
    Reshape --> Pulsing

    Completed --> Cleanup
    Ended --> Cleanup
    Failed --> Cleanup
    Cleanup: Cleanup (always)<br/>withdraw, coarse retract,<br/>restore safe-tip, teardown
    Cleanup --> [*]
```

The outcomes map to the run's result: **Completed** is success; **Ended** (cycle limit, time budget, Ctrl+C) is a distinct outcome, not an error; **Failed** returns the error.
All three pass through Cleanup.
