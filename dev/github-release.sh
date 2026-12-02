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
#   dev/github-release.sh [--work <dir>] verify-published <id>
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
#          .sha256 sidecar, and the binary must report (release <id>), run
#          with no GitHub token in its environment, and, on Linux, be
#          statically linked; it runs on that target's own machine. Prints
#          sha256_<triple, '-' as '_'>=<sha256>.
# publish  Downloads all three again; each must hash to what verify printed.
#          Writes SHA256SUMS, creates a draft release runner-<id> at <sha>,
#          reads its assets back, publishes exactly that draft (never as
#          "latest"), downloads every public URL anonymously (retrying each
#          for up to two minutes) and checks it against SHA256SUMS. If it
#          fails before publishing, it prints the command that deletes the
#          draft; after publishing, it points at verify-published, because a
#          published release is never deleted.
# verify-published
#          Read-only, from any checkout. runner-<id> must be a published
#          release (not a draft or prerelease) with exactly the four assets,
#          and its tag must point at the commit whose short hash is <id>.
#          Downloads every asset anonymously, checks SHA256SUMS, and, while
#          the CI run's artifacts last, checks each binary against CI's own
#          .sha256. Prints the three sha256s; exits 0 only if all of it holds.
#
# Printed key=value lines also go to $GITHUB_OUTPUT when it is set; publish
# writes $GITHUB_STEP_SUMMARY. --dry-run does every read-only check and
# download and prints the commands that would create and publish the release
# instead of running them. `all` chains resolve, verify for each target and
# publish, and runs only as a dry run: release bytes are uploaded by the
# workflow, never from a laptop. Downloads go under --work (default:
# $RUNNER_TEMP or a new temp dir), one new subdirectory per step.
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

# What publish has done so far, for the note printed if it fails:
# creating, draft (DRAFT_ID), publishing, or published.
STAGE=""
STAGE_ID=""
DRAFT_ID=""

die() {
  echo "github-release: $*" >&2
  exit 1
}
say() { echo "github-release: $*" >&2; }

usage() {
  grep -E '^#   dev/github-release\.sh|^#       <triple>' "$0" | sed 's/^# \{0,1\}//' >&2
  exit 2
}

draft_delete_hint() {
  say "draft release $1 for runner-$STAGE_ID was left unpublished. Once no run of this workflow is in progress, delete it and run the workflow again:
    gh api -X DELETE repos/$REPO/releases/$1"
}

# A failure inside publish leaves either a draft, which is deleted and the
# workflow run again, or a published release, which is never deleted.
on_exit() {
  local status=$? ids id
  [ "$status" -ne 0 ] || return 0
  case "$STAGE" in
  creating | draft)
    if [ -n "$DRAFT_ID" ]; then
      draft_delete_hint "$DRAFT_ID"
    elif ids="$(gh api --paginate "repos/$REPO/releases?per_page=100" \
      --jq ".[] | select(.tag_name == \"runner-$STAGE_ID\" and .draft) | .id" 2>/dev/null)"; then
      # The list can lag a fresh draft; ask for the tag directly as well.
      [ -n "$ids" ] || ids="$(gh release view "runner-$STAGE_ID" --repo "$REPO" \
        --json databaseId,isDraft --jq 'select(.isDraft) | .databaseId' 2>/dev/null || true)"
      [ -n "$ids" ] || say "no draft for runner-$STAGE_ID was found; check the releases page before running the workflow again."
      for id in $ids; do draft_delete_hint "$id"; done
    else
      say "could not check for a draft left for runner-$STAGE_ID; running the workflow again refuses one and prints the command that deletes it."
    fi
    ;;
  publishing)
    say "it is not known whether runner-$STAGE_ID was published. Check it with:
    dev/github-release.sh verify-published $STAGE_ID
  If it is published, it stays: a published release is never deleted. If release $DRAFT_ID is still a draft, delete it once no run of this workflow is in progress, and run the workflow again:
    gh api -X DELETE repos/$REPO/releases/$DRAFT_ID"
    ;;
  published)
    say "runner-$STAGE_ID is published, and a published release is never deleted. Confirm it holds the right bytes with:
    dev/github-release.sh verify-published $STAGE_ID"
    ;;
  esac
}
trap on_exit EXIT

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

