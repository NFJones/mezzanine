"""Enforce the decomposition dependency boundaries from Cargo metadata v1.

With no arguments, read the current locked graph with all features on and no
platform filter. Optional file arguments verify previously captured snapshots.
Neither mode checks whether a package compiles without feature unification.
"""

import argparse
import json
from pathlib import Path
import subprocess
import sys


BASE = {
    "mez-core": set(),
    "mez-agent": {"mez-core"},
    "mez-terminal": {"mez-core"},
    "mez-mux": {"mez-core", "mez-terminal"},
}
VIEW = {"mez-mux", "mez-terminal"}
PRESENTATION = VIEW | {"mez-core", "mez-agent"}
VENDOR = {"mez-harness-install", "mez-control-wire", "mez-wire"}
SIBLINGS = {
    # Reference slices. Listing a package permits a boundary, not its extraction.
    "mez-wire": set(),
    "mez-view-wire": VIEW,
    "mez-control-wire": {"mez-wire", "mez-view-wire"},
    "mez-settings": PRESENTATION,
    "mez-config": {"mez-settings", "mez-agent", "mez-mux"},
    "mez-sqlite": set(),
    "mez-snapshot-store": PRESENTATION | {"mez-sqlite"},
    "mez-transcript-store": {"mez-agent", "mez-core", "mez-mux", "mez-sqlite", "mez-terminal"},
    "mez-usage-store": {"mez-agent", "mez-sqlite", "mez-transcript-store"},
    "mez-mmp-custody-store": {"mez-agent", "mez-core", "mez-sqlite", "mez-transcript-store"},
    "mez-context-store": {"mez-sqlite", "mez-agent"},
    "mez-presentation": PRESENTATION,
    "mez-managed-handoff": {"mez-core"},
    "mez-http": {"mez-agent"},
    "mez-host-platform": set(),
    "mez-terminal-host": {"mez-mux"},
    "mez-client": {"mez-wire", "mez-control-wire"},
    "mez-inference": {"mez-http", "mez-agent"},
    "mez-mcp-transport": {"mez-agent", "mez-http", "mez-wire"},
    "mez-harness-install": {"mez-wire"},
    "mez-harness-claude": VENDOR,
    "mez-harness-adapters": {"mez-harness-install", "mez-harness-claude"},
    # Conditional Wave 4 boundaries; their disposition is tracked separately.
    "mez-power-inhibit": set(),
    "mez-remote-codec": {"mez-wire"},
    "mez-record-codecs": PRESENTATION,
    "mez-tty-io": VIEW,
    "mez-cli-spec": set(),
    "mez-transcript-projection": {"mez-core", "mez-agent"},
    **{f"mez-harness-{name}": VENDOR for name in ("pi", "opencode", "codex", "copilot", "cursor")},
}
ALLOWED = {**BASE, **SIBLINGS, "mezzanine": set(BASE) | set(SIBLINGS)}
REQUIRED = set(BASE) | {"mezzanine"}

# Product transport and credential stacks do not belong in deterministic owners.
# This is a boundary check, not a general dependency-size budget. E.g. the
# existing presentation dependency on mez-mux permits its portable PTY stack.
PURE = set(BASE) | {
    "mez-wire", "mez-view-wire", "mez-control-wire", "mez-settings",
    "mez-config", "mez-presentation", "mez-managed-handoff", "mez-record-codecs",
    "mez-cli-spec", "mez-remote-codec", "mez-transcript-projection",
}
HEAVY = {
    "iroh", "quinn", "reqwest", "hyper", "h2", "rusqlite", "libsqlite3-sys",
    "keyring-core", "zbus", "zbus-secret-service-keyring-store",
}


def kind_label(kind, target):
    return f"{kind or 'normal'}, {target or 'all targets'}"


