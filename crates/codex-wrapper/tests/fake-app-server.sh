#!/usr/bin/env bash
# Fake `codex app-server` for the unit tests in src/app_server.rs.
#
# The message shapes are transcribed from captured codex-cli 0.149.0 sessions
# (stdio transport, one JSON object per line, no `jsonrpc` field). Ids, paths,
# and timestamps are synthetic; the shapes are not. The captured facts this
# relies on are listed in the module documentation of `app_server`.
#
# Behaviour is chosen with FAKE_APP_SERVER_MODE:
#
#   turn           a turn that completes by itself (default)
#   held           a turn that stays open until `turn/steer` or `turn/interrupt`
#   approval       a turn that stops on a server-initiated approval request
#   silent         never answers `initialize`
#   mute-after-init  answers `initialize`, then ignores every request
#   noisy-stderr   writes about 500 KB to stderr before answering `initialize`
#   exit-on-start  fails before serving, as the CLI does for an unknown `-c` key
#                  under --strict-config
#   exit-on-turn   exits without answering `turn/start`
#   exit-clean     exits 0 before answering `initialize`
#   close-stdin    closes its stdin at once, so the client's first write fails,
#                  then fails as `exit-on-start` does a moment later
#   bad-init       answers `initialize` with a line that is not valid JSON
#   no-result      answers `thread/start` with an id and neither result nor error
#   flood          sends one very long notification after `initialized`
#   bad-json       sends a line that starts like JSON but is not
#   spawns-child   as `turn`, and records its pid and a child's, like
#                  fake-codex-spawns-child.sh. On SIGTERM it writes
#                  "$CODEX_WRAPPER_TEST_PIDFILE.term" and exits, so a test can
#                  tell a graceful stop from a kill.
#   ignores-eof    as `turn`, but keeps running after stdin closes, and
#                  handles SIGTERM like `spawns-child`
#   exit-on-eof    exits 17 when stdin closes
#   signal-on-eof  dies from SIGUSR1 when stdin closes
#   exit-on-term   survives stdin close, then exits from its SIGTERM trap
#                  with FAKE_APP_SERVER_TERM_EXIT_CODE (default 17)
#   ignores-term   survives stdin close and SIGTERM
#   late-exit      records SIGTERM at FAKE_APP_SERVER_TERM_MARKER, and
#                  independently waits for FAKE_APP_SERVER_EXIT_GATE to exit 17
#   burst          as `turn`, but `thread/start` sends FAKE_APP_SERVER_BURST
#                  (default 20) `thread/status/changed` notifications before
#                  its answer
#   stops-reading  answers `initialize`, then never reads its stdin again,
#                  as a server stuck in a long operation would not
#
# FAKE_APP_SERVER_ITEMS=legacy makes `turn/completed` carry no items, as
# codex-cli 0.145.0 does.
#
# CODEX_WRAPPER_TEST_PIDFILE names the file `spawns-child` and `ignores-eof`
# write their pids to. FAKE_APP_SERVER_LOG, when set, receives every line the
# client sends, so a test can assert what is on the wire.

mode="${FAKE_APP_SERVER_MODE:-turn}"

THREAD=01a0d1a2-5f2e-7263-a97b-cabf3e78caff
TURN=01a0d1a2-5f9f-75c1-9305-fa382e7b37bc
CWD=/tmp/fixture

if [ "$mode" = exit-clean ]; then
  exit 0
fi

if [ "$mode" = close-stdin ]; then
  exec 0<&-
  sleep 0.3
  echo 'Error: unknown configuration field `bogus_key` in -c/--config override' >&2
  exit 1
fi

if [ "$mode" = exit-on-start ]; then
  echo 'Error: unknown configuration field `bogus_key` in -c/--config override' >&2
  exit 1
fi

if [ "$mode" = spawns-child ] || [ "$mode" = ignores-eof ]; then
  if [ "${CODEX_WRAPPER_TEST_IGNORE_TERM:-}" = 1 ]; then
    sh -c 'trap "" TERM; touch "$CODEX_WRAPPER_TEST_PIDFILE.ready"; exec sleep 60' &
  else
    sleep 60 &
  fi
  child=$!
  if [ "${CODEX_WRAPPER_TEST_IGNORE_TERM:-}" = 1 ]; then
    while [ ! -f "$CODEX_WRAPPER_TEST_PIDFILE.ready" ]; do sleep 0.01; done
  fi
  {
    echo "parent=$$"
    echo "child=$child"
  } > "$CODEX_WRAPPER_TEST_PIDFILE"
