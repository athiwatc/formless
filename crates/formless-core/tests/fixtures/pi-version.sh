#!/bin/sh
set -eu
[ "$#" -eq 1 ] && [ "$1" = --version ] || exit 99
case "${0##*/}" in
    empty) exit 0 ;;
    diagnostic) printf 'private diagnostic' ;;
    unsuccessful) printf '1.6.0\n'; exit 7 ;;
    oversized) printf '%0130d' 1 ;;
    timeout) exec 1>&-; exec sleep 20 ;;
    *) exit 99 ;;
esac
