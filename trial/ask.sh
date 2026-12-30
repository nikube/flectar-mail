#!/bin/bash
# gpg with the app's options. $1 label, $2 input or -, then the arguments.
l=$1; i=$2; shift 2; s=$(mktemp); e=$(mktemp); [ "$i" = - ] && i=/dev/stdin
printf 'hello\r\n' | setsid timeout 40 gpg --no-options --batch --yes --no-auto-key-retrieve --auto-key-locate clear --status-file $s "$@" < $i > /tmp/o 2> $e
c=$?; [ "$i" = /dev/stdin ] && c="$c"; echo "##### $l"; echo "exit $c, $(stat -c %s /tmp/o) bytes out"; sed 's/^/  stderr /' $e; sed 's/^/  status /' $s
