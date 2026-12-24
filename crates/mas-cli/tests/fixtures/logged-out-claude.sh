#!/bin/sh
# Stands in for a Claude CLI that nobody has logged in to.
if [ "${1-}" = --version ]; then
    echo "0.0.0 (fake)"
    exit 0
fi
echo '{"type":"system","subtype":"init","session_id":"fake","apiKeySource":"none","model":"fake"}'
echo '{"type":"assistant","message":{"id":"x","role":"assistant","model":"<synthetic>","content":[{"type":"text","text":"Not logged in - Please run /login"}],"usage":{"input_tokens":0,"output_tokens":0}},"error":"authentication_failed","session_id":"fake"}'
echo '{"type":"result","subtype":"success","is_error":true,"num_turns":1,"result":"Not logged in - Please run /login","session_id":"fake","total_cost_usd":0,"usage":{"input_tokens":0,"output_tokens":0}}'
exit 1
