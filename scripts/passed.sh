#!/bin/bash
# passed.sh: for GitHub Actions. Prints the id of the release rehearsal of this
# very commit (GITHUB_SHA) if everything in it passed, and `ci` on it as well:
# what it built and tried is then used, not built and tried again. Prints
# nothing otherwise. Needs GH_TOKEN with `actions: read`.
set -euo pipefail

none() { echo "no use of a rehearsal: $1" >&2; exit 0; }

# Pushed to the rehearsal branch of this repository, which takes the right to
# write to it, as a tag does. A pull request's run is never taken.
run_of() {
  gh api "repos/$GITHUB_REPOSITORY/actions/workflows/$1/runs?head_sha=$GITHUB_SHA&branch=release-rehearsal&event=push&per_page=20" |
    jq -r --arg sha "$GITHUB_SHA" --arg repo "$GITHUB_REPOSITORY" --arg path ".github/workflows/$1" '
      [.workflow_runs[]
        | select(.head_sha == $sha and .head_branch == "release-rehearsal" and .event == "push")
        | select(.head_repository.full_name == $repo and (.path | split("@")[0]) == $path)
      ] | max_by(.run_number) // empty
        | select(.status == "completed" and .conclusion == "success") | .id'
}

ci=$(run_of ci.yml) || none "GitHub did not say"
[ -n "$ci" ] || none "ci has not passed on this commit"
run=$(run_of release.yml) || none "GitHub did not say"
[ -n "$run" ] || none "no rehearsal of this commit passed"
# Kept for 90 days
kept=$(gh api "repos/$GITHUB_REPOSITORY/actions/runs/$run/artifacts?per_page=100" |
  jq -r '.artifacts[] | select(.expired | not) | .name') || none "GitHub did not say"
for name in installers-other installers-macos android-unsigned \
  programs-linux-x86_64-programs programs-linux-aarch64-programs; do
  grep -qx "$name" <<<"$kept" || none "$name of run $run is gone"
done
echo "rehearsal $run and ci $ci passed on $GITHUB_SHA" >&2
echo "$run"
