# Plan: an O-terminated tip by dipping into the CuOx rows

> **Plan, not built.** Pages in `docs/plans/` describe work in progress.
> What rusty-tip does today is in the rest of `docs/`.

The sample is Cu(110) with CuOx added-row stripes. The goal is a tip with a
single O atom on the apex, picked up by dipping into an oxide row and then
confirmed to be still sharp and symmetric. Today's tip preparation
([how it works](../tip-prep/algorithm.md)) becomes the first stage:
"sharp and stable" is the precondition for the dip, not the end of the run.

Related: [image-checks.md](image-checks.md) lists the options for judging
the post-dip image, [hackathon.md](hackathon.md) is the brief for the
hackathon on this.

## The routine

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

- **Conditioning** is today's tip preparation.
- **FindRows** runs `CuoxRowDetector` ([cuox-finder](../cuox-finder.md)) on
  an overview scan and picks a dip point on a band. With no band it takes a
  coarse step to a new area.
- **Dip** moves the tip over that point (`set_position`) and runs the Tip
  Shaper: feedback off, Z down by the dip depth, retract. A Δf shift inside
  the range means nothing happened at the apex, so it dips again.
- **Image** moves off the dip point and rescans. A mean Δf out of range
  means the dip damaged the tip; a frame without a CuOx row is rescanned.
- **Classify** judges that image in one step, for termination and
  symmetry, into three classes: O-terminated and symmetric, metal and
  symmetric (pickup missed, dip again), bad or asymmetric (recondition).
  *Bad* covers blunt, double, tilted or a picked-up Cu cluster.
- **Fingerprint** checks the tip against a reference fingerprint in a real
  run. A test run records the fingerprint instead.

## What exists and what is missing

| State | Exists today | Missing |
|---|---|---|
| FindRows | `scan_frame_data_grab`, `CuoxRowDetector` (bands with centre and edges, used offline by `cuox-finder`) | pixel → stage coordinates, choosing a point away from earlier dips |
| Dip | `SpmController::tip_shaper` and the `TipShape` action (Nanonis Tip Shaper: feedback off, Z by `tip_lift_m`, bias, retract, restore) | a pickup preset: depth, bias, timing |
| Image | scan handles | a scan-and-analyze step in a routine |
| Classify | for termination, the signal is known: a Cu tip images the bands dark and featureless, an O tip as a textured checkerboard; for symmetry, nothing | a classifier with the three classes, or a texture score plus a symmetry verdict on the checkerboard |
| Fingerprint | nothing | what the fingerprint is, a reference to compare against, a threshold |

## What this changes structurally

- Everything after Conditioning needs **images**, not just one Δf value.
  Today's runner never scans for evaluation, only during the stability
  sweep. Each image state is scan → analyzer → decision. The `Analyzer`
  trait already has that shape and stays free of hardware.
- One image after the dip answers both questions in Classify: *is there a
  checkerboard* and *does it look right*. Checks A and B in
  [image-checks.md](image-checks.md) are those two questions.
- For symmetry, co-tip-net's `SYMMETRY_PLAN.md` found that the inertia
  ratio and rotational autocorrelation do not separate good from bad CO
  tips. On the CuOx checkerboard a hand-made metric may do better, since
  the lattice is periodic: a doubled or tilted apex shows up as ghost spots
  or an anisotropic spot shape against a known lattice. Otherwise this is
  where a classifier goes.
- The single runner becomes a sequence of routines (Conditioning → CuOx
  pickup), each with its own outcome type. The
  [routine harness](../library.md#the-routine-harness) already works per
  routine.

## Open questions

1. Dip parameters: fixed depth and bias, or a strategy that goes deeper
   with each failed attempt, like the pulse strategies?
2. Where on the row: band centre or edge? And how far from earlier dip
   marks?
3. Does the dip itself reshape the apex enough that Conditioning first is
   wasted, or is a sharp metal tip a precondition for a clean pickup?
4. Do we only check the tip after the pickup ("still sharp"), or also gate
   the dip on an image of the Cu tip?
5. On a bad shape: can the O be dropped (pulse over clean Cu) and the dip
   retried, or is it always back to Conditioning?
6. Budgets: does the pickup share the cycle and time budget with
   conditioning, or get its own? `Dip → Dip` and `FindRows → FindRows`
   need a retry limit either way.
7. What is the fingerprint: an image, a Δf(z) curve, a set of scores? And
   what counts as a match?
