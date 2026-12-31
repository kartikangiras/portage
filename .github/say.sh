#!/bin/bash
# say.sh TITLE COMMAND...: runs the command, and puts what it says on the page of this run, but for the lines about how far
# it is. If it fails, or TELL is set, the end of that is in notes on the page, too, which anybody can read, with what
# processors these are and what their kernel said last.
set -o pipefail
title=$1
shift
"$@" 2>&1 | tee said.txt
code=$?
said=$(grep -vE '^ +[0-9]+ s  ' said.txt | cat -s)
notes() {
    # A note holds four thousand characters.
    local kind=error note='' line
    [ $code = 0 ] && kind=notice
    while IFS= read -r line; do
        line=${line//%/%25}
        if [ $((${#note} + ${#line})) -gt 3900 ]; then
            echo "::$kind title=$title::$note"
            note=''
        fi
        note+=$line%0A
    done
    echo "::$kind title=$title::$note"
}
if [ $code = 75 ]; then
    # What tests/lose.py ends with where KVM refuses to run its machine: that server is left out, and the page says so.
    echo "::notice title=$title::Left out: $(tail -n 1 <<< "$said") ($(lscpu | sed -n 's/^Model name: *//p'), Linux $(uname -r))"
    code=0
elif [ $code != 0 ] || [ -n "${TELL:-}" ]; then
    {
        echo "$(lscpu | sed -n 's/^Model name: *//p'), Linux $(uname -r)"
        grep -H . /sys/module/kvm_*/parameters/* 2> /dev/null | sed 's|.*/||' | paste -sd ' '
        tail -n 70 <<< "$said"
        # Where the machine's own check found something wrong, and what it found there.
        sudo sh -c 'grep -h WRONG tests/.built/last-run*/machine.txt tests/.built/last-run*/ask.txt' 2> /dev/null | head -n 24
        sudo dmesg | grep -vE 'systemd|audit|apparmor|loop[0-9]' | tail -n 90
    } | notes
fi
{
    echo "### $title"
    echo '```'
    echo "$said"
    echo '```'
} >> "$GITHUB_STEP_SUMMARY"
exit $code