def verify(metadata):
    """Return diagnostics for declared and resolved boundaries, independently.

    Declarations cover disabled optionals and inactive targets. Resolved edges
    are keyed by Cargo package ID, not a crate's possibly renamed import. A
    workspace name from a registry or a different local path is not its member.
    """
    if metadata["version"] != 1 or not metadata["resolve"]:
        raise ValueError("expected Cargo metadata v1 with a resolve graph (not --no-deps)")
    packages = {p["id"]: p for p in metadata["packages"]}
    nodes = {n["id"]: n for n in metadata["resolve"]["nodes"]}
    members = set(metadata["workspace_members"])
    root = Path(metadata["workspace_root"])
    member_names = {packages[member]["name"] for member in members}
    errors = set()
    for missing in sorted(REQUIRED - member_names):
        errors.add(f"missing required workspace member: {missing}")

    for member in sorted(members):
        package = packages[member]
        owner = package["name"]
        if owner not in ALLOWED:
            errors.add(f"unapproved workspace member: {owner}")
        if package["source"] is not None or Path(package["manifest_path"]) != root / "crates" / owner / "Cargo.toml":
            errors.add(f"{owner}: workspace member must be local at crates/{owner}/Cargo.toml")

        def check_first_party(name, is_member, label):
            if name in ALLOWED and not is_member:
                errors.add(f"{owner}: {label} {name} does not identify the workspace member")
            elif is_member and name not in ALLOWED.get(owner, set()):
                errors.add(f"{owner}: forbidden {label} workspace edge to {name}")

        for dep in package["dependencies"]:
            name = dep["name"]
            label = f"declared ({kind_label(dep['kind'], dep['target'])})"
            path = dep.get("path")
            local_member = name in member_names and dep["source"] is None and path is not None and Path(path) == root / "crates" / name
            check_first_party(name, local_member, label)
            if owner in PURE and name in HEAVY:
                errors.add(f"{owner}: forbidden {label} heavy dependency {name}")

        for edge in nodes[member]["deps"]:
            target_id = edge["pkg"]
            name = packages[target_id]["name"]
            for kind in edge["dep_kinds"]:
                label = f"resolved ({kind_label(kind['kind'], kind['target'])})"
                check_first_party(name, target_id in members, label)

        if owner not in PURE:
            continue
        # Follow normal and build edges of dependencies, but do not attribute
        # a dependency's own tests to the root. Each workspace member's direct
        # dev edges are still checked above and as roots in their own closure.
        # Cargo's workspace-wide resolve graph can unify dependency features;
        # this reachability is conservative, not a standalone build graph.
        seen = {member}
        pending = [(member, [owner])]
        while pending:
            source_id, chain = pending.pop()
            for edge in nodes[source_id]["deps"]:
                if source_id != member and all(k["kind"] == "dev" for k in edge["dep_kinds"]):
                    continue
                target_id = edge["pkg"]
                if target_id in seen:
                    continue
                seen.add(target_id)
                target = packages[target_id]
                name = target["name"]
                path = [*chain, name]
                if name in HEAVY or name == "mezzanine":
                    errors.add(f"{owner}: forbidden resolved prerequisite: {' -> '.join(path)}")
                pending.append((target_id, path))

    return sorted(errors)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("snapshots", nargs="*", type=Path, help="Cargo metadata v1 JSON files")
    args = parser.parse_args()
    revisions = args.snapshots or [None]
    passed = True
    for snapshot in revisions:
        label = str(snapshot) if snapshot else "locked all-feature workspace metadata"
        try:
            raw = snapshot.read_bytes() if snapshot else subprocess.check_output(
                ["cargo", "metadata", "--offline", "--locked", "--all-features", "--format-version", "1"],
                timeout=120,
            )
            metadata = json.loads(raw)
            errors = verify(metadata)
        except (KeyError, TypeError, ValueError, OSError, subprocess.SubprocessError) as exc:
            errors = [f"unable to verify Cargo graph: {exc}"]
        if errors:
            passed = False
            for error in errors:
                print(f"{label}: {error}", file=sys.stderr)
        else:
            print(f"{label}: graph OK ({len(metadata['workspace_members'])} workspace packages)")
    return 0 if passed else 1


if __name__ == "__main__":
    sys.exit(main())
