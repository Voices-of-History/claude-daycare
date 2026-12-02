#!/bin/bash
# Stage one runner release into a platform checkout: point the platform at
# that release's binaries on this repo's GitHub Releases and pin their sha256s.
# It writes files and commits nothing: check, review the diff, and commit it as
# one deploy.
#
#   dev/publish-release.sh --platform ../claude-daycare-platform \
#       --release <id> --artifacts <dir> [--pins-from <file>] [--base-url <url>]
#
# The "Publish runner release" workflow (.github/workflows/release.yml) puts
# the binaries on the GitHub release runner-<id>; its run summary prints these
# commands. A pin never comes from the bytes it will be checked against, so
# the sha256s are vouched for by a second source, not by GitHub's release:
#
#   CI's own artifacts  <dir> as `gh run download <run> -D <dir>` leaves it:
#                       one subdirectory per artifact, each binary beside CI's
#                       .sha256, which must agree. This is how a new release
#                       is staged, while CI keeps the run's artifacts (90 days).
#   --pins-from <file>  a current.json the platform already committed for this
#                       same release, e.g.
#                         --pins-from <(git -C <platform> show <release commit>:public/releases/current.json)
#                       Its release must be <id> and each binary must hash to
#                       its sha256 for that target; its URLs are ignored. With
#                       it, <dir> may also be flat, as `gh release download
#                       runner-<id> -D <dir>` leaves it.
#
# A flat <dir> (no CI .sha256) without --pins-from is refused: GitHub's bytes
# cannot vouch for themselves. This script hashes the binaries itself; any
# .sha256 or SHA256SUMS present must agree. It needs exactly the three shipped
# targets, named daycare-runner-<rust target triple>, each stamped with
# release <id>. A binary this machine can run is asked for its --version,
# after its hash checks and with no GitHub token in its environment.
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
pins_from=""

while [ $# -gt 0 ]; do
  case "$1" in
    --platform) platform="$2"; shift 2 ;;
    --release) release="$2"; shift 2 ;;
    --artifacts) artifacts="$2"; shift 2 ;;
    --pins-from) pins_from="$2"; shift 2 ;;
    --base-url) base_url="${2%/}"; shift 2 ;;
    -h | --help) awk 'NR == 1 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "$0"; exit 0 ;;
    *) echo "publish-release: unknown argument $1" >&2; exit 2 ;;
  esac
done

[ -n "$platform" ] && [ -n "$release" ] && [ -n "$artifacts" ] || {
  echo "usage: $0 --platform <dir> --release <id> --artifacts <dir> [--pins-from <file>] [--base-url <url>]" >&2
  exit 2
}
[ -f "$platform/public/install.sh" ] || { echo "publish-release: $platform is not a platform checkout" >&2; exit 1; }
[ -d "$artifacts" ] || { echo "publish-release: $artifacts is not a directory" >&2; exit 1; }
# A <(git show ...) is a pipe, not a regular file: Python reads it once, below.
[ -z "$pins_from" ] || [ -r "$pins_from" ] || { echo "publish-release: cannot read --pins-from $pins_from" >&2; exit 1; }

exec python3 - "$platform" "$release" "$artifacts" "$base_url" "$pins_from" <<'PY'
import hashlib, json, os, pathlib, re, shlex, subprocess, sys

platform, release, artifacts, base_url, pins_from = sys.argv[1:6]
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

# --pins-from: the sha256s the platform already committed for this release.
# Only its release and sha256s count; its URLs are ignored.
pins = None
if pins_from:
    try:
        with open(pins_from) as handle:
            pinned = json.load(handle)
    except (OSError, ValueError) as error:
        fail(f"--pins-from {pins_from} is not a readable current.json ({error})")
    if not isinstance(pinned, dict) or pinned.get("release") != release:
        named = pinned.get("release") if isinstance(pinned, dict) else None
        fail(f"--pins-from {pins_from} pins release {named!r}, not {release}")
    pinned_targets = pinned.get("targets")
    if not isinstance(pinned_targets, dict) or set(pinned_targets) != set(TARGETS):
        fail(f"--pins-from {pins_from} must pin exactly {', '.join(TARGETS)}")
    pins = {}
    for target in TARGETS:
        entry = pinned_targets[target]
        digest = entry.get("sha256") if isinstance(entry, dict) else None
        if not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest):
            fail(f"--pins-from {pins_from} has no sha256 for {target}")
        pins[target] = digest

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

# A binary with no CI .sha256 beside it came from somewhere else, most likely
# `gh release download`. Hashing those bytes and pinning the result would
# only say GitHub serves what GitHub serves.
unvouched = [binaries[t].name for t in sorted(binaries)
             if not binaries[t].with_name(binaries[t].name + ".sha256").is_file()]
if unvouched and pins is None:
    fail(
        f"{artifacts} has no CI .sha256 beside {', '.join(unvouched)}, so it looks like a "
        "`gh release download`. GitHub's bytes cannot vouch for themselves: pinning hashes "
        "taken from them would check them against themselves. Do one of:\n"
        f"  - pass the pins the platform already committed for release {release}:\n"
        f"      --pins-from <(git -C {shlex.quote(str(platform))} show <release commit>:public/releases/current.json)\n"
        f"    (that commit is in `git -C {shlex.quote(str(platform))} log --oneline -- public/releases/current.json`)\n"
        "  - or stage from CI's own artifacts while the run still keeps them (90 days):\n"
        "      gh run download <CI run> -R Voices-of-History/claude-daycare -D <empty dir>"
    )

# The id is baked in as a string constant; `--version` formats it at run
# time, so the bytes of the id are what a foreign-arch binary can be checked
# for. A binary this machine can run is asked directly, once its hash checks
# out, and with no GitHub token in its environment.
quiet_env = {k: v for k, v in os.environ.items() if k not in ("GH_TOKEN", "GITHUB_TOKEN")}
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
    if pins is not None and sha != pins[target]:
        fail(
            f"{path} hashes to {sha}, but --pins-from pins {pins[target]} for {target}: "
            f"these are not the bytes release {release} shipped"
        )
    if release.encode() not in data:
        fail(f"{path} does not carry release {release}; it is not that release's build")
    try:
        path.chmod(0o755)
        version = subprocess.run(
            [str(path), "--version"], capture_output=True, text=True, timeout=10, env=quiet_env
        )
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
if pins is not None:
    print(f"Every sha256 matches the pins in {pins_from}.")
if not unvouched:
    print("Every sha256 matches CI's own .sha256.")
print(f"No binary was copied; they are served from {base_url}/.")
print("Next, in the platform checkout, check the pins against the published assets:")
print("  node scripts/release/check-runner-release.mjs")
print("then review `git status` and the diff, and commit as one deploy.")
PY
