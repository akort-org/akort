#!/bin/sh
# Fake `claude -p` for provider_adapters_e2e: records argv, checks akort's launch flags and speaks stream-json.
set -u
log=${FAKE_CLAUDE_LOG:?}
store=${CLAUDE_CONFIG_DIR:?}/fake-sessions

{
  echo "--- argv"
  for arg in "$@"; do echo "$arg"; done
  echo "--- end"
} >>"$log"
echo "config_dir $CLAUDE_CONFIG_DIR" >>"$log"

fail() {
  echo "fake-claude: $*" >&2
  echo "fail $*" >>"$log"
  exit 2
}

print=0 verbose=0 strict=0 infmt= outfmt= mcp= session= resume=
while [ $# -gt 0 ]; do
  case "$1" in
  -p) print=1 ;;
  --verbose) verbose=1 ;;
  --strict-mcp-config) strict=1 ;;
  --input-format) shift; infmt=$1 ;;
  --output-format) shift; outfmt=$1 ;;
  --mcp-config) shift; mcp=$1 ;;
  --session-id) shift; session=$1 ;;
  --resume) shift; resume=$1 ;;
  --model) shift ;;
  esac
  shift
done

[ "$print" = 1 ] || fail "missing -p"
[ "$verbose" = 1 ] || fail "missing --verbose"
[ "$strict" = 1 ] || fail "missing --strict-mcp-config"
[ "$infmt" = stream-json ] || fail "input format $infmt"
[ "$outfmt" = stream-json ] || fail "output format $outfmt"
case "$mcp" in
*'"mcpServers":{"akort":'*'mcp.sock'*) ;;
*) fail "mcp-config lacks the akort server: $mcp" ;;
esac
[ -S "${AKORT_MCP_SOCK:?}" ] || fail "AKORT_MCP_SOCK is not a socket inside the session"

mkdir -p "$store"
if [ -n "$resume" ]; then
  [ -z "$session" ] || fail "--resume with --session-id"
  [ -f "$store/$resume" ] || fail "no stored session $resume"
  session=$resume
else
  [ -n "$session" ] || fail "neither --session-id nor --resume"
  [ ! -e "$store/$session" ] || fail "session $session already exists"
  : >"$store/$session"
fi
echo "pid $$ session $session" >>"$log"

usage='"usage":{"input_tokens":100,"cache_creation_input_tokens":20,"cache_read_input_tokens":30,"output_tokens":7}'

result() {
  printf '{"type":"result","subtype":"%s","is_error":%s,"duration_ms":1200,"session_id":"%s","user_message_uuids":["%s"],"result":"%s",%s}\n' "$1" "$2" "$session" "$uuid" "$3" "$usage"
}

# Native SDK shapes: a failed result carries `errors[]` and no `result` text.
result_errors() {
  printf '{"type":"result","subtype":"error_during_execution","is_error":true,"duration_ms":1200,"session_id":"%s","user_message_uuids":["%s"],"errors":["%s"],%s}\n' "$session" "$uuid" "$1" "$usage"
}

# SDKRateLimitEvent: rate_limit_info.{status,resetsAt,rateLimitType}.
rate_limit() {
  printf '{"type":"rate_limit_event","rate_limit_info":{"status":"%s","resetsAt":%s,"rateLimitType":"%s"},"uuid":"u-%s","session_id":"%s"}\n' "$1" "$2" "$3" "$1" "$session"
}

api_retry() {
  printf '{"type":"system","subtype":"api_retry","attempt":1,"max_retries":2,"retry_delay_ms":%s,"error_status":%s,"error":"%s","session_id":"%s"}\n' "$1" "$2" "$3" "$session"
}

# SDKAssistantMessage carrying the top-level `error` code.
assistant_error() {
  printf '{"type":"assistant","error":"%s","parent_tool_use_id":null,"session_id":"%s","message":{"role":"assistant","content":[{"type":"text","text":"API Error"}]}}\n' "$1" "$session"
}

assistant_ok() {
  printf '{"type":"assistant","parent_tool_use_id":%s,"session_id":"%s","message":{"role":"assistant","content":[{"type":"text","text":"recovered"}]}}\n' "$1" "$session"
}

# A tool-loop turn: two main-loop requests near 100k and a 180k subagent request; the result sums them past the cap.
multi() {
  printf '{"type":"assistant","parent_tool_use_id":null,"session_id":"%s","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_m1","name":"Task","input":{}}],"usage":{"input_tokens":90000,"cache_read_input_tokens":10000,"output_tokens":20}}}\n' "$session"
  printf '{"type":"assistant","parent_tool_use_id":"toolu_m1","session_id":"%s","message":{"role":"assistant","content":[{"type":"text","text":"sub"}],"usage":{"input_tokens":180000,"output_tokens":5}}}\n' "$session"
  printf '{"type":"assistant","parent_tool_use_id":null,"session_id":"%s","message":{"role":"assistant","content":[{"type":"text","text":"multi done"}],"usage":{"input_tokens":1000,"cache_creation_input_tokens":2000,"cache_read_input_tokens":105000,"output_tokens":30}}}\n' "$session"
  printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":1200,"session_id":"%s","user_message_uuids":["%s"],"result":"done","usage":{"input_tokens":91000,"cache_creation_input_tokens":2000,"cache_read_input_tokens":115000,"output_tokens":50}}\n' "$session" "$uuid"
}

