# AGENTS.md: estate-integration

<!-- gen-agents-md v1 managed: begin (regenerate with scripts/gen-agents-md.py) -->
Generated 2026-12-09 from engineering-standards/estate.yml.

**What this is**: Cross-crate dogfooding suites; the only proof the estate composes.

| Registry | |
|---|---|
| area | dx |
| status | core |
| crates.io | none published |
| docs tier | k |

**Canon**: validation ladder and invariants live in engineering-standards/
AGENTS.md; fleet rules in ~/.config/opencode/instructions/; key pattern
in the estate-keys skill. Dogfood before writing: `gh search code --owner WyattAu`.
<!-- gen-agents-md v1 managed: end -->

<!-- hand-authored: preserved on regeneration -->
## Hard rules

- (repo-specific rules; what would break if an agent ignored them?)

## Known traps

- (lessons that cost real debugging time)
<!-- end hand-authored -->

## Where the truth lives

| Concern | File |
|---|---|
| Contract, hard rules, known traps | `AGENTS.md` |
| Suite entry points | `src/main.rs`, `src/lib.rs` |
| Cross-crate dogfooding suites | `tests/` |
| Working usage examples per stack | `examples/` |
| SQLite sidecar crate | `sqlite-side/` |
| Dogfood coverage matrix | `DOGFOOD-COVERAGE.md` |
| Pattern adoption record | `PATTERN_ADOPTION.md` |
| Supply-chain audits | `supply-chain/audits.toml` |
