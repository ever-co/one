#!/usr/bin/env bash
# Pulls an image this workflow has just pushed, named by its digest: pull-pushed.sh <image@sha256:…>
#
# The registry can answer `not found` for a second or two after a push has ended. So a few tries,
# 5 seconds apart, for this one command. What is tested afterwards is tried once.
set -euo pipefail

image="${1:?usage: pull-pushed.sh <image@sha256:...>}"
# Without a digest (a step's id that changed, say) this would test another image than the one pushed.
if [[ ! "${image}" =~ @sha256:[0-9a-f]{64}$ ]]; then
  echo "::error::not an image named by its digest: ${image}"
  exit 2
fi
for try in 1 2 3 4 5 6; do
  if docker pull --quiet "${image}"; then exit 0; fi
  if [ "${try}" -lt 6 ]; then
    echo "try ${try} of 6: the registry does not have it yet"
    sleep 5
  fi
done
echo "::error::the registry does not have ${image}, 25 seconds after it was pushed"
exit 1