fi
if [ "$mode" = spawns-child ] || [ "$mode" = ignores-eof ]; then
  trap 'touch "$CODEX_WRAPPER_TEST_PIDFILE.term"; exit 0' TERM
fi
case "$mode" in
  exit-on-term) trap 'exit "${FAKE_APP_SERVER_TERM_EXIT_CODE:-17}"' TERM ;;
  ignores-term) trap '' TERM ;;
  late-exit) trap ': > "$FAKE_APP_SERVER_TERM_MARKER"' TERM ;;
esac

THREAD_JSON='{"id":"'$THREAD'","extra":null,"sessionId":"'$THREAD'","forkedFromId":null,"parentThreadId":null,"preview":"","ephemeral":true,"section":null,"sectionEnteredAt":null,"projectId":null,"historyMode":"legacy","modelProvider":"openai","createdAt":1790223474,"updatedAt":1790223474,"recencyAt":1790223474,"status":{"type":"idle"},"path":null,"cwd":"'$CWD'","cliVersion":"0.149.0","source":"vscode","canAcceptDirectInput":true,"threadSource":null,"agentNickname":null,"agentRole":null,"gitInfo":null,"name":null,"turns":[]}'

emit() { printf '%s\n' "$1"; }
result() { emit '{"id":'"$1"',"result":'"$2"'}'; }
error() { emit '{"error":{"code":-32600,"message":"'"$2"'"},"id":'"$1"'}'; }
notify() { emit '{"method":"'"$1"'","params":'"$2"',"emittedAtMs":1790223474595}'; }

status_changed() {
  notify thread/status/changed '{"threadId":"'$THREAD'","status":'"$1"'}'
}

# The tail of every turn: usage, back to idle, and the terminal notification.
finish_turn() {
  # $1 status, $2 items json
  active=0
  notify thread/tokenUsage/updated '{"threadId":"'$THREAD'","turnId":"'$TURN'","tokenUsage":{"total":{"totalTokens":14585,"inputTokens":14524,"cachedInputTokens":7040,"cacheWriteInputTokens":0,"outputTokens":61,"reasoningOutputTokens":0},"last":{"totalTokens":14585,"inputTokens":14524,"cachedInputTokens":7040,"cacheWriteInputTokens":0,"outputTokens":61,"reasoningOutputTokens":0},"modelContextWindow":258400}}'
  status_changed '{"type":"idle"}'
  case "$1" in
    completed) itemsView=summary ;;
    *) itemsView=notLoaded ;;
  esac
  # codex-cli 0.145.0 never puts items in turn/completed.
  if [ "${FAKE_APP_SERVER_ITEMS:-}" = legacy ]; then
    itemsView=notLoaded
    set -- "$1" '[]'
  fi
  notify turn/completed '{"threadId":"'$THREAD'","turn":{"id":"'$TURN'","items":'"$2"',"itemsView":"'$itemsView'","status":"'$1'","error":null,"startedAt":1790223474,"completedAt":1790223492,"durationMs":17837}}'
}

agent_message() {
  # $1 text: emits the item and returns its json in $AGENT_ITEM
  local item='{"type":"agentMessage","id":"msg_03c16d5d9128d3ac016ab4a48435e487d0ac76257eac5001cc","text":"'"$1"'","phase":"final_answer","memoryCitation":null,"delivery":null}'
  AGENT_ITEM="$item"
  notify item/started '{"item":{"type":"agentMessage","id":"msg_03c16d5d9128d3ac016ab4a48435e487d0ac76257eac5001cc","text":"","phase":"final_answer","memoryCitation":null,"delivery":null},"threadId":"'$THREAD'","turnId":"'$TURN'","startedAtMs":1790223492225}'
  notify item/agentMessage/delta '{"threadId":"'$THREAD'","turnId":"'$TURN'","itemId":"msg_03c16d5d9128d3ac016ab4a48435e487d0ac76257eac5001cc","delta":"'"$1"'"}'
  notify item/completed '{"item":'"$item"',"threadId":"'$THREAD'","turnId":"'$TURN'","completedAtMs":1790223492412}'
}

complete_turn() {
  agent_message "$1"
  finish_turn completed "[$AGENT_ITEM]"
}

