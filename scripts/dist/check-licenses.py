#!/usr/bin/env python3
"""Check the license files of a built tree (usr/share/licenses/evorch/).

1. Every entry of license-files.txt is present, non-empty and byte-identical to its source
   (`cef` entries are compared with --cef when given; scripts/dist/verify-tree.sh compares them
   with the pinned archive through `setup-cef.sh --licenses-check`).
2. Each graph's THIRD_PARTY_LICENSES document names exactly the packages of its `cargo tree`.
3. Every package's attached texts are non-empty and satisfy its license expression.
4. Every attached license is one of about.toml's accepted ones, and none is GPL family.
5. THIRD_PARTY_NOTICES.md has the Inter and the CEF / Chromium sections.

Every problem is printed; any problem exits 1.
"""

import argparse
import json
import re
import sys
import tomllib
from html.parser import HTMLParser
from pathlib import Path

GRAPHS = ("native", "gui", "web")
NOTICE_HEADINGS = {
    "Inter": r"^#{1,6}\s+Inter\b",
    "CEF / Chromium": r"^#{1,6}\s+CEF\s*/\s*Chromium\b",
}
GPL_FAMILY = re.compile(r"^[AL]?GPL-")


class Blocks(HTMLParser):
    """The `<section data-license data-used-by>` blocks of about.hbs, with their `<pre>` text."""

    def __init__(self):
        super().__init__()
        self.blocks = []
        self.in_pre = False

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if tag == "section" and "data-license" in attrs:
            used_by = (attrs.get("data-used-by") or "").split()
            self.blocks.append({"id": attrs["data-license"], "used_by": used_by, "text": ""})
        elif tag == "pre":
            self.in_pre = True

    def handle_endtag(self, tag):
        if tag == "pre":
            self.in_pre = False

    def handle_data(self, data):
        if self.in_pre and self.blocks:
            self.blocks[-1]["text"] += data


def parse_expression(expression):
    """An SPDX expression as nested ("or"|"and", [...]), ("with", id, exception) or an id.

    `/` is the old spelling of `OR` in Cargo manifests. Raises ValueError on anything else.
    """
    tokens = re.findall(r"\(|\)|/|[^\s()/]+", expression)
    position = 0

    def peek():
        return tokens[position] if position < len(tokens) else None

    def take():
        nonlocal position
        token = peek()
        position += 1
        return token

    def identifier():
        token = take()
        if token is None or not re.fullmatch(r"[A-Za-z0-9.+-]+", token) or token in ("AND", "OR", "WITH"):
            raise ValueError(expression)
        return token

    def atom():
        if peek() == "(":
            take()
            node = either()
            if take() != ")":
                raise ValueError(expression)
            return node
        name = identifier()
        if peek() == "WITH":
            take()
            return ("with", name, identifier())
        return name

    def both():
        nodes = [atom()]
        while peek() == "AND":
            take()
            nodes.append(atom())
        return nodes[0] if len(nodes) == 1 else ("and", nodes)

    def either():
        nodes = [both()]
        while peek() in ("OR", "/"):
            take()
            nodes.append(both())
        return nodes[0] if len(nodes) == 1 else ("or", nodes)

    node = either()
    if position != len(tokens):
        raise ValueError(expression)
    return node


def satisfied(node, attached):
    if isinstance(node, str):
        return node in attached
    if node[0] == "with":
        _, name, exception = node
        return f"{name} WITH {exception}" in attached or (name in attached and exception in attached)
    results = (satisfied(child, attached) for child in node[1])
    return all(results) if node[0] == "and" else any(results)


def package_set(tree_lines, members):
    """`cargo tree --prefix none --format {p}` lines as `name@version`, without the workspace."""
    packages = set()
    for line in tree_lines:
        line = re.sub(r" \(.*\)$", "", line.strip())
        if line:
            packages.add(line.replace(" v", "@", 1))
    return packages - members


