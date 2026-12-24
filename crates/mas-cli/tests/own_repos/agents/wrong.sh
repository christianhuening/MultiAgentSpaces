#!/bin/sh
# Stands in for a coding agent that changes the description of the contract and nothing else.
set -eu
mkdir -p contract
echo '{"price": {}}' > contract/price.json
