# Settling forks with throwaway prototypes

Read this reference when a design, UI interaction, layout, or behavioral/timing
decision has no clear precedent and can be settled empirically rather than on paper.
Skip it for pure terminology reframing or prompt sharpening. Verified on 2026-12-21.

A prototype exists to **make a decision cheaply**, not to produce shippable code.
Speed and clear side-by-side comparison matter; production polish, abstractions,
and unit test suites do not.

## Workflow

1. **Name the exact decision.** State the fork the prototype must settle (which
   layout, which interaction density, which concurrency/timing behavior, or which
   data flow). No concrete fork means no prototype — go straight to normal
   implementation.
2. **Isolate in a scratch directory.** Build strictly outside production source
   directories (for example a dedicated local scratch folder such as `prototype/`
   or `.scratch/` kept clear of `src/`, or a temp directory only when the user asks
   not to add workspace files) so throwaway code never contaminates production
   source. Use the lightest stack that renders or exercises the question (plain
   HTML/CSS/JS with a local server for visual forks; a minimal standalone script
   for behavioral or timing forks).
3. **Build 2–3 genuinely distinct variants behind one switcher.** Compare real
   structural alternatives (exhaust the design space) rather than cosmetic tweaks.
   For visual forks, put all variants behind one labeled switcher (buttons or
   keypress) so the user flips between them instantly. For behavioral/timing forks,
   run all variants against the same input and print comparable measurements.
4. **Observe on the real surface.** Drive the interaction and capture screenshots
   for visual forks, or record real timings/outputs for behavioral forks. The
   direct observation is the verdict — do not judge from reading your own code.
5. **Hand back a decision, not shippable code.** Present the variants explored,
   direct observations/evidence, trade-offs, and **one clear default
   recommendation** (naming the concrete condition that would flip the choice, not
   an undecided "pick A if / pick B if" menu), along with the scratch path. State
   plainly that the prototype is **throwaway** and that the chosen direction should
   be built cleanly from scratch in production code.
