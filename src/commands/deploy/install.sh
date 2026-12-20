# Passed to the remote POSIX shell with individually quoted arguments.
set -eu
mode=$1
source=$2
directory=$3
name=$4
expected=$5
version=$6
run() {
    case "$mode" in
        user) "$@" ;;
        interactive) sudo -- "$@" ;;
        noninteractive) sudo -n -- "$@" ;;
        *) exit 1 ;;
    esac
}
[ ! -L "$source" ] && [ -f "$source" ] || exit 1
run mkdir -p -- "$directory"
run test ! -d "$directory/$name"
txn=$(run mktemp -d "$directory/.bcmr.install.XXXXXXXX") || exit 1
case "$txn" in "$directory"/.bcmr.install.????????) ;; *) exit 1 ;; esac
candidate=$txn/$name
cleanup() {
    run rm -f -- "$candidate" || :
    run rmdir "$txn" || :
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
run install -m 755 -- "$source" "$candidate"
# The invoking account must be able to hash and test the candidate even
# when the target parent belongs to root. It must never run it through sudo.
if [ "$mode" != user ]; then run chmod 711 "$txn"; fi
[ ! -L "$candidate" ] && [ -f "$candidate" ] || exit 1
actual=$(bcmr_sha256 "$candidate") || exit 1
if [ "$actual" != "$expected" ]; then
    printf '%s\n' 'SHA-256 mismatch for transferred deployment binary' >&2
    exit 1
fi
if ! actual_version=$("$candidate" --version 2>/dev/null) || [ "$actual_version" != "$version" ]; then
    printf 'candidate failed --version, expected %s\n' "$version" >&2
    exit 1
fi
# Use the final basename inside the staging directory. A late directory at
# the target must not redirect the move into a nested installation.
run test ! -d "$directory/$name"
run mv -f -- "$candidate" "$directory/"
