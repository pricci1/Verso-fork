#!/bin/sh
# The output helper in tests (tests/serve.rs). The name it is run by says how
# it behaves; what it is given goes to heard-1, heard-2, ... beside it.
dir=${0%/*}
n=1
while [ -e "$dir/heard-$n" ]; do n=$((n + 1)); done
: >"$dir/heard-$n"
echo "$$ $*" >"$dir/run-$n"
case ${0##*/} in
keeps) echo playing; exec cat >"$dir/heard-$n" ;; # takes everything at once
holds) echo playing; head -c 240000 >"$dir/heard-$n"; exec sleep 60 ;; # 2.5 s
sips) echo playing; head -c 72000 >"$dir/heard-$n"; exec sleep 60 ;;   # 0.75 s
dies) exit 3 ;;
breaks) echo playing; exit 4 ;;
lingers) echo playing; cat >"$dir/heard-$n"; exec sleep 60 ;; # takes it all, stays
mute) exec sleep 60 ;;
esac
