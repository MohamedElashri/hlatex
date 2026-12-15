#!/usr/bin/env bash
# Prepare an ephemeral GitHub-hosted Ubuntu runner for the native tests.
set -euo pipefail

sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0
sudo loginctl enable-linger "$(id -un)"
sudo systemctl start "user@$(id -u).service"
XDG_RUNTIME_DIR=/run/user/$(id -u)
export XDG_RUNTIME_DIR
systemctl --user show-environment >/dev/null
systemd-run --user --scope --quiet true
printf 'XDG_RUNTIME_DIR=%s\n' "$XDG_RUNTIME_DIR" >>"$GITHUB_ENV"
