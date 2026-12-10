#!/usr/bin/env bash
# Give a demo home the sizes of a lived-in one, for the Space shot: home videos in Movies,
# an album in Music and phone videos in the Camera Roll, a few GB in all.
#
#   scripts/demo/add-weight.sh <home>     # make-demo.sh runs it; safe to run again
#
# Every file is an APFS clone of one 2 GB file cut to its own length, and the source is
# removed after, so the set costs about 2 GB of real disk while each file reports its
# full size on disk. Only folders no other shot lists get them (Downloads and Projects
# stay as they are).
set -euo pipefail
home=${1:?usage: add-weight.sh <home>}
cd "$home"

base=.demo-weight
mkfile 2g "$base"

weigh() { # <size in MB> <path>
  mkdir -p "$(dirname "$2")"
  rm -f "$2"
  cp -c "$base" "$2"
  truncate -s "$(($1 * 1024 * 1024))" "$2"
  touch -t 202611121840 "$2"
}
weigh 1940 "Movies/Summer at the lake.mov"
weigh 1610 "Movies/Lofoten timelapse.mov"
weigh 1290 "Movies/Exports/Lofoten timelapse 4K.mp4"
weigh 870 "Movies/Exports/Birthday.mp4"
weigh 412 "Pictures/Camera Roll/IMG_4118.mov"
weigh 286 "Pictures/Camera Roll/IMG_4121.mov"
weigh 147 "Pictures/Camera Roll/IMG_4124.mov"
i=1
for track in "Harbour lights" "Low tide" "North wind" "The long way home" "Gulls" "Last ferry"; do
  weigh $((38 + i * 7)) "Music/Albums/Live at the Harbour/0$i $track.flac"
  i=$((i + 1))
done
rm "$base"
touch -t 202611121840 Movies Movies/Exports Music Music/Albums "Music/Albums/Live at the Harbour" "Pictures/Camera Roll"
