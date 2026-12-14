# Automated O-terminated Cu tips: brief for the hackathon and expert talks

**End goal:** an unattended routine that turns a blunt Cu tip into a sharp, symmetric, single-O-terminated tip on Cu(110) with CuOx stripes.

**Hackathon (3 days), one of these by the end:**

- **A.** A trained model for the image checks, validated on real post-dip frames.
- **B.** At least a routine that runs the dips and logs every frame pair with its outcome, so a model can be trained afterwards.
  The model architecture must be validated by then, so the data only needs collecting.

> **Plan, not built.** See [o-tip-pickup.md](o-tip-pickup.md) for the routine in full.

Details: [o-tip-pickup.md](o-tip-pickup.md) (the routine, what exists, open questions), [image-checks.md](image-checks.md) (all options for the two checks), [how tip preparation works](../tip-prep/algorithm.md) (the conditioning stage as it runs today).

## The routine

Green: exists in rusty-tip.
Amber: building blocks exist, not wired.
Red: does not exist yet.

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
    Dip --> Dip: Δf shift<br/>in range & dip deeper

    Image: Image<br/>move off dip point,<br/>rescan frame
    Image --> Classify: mean Δf in range
    Image --> Conditioning: mean Δf out of range
    Image --> Image: no CuOx row,<br/>rescan

    Classify: Classify<br/>termination + symmetry
    Classify --> Fingerprint: O-terminated
    Classify --> Dip: metal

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

