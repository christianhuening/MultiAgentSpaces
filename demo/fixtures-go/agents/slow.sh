#!/bin/sh
# Scripted agent that only sleeps (seconds in $1, default 600), so that a worker can
# be killed mid-task. exec keeps a single process to kill.
exec sleep "${1:-600}"
