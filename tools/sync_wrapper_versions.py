#!/usr/bin/env python3
"""Stamp every wrapper's version from [workspace.package].version in Cargo.toml.

    sync_wrapper_versions.py            write the version into every wrapper
    sync_wrapper_versions.py --check    exit 1 if any wrapper disagrees

Cargo.toml is the only place the version is chosen. Each package registry
reads the version from its own file (pyproject.toml, package.json,
pubspec.yaml, ...), and a registry never takes a version back, so a stale
file publishes nothing new or the wrong thing. The release workflow runs
`--check` first and refuses the whole release on any mismatch.

Kotlin reads Cargo.toml itself and is not listed. Standard library only.
"""
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
W = ROOT / 'dist' / 'bindings' / 'wrappers'

# (file, pattern with one group around the version, replacement template)
LINES = [
    (W / 'python' / 'pyproject.toml', r'^version = "([^"]+)"', 'version = "{v}"'),
    (W / 'python' / 'python' / 'sekejap' / '__init__.py', r'^__version__ = "([^"]+)"', '__version__ = "{v}"'),
    (W / 'dart' / 'pubspec.yaml', r'^version: (\S+)', 'version: {v}'),
    (W / 'csharp' / 'Sekejap' / 'Sekejap.csproj', r'<Version>([^<]+)</Version>', '<Version>{v}</Version>'),
    (W / 'kotlin' / 'src' / 'test' / 'kotlin' / 'life' / 'sekejap' / 'SekejapTest.kt',
     r'assertEquals\("([^"]+)", Db\.version\(\)\)', 'assertEquals("{v}", Db.version())'),
    (W / 'kotlin' / 'src' / 'test' / 'kotlin' / 'life' / 'sekejap' / 'SekejapJavaInteropTest.kt',
     r'assertContains\(log, "version=([^"]+)"\)', 'assertContains(log, "version={v}")'),
]


def cargo_version():
    text = (ROOT / 'Cargo.toml').read_text()
    m = re.search(r'^version = "([^"]+)"', text, re.M)
    if not m:
        raise SystemExit('Cargo.toml has no [workspace.package] version line')
    return m.group(1)


def node_files():
    """package.json and the two root entries of package-lock.json."""
    out = []
    for name in ['package.json', 'package-lock.json']:
        path = W / 'node' / name
        data = json.loads(path.read_text())
        found = [data.get('version')]
        if name == 'package-lock.json':
            found.append(data.get('packages', {}).get('', {}).get('version'))
        out.append((path, data, found))
    return out


def rockspec():
    specs = sorted((W / 'lua').glob('sekejap-*-1.rockspec'))
    if len(specs) != 1:
        raise SystemExit(f'expected one Lua rockspec, found {len(specs)}')
    return specs[0]


def check(v):
    wrong = []
    for path, pattern, _ in LINES:
        m = re.search(pattern, path.read_text(), re.M)
        if not m or m.group(1) != v:
            wrong.append(f'{path.relative_to(ROOT)}: {m.group(1) if m else "no version"}')
    for path, _, found in node_files():
        for value in found:
            if value != v:
                wrong.append(f'{path.relative_to(ROOT)}: {value}')
    spec = rockspec()
    text = spec.read_text()
    if spec.name != f'sekejap-{v}-1.rockspec' or f'version = "{v}-1"' not in text or f'tag = "v{v}"' not in text:
        wrong.append(f'{spec.relative_to(ROOT)}: not {v}')
    return wrong


def stamp(v):
    old_versions = set()
    for path, pattern, template in LINES:
        text = path.read_text()
        m = re.search(pattern, text, re.M)
        if not m:
            raise SystemExit(f'{path.relative_to(ROOT)}: no version line')
        old_versions.add(m.group(1))
        path.write_text(re.sub(pattern, template.format(v=v), text, count=1, flags=re.M))
    for path, data, found in node_files():
        old_versions.update(x for x in found if x)
        data['version'] = v
        if path.name == 'package-lock.json' and '' in data.get('packages', {}):
            data['packages']['']['version'] = v
        path.write_text(json.dumps(data, indent=2, ensure_ascii=False) + '\n')
    spec = rockspec()
    named = re.search(r'sekejap-(.+)-1\.rockspec', spec.name)
    if not named:
        raise SystemExit(f'{spec.name}: not a sekejap rockspec name')
    old = named.group(1)
    old_versions.add(old)
    text = spec.read_text().replace(f'version = "{old}-1"', f'version = "{v}-1"').replace(f'tag = "v{old}"', f'tag = "v{v}"')
    target = spec.with_name(f'sekejap-{v}-1.rockspec')
    if target != spec:
        subprocess.run(['git', 'mv', str(spec), str(target)], cwd=ROOT, check=True)
    target.write_text(text)
    # The READMEs show the install line of the current version.
    old_versions.discard(v)
    for readme in (ROOT / 'dist' / 'bindings').rglob('README.md'):
        text = readme.read_text()
        new = text
        for old in old_versions:
            new = new.replace(old, v)
        if new != text:
            readme.write_text(new)
    return sorted(old_versions)


def main():
    v = cargo_version()
    if '--check' in sys.argv[1:]:
        wrong = check(v)
        for line in wrong:
            print(f'::error::{line} (Cargo.toml says {v})')
        if wrong:
            print(f'Run tools/sync_wrapper_versions.py to stamp {v} into every wrapper.')
            sys.exit(1)
        print(f'every wrapper says {v}')
        return
    print(f'stamped {v} over {", ".join(stamp(v)) or "nothing"}')
    wrong = check(v)
    if wrong:
        raise SystemExit('still wrong after stamping: ' + '; '.join(wrong))


if __name__ == '__main__':
    main()
