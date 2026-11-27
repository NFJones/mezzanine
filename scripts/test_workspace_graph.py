"""Exercise the graph guard with small, platform-independent metadata fixtures."""

import unittest

from check_workspace_graph import verify


class WorkspaceGraphTest(unittest.TestCase):
    def setUp(self):
        self.metadata = {
            "version": 1, "workspace_root": "/workspace", "workspace_members": [],
            "packages": [], "resolve": {"nodes": []},
        }
        self.packages = {}
        self.nodes = {}
        for name in ("mez-core", "mez-agent", "mez-mux", "mez-terminal", "mezzanine"):
            self.package(name, member=True)

    def package(self, name, *, member=False, registry=False):
        source = "registry+fixture" if registry else None
        package_id = f"registry:{name}" if registry else name
        package = {
            "id": package_id, "name": name, "source": source, "dependencies": [],
            "manifest_path": f"/workspace/crates/{name}/Cargo.toml",
        }
        self.nodes[package_id] = {"id": package_id, "deps": []}
        self.packages[package_id] = package
        self.metadata["packages"].append(package)
        self.metadata["resolve"]["nodes"].append(self.nodes[package_id])
        if member:
            self.metadata["workspace_members"].append(package_id)
        return package_id

    def declare(self, owner, target_id, *, kind=None, target=None, optional=False):
        package = self.packages[target_id]
        self.packages[owner]["dependencies"].append({
            "name": package["name"], "rename": "alias", "kind": kind, "target": target,
            "source": package["source"], "optional": optional,
            "path": None if package["source"] else f"/workspace/crates/{package['name']}",
        })

    def resolve(self, owner, target_id, *, kind=None, target=None):
        self.nodes[owner]["deps"].append({
            "name": "alias", "pkg": target_id, "dep_kinds": [{"kind": kind, "target": target}],
        })

    def test_allowed_edges_and_unlanded_siblings(self):
        self.declare("mez-agent", "mez-core")
        self.resolve("mez-agent", "mez-core")
        self.declare("mezzanine", "mez-agent", kind="build")
        self.resolve("mezzanine", "mez-agent", kind="build")
        self.assertEqual(verify(self.metadata), [])

    def test_platform_dev_and_optional_build_declarations_count_when_unresolved(self):
        self.package("mez-wire", member=True)
        self.declare("mez-core", "mez-wire", kind="dev", target='cfg(target_os = "macos")')
        self.declare("mez-wire", "mezzanine", kind="build", optional=True)
        self.assertEqual(verify(self.metadata), [
            'mez-core: forbidden declared (dev, cfg(target_os = "macos")) workspace edge to mez-wire',
            "mez-wire: forbidden declared (build, all targets) workspace edge to mezzanine",
        ])

    def test_registry_substitute_and_renamed_resolution_are_not_member_edges(self):
        substitute = self.package("mez-core", registry=True)
        self.declare("mez-agent", substitute)
        self.resolve("mez-agent", substitute)
        self.assertEqual(verify(self.metadata), [
            "mez-agent: declared (normal, all targets) mez-core does not identify the workspace member",
            "mez-agent: resolved (normal, all targets) mez-core does not identify the workspace member",
        ])

    def test_resolved_reverse_edge_cannot_hide_behind_alias(self):
        self.resolve("mez-core", "mez-agent", kind="build", target="x86_64-unknown-linux-gnu")
        self.assertEqual(verify(self.metadata), [
            "mez-core: forbidden resolved (build, x86_64-unknown-linux-gnu) workspace edge to mez-agent",
        ])

    def test_heavy_prerequisite_and_dependency_dev_edge_are_distinguished(self):
        light = self.package("text-helper", registry=True)
        heavy = self.package("ireq-helper", registry=True)
        transport = self.package("reqwest", registry=True)
        self.resolve("mez-agent", light)
        self.resolve(light, heavy, kind="build")
        self.resolve(heavy, transport, kind="dev")
        self.assertEqual(verify(self.metadata), [])
        self.resolve(heavy, transport)
        self.assertEqual(verify(self.metadata), [
            "mez-agent: forbidden resolved prerequisite: mez-agent -> text-helper -> ireq-helper -> reqwest",
        ])

    def test_remote_codec_must_not_gain_transport_dependencies(self):
        codec = self.package("mez-remote-codec", member=True)
        helper = self.package("codec-helper", registry=True)
        self.declare(codec, self.package("reqwest", registry=True), optional=True)
        self.resolve(codec, helper)
        self.resolve(helper, self.package("iroh", registry=True))
        self.assertEqual(verify(self.metadata), [
            "mez-remote-codec: forbidden declared (normal, all targets) heavy dependency reqwest",
            "mez-remote-codec: forbidden resolved prerequisite: mez-remote-codec -> codec-helper -> iroh",
        ])

    def test_unapproved_workspace_member_fails(self):
        self.package("mez-unplanned", member=True)
        self.assertIn("unapproved workspace member: mez-unplanned", verify(self.metadata))

    def test_missing_graph_fails(self):
        self.metadata["resolve"] = None
        with self.assertRaisesRegex(ValueError, "resolve graph"):
            verify(self.metadata)


if __name__ == "__main__":
    unittest.main()