def check_files(args, metadata, shipped, problems):
    directories = {}
    for package in metadata["packages"]:
        key = f"{package['name']}@{package['version']}"
        directories[key] = Path(package["manifest_path"]).parent
    for number, line in enumerate(Path(args.files).read_text().splitlines(), 1):
        fields = line.split("#", 1)[0].split()
        if not fields:
            continue
        kind = fields[0]
        if kind == "repo" and len(fields) == 4 and fields[2] == "->":
            source, destination = Path(args.repo) / fields[1], fields[3]
        elif kind == "cef" and len(fields) == 4 and fields[2] == "->":
            source = Path(args.cef) / fields[1] if args.cef else None
            destination = fields[3]
        elif kind == "dep" and len(fields) == 5 and fields[3] == "->":
            package, destination = fields[1], fields[4]
            if package not in shipped:
                problems.append(f"{package} of license-files.txt is not in the native or gui graph")
            if package not in directories:
                problems.append(f"{package} of license-files.txt is not a locked package")
                continue
            source = directories[package] / fields[2]
        else:
            problems.append(f"license-files.txt:{number}: not an entry: {line}")
            continue
        shipped_file = Path(args.licenses) / destination
        if not shipped_file.is_file() or shipped_file.stat().st_size == 0:
            problems.append(f"{destination} is missing or empty")
        elif source is not None:
            if not source.is_file():
                problems.append(f"the source of {destination} is missing: {source}")
            elif source.read_bytes() != shipped_file.read_bytes():
                problems.append(f"{destination} differs from {source}")


def check_document(graph, path, expected, licenses, accepted, problems):
    if not path.is_file():
        problems.append(f"{path.name} is missing")
        return
    parser = Blocks()
    parser.feed(path.read_text())
    parser.close()
    attached = {}
    for block in parser.blocks:
        if GPL_FAMILY.match(block["id"]):
            problems.append(f"{graph}: {block['id']} is a GPL family license: stop and ask the user")
        elif block["id"] not in accepted:
            problems.append(f"{graph}: unknown license {block['id']}")
        if not block["text"].strip():
            problems.append(f"{graph}: {block['id']} has an empty text for {' '.join(block['used_by'])}")
            continue
        for package in block["used_by"]:
            attached.setdefault(package, set()).add(block["id"])
    named = {package for block in parser.blocks for package in block["used_by"]}
    for package in sorted(expected - named):
        problems.append(f"{graph}: {package} is missing")
    for package in sorted(named - expected):
        problems.append(f"{graph}: {package} is not in the graph")
    for package in sorted(expected & named):
        expression = licenses.get(package)
        if not expression:
            problems.append(f"{graph}: {package} has no license expression")
            continue
        try:
            node = parse_expression(expression)
        except ValueError:
            problems.append(f"{graph}: {package}: cannot parse the license expression {expression!r}")
            continue
        if not satisfied(node, attached.get(package, set())):
            texts = ", ".join(sorted(attached.get(package, set()))) or "none"
            problems.append(f"{graph}: {package}: {expression!r} is not covered by the texts {texts}")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--licenses", required=True, help="usr/share/licenses/evorch of the tree")
    parser.add_argument("--repo", required=True, help="the source checkout at S")
    parser.add_argument("--files", required=True, help="license-files.txt")
    parser.add_argument("--about", required=True, help="about.toml")
    parser.add_argument("--metadata", required=True, help="cargo metadata --format-version 1 output")
    parser.add_argument("--graphs", required=True, help="directory of native.tree, gui.tree, web.tree")
    parser.add_argument("--cef", help="directory of the pinned archive's license files")
    args = parser.parse_args()

    metadata = json.loads(Path(args.metadata).read_text())
    with open(args.about, "rb") as file:
        accepted = set(tomllib.load(file)["accepted"])
    member_ids = set(metadata["workspace_members"])
    members, licenses = set(), {}
    for package in metadata["packages"]:
        key = f"{package['name']}@{package['version']}"
        licenses[key] = package.get("license")
        if package["id"] in member_ids:
            members.add(key)
    expected = {
        graph: package_set((Path(args.graphs) / f"{graph}.tree").read_text().splitlines(), members)
        for graph in GRAPHS
    }

    problems = []
    check_files(args, metadata, expected["native"] | expected["gui"], problems)
    for graph in GRAPHS:
        path = Path(args.licenses) / f"THIRD_PARTY_LICENSES-{graph}.html"
        check_document(graph, path, expected[graph], licenses, accepted, problems)
    notices = Path(args.licenses) / "THIRD_PARTY_NOTICES.md"
    text = notices.read_text() if notices.is_file() else ""
    for name, heading in NOTICE_HEADINGS.items():
        if not re.search(heading, text, re.MULTILINE):
            problems.append(f"THIRD_PARTY_NOTICES.md has no {name} section")

    for problem in problems:
        print(f"check-licenses: {problem}", file=sys.stderr)
    if problems:
        sys.exit(1)
    counts = ", ".join(f"{graph} {len(expected[graph])}" for graph in GRAPHS)
    print(f"check-licenses: the fixed files and the documents are complete ({counts} packages)")


if __name__ == "__main__":
    main()
