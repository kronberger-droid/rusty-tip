# Plan: the O-tip automation, in what order and by whom

> **Partly built.** Agreed on 2026-12-16.
> The routine itself is in [o-tip-pickup.md](o-tip-pickup.md); where the two differ, this page is newer.

The goal is the whole chain unattended, first on the mock: tip preparation, pickup, a check on a scan, and a close-up of the result.
Labels come afterwards, by hand: a good fingerprint is one with good resolution.

## Decisions

**Contact.**
A frequency shift within 2 % of the PLL's limit, or a frozen one, is the tip in contact.
The tip moves to a new site; after three contacts in a row it backs off a few nanometres, pulses, and the run goes on until its budget ends.
One config switch turns the guard off.
Built: see [how tip preparation works](../tip-prep/algorithm.md#contact).

**Dip.**
From the height the loop holds at -0.2 V and 100 pA, the tip goes 300 pm away from the surface and then 700 pm toward it, which is 400 pm past the start.
Every miss goes 100 pm deeper, up to a limit.
All of it is configurable.

**Going on after a dip.**
The routine goes on when there is no contact, the dip changed the frequency shift, and its mean during the scan after is in range.
One in five tips rejected for another reason than contact still gets its close-up, so the set has bad examples.

**Close-up.**
The frame is laid onto a band of the scan after the dip, clear of the marks of the dips: lines across the rows, a fixed height along them, and as wide as the band and 2 nm of bare Cu to either side.
That much is built, and the pickup logs the frame.
The loop is off, and the tip moves nearer every few lines until the oxygen repels it: the profiles across the rows on the oxygen and on the copper lines then turn against each other, and their correlation stays below zero for a full period of 0.361 nm.
A jump of the frequency shift on the bare Cu at a constant height ends it too, since then the tip has changed.
Both are built, in `src/analyzer/fingerprint.rs`.
The second needs 12 lines at one height to tell a jump from a step, so the steps have to be farther apart than that.
A step shifts all lines after it by more than the atoms do, so the first gives every height an offset of its own, for up to five heights in two periods.
The mock can be scanned this way: a step of 20 pm after every period, 320 pm in 16 periods, ends in the right stop for an O tip and a Cu tip.
A tip that changes is seen only from nine lines after a step to three before the next, which is half of the lines: open, see `tests/mock_fingerprint.rs`.
A step sent at the end of a line arrives in the first pixels of the next one, as tried on the Nanonis demo.
A largest approach and a limit on the frequency shift of the bare Cu end it as well, since a Cu tip may never get there.
Built as `fingerprint::take`: the loop is let go over the bare Cu in the corner the scan starts in, and the tip steps 20 pm nearer after every period, but only while the band is in sight.
The first four periods go by before it is, so 320 pm need a frame of 23 periods, 8.3 nm along the rows.
It has to run right after the check scan with the tip still landed: a frame placed on that scan does not survive a withdraw.
The pickup takes it: a tip the oxygen repelled passes as an O tip, a metal tip dips again in a new area without tip prep, and a tip that changed is scanned again and gets another fingerprint.
A tip that reaches 320 pm with its lines growing apart is left undecided, since calling it metal would dip its oxygen away.
Such a tip, and one with no place for its fingerprint, is left as it is and the job is finished, unverified (Martin, 2026-12-21).
The limit of 0.9 on how alike the lines still are was read off 80 runs of the mock, whose image with the loop off is invented, so it is a guess for the instrument.
On 160 other O tips of the mock, 131 are repelled, 23 left undecided, 2 pass for metal and 4 for a tip that changed; of 160 metal tips 158 are told as metal, one is left undecided and one passes for a tip that changed.
The bias is 0 V while the loop is off.
One end of every band is kept free of dips for the close-up.
The spots to dip at are as many as the bands have room for: each has a circle around its dips and their marks, and no two overlap (Martin, 2026-12-21).
A second fingerprint goes elsewhere if the band has room, which it has beside the first dips of a spot and not beside all five.
Open: a routine that finds the bias the least current flows at.
Every line is stored with its height.
A multi-pass version with a fixed offset may follow.

**Line classifier.**
On hold until there are labels: the pickup does not use one, and collects both kinds of tip.
What follows is the plan for then.
After every scan line it scores the tip, with the lines from before the dip in memory.
The classifier names its labels and the channels it needs; the routine names the label it goes by and the threshold.
The pickup needs one label, is this an O tip, and others can follow without a new interface.
It runs in a process of its own, so a simple score and a trained model can be swapped.
The transformer of spm-transformer-rs is used if it beats the simple score on the labelled frames, split by session.

**Rules.**
Every command that could cost the tip is checked against the machine's state before it is sent.
An unknown fact counts as unsafe, and a withdraw is always allowed.
A refused command ends the routine, and the tip withdraws.
The one exception is a pulse or a dip refused since the tip seems to be in contact: that counts as contact, which does not end a run.
The first rules:

- no pulse and no dip while contact is suspected
- no dip and no Z move nearer than the dip limit
- no sideways coarse steps unless withdrawn
- no bias, pulse or setpoint outside `Limits`, where the bias limit may depend on what the Z loop regulates on
- no switching the loop off while the tip may be in contact

The rules bound what is sent; they cannot promise that the tip survives.

**Preconditions.**
A routine lists what it needs, and that is checked before it starts.
Tip preparation needs the PLL on, not its shift off the limit: getting out of contact is part of what it does.
A tip it finishes with is known to be sharp, until something is done to it, it touches the surface, or the job ends.
When only a sharp tip is missing, the job joining the routines runs tip preparation; anything else ends the run.

**Two routines.**
Tip preparation and pickup stay separate, and a job joins them.
Built: `o-tip` makes one tip and ends, in `src/o_tip/`.
Built: with `o_tip.tips` above 1 a loop goes around it. A finished tip has its fingerprint in the log, the first pulse of the next tip preparation takes it away, and the next one starts in a new area. The last tip stays.
The areas all lie one way, by `pickup.area_steps`, so many tips walk far: open.

## Order

The shared types come first: `machine_state`, and `z_position`, `set_z_position` and `pll_limit_hz` on the controller.
Then four parts that can go on side by side:

| Part | What | Touches |
|---|---|---|
| A | PLL guard in tip prep, and the rules enforced on every routine | `tip_prep/`, `routine/`, `control/limits.rs` |
| B | Mock with Cu and O images that change after a dip, and replay of frames from a local folder | `mock_controller` |
| C (on hold) | Simple score per line, and the process boundary | new, on top of `line_reader` |
| D (on hold) | Search for Cu frames, then simple score against transformer | spm-transformer-rs, no code here |

Then the pickup routine with its close-up, which needs A and B, and last the job that joins it to tip preparation.

Safe Tip during the run and a lower landing setpoint are config options, off until tried on the instrument.

## To check on the instrument

- Which way Z counts.
  Assumed: + is away from the surface and - toward it, as the mock and the Nanonis demo have it, with a config option for a machine that differs.
  The lab notes of October say the opposite, so watch Z in the first approach: the step home (50 nm) has to retract.
  The dip depth, the step home and backing off from contact go by that option.
- Why Safe Tip trips when landing at 100 pA.

Frames from the lab stay out of this repository, which is public.
