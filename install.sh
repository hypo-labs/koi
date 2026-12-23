#!/usr/bin/env bash
#
# install.sh — install `koi` and `yokai` from this source checkout (for contributors).
#
# Most people should install a release instead:
#
#   curl --proto '=https' --tlsv1.2 -LsSf \
#     https://github.com/getkoi/koi/releases/download/v1.0.0-alpha.20/koi-installer.sh | sh  # x-release-please-version
#   koi setup                                       # skills (and yokai) at the same version
#
# This script runs `cargo install`, which compiles release builds into cargo's
# bin dir (~/.cargo/bin). Re-run any time to upgrade in place.
#
#   ./install.sh                            # build + install koi and yokai
#   ./install.sh --with-sandbox-artifacts   # also build the Linux sandbox ELF
#   ./install.sh --dry-run                  # print what would run
#
# Sandbox mode downloads the Linux yokai matching a released version on first
# launch (ADR-0064). An unreleased dev build has no such asset: build it with
# --with-sandbox-artifacts (or scripts/build-linux-artifacts.sh), or point
# YOKAI_LINUX_BINARY at a Linux yokai ELF.

set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

with_sandbox=0
dry_run=0
for arg in "$@"; do
  case "$arg" in
    --with-sandbox-artifacts) with_sandbox=1 ;;
    --dry-run) dry_run=1 ;;
    -h | --help)
      sed -n '3,21p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "✗ unknown option: $arg (try --help)" >&2
      exit 2
      ;;
  esac
done

run() {
  if [ "$dry_run" -eq 1 ]; then
    printf '+ %s\n' "$*"
  else
    "$@"
  fi
}

# 1. Required to build: a Rust toolchain.
if ! command -v cargo >/dev/null 2>&1; then
  # x-release-please-start-version
  cat >&2 <<EOT
✗ cargo not found. Install Rust (https://rustup.rs), or install a release:
    curl --proto '=https' --tlsv1.2 -LsSf https://github.com/getkoi/koi/releases/download/v1.0.0-alpha.20/koi-installer.sh | sh
EOT
  # x-release-please-end
  exit 1
fi

# 2. Build + install. --force makes re-runs upgrade rather than error out.
echo "▸ installing koi and yokai from ${here} (release builds) …"
run cargo install --path "$here/crates/koi" --force
run cargo install --path "$here/crates/yokai" --force

bindir="${CARGO_HOME:-$HOME/.cargo}/bin"

# 3. Optional: Linux ELF for sandbox mode from this checkout (ADR-0064).
if [ "$with_sandbox" -eq 1 ]; then
  echo "▸ building the Linux sandbox yokai …"
  if ! run bash "$here/scripts/build-linux-artifacts.sh" "$here"; then
    cat >&2 <<EOT
⚠ could not build the Linux yokai. Fix the error above and re-run
  ./install.sh --with-sandbox-artifacts. Host \`yokai\` without the sandbox still works.
EOT
  fi
fi

# 4. Is cargo's bin dir on PATH? If not, koi and yokai won't be callable by name.
if [ "$dry_run" -eq 0 ]; then
  if command -v koi >/dev/null 2>&1 && command -v yokai >/dev/null 2>&1; then
    echo "✓ installed: $(command -v koi) $(command -v yokai)"
  else
    cat >&2 <<EOT
⚠ koi and yokai were installed to ${bindir}, but that directory isn't on your PATH.
  Add it (then restart your shell):

    echo 'export PATH="${bindir}:\$PATH"' >> ~/.zshrc
EOT
  fi
fi

# 5. Runtime dependencies — not needed to build, but needed to run a real phase.
command -v node >/dev/null 2>&1 || echo "⚠ node not found — needed at runtime for the Claude and Codex ACP adapters (Cursor needs none)"
command -v git >/dev/null 2>&1 || echo "⚠ git not found — needed at runtime for yokai"

cat <<EOT

Next (skills from this checkout, not a release):
  bash scripts/package-skills.sh /tmp/koi-skills.tar.gz
  koi setup --skills-archive /tmp/koi-skills.tar.gz   # junji (+ yokai helper) for your agents
  koi doctor                                          # versions, skills, PATH and yokai's checks
EOT
