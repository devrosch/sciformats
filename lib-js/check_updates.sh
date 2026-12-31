#!/bin/sh
# Copyright (c) 2025 Robert Schiwon
#
# Permission is hereby granted, free of charge, to any person obtaining a copy of
# this software and associated documentation files (the "Software"), to deal in
# the Software without restriction, including without limitation the rights to
# use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of
# the Software, and to permit persons to whom the Software is furnished to do so,
# subject to the following conditions:
#
# The above copyright notice and this permission notice shall be included in all
# copies or substantial portions of the Software.
#
# THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
# IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS
# FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
# COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER
# IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
# CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.


# Check for package updates. Run from Rust project root directory.

# Prerequisites required:
# - Rust Toolchain (https://www.rust-lang.org/tools/install) including cargo.

set -eu

if update_output="$(CARGO_TERM_COLOR=never cargo update --dry-run 2>&1)"; then
  :
else
  printf '%s\n' "$update_output" >&2
  exit 1
fi

num_outdated_packages="$(printf '%s\n' "$update_output" |
  awk '/^[[:space:]]+(Updating|Adding|Removing) [[:alnum:]_-]+ v[0-9]/ { count++ } END { print count+0 }')"

if [ "$num_outdated_packages" -gt 0 ]; then
  echo "Number of dependency changes detected: $num_outdated_packages"
  printf '%s\n' "$update_output" |
    grep -E '^[[:space:]]+(Updating|Adding|Removing) [[:alnum:]_-]+ v[0-9]'
  echo "Run \"cargo update --dry-run\" to list and \"cargo update\" to update them."
  exit 1
fi
