#!/usr/bin/env bash
# Clip for the R5A browser test. Usage: r5a_material.sh DIR SPEECH.
# SPEECH is your own Japanese recording of about 40 s, in any format FFmpeg reads.
# Video 2..46 s with the frame number in its brightness, speech from 3.5 s.
set -euo pipefail
ffmpeg -v error -nostdin -y \
  -itsoffset 2 -f lavfi -i "color=black:s=640x360:r=5:d=44,format=yuv420p,geq=lum='20+mod(N*7\,200)':cb=128:cr=128" \
  -itsoffset 3.5 -i "$2" \
  -map 0:v -map 1:a -fps_mode passthrough -c:v libx264 -bf 2 -qp 10 -g 10 -c:a aac -ar 16000 -ac 1 -b:a 128k \
  "$1/r5a.mp4"
