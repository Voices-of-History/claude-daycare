#!/bin/bash
# Publish one runner release's CI-built binaries as a GitHub Release of this
# repo: tag runner-<id> on the commit, the three binaries under the names CI
# gave them, and SHA256SUMS. .github/workflows/release.yml ("Publish runner
# release") runs it; by hand, run it with --dry-run.
#
#   dev/github-release.sh [--dry-run] [--work <dir>] resolve <id>
#   dev/github-release.sh [--dry-run] [--work <dir>] verify <id> <run> <triple>
#   dev/github-release.sh [--dry-run] [--work <dir>] publish <id> <sha> <run> \
#       <triple>=<sha256> <triple>=<sha256> <triple>=<sha256>
#   dev/github-release.sh --dry-run [--work <dir>] all <id>
#
# <id> is the release id CI stamps into every build: the commit's 9-character
# short hash, as `daycare-runner --version` prints it.
#
# resolve  The commit must be on origin/main and have no runner-<id> tag or
#          release (drafts included). Its newest successful ci.yml push run on
#          main must hold exactly the artifacts daycare-runner-<id>-<triple>
#          for the three shipped targets, none expired. Prints sha=<full sha>
#          and run=<run id>.
# verify   Downloads one target's artifact. Its sha256 must equal CI's own
#          .sha256 sidecar, and the binary must report (release <id>) and, on
#          Linux, be statically linked; it runs on that target's own machine.
#          Prints sha256_<triple, '-' as '_'>=<sha256>.
# publish  Downloads all three again; each must hash to what verify printed.
#          Writes SHA256SUMS, creates a draft release runner-<id> at <sha>,
#          reads its assets back, publishes it (never as "latest"), downloads
#          every public URL anonymously and checks it against SHA256SUMS.
#
# Printed key=value lines also go to $GITHUB_OUTPUT when it is set; publish
# writes $GITHUB_STEP_SUMMARY. --dry-run does every read-only check and
# download and prints the `gh release create/edit` commands instead of running
# them. `all` chains resolve, verify for each target and publish, and runs
# only as a dry run: release bytes are uploaded by the workflow, never from a
# laptop. Downloads go under --work (default: $RUNNER_TEMP or a new temp dir),
# one new subdirectory per step.
#
# GitHub only serves the bytes. Which release is current, and each binary's
# sha256, is whatever https://claudedaycare.com/releases/current.json names;
# dev/publish-release.sh stages that in the platform.
#
# Needs bash (3.2 is enough), gh (signed in, or GH_TOKEN), curl, and sha256sum
# or shasum.

set -euo pipefail

REPO="Voices-of-History/claude-daycare"
TARGETS="aarch64-apple-darwin x86_64-unknown-linux-musl aarch64-unknown-linux-musl"
POINTER="https://claudedaycare.com/releases/current.json"

dry_run=0
work=""

die() {
  echo "github-release: $*" >&2
  exit 1
}
say() { echo "github-release: $*" >&2; }

usage() {
  sed -n '7,11p' "$0" | sed 's/^# \{0,1\}//' >&2
  exit 2
}

# key=value on stdout, and into the step's outputs inside a workflow.
emit() {
  echo "$1=$2"
  if [ -n "${GITHUB_OUTPUT:-}" ]; then
    echo "$1=$2" >>"$GITHUB_OUTPUT"
  fi
}

sha256_of() {
  local out
  if command -v sha256sum >/dev/null 2>&1; then
    out="$(sha256sum "$1")" || die "could not hash $1"
  else
    out="$(shasum -a 256 "$1")" || die "could not hash $1"
  fi
  echo "${out%% *}"
}

# Check a sha256sum-format file against the files beside it.
check_sums() {
  if command -v sha256sum >/dev/null 2>&1; then
    (cd "$(dirname "$1")" && sha256sum -c "$(basename "$1")")
  else
    (cd "$(dirname "$1")" && shasum -a 256 -c "$(basename "$1")")
  fi
}

