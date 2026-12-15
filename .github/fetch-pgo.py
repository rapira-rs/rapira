"""Fetch and validate a published Linux PGO profile matching the active rustc and LLVM version."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

INDEX_SCHEMA = "rapira-pgo-index/1"
DEFAULT_RELEASE_BASE = "https://github.com/rapira-rs/benchmarks/releases/download/pgo"
DEFAULT_INDEX_URL = f"{DEFAULT_RELEASE_BASE}/pgo-index.json"
LINUX_TARGETS = frozenset({"x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"})
ASSET_RE = re.compile(r"^pgo-[0-9a-f]{7}-linux-(?:x86_64|aarch64)\.tar\.gz$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
COMMIT_RE = re.compile(r"^[0-9a-f]{7,40}$")
ARCHIVE_MEMBERS = frozenset({"merged.profdata", "pgo.json"})


class ProfileUnavailableError(RuntimeError):
    """Raised when no compatible profile can be retrieved from the index."""


class ProfileIntegrityError(RuntimeError):
    """Raised when a fetched profile fails checksum, archive, or metadata validation."""


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(1 << 20)
            if not chunk:
                break
            digest.update(chunk)
    return digest.hexdigest()


def parse_rustc_vv(text: str) -> tuple[str, str, str]:
    lines = [line.strip() for line in text.splitlines() if line.strip()]
    if not lines or not lines[0].startswith("rustc "):
        raise RuntimeError("rustc -vV output is missing the rustc banner")
    fields: dict[str, str] = {}
    for line in lines[1:]:
        if ":" in line:
            key, value = line.split(":", 1)
            fields[key.strip()] = value.strip()
    release = fields.get("release", "")
    llvm_version = fields.get("LLVM version", "")
    if not release:
        raise RuntimeError("rustc -vV output is missing release")
    if not llvm_version:
        raise RuntimeError("rustc -vV output is missing LLVM version")
    return lines[0], release, llvm_version


def detect_rustc() -> tuple[str, str, str]:
    proc = subprocess.run(["rustc", "-vV"], text=True, capture_output=True, check=False)
    if proc.returncode != 0:
        raise RuntimeError(f"rustc -vV failed with exit {proc.returncode}: {proc.stderr.strip()}")
    return parse_rustc_vv(proc.stdout)


def fetch_bytes(url: str, *, retries: int = 3, timeout: float = 30.0) -> bytes:
    last_exc: Exception | None = None
    for attempt in range(retries):
        req = urllib.request.Request(url, headers={"User-Agent": "rapira-fetch-pgo"})
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                return resp.read()
        except urllib.error.HTTPError as exc:
            if exc.code == 404 or (400 <= exc.code < 500 and exc.code != 429):
                raise
            last_exc = exc
        except (urllib.error.URLError, TimeoutError, OSError) as exc:
            last_exc = exc
        if attempt + 1 < retries:
            time.sleep(2**attempt)
    assert last_exc is not None
    raise last_exc


def select_profile(index: dict, *, target: str, rustc_release: str, llvm_version: str) -> dict | None:
    if not isinstance(index, dict) or index.get("schema") != INDEX_SCHEMA:
        raise ProfileUnavailableError(f"unsupported PGO index schema {index.get('schema') if isinstance(index, dict) else type(index).__name__!r}")
    profiles = index.get("profiles")
    if not isinstance(profiles, list):
        raise ProfileUnavailableError("PGO index profiles field is not a list")

    matches: list[dict] = []
    for row in profiles:
        if not isinstance(row, dict):
            continue
        if row.get("target") != target:
            continue
        if row.get("rustc_release") != rustc_release or row.get("llvm_version") != llvm_version:
            continue
        asset = row.get("asset")
        sha = row.get("sha")
        asset_sha256 = row.get("asset_sha256")
        profdata_sha256 = row.get("profdata_sha256")
        created_at = row.get("created_at")
        if (
            not isinstance(asset, str)
            or not ASSET_RE.fullmatch(asset)
            or not isinstance(sha, str)
            or not COMMIT_RE.fullmatch(sha)
            or not isinstance(asset_sha256, str)
            or not SHA256_RE.fullmatch(asset_sha256)
            or not isinstance(profdata_sha256, str)
            or not SHA256_RE.fullmatch(profdata_sha256)
            or not isinstance(created_at, str)
            or not created_at
        ):
            continue
        matches.append(row)

    if not matches:
        return None
    matches.sort(key=lambda row: (row["created_at"], row["sha"]), reverse=True)
    return matches[0]


def format_available(index: dict) -> str:
    profiles = index.get("profiles") if isinstance(index, dict) else None
    if not isinstance(profiles, list) or not profiles:
        return "none"
    seen: list[str] = []
    for row in profiles:
        if not isinstance(row, dict):
            continue
        label = f"{row.get('target', '?')} rustc {row.get('rustc_release', '?')} / LLVM {row.get('llvm_version', '?')}"
        if label not in seen:
            seen.append(label)
    return ", ".join(seen) if seen else "none"


def extract_and_verify(
    archive_path: Path,
    dest_dir: Path,
    entry: dict,
    *,
    rustc_banner: str,
    rustc_release: str,
    llvm_version: str,
) -> tuple[Path, Path]:
    actual_archive_sha = sha256_file(archive_path)
    if actual_archive_sha != entry["asset_sha256"]:
        raise ProfileIntegrityError(
            f"SHA-256 mismatch for {entry['asset']}: expected {entry['asset_sha256']}, got {actual_archive_sha}"
        )

    staging = Path(tempfile.mkdtemp(prefix="pgo-extract-", dir=str(dest_dir.parent)))
    try:
        try:
            with tarfile.open(archive_path, "r:gz") as tar:
                members = tar.getmembers()
                names = {m.name for m in members}
                if names != ARCHIVE_MEMBERS:
                    raise ProfileIntegrityError(
                        f"unexpected archive members in {entry['asset']}: {sorted(names)}"
                    )
                for member in members:
                    if not member.isfile():
                        raise ProfileIntegrityError(f"non-regular archive member {member.name!r} in {entry['asset']}")
                    extracted = tar.extractfile(member)
                    if extracted is None:
                        raise ProfileIntegrityError(f"failed to read {member.name!r} from {entry['asset']}")
                    with extracted, (staging / member.name).open("wb") as out:
                        shutil.copyfileobj(extracted, out)
        except (tarfile.TarError, OSError) as exc:
            raise ProfileIntegrityError(f"failed to extract {entry['asset']}: {exc}") from None

        profdata_path = staging / "merged.profdata"
        actual_profdata_sha = sha256_file(profdata_path)
        if actual_profdata_sha != entry["profdata_sha256"]:
            raise ProfileIntegrityError(
                f"merged.profdata SHA-256 mismatch in {entry['asset']}: expected {entry['profdata_sha256']}, got {actual_profdata_sha}"
            )

        try:
            meta = json.loads((staging / "pgo.json").read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as exc:
            raise ProfileIntegrityError(f"invalid pgo.json in {entry['asset']}: {exc}") from None

        expected_meta = {
            "sha": entry["sha"],
            "target": entry["target"],
            "rustc_release": rustc_release,
            "llvm_version": llvm_version,
            "profdata_sha256": entry["profdata_sha256"],
        }
        for key, expected in expected_meta.items():
            if meta.get(key) != expected:
                raise ProfileIntegrityError(
                    f"pgo.json {key} mismatch in {entry['asset']}: expected {expected!r}, got {meta.get(key)!r}"
                )

        provenance = {
            "profile_sha": entry["sha"],
            "profile_asset": entry["asset"],
            "profile_asset_sha256": entry["asset_sha256"],
            "profdata_sha256": entry["profdata_sha256"],
            "target": entry["target"],
            "created_at": entry["created_at"],
            "rustc": rustc_banner,
            "rustc_release": rustc_release,
            "llvm_version": llvm_version,
        }
        (staging / "provenance.json").write_text(json.dumps(provenance, indent=2) + "\n", encoding="utf-8")

        if dest_dir.exists():
            shutil.rmtree(dest_dir)
        staging.rename(dest_dir)
    except BaseException:
        shutil.rmtree(staging, ignore_errors=True)
        raise

    return (dest_dir / "merged.profdata").resolve(), (dest_dir / "provenance.json").resolve()


def write_outputs(output_path: Path | None, values: dict[str, str]) -> None:
    if output_path is None:
        return
    with output_path.open("a", encoding="utf-8") as f:
        for key, value in values.items():
            if "\n" in value or "\r" in value:
                raise RuntimeError(f"output {key} contains a newline")
            f.write(f"{key}={value}\n")


def resolve_pgo(
    *,
    mode: str,
    target: str,
    out_root: Path,
    index_url: str = DEFAULT_INDEX_URL,
    release_base_url: str = DEFAULT_RELEASE_BASE,
    rustc_info: tuple[str, str, str] | None = None,
    fetcher=fetch_bytes,
) -> dict[str, str]:
    disabled = {
        "enabled": "false",
        "profdata": "",
        "provenance": "",
        "profile_sha": "",
        "profile_asset": "",
    }
    if mode not in ("required", "auto", "off"):
        raise ValueError(f"invalid PGO mode {mode!r}; expected required, auto, or off")
    if mode == "off":
        print("PGO disabled (mode=off)")
        return disabled
    if target not in LINUX_TARGETS:
        raise ValueError(f"unsupported PGO target {target!r}")

    rustc_banner, rustc_release, llvm_version = rustc_info or detect_rustc()

    try:
        try:
            raw_index = fetcher(index_url)
        except (urllib.error.URLError, TimeoutError, OSError) as exc:
            raise ProfileUnavailableError(f"failed to fetch PGO index from {index_url}: {exc}") from None
        try:
            index = json.loads(raw_index.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise ProfileUnavailableError(f"invalid JSON in PGO index {index_url}: {exc}") from None

        entry = select_profile(index, target=target, rustc_release=rustc_release, llvm_version=llvm_version)
        if entry is None:
            raise ProfileUnavailableError(
                f"no PGO profile matches {target} rustc {rustc_release} / LLVM {llvm_version} "
                f"(available: {format_available(index)})"
            )
    except ProfileUnavailableError as exc:
        if mode == "required":
            print(f"::error::{exc}", file=sys.stderr)
            raise
        print(f"::warning::{exc}; falling back to non-PGO build", file=sys.stderr)
        return disabled

    out_root.mkdir(parents=True, exist_ok=True)
    asset_url = f"{release_base_url.rstrip('/')}/{entry['asset']}"
    try:
        raw_archive = fetcher(asset_url)
    except (urllib.error.URLError, TimeoutError, OSError) as exc:
        if mode == "required":
            print(f"::error::failed to download {asset_url}: {exc}", file=sys.stderr)
            raise ProfileUnavailableError(f"failed to download {asset_url}: {exc}") from None
        print(f"::warning::failed to download {asset_url}: {exc}; falling back to non-PGO build", file=sys.stderr)
        return disabled

    fd, tmp_name = tempfile.mkstemp(prefix="pgo-dl-", suffix=".tar.gz", dir=str(out_root))
    tmp_archive = Path(tmp_name)
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(raw_archive)
        dest_dir = out_root / entry["profdata_sha256"][:16]
        profdata_path, provenance_path = extract_and_verify(
            tmp_archive,
            dest_dir,
            entry,
            rustc_banner=rustc_banner,
            rustc_release=rustc_release,
            llvm_version=llvm_version,
        )
    except ProfileIntegrityError as exc:
        print(f"::error::{exc}", file=sys.stderr)
        raise
    finally:
        tmp_archive.unlink(missing_ok=True)

    print(
        f"Using PGO profile {entry['asset']} (commit {entry['sha'][:7]}, "
        f"rustc {rustc_release}, LLVM {llvm_version})"
    )
    return {
        "enabled": "true",
        "profdata": str(profdata_path),
        "provenance": str(provenance_path),
        "profile_sha": entry["sha"],
        "profile_asset": entry["asset"],
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Resolve and verify a Linux PGO profile for release builds.")
    parser.add_argument("--mode", required=True, choices=("required", "auto", "off"))
    parser.add_argument("--target", required=True)
    parser.add_argument("--out-root", required=True)
    parser.add_argument("--index-url", default=DEFAULT_INDEX_URL)
    parser.add_argument("--release-base-url", default=DEFAULT_RELEASE_BASE)
    parser.add_argument("--github-output", default="")
    args = parser.parse_args(argv)

    try:
        outputs = resolve_pgo(
            mode=args.mode,
            target=args.target,
            out_root=Path(args.out_root),
            index_url=args.index_url,
            release_base_url=args.release_base_url,
        )
        write_outputs(Path(args.github_output) if args.github_output else None, outputs)
    except (ValueError, RuntimeError) as exc:
        if not isinstance(exc, (ProfileUnavailableError, ProfileIntegrityError)):
            print(f"::error::{exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
