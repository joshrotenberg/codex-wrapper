#!/usr/bin/env bash
# Fake codex that rejects its arguments and exits without reading stdin.
#
# Stands in for a CLI that fails before it gets to the prompt, such as a
# rejected option or a sign-in failure. A stdin prompt larger than the pipe
# buffer then meets a closed pipe, and the wrapper has to report this exit
# rather than the write error. The message is a placeholder; nothing parses it.
echo "error: the fake CLI refused to start" >&2
exit 1
