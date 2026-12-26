#!/bin/sh
# Stands in for the Claude CLI: takes the same arguments, writes the same kind of stream and
# makes the same edits as the scripted agents. There is no model behind it.
set -eu
if [ "${1-}" = --version ]; then
    echo "0.0.0 (fake)"
    exit 0
fi

# Fails unless called the way the harness is meant to call the real one.
[ "${1-}" = -p ] && [ -n "${2-}" ] || { echo "fake-claude: no prompt" >&2; exit 2; }
prompt=$2
shift 2
case " $* " in
*" --output-format stream-json "*) ;;
*) echo "fake-claude: expected --output-format stream-json" >&2; exit 2 ;;
esac
case " $* " in
*" --permission-mode acceptEdits "*) ;;
*) echo "fake-claude: nobody is there to accept edits" >&2; exit 2 ;;
esac
case " $* " in
*" --add-dir .. "*) ;;
*) echo "fake-claude: may not read the provider's code beside the workspace" >&2; exit 2 ;;
esac

# With the program that runs the tests, as the real one is told to do.
if [ -f go.mod ]; then
    fixtures=fixtures-go provider=api/v1/item_spec.go new=Quantity check=../check/run
    may="Bash(../check/run:*)"
else
    fixtures=fixtures provider=inventory_api/__init__.py new='"quantity"' check="python3 ../check.py"
    may="Bash(python3:*)"
fi
case " $* " in
*"$may"*) ;;
*) echo "fake-claude: may not run the tests" >&2; exit 2 ;;
esac

demo=$(cd "$(dirname "$0")/../../../../demo" && pwd)
echo '{"type":"system","subtype":"init","session_id":"fake","apiKeySource":"none","model":"fake"}'
done="Changed the field."
if [ -d shop ] || [ -d pricing ] || [ -d checkout ] || [ -d quotes ]; then
    # Work for a ticket. The last message is what the others get to read.
    fixtures=$(echo "$fixtures" | sed 's/^fixtures/tickets/')
    case $prompt in
    *"Write the code for"*) agent=code ;;
    *) agent=test ;;
    esac
elif [ ! -f "$provider" ]; then
    agent=adapt
elif grep -q "$new" "$provider"; then
    agent=a-contract
else
    agent=a-expand
fi
case $agent in
test | code)
    done=$(printf '%s\n' "$prompt" | "$demo/$fixtures/agents/$agent.sh")
    # New tests fail, and that is what they are for.
    $check >&2 || [ $agent = test ]
    ;;
*)
    "$demo/$fixtures/agents/$agent.sh" >&2
    $check >&2
    ;;
esac
echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Done."}],"usage":{"input_tokens":1000,"output_tokens":200}},"session_id":"fake"}'
echo '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"'"$done"'","session_id":"fake","total_cost_usd":0.25,"usage":{"input_tokens":1000,"output_tokens":200}}'
