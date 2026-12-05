# Security policy

## Supported versions

Campfire is in the middle of a rewrite and has no releases yet. Only the latest
commit on `master` receives fixes. Once releases exist, only the latest release
will be supported.

## Report a vulnerability privately

Do not open a public issue containing an exploit, credentials, private server
data, or enough detail to reproduce an unpatched vulnerability.

Use GitHub's **Report a vulnerability** form for this repository:
<https://github.com/dvno-v/campfire-talks/security/advisories/new>. If private
reporting is unavailable, open a public issue asking the maintainer to set up a
private contact channel, with no vulnerability details in that issue.

Include the affected commit, how the server was run, the impact, reproduction
steps, and any suggested fix. Keep copied messages, account names, IP
addresses, and logs to a minimum; synthetic examples are preferred.

The maintainer aims to acknowledge a report within three business days, give an
initial assessment within seven, and coordinate disclosure once a fix is
available. Those are targets, not promises. Reporters may ask for credit or
anonymity.

## How the code is checked

On every push and pull request, CI checks formatting, runs clippy with warnings
treated as errors, and runs the whole test suite, including end-to-end tests
over real QUIC connections. Every week, and on every push, `cargo audit` checks
all dependencies against the RustSec advisory database. Dependabot proposes
updates for crates and GitHub Actions.

The [security model](docs/SECURITY.md) lists the implemented controls and the
known gaps.
