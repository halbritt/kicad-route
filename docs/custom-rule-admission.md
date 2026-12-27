# Custom-rule admission and native checks

The router keeps the original `.kicad_dru` beside the board throughout native
validation. In the operation result, `request.dru_sha256` identifies the
admitted bytes even when parsing refuses search.

| Rule | Routing treatment | Native grading |
| --- | --- | --- |
| `text_height`, `text_thickness` | Preserve typed bounds, selectors, conditions and severity. Routing cannot resize text. | KiCad evaluates the original text constraints. |
| `silk_clearance` with a minimum | Accept as a fixed-object check only when both sides of the condition exclude generated tracks and vias. | KiCad evaluates the original silk constraint. |
| Footprint exception without a bound | Require an explicit ignore severity and a positive footprint selector. Preserve routing minima. | KiCad applies the original exception. |
| Copper, hole, via, edge and other modeled constraints | Use existing rule resolution and physical checks. A text clause cannot replace another constraint. | KiCad evaluates the entire rule file again. |
| Unrecognized conditions, potentially routing-sensitive dimensional silk, unsupported bounds or duplicate constraints | Refuse the entire request. | No routed board can be published. |

A rule can contain both text dimensions and one non-text constraint,
except for a footprint exception, which must stand alone.
The parser retains every accepted clause under the original rule name.
It requires a fixed item on both sides of a dimensional silk check even if KiCad
exchanges the operands. Every branch of an OR must establish the same
exclusion. An exact pad or text type, or an unambiguous silkscreen layer
pattern, can establish that exclusion. Layer aliases are checked again
during resolution. Unsupported conditions, including those attached to
ignored rules, still block admission.

A refusal lists the first blocking clause per unsupported rule for up to
16 rules and counts all unsupported rules. Counts describe syntax and
scope at admission. Project alias checks, effective dimensions, the native
rule compiler, refill and final validation remain independent gates.

## Footprint rules

A condition can use `A.Reference` or `B.Reference` with a string literal
on the right of `==` or `!=`. It can also call `A.memberOfFootprint` or
`B.memberOfFootprint` with one nonempty string. These tests can narrow a
fixed-object silk check. They do not prove that either operand is fixed.
A condition on a dimensional copper rule cannot use these selectors.

The parser also recognizes a footprint exception without a numerical
bound. It requires all of the following.

* The rule has exactly one constraint. Its kind is `clearance`,
  `hole_clearance`, `silk_clearance` or `courtyard_clearance`.
* The rule explicitly sets `(severity ignore)`.
* Every alternative requires a positive footprint test, either membership
  or equality of a reference to a nonempty string. A negated test or
  inequality alone is insufficient.

The router retains the exception and its condition for native grading.
It keeps the other applicable routing minima in force even where KiCad
would allow a closer approach. This can prevent a route. KiCad compiles
and checks the complete original rules during native validation.
Unsupported selectors, malformed clauses and grouped exceptions block
admission.

The native fixture in `tests/test_rust_engine_native_rules.py` pairs two
pads with equal off-net track gaps. It checks that a clearance exception
for one footprint leaves the other pad and the track width rule active.
Invalid and routing-sensitive variants must fail without publication.

## Original discovery run

These historical counts predate the broader rule support above.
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
