#!/usr/bin/env python3
"""Apply the macOS-port patches to the extracted frontend bundle (dist/).

Each patch is a pattern that must match exactly once, so a different upstream
build fails loudly instead of silently shipping unpatched. Patterns capture the
minifier's local names, which change between upstream builds.
"""
import pathlib, re, sys

DIST = pathlib.Path(__file__).resolve().parent.parent / "dist" / "assets"

PATCHES = [
    # listen$1 (main bundle, hashed filename): tell the backend when a
    # listener is registered so window-open events (login-modal-open,
    # cat-app-update-available, ...) can be delivered exactly once after the
    # page has mounted.
    # (bundle marker, pattern, replacement, text present once patched)
    (
        "async function listen$1(",
        r"handler:transformCallback\$1\(t\)\}\)\.then\((\w+)=>async\(\)=>_unlisten\$1\(e,\1\)\)\}",
        r'handler:transformCallback$1(t)}).then(\1=>(invoke$1("listener_ready",{event:e}).catch(()=>{}),async()=>_unlisten$1(e,\1)))}',
        'invoke$1("listener_ready",{event:e})',
    ),
    # Pet page: expose what it does at launch to place the pet from its stored
    # placement (apply it, keep the pet inside the screen, re-sync the hit
    # regions), so the backend can put the pet back where it was after a
    # display went away and returned (see src-tauri/src/home_display.rs).
    (
        '"wuwatappo-main-pet-placement-v1"',
        r"\{snapDockToContentOrigin:[\w$]+\}\),([\w$]+)\(\),([\w$]+)\(\),await ([\w$]+)\(\),([\w$]+)&&\(([\w$]+)=null,await ([\w$]+)\(!0\)\),",
        r"\g<0>window.__wuwaPortApplyPlacement=async()=>{\1(),\2(),await \3(),\4&&(\5=null,await \6(!0))},",
        "__wuwaPortApplyPlacement",
    ),
]

def find_bundle(marker: str) -> pathlib.Path:
    hits = [p for p in DIST.glob("*.js") if marker in p.read_text(encoding="utf-8")]
    if len(hits) != 1:
        print(f"expected exactly one bundle containing {marker!r}, found {len(hits)}", file=sys.stderr)
        sys.exit(1)
    return hits[0]

def main():
    for marker, pattern, replacement, applied in PATCHES:
        p = find_bundle(marker)
        name = p.name
        s = p.read_text(encoding="utf-8")
        if applied in s:
            print(f"{name}: already patched")
            continue
        patched, n = re.subn(pattern, replacement, s)
        if n != 1:
            print(f"{name}: expected 1 match, found {n}", file=sys.stderr)
            sys.exit(1)
        p.write_text(patched, encoding="utf-8")
        print(f"{name}: patched")

if __name__ == "__main__":
    main()
