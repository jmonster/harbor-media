#!/usr/bin/env python3
"""Reject hash, checksum and digest calls that no reader needs.

Every file in the index that calls a hash API must be listed in the repository's
`hash-allowlist` as `path<TAB>what reads the value`, and every entry must still
name such a file. Paths may be fnmatch patterns. A reader beginning `VIOLATION:`
records a hash that must go and says what removing it takes; every run lists
them. Run from a repository root, or pass one; the pre-commit hook runs it on
what is being committed.
"""
import fnmatch
import pathlib
import re
import subprocess
import sys

HASH_API = re.compile(
    r"\b(sha1|sha224|sha256|sha384|sha512|md5|crc32|crc64|xxhash|xxh3|xxh64|blake2b?|blake3|fnv|murmur|maphash|ed25519_dalek)\b"
    r"|hashlib\.|createHash\(|crypto\.subtle\.digest|\bSHA256\b|\bSHA1\b|\bSHA512\b|Insecure\.|CC_SHA|\bshasum\b"
    r"|sha256sum|openssl dgst|Bun\.hash",
    re.IGNORECASE)
SKIPPED = ("*.lock", "*.md", "Cargo.toml", "*/Cargo.toml", "*/bun.lock", "bun.lock", "go.sum", "*/go.sum", "Package.resolved", "*/Package.resolved", "scripts/check-hashes.py",
           "hash-allowlist")


def indexed_matches(root):
    """Files in the index with at least one hash API line, and one such line each."""
    result = subprocess.run(["git", "-C", str(root), "grep", "--cached", "-I", "-n", "-i", "-P", HASH_API.pattern],
                            capture_output=True, text=True)
    if result.returncode not in (0, 1):
        raise SystemExit("check-hashes: git grep failed: " + result.stderr.strip())
    matches = {}
    for line in result.stdout.splitlines():
        path, number, text = line.split(":", 2)
        if not any(fnmatch.fnmatch(path, pattern) for pattern in SKIPPED):
            matches.setdefault(path, f"{path}:{number}: {text.strip()[:160]}")
    return matches


def allowlist(root):
    path = pathlib.Path(root) / "hash-allowlist"
    entries = []
    for number, line in enumerate(path.read_text().splitlines() if path.exists() else [], 1):
        if not line.strip() or line.startswith("#"):
            continue
        pattern, _, reader = line.partition("\t")
        if not reader.strip():
            raise SystemExit(f"check-hashes: hash-allowlist:{number} names no reader for {pattern}")
        entries.append((pattern, reader.strip()))
    return entries


def main():
    root = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else ".").resolve()
    matches, entries = indexed_matches(root), allowlist(root)
    unlisted = [line for path, line in sorted(matches.items())
                if not any(fnmatch.fnmatch(path, pattern) for pattern, _ in entries)]
    stale = [pattern for pattern, _ in entries if not any(fnmatch.fnmatch(path, pattern) for path in matches)]
    violations = [(pattern, reader) for pattern, reader in entries if reader.startswith("VIOLATION:")]
    for pattern, reader in violations:
        print(f"hash to remove: {pattern}: {reader[len('VIOLATION:'):].strip()}")
    for line in unlisted:
        print("unlisted hash: " + line, file=sys.stderr)
    for pattern in stale:
        print("stale hash-allowlist entry: " + pattern, file=sys.stderr)
    if unlisted or stale:
        print("A hash exists only where something reads its value (a signature or MAC, a credential verifier, a pin on\n"
              "third-party code we download and run, a format that requires it, or a content address that dedupes or\n"
              "skips transfers). Remove the hash, or list the file in hash-allowlist with that reader; remove entries\n"
              "whose hashes are gone.", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
