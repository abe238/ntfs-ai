#!/usr/bin/env python3
"""Write THIRD-PARTY-LICENSES.md: every crate linked into the ntfs-ai binary,
with its license and the license and notice files it ships.

    scripts/third-party-licenses.py          # rewrite the file
    scripts/third-party-licenses.py --check  # exit 1 if it is out of date
"""
import json, os, subprocess, sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "THIRD-PARTY-LICENSES.md")
LICENSE_PREFIXES = ("license", "licence", "copying", "notice", "unlicense", "copyright")


def linked_packages():
    """Normal (non-dev, non-build) dependencies of ntfs-ai, for the host target."""
    meta = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform",
         subprocess.check_output(["rustc", "-vV"], text=True).split("host: ")[1].split()[0]],
        cwd=ROOT))
    pkgs = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    root = meta["resolve"]["root"]
    seen, todo = set(), [root]
    while todo:
        nid = todo.pop()
        for dep in nodes[nid]["deps"]:
            if any(k["kind"] is None for k in dep["dep_kinds"]) and dep["pkg"] not in seen:
                seen.add(dep["pkg"])
                todo.append(dep["pkg"])
    return sorted((pkgs[i] for i in seen), key=lambda p: (p["name"], p["version"]))


def render():
    out = ["# Third-party licenses", "",
           "Every crate linked into the `ntfs-ai` binary, with its license and the license and notice",
           "files it ships. Written by `scripts/third-party-licenses.py`; do not edit by hand.",
           "`ntfs-ai`'s own license is in LICENSE-MIT and LICENSE-APACHE; see also NOTICE.", "",
           "| Crate | Version | License |", "|---|---|---|"]
    pkgs = linked_packages()
    for p in pkgs:
        out.append(f"| {p['name']} | {p['version']} | {p.get('license') or 'see files below'} |")
    for p in pkgs:
        d = os.path.dirname(p["manifest_path"])
        files = sorted(f for f in os.listdir(d) if f.lower().startswith(LICENSE_PREFIXES) and os.path.isfile(os.path.join(d, f)))
        out += ["", f"## {p['name']} {p['version']}", ""]
        if not files:
            out.append(f"License: {p.get('license')}. The crate ships no license file.")
        for f in files:
            text = open(os.path.join(d, f), encoding="utf-8", errors="replace").read().rstrip()
            out += [f"### {f}", "", "```text", text.replace("```", "'''"), "```", ""]
    return "\n".join(out).rstrip() + "\n"


if __name__ == "__main__":
    text = render()
    if "--check" in sys.argv:
        current = open(OUT, encoding="utf-8").read() if os.path.exists(OUT) else ""
        if current != text:
            sys.exit("THIRD-PARTY-LICENSES.md is out of date: run scripts/third-party-licenses.py")
        sys.exit(0)
    open(OUT, "w", encoding="utf-8").write(text)
    print(f"wrote {OUT}")
