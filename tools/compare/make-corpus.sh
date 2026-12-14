#!/usr/bin/env bash
# Make the real files the comparison hides on its test drives.
#
#   tools/compare/make-corpus.sh <dir>
#
# Everything is made with ordinary installed tools, never with Foundling's
# own test generators, so no tool is tested on files shaped to suit it:
#   photos  ImageMagick (plasma fractal + noise, so they don't compress to
#           nothing), then exiftool adds camera EXIF and a thumbnail, as a
#           camera does
#   videos  ffmpeg, H.264 + AAC in MP4 (index at the end, as cameras write)
#   music   ffmpeg + LAME MP3 with ID3 tags
#   docs    pandoc (DOCX), LibreOffice headless (DOC, XLSX, ODT), pdflatex (PDF)
#   misc    sqlite3 database, PNG screenshot-like image, CSV, plain text
# Seeds are fixed, so the corpus is the same on every run (byte-exact output
# from ImageMagick/ffmpeg also depends on their versions).
set -euo pipefail
out=${1:?usage: make-corpus.sh <dir>}
mkdir -p "$out"/{photos,videos,music,docs,misc}
out=$(cd "$out" && pwd)
export TMPDIR=${TMPDIR:-$out/..}
lo_profile="file://$TMPDIR/lo-profile"

# ---- photos ---------------------------------------------------------------
photo() { # name seed w h date model
  local f="$out/photos/$1"
  convert -seed "$2" -size "$3x$4" plasma:fractal -attenuate 0.4 +noise Gaussian -quality 90 "$f"
  convert "$f" -thumbnail 160x120 "$TMPDIR/thumb-$2.jpg"
  exiftool -q -overwrite_original -Make=Canon "-Model=$6" "-DateTimeOriginal=$5" "-CreateDate=$5" \
    "-ThumbnailImage<=$TMPDIR/thumb-$2.jpg" "$f"
  rm -f "$TMPDIR/thumb-$2.jpg"
}
photo IMG_0001.JPG 1 2400 1600 "2024:06:01 12:31:10" "Canon EOS R6"
photo IMG_0002.JPG 2 2400 1600 "2024:06:01 12:32:10" "Canon EOS R6"
photo IMG_0003.JPG 3 2000 1500 "2024:06:01 12:33:10" "Canon EOS R6"
photo IMG_0004.JPG 4 2400 1600 "2024:06:01 12:34:10" "Canon EOS R6"
photo IMG_0005.JPG 5 1600 1200 "2024:06:01 12:35:10" "Canon EOS R6"
photo IMG_0006.JPG 6 2400 1600 "2024:06:01 12:36:10" "Canon EOS R6"
photo IMG_0007.JPG 7 2400 1600 "2024:06:01 12:37:10" "Canon EOS R6"
photo IMG_0008.JPG 8 2000 1500 "2024:06:01 12:38:10" "Canon EOS R6"
photo IMG_0101.JPG 9 1600 1200 "2024:06:02 09:01:00" "Canon EOS R6"
photo IMG_0102.JPG 10 1600 1200 "2024:06:02 09:02:00" "Canon EOS R6"
# Shot after the format (scenario 3).
photo IMG_0201.JPG 11 2400 1600 "2024:07:01 10:00:00" "Canon EOS R6"
photo IMG_0202.JPG 12 2400 1600 "2024:07:01 10:01:00" "Canon EOS R6"
photo IMG_0203.JPG 13 2000 1500 "2024:07:01 10:02:00" "Canon EOS R6"
# Big ones for fragmenting (scenario 4).
photo IMG_0301.JPG 14 3000 2000 "2024:08:01 15:00:00" "Canon EOS R6"
photo IMG_0302.JPG 15 3000 2000 "2024:08:01 15:01:00" "Canon EOS R6"
photo IMG_0303.JPG 16 3000 2000 "2024:08:01 15:02:00" "Canon EOS R6"
convert -size 1280x800 xc:white -fill '#3366cc' -draw 'rectangle 0,0 1280,60' \
  -fill black -pointsize 28 -draw "text 40,140 'Screenshot: quarterly numbers'" \
  -seed 3 +noise Uniform -attenuate 0.2 "$out/misc/screenshot.png"

# ---- videos ---------------------------------------------------------------
video() { # name seconds freq size
  ffmpeg -v error -y -f lavfi -i "testsrc2=size=$4:rate=30:duration=$2" -f lavfi -i "sine=frequency=$3:duration=$2" \
    -vf "noise=alls=16:allf=t" -c:v libx264 -preset veryfast -crf 27 -c:a aac -b:a 96k -shortest \
    -metadata creation_time="2024-06-01T12:40:00Z" -fflags +bitexact -flags:v +bitexact -flags:a +bitexact \
    "$out/videos/$1"
}
video MVI_0009.MP4 3 440 1280x720
video MVI_0010.MP4 2 660 1280x720
video MVI_0204.MP4 2 550 960x540
video MVI_0304.MP4 3 330 1280x720

