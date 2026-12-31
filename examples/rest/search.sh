#!/bin/sh
set -eu

address="${RUSTLINK_ADDRESS:-localhost:2333}"

curl --fail --silent --show-error --get "http://$address/v4/loadtracks" \
  --header "Authorization: $RUSTLINK_PASSWORD" \
  --data-urlencode "identifier=${1:?usage: search.sh 'ytmsearch:song name'}"
