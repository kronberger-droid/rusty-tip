# Automated O-terminated Cu tips: brief for the hackathon and expert talks

**End goal:** an unattended routine that turns a blunt Cu tip into a sharp,
symmetric, single-O-terminated tip on Cu(110) with CuOx stripes.

**Hackathon (3 days), one of these by the end:**

- **A.** A trained model for the image checks, validated on real post-dip
  frames.
- **B.** At least a routine that runs the dips and logs every frame pair
  with its outcome, so a model can be trained afterwards. The model
  architecture must be validated by then, so the data only needs collecting.

Details: [extended.md](extended.md) (full state machine and sequence),
[image-checks.md](image-checks.md) (all options for the two checks).

## The routine

Green: exists in rusty-tip. Amber: building blocks exist, not wired.
Red: does not exist yet.

```mermaid
stateDiagram-v2
    direction TB
    [*] --> Conditioning
    Conditioning: Conditioning<br/>(today's routine, part 1)
    Conditioning --> FindRows: sharp + stable
    Conditioning --> Cleanup: budget / error

    FindRows: FindRows<br/>overview scan,<br/>CuoxRowDetector → bands,<br/>pick dip point on a band
    FindRows --> Dip: band found
    FindRows --> FindRows: no band → coarse step, new area

    Dip: Dip<br/>set_position over the row,<br/>tip_shaper: feedback off,<br/>Z down by depth, retract
    Dip --> Image

    Image: Image<br/>rescan the same frame
    Image --> VerifyTermination

    VerifyTermination: VerifyTermination<br/>bands featureless → checkerboard?<br/>(+ Δf / current change)
    VerifyTermination --> ShapeCheck: O on apex
    VerifyTermination --> Dip: unchanged, attempts left<br/>(new point, maybe deeper)
    VerifyTermination --> FindRows: attempts used up

    ShapeCheck: ShapeCheck<br/>same image: checkerboard round,<br/>single, not smeared
    ShapeCheck --> Done: sharp and symmetric
    ShapeCheck --> Conditioning: blunt, double, asymmetric,<br/>or Cu cluster picked up

    Done --> Cleanup
    Cleanup --> [*]

    classDef done fill:#d4edda,stroke:#2e7d32
    classDef partial fill:#fff3cd,stroke:#b8860b
    classDef missing fill:#f8d7da,stroke:#b71c1c
    class Conditioning,Cleanup done
    class FindRows,Dip,Image partial
    class VerifyTermination,ShapeCheck missing
```

| Step | Exists | Missing |
|---|---|---|
| Conditioning | full routine, Δf only | |
| FindRows | `scan_frame_data_grab`, `CuoxRowDetector` (offline only) | pixel → tip position, choice of dip point |
| Dip | `tip_shaper` / `TipShape` action | a pickup preset (depth, bias, timing) |
| Image | scan handles | a scan-and-analyze step in a routine |
| VerifyTermination | the signal is known: Cu tip images the bands featureless, O tip as a checkerboard | a score or model, a threshold |
| ShapeCheck | nothing | a criterion that experts agree on, then a score or model |

The two image checks are where machine learning is needed, and where the
experts decide what "right" means.

## Questions for AFM experts

These are the decisions that do not come from code. The answers pick
the options in [image-checks.md](image-checks.md).

**The pickup**

1. Dip into the added row or next to it? How deep, at what bias, how
   fast? Is there a recipe you trust, and how often does it work?
2. Does the dip reshape the apex anyway? If so, is conditioning first
   worth the time, or only a rough pre-sharpening?
3. What goes wrong typically: nothing picked up, a Cu cluster, several
   O, a tip crash? How do you recognise each?

**Recognising the O termination**

4. Which channel and mode show it most reliably: STM current, Δf in
   constant height, or a Δf(z) spectrum over a known site?
5. Is the contrast change on the oxide rows (featureless to checkerboard)
   a safe criterion on its own, or does a changed metal tip give false
   positives?
6. Is there a Δf or current step at the moment of pickup worth logging?

**What a good tip is**

7. What do you check by eye before you accept an O tip? Which features
   tell you double, tilted, blunt?
8. Is one reference image of a good tip enough, or do good tips vary so
   much that we need several?
9. Is there a quick force-spectroscopy test (e.g. Δf(z) over Cu and over
   O) that separates good from bad more clearly than an image?

**Data and labels**

10. Are there archived frames (`.sxm`) from past CuOx tip preparations,
    ideally with a note of what the tip was? That would be the first
    training set.
11. Would you label frames in the hackathon, and with which labels? A
    proposal: termination *Cu / O / other / changed*; shape *good /
    double / blunt / tilted / cluster / unstable*.
12. How long may one check take? This sets the frame size and whether a
    line-wise early decision matters.

## Machine-learning directions to settle

- **Hand-made metrics first, model second.** Both checks have a cheap
  first pipeline that needs no training: texture and FFT lattice-peak
  strength before vs after the dip for the termination, and lattice-
  averaged unit cells (ghost peaks, elongation) for the shape. They work
  from the first frame and produce the labels a model needs. Details and
  alternatives in [image-checks.md](image-checks.md).
- **Which architecture.** Candidates:
    - full-frame CNN (Gordon 2020 style);
    - patch CNN (co-tip-net, already trained on CO tips);
    - causal line-wise transformer (spm-transformer-rs), which decides
      while the frame is still being scanned.

  On Gordon's H:Si data the transformer matches the CNN on whole scans
  (0.93 mean AUROC) but did not follow a tip change inside a scan. A
  splice-training run on the cluster (job `1253040`) tests whether that
  was only the training data. Validating the architecture in the
  hackathon then means: does the same model learn CuOx labels from a few
  hundred frames?
- **Data-collection routine as the fallback deliverable.** Every dip logs
  the pre-dip frame, the dip parameters, the Δf before and after, the
  post-dip frame, the scores of the hand-made metrics and the operator's
  verdict. Even a day of dips gives a labelled set that matches the
  routine exactly.

## Hackathon plan

| | Goal | Done when |
|---|---|---|
| Before | splice results in; `Analyzer` step callable from a routine; a dip preset that works by hand; archived frames collected | a mock run goes Conditioning → Dip → Image |
| Day 1 | routine runs on the real instrument up to Image; experts label archived and new frames | first 20 to 30 labelled pre/post pairs |
| Day 2 | thresholds for the hand-made termination check; first shape criterion; logging of every dip | the routine decides VerifyTermination on its own, operator confirms |
| Day 3 | train and validate the chosen model on the collected frames, or keep collecting | **A** a validated model, or **B** a routine plus a dataset and a validated architecture |
