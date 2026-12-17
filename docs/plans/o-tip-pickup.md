# Plan: an O-terminated tip by dipping into the CuOx rows

> **Partly built.** The routine up to the scan after the dip is in `src/pickup/`; the fingerprint is not.
> Pages in `docs/plans/` describe work in progress.

The sample is Cu(110) with CuOx added-row stripes.
What was decided since, and the order of work, is in [o-tip-automation.md](o-tip-automation.md).

The goal is a tip with a single O atom on the apex, picked up by dipping into an oxide row and then confirmed to be still sharp and symmetric.
Today's tip preparation ([how it works](../tip-prep/algorithm.md)) becomes the first stage: "sharp and stable" is the precondition for the dip, not the end of the run.

Related: [image-checks.md](image-checks.md) lists the options for judging the post-dip image, none of which the routine uses.

## The routine

```mermaid
stateDiagram-v2
    direction TB

    [*] --> Overview: tip sharp

    Overview: Overview<br/>scan, find bands
    Overview --> Dip: band found
    Overview --> Overview: none,<br/>move to new area

    Dip: Dip<br/>Δf, Tip Shaper, Δf
    Dip --> Dip: Δf unchanged,<br/>deeper, then next spot
    Dip --> Check: Δf changed

    Check: Check<br/>scan, mean Δf
    Check --> Fingerprint: in range

    Fingerprint: Fingerprint<br/>close-up, loop off
    Fingerprint --> [*]

    classDef done fill:#d4edda,stroke:#2e7d32
    classDef missing fill:#f8d7da,stroke:#b71c1c
    class Overview,Dip,Check done
    class Fingerprint missing
```

Green is built, red is not; until it is, a tip in range ends the run.
Not drawn: contact ends the run from any state, and so do a mean Δf out of range, no change at any spot and depth, and no band in any area.
All but the last say that the tip needs tip preparation next.

- **Overview** scans with the loop closed and asks a `RowFinder` for bands.
  `o-tip` uses `CuoxMaskFinder` ([cuox-finder](../cuox-finder.md)).
  The spots to dip at are the middles of the bands, then places nearer to their ends.
  Each has room for all its dips, on the band and clear of the other spots; a band too short for one is left out.
- **Dip** reads Δf twice at the spot with the loop closed, dips, and reads it twice again, the same way the stability check does.
  The gap between the two pairs is the change, so a single reading that is off does not pass for one.
  Without a change it goes deeper at the same spot, up to a limit, every time 1 nm further along the band: a dip that touched leaves a mark without rows.
  The stream during the dip is logged: a jump of Δf in it may show the pickup itself, but nothing is decided by it until there are real ones to look at.
- **Check** scans with the tip the dip made and takes the mean Δf.
  For a tip that passes, the place for its close-up is logged.
- **What kind of tip it is stays open.**
  Cu and O tips overlap in what they show, so the routine does not tell them apart and collects both for the labels.

What follows from what is one function without a controller, `next` in `src/pickup/machine.rs`.
`PickupConfig` has the numbers.

## Labels from the fingerprint

The image model only answers one question: is it worth taking a fingerprint here?
The fingerprint decides whether the tip is good, and its verdict becomes the label of the image taken before it.
Nobody has to label images by hand.
None of this has been tried yet.

Rules the data collection has to follow, since they cannot be repaired afterwards:

- **Fingerprint every tip while collecting, also the ones that look like metal.**
  If the model or the operator already filters, the set never shows which good tips were thrown away.
  Once the gate is in use, still fingerprint a random share of the tips it rejects (10 to 20 %) and log that they were random.
- **Store the raw fingerprint, not only fine / not fine.**
  What counts as fine will change, and with the raw data old images can be labelled again.
- **Keep the pre-dip frame with every post-dip frame.**
  The question is whether the tip changed, and the pre-dip frame is the reference for it.
  A line-wise model can take both in order, pre-dip lines first, with the dip as a change at a known line.
- **Log the whole dip:** its parameters, Δf before and after, the scores of any hand-made metric, and the operator's verdict if there is one.
- **Log the termination separately.**
  "Not fine" covers both a metal tip (dip again) and a damaged one (recondition), and the routine needs to know which.
- **Check that the fingerprint leaves the tip alone.**
  A short rescan afterwards on some tips is enough; if the tip changed, the label does not belong to the image.
- **Split training and test by tip, not by frame.**
  Frames of one tip between two dips are near copies, and splitting them across both sets makes any model look good.

The gate does not need to be accurate, only to save time.
With p the predicted chance of a good fingerprint, take one when p > t_f / t_g, where t_f is the time for one fingerprint and t_g the time to get the next good tip.
A fingerprint is probably much quicker than finding the next good tip, so the gate should let most tips through and only stop the clear failures.

In the diagram a test run ends after one fingerprint.
Collecting needs it to carry on with the next dip or with Conditioning.

## What this changes structurally

- A gate before the fingerprint would only need *is this an O tip*, check A in [image-checks.md](image-checks.md).
  Whether there is a checkerboard does not settle it, since some Cu tips show one too.
  *Does it look right*, check B, is left to the fingerprint, and worth adding only if fingerprints cost too much time on badly shaped tips.
- Should check B be needed, co-tip-net's `SYMMETRY_PLAN.md` found that the inertia ratio and rotational autocorrelation do not separate good from bad CO tips.
  On the CuOx checkerboard a hand-made metric may do better, since the lattice is periodic: a doubled or tilted apex shows up as ghost spots or an anisotropic spot shape against a known lattice.
  Otherwise this is where a classifier goes.
- The single runner becomes a sequence of routines (Conditioning → CuOx pickup), each with its own outcome type.
  The [routine harness](../library.md#the-routine-harness) already works per routine.

## Open questions

1. Does the dip itself reshape the apex enough that Conditioning first is wasted, or is a sharp metal tip a precondition for a clean pickup?
2. On a bad shape: can the O be dropped (pulse over clean Cu) and the dip retried, or is it always back to Conditioning?
3. What is the fingerprint: an image, a Δf(z) curve, a set of scores?
   And what counts as a match?
   When does the close-up stop?
4. How large is the change of Δf of a real pickup?
   0.4 Hz is a guess, and what a stable tip may change by in `configs/o_tip.toml`.
