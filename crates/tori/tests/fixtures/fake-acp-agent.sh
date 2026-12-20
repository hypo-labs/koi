#!/bin/sh
# A fake ACP agent for Tori's unit tests (crates/tori/src/native_acp.rs, module
# `tests::fake`). Speaks newline-delimited JSON-RPC over stdio, just enough of
# ACP v1 for one scenario, and appends what it receives to a log file.
#
# Usage: fake-acp-agent.sh <scenario> <log-file>
#
# Scenarios:
#   exit-at-startup  reads the first request, writes to stderr and exits 3
#   v2               answers initialize with protocolVersion 2
#   auth             session/new fails with auth_required (-32000)
#   refuse           the prompt ends with stopReason refusal
#   end-turn         the prompt ends with end_turn (no close capability)
#   images           advertises promptCapabilities.image; ends with end_turn
#   close            advertises session/close; the prompt ends with end_turn
#   close-missing    like close, but session/close answers -32002
#   cancel           streams "working", then answers session/cancel with cancelled
#   cancel-perm      streams "working"; after session/cancel asks a permission and
#                    ends cancelled only if the client answered it cancelled
#   hang             streams "working", then ignores everything (even SIGTERM)
#   tools            reports a plan, a session title, commands, an image block
#                    and one tool call's lifecycle (pending → in_progress →
#                    completed with a diff), then ends with end_turn
#   subagent         announces a running child session, ends the prompt, and one
#                    second later the child runs a tool, goes idle and the parent
#                    writes a closing line (ADR-0077)
#   subagent-hang    announces a running child, ends the prompt, streams
#                    "working"; the child goes idle only on session/cancel
#
# Test-only. Never used by product code.

scenario=$1
log=$2
echo "pid $$" >> "$log"
# The launch's extra env reaches the child (ADR-0073).
[ -n "$FAKE_ACP_MARK" ] && echo "mark $FAKE_ACP_MARK" >> "$log"

# The request id, JSON-encoded as received (the SDK sends string ids).
id_of() { printf '%s' "$1" | sed -nE 's/^[{]"jsonrpc":"2.0","id":("[^"]*"|[0-9]+).*/\1/p'; }
reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"; }
fail() { printf '{"jsonrpc":"2.0","id":%s,"error":{"code":%s,"message":"%s"}}\n' "$1" "$2" "$3"; }
update() {
  printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":%s}}\n' "$1"
}
chunk() {
  printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"%s\\n"}}}}\n' "$1"
}

if [ "$scenario" = exit-at-startup ]; then
  # Read the first request before dying, like an adapter that boots, checks
  # its login and gives up. Exiting without reading would race the client's
  # write of `initialize` (EPIPE), and the stderr below could be lost.
  IFS= read -r _first || true
  echo "fake-agent: starting" >&2
  echo "fake-agent: not logged in" >&2
  exit 3
fi

caps='{}'
case $scenario in
  close|close-missing) caps='{"sessionCapabilities":{"close":{}}}' ;;
  images) caps='{"promptCapabilities":{"image":true}}' ;;
esac
version=1
[ "$scenario" = v2 ] && version=2
auth='[{"id":"fake-login","name":"Log in to Fake","description":"Opens a browser"},{"id":"fake-term","name":"Terminal login","type":"terminal","args":["--login"],"env":{"FAKE_MODE":"x"}}]'

