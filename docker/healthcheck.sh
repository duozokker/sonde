#!/bin/bash
# GET /healthz without shipping curl. Exit 0 only on HTTP 200.
set -euo pipefail
exec 3<>"/dev/tcp/127.0.0.1/${SONDE_BIND_ADDR##*:}"
printf 'GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n' >&3
read -r -t 4 _ status _ <&3
[[ $status == 200 ]]