user_message() {
  # $1 text
  local item='{"type":"userMessage","id":"01a0d1a2-a0f6-72b3-9064-d0437f9a20cb","clientId":null,"content":[{"type":"text","text":"'"$1"'","text_elements":[]}]}'
  notify item/started '{"item":'"$item"',"threadId":"'$THREAD'","turnId":"'$TURN'","startedAtMs":1790223491318}'
  notify item/completed '{"item":'"$item"',"threadId":"'$THREAD'","turnId":"'$TURN'","completedAtMs":1790223491318}'
}

start_turn() {
  active=1
  result "$1" '{"turn":{"id":"'$TURN'","items":[],"itemsView":"notLoaded","status":"inProgress","error":null,"startedAt":null,"completedAt":null,"durationMs":null}}'
  status_changed '{"type":"active","activeFlags":[]}'
  notify turn/started '{"threadId":"'$THREAD'","turn":{"id":"'$TURN'","items":[],"itemsView":"notLoaded","status":"inProgress","error":null,"startedAt":1790223474,"completedAt":null,"durationMs":null}}'
}

request_re='^\{"id":(-?[0-9]+),"method":"([^"]*)"'
notification_re='^\{"method":"([^"]*)"'
reply_re='^\{"id":(-?[0-9]+),"result":'

initialized=0
awaiting_approval=0
active=0

