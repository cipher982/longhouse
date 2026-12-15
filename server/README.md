# Longhouse Python Tooling

This directory holds Longhouse's Python QA harness, provider contract checks,
and backend test suite. There is no Python Runtime Host or installable Python
package: Longhouse ships as the signed native Runtime Host, CLI, engine, and
desktop app through GitHub Releases and `scripts/install.sh`.

Run the tests from the repository root with `make test` (or a focused file with
`make test-backend-single TEST=tests_lite/<file>.py`). Full documentation lives
in the main repository README: https://github.com/cipher982/longhouse