size_of() {
  local n
  n="$(wc -c <"$1")" || die "could not read $1"
  echo $((n))
}

triple_key() { tr '-' '_' <<<"$1"; }

# Inputs are checked before any use, and an invalid one is never echoed: in a
# workflow log, text can be read as a command.
check_id() {
  [[ $1 =~ ^[0-9a-f]{9}$ ]] ||
    die "the release id must be 9 lowercase hex characters (a commit's short hash)"
}
check_commit() {
  [[ $1 =~ ^[0-9a-f]{40}$ ]] || die "the commit must be a full 40-character sha"
}
check_run() {
  [[ $1 =~ ^[0-9]{1,20}$ ]] || die "the CI run id must be a number"
}
check_triple() {
  case " $TARGETS " in
  *" $1 "*) ;;
  *) die "the target must be one of: $TARGETS" ;;
  esac
}
check_sha256() {
  [[ $1 =~ ^[0-9a-f]{64}$ ]] || die "$2 is not a sha256 (64 lowercase hex characters)"
}

host_triple() {
  case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) echo aarch64-apple-darwin ;;
  Linux-x86_64) echo x86_64-unknown-linux-musl ;;
  Linux-aarch64 | Linux-arm64) echo aarch64-unknown-linux-musl ;;
  *) echo "$(uname -s)-$(uname -m)" ;;
  esac
}

# Sets DIR to a new, empty directory under the work directory.
new_dir() {
  if [ -z "$work" ]; then
    if [ -n "${RUNNER_TEMP:-}" ]; then
      work="$RUNNER_TEMP/github-release"
    else
      work="$(mktemp -d)"
    fi
  fi
  DIR="$work/$1"
  [ ! -e "$DIR" ] || die "$DIR already exists; give --work a new or empty directory"
  mkdir -p "$DIR"
}

# Sets ARTIFACT_SHA to the sha256 of the one artifact in $1 (target $2),
# which must hold exactly daycare-runner-<triple> and CI's sidecar for it.
artifact_sha256() {
  local dir="$1" bin="daycare-runner-$2" listing line sidecar rest
  listing="$(cd "$dir" && find . -mindepth 1 | LC_ALL=C sort | tr '\n' ' ')"
  [ "$listing" = "./$bin ./$bin.sha256 " ] ||
    die "the $2 artifact holds [ $listing], not exactly $bin and $bin.sha256"
  [ -f "$dir/$bin" ] && [ -f "$dir/$bin.sha256" ] || die "the $2 artifact's files are not regular files"
  ARTIFACT_SHA="$(sha256_of "$dir/$bin")"
  [ "$(wc -l <"$dir/$bin.sha256")" -eq 1 ] || die "$bin.sha256 is not one line"
  line="$(cat "$dir/$bin.sha256")"
  sidecar="${line%% *}"
  rest="${line#"$sidecar"}"
  rest="${rest#"${rest%%[! ]*}"}"
  [ "$rest" = "$bin" ] || [ "$rest" = "*$bin" ] || die "$bin.sha256 names another file"
  [ "$sidecar" = "$ARTIFACT_SHA" ] ||
    die "$bin hashes to $ARTIFACT_SHA, but CI's $bin.sha256 says $sidecar"
}

# The release id is a string constant in every build; this holds even for a
# binary this machine cannot run.
carries_id() {
  LC_ALL=C grep -qaF -- "$2" "$1" || die "$1 does not carry release $2"
}

