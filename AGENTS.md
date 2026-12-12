# MinkaMon

Scoped notes for `MinkaMon/`. The root `AGENTS.md` applies here as well, and says how these files
are organised.

System monitor. `sampler-rs/` (`minkamon-sampler`) streams JSON-lines stats; main window is
clickable machine schematic opening satellite instrument windows.

- It starts its sampler as `/proc/self/exe` under the sampler's name: the build already running
  (`minka/AGENTS.md`).
- A second launch raises the window, or on the ScreenPad lifts its layer (`minka-instance/AGENTS.md`).
- Its launcher `dist/minkamon` execs the keeper with `--once` (`packaging/AGENTS.md`).

Anything drawn follows `docs/agents/ui.md` (Proustite colours, Material 3 Expressive widgets,
density), and the toolkit's own notes are in `docs/agents/antiwebui.md`: read both before changing
what a window shows.
