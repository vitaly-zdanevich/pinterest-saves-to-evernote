#!/bin/sh
# Check only file metadata inside the job container. The runner host cannot
# hash a checkpoint written with the container user's private permissions.
set -eu

if [ -f "$STATE_PATH" ]; then
    echo 'present=true' >> "$GITHUB_OUTPUT"
else
    echo 'present=false' >> "$GITHUB_OUTPUT"
fi
