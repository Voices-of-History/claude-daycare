#!/bin/bash
# Stage one runner release into a platform checkout: point the platform at
# that release's binaries on this repo's GitHub Releases and pin their sha256s.
# It writes files and commits nothing: check, review the diff, and commit it as
# one deploy.
#
#   dev/publish-release.sh --platform ../claude-daycare-platform \
#       --release <id> --artifacts <dir> [--base-url <url>]
#
# The "Publish runner release" workflow (.github/workflows/release.yml) puts
# the binaries on the GitHub release runner-<id>; its run summary prints these
# commands. <dir> holds the same CI-built binaries, either as
# `gh run download <run> -D <dir>` leaves them (one subdirectory per artifact,
# each binary beside CI's .sha256) or as `gh release download runner-<id>
# -D <dir>` does (flat, with SHA256SUMS). This script hashes the binaries
# itself; any .sha256 or SHA256SUMS present must agree. It needs exactly the
# three shipped targets, named daycare-runner-<rust target triple>, each
# stamped with release <id>.
#
# It writes, in the platform checkout:
#   public/releases/current.json   {release, targets: {<triple>: {url, sha256}}}
#   public/releases/current.txt    the release id (runners before current.json)
#   public/install.sh              RUNNER_VERSION, RUNNER_URL/RUNNER_SHA256 (the
#                                  Apple Silicon build), and
#                                  RUNNER_URL_<TRIPLE>/RUNNER_SHA256_<TRIPLE>
#                                  for each other target, triple upper-cased
#                                  with '-' as '_'
#   src/lib/daycare/runnerRelease.ts   CURRENT_RUNNER_RELEASE
#
# Every URL is <base>/daycare-runner-<triple>; <base> defaults to
# https://github.com/Voices-of-History/claude-daycare/releases/download/runner-<id>
# and --base-url overrides it. No binary is copied: public/releases/ keeps only
# current.json and current.txt, and a checkout that still holds a
# public/releases/daycare-runner-* file is refused. Next, in the platform
# checkout, `node scripts/release/check-runner-release.mjs` downloads the
# pinned assets and checks them against these pins.

set -euo pipefail

platform=""
release=""
artifacts=""
base_url=""

while [ $# -gt 0 ]; do
  case "$1" in
    --platform) platform="$2"; shift 2 ;;
    --release) release="$2"; shift 2 ;;
    --artifacts) artifacts="$2"; shift 2 ;;
    --base-url) base_url="${2%/}"; shift 2 ;;
    -h | --help) sed -n '2,36p' "$0"; exit 0 ;;
    *) echo "publish-release: unknown argument $1" >&2; exit 2 ;;
  esac
done

[ -n "$platform" ] && [ -n "$release" ] && [ -n "$artifacts" ] || {
  echo "usage: $0 --platform <dir> --release <id> --artifacts <dir> [--base-url <url>]" >&2
  exit 2
}
[ -f "$platform/public/install.sh" ] || { echo "publish-release: $platform is not a platform checkout" >&2; exit 1; }
[ -d "$artifacts" ] || { echo "publish-release: $artifacts is not a directory" >&2; exit 1; }

exec python3 - "$platform" "$release" "$artifacts" "$base_url" <<'PY'
import hashlib, json, pathlib, re, subprocess, sys

platform, release, artifacts, base_url = sys.argv[1:5]
platform = pathlib.Path(platform)
artifacts = pathlib.Path(artifacts)
releases = platform / "public" / "releases"
TARGETS = ("aarch64-apple-darwin", "aarch64-unknown-linux-musl", "x86_64-unknown-linux-musl")
LEGACY = "aarch64-apple-darwin"

def fail(message):
    sys.exit(f"publish-release: {message}")

if not re.fullmatch(r"[0-9a-f]{9}", release):
    fail(f"release id {release!r} is not a 9-character short commit hash")
if not base_url:
    base_url = f"https://github.com/Voices-of-History/claude-daycare/releases/download/runner-{release}"

leftovers = sorted(path.name for path in releases.glob("daycare-runner-*"))
if leftovers:
    fail(
        "public/releases still holds runner binaries, which are served from GitHub Releases now. "
        "Delete them first (git rm), then run this again:\n  " + "\n  ".join(leftovers)
    )

# Binaries, CI's per-binary .sha256 sidecars, and any SHA256SUMS. A sidecar
# or SHA256SUMS line is "<sha256>  <name>" (sha256sum / shasum -a 256).
def sum_lines(path):
    for line in path.read_text().splitlines():
        if line.strip():
            digest, _, name = line.strip().partition(" ")
            yield digest, name.strip().lstrip("*")

