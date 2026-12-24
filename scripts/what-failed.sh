#!/bin/bash
# what-failed.sh LOG: for GitHub Actions. Shows what a log of `cargo test` says
# about the tests that failed on the run's own page, which anyone can read; the
# log itself needs a GitHub account.
[ -f "$1" ] || exit 0
log=$(sed $'s/\x1b\\[[0-9;]*m//g' "$1" | tr -d '\r' | grep -avE ' (TRACE|DEBUG|INFO) ' | cut -c1-400)
said=$(
  echo "$log" | awk '/^failures:$/ { on = 1 } /^test result/ { on = 0 } on && /^    [a-z]/'
  echo "$log" | awk '/^error/ || /panicked at / { n = 7 } n > 0 { print; n-- }'
)
# GitHub shows ten of these for a step, each of a limited length
for ((at = 0; at < ${#said} && at < 24000; at += 3000)); do
  part=${said:at:3000}
  part=${part//'%'/%25}
  echo "::error title=What failed::${part//$'\n'/%0A}"
done
