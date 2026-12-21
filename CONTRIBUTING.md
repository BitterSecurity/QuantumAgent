# Contributing

Open an issue before a large change to a public API or compatibility contract.
Make focused changes on a branch and open a pull request against `main`. Describe
the behavior changed, the tests you ran, and any compatibility effect.

For every pull request, add a concise entry under Unreleased in the root
[`CHANGELOG.md`](CHANGELOG.md). Preserve earlier entries and link the pull request.

Run `bash tools/check.sh --services` before requesting review. This command
needs Docker, `jq`, `cargo-hack`, and `cargo-deny`. It checks the whole
workspace, including the harness integration tests in
`crates/quantum-agent-harness/tests/`, the examples in `examples/`, and each
project template in `templates/` as a copied project. Use `--only` for a focused
development check, then run the full command before a release. Offline model
fixtures cover the default tests; live model tests require the contributor's
own credentials and should report their setup and results separately. Never
commit credentials or local configuration.

### SDK feature compatibility

Run `python3 tools/sdk-matrix.py --json /tmp/sdk-matrix.json` to compile the
SDK library and external-consumer public contract for default, no-default, and
every explicit combination of its features. The checks use `cargo check
--offline --locked` and need the locked dependencies already in the Cargo cache.
Python 3.11 or newer is required. Markdown is printed to stdout; JSON contains
the SDK version, lockfile digest, configured toolchain, commands, per-case `pass`,
`fail`, or `untested` status, and feature drift errors. `--only blocking` runs
one named case and leaves the others untested; `--list` runs none. A broken
build or drift exits nonzero. The matrix is also part of `tools/check.sh
--only sdk-matrix`. When SDK feature definitions change, review and update the
versioned `tools/sdk-matrix.json` and contract test together; the drift check
requires the actual default build and all explicit feature subsets. These are
compile checks, not server or runtime interoperability tests.

To compare against an earlier result, save its JSON outside the checkout and run
`python3 tools/sdk-matrix.py --baseline /tmp/previous-matrix.json --json /tmp/current-matrix.json`.
The comparison reports previously passing configurations that now fail, are
untested, or are no longer present, alongside added, removed, or changed feature
definitions and differences in SDK version, lockfile, or toolchain. Lost passing
coverage exits nonzero, including untested cases; an untested case is not a
failure. Baseline failures and untested cases do not establish passing coverage.
A malformed, incomplete, or drifted baseline is rejected. Earlier matrix JSON
without feature definitions is accepted, but cannot reveal changes to existing
feature definitions. Compare matching build provenance when interpreting results.
Run `cargo test --offline --locked -p quantum-agent-sdk --test sdk_contract`
separately to execute its local consumer behavior tests; the matrix only compiles them.
Use `tools/check.sh --only sdk-contracts` to **execute** the consumer tests under
every validated feature selection. This requires no server, database or API key.

### SDK dependency inventory

Run `python3 tools/sdk-inventory.py --case default --json /tmp/sdk-inventory.json`
for an offline, locked Cargo metadata inventory of packages reachable from the
SDK. Markdown goes to stdout and JSON to the named file. Use any case ID from
`tools/sdk-matrix.json` (for example `--case no-default`); the matrix definitions
are validated against the SDK manifest. `--kinds normal,build,dev` includes the
SDK's dev dependencies; the default is `normal,build`. Dev dependencies of
dependencies are never traversed. `tools/check.sh --only sdk-inventory` runs
the default inventory; it is opt-in and is not part of the ordinary check.

The inventory combines locked Cargo metadata with a locked Cargo tree for the
selected SDK case and dependency kinds. It includes all target conditions, not
just those for the host. Features are unions across dependency contexts; edge
kinds and target conditions come from workspace metadata and may include extra
conditions for an included package pair. It is not an exact per-target build or
a downstream consumer's dependency list.
Source types are reported without paths or URLs. License expressions and
checksums are the available package and lockfile metadata, not a license
assessment. All locked dependencies must already be cached; missing metadata,
matrix drift, invalid inputs or an unavailable offline resolution fail the command.

Add `--cyclonedx /tmp/sdk-bom.json` to export the same selected graph as a
deterministic CycloneDX 1.6 JSON BOM, alongside the existing Markdown and
optional inventory JSON. The SDK is the root component; dependency links
include all selected target conditions and do not encode individual edge kinds.
Cargo registry checksums identify downloaded crate archives, not built artifacts
or local source trees. License strings are unverified package metadata, and
Cargo package URLs are included only when crates.io origin is unambiguous.
Source paths and registry or git URLs are not exported. Output paths must be
distinct and cannot overwrite existing repository files or inventory inputs.

For a dependency-update review, retain the previous inventory JSON and run
`python3 tools/sdk-inventory.py --case default --kinds normal,build --baseline /tmp/previous-sdk-inventory.json --json /tmp/current-sdk-inventory.json`.
The baseline must be a valid inventory with the same case definition and kinds.
The Markdown and JSON comparison count added and removed name/version pairs,
changed version sets per package name, and source-type changes per name/version.
Counts overlap: a version replacement is both an addition and a removal, as well
as a version change. Checksum and resolved-feature drift is counted for matching
name, version and source type; a source or version replacement has no inferred
checksum or feature counterpart. Multiple versions are compared as sets.
Exit status is 0 for no reported changes, 1 for changes requiring review, and 2
for invalid inputs or execution errors; outputs are still written on status 1.
Review the current inventory before retaining it as the next baseline. Source
types are redacted, so changes between URLs of the same type are not detected.
This comparison does not prove API compatibility; run the SDK contract checks
separately.

See [the release guide](docs/RELEASING.md) for version and publish steps.

Follow the [code of conduct](CODE_OF_CONDUCT.md). Report security
vulnerabilities privately as [SECURITY.md](SECURITY.md) describes, not in a
public issue. Dependency changes must pass `cargo deny --locked check`.
