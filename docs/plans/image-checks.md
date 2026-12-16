# Image checks after the O pickup: options

> **Plan, not built.**

Two checks on the rescan after the dip ([o-tip-pickup.md](o-tip-pickup.md)):

- Check A, termination: is there an O atom on the apex now?
- Check B, shape: is the O-terminated tip still single, sharp and symmetric?

The routine's `Classify` step only needs check A, as a quick gate before the fingerprint.
The fingerprint judges the shape, so the options for check B are for later, if fingerprints cost too much time on badly shaped tips.
A single classifier can also learn both at once.

Facts the options lean on:

- `CuoxRowDetector` (rusty-tip `src/analyzer/cuox_rows.rs`) finds the bands with either tip.
  So the band mask is available before either check runs, and Check A reduces to "what is inside the mask".
- The known sign of the termination is the profile across the rows, against the bare Cu beside the band ([Conti et al. 2026](https://doi.org/10.1021/acsnano.5c19629), Figure S8).
  A Cu tip shows a flat, dark trough, an O tip rows whose tops come close to the bare Cu, and a CO tip shows the whole band brighter than the Cu.
  As a number: the corrugation across the rows over the depth of the troughs, near 0 for a blunt Cu tip and near 1 for an O tip.
- On the labelled frames that number is higher for O tips, but the sharpest Cu tips reach into their range.
  Only four Cu frames could be used, so this needs more labels.
  The corrugation along the rows relative to across them did not separate the two.
- The added-row phase is periodic with a fixed lattice.
  Unlike CO tips judged on random molecules or defects, every image has a known reference: expected Bragg peak positions and a unit cell that repeats hundreds of times per frame.
- The same frame was scanned before the dip with the metal tip.
  A before/after pair of the same area is free.
- co-tip-net `SYMMETRY_PLAN.md`: inertia eigenvalue ratio and rotational autocorrelation did not separate good from bad CO tips on single 16x16 patches; the classes interleave completely.
  The conclusion there was that tip quality sits in local intensity structure (peak sharpness, ring contrast, falloff), not in global geometric symmetry.
- spm-transformer-rs `RESEARCH.md` 3.10 to 3.12: on Gordon's H:Si data a causal line model reaches 0.86 AUROC after 16 of 128 lines and 0.93 at the end, against 0.93 for a CNN.
  Trained on whole scans it does not follow a tip change inside a scan.
  Trained on spliced scans it does: 32 lines after the change it has the new class right 0.66 of the time, against a ceiling of 0.72.
  Splices are not real tip changes; that test is still open.
  Trained only on that one surface.
- Labelled post-dip CuOx frames exist, but few from a Cu tip to compare them with.
  They stay out of this repository.
  No trained O or Cu classifier exists yet (co-tip-net README, open items).

Citations: only items of the Zotero collection "Line-wise tip-state classification" (6ZX5TQQG, 58 items, checked against Zotero on 2026-12-10).
Most of them were read at abstract level only (spm-transformer-rs `docs/RESEARCH.md` section 5).
Wiesener 2024, Ceddia 2024 and Gross 2009 are cited in the report but live in a different collection, so they are not used here.
"[none in collection]" marks an approach with no paper in the collection.

Effort: S is a day or two on top of existing code, M a week or needs a modest labelled set, L needs a new dataset, a new model or both.

## 1. Check A: termination

| Option | What it measures, how | Input | Labels / training | Strengths | Risks, failure modes | Effort | Reuse |
|---|---|---|---|---|---|---|---|
| **Physical scalars** | | | | | | | |
| Δf step across the dip | Δf at setpoint before vs after (read_stable at the same or a nearby site) | Δf | threshold from a few logged pickups | no scan needed; free; already measured by the routine | sign and size of an O-induced step unknown; a Cu cluster or blunting also moves Δf; drift | S | `read_stable`, tip_prep events |
| Z / current trace during the dip | jump in I(t) or retract Z at contact, from the Tip Shaper run | current, Z time series | threshold | flags "something attached or lost" at the moment it happens | Tip Shaper may not stream I(t); contact signals are dominated by the indentation itself | S-M | `TipShape` action |
| Apparent height over the band | mean Z inside the band mask relative to clean Cu, before vs after | full image + mask | threshold | one number; physically motivated (O tip changes band contrast) | contrast depends on bias and setpoint; a tip change alone also shifts it | S | `CuoxRowDetector` bands |
| **Hand-made image metrics** | | | | | | | |
| Texture / local variance in bands | mean local variance inside band mask vs outside | full image + mask | threshold on a few frames | directly encodes the documented signal; cheap | noise and scan artefacts add variance; needs level/line-flatten first | S | `build_score_map` (local variance) in cuox_rows |
| FFT peak strength at the lattice | power at expected Bragg peaks of the added-row lattice inside the bands, over local background | full image or band windows | lattice vectors measured once | uses the known lattice; robust to noise since peaks integrate the whole band; a ratio, so contrast-scale free | lattice must be resolvable at the scan's pixel size; drift smears peaks; peaks can also come from the Cu substrate if the Cu tip already resolves it | S-M | none (FFT crate); Narasimha 2024 uses Fourier peak intensity as image quality, Cheng 2026 a Bragg-peak contrast, Li 2026 a Fourier view as model input |
| Lattice match | fit measured peak positions to the expected lattice (spacing, angle vs the band direction from the detector) | full image | reference lattice | rejects periodic noise or line artefacts that a plain peak score would count | needs calibrated pixel size; piezo creep distorts | S | `detect_angle` for band direction |
| Autocorrelation peaks | height of the autocorrelation at the lattice vectors, band region only | band patches | none / threshold | same information as FFT peaks, easier to reason about in real space | sensitive to band width (few periods across a narrow band) | S | none |
| Template matching | normalised cross-correlation against a reference checkerboard (a good O-tip unit cell, or the averaged cell of one good frame) | band patches | one reference image | Barker 2024 matches a trained classifier this way from one reference; no training set | reference must match bias, scale and orientation; an O tip with a slightly different contrast may score low | S-M | none |
| Line-profile period | per scan line crossing a band, FFT of the detrended line at the along-row period | lines | threshold | works on single lines, so it can stop the rescan early | lines at an angle to the rows see a projected period; single lines are noisy | S | spm-transformer-rs per-line ideas (RESEARCH.md 4.3 item 1) |
| **Comparison with the pre-dip frame** | | | | | | | |
| Contrast ratio after/before | any of the texture or FFT scores above, after divided by before, same frame | two full images | threshold | cancels surface-specific contrast and the band layout; the strongest control available | the dip leaves a mark in the frame; drift between scans needs registration | S | `CuoxRowDetector` on both frames |
| Registered difference image | align by cross-correlation, subtract, score the residual inside bands | two full images | threshold | shows exactly where contrast changed; also shows the dip mark | registration fails if the tip change shifts the image or the lattice is the only feature | M | none |
| Forward/backward agreement | trace vs retrace residual, before vs after | both scan directions | threshold | flags an unstable apex (O hopping) that would pass the texture test | needs both channels saved; AFM precedents only (Kubo 2023, Liu 2026, Pan 2026) | S | none |
| **Learned models** | | | | | | | |
| Patch CNN (co-tip-net style) | 16x16 or larger patches from bands, P(O tip) | patches | few hundred labelled patches; fine-tune from CO weights with frozen conv | existing pipeline incl. D4 augmentation and freezing; tiny model | patch extractor targets point defects, not bands (open item in README); CO pretraining may not transfer to a periodic texture | M | co-tip-net train/classify, `extract` |
| Full-image classifier | small CNN on the whole frame or band crops, classes Cu / O / other | full image | 100s of labelled frames | sees band context and clean Cu together; Rashidi 2018, Alldritt 2022, Krull 2020 judge whole images | data hungry; surface-specific (Gordon 2019 retrains per surface) | L | rusty-tip PR #15 classifier boundary (npy + JSON), not in main |
| Line-wise causal model | spm-transformer-rs on the rescan lines, decision per line | lines | labelled CuOx scans with per-line labels | can abort the rescan after a fraction of the lines (0.86 AUROC at 16/128 lines on H:Si) | trained on H:Si only; follows a change mid-scan only when trained on splices (3.12); overkill if a per-line FFT score already works | L | spm-transformer-rs, `src/splice.rs` |
| One-class / anomaly model | fit only "good O tip" bands (e.g. autoencoder or Gaussian on features), flag outliers | patches or feature vector | good examples only | good examples are what an operator keeps anyway; no need to label every failure kind | does not say what went wrong; threshold choice is arbitrary without some bad examples | M | [none in collection] |
| Few-shot / embedding similarity | embed band patches, compare to a handful of reference O-tip and Cu-tip embeddings | patches | 1-10 per class | Kolev 2026 adapts a classifier to an unseen surface from one labelled example; matches the data we will have first | embedding must come from somewhere (pretrained on unrelated images, or self-supervised, He 2021) | M | co-tip-net conv layers as an embedding |
| Simulated training data | lattice model convolved with Cu-like (blurred, nearly flat bands) and O-like (sharp, contrast-inverting) tips, plus noise and artefacts | synthetic images | free | exact labels; covers rare failures | STM contrast with an O tip is electronic, not geometric; the sim-to-real gap is open (Villarrubia 1997 is geometric only); Kolev 2025, Zhao 2026, Kocur 2023, Millan-Solsona 2026, Tobin 2017 as precedents | M-L | none |
| Human in the loop | operator confirms the verdict in the GUI or log; every confirmation becomes a label | full image | operator time | safe from day one; builds the dataset the learned options need | slows unattended runs; labels drift between operators | S | event log, control server |

## 2. Check B: shape

| Option | What it measures, how | Input | Labels / training | Strengths | Risks, failure modes | Effort | Reuse |
|---|---|---|---|---|---|---|---|
| **Physical scalars** | | | | | | | |
| Δf level after pickup | Δf in or near the sharp window again after the dip | Δf | window from logs | same proxy as conditioning; catches a picked-up Cu cluster that blunts the apex | O on the apex shifts Δf by an unknown amount; says nothing about a double apex | S | `read_stable`, sharp window config |
| Δf / I stability over a short sweep | rerun the existing stability check on the O tip | Δf | none | reuses StabilityCheck; an O that hops fails it | the bias sweep may itself drop the O | S | StabilityCheck phase |
| **Hand-made image metrics** | | | | | | | |
| Unit-cell averaging, then shape metrics | lattice-average all unit cells in the bands (Bragg-filter or fold by lattice vectors), then measure spot moments, ellipticity, radial profile, Zernike on the averaged cell | full image | reference cell from one good frame | averaging hundreds of cells removes the noise that sank the same metrics on single CO patches; the cell shape is the tip shape convolved with a known motif | assumes the tip is constant over the frame; averages over mid-scan changes | M | `GridSpacing`, band angle from cuox_rows; `src/bin/symmetry.rs` metrics |
| Spot moments / ellipticity | second moments of individual or averaged spots, axis ratio and direction | patches around spots | threshold | a tilted or elongated apex shows as one preferred direction across the frame | single spots are noisy (co-tip-net result); the motif itself is anisotropic along vs across rows, so compare to a reference, not to a circle | S | `symmetry.rs` inertia ratio |
| Ghost spots via autocorrelation side peaks | autocorrelation peaks at vectors that are not lattice vectors | band region | threshold | a double apex images every feature twice at a fixed offset; on a periodic lattice that is a peak at a non-lattice vector | a ghost offset close to a lattice vector hides; needs enough periods | S-M | none |
| FFT modulation (double tip) | a double apex multiplies the spectrum by \|1 + a e^{ik·d}\|: Bragg peak intensities modulated relative to a reference, fringes in the background | full image | reference peak intensities | direct test for multiple apices against a known spectrum | peak ratios also change with bias and setpoint; needs a calibrated reference | M | FFT from Check A |
| Higher-order peak ratio (resolution) | intensity of second-order to first-order Bragg peaks | full image | threshold | blunt tip loses high orders first; scale-free; Narasimha 2024 and Cheng 2026 use peak intensity as quality | noise floor limits high orders at coarse pixel size | S | FFT from Check A |
| Radial profile / isotropy of the averaged cell | radial and 4+ directional profiles of the averaged spot | averaged cell | reference | candidates co-tip-net listed but never tried; better conditioned after averaging | same anisotropic-motif caveat | S | `SYMMETRY_PLAN.md` candidates |
| Template matching to a good O-tip cell | NCC of averaged cell (or band patches) to a reference from a known good tip | averaged cell | one reference | Barker 2024; separates good from merely textured | one reference may not cover every good tip | S | as Check A |
| Defect probe | isolated point defects or vacancies in the bands imaged as point sources, analysed like co-tip-net patches | patches around defects | as co-tip-net | closest to the CO-on-surface idea (Welker 2012, Hofmann 2014 read the apex from a known adsorbate) | needs a defect in the frame; detector does not yet reject rows | M | co-tip-net `extract`, classify |
| **Comparison with the pre-dip frame** | | | | | | | |
| Step-edge / feature width after vs before | width of step edges or band edges in both frames | two full images | threshold | a Cu cluster or blunting widens edges; the pre-dip tip is known sharp | the O tip changes the edge contrast too, not only the width | S | `CuoxRowDetector` band edges |
| **Deconvolution / tip reconstruction** | | | | | | | |
| Blind tip reconstruction | estimate the tip shape from the image by morphological erosion (Villarrubia 1997; a differentiable, noise-tolerant version in Matsunaga 2023) | full image | none | gives an explicit tip shape: single vs double, width, tilt | geometric only; STM contrast at atomic scale is electronic, so it reconstructs a meso-scale envelope at best; needs sharp features such as step edges | M | erosion is the dual of `RollingEllipsoid` dilation |
| Rolling-ellipsoid fit | fit ellipsoid semi-axes that best explain step-edge profiles | full image with steps | none | reuses existing code; gives a lateral width and asymmetry | answers "blunt or not", not "double or not"; needs steps in view | S-M | `RollingEllipsoid`, `vertical_clearance` |
| **Learned models** | | | | | | | |
| Patch CNN, good/bad O tip | co-tip-net fine-tuned on O-tip band or defect patches | patches | 100s of labelled good/bad | the CNN already beat hand metrics on CO; transfer learning path exists | label definition of "bad" (double, tilted, blunt, cluster) must be fixed first | M | co-tip-net |
| Full-image multi-class | classes sharp-single, double, blunt, tilted, cluster | full image | many labelled frames per class | gives the reason, which picks the recovery path | rare classes will have few examples | L | PR #15 boundary |
| Line-wise causal model | same model as Check A with tip-property labels (RESEARCH.md 4.2) | lines | per-line labels | can stop a bad rescan early and flag a mid-scan change (with a separate change detector, RESEARCH.md 4.3 item 3) | the same limits as for Check A | L | spm-transformer-rs |
| One-class on good O tips | fit features or averaged cells of accepted tips only | feature vector | good only | failure kinds are many and rare; good tips are what we collect | cannot name the failure | M | [none in collection] |
| Few-shot / embedding similarity | nearest reference among a handful of labelled good and bad cells | averaged cell | 1-10 per class | fits the first weeks of data | as Check A | M | Kolev 2026 |
| Simulated training data | convolve the lattice with synthetic apices: single, double at offset d, blunt, tilted, cluster | synthetic images | free | the shape failures are geometric, so the gap is smaller here than for Check A; exact labels for every failure kind | electronic contrast and the O tip's own lateral relaxation are not modelled | M | `RollingEllipsoid` for geometry; Kolev 2025, Zhao 2026, Kocur 2023 |
| Confidence on any learned verdict | ensemble plus temperature scaling, or conformal sets, to abstain | model outputs | held-out set | an abstain can route to a human instead of a wrong Conditioning restart | calibration fails off-distribution (Ovadia 2019) | S once a model exists | Lakshminarayanan 2016, Guo 2017, Angelopoulos 2021, Sensoy 2018 |
| Human in the loop | as Check A | full image | operator | as Check A | as Check A | S | event log |

## 3. Combinations and first pipelines

What combines well:

- Cheap gate, then a better check. Δf and the before/after contrast ratio cost nothing and catch the obvious cases (no change at all, or a large blunting step).
  Only frames that pass go to the image metrics, and only ambiguous ones to a classifier or a human.
- One FFT for both checks.
  The Fourier transform of the band region gives Check A (peak strength at the lattice) and Check B (higher-order ratio, peak modulation) in one pass.
- Unit-cell averaging as the shared front end for every shape metric.
  It is the step that makes moments, radial profiles and Zernike worth retrying after they failed on noisy single CO patches.
- Hand metrics as features for a small learned model.
  A logistic regression or tree on 5-10 physically named scores needs far fewer labels than a CNN and keeps the verdict explainable in the log.
- Per-line scores now, line-wise model later.
  A per-line FFT texture score gives early abort of the rescan without training; the causal model replaces it once per-line labels exist.
- Simulation for Check B pretraining, real frames for calibration and test.
- Human confirmation in every early run, logged as labels, so each option above can be scored offline on the same frames.

Recommended first pipeline for Check A:

1. Run `CuoxRowDetector` on the pre-dip and post-dip frames; skip if the band mask differs strongly (tip changed too much to compare).
2. Compute, inside the band mask, the local variance (existing score map) and the FFT power at the expected lattice peaks, for both frames.
3. Decide on the after/before ratio of these two scores, with a Δf step logged alongside but not yet used in the decision.
4. Log the frame pair and scores, and ask the operator to confirm in the early runs.

Reasons: a pickup should change the texture inside the bands, which a before/after ratio of variance and Fourier peaks measures.
Some Cu tips resolve the rows already, so the ratio has to be tried on real before/after pairs before a routine decides by it.
The lattice is known, so the FFT score has a fixed reference and needs no training.
The ratio cancels band layout, bias and setpoint.
Everything except the FFT already exists in cuox_rows.
A CNN is premature with so few labelled Cu frames.

Recommended first pipeline for Check B:

1. Gate on Δf back in or near the sharp window (catches a picked-up cluster).
2. From the Check A FFT: higher-order to first-order peak ratio (blunt) and Bragg intensity pattern against a stored good-tip reference (double).
3. Lattice-average the unit cells in the bands; on the averaged cell compute autocorrelation side peaks (ghost), second-moment axis ratio and direction (tilt), and NCC to a reference good-tip cell.
4. Accept only if all pass; log every score and the averaged cell image; operator confirms.

Reasons: co-tip-net showed that symmetry metrics on single noisy patches carry no signal, but that was without a reference and without averaging.
On CuOx both are available: a periodic lattice whose unit cell can be averaged hundreds of times, and a reference cell from one good tip.
A double apex has a clean signature on a periodic lattice (side peaks at non-lattice vectors), and blunting a clean one (loss of high orders).
The failure classes also map onto recovery paths in the state machine (drop the O and redip vs back to Conditioning), which a named metric gives for free and a binary classifier does not.

The learned options come second, trained on the frames these pipelines log.
Start with a small model on the hand features, then a patch or averaged-cell CNN fine-tuned from co-tip-net, then (if early abort matters) the line-wise model.

## 4. Open questions and data needed

- Labelled post-dip frames: none exist.
  For threshold setting on hand metrics, 20-30 pairs (pre and post) with a known outcome are probably enough; for a small classifier on hand features about 100; for a CNN several hundred, with the co-tip-net freeze modes cutting that down.
- Label set.
  Check A: Cu tip, O tip, other termination, tip changed (not comparable).
  Check B: single and sharp, double (with offset if visible), blunt, tilted, cluster, unstable during the scan.
  These are tip properties, as RESEARCH.md 4.2 asks for, not surface appearances.
- Who labels and how: the fingerprint, see [Labels from the fingerprint](o-tip-pickup.md#labels-from-the-fingerprint), with a GUI or log prompt after each run until the fingerprint is defined.
- Scan parameters that fix the reference: pixel size, frame size and bias for the rescan, so the lattice peaks are resolved and the reference spectrum and cell stay valid.
  Does the rescan need atomic resolution in the bands, or is a coarser frame enough for Check A?
- Does an O pickup produce a reproducible Δf or current step?
  Log it on every dip before using it.
- Is a good O-tip image reproducible enough for a single reference cell, or does contrast vary so much between good tips that a set of references is needed?
- Does the dip mark in the frame bias the before/after comparison, and should the rescan be a neighbouring frame instead?
- Should the rescan stop early on per-line scores, and how much time does that save against a full frame?
- Is the O tip stable under the rescan conditions, or does the rescan itself need to be gentler than the conditioning scans?
- Literature gaps: one-class and anomaly models have no paper in the collection; neither does a CuOx-specific termination check.
  Wiesener 2024 (chemically selective CuOx contrast) is in the other collection and should be read before fixing the Check A signal.
