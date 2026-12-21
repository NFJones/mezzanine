#!/bin/sh
# Opt-in Linux qualification. Inputs are local binaries and the matching
# extracted Copilot package; this script never downloads or uses credentials.
set -eu
if [ "$#" -lt 3 ] || [ "$#" -gt 4 ]; then
    echo "usage: sh $0 COPILOT_BINARY COPILOT_PACKAGE MEZ_BINARY [FIXTURE_INSTALLER]" >&2
    echo "Without FIXTURE_INSTALLER, MEZ_BINARY must bootstrap revision 8." >&2
    exit 2
fi
copilot=$(realpath "$1")
package=$(realpath "$2")
mez=$(realpath "$3")
mode=${MEZ_FIXTURE_EXTENSION_APPROVAL:-}
case "$mode" in
    ''|control|once) ;;
    *) echo 'MEZ_FIXTURE_EXTENSION_APPROVAL must be control or once' >&2; exit 2 ;;
esac
if [ "$#" -eq 4 ]; then
    installer=$(realpath "$4")
    set -- --ro-bind "$installer" /fixture-installer
else
    set --
fi
node=$(realpath "$(command -v node)")
script=$(realpath "$(dirname "$0")/fixtures/copilot-managed-installed.mjs")
usage_sdk=$(realpath "$(dirname "$0")/fixtures/copilot-usage-sdk")
scratch=$(mktemp -d /tmp/mz-copilot-installed.XXXXXX)
trap 'rm -r -- "$scratch"' EXIT
cp -- "$copilot" "$scratch/copilot"
chmod 700 "$scratch/copilot"

timeout 120s bwrap --unshare-all --die-with-parent \
    --ro-bind /usr /usr --ro-bind /bin /bin --ro-bind /lib /lib --ro-bind-try /lib64 /lib64 \
    --proc /proc --dev /dev --tmpfs /tmp --bind "$scratch" /fixture \
    --ro-bind "$package" /sdk --ro-bind "$node" /node \
    --ro-bind "$usage_sdk" /usage-sdk \
    --ro-bind "$mez" /mez "$@" \
    --ro-bind "$script" /probe.mjs --chdir /fixture --clearenv \
    --setenv HOME /fixture/home --setenv MEZ_TMPDIR /fixture \
    --setenv MEZ_FIXTURE_EXTENSION_APPROVAL "$mode" \
    --setenv MEZ_FIXTURE_FIRST_TURN "${MEZ_FIXTURE_FIRST_TURN:-${mode:+1}}" \
    --setenv SHELL /usr/bin/sh --setenv TERM xterm-256color --setenv PATH /usr/bin:/bin \
    /usr/bin/sh -c 'if [ -x /fixture-installer ]; then set -- "$@" /fixture-installer; fi; exec /node /probe.mjs "$@"' \
    sh /fixture/copilot /sdk/copilot-sdk/index.js /mez
