#!/bin/sh
# usage: check.sh OPENFX_INCLUDE HELPER [HELPER...]   (see README.md)
[ $# -ge 2 ] || { sed -n 2p "$0"; exit 2; }
here=$(cd "$(dirname "$0")" && pwd); out=$here/../../target/linux-checks; include=$1; shift
build() { # FOLDER NAME SOURCE [FLAG]
  d=$out/$1/$2.ofx.bundle/Contents/Linux-x86-64; mkdir -p "$d"
  cc -O1 -fPIC -shared -DNAME="$2" $4 -I"$include" "$here/$3" -o "$d/$2.ofx" -lm || exit 1
}
build hostcheck float hostcheck.c
build hostcheck byte hostcheck.c -DBYTE
build hostcheck crashload hostcheck.c -DCRASH_LOAD
build state state state.c
for helper in "$@"; do echo "== $helper"; python3 "$here/hostcheck.py" "$helper" || exit 1; done
echo "== state"; python3 "$here/statecheck.py" "$@"