# Refuse a tag or a release (draft included) for runner-<id>. A token sees
# drafts only with push access, so publish repeats this with contents: write.
refuse_existing() {
  local id="$1" tag="runner-$1" releases release_id draft url tag_ref
  releases="$(gh api --paginate "repos/$REPO/releases?per_page=100" \
    --jq ".[] | select(.tag_name == \"$tag\") | [.id, .draft, .html_url] | @tsv")" ||
    die "could not list the releases of $REPO"
  if [ -n "$releases" ]; then
    IFS=$'\t' read -r release_id draft url <<<"$(head -n 1 <<<"$releases")"
    if [ "$draft" = "true" ]; then
      die "a draft release for $tag already exists ($url), most likely left by a failed run.
  If no run of this workflow is in progress, delete the draft and run the workflow again:
    gh api -X DELETE repos/$REPO/releases/$release_id"
    fi
    die "$tag is already published ($url). A release id is published once; there is nothing to do."
  fi
  tag_ref="$(gh api "repos/$REPO/git/matching-refs/tags/$tag" \
    --jq ".[] | select(.ref == \"refs/tags/$tag\") | .ref")" ||
    die "could not list the tags of $REPO"
  [ -z "$tag_ref" ] ||
    die "tag $tag already exists on $REPO but has no release, most likely left by a failed run.
  If no run of this workflow is in progress, delete the tag and run the workflow again:
    gh api -X DELETE repos/$REPO/git/refs/tags/$tag"
}

# Sets RESOLVED_SHA and RESOLVED_RUN.
cmd_resolve() {
  local id="$1" full short run_line run path head event branch conclusion url
  local artifacts name expired run_sha expires seen=" " count=0 want triple
  check_id "$id"

  full="$(git rev-parse --verify --quiet "$id^{commit}")" ||
    die "no commit $id in this checkout (it needs full history: fetch-depth 0)"
  short="$(git rev-parse --short=9 "$full")"
  [ "$short" = "$id" ] || die "$id does not name commit $full by its 9-character short hash ($short)"
  git rev-parse --verify --quiet origin/main >/dev/null || die "this checkout has no origin/main"
  git merge-base --is-ancestor "$full" origin/main ||
    die "commit $full is not on main; only main's commits are released"

  refuse_existing "$id"

  run_line="$(gh api "repos/$REPO/actions/workflows/ci.yml/runs?head_sha=$full&event=push&branch=main&status=success&per_page=100" \
    --jq '.workflow_runs | sort_by(.created_at, .id) | last | select(. != null)
          | [.id, .path, .head_sha, .event, .head_branch, .conclusion, .html_url] | @tsv')" ||
    die "could not list ci.yml runs for $full"
  [ -n "$run_line" ] || die "no successful ci.yml push run on main for $full"
  IFS=$'\t' read -r run path head event branch conclusion url <<<"$run_line"
  check_run "$run"
  [ "$path" = ".github/workflows/ci.yml" ] || die "run $run is not ci.yml (path $path)"
  [ "$head" = "$full" ] || die "run $run built $head, not $full"
  [ "$event" = "push" ] || die "run $run was triggered by $event, not a push"
  [ "$branch" = "main" ] || die "run $run ran on $branch, not main"
  [ "$conclusion" = "success" ] || die "run $run concluded $conclusion"
  say "CI run $run ($url) built $full"

  artifacts="$(gh api --paginate "repos/$REPO/actions/runs/$run/artifacts?per_page=100" \
    --jq '.artifacts[] | [.name, .expired, .workflow_run.head_sha, .expires_at] | @tsv')" ||
    die "could not list the artifacts of run $run"
  while IFS=$'\t' read -r name expired run_sha expires; do
    [ -n "$name" ] || continue
    count=$((count + 1))
    want=0
    for triple in $TARGETS; do
      if [ "$name" = "daycare-runner-$id-$triple" ]; then want=1; fi
    done
    [ "$want" -eq 1 ] || die "run $run holds an unexpected artifact $name"
    case "$seen" in *" $name "*) die "run $run holds $name twice" ;; esac
    seen="$seen$name "
    [ "$run_sha" = "$full" ] || die "artifact $name was built from $run_sha, not $full"
    [ "$expired" = "false" ] ||
      die "artifact $name expired ($expires). A release cannot be rebuilt under an old id: a new build of the same commit would not be the same bytes. Release a newer commit on main instead."
    say "  $name (kept until $expires)"
  done <<<"$artifacts"
  [ "$count" -eq 3 ] || die "run $run holds $count artifact(s), not the three daycare-runner-$id-<triple>"

  RESOLVED_SHA="$full"
  RESOLVED_RUN="$run"
  emit sha "$full"
  emit run "$run"
}