while IFS= read -r line; do
  [ -n "${FAKE_APP_SERVER_LOG:-}" ] && printf '%s\n' "$line" >> "$FAKE_APP_SERVER_LOG"
  if [[ $line =~ $request_re ]]; then
    id=${BASH_REMATCH[1]}
    method=${BASH_REMATCH[2]}
  elif [[ $line =~ $reply_re ]]; then
    # The client answering a server-initiated request.
    if [ "$awaiting_approval" = 1 ]; then
      awaiting_approval=0
      decision=none
      [[ $line =~ \"decision\":\"([^\"]*)\" ]] && decision=${BASH_REMATCH[1]}
      notify serverRequest/resolved '{"threadId":"'$THREAD'","requestId":0}'
      complete_turn "decision: $decision"
    fi
    continue
  elif [[ $line =~ $notification_re ]]; then
    if [ "${BASH_REMATCH[1]}" = initialized ]; then
      initialized=1
      notify remoteControl/status/changed '{"status":"disabled","serverName":"host.local","installationId":"00000000-0000-0000-0000-000000000000","environmentId":null}'
      case "$mode" in
        flood)
          pad=$(printf 'x%.0s' $(seq 1 4000))
          notify noise '{"pad":"'"$pad"'"}'
          ;;
        bad-json) emit '{"method": oops' ;;
        stops-reading) exec sleep 60 ;;
      esac
    fi
    continue
  else
    continue
  fi

  if [ "$method" = initialize ]; then
    if [ "$initialized" = 1 ]; then
      error "$id" "Already initialized"
      continue
    fi
    [ "$mode" = silent ] && continue
    if [ "$mode" = bad-init ]; then
      emit '{"id":'"$id"',"result": oops'
      continue
    fi
    if [ "$mode" = noisy-stderr ]; then
      for _ in $(seq 1 2000); do
        printf '\033[2m2026-09-24T04:17:33.188167Z\033[0m \033[31mERROR\033[0m \033[2mrmcp::transport::worker\033[0m\033[2m:\033[0m worker quit with fatal: Transport channel closed, when Client(HttpRequest(HttpRequest("http/request failed: error sending request for url (http://127.0.0.1:3001/)")))\n' >&2
      done
    fi
    user_agent='codex-wrapper-test/0.149.0 (Mac OS 27.0.0; arm64) test (codex-wrapper-test; 0)'
    if [ -n "${CODEX_WRAPPER_TEST_FD:-}" ]; then
      if ( : >&"$CODEX_WRAPPER_TEST_FD" ) 2>/dev/null; then
        user_agent=fd-open
      else
        user_agent=fd-closed
      fi
    fi
    result "$id" '{"userAgent":"'"$user_agent"'","codexHome":"/home/user/.codex","platformFamily":"unix","platformOs":"macos"}'
    continue
  fi

  if [ "$initialized" != 1 ]; then
    error "$id" "Not initialized"
    continue
  fi
  [ "$mode" = mute-after-init ] && continue

  case "$method" in
    thread/start)
      if [ "$mode" = no-result ]; then
        emit '{"id":'"$id"'}'
        continue
      fi
      if [ "$mode" = burst ]; then
        for _ in $(seq 1 "${FAKE_APP_SERVER_BURST:-20}"); do
          status_changed '{"type":"idle"}'
        done
      fi
      result "$id" '{"thread":'"$THREAD_JSON"',"model":"gpt-5.6-sol","modelProvider":"openai","serviceTier":"default","cwd":"'$CWD'","runtimeWorkspaceRoots":["'$CWD'"],"instructionSources":[],"approvalPolicy":"never","approvalsReviewer":"auto_review","sandbox":{"type":"readOnly","networkAccess":false},"activePermissionProfile":null,"reasoningEffort":"medium","multiAgentMode":"explicitRequestOnly"}'
      notify thread/started '{"thread":'"$THREAD_JSON"'}'
      ;;
    turn/start)
      if [ "$mode" = exit-on-turn ]; then
        echo 'fatal: connection to the model provider was lost' >&2
        exit 5
      fi
      start_turn "$id"
      case "$mode" in
        held) : ;;
        approval)
          notify item/started '{"item":{"type":"commandExecution","id":"exec-2835e0b7-4c39-43f0-8407-ea5344c79846","pluginId":null,"scriptPath":null,"command":"/bin/zsh -lc '"'"'touch created.txt'"'"'","cwd":"'$CWD'","processId":null,"source":"agent","status":"inProgress","commandActions":[{"type":"unknown","command":"touch created.txt"}],"aggregatedOutput":null,"exitCode":null,"durationMs":null},"threadId":"'$THREAD'","turnId":"'$TURN'","startedAtMs":1790223503899}'
          emit '{"method":"item/commandExecution/requestApproval","id":0,"params":{"threadId":"'$THREAD'","turnId":"'$TURN'","itemId":"exec-2835e0b7-4c39-43f0-8407-ea5344c79846","startedAtMs":1790223503898,"environmentId":"local","command":"/bin/zsh -lc '"'"'touch created.txt'"'"'","cwd":"'$CWD'","commandActions":[{"type":"unknown","command":"touch created.txt"}],"proposedExecpolicyAmendment":["touch","created.txt"],"availableDecisions":["accept",{"acceptWithExecpolicyAmendment":{"execpolicy_amendment":["touch","created.txt"]}},"cancel"]}}'
          awaiting_approval=1
          ;;
        *) complete_turn ok ;;
      esac
      ;;
    turn/steer)
      expected=""
      [[ $line =~ \"expectedTurnId\":\"([^\"]*)\" ]] && expected=${BASH_REMATCH[1]}
      if [ "$active" != 1 ]; then
        error "$id" "no active turn to steer"
      elif [ "$expected" != "$TURN" ]; then
        error "$id" "expected active turn id \`$expected\` but found \`$TURN\`"
      else
        result "$id" '{"turnId":"'$TURN'"}'
        text=""
        [[ $line =~ \"text\":\"([^\"]*)\" ]] && text=${BASH_REMATCH[1]}
        user_message "$text"
        complete_turn "DONE STEERED"
      fi
      ;;
    turn/interrupt)
      target=""
      [[ $line =~ \"turnId\":\"([^\"]*)\" ]] && target=${BASH_REMATCH[1]}
      if [ "$active" != 1 ]; then
        error "$id" "no active turn to interrupt"
      elif [ "$target" != "$TURN" ]; then
        error "$id" "expected active turn id $target but found $TURN"
      else
        result "$id" '{}'
        finish_turn interrupted '[]'
      fi
      ;;
    *)
      error "$id" "Invalid request: unknown variant \`$method\`, expected one of \`initialize\`, \`thread/start\`, \`turn/start\`"
      ;;
  esac
done

# The real server exits 0 when stdin closes.
case "$mode" in
  ignores-eof) wait "$child" ;;
  exit-on-eof) exit 17 ;;
  signal-on-eof) kill -USR1 "$$" ;;
  exit-on-term) while :; do sleep 60; done ;;
  ignores-term) exec sleep 60 ;;
  late-exit)
    while [ ! -f "$FAKE_APP_SERVER_EXIT_GATE" ]; do sleep 0.01; done
    exit 17
    ;;
esac
exit 0
