#!/usr/bin/env python3

import argparse
import os

import toml


DEP_TABLES = ("dependencies", "dev-dependencies", "build-dependencies")


def inherited_workspace_deps(manifest):
    names = set()

    def take(table):
        if not isinstance(table, dict):
            return
        for name, spec in table.items():
            if isinstance(spec, dict) and spec.get("workspace") is True:
                names.add(name)

    for key in DEP_TABLES:
        take(manifest.get(key))
    for target in (manifest.get("target") or {}).values():
        if isinstance(target, dict):
            for key in DEP_TABLES:
                take(target.get(key))
    return names


def prune_unused_workspace_dependencies(data, root_dir, members):
    workspace = data.get("workspace") or {}
    deps = workspace.get("dependencies")
    if not deps:
        return

    inherited = set()
    for member in members:
        manifest_path = os.path.join(root_dir, member, "Cargo.toml")
        inherited |= inherited_workspace_deps(toml.load(manifest_path))

    for name in [dep for dep in deps if dep not in inherited]:
        del deps[name]


parser = argparse.ArgumentParser(description="simplify project toml config file for release purpose")
parser.add_argument('--input', nargs=1, required=True, help="input toml file")
parser.add_argument('--output', nargs='?', help="output toml file")
parser.add_argument('--component', nargs=1, required=True, help="name of the component to release")
parser.add_argument('libs', nargs='*', help="the list of dependency libs")

args = parser.parse_args()

input_file = args.input[0]
data = toml.load(input_file)

members = set()

component = args.component[0]
all_members = set()

for m in data['workspace']['members']:
    all_members.add(m)
    if m.startswith(component):
        members.add(m)
for lib in args.libs:
    members.add("lib/{}".format(lib))

# print all crates that need to be deleted
for m in all_members.difference(members):
    print(m)

if args.output is not None:
    data["workspace"]["members"] = sorted(members)
    # delete default-members
    data["workspace"].pop("default-members", None)
    root_dir = os.path.dirname(os.path.abspath(input_file))
    prune_unused_workspace_dependencies(data, root_dir, members)
    with open(args.output, 'w') as f:
        toml.dump(data, f)
