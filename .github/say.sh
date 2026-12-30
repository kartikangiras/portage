#!/bin/bash
# say.sh TITLE COMMAND...: runs the command, and puts what it says on the page of this run, but for the lines about how far
# it is.
set -o pipefail
title=$1
shift
"$@" | tee said.txt
code=$?
{
    echo "### $title"
    echo '```'
    grep -vE '^ +[0-9]+ s  ' said.txt | cat -s
    echo '```'
} >> "$GITHUB_STEP_SUMMARY"
exit $code
