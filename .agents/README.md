# Bandmix development archive

These notes preserve design reasoning, older plans, and experiment details. They are historical context, not a roadmap or current operating instructions. Use the source, tests, and `docs/` for current behavior.

- [Architecture review](architecture-review.md): original findings and proposals for navigation, discovery, playback, the TUI, and persistence.
- [Player coordinator rebuild](player-coordinator-rebuild.md): revision and source-identity invariants, audio output handoff, and validation scenarios.
- [Settings rollout](settings-rollout.md): implementation checkpoints and the distinction between automated and physical audio-device validation.
- [TUI freeze fix](tui-freeze-fix.md): snapshot-based rendering and Windows console handling.
- [Stem evaluation](stem-evaluation.md): CPU/memory trade-offs, fixture methodology, and reproduction steps.

Project-specific build configuration stays with the build files. Editor appearance, scratch-workspace exclusions, and one-off deployment preferences are not project requirements and are intentionally not reproduced here.
