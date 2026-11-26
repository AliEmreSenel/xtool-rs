# Security policy

xtool handles Apple Account sessions, App Store Connect keys, signing
identities and device pairing records, so security reports are welcome and
taken seriously.

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub: open the repository's
**Security** tab and choose **Report a vulnerability**. Do not open a public
issue or pull request for a security problem.

Include what you can of:

- the affected command or module and the commit you tested;
- how to reproduce it, and what an attacker gains;
- any proof of concept, with credentials, UDIDs, team IDs and other personal
  data removed.

This is a volunteer project. Reports are acknowledged as soon as practical,
and fixes are released on the main branch; there are no versioned releases
yet, so only the latest commit is supported.

## Scope

In scope:

- storage and handling of credentials, tokens, keys and signing identities
  under `$XTOOL_HOME`;
- TLS and certificate validation for Apple services and devices;
- the local anisette sandbox and the command provider;
- device pairing, tunnels and the debugger relay;
- code signing and provisioning logic.

Out of scope:

- vulnerabilities in Apple software or services: report those to Apple;
- vulnerabilities in third-party anisette servers or toolchains: report those
  to their maintainers;
- build scripts and script phases of projects you build. Building a project
  runs its scripts with your permissions, exactly as Xcode does, so only build
  projects you trust.
