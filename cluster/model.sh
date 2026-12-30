#!/bin/bash
# model.sh URL [TOKENS [FOLDER]]: a language model that is loaded straight into a machine's memory, and answers there.
#
# It runs inside a machine that was made from the image ghcr.io/ggml-org/llama.cpp:server. No disk is asked to hold the
# model: it comes over the network into a file in memory, and llama.cpp works on that. Each question is answered with
# TOKENS (200) tokens at most, always the likeliest next one, and without the thinking that some models do first. What
# llama.cpp then says of its speed is told. In the end the file is read once more: if its SHA-256 is the one that Hugging Face
# has noted for it, then every byte of the model is still right.
#
# With FOLDER, the model goes there, onto the machine's disk, and llama.cpp reads what it needs of it each time it has no room
# to keep it in memory: this is what one would do without a second server.
#
# /tmp/tokens says when each token came. `touch /tmp/ask` has the questions asked once more, `touch /tmp/close` ends it.
set -euo pipefail
url=$1 tokens=${2:-200} model=${3:-/mnt}/model.gguf at=http://127.0.0.1:8080
questions=(
    "Why does a ship float although steel is heavier than water?"
    "How does a canal lock lift a boat? Explain it in a few sentences."
    "Write a short story about a boat that is carried over land."
)
# How a question is put to the model, as its makers have it, and past the thinking that it would do first.
case $url in
    *gpt-oss*) before='<|start|>user<|message|>' after='<|end|><|start|>assistant<|channel|>final<|message|>' ;;
    *) before='<|im_start|>user\n' after='<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n' ;;
esac
say() { printf '%6d s  %s\n' "$SECONDS" "$*"; }
mib() { awk -v what="$1:" '$1 == what {print int($2 / 1024)}' /proc/meminfo; }

mount -t tmpfs -o size=1T,mode=755 none /mnt
mkdir -p "$(dirname "$model")"
say "$(nproc) processors, $(mib MemTotal) MiB of memory"

# Hugging Face says how long a file is and what its SHA-256 is before it sends one on to where the file lies.
heads=$(curl -fsSI --retry 5 "$url" | tr -d '\r')
told() { sed -n "s/^$1: *\"\{0,1\}\([^\"]*\)\"\{0,1\}\$/\1/Ip" <<< "$heads" | tail -1; }
long=$(told x-linked-size) sum=$(told x-linked-etag)
say "the model has ${long:-?} bytes"
[ -n "$long" ] || exit 1
# Eight parts of 128 MiB come at a time, for one connection alone is slow. What is near in the file is so in memory, too.
part=$((128 << 20))
loads() {
    until curl -fsSL -r "$1-$(($1 + part - 1))" "$url" |
        dd of="$model" bs=1M iflag=fullblock oflag=seek_bytes seek="$1" conv=notrunc status=none; do sleep 1; done
}
export -f loads
export url model part
: > "$model"
seq 0 "$part" "$((long - 1))" | xargs -P 8 -I{} bash -o pipefail -c 'loads {}' & loading=$!
while kill -0 "$loading" 2> /dev/null; do
    sleep 10
    say "$(du -m "$model" | cut -f1) MiB loaded"
done
wait "$loading"
[ "$(stat -c %s "$model")" = "$long" ] || { say "the model is not whole"; exit 1; }

# Without a copy of anything: not of the weights in an order of its own, nor of what was asked before.
/app/llama-server -m "$model" -t "$(nproc)" -c 2048 -np 1 -cram 0 -ctxcp 0 --no-repack --no-warmup --no-ui \
    --host 127.0.0.1 --port 8080 > /tmp/server 2>&1 & server=$!
until curl -fs "$at/health" > /dev/null; do
    kill -0 "$server" 2> /dev/null || { tail -20 /tmp/server; exit 1; }
    sleep 1
done
say "the model is ready, $(mib MemAvailable) MiB of memory are left"

ask() {
    local prompt="$before$1$after" line text
    say "$1"
    echo "# $1" >> /tmp/tokens
    while IFS= read -r line; do
        text=$(sed -n 's/^data: {.*"content":"\(\([^"\\]\|\\.\)*\)".*/\1/p' <<< "$line")
        [ -z "$text" ] || printf '%s %s\n' "$EPOCHREALTIME" "$text" >> /tmp/tokens
        [ -z "$text" ] || printf %b "${text//\\\"/\"}"
        [[ $line != *'"stop":true'* ]] || last=$line
    done < <(curl -fsN "$at/completion" -H 'Content-Type: application/json' \
        -d "{\"prompt\": \"$prompt\", \"n_predict\": $tokens, \"temperature\": 0, \"stream\": true, \"cache_prompt\": false}")
    echo
    say "$(sed -n 's/.*"predicted_n":\([0-9]*\).*"predicted_per_second":\([0-9]*\.[0-9]\).*/\1 tokens, \2 a second/p' <<< "$last")"
}

touch /tmp/ask
while [ ! -e /tmp/close ]; do
    if [ -e /tmp/ask ]; then
        rm /tmp/ask
        for question in "${questions[@]}"; do ask "$question"; done
    fi
    sleep 1
done
kill "$server"
wait "$server" 2> /dev/null || true
is=$(sha256sum "$model" | cut -d' ' -f1)
[ "$is" = "$sum" ] && say "done: the SHA-256 of the model is still the right one" || say "done: WRONG: the SHA-256 is $is, not ${sum:-known}"
