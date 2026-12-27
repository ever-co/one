#!/bin/sh
# Plays `ever-one build-step` in `builder-kubernetes`' conformance (spec 032 / H11): runs the script
# the test put in the job (`EVER_BUILD_JOB`), base64, as the build argument EVER_STANDIN_SCRIPT.
# Whatever it prints is the build's output, as the real step's would be.
set -e
script=$(sed -n 's|.*"EVER_STANDIN_SCRIPT":"\([A-Za-z0-9+/=]*\)".*|\1|p' "$EVER_BUILD_JOB")
if [ -z "$script" ]; then
  echo "build-standin: the job has no EVER_STANDIN_SCRIPT" >&2
  exit 2
fi
printf '%s' "$script" | base64 -d > /tmp/standin-script.sh
exec sh /tmp/standin-script.sh
