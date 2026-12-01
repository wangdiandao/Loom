#!/usr/bin/env python3
"""Release validation, checksum verification, and GitHub Release publishing for Loom."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
import tomllib
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

USER_AGENT = "loom-release-workflow/1.0 (+https://github.com/wangdiandao/Loom)"

INTERNAL_WORKSPACE_DEPS: list[str] = [
    "loom-types",
    "loom-config",
    "loom-pal-api",
    "loom-pal-windows",
    "loom-pal-macos",
    "loom-pal-linux",
    "loom-pal",
    "loom-engine",
    "loom-ui-kit",
]

SEMVER_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?$")
COMPARE_URL_RE = re.compile(r"https://github\.com/[^/\s]+/[^/\s]+/compare/[^\s)\]`]+")


def fail(message: str) -> None:
    print(f"error: {message}", file=sys.stderr)
    raise SystemExit(1)


def run(
    cmd: list[str],
    *,
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
    capture: bool = False,
) -> subprocess.CompletedProcess[str]:
    print("+", " ".join(cmd), flush=True)
    result = subprocess.run(
        cmd,
        cwd=str(cwd) if cwd else None,
        env=env,
        text=True,
        capture_output=capture,
    )
    if result.returncode != 0:
        if capture:
            if result.stdout:
                print(result.stdout, file=sys.stderr)
            if result.stderr:
                print(result.stderr, file=sys.stderr)
        fail(f"command exited with status {result.returncode}: {' '.join(cmd)}")
    return result


def http_get(
    url: str,
    *,
    headers: dict[str, str] | None = None,
    timeout: int = 30,
) -> tuple[int, bytes]:
    req_headers = {"User-Agent": USER_AGENT}
    if headers:
        req_headers.update(headers)
    req = urllib.request.Request(url, headers=req_headers)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.status, resp.read()
    except urllib.error.HTTPError as err:
        body = err.read().decode("utf-8", errors="replace")
        fail(f"GET {url} failed with HTTP {err.code}: {body[:300]}")
    except urllib.error.URLError as err:
        fail(f"GET {url} failed: {err}")
    raise AssertionError("unreachable")


def write_github_output(path: str | None, outputs: dict[str, str]) -> None:
    if not path:
        return
    with open(path, "a", encoding="utf-8") as fh:
        for key, value in outputs.items():
            if "\n" in value:
                fail(f"multiline output not supported for {key}")
            fh.write(f"{key}={value}\n")


def append_summary(path: str | None, markdown: str) -> None:
    if not path:
        return
    with open(path, "a", encoding="utf-8") as fh:
        fh.write(markdown)
        if not markdown.endswith("\n"):
            fh.write("\n")


def load_toml(path: Path) -> dict[str, Any]:
    with open(path, "rb") as fh:
        return tomllib.load(fh)


def validate_workspace_manifests(repo_root: Path, version: str) -> str:
    root_manifest = load_toml(repo_root / "Cargo.toml")
    workspace = root_manifest.get("workspace", {})
    ws_pkg = workspace.get("package", {})

    actual_version = ws_pkg.get("version")
    if actual_version != version:
        fail(
            f"Cargo.toml [workspace.package].version is '{actual_version}', "
            f"expected '{version}'"
        )

    msrv = ws_pkg.get("rust-version")
    if not isinstance(msrv, str) or not msrv.strip():
        fail("Cargo.toml [workspace.package].rust-version must be declared")

    ws_deps = workspace.get("dependencies", {})
    for dep in INTERNAL_WORKSPACE_DEPS:
        entry = ws_deps.get(dep)
        if not isinstance(entry, dict) or entry.get("version") != version:
            fail(
                f"Cargo.toml [workspace.dependencies].{dep}.version must equal '{version}' "
                f"(got {entry!r})"
            )

    members = workspace.get("members", [])
    if not members:
        fail("Cargo.toml [workspace].members is empty")
    for member in members:
        member_toml = load_toml(repo_root / member / "Cargo.toml")
        pkg = member_toml.get("package", {})
        if pkg.get("version") != {"workspace": True}:
            fail(f"{member}/Cargo.toml must set version.workspace = true")
        if pkg.get("rust-version") != {"workspace": True}:
            fail(f"{member}/Cargo.toml must set rust-version.workspace = true")

    return msrv.strip()


def extract_changelog_section(
    changelog_text: str, version: str
) -> tuple[str, str, str]:
    header_re = re.compile(
        rf"^## {re.escape(version)} - (\d{{4}}-\d{{2}}-\d{{2}})\s*$",
        re.MULTILINE,
    )
    matches = list(header_re.finditer(changelog_text))
    if len(matches) != 1:
        fail(
            f"expected exactly one '## {version} - YYYY-MM-DD' heading in CHANGELOG.md, "
            f"found {len(matches)}"
        )

    match = matches[0]
    release_date = match.group(1)
    start = match.end()
    next_heading = re.search(r"^## ", changelog_text[start:], re.MULTILINE)
    end = start + next_heading.start() if next_heading else len(changelog_text)
    body = changelog_text[start:end].strip()
    if not body:
        fail(f"CHANGELOG.md section for {version} is empty")

    compare_matches = COMPARE_URL_RE.findall(body)
    expected_suffix = f"...v{version}"
    compare_url = ""
    if compare_matches:
        matching_urls = [u for u in compare_matches if u.endswith(expected_suffix)]
        if len(matching_urls) != 1:
            fail(
                f"CHANGELOG.md section for {version} has compare URLs {compare_matches}, "
                f"expected exactly one ending with '{expected_suffix}'"
            )
        compare_url = matching_urls[0]

    return release_date, body, compare_url


def verify_checksums(dist_dir: Path, expected_files: list[str]) -> list[tuple[str, int, str]]:
    sums_path = dist_dir / "SHA256SUMS.txt"
    if not sums_path.is_file():
        fail(f"checksum manifest missing: {sums_path}")

    parsed: dict[str, str] = {}
    for line in sums_path.read_text(encoding="utf-8").splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        parts = stripped.split()
        if len(parts) != 2 or not re.fullmatch(r"[0-9a-f]{64}", parts[0]):
            fail(f"malformed line in SHA256SUMS.txt: {line!r}")
        digest, filename = parts
        parsed[filename] = digest

    verified: list[tuple[str, int, str]] = []
    for filename in sorted(expected_files):
        file_path = dist_dir / filename
        if not file_path.is_file():
            fail(f"expected release artifact missing: {file_path}")
        if filename not in parsed:
            fail(f"artifact '{filename}' missing from SHA256SUMS.txt")
        actual = hashlib.sha256(file_path.read_bytes()).hexdigest()
        if actual != parsed[filename]:
            fail(
                f"SHA-256 mismatch for {filename}: "
                f"expected {parsed[filename]}, got {actual}"
            )
        verified.append((filename, file_path.stat().st_size, actual))

    extra = sorted(set(parsed) - set(expected_files))
    if extra:
        fail(f"unexpected entries in SHA256SUMS.txt: {extra}")

    return verified


def expected_windows_x64_artifacts(version: str) -> list[str]:
    return [
        f"loom-{version}-windows-x64-setup.exe",
        f"loom-{version}-windows-x64-portable.zip",
    ]


def build_update_manifest(
    repo: str,
    version: str,
    release_date: str,
    notes: str,
    verified: list[tuple[str, int, str]],
) -> dict[str, Any]:
    clean_version = version.strip().lstrip("vV")
    if not SEMVER_RE.fullmatch(clean_version):
        fail(f"invalid semantic version '{version}' (expected X.Y.Z or X.Y.Z-pre)")

    tag = f"v{clean_version}"
    artifact_key_by_filename = {
        f"loom-{clean_version}-windows-x64-setup.exe": "windows-x64-setup",
        f"loom-{clean_version}-windows-x64-portable.zip": "windows-x64-portable",
    }
    verified_by_name = {name: (size, sha) for name, size, sha in verified}

    artifacts: dict[str, dict[str, Any]] = {}
    for filename, key in artifact_key_by_filename.items():
        if filename not in verified_by_name:
            fail(f"verified artifact '{filename}' missing when building update-manifest.json")
        size, sha = verified_by_name[filename]
        artifacts[key] = {
            "filename": filename,
            "url": f"https://github.com/{repo}/releases/download/{tag}/{filename}",
            "sha256": sha,
            "size": size,
        }

    normalized_notes = notes.strip()
    return {
        "schema_version": 1,
        "version": clean_version,
        "published_at": release_date.strip(),
        "release_url": f"https://github.com/{repo}/releases/tag/{tag}",
        "notes": normalized_notes,
        "notes_en": normalized_notes,
        "notes_zh": None,
        "artifacts": artifacts,
    }


def resolve_release_date(release_date: str, repo_root: Path, version: str) -> str:
    cleaned = release_date.strip()
    if cleaned:
        return cleaned
    changelog_path = repo_root / "CHANGELOG.md"
    if changelog_path.is_file():
        changelog_text = changelog_path.read_text(encoding="utf-8")
        extracted_date, _, _ = extract_changelog_section(changelog_text, version)
        return extracted_date
    return ""


def write_update_manifest(out_path: Path, manifest: dict[str, Any]) -> None:
    out_path.parent.mkdir(parents=True, exist_ok=True)
    payload = json.dumps(manifest, indent=2, ensure_ascii=False) + "\n"
    out_path.write_text(payload, encoding="utf-8")


def cmd_generate_update_manifest(args: argparse.Namespace) -> None:
    version = args.version.strip().lstrip("vV")
    if not SEMVER_RE.fullmatch(version):
        fail(f"invalid semantic version '{args.version}' (expected X.Y.Z or X.Y.Z-pre)")

    dist_dir = Path(args.dist_dir).resolve()
    notes_path = Path(args.notes).resolve()
    if not notes_path.is_file():
        fail(f"release notes file missing: {notes_path}")

    verified = verify_checksums(dist_dir, expected_windows_x64_artifacts(version))
    repo_root = Path(args.repo_root).resolve()
    release_date = resolve_release_date(args.release_date, repo_root, version)
    notes_text = notes_path.read_text(encoding="utf-8")

    manifest = build_update_manifest(
        repo=args.repo,
        version=version,
        release_date=release_date,
        notes=notes_text,
        verified=verified,
    )
    out_path = Path(args.out).resolve() if args.out else dist_dir / "update-manifest.json"
    write_update_manifest(out_path, manifest)
    print(f"Generated update manifest: {out_path}")


def cmd_metadata(args: argparse.Namespace) -> None:
    version = args.version.strip().lstrip("vV")
    if not SEMVER_RE.fullmatch(version):
        fail(f"invalid semantic version '{args.version}' (expected X.Y.Z or X.Y.Z-pre)")

    repo_root = Path(args.repo_root).resolve()
    msrv = validate_workspace_manifests(repo_root, version)

    changelog_text = (repo_root / "CHANGELOG.md").read_text(encoding="utf-8")
    release_date, body, compare_url = extract_changelog_section(changelog_text, version)

    notes_path = Path(args.notes_out)
    notes_path.parent.mkdir(parents=True, exist_ok=True)
    notes_path.write_text(body + "\n", encoding="utf-8")

    tag = f"v{version}"
    prerelease = "true" if "-" in version else "false"
    write_github_output(
        args.github_output,
        {
            "version": version,
            "tag": tag,
            "release_date": release_date,
            "prerelease": prerelease,
            "msrv": msrv,
            "compare_url": compare_url,
        },
    )
    append_summary(
        args.summary_out,
        (
            "## Release Metadata\n\n"
            f"- **Version**: `{version}` (`{tag}`)\n"
            f"- **Date**: `{release_date}`\n"
            f"- **Prerelease**: `{prerelease}`\n"
            f"- **MSRV**: Rust `{msrv}`\n"
            f"- **Compare URL**: {compare_url or '_(initial release)_'}\n"
        ),
    )
    print(f"Validated release metadata for {tag} ({release_date}, MSRV {msrv})")


def cmd_check_ci(args: argparse.Namespace) -> None:
    token = os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN")
    if not token:
        fail("GH_TOKEN or GITHUB_TOKEN must be set for check-ci")

    url = (
        f"https://api.github.com/repos/{args.repo}/commits/{args.sha}/check-runs"
        "?per_page=100"
    )
    _, raw = http_get(
        url,
        headers={
            "Authorization": f"Bearer {token}",
            "Accept": "application/vnd.github+json",
            "X-GitHub-Api-Version": "2022-11-28",
        },
    )
    payload = json.loads(raw.decode("utf-8"))
    runs = [
        r
        for r in payload.get("check_runs", [])
        if r.get("name") == args.check_name
    ]
    runs.sort(key=lambda r: r.get("id", 0), reverse=True)

    status = "missing"
    conclusion = "none"
    html_url = ""
    if runs:
        latest = runs[0]
        status = str(latest.get("status") or "unknown")
        conclusion = str(latest.get("conclusion") or "pending")
        html_url = str(latest.get("html_url") or "")

    print(
        f"CI check '{args.check_name}' on {args.sha[:12]}: "
        f"status={status} conclusion={conclusion}"
    )
    append_summary(
        args.summary_out,
        (
            "## CI Verification\n\n"
            f"- **Check**: `{args.check_name}`\n"
            f"- **Commit**: `{args.sha}`\n"
            f"- **Status**: `{status}` / `{conclusion}`\n"
            + (f"- **Run**: {html_url}\n" if html_url else "")
        ),
    )

    if args.require_green and not (status == "completed" and conclusion == "success"):
        fail(
            f"required check '{args.check_name}' on {args.sha} is not green "
            f"(status={status}, conclusion={conclusion})"
        )


def ensure_annotated_tag(repo: str, tag: str, version: str, sha: str) -> None:
    ref_check = subprocess.run(
        ["gh", "api", f"repos/{repo}/git/ref/tags/{tag}"],
        text=True,
        capture_output=True,
    )
    if ref_check.returncode == 0:
        ref_data = json.loads(ref_check.stdout)
        obj = ref_data.get("object", {})
        target_sha = obj.get("sha")
        if obj.get("type") == "tag":
            tag_obj = json.loads(
                run(
                    ["gh", "api", f"repos/{repo}/git/tags/{target_sha}"],
                    capture=True,
                ).stdout
            )
            target_sha = tag_obj.get("object", {}).get("sha")
        if target_sha != sha:
            fail(f"tag {tag} already exists and points to {target_sha}, expected {sha}")
        print(f"Annotated tag {tag} already points to {sha}")
        return

    tag_created = run(
        [
            "gh",
            "api",
            f"repos/{repo}/git/tags",
            "-X",
            "POST",
            "-f",
            f"tag={tag}",
            "-f",
            f"message=Release Loom {tag}",
            "-f",
            f"object={sha}",
            "-f",
            "type=commit",
        ],
        capture=True,
    )
    tag_sha = json.loads(tag_created.stdout)["sha"]
    run(
        [
            "gh",
            "api",
            f"repos/{repo}/git/refs",
            "-X",
            "POST",
            "-f",
            f"ref=refs/tags/{tag}",
            "-f",
            f"sha={tag_sha}",
        ],
        capture=True,
    )
    print(f"Created annotated tag {tag} -> {sha}")


def cmd_publish_github_release(args: argparse.Namespace) -> None:
    repo = args.repo
    version = args.version.strip().lstrip("vV")
    if not SEMVER_RE.fullmatch(version):
        fail(f"invalid semantic version '{args.version}' (expected X.Y.Z or X.Y.Z-pre)")
    tag = f"v{version}"
    dist_dir = Path(args.dist_dir).resolve()

    expected_artifacts = expected_windows_x64_artifacts(version)
    verified = verify_checksums(dist_dir, expected_artifacts)

    notes_path = Path(args.notes).resolve()
    if not notes_path.is_file():
        fail(f"release notes file missing: {notes_path}")
    repo_root = Path(args.repo_root).resolve()
    release_date = resolve_release_date(args.release_date, repo_root, version)
    notes_text = notes_path.read_text(encoding="utf-8")

    manifest = build_update_manifest(
        repo=repo,
        version=version,
        release_date=release_date,
        notes=notes_text,
        verified=verified,
    )
    manifest_path = dist_dir / "update-manifest.json"
    write_update_manifest(manifest_path, manifest)
    manifest_bytes = manifest_path.read_bytes()
    manifest_sha = hashlib.sha256(manifest_bytes).hexdigest()

    upload_paths = [
        str(dist_dir / name) for name, _, _ in verified
    ] + [
        str(dist_dir / "SHA256SUMS.txt"),
        str(manifest_path),
    ]

    ensure_annotated_tag(repo, tag, version, args.sha)

    view = subprocess.run(
        ["gh", "release", "view", tag, "--repo", repo, "--json", "url,isDraft"],
        text=True,
        capture_output=True,
    )
    if view.returncode == 0:
        info = json.loads(view.stdout)
        if info.get("isDraft"):
            fail(f"GitHub Release {tag} already exists as a draft; resolve manually")
        release_url = info["url"]
        print(f"GitHub Release {tag} already exists: {release_url}")
    else:
        cmd = [
            "gh",
            "release",
            "create",
            tag,
            *upload_paths,
            "--repo",
            repo,
            "--verify-tag",
            "--title",
            tag,
            "--notes-file",
            args.notes,
        ]
        if "-" in version:
            cmd.append("--prerelease")
        created = run(cmd, capture=True)
        release_url = created.stdout.strip().splitlines()[-1]
        print(f"Published GitHub Release {tag}: {release_url}")

    if args.compare_url:
        cmp_status, _ = http_get(args.compare_url, timeout=30)
        if cmp_status != 200:
            fail(f"compare URL returned HTTP {cmp_status}: {args.compare_url}")
        print(f"Verified compare URL (HTTP {cmp_status}): {args.compare_url}")

    write_github_output(args.github_output, {"release_url": release_url})
    summary_items = verified + [("update-manifest.json", len(manifest_bytes), manifest_sha)]
    rows = "\n".join(
        f"| `{name}` | {size:,} | `{sha}` |" for name, size, sha in summary_items
    )
    append_summary(
        args.summary_out,
        (
            "## GitHub Release\n\n"
            f"- **Release**: {release_url}\n"
            f"- **Tag**: `{tag}` (`{args.sha}`)\n\n"
            "| Artifact | Bytes | SHA-256 |\n"
            "| --- | ---: | --- |\n"
            f"{rows}\n"
        ),
    )


def main() -> None:
    parser = argparse.ArgumentParser(description="Loom release helper")
    sub = parser.add_subparsers(dest="command", required=True)

    p_meta = sub.add_parser("metadata", help="Validate manifests and extract release notes")
    p_meta.add_argument("--version", required=True)
    p_meta.add_argument("--notes-out", required=True)
    p_meta.add_argument("--repo-root", default=".")
    p_meta.add_argument("--github-output")
    p_meta.add_argument("--summary-out")
    p_meta.set_defaults(func=cmd_metadata)

    p_ci = sub.add_parser("check-ci", help="Verify CI required status on target commit")
    p_ci.add_argument("--repo", required=True)
    p_ci.add_argument("--sha", required=True)
    p_ci.add_argument("--check-name", default="CI required")
    p_ci.add_argument("--require-green", action="store_true")
    p_ci.add_argument("--summary-out")
    p_ci.set_defaults(func=cmd_check_ci)

    p_manifest = sub.add_parser(
        "generate-update-manifest",
        help="Verify SHA256SUMS.txt and write update-manifest.json",
    )
    p_manifest.add_argument("--repo", required=True)
    p_manifest.add_argument("--version", required=True)
    p_manifest.add_argument("--release-date", default="")
    p_manifest.add_argument("--notes", required=True)
    p_manifest.add_argument("--dist-dir", required=True)
    p_manifest.add_argument("--out", default="")
    p_manifest.add_argument("--repo-root", default=".")
    p_manifest.set_defaults(func=cmd_generate_update_manifest)

    p_rel = sub.add_parser(
        "publish-github-release",
        help="Verify checksums, generate update-manifest.json, create annotated tag, and publish GitHub Release",
    )
    p_rel.add_argument("--repo", required=True)
    p_rel.add_argument("--version", required=True)
    p_rel.add_argument("--sha", required=True)
    p_rel.add_argument("--release-date", default="")
    p_rel.add_argument("--notes", required=True)
    p_rel.add_argument("--dist-dir", required=True)
    p_rel.add_argument("--repo-root", default=".")
    p_rel.add_argument("--compare-url", default="")
    p_rel.add_argument("--github-output")
    p_rel.add_argument("--summary-out")
    p_rel.set_defaults(func=cmd_publish_github_release)

    args = parser.parse_args()
    args.func(args)


if __name__ == "__main__":
    main()
