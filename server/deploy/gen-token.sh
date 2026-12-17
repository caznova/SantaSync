#!/usr/bin/env bash
set -euo pipefail
# 32 random bytes encode as 64 allowed characters (256 bits of entropy).
od -An -N32 -tx1 /dev/urandom | tr -d ' \n'
printf '\n'
