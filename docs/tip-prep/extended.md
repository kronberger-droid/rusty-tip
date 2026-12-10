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

## 3. Proposed extension: CuOx tip by dipping into the oxide rows

Draft. The sample is Cu(110) with CuOx added-row stripes. The goal is a
tip with a single O atom on the apex, picked up by dipping the tip into an
oxide row, and then confirmed to be still sharp and symmetric. The new
phases come after `Completed` in today's routine: "sharp and stable"
becomes the precondition for the dip, not the end of the run.

```mermaid
stateDiagram-v2
    direction TB

    [*] --> Conditioning

    Conditioning: Conditioning<br/>Δf sharp + stable
    Conditioning --> FindRows: sharp
    Conditioning --> Cleanup: budget spent,<br/>error

    FindRows: FindRows<br/>overview scan,<br/>find bands
    FindRows --> Dip: band found
    FindRows --> FindRows: none,<br/>move to new area

    Dip: Dip<br/>Tip Shaper into a row
    Dip --> Image: Δf shift<br/>out of range
    Dip --> Dip: Δf shift<br/>in range

    Image: Image<br/>move off dip point,<br/>rescan frame
    Image --> Classify: mean Δf in range
    Image --> Conditioning: mean Δf out of range
    Image --> Image: no CuOx row,<br/>rescan

    Classify: Classify<br/>termination + symmetry
    Classify --> Fingerprint: O-terminated,<br/>symmetric
    Classify --> Dip: metal,<br/>symmetric
    Classify --> Conditioning: bad or<br/>asymmetric

    Fingerprint: Fingerprint
    Fingerprint --> [*]: real run,<br/>good fingerprint
    Fingerprint --> Conditioning: real run,<br/>bad fingerprint
    Fingerprint --> [*]: test run,<br/>fingerprint saved

    Cleanup: Cleanup
    Cleanup --> [*]

    classDef done fill:#d4edda,stroke:#2e7d32
    classDef partial fill:#fff3cd,stroke:#b8860b
    classDef missing fill:#f8d7da,stroke:#b71c1c
    class Conditioning,Cleanup done
    class FindRows,Dip,Image partial
    class Classify,Fingerprint missing
```

Green: exists in rusty-tip. Amber: building blocks exist, not wired.
Red: does not exist yet.

What the short labels stand for:

- **FindRows** runs `CuoxRowDetector` on an overview scan and picks a dip
  point on a band; with no band it takes a coarse step to a new area.
- **Dip** moves the tip over that point (`set_position`) and runs the Tip
  Shaper: feedback off, Z down by the dip depth, retract. A Δf shift
  inside the range means nothing happened at the apex, so it dips again.
- **Image** moves off the dip point and rescans. A mean Δf out of range
  means the dip damaged the tip; a frame without a CuOx row is rescanned.
- **Classify** judges that image in one step, for termination and
  symmetry, into three classes: O-terminated and symmetric, metal and
  symmetric (pickup missed, dip again), bad or asymmetric (recondition).
  *Bad* covers blunt, double, tilted or a picked-up Cu cluster.
- **Fingerprint** checks the tip against a reference fingerprint in a real
  run. A test run records the fingerprint instead.

The same diagram, next to the Conditioning routine, is in
[routines.md](routines.md).

How the existing pieces line up with the states:

| State | Exists today | Missing |
|---|---|---|
| FindRows | `scan_frame_data_grab`, `CuoxRowDetector` (bands with centre and edges, used offline by `cuox-finder`) | pixel → stage coordinates, choosing a point away from earlier dips |
| Dip | `SpmController::tip_shaper` and the `TipShape` action (Nanonis Tip Shaper: feedback off, Z by `tip_lift_m`, bias, retract, restore) | a pickup preset: depth, bias, timing |
| Image | scan handles | a scan-and-analyze step in a routine |
| Classify | for termination, `CuoxRowDetector` docs already name the signal: Cu tip images the bands dark and featureless, an O tip as a textured checkerboard; for symmetry, nothing | a classifier with the three classes, or a texture score plus a symmetry verdict on the checkerboard |
| Fingerprint | nothing | what the fingerprint is, a reference to compare against, a threshold |

What this changes structurally:

- Everything after `Conditioning` needs **images**, not just one Δf value.
  Today's runner never scans for evaluation, only during the stability
  sweep. Each image state is scan → analyzer → decision. The `Analyzer`
  trait already has that shape and stays free of hardware.
- One image after the dip answers both questions in `Classify`: *is there
  a checkerboard* and *does it look right*. Checks A and B in
  [image-checks.md](image-checks.md) are those two questions.
- For symmetry, co-tip-net's `SYMMETRY_PLAN.md` found that the inertia
  ratio and rotational autocorrelation do not separate good from bad CO
  tips. On the CuOx checkerboard a hand-made metric may do better, since
  the lattice is periodic: a doubled or tilted apex shows up as ghost
  spots or an anisotropic spot shape against a known lattice. Otherwise
  this is where a classifier goes.
- The single runner becomes a sequence of routines (Conditioning →
  CuOx pickup), each with its own outcome type. The harness
  (`run_routine`, cleanup) already works per routine.

The options for the two image checks, with a first pipeline for each, are
listed in [image-checks.md](image-checks.md).

### Open questions

1. Dip parameters: fixed depth and bias, or a strategy that goes deeper
   with each failed attempt, like the pulse strategies?
2. Where on the row: band centre or edge? And how far from earlier dip
   marks?
3. Does the dip itself reshape the apex enough that Conditioning first is
   wasted, or is a sharp metal tip a precondition for a clean pickup?
4. Do we only check the tip after the pickup ("still sharp"), or also
   gate the dip on an image of the Cu tip?
5. On a bad shape: can the O be dropped (pulse over clean Cu) and the dip
   retried, or is it always back to Conditioning?
6. Budgets: does the pickup share the cycle and time budget with
   conditioning, or get its own?
