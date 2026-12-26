#!/usr/bin/env bash
# Decide whether the analysis cache may be saved.
#
# polint validates every artifact in this entry when it reads it, so an entry
# from a run that failed or reported findings is safe and worth keeping. An
# entry from a run that analyzed nothing, such as `polint --version`, is not:
# `actions/cache` never overwrites a key once it exists, so every later run
# would get an exact hit that saves it no work, and never save a better one.
#
# Inputs (environment):
#   POLINT_ACTION_ANALYSIS_MARKER_FILE  file written before the cache was restored
#
# Outputs: save

set -uo pipefail

cache_root="$(pwd -P)/.polint/cache"
marker="${POLINT_ACTION_ANALYSIS_MARKER_FILE:-}"

# Restored files keep the time an earlier run wrote them, so only files that this
# run wrote are newer than the marker.
written=""
if [[ -n "${marker}" && -f "${marker}" ]]; then
    written="$(
        find "${cache_root}/analysis" "${cache_root}/layers" \
            "${cache_root}/derived" "${cache_root}/semantic-store" \
            -type f -newer "${marker}" -print 2>/dev/null | head -n 1
    )"
fi

if [[ -n "${written}" ]]; then
    save=true
else
    save=false
    echo "polint analysis cache: not saved (this run wrote no analysis artifacts)"
fi
printf 'save=%s\n' "${save}" >> "${GITHUB_OUTPUT:-/dev/null}"
exit 0