CURL_RETRY_ALL=""
curl_retries_all_errors() {
  local help
  if [ -z "$CURL_RETRY_ALL" ]; then
    help="$(curl --help all 2>/dev/null || true)"
    case "$help" in
    *--retry-all-errors*) CURL_RETRY_ALL=yes ;;
    *) CURL_RETRY_ALL=no ;;
    esac
  fi
  [ "$CURL_RETRY_ALL" = yes ]
}

# Download $1 to $2 anonymously (no credentials, no .curlrc) over https only,
# every redirect hop included. A just-published asset can answer 404 or fail
# for a little while, so any error is retried for about two minutes.
fetch_public() {
  local url="$1" out="$2" start="$SECONDS" retry=(--retry 3 --retry-delay 2)
  if curl_retries_all_errors; then retry+=(--retry-all-errors); fi
  while :; do
    if curl -q -fsSL --proto '=https' --proto-redir '=https' "${retry[@]}" \
      --retry-max-time 60 --connect-timeout 20 --max-time 60 -o "$out" "$url" </dev/null; then
      return 0
    fi
    [ $((SECONDS - start)) -lt 120 ] || return 1
    say "could not download $url yet; trying again in 10 seconds"
    sleep 10
  done
}

# $1 is a SHA256SUMS: exactly one "<sha256>  <name>" line per binary, sorted
# by name. (`sha256sum -c` alone would pass a file that lists fewer.)
check_sums_names() {
  local names
  names="$(sed -n -E 's/^[0-9a-f]{64}  (daycare-runner-[a-z0-9_-]+)$/\1/p' "$1" | tr '\n' ' ')"
  [ "$(grep -c '' "$1")" -eq 3 ] && [ "$names" = "$(asset_names | tr '\n' ' ')" ] ||
    die "SHA256SUMS does not list exactly $(asset_names | tr '\n' ' ')one line each, sorted"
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
  local id="$1" tag="runner-$1" releases published deletes tag_ref
  releases="$(gh api --paginate "repos/$REPO/releases?per_page=100" \
    --jq ".[] | select(.tag_name == \"$tag\") | [.id, .draft, .html_url] | @tsv")" ||
    die "could not list the releases of $REPO"
  if [ -n "$releases" ]; then
    published="$(awk -F'\t' '$2 == "false" { print $3; exit }' <<<"$releases")"
    [ -z "$published" ] ||
      die "$tag is already published ($published). A release id is published once, and a published release is never deleted.
  To confirm it holds the right bytes, run:
    dev/github-release.sh verify-published $id"
    deletes="$(awk -F'\t' -v repo="$REPO" '{ print "    gh api -X DELETE repos/" repo "/releases/" $1 }' <<<"$releases")"
    die "a draft release for $tag already exists, most likely left by a failed run.
  If no run of this workflow is in progress, delete it and run the workflow again:
$deletes"
  fi
  tag_ref="$(gh api "repos/$REPO/git/matching-refs/tags/$tag" \
    --jq ".[] | select(.ref == \"refs/tags/$tag\") | .ref")" ||
    die "could not list the tags of $REPO"
  [ -z "$tag_ref" ] ||
    die "tag $tag already exists on $REPO but has no release, most likely left by a failed run.
  If no run of this workflow is in progress, delete the tag and run the workflow again:
    gh api -X DELETE repos/$REPO/git/refs/tags/$tag"
}

