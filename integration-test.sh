#!/bin/sh

#
# Builds the agent and runs all tests, including tests/integration.rs:
# a real `git push` / `git lfs pull` of a few hundred files through the agent,
# with `ssh` replaced by a stand-in that serves SFTP from a temporary
# directory and counts connections. Nothing outside temp directories is touched.
#
# Assumes the script is run from the project directory.
#

set -e

cargo test "$@" -- --nocapture
