#!/bin/sh
# Stand-in for the infinitary-axi command. It prints the answer shapes the real
# command prints (`say` with --json, the bare command's `tasks` line, and
# `error:`/`code:` lines for a refusal) and records each call for the tests.
#
# $STANDIN_DIR/mode: ok | closed (NO_CHANNEL) | refused (REFUSED)
# $STANDIN_DIR/reply: the reply line `say` answers with (default: none yet)
dir="${STANDIN_DIR:-.}"
mkdir -p "$dir/calls"
stamp="$(date +%s%N)-$$"
printf '%s\0' "$@" > "$dir/calls/$stamp"
if [ -n "${INFINITARY_AXI_KEY+x}" ]; then touch "$dir/saw-key"; fi

mode=ok
[ -f "$dir/mode" ] && mode="$(cat "$dir/mode")"
if [ "$mode" = closed ]; then
  printf 'error: Infinitary is not running\ncode: NO_CHANNEL\n'
  exit 1
fi
if [ "$mode" = refused ]; then
  printf 'error: the command is switched off in Settings\ncode: REFUSED\n'
  exit 1
fi

case "$1" in
  say)
    reply=""
    [ -f "$dir/reply" ] && reply="$(cat "$dir/reply")"
    [ -z "$reply" ] && reply="none yet after 50 s"
    printf '{"sent":"yes","reply":"%s","cards":"0 new cards from your first mate"}\n' "$reply"
    ;;
  note)
    printf '{"id":"evt-1","recorded":true,"rules":1}\n'
    ;;
  --*)
    # The real command refuses a flag before the command.
    printf 'error: Flags must come after the command\ncode: MALFORMED\n'
    exit 2
    ;;
  *)
    printf 'bin: infinitary-axi\ncards: 0 open cards\ntasks: 2 waiting on you · 3 working · 1 idle · 4 queued · 5 in the backlog · 6 done this week\nworking[1]: PRIV-1 private task title\n'
    ;;
esac