prompt_id=
while IFS= read -r line; do
  id=$(id_of "$line")
  case $line in
    *'"method":"initialize"'*)
      echo "initialize $line" >> "$log"
      reply "$id" "{\"protocolVersion\":$version,\"agentCapabilities\":$caps,\"authMethods\":$auth}"
      ;;
    *'"method":"session/new"'*)
      echo "session/new" >> "$log"
      if [ "$scenario" = auth ]; then
        fail "$id" -32000 "Authentication required"
      else
        reply "$id" '{"sessionId":"s1"}'
      fi
      ;;
    *'"method":"session/prompt"'*)
      echo "session/prompt" >> "$log"
      # How many pictures came with the prompt.
      echo "prompt image $(printf '%s' "$line" | grep -o '"type":"image"' | wc -l | tr -d ' ')" >> "$log"
      prompt_id=$id
      case $scenario in
        refuse) reply "$id" '{"stopReason":"refusal"}' ;;
        tools)
          update '{"sessionUpdate":"plan","entries":[{"content":"Read config","priority":"high","status":"completed"},{"content":"Flip debug","priority":"medium","status":"in_progress"}]}'
          update '{"sessionUpdate":"session_info_update","title":"Flip the debug flag"}'
          update '{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"test","description":"Run tests"}]}'
          update '{"sessionUpdate":"agent_message_chunk","content":{"type":"image","mimeType":"image/png","data":"iVBORw0KGgo="}}'
          update '{"sessionUpdate":"tool_call","toolCallId":"call_1","title":"Edit config.json","kind":"edit","status":"pending","locations":[{"path":"config.json"}]}'
          update '{"sessionUpdate":"tool_call_update","toolCallId":"call_1","status":"in_progress"}'
          update '{"sessionUpdate":"tool_call_update","toolCallId":"call_1","status":"completed","content":[{"type":"diff","path":"config.json","oldText":"debug: false\n","newText":"debug: true\n"}]}'
          reply "$id" '{"stopReason":"end_turn"}'
          ;;
        subagent)
          update '{"sessionUpdate":"subagent_update","sessionId":"c1","title":"Painter","state":{"state":"running"}}'
          printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"c1","update":{"sessionUpdate":"tool_call","toolCallId":"t1","title":"Paint koi.png","kind":"execute","status":"in_progress"}}}'
          printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"c1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"child chatter"}}}}'
          printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"c1","update":{"sessionUpdate":"usage_update","used":999999,"size":1000000}}}'
          reply "$id" '{"stopReason":"end_turn"}'
          (
            sleep 1
            printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"c1","update":{"sessionUpdate":"tool_call_update","toolCallId":"t1","status":"completed"}}}'
            update '{"sessionUpdate":"subagent_update","sessionId":"c1","state":{"state":"idle","stopReason":"end_turn"}}'
            chunk "child done"
            echo "child finished" >> "$log"
          ) &
          ;;
        subagent-hang)
          update '{"sessionUpdate":"subagent_update","sessionId":"c1","title":"Painter","state":{"state":"running"}}'
          reply "$id" '{"stopReason":"end_turn"}'
          chunk working
          ;;
        cancel|cancel-perm) chunk working ;;
        hang)
          chunk working
          trap '' TERM
          while :; do sleep 1; done
          ;;
        *) reply "$id" '{"stopReason":"end_turn"}' ;;
      esac
      ;;
    *'"method":"session/cancel"'*)
      echo "session/cancel" >> "$log"
      if [ "$scenario" = subagent-hang ]; then
        update '{"sessionUpdate":"subagent_update","sessionId":"c1","state":{"state":"idle","stopReason":"cancelled"}}'
      elif [ "$scenario" = cancel-perm ]; then
        printf '%s\n' '{"jsonrpc":"2.0","id":900,"method":"session/request_permission","params":{"sessionId":"s1","toolCall":{"toolCallId":"t1","kind":"edit"},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]}}'
      else
        reply "$prompt_id" '{"stopReason":"cancelled"}'
      fi
      ;;
    *'"method":"session/close"'*)
      echo "session/close" >> "$log"
      if [ "$scenario" = close-missing ]; then
        fail "$id" -32002 "Resource not found"
      else
        reply "$id" '{}'
      fi
      ;;
    *'"id":900'*)
      echo "permission $line" >> "$log"
      case $line in
        *'"cancelled"'*) reply "$prompt_id" '{"stopReason":"cancelled"}' ;;
        *) reply "$prompt_id" '{"stopReason":"refusal"}' ;;
      esac
      ;;
  esac
done
