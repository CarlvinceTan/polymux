# mirror DIR FILE...: removes the files of DIR that none of FILE names, so another tree's leftovers cannot build in.
mirror() {
    dir=$1
    shift
    for old in "$dir"/*; do
        [ -f "$old" ] || continue
        keep=
        for file; do
            [ "${file##*/}" = "${old##*/}" ] && keep=1
        done
        [ -n "$keep" ] || rm -f -- "$old"
    done
}