slow=0
# The id of the message that is answered: claude repeats it on the result.
uuid=
while IFS= read -r line; do
  case "$line" in
  *'"subtype":"interrupt"'*)
    printf '{"type":"control_response","response":{"subtype":"success"}}\n'
    if [ "$slow" = 1 ]; then
      slow=0
      result error_during_execution true interrupted
    fi
    continue
    ;;
  *'"type":"user"'*) ;;
  *) continue ;;
  esac
  printf '%s\n' "$line" >>"$store/$session"
  printf 'user %s\n' "$line" >>"$log"
  n=$(wc -l <"$store/$session" | tr -d ' ')
  uuid=$(printf '%s' "$line" | sed -nE 's/.*"uuid":"([^"]*)".*/\1/p')
  # Keeps the JSON escapes, so quoted prompts still echo as valid JSON.
  text=$(printf '%s' "$line" | sed -nE 's/.*"text":"(([^"\\]|\\.)*)".*/\1/p')
  printf '{"type":"system","subtype":"init","claude_code_version":"2.1.358","session_id":"%s","tools":[],"mcp_servers":[{"name":"akort","status":"connected"}]}\n' "$session"
  if [ "$text" = MULTI ]; then
    multi
    continue
  fi
  printf '{"type":"assistant","session_id":"%s","message":{"role":"assistant","content":[{"type":"text","text":"echo[%s]: %s"}],%s}}\n' "$session" "$n" "$text" "$usage"
  printf '{"type":"assistant","session_id":"%s","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_%s","name":"mcp__akort__status","input":{"turn":%s}}],%s}}\n' "$session" "$n" "$n" "$usage"
  # When FAKE_CLAUDE_GATE is set, block while that file exists before emitting final output and result.
  if [ -n "${FAKE_CLAUDE_GATE:-}" ] && [ -e "$FAKE_CLAUDE_GATE" ]; then
    while [ -e "$FAKE_CLAUDE_GATE" ]; do
      sleep 0.05
    done
    printf '{"type":"assistant","session_id":"%s","message":{"role":"assistant","content":[{"type":"text","text":"after-gate[%s]: %s"}],%s}}\n' "$session" "$n" "$text" "$usage"
  fi
  case "$text" in
  ERR429*)
    printf '{"type":"system","subtype":"api_retry","attempt":1,"max_retries":1,"retry_delay_ms":2500,"error_status":429,"session_id":"%s"}\n' "$session"
    result success true "API Error: 429 rate_limit_error"
    ;;
  ERR529*) result success true "API Error: 529 overloaded_error" ;;
  ERR401*) result success true "API Error: 401 authentication_error" ;;
  ERRNET*) result success true "API Error: Unable to connect to API (ECONNREFUSED)" ;;
  ERRLIMIT*) result success true "Claude AI usage limit reached|1900000000" ;;
  ERRTOOL*) result error_during_execution true "tool exploded" ;;
  RLFIVE*)
    rate_limit rejected 1900000000 five_hour
    result_errors "You have hit your limit"
    ;;
  RLWEEK*)
    rate_limit rejected 1900100000 seven_day_opus
    result_errors "You have hit your limit"
    ;;
  RLMS*)
    rate_limit rejected 1900000000000 five_hour
    result_errors "You have hit your limit"
    ;;
  ASSISTRL*)
    api_retry 4000 null rate_limit
    assistant_error rate_limit
    result_errors "request failed"
    ;;
  ASSISTERR_*)
    code=${text#ASSISTERR_}
    assistant_error "${code%% *}"
    result_errors "request failed"
    ;;
  ERRARR*) result_errors "API Error: 529 overloaded_error" ;;
  RECOVERA*)
    api_retry 9000 429 rate_limit
    rate_limit rejected 1900000000 five_hour
    assistant_error rate_limit
    assistant_ok null
    result_errors "API Error: 529 overloaded_error"
    ;;
  RECOVERB*)
    api_retry 9000 429 rate_limit
    rate_limit rejected 1900000000 five_hour
    rate_limit allowed 1900000000 five_hour
    result_errors "API Error: 529 overloaded_error"
    ;;
  KEEPSIDE*)
    rate_limit rejected 1900000000 five_hour
    assistant_ok '"toolu_sub"'
    result_errors "request failed"
    ;;
  SLOW*) slow=1 ;;
  FAIL*) result error_during_execution true boom ;;
  *) result success false done ;;
  esac
done
echo "eof $session" >>"$log"
exit 0