# Sets VERIFIED_SHA.
cmd_verify() {
  local id="$1" run="$2" triple="$3" bin version deps host
  check_id "$id"
  check_run "$run"
  check_triple "$triple"
  host="$(host_triple)"
  if [ "$triple" != "$host" ] && [ "$dry_run" -ne 1 ]; then
    die "verify $triple runs on a $triple machine (this is $host)"
  fi

  new_dir "verify-$triple"
  gh run download "$run" --repo "$REPO" --name "daycare-runner-$id-$triple" --dir "$DIR" ||
    die "could not download artifact daycare-runner-$id-$triple from run $run"
  artifact_sha256 "$DIR" "$triple"
  bin="$DIR/daycare-runner-$triple"
  carries_id "$bin" "$id"
  chmod +x "$bin"

  if [ "$triple" = "$host" ]; then
    version="$("$bin" --version </dev/null)" || die "$bin --version failed"
    case "$version" in
    *"(release $id)"*) say "$triple: $version" ;;
    *) die "$bin --version says '$version', not (release $id)" ;;
    esac
    case "$triple" in
    *-linux-musl)
      deps="$(ldd "$bin" 2>&1 || true)"
      if grep -q '=>' <<<"$deps"; then
        die "$bin is not statically linked: $deps"
      fi
      say "$triple: statically linked"
      ;;
    esac
  else
    say "$triple: --version and static linking are not checked on $host (the workflow checks them on a $triple runner)"
  fi

  VERIFIED_SHA="$ARTIFACT_SHA"
  emit "sha256_$(triple_key "$triple")" "$ARTIFACT_SHA"
}

asset_names() {
  local triple
  for triple in $TARGETS; do echo "daycare-runner-$triple"; done | LC_ALL=C sort
}

summary() {
  local id="$1" full="$2" run="$3" assets="$4" triple
  local base="https://github.com/$REPO/releases/download/runner-$id"
  echo "## daycare-runner $id"
  echo
  echo "Release: https://github.com/$REPO/releases/tag/runner-$id"
  echo "(commit \`$full\`, CI run https://github.com/$REPO/actions/runs/$run)."
  echo
  echo "| Target | URL | sha256 |"
  echo "|---|---|---|"
  for triple in $TARGETS; do
    echo "| $triple | $base/daycare-runner-$triple | \`$(sha256_of "$assets/daycare-runner-$triple")\` |"
  done
  echo
  echo "GitHub only serves these bytes: the current release is still whatever"
  echo "$POINTER names. To make this one current, stage it in a"
  echo "platform checkout from the same CI artifacts:"
  echo
  echo '```sh'
  echo "dir=\"\$(mktemp -d)\"   # an empty directory"
  echo "gh run download $run -R $REPO -D \"\$dir\""
  echo "dev/publish-release.sh --platform <platform checkout> --release $id --artifacts \"\$dir\""
  echo '```'
  echo
  echo "Then, in the platform checkout: \`node scripts/release/check-runner-release.mjs\`."
}

