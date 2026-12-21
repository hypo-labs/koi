# Security policy

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub's security advisories:
open the repository's **Security** tab and choose
[**Report a vulnerability**](https://github.com/getkoi/koi/security/advisories/new).

Do not open a public issue, pull request or discussion for a suspected vulnerability.

Include what you can: the affected version or commit, steps to reproduce, the impact you expect,
and any suggested fix. We aim to acknowledge reports within a few days, keep you updated while we
work on a fix, and credit you in the advisory unless you prefer otherwise.

## Your responsibilities

koi runs coding agents unattended, with your environment and without asking for confirmation. It
keeps no prompts or code and sends no telemetry, but it does not filter your environment or the
secrets in what the agent writes. Choosing where it runs, scoping credentials, reviewing commits and
running a secret scanner in your gate and CI stay with you. The full list, and what koi does and
does not do, is on the site's
[Security and privacy](https://koi.hypolabs.co/en/docs/koi/security) page.

## Scope

This policy covers the code in this repository: the `yokai` binary, the `tori` connector, the
`/junji` and `/yokai` skills (including the scripts they ship), the website in `site/` and the install
scripts. Issues in a coding agent that Yokai drives, or in a
sandbox provider, should go to that project; tell us too if Yokai's use of it makes the problem worse.

## Supported versions

Security fixes go into the latest release. Older releases are not patched.
