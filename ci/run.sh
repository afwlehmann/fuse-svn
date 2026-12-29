#!/usr/bin/env bash
# Shared CI steps. Linux runs this inside the pinned nixos/nix image, macOS directly.
# Required: NIX_CACHE_DIR, a local file:// binary cache for the dev shell closure (restored
# from / saved to GitHub's actions/cache by the workflow; never uploaded anywhere else).
# Must also work with macOS's bash 3.2 (no inherit_errexit, no mapfile).
set -euo pipefail
shopt -s inherit_errexit 2>/dev/null || true

: "${NIX_CACHE_DIR:?NIX_CACHE_DIR must be set}"
export NIX_CONFIG=$'experimental-features = nix-command flakes\naccept-flake-config = false'

git config --global --add safe.directory "$PWD"

system="$(nix eval --raw --impure --expr builtins.currentSystem)"
shell="(builtins.getFlake (toString ./.)).devShells.${system}.default"

echo "::group::Dev shell closure"
if [ -d "${NIX_CACHE_DIR}/nar" ]; then
  nix copy --no-check-sigs --from "file://${NIX_CACHE_DIR}" \
    "$(nix eval --raw --impure --expr "${shell}.outPath")" ||
    echo "cache restore failed, rebuilding"
fi
shell_paths="$(nix build --no-link --print-out-paths --impure --expr "${shell}")"
if [ ! -d "${NIX_CACHE_DIR}/nar" ]; then
  # Word splitting is intended: one store path per line, none contain whitespace.
  # shellcheck disable=SC2086
  nix copy --to "file://${NIX_CACHE_DIR}" ${shell_paths}
fi
echo "::endgroup::"

echo "::group::Flake"
nix flake check --no-build
echo "::endgroup::"

echo "::group::Hooks (secret scan, nixfmt, rustfmt)"
nix develop -c pre-commit run --all-files --show-diff-on-failure
echo "::endgroup::"

if [ "${GITHUB_EVENT_NAME:-}" = "pull_request" ]; then
  echo "::group::Conventional commits"
  nix develop -c convco check "origin/${GITHUB_BASE_REF}..HEAD"
  echo "::endgroup::"
fi

echo "::group::Clippy"
nix develop -c cargo clippy --all-targets -- -D warnings
echo "::endgroup::"

echo "::group::Tests"
nix develop -c cargo test
echo "::endgroup::"

echo "::group::Package"
nix build
echo "::endgroup::"