cmd_publish() {
  local id="$1" full="$2" run="$3"
  shift 3
  local pair triple key want name assets rid draft prerelease got_rid listing size digest state
  local base="https://github.com/$REPO/releases/download/runner-$id"
  check_id "$id"
  check_commit "$full"
  check_run "$run"
  [ "${full:0:9}" = "$id" ] || die "commit $full is not release $id"
  [ $# -eq 3 ] || die "publish needs <triple>=<sha256> for each of: $TARGETS"
  for pair in "$@"; do
    triple="${pair%%=*}"
    check_triple "$triple"
    check_sha256 "${pair#*=}" "the sha256 given for $triple"
    key="WANT_$(triple_key "$triple")"
    [ -z "${!key:-}" ] || die "two sha256s given for $triple"
    printf -v "$key" '%s' "${pair#*=}"
  done

  if [ "$dry_run" -ne 1 ]; then
    [ "${GITHUB_ACTIONS:-}" = "true" ] ||
      die "publish uploads release bytes, so it runs only in the Publish runner release workflow; use --dry-run here"
  fi

  new_dir publish
  assets="$DIR/assets"
  mkdir "$assets"
  for triple in $TARGETS; do
    name="daycare-runner-$id-$triple"
    gh run download "$run" --repo "$REPO" --name "$name" --dir "$DIR/$triple" ||
      die "could not download artifact $name from run $run"
    artifact_sha256 "$DIR/$triple" "$triple"
    key="WANT_$(triple_key "$triple")"
    want="${!key:-}"
    [ -n "$want" ] || die "no sha256 given for $triple"
    [ "$ARTIFACT_SHA" = "$want" ] ||
      die "$triple downloaded as $ARTIFACT_SHA, but verify saw $want"
    carries_id "$DIR/$triple/daycare-runner-$triple" "$id"
    cp "$DIR/$triple/daycare-runner-$triple" "$assets/"
  done
  for name in $(asset_names); do
    printf '%s  %s\n' "$(sha256_of "$assets/$name")" "$name"
  done >"$assets/SHA256SUMS"
  check_sums "$assets/SHA256SUMS" >&2 || die "SHA256SUMS does not check"

  local notes="Runner binaries for commit $full, attached unchanged from CI run https://github.com/$REPO/actions/runs/$run.

This release only serves bytes: the current release is whatever $POINTER names, with the sha256 it pins."
  local files=("$assets/SHA256SUMS")
  for name in $(asset_names); do
    files+=("$assets/$name")
  done
  local create=(gh release create "runner-$id" --repo "$REPO" --draft --target "$full"
    --latest=false --title "daycare-runner $id" --notes "$notes" "${files[@]}")
  local publish=(gh release edit "runner-$id" --repo "$REPO" --draft=false --latest=false)

  if [ "$dry_run" -eq 1 ]; then
    refuse_existing "$id"
    echo "dry run: SHA256SUMS:"
    cat "$assets/SHA256SUMS"
    echo "dry run: would run:"
    printf ' %q' "${create[@]}"
    echo
    echo "dry run: then read the draft's four assets back (names, sizes, digests) and run:"
    printf ' %q' "${publish[@]}"
    echo
    echo "dry run: then download anonymously and check against SHA256SUMS:"
    for name in SHA256SUMS $(asset_names); do
      echo "  $base/$name"
    done
    echo "dry run: the step summary would be:"
    summary "$id" "$full" "$run" "$assets"
    return
  fi

  # With contents: write this sees drafts, which resolve's token may not.
  refuse_existing "$id"
  "${create[@]}" >&2

  rid="$(gh api --paginate "repos/$REPO/releases?per_page=100" \
    --jq ".[] | select(.tag_name == \"runner-$id\") | [.id, .draft] | @tsv")" ||
    die "could not find the draft just created"
  [ "$(grep -c . <<<"$rid")" -eq 1 ] || die "expected one release for runner-$id, found: $rid"
  IFS=$'\t' read -r rid draft <<<"$rid"
  [ "$draft" = "true" ] || die "release $rid for runner-$id is not a draft"

  # Read the draft back: exactly the four files, each the size (and, where
  # GitHub reports one, the digest) of the local file.
  listing="$(gh api "repos/$REPO/releases/$rid" \
    --jq '.assets[] | [.name, .size, (.digest // "-"), .state] | @tsv' | LC_ALL=C sort)" ||
    die "could not read release $rid's assets"
  [ "$(cut -f1 <<<"$listing" | tr '\n' ' ')" = "SHA256SUMS $(asset_names | tr '\n' ' ')" ] ||
    die "draft $rid holds [ $(cut -f1 <<<"$listing" | tr '\n' ' ')], not the four expected files"
  while IFS=$'\t' read -r name size digest state; do
    [ "$state" = "uploaded" ] || die "asset $name is $state, not uploaded"
    [ "$size" = "$(size_of "$assets/$name")" ] ||
      die "asset $name is $size bytes, the local file $(size_of "$assets/$name")"
    if [ "$digest" != "-" ]; then
      [ "$digest" = "sha256:$(sha256_of "$assets/$name")" ] ||
        die "asset $name has digest $digest, the local file sha256:$(sha256_of "$assets/$name")"
    fi
    say "draft asset $name: $size bytes, digest $digest"
  done <<<"$listing"

  "${publish[@]}" >&2

  IFS=$'\t' read -r got_rid draft prerelease <<<"$(gh api "repos/$REPO/releases/tags/runner-$id" \
    --jq '[.id, .draft, .prerelease] | @tsv')"
  [ "$got_rid" = "$rid" ] && [ "$draft" = "false" ] && [ "$prerelease" = "false" ] ||
    die "runner-$id did not publish as release $rid (id $got_rid, draft $draft, prerelease $prerelease)"
  [ "$(gh api "repos/$REPO/git/ref/tags/runner-$id" --jq '.object.type + " " + .object.sha')" = "commit $full" ] ||
    die "tag runner-$id does not point at commit $full"

  # Anonymous: curl sends no credentials, and every hop must be https.
  new_dir public
  for name in SHA256SUMS $(asset_names); do
    curl -fsSL --proto '=https' --proto-redir '=https' --retry 5 --retry-delay 3 \
      -o "$DIR/$name" "$base/$name" || die "could not download $base/$name anonymously"
  done
  cmp -s "$DIR/SHA256SUMS" "$assets/SHA256SUMS" || die "the public SHA256SUMS differs from the one uploaded"
  check_sums "$DIR/SHA256SUMS" >&2 || die "the public downloads do not match SHA256SUMS"

  if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    summary "$id" "$full" "$run" "$assets" >>"$GITHUB_STEP_SUMMARY"
  fi
  summary "$id" "$full" "$run" "$assets"
}

cmd_all() {
  local id="$1" triple pairs=()
  [ "$dry_run" -eq 1 ] ||
    die "all runs only with --dry-run; the Publish runner release workflow publishes"
  cmd_resolve "$id"
  for triple in $TARGETS; do
    cmd_verify "$id" "$RESOLVED_RUN" "$triple"
    pairs+=("$triple=$VERIFIED_SHA")
  done
  cmd_publish "$id" "$RESOLVED_SHA" "$RESOLVED_RUN" "${pairs[@]}"
}

while [ $# -gt 0 ]; do
  case "$1" in
  --dry-run)
    dry_run=1
    shift
    ;;
  --work)
    [ $# -ge 2 ] || usage
    work="$2"
    shift 2
    ;;
  -h | --help) usage ;;
  -*) die "unknown option $1" ;;
  *) break ;;
  esac
done
[ $# -ge 1 ] || usage

if [ -n "${GITHUB_REPOSITORY:-}" ] && [ "$GITHUB_REPOSITORY" != "$REPO" ]; then
  die "this publishes to $REPO only, not from $GITHUB_REPOSITORY"
fi
command -v gh >/dev/null 2>&1 || die "needs the GitHub CLI (gh)"

command="$1"
shift
case "$command" in
resolve)
  [ $# -eq 1 ] || usage
  cmd_resolve "$1"
  ;;
verify)
  [ $# -eq 3 ] || usage
  cmd_verify "$1" "$2" "$3"
  ;;
publish)
  [ $# -ge 3 ] || usage
  cmd_publish "$@"
  ;;
all)
  [ $# -eq 1 ] || usage
  cmd_all "$1"
  ;;
*) usage ;;
esac
