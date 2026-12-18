# Longhouse docs

Public documentation and operational runbooks for Longhouse. The rules for how
Longhouse behaves live in the code that enforces them: schemas under
`schemas/`, named constants with a comment saying why, comments at the
enforcement point, and tests named after the rule. This directory must not link
to paths that are absent from the public checkout.

**Start with the top-level docs instead:**

- [`../VISION.md`](../VISION.md) - product thesis and invariants (the north star)
- [`../ARCHITECTURE.md`](../ARCHITECTURE.md) - system map + glossary
- [`../CONTRIBUTING.md`](../CONTRIBUTING.md) - dev setup, test tiers, codegen
- [`../RELEASE.md`](../RELEASE.md) - how releases are cut

## Public contracts and design context

- [`contracts/truth-plane.md`](contracts/truth-plane.md) - public truth-plane
  contract

## Runbooks

Operational runbooks live in [`runbooks/`](runbooks/).

- [`runbooks/maintainer-testing.md`](runbooks/maintainer-testing.md) - test isolation, native and live proof lanes, evidence
- [`runbooks/runtime-data-upgrades.md`](runbooks/runtime-data-upgrades.md) - render-count backfill, indexing convergence checks, catalog repairs
- [`runbooks/provider-release-proof.md`](runbooks/provider-release-proof.md) - provider release-proof commands and artifact rules