| Step | Exists | Missing |
|---|---|---|
| Conditioning | full routine, Δf only | |
| FindRows | `scan_frame_data_grab`, `CuoxRowDetector` (offline only) | pixel → tip position, choice of dip point |
| Dip | `tip_shaper` / `TipShape` action | a pickup preset (depth, bias, timing) |
| Image | scan handles | a scan-and-analyze step in a routine |
| Classify | termination: the signal is known, Cu tip images the bands featureless, O tip as a checkerboard; shape is left to the fingerprint | a score or model that says whether a fingerprint is worth taking, see [Labels from the fingerprint](#labels-from-the-fingerprint) |
| Fingerprint | nothing | what the fingerprint is, a reference, a threshold |

Classify is where machine learning is needed, and where the experts decide what "right" means.

## Labels from the fingerprint

The image model only answers one question: is it worth taking a fingerprint here?
The fingerprint decides whether the tip is good, and its verdict becomes the label of the image taken before it.
Nobody labels images by hand.

Rules the data collection has to follow, since they cannot be repaired afterwards:

- **Fingerprint every tip while collecting, also the ones that look like metal.**
  If the model or the operator already filters, the set never shows which good tips were thrown away.
  Once the gate is in use, still fingerprint a random share of the tips it rejects (10 to 20 %) and log that they were random.
- **Store the raw fingerprint, not only fine / not fine.**
  What counts as fine will change, and with the raw data old images can be labelled again.
- **Keep the pre-dip frame with every post-dip frame.**
  The pair shows what the dip changed, which the post-dip frame alone does not.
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

## What the tip degradation challenge can teach this routine

The hackathon prescribes its challenges, so the plan is to enter 3.10, SPM tip degradation detection, with the causal model of spm-transformer-rs.
The task: lines of an AFM scan arrive one by one, and the model has to flag the line where the tip degraded and say how.
Its data comes from a simulator that is part of the package, so labelled scans are nearly free there and scarce here.

**The shared question is whether the tip changed compared with a moment ago.**
In the challenge the reference is the earlier part of the same scan.
Here it is the pre-dip frame: feed its lines first, then the post-dip lines, and the dip is a change at a known line.
No change means still metal, so dip again.

| Question to answer in the challenge | What it decides here |
|---|---|
| How does the score grow with the number of training scans (50, 150, 500, 5000)? | A first idea of how many dips a trained model needs, and whether hand-made metrics have to carry the first weeks |
| Does attention over earlier lines beat a causal convolution? | Which model gets the pre-dip and post-dip lines |
| Does the model still work on a surface type left out of training? | Whether comparing with a reference makes it independent of the surface |
| Does training on simulated changes help on the real H:Si tip changes? | Whether simulation is worth building for CuOx |
| How many lines until the model is sure, at 5 % false alarms? | Whether the rescan can stop early |

The third and fourth need runs the challenge does not ask for, and are the ones worth most here.

What carries over as code:

- A line encoder that keeps the full width, the heights in nm and both scan directions.
- The scoring: set the threshold at a fixed false-alarm rate, then count a miss as a full-length delay.
- A per-line output for "has changed" next to the kind of change.

What does not carry over:

- **The trained weights.** The challenge has 1 or 5 nm per pixel and a purely geometric tip; the O contrast is electronic and at atomic scale.
- **The termination itself.** Nothing in the challenge resembles Cu against O.
- **Any claim about real tips.** Even its experimental surfaces are scanned with a simulated tip.

## Questions for AFM experts

These are the decisions that do not come from code.
The answers pick the options in [image-checks.md](image-checks.md).

**The pickup**

1. Dip into the added row or next to it?
   How deep, at what bias, how fast?
   Is there a recipe you trust, and how often does it work?
2. Does the dip reshape the apex anyway?
   If so, is conditioning first worth the time, or only a rough pre-sharpening?
3. What goes wrong typically: nothing picked up, a Cu cluster, several O, a tip crash?
   How do you recognise each?

**Recognising the O termination**

4. Which channel and mode show it most reliably: STM current, Δf in constant height, or a Δf(z) spectrum over a known site?
5. Is the contrast change on the oxide rows (featureless to checkerboard) a safe criterion on its own, or does a changed metal tip give false positives?
6. Is there a Δf or current step at the moment of pickup worth logging?

**What a good tip is**

7. What do you check by eye before you accept an O tip?
   Which features tell you double, tilted, blunt?
8. Is one reference image of a good tip enough, or do good tips vary so much that we need several?
9. Is there a quick force-spectroscopy test (e.g. Δf(z) over Cu and over O) that separates good from bad more clearly than an image?

**Data and labels**

10. Are there archived frames (`.sxm`) from past CuOx tip preparations, ideally with a note of what the tip was?
    That would be the first training set.
11. Would you label frames in the hackathon, and with which labels?
    A proposal: termination *Cu / O / other / changed*; shape *good / double / blunt / tilted / cluster / unstable*.
12. How long may one check take?
    This sets the frame size and whether a line-wise early decision matters.

## Machine-learning directions to settle

- **Hand-made metrics first, model second.** Both checks have a cheap first pipeline that needs no training: texture and FFT lattice-peak strength before vs after the dip for the termination, and lattice- averaged unit cells (ghost peaks, elongation) for the shape.
  They work from the first frame and produce the labels a model needs.
  Details and alternatives in [image-checks.md](image-checks.md).
- **Which architecture.** Candidates:
    - full-frame CNN (Gordon 2020 style);
    - patch CNN (co-tip-net, already trained on CO tips);
    - causal line-wise transformer (spm-transformer-rs), which decides while the frame is still being scanned.

  On Gordon's H:Si data the transformer matches the CNN on whole scans (0.93 mean AUROC).
  Trained on spliced scans with a label per line, it also follows a change inside a scan: 32 lines after a class change it has the new class right 0.66 of the time, against 0.26 without splices and a ceiling of 0.72, for 0.02 AUROC on whole scans (spm-transformer-rs `docs/RESEARCH.md` 3.12).
  Splices are not real tip changes yet; the file's real tip-change images are the next check.
  Validating the architecture in the hackathon then means: does the same model learn CuOx labels from a few hundred frames?
- **Data-collection routine as the fallback deliverable.** Every dip logs the pre-dip frame, the dip parameters, the Δf before and after, the post-dip frame, the scores of the hand-made metrics and the operator's verdict.
  Even a day of dips gives a labelled set that matches the routine exactly.

## Hackathon plan

| | Goal | Done when |
|---|---|---|
| Before | causal model checked on the real tip-change images; `Analyzer` step callable from a routine; a dip preset that works by hand; archived frames collected | a mock run goes Conditioning → Dip → Image |
| Day 1 | routine runs on the real instrument up to Image; experts label archived and new frames | first 20 to 30 labelled pre/post pairs |
| Day 2 | thresholds for the hand-made termination check; first shape criterion; logging of every dip | the routine classifies on its own, operator confirms |
| Day 3 | train and validate the chosen model on the collected frames, or keep collecting | **A** a validated model, or **B** a routine plus a dataset and a validated architecture |
