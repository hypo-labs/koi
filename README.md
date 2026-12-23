# koi

**English** · [Português](README.pt-BR.md)

Koi lets coding agents carry long engineering work (ports, migrations, large refactors,
greenfield builds) across many sessions. You decide what changes and how to prove it works. Koi
runs the phases, checks each one, and calls you only when it needs a decision or the work is
ready to try.

- **Junji** keeps the plan, decisions and progress in your repository, so any session or agent
  can pick up the next phase.
- **Yokai** (optional) drives the phases on its own, in a terminal, on a server or in CI, and
  verifies each result on disk.

Free forever and open source. **Docs: [koi.hypolabs.co](https://koi.hypolabs.co)**

## Install

macOS or Linux:

<!-- x-release-please-start-version -->
```bash
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/getkoi/koi/releases/download/v1.0.0-alpha.20/koi-installer.sh | sh
```
<!-- x-release-please-end -->

```bash
koi setup    # pick your coding agents and install the skills
koi doctor   # check the install
```

Or let your coding agent do it. Paste this prompt into it:

```text
Install koi on this machine: read https://koi.hypolabs.co/install.md and follow it.
```

## Use

In your project, inside your coding agent:

```text
/junji begin    # survey the repository
/junji plan     # agree on the work and how to verify it
/junji refine   # split it into phases
/junji next     # build, verify and commit one phase
```

To let the rest run on its own, use `/junji goal`, or `yokai setup` and then `yokai` in a
terminal. Yokai uses the agent's ACP binary from your `PATH`, or one you install from the ACP
registry with `koi agents install <name>`; a run never downloads an agent. See
[Set up an agent](https://koi.hypolabs.co/en/docs/koi/agents#where-yokai-finds-the-agent). Tori, the connector inside Yokai, speaks stable
ACP v1 with the agent and keeps nothing but a session handle. See
[Tori, the connector](https://koi.hypolabs.co/en/docs/architecture/tori).

**Be aware:** the agent acts without asking for confirmation. Koi is built for unattended runs;
your sensors and Git are the safety net. koi does not filter secrets: the agents are reminded to keep
credentials out of commits, but a secret scanner in your gate and CI is yours to run. See
[Security and privacy](https://koi.hypolabs.co/en/docs/koi/security).

## Learn more

- [First run](https://koi.hypolabs.co/en/guides/first-run)
- [A whole Junji run](https://koi.hypolabs.co/en/guides/junji-run)
- [Run on its own](https://koi.hypolabs.co/en/docs/koi/autonomous)
- [Security and privacy](https://koi.hypolabs.co/en/docs/koi/security)
- [Set up an agent](https://koi.hypolabs.co/en/docs/koi/agents)
- [Tori, the connector](https://koi.hypolabs.co/en/docs/architecture/tori)
- [Yokai](https://koi.hypolabs.co/en/docs/yokai)
- [Command cheatsheet](https://koi.hypolabs.co/en/docs/koi/cheatsheet)

## Contributing

Bug reports and pull requests are welcome. [CONTRIBUTING.md](CONTRIBUTING.md) covers the build and
checks, [AGENTS.md](AGENTS.md) maps the repository, and [SECURITY.md](SECURITY.md) explains how to
report a vulnerability.

## Sponsor

Koi has no paid plan and no paywall. If it saves you time, consider
[sponsoring its author on GitHub](https://github.com/sponsors/matheusps). It is welcome, never
required.

## License

[MIT](LICENSE)