# Sets CI_RUN to the newest successful ci.yml push run on main that built
# commit $1, or to "" if there is none.
find_ci_run() {
  local full="$1" run_line path head event branch conclusion url
  run_line="$(gh api "repos/$REPO/actions/workflows/ci.yml/runs?head_sha=$full&event=push&branch=main&status=success&per_page=100" \
    --jq '.workflow_runs | sort_by(.created_at, .id) | last | select(. != null)
          | [.id, .path, .head_sha, .event, .head_branch, .conclusion, .html_url] | @tsv')" ||
    die "could not list ci.yml runs for $full"
  CI_RUN=""
  [ -n "$run_line" ] || return 0
  IFS=$'\t' read -r CI_RUN path head event branch conclusion url <<<"$run_line"
  check_run "$CI_RUN"
  [ "$path" = ".github/workflows/ci.yml" ] || die "run $CI_RUN is not ci.yml (path $path)"
  [ "$head" = "$full" ] || die "run $CI_RUN built $head, not $full"
  [ "$event" = "push" ] || die "run $CI_RUN was triggered by $event, not a push"
  [ "$branch" = "main" ] || die "run $CI_RUN ran on $branch, not main"
  [ "$conclusion" = "success" ] || die "run $CI_RUN concluded $conclusion"
  say "CI run $CI_RUN ($url) built $full"
}

# The artifacts of CI run $1, one "<name> <expired> <head sha> <expires at>"
# line (tab-separated) each.
ci_artifacts() {
  gh api --paginate "repos/$REPO/actions/runs/$1/artifacts?per_page=100" \
    --jq '.artifacts[] | [.name, .expired, .workflow_run.head_sha, .expires_at] | @tsv' ||
    die "could not list the artifacts of run $1"
}

# Sets RESOLVED_SHA and RESOLVED_RUN.
cmd_resolve() {
  local id="$1" full short run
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

  find_ci_run "$full"
  [ -n "$CI_RUN" ] || die "no successful ci.yml push run on main for $full"
  run="$CI_RUN"

  artifacts="$(ci_artifacts "$run")" || exit 1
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
    # The binary is not trusted with this job's token.
    version="$(env -u GH_TOKEN -u GITHUB_TOKEN "$bin" --version </dev/null)" || die "$bin --version failed"
    case "$version" in
    *"(release $id)"*) say "$triple: $version" ;;
    *) die "$bin --version says '$version', not (release $id)" ;;
    esac
    case "$triple" in
    *-linux-musl)
      deps="$(env -u GH_TOKEN -u GITHUB_TOKEN ldd "$bin" 2>&1 || true)"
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
  if [ "$dry_run" -eq 1 ]; then
    refuse_existing "$id"
    echo "dry run: SHA256SUMS:"
    cat "$assets/SHA256SUMS"
    echo "dry run: would run:"
    printf ' %q' "${create[@]}"
    echo
    echo "dry run: then read the draft's four assets back (names, sizes, digests) and publish exactly that draft:"
    echo "  gh api -X PATCH repos/$REPO/releases/<release id> -F draft=false -f make_latest=false"
    echo "dry run: then download anonymously (retrying each for up to two minutes) and check against SHA256SUMS:"
    for name in SHA256SUMS $(asset_names); do
      echo "  $base/$name"
    done
    echo "dry run: the step summary would be:"
    summary "$id" "$full" "$run" "$assets"
    return
  fi

  # With contents: write this sees drafts, which resolve's token may not.
  refuse_existing "$id"
  STAGE_ID="$id"
  STAGE=creating
  "${create[@]}" >&2

  # Find the draft just created. Ask for the tag directly first: the releases
  # list can lag a fresh draft (on 2026-12-02 two runs in a row listed nothing
  # for over a minute after the create, while a lookup by tag found it at
  # once). Fall back to the list, and keep trying for up to a minute.
  rid=""
  for _ in $(seq 1 12); do
    rid="$(gh release view "runner-$id" --repo "$REPO" --json databaseId,isDraft \
      --jq '"\(.databaseId)\t\(.isDraft)"' 2>/dev/null || true)"
    [ -n "$rid" ] && break
    rid="$(gh api --paginate "repos/$REPO/releases?per_page=100" \
      --jq ".[] | select(.tag_name == \"runner-$id\") | [.id, .draft] | @tsv")" ||
      die "could not list releases to find the draft just created"
    [ -n "$rid" ] && break
    sleep 5
  done
  [ -n "$rid" ] || die "the draft just created for runner-$id did not appear in the releases list within a minute"
  [ "$(grep -c . <<<"$rid")" -eq 1 ] || die "expected one release for runner-$id, found: $rid"
  IFS=$'\t' read -r rid draft <<<"$rid"
  [[ $rid =~ ^[0-9]+$ ]] || die "the release just created has no numeric id"
  [ "$draft" = "true" ] || die "release $rid for runner-$id is not a draft"
  DRAFT_ID="$rid"
  STAGE=draft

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

  # Publish the draft just read back, by its id, not whatever the tag names.
  STAGE=publishing
  gh api -X PATCH "repos/$REPO/releases/$rid" -F draft=false -f make_latest=false >/dev/null ||
    die "could not publish release $rid"

  IFS=$'\t' read -r got_rid draft prerelease <<<"$(gh api "repos/$REPO/releases/tags/runner-$id" \
    --jq '[.id, .draft, .prerelease] | @tsv')"
  [ "$got_rid" = "$rid" ] && [ "$draft" = "false" ] ||
    die "runner-$id did not publish as release $rid (id $got_rid, draft $draft)"
  STAGE=published
  [ "$prerelease" = "false" ] || die "runner-$id was published as a prerelease"
  [ "$(gh api "repos/$REPO/git/ref/tags/runner-$id" --jq '.object.type + " " + .object.sha')" = "commit $full" ] ||
    die "tag runner-$id does not point at commit $full"

  new_dir public
  for name in SHA256SUMS $(asset_names); do
    fetch_public "$base/$name" "$DIR/$name" || die "could not download $base/$name anonymously"
  done
  cmp -s "$DIR/SHA256SUMS" "$assets/SHA256SUMS" || die "the public SHA256SUMS differs from the one uploaded"
  check_sums "$DIR/SHA256SUMS" >&2 || die "the public downloads do not match SHA256SUMS"

  if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    summary "$id" "$full" "$run" "$assets" >>"$GITHUB_STEP_SUMMARY"
  fi
  summary "$id" "$full" "$run" "$assets"
}

