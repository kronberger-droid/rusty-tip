# Extended tip preparation: state machine and sequence (draft)

Working draft for extending the routine past "sharp and stable": pick up an
oxygen and then check that the tip is still sharp and symmetric. Parts 1 and
2 describe the routine as it is at `a24d958`. Part 3 is the proposal and
still has open questions.

[algorithm.md](algorithm.md) tells the story in prose. This page is the
precise version: every state and exit the runner can actually take.

## 1. Current routine as a state machine

There is no state enum in the code. The states below follow the control
flow in `src/tip_prep/runner.rs` and the `PhaseEvent`s it logs
(`src/tip_prep/events.rs`). The report's FSM (Blunt / Sharp / Stable)
collapses these into three apex states and leaves out the Stable→Blunt
edge and the error exits.

```mermaid
stateDiagram-v2
    direction TB
    [*] --> Init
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
        Pulse: bias pulse<br/>(voltage from strategy, Z held)
        Pulse --> Settle
        Settle --> Reposition
        Reposition: withdraw, coarse step,<br/>calibrated approach
        Reposition --> Read
        Read: Read Δf<br/>(read_stable)
        Read --> Update: out of window
        Update: pulse.update_voltage
        Update --> Budget
    }
    Pulsing --> Ended: cycle limit,<br/>timeout, Ctrl+C
    Pulsing --> Confirming: Δf in sharp window

    Confirming: Confirming<br/>3× (reposition + read_stable)
    Confirming --> Pulsing: a read out of window<br/>(NotSharp, no strategy reset)
    Confirming --> Completed: check_stability off
    Confirming --> StabilityCheck: all 3 in window

    StabilityCheck: StabilityCheck<br/>bias sweeps while scanning,<br/>re-approach, read final Δf
    StabilityCheck --> Completed: |Δf_final − baseline|<br/>≤ stable_tip_allowed_change
    StabilityCheck --> Reshape: drift too large
    StabilityCheck --> Failed: scan does not start in 5 s

    Reshape: Unstable<br/>max pulse (tip engaged),<br/>reposition, read, strategy reset
    Reshape --> Pulsing

    Completed --> Cleanup
    Ended --> Cleanup
    Failed --> Cleanup
    Cleanup: Cleanup (always)<br/>withdraw, coarse retract,<br/>restore safe-tip, teardown
    Cleanup --> [*]
```

Every "read Δf" above is `read_stable`, which has failure paths of its own:

```mermaid
stateDiagram-v2
    direction LR
    [*] --> Site
    Site: ReadStableSignal at site k<br/>noise + slope + not-frozen gates,<br/>retries with backoff
    Site --> [*]: stable batch → Δf
    Site --> NextSite: unstable, k < max_unstable_sites
    NextSite: reposition
    NextSite --> Site
    Site --> AllFailed: every site unstable
    AllFailed --> Error: any reading frozen
    AllFailed --> Rescue: noisy, first time
    Rescue: max pulse (no strategy reset),<br/>reposition
    Rescue --> Site
    AllFailed --> Error: noisy, second time
```

## 2. One pulse cycle as a sequence

The participants are the layers the call passes through. `Rt` handles
(`src/routine/subsystems.rs`) run actions (`src/action/`), which call the
`SpmController` trait. In production that is `NanonisController` over TCP,
with Δf arriving on the separate data stream (`BufferedTCPReader`).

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
    H-->>R: Δf (or reposition to next site / max pulse / Err)
    R->>E: tip_prep/cycle {Δf, voltage, ...}
    alt Δf in sharp window
        R->>R: handle_stability (confirm, sweep)
    else out of window
        R->>R: pulse.update_voltage(Δf)
    end
```

## 3. Proposed extension: oxygen pickup and shape check

Draft. The new phases come after `Completed` in today's routine. "Sharp
and stable" becomes the precondition for functionalizing, not the end of
the run.

```mermaid
stateDiagram-v2
    direction TB
    [*] --> Conditioning
    Conditioning: Conditioning<br/>(today's routine, part 1)
    Conditioning --> FindSite: sharp + stable
    Conditioning --> Cleanup: budget / error

    FindSite: FindSite<br/>move to O-covered area,<br/>overview scan, pick target
    FindSite --> Pickup: target found
    FindSite --> FindSite: no target, new area

    Pickup: Pickup<br/>position over O, pickup<br/>protocol (pulse / approach)
    Pickup --> VerifyTermination

    VerifyTermination: VerifyTermination<br/>did the apex change as expected?<br/>(Δf step, image of the site)
    VerifyTermination --> ShapeCheck: O on apex
    VerifyTermination --> Pickup: not picked up, attempts left
    VerifyTermination --> FindSite: target gone / attempts used up

    ShapeCheck: ShapeCheck<br/>image reference feature,<br/>judge sharp + symmetric
    ShapeCheck --> Done: sharp and symmetric
    ShapeCheck --> DropAndRetry: O on apex but asymmetric / double
    ShapeCheck --> Conditioning: blunt or apex lost

    DropAndRetry: drop termination<br/>(pulse over clean area)
    DropAndRetry --> FindSite

    Done --> Cleanup
    Cleanup --> [*]
```

What this changes structurally:

- Everything after `Conditioning` needs **images**, not just one Δf value.
  The routine today never scans for evaluation, only during the stability
  sweep. So the extension needs a scan-and-evaluate step (`Rt::scan()` plus
  an `Analyzer`/classifier boundary) that today's runner does not call.
- `ShapeCheck` is where an image model would plug in: the `Classifier`
  trait from the workbench handoff, or a model from spm-transformer-rs or
  co-tip-net. co-tip-net's `SYMMETRY_PLAN.md` already found that the
  inertia ratio and rotational autocorrelation do not separate good from
  bad CO tips. Symmetry therefore probably needs a learned verdict, not a
  hand-made metric.
- The single runner would become a sequence of routines (Conditioning →
  Functionalize → Verify), each with its own outcome type. The harness
  (`run_routine`, cleanup) already works per routine.

### Open questions

1. Which system: O on Cu(110) (added rows, giving a CuOx tip) or a single
   O adatom? That decides FindSite and the pickup protocol.
2. How is the pickup done: a bias pulse over the O, a controlled approach
   or indentation, or a lateral manipulation?
3. How do we tell the O is on the apex: a Δf step, a contrast change in
   the image, or both?
4. Is "still sharp and symmetric" judged on the functionalized tip (after
   pickup), or also before it as a gate? The word "still" suggests after.
5. On a failed shape check, can the O be dropped and the metal apex
   reused, or is it always back to Conditioning?
6. Budgets: does the pickup share the cycle/time budget with conditioning,
   or does it get its own?
