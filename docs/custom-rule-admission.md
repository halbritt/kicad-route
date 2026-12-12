# Custom-rule admission and native checks

The router keeps the original `.kicad_dru` beside the board throughout native
validation. In the operation result, `request.dru_sha256` identifies the
admitted bytes even when parsing refuses search.

| Rule | Routing treatment | Native grading |
| --- | --- | --- |
| `text_height`, `text_thickness` | Preserve typed bounds, selectors, conditions and severity. Routing cannot resize text. | KiCad evaluates the original text constraints. |
| `silk_clearance` | Accept as a fixed-object check only when both sides of the condition exclude generated tracks and vias. | KiCad evaluates the original silk constraint. |
| Copper, hole, via, edge and other modeled constraints | Use existing rule resolution and physical checks. A text clause cannot replace another constraint. | KiCad evaluates the entire rule file again. |
| Unrecognized conditions, potentially routing-sensitive silk, unsupported bounds or duplicate constraints | Refuse the entire request. | No routed board can be published. |

A rule can contain both text dimensions and one non-text constraint.
The parser retains every accepted clause under the original rule name.
It requires a fixed item on both sides of a silk check even if KiCad
exchanges the operands. Every branch of an OR must establish the same
exclusion. An exact pad or text type, or an unambiguous silkscreen layer
pattern, can establish that exclusion. Layer aliases are checked again
during resolution. Unsupported conditions, including those attached to
ignored rules, still block admission.

A refusal lists the first blocking clause per unsupported rule for up to
16 rules and counts all unsupported rules. Counts describe syntax and
scope at admission. Project alias checks, effective dimensions, the native
rule compiler, refill and final validation remain independent gates.

## Discovery run

All four derived tasks used matching intact project and rule sidecars from
the corpus at `1e999b4eefd5fdfcc90dc376d2882390245a8e0d`. The router ran
with existing copper protected, 100,000 expansions and 100,000,000 work.
Zero of four reached search. The table counts rule forms, including a
grouped pair of text dimensions as one form.

| Project | Routing | Native grade only | Unsupported | Remaining blockers |
| --- | ---: | ---: | ---: | --- |
| Oasis | 9 | 2 | 6 | Plating and castellated-pad predicates |
| Kobold | 9 | 2 | 6 | Plating and castellated-pad predicates |
| Minuet | 9 | 1 | 12 | The same predicates plus reference selection, courtyard and boundless exemptions |
| USB-C-FUSB302-PI | 2 | 0 | 1 | A silk clearance condition explicitly selects vias |

The paired fixtures in `tests/test_rust_engine_native_rules.py` exercise
plain copper, individual and grouped text constraints, fixed-object silk,
and unresolved via-sensitive silk. KiCad 10.0.8 reported the original
undersized text as warnings and a deliberately narrowed track, undersized
via and undersized drill as errors on separate test copies. The router
retained the specified track width and via dimensions. Compiler errors
and unresolved routing constraints still prevent publication. These
checks used Cargo 1.99.1 with the locked dependency set.
