# Tip preparation routines

Every routine of the tip preparation in one place, each as a state
machine. The background behind them is in [extended.md](extended.md) (the
pulse cycle as a sequence, open questions), [image-checks.md](image-checks.md)
(options for the image checks) and [hackathon.md](hackathon.md).

Colours used in every diagram:

- **Green:** exists in rusty-tip.
- **Amber:** building blocks exist, not wired.
- **Red:** does not exist yet.

## Overview

The run is a chain of routines. "Sharp and stable" from Conditioning is the
precondition for the pickup, not the end of the run.

```mermaid
stateDiagram-v2
    direction LR
    [*] --> Conditioning
    Conditioning --> CuOxPickup: sharp + stable
    Conditioning --> [*]: budget spent,<br/>error
    CuOxPickup --> Conditioning: tip damaged
    CuOxPickup --> [*]: O-terminated tip

    classDef done fill:#d4edda,stroke:#2e7d32
    classDef missing fill:#f8d7da,stroke:#b71c1c
    class Conditioning done
    class CuOxPickup missing
```

## 1. Conditioning

Pulse the tip until Δf sits in the sharp window and stays there. This is
`TipPrep` as it runs today; there is no state enum in the code, so the
states follow the control flow in `src/tip_prep/runner.rs` and the
`PhaseEvent`s in `src/tip_prep/events.rs`.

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

### 1.1 Stable read

Every "Read Δf" above is `read_stable`, which has failure paths of its own:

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

## 2. CuOx pickup

Draft. The sample is Cu(110) with CuOx added-row stripes. The goal is a
single O atom on the apex, picked up by dipping into an oxide row, on a tip
that is still sharp and symmetric afterwards.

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

What the states do:

- **Conditioning** is routine 1.
- **FindRows** runs `CuoxRowDetector` on an overview scan and picks a dip
  point on a band. With no band it takes a coarse step to a new area.
- **Dip** moves the tip over that point and runs the Tip Shaper. The Δf
  shift between before and after the dip says whether anything happened at
  the apex: inside the range nothing did, so dip again.
- **Image** moves off the dip point and rescans. A mean Δf out of range
  means the dip damaged the tip; a frame without a CuOx row is rescanned.
- **Classify** sorts the image into three classes: O-terminated and
  symmetric, metal and symmetric (pickup missed, dip again), bad or
  asymmetric (recondition).
- **Fingerprint** checks the tip against a reference fingerprint in a real
  run. A test run records the fingerprint instead.

Open: `Dip → Dip` and `FindRows → FindRows` loop until they succeed. Both
need a retry budget, as Conditioning has.
