#!/bin/bash
# say.sh TITLE COMMAND...: runs the command, and puts what it says on the page of this run, but for the lines about how far
# it is. If it fails, the end of that is in notes on the page, too, which anybody can read.
set -o pipefail
title=$1
shift
"$@" 2>&1 | tee said.txt
code=$?
said=$(grep -vE '^ +[0-9]+ s  ' said.txt | cat -s)
notes() {
    # A note holds four thousand characters.
    local note='' line
    while IFS= read -r line; do
        line=${line//%/%25}
        if [ $((${#note} + ${#line})) -gt 3900 ]; then
            echo "::error title=$title::$note"
            note=''
        fi
        note+=$line%0A
    done
    echo "::error title=$title::$note"
}
if [ $code != 0 ]; then
    { sudo dmesg | tail -n 12; tail -n 70 <<< "$said"; } | notes
fi
{
    echo "### $title"
    echo '```'
    echo "$said"
    echo '```'
} >> "$GITHUB_STEP_SUMMARY"
exit $code
