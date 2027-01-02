# Transport refinement: coupled back tension and flutter cycles

This changes only the existing Back tension and Flutter mechanisms. No new
controls, no skew gradient, no new deck seed. The drum's calibrated waveform
and the receiver's AFC, color circuit and FM dropout model are unchanged.

- The line history now carries instantaneous back tension. Timing skew,
  tracking angle and entry/exit head spacing all use it. The former mean
  and asymmetric hunt envelope are retained, with part of the random
  wander exchanged for a supply-reel rotation component. The spacing
  calculation retains its existing maximum, so extreme settings don't
  introduce an unbounded loss of vertical sync.
- The capstan (4.75 mm), pinch roller (13 mm) and supply reel (39 to 15 mm
  effective radius, 19 µm tape) rotate according to accumulated tape travel.
  The longitudinal displacement enters the tracking servo as an increment,
  not as an independent post-servo jitter. A weak roller harmonic models
  non-roundness. Travel and the previous displacement are saved in the
  existing state snapshot. These dimensions, amplitudes and hunt weights
  are plausible calibration choices, not measurements of a specific deck.
- The other deck/tape parameters, all IDs and slider curves are unchanged.
  With both transport controls at zero, the old signal path remains intact.

Sources: [helical scan servo](https://patents.google.com/patent/US3342951A/en),
[VCR tension lever and band brake](https://patents.google.com/patent/US5772141A/en),
[tape reel radius and tension](https://patents.google.com/patent/US3374962A/en).

## CPU validation

At 320×240, a 30 fps, eight-second run at Back tension −50%, Flutter off
and SP (range after one second): top active-line head spacing was
0.22059–0.22088 µm in the old plan, and 0.11127–0.31667 µm in the new one.
Top receiver timing variation remains similar (30.19 vs 31.13 ns standard
deviation). With Flutter 50% alone, SP center-track offset standard
deviation is 0.00699 vs 0.00975 pitches; EP is 0.00699 vs 0.00513 pitches.
The EP servo attenuates the slower rotating disturbances. This is
descriptive model output, not measured analog footage or full rendered pixels.

The Rust CPU source was compiled separately from GPU code using the actual
receiver, transport, VCR plan, tape, deck, composite and settings modules.
23 tests passed, including the new physical cycle, snapshot, coupled
spacing, neutral setting and head-switch calibration checks. All 15 stored
Mac plans without nonzero Back tension or Flutter matched exactly within
the existing comparison tolerance. The five affected Mac plans and rendered
references intentionally need regeneration from the Mac implementation;
do not replace Mac references with Rust output or relax parity thresholds.

Before release: run the full Swift and Rust suites, refresh the changed
Mac plan and render references via the existing scripts, then verify the
same timeframes on Windows and Mac. Visually A/B quiet and extreme
settings with a vertical grid and moving footage, SP/EP and both fields,
including seek, keyframed speed and cached preview vs export. Check the
tape's appearance rather than just an increase in displacement. No release
is authorized by this experiment.
