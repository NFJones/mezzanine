#!/bin/sh
# Opt-in Linux qualification. Inputs are local binaries and the matching
# extracted Copilot package; this script never downloads or uses credentials.
set -eu
if [ "$#" -ne 4 ]; then
    echo "usage: sh $0 COPILOT_BINARY COPILOT_PACKAGE MEZ_BINARY FIXTURE_INSTALLER" >&2
    exit 2
fi
copilot=$(realpath "$1")
package=$(realpath "$2")
mez=$(realpath "$3")
installer=$(realpath "$4")
node=$(realpath "$(command -v node)")
script=$(realpath "$(dirname "$0")/fixtures/copilot-managed-installed.mjs")
scratch=$(mktemp -d /tmp/mz-copilot-installed.XXXXXX)
trap 'rm -r -- "$scratch"' EXIT
cp -- "$copilot" "$scratch/copilot"
chmod 700 "$scratch/copilot"

timeout 120s bwrap --unshare-all --die-with-parent \
    --ro-bind /usr /usr --ro-bind /bin /bin --ro-bind /lib /lib --ro-bind-try /lib64 /lib64 \
    --proc /proc --dev /dev --tmpfs /tmp --bind "$scratch" /fixture \
    --ro-bind "$package" /sdk --ro-bind "$node" /node \
    --ro-bind "$mez" /mez --ro-bind "$installer" /fixture-installer \
    --ro-bind "$script" /probe.mjs --chdir /fixture --clearenv \
    --setenv HOME /fixture/home --setenv MEZ_TMPDIR /fixture \
    --setenv SHELL /usr/bin/sh --setenv TERM xterm-256color --setenv PATH /usr/bin:/bin \
    /node /probe.mjs /fixture/copilot /sdk/copilot-sdk/index.js /mez /fixture-installer