binaries = {}
sums = []
for path in sorted(artifacts.rglob("*")):
    if not path.is_file():
        continue
    if path.name == "SHA256SUMS":
        sums.append(path)
        continue
    if not path.name.startswith("daycare-runner-") or path.name.endswith(".sha256"):
        continue
    target = path.name[len("daycare-runner-"):]
    if target in binaries:
        fail(f"two binaries for {target}: {binaries[target]} and {path}")
    binaries[target] = path
missing = sorted(set(TARGETS) - set(binaries))
extra = sorted(set(binaries) - set(TARGETS))
if missing or extra:
    fail(
        f"{artifacts} must hold exactly the binaries for {', '.join(TARGETS)}"
        + (f"; missing: {', '.join(missing)}" if missing else "")
        + (f"; unexpected: {', '.join(extra)}" if extra else "")
    )

# The id is baked in as a string constant; `--version` formats it at run
# time, so the bytes of the id are what a foreign-arch binary can be checked
# for. A binary this machine can run is asked directly.
targets = {}
for target in sorted(binaries):
    path = binaries[target]
    data = path.read_bytes()
    sha = hashlib.sha256(data).hexdigest()
    sidecar = path.with_name(path.name + ".sha256")
    if sidecar.is_file():
        lines = list(sum_lines(sidecar))
        if lines != [(sha, path.name)]:
            fail(f"{path} hashes to {sha}, but {sidecar} says {lines}")
    if release.encode() not in data:
        fail(f"{path} does not carry release {release}; it is not that release's build")
    try:
        path.chmod(0o755)
        version = subprocess.run([str(path), "--version"], capture_output=True, text=True, timeout=10)
    except OSError:
        version = None  # another OS or architecture
    if version is not None and version.returncode == 0 and f"(release {release})" not in version.stdout:
        fail(f"{path} --version says {version.stdout.strip()!r}, not release {release}")
    url = f"{base_url}/daycare-runner-{target}"
    targets[target] = {"url": url, "sha256": sha}
    print(f"  {target:30} {sha}  {url}")

names = {f"daycare-runner-{t}": build["sha256"] for t, build in targets.items()}
for path in sums:
    for digest, name in sum_lines(path):
        if names.get(name) != digest:
            fail(f"{path} lists {name} as {digest}, which is not what these binaries hash to")

(releases / "current.json").write_text(
    json.dumps({"release": release, "targets": targets}, indent=2) + "\n"
)
(releases / "current.txt").write_text(release + "\n")

def pin(text, name, value):
    pattern = re.compile(rf'^{name}="[^"]*"$', re.M)
    if not pattern.search(text):
        fail(f'install.sh has no {name}="..." line; add it before publishing this target')
    return pattern.sub(f'{name}="{value}"', text)

install = platform / "public" / "install.sh"
script = install.read_text()
script = pin(script, "RUNNER_VERSION", release)
for target, build in targets.items():
    suffix = "" if target == LEGACY else "_" + target.upper().replace("-", "_")
    script = pin(script, f"RUNNER_URL{suffix}", build["url"])
    script = pin(script, f"RUNNER_SHA256{suffix}", build["sha256"])
# A target this release does not carry must not keep an older release's pin.
known = {t.upper().replace("-", "_") for t in targets}
for match in list(re.finditer(r'^RUNNER_URL_([A-Z0-9_]+)="[^"]*"$', script, re.M)):
    if match.group(1) not in known:
        script = pin(script, f"RUNNER_URL_{match.group(1)}", "")
        script = pin(script, f"RUNNER_SHA256_{match.group(1)}", "")
install.write_text(script)

ts = platform / "src" / "lib" / "daycare" / "runnerRelease.ts"
source = ts.read_text()
source, count = re.subn(
    r'^export const CURRENT_RUNNER_RELEASE = "[^"]*";$',
    f'export const CURRENT_RUNNER_RELEASE = "{release}";',
    source,
    flags=re.M,
)
if count != 1:
    fail("runnerRelease.ts has no single CURRENT_RUNNER_RELEASE line")
ts.write_text(source)

print(f"\nStaged release {release} for {len(targets)} targets in {platform}.")
print(f"No binary was copied; they are served from {base_url}/.")
print("Next, in the platform checkout, check the pins against the published assets:")
print("  node scripts/release/check-runner-release.mjs")
print("then review `git status` and the diff, and commit as one deploy.")
PY
