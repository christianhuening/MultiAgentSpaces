#!/bin/sh
# Stands in for the Claude CLI when it is asked for its version. Fails for anything else, and
# if it is given anything that pays for a model.
[ "$*" = --version ] && [ -z "${ANTHROPIC_API_KEY-}" ] || exit 7
echo "0.0.0 (fake)"