# Read-only. Confirms a published runner-<id> from any checkout, for example
# after a workflow run failed past publishing.
cmd_verify_published() {
  local id="$1" tag="runner-$1" releases published deletes rid prerelease url
  local ref full listing name size digest state triple sha artifacts line expired expires
  local base="https://github.com/$REPO/releases/download/runner-$1"
  check_id "$id"

  releases="$(gh api --paginate "repos/$REPO/releases?per_page=100" \
    --jq ".[] | select(.tag_name == \"$tag\") | [.id, .draft, .prerelease, .html_url] | @tsv")" ||
    die "could not list the releases of $REPO"
  [ -n "$releases" ] || die "$REPO has no release $tag (published or draft), so there is nothing to verify"
  published="$(awk -F'\t' '$2 == "false"' <<<"$releases")"
  if [ -z "$published" ]; then
    deletes="$(awk -F'\t' -v repo="$REPO" '{ print "    gh api -X DELETE repos/" repo "/releases/" $1 }' <<<"$releases")"
    die "$tag is only a draft, not published. Once no run of the Publish runner release workflow is in progress, delete it and run the workflow again:
$deletes"
  fi
  [ "$(grep -c . <<<"$published")" -eq 1 ] || die "$REPO has more than one published release for $tag"
  IFS=$'\t' read -r rid _ prerelease url <<<"$published"
  [[ $rid =~ ^[0-9]+$ ]] || die "release $tag has no numeric id"
  [ "$prerelease" = "false" ] || die "$tag ($url) is marked as a prerelease"
  say "$tag is published: $url"

  ref="$(gh api "repos/$REPO/git/ref/tags/$tag" --jq '.object.type + " " + .object.sha')" ||
    die "could not read tag $tag"
  full="${ref#commit }"
  [ "$ref" = "commit $full" ] && [[ $full =~ ^[0-9a-f]{40}$ ]] || die "tag $tag does not point at a commit ($ref)"
  [ "${full:0:9}" = "$id" ] || die "tag $tag points at commit $full, whose short hash is not $id"
  say "tag $tag points at commit $full"

  listing="$(gh api "repos/$REPO/releases/$rid" \
    --jq '.assets[] | [.name, .size, (.digest // "-"), .state] | @tsv' | LC_ALL=C sort)" ||
    die "could not read release $rid's assets"
  [ "$(cut -f1 <<<"$listing" | tr '\n' ' ')" = "SHA256SUMS $(asset_names | tr '\n' ' ')" ] ||
    die "$tag holds [ $(cut -f1 <<<"$listing" | tr '\n' ' ')], not exactly SHA256SUMS $(asset_names | tr '\n' ' ')"

  # Anonymous downloads; GitHub's own size and digest must agree with them.
  new_dir "verify-published-$id"
  while IFS=$'\t' read -r name size digest state; do
    [ "$state" = "uploaded" ] || die "asset $name is $state, not uploaded"
    fetch_public "$base/$name" "$DIR/$name" || die "could not download $base/$name anonymously"
    [ "$size" = "$(size_of "$DIR/$name")" ] ||
      die "asset $name is listed as $size bytes, but $(size_of "$DIR/$name") were downloaded"
    if [ "$digest" != "-" ]; then
      [ "$digest" = "sha256:$(sha256_of "$DIR/$name")" ] ||
        die "asset $name is listed with digest $digest, but the download is sha256:$(sha256_of "$DIR/$name")"
    fi
  done <<<"$listing"
  check_sums_names "$DIR/SHA256SUMS"
  check_sums "$DIR/SHA256SUMS" >&2 || die "the published binaries do not match the published SHA256SUMS"
  for triple in $TARGETS; do
    carries_id "$DIR/daycare-runner-$triple" "$id"
  done

  # A second source while it lasts: CI's own .sha256 for each binary.
  local compared=0
  find_ci_run "$full"
  if [ -z "$CI_RUN" ]; then
    say "no successful ci.yml push run on main for $full was found, so CI's .sha256 files were not compared"
  else
    artifacts="$(ci_artifacts "$CI_RUN")" || exit 1
    for triple in $TARGETS; do
      name="daycare-runner-$id-$triple"
      line="$(awk -F'\t' -v n="$name" '$1 == n' <<<"$artifacts")"
      expired=""
      expires=""
      [ -z "$line" ] || IFS=$'\t' read -r _ expired _ expires <<<"$line"
      if [ "$expired" != "false" ]; then
        say "CI run $CI_RUN no longer holds $name${expires:+ (expired $expires)}, so it was not compared"
        continue
      fi
      gh run download "$CI_RUN" --repo "$REPO" --name "$name" --dir "$DIR/ci-$triple" ||
        die "could not download artifact $name from run $CI_RUN"
      artifact_sha256 "$DIR/ci-$triple" "$triple"
      sha="$(sha256_of "$DIR/daycare-runner-$triple")"
      [ "$sha" = "$ARTIFACT_SHA" ] ||
        die "the published daycare-runner-$triple is $sha, but CI run $CI_RUN's .sha256 says $ARTIFACT_SHA"
      say "daycare-runner-$triple matches CI run $CI_RUN's .sha256"
      compared=$((compared + 1))
    done
  fi

  for triple in $TARGETS; do
    emit "sha256_$(triple_key "$triple")" "$(sha256_of "$DIR/daycare-runner-$triple")"
  done
  if [ "$compared" -ne 3 ]; then
    # Everything above checked GitHub's bytes against GitHub's own files.
    # Without CI's hashes there is no second source here: the platform's pins
    # are the one left.
    die "$tag is published and consistent with its own SHA256SUMS, but only $compared of 3 binaries were compared with CI's hashes, so this is not an independent check. Compare it with the pins the platform committed: node scripts/release/check-runner-release.mjs in a platform checkout whose pointer names $id."
  fi
  say "$tag is published and checks out against CI's own hashes"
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
verify-published)
  [ $# -eq 1 ] || usage
  cmd_verify_published "$1"
  ;;
*) usage ;;
esac
