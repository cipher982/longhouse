"""Provider proof and contract vocabulary shared by the product and the QA verifier (server/zerg/qa).

Modules here import nothing from the rest of `zerg` (scripts/ci/verifier_boundary.py enforces it), so the
verifier can read them without importing the code it judges. The provider factory that first needed this
split was retired 2026-11-21; the boundary and separation checks still run in CI. Changing a file here moves the verdict like an
oracle does: separation of duties (scripts/ci/separation_of_duties.py) classes this package with the verifier.
"""