# ---- music ----------------------------------------------------------------
mp3() { # name freq artist title
  ffmpeg -v error -y -f lavfi -i "sine=frequency=$2:duration=20" -f lavfi -i "anoisesrc=d=20:a=0.05:seed=$2" \
    -filter_complex amix=inputs=2 -c:a libmp3lame -b:a 192k -metadata artist="$3" -metadata title="$4" \
    -fflags +bitexact "$out/music/$1"
}
mp3 "01 Morning.mp3" 330 "The Testers" "Morning"
mp3 "02 Evening.mp3" 392 "The Testers" "Evening"

# ---- documents -------------------------------------------------------------
lorem() { # paragraphs seed
  python3 -I - "$1" "$2" <<'EOF'
import random, sys
n, seed = int(sys.argv[1]), int(sys.argv[2])
r = random.Random(seed)
words = ("budget invoice meeting quarterly report customer delivery schedule project "
         "summary revenue forecast planning contract supplier warehouse travel expense "
         "approval review deadline marketing design proposal").split()
for i in range(n):
    print(f"## Section {i+1}\n")
    print(" ".join(r.choice(words) for _ in range(r.randint(80, 160))).capitalize() + ".\n")
EOF
}
cd "$TMPDIR"
lorem 40 1 > report.md && pandoc report.md -o "$out/docs/Quarterly report.docx"
lorem 25 2 > letter.md && pandoc letter.md -o "$out/docs/Letter to bank.docx"
lorem 60 3 > thesis.md && pandoc thesis.md -o "$out/docs/Thesis draft.docx"
python3 -I - > budget.csv <<'EOF'
import random
r = random.Random(4)
print("Month,Item,Category,Amount,Paid")
for i in range(3000):
    print(f"2024-{r.randint(1,12):02d},Item {i},{r.choice(['Food','Rent','Travel','Tools'])},{r.uniform(1,999):.2f},{r.choice(['yes','no'])}")
EOF
cp budget.csv "$out/misc/budget.csv"
soffice -env:UserInstallation="$lo_profile" --headless --convert-to xlsx --outdir "$TMPDIR" budget.csv >/dev/null 2>&1
mv budget.xlsx "$out/docs/Budget 2024.xlsx"
soffice -env:UserInstallation="$lo_profile" --headless --convert-to doc --outdir "$TMPDIR" "$out/docs/Letter to bank.docx" >/dev/null 2>&1
mv "Letter to bank.doc" "$out/docs/Old letter.doc"
soffice -env:UserInstallation="$lo_profile" --headless --convert-to odt --outdir "$TMPDIR" "$out/docs/Quarterly report.docx" >/dev/null 2>&1
mv "Quarterly report.odt" "$out/docs/Notes.odt"
lorem 50 5 > paper.md
{ echo '\documentclass{article}\begin{document}'; sed 's/^## \(.*\)/\\section{\1}/' paper.md; echo '\end{document}'; } > paper.tex
pdflatex -interaction=batchmode paper.tex >/dev/null 2>&1 || true
mv paper.pdf "$out/docs/Invoice 2024-06.pdf"
pdflatex -interaction=batchmode -jobname=manual "\\documentclass{article}\\begin{document}\\section{Manual}$(lorem 30 6 | tr -d '#')\\end{document}" >/dev/null 2>&1 || true
mv manual.pdf "$out/docs/Manual.pdf"
rm -rf report.md letter.md thesis.md budget.csv paper.* manual.* "$TMPDIR/lo-profile"

# ---- misc -------------------------------------------------------------------
sqlite3 "$out/misc/messages.sqlite" <<'EOF'
CREATE TABLE messages(id INTEGER PRIMARY KEY, sender TEXT, body TEXT, sent INTEGER);
WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 6000)
INSERT INTO messages(sender, body, sent) SELECT 'friend' || (i % 17), 'message number ' || i || ' ' || hex(randomblob(40)), 1700000000 + i * 60 FROM n;
EOF
lorem 30 7 | tr -d '#' > "$out/misc/notes.txt"

# Fixed modification times, so "date kept" can be checked.
i=0
for f in "$out"/*/*; do
  touch -d "2024-06-0$((1 + i % 9)) 1$((i % 10)):2$((i % 10)):00" "$f"
  i=$((i + 1))
done
(cd "$out" && find . -type f | sort | xargs -d '\n' sha256sum) > "$out/SHA256SUMS"
du -sh "$out"
