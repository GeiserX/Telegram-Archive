"""Fail unless a pushed manifest list carries every promised architecture.

Reads the image index JSON on stdin and exits nonzero unless linux/amd64
and linux/arm64 are both present. 8.1.0 and everything before it shipped
amd64-only while the workflows stayed green - QEMU was set up,
`platforms:` was not (#337). Green must mean "both architectures are
actually in the registry", so the publish workflows read the manifest back
and gate on it.

With an expected digest as the second argument, the index must also be that
digest. From 10.0.0 one build is published under two repository names, so
this check is what proves both names serve the same images. The digest
comes from `docker buildx imagetools inspect --format '{{json .Manifest}}'`,
which adds it to the index; raw manifest bytes carry no digest, so an
expected digest with raw input fails instead of passing unchecked.

Usage:
  docker buildx imagetools inspect --raw "$tag" | python3 check_manifest_arches.py "$tag"
  docker buildx imagetools inspect --format '{{json .Manifest}}' "$tag" \\
    | python3 check_manifest_arches.py "$tag" "$digest"
"""

import json
import sys

REQUIRED = {"linux/amd64", "linux/arm64"}


def main() -> int:
    tag = sys.argv[1] if len(sys.argv) > 1 else "<image>"
    expected = sys.argv[2] if len(sys.argv) > 2 else None
    data = json.load(sys.stdin)
    archs = set()
    for m in data.get("manifests", []):
        p = m.get("platform") or {}
        # Provenance/SBOM attestations ride along as unknown/unknown.
        if p.get("os", "unknown") != "unknown":
            archs.add(p.get("os", "") + "/" + p.get("architecture", ""))
    print(tag + ": " + (", ".join(sorted(archs)) or "no platform manifests"))
    failed = False
    missing = sorted(REQUIRED - archs)
    if missing:
        print("::error::" + tag + " is missing " + ", ".join(missing))
        failed = True
    if expected is not None:
        actual = data.get("digest")
        if not expected.startswith("sha256:") or actual != expected:
            print(f"::error::{tag} is {actual or 'an index without a digest'}, expected {expected or 'a digest'}")
            failed = True
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
