#!/bin/sh
# Rebuilds the ext images in this folder with the real Linux ext4 driver,
# inside a throwaway virtual machine (nothing is mounted on this computer).
#
#   KERNEL=/path/to/bzImage sh make-kernel-images.sh
#
# Needs qemu-system-x86_64 (with KVM), busybox, mke2fs, python3 and gzip.
# The kernel needs ext4, virtio-blk and devtmpfs built in. The images were
# made with Linux 7.0.14 and e2fsprogs 1.47.4.
#
# File contents come from `content(seed, len)` below; the tests rebuild them
# the same way (see `tests/kernel.rs`).
set -eu
here=$(cd "$(dirname "$0")" && pwd)
: "${KERNEL:?set KERNEL to a bzImage}"
work=$(mktemp -d "${TMPDIR:-/tmp}/foundling-ext.XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/root/bin" "$work/root/lib64" "$work/root/lib/x86_64-linux-gnu" "$work/root/data" \
    "$work/root/proc" "$work/root/sys" "$work/root/dev" "$work/root/mnt"
cp "$(command -v busybox)" "$work/root/bin/"
for lib in $(ldd "$(command -v busybox)" | grep -o '/[^ ]*'); do
    mkdir -p "$work/root$(dirname "$lib")"
    cp "$lib" "$work/root$lib"
done

python3 -I - "$work/root/data" <<'PY'
import os, sys
def content(seed, n):
    out = bytearray()
    i = 0
    while len(out) < n:
        out += b"%03d:%010d\n" % (seed, i)
        i += 1
    return bytes(out[:n])
d = sys.argv[1]
files = {1: 200000, 2: 70000, 3: 123457, 4: 5000, 5: 40000, 6: 30000, 7: 100, 8: 9000,
         9: 262144, 10: 150, 11: 33333, 12: 20000, 13: 48000}
for seed, n in files.items():
    open(os.path.join(d, str(seed)), "wb").write(content(seed, n))
for i in range(40):
    open(os.path.join(d, "f%d" % i), "wb").write(content(100 + i, 16384))
PY

# ext4: the scenario every test relies on. One mount, like a day of use:
# files written, synced, then deleted.
cat > "$work/root/ext4.sh" <<'SH'
set -e
mount -t ext4 /dev/vda /mnt
cd /mnt
mkdir -p Photos/2024 Documents Trip Many
dd if=/data/11 of=sparse.bin bs=4096 seek=10 2>/dev/null
i=0
while [ $i -lt 200 ]; do
    printf 'entry %d\n' $i > "Many/an-entry-with-a-rather-long-name-$i.txt"
    i=$((i + 1))
done
# Fill the volume with 16 KiB files, then free every other one: all free
# space is now small gaps, so every larger file written after is fragmented.
mkdir fill
i=0
while cp /data/f0 fill/$i 2>/dev/null; do i=$((i + 1)); done
rm -f fill/$i
sync
j=0
while [ $j -lt $i ]; do rm fill/$j; j=$((j + 2)); done
sync
cp /data/1 Photos/2024/IMG_0001.JPG
cp /data/2 Photos/2024/IMG_0002.JPG
cp /data/3 Documents/report.pdf
cp /data/4 notes.txt
cp /data/5 Trip/a.jpg
cp /data/6 Trip/b.jpg
cp /data/7 tiny.txt
cp /data/8 keep.txt
cp /data/10 Documents/small.txt
ln keep.txt Documents/keep-link.txt
ln -s keep.txt link-to-keep
cp /data/9 big.bin
sync
touch -d "2024-05-06 07:08:09" Photos/2024/IMG_0001.JPG Photos/2024/IMG_0002.JPG Documents/report.pdf \
    notes.txt Trip/a.jpg Trip/b.jpg tiny.txt keep.txt big.bin Documents/small.txt
sync
rm Photos/2024/IMG_0001.JPG Documents/report.pdf notes.txt big.bin tiny.txt Documents/small.txt
rm -r Trip
i=0
while [ $i -lt 200 ]; do rm "Many/an-entry-with-a-rather-long-name-$i.txt"; i=$((i + 20)); done
sync
cd /
umount /mnt
SH

# ext3 (1 KiB blocks, indirect blocks), through the same driver.
cat > "$work/root/ext3.sh" <<'SH'
set -e
mount -t ext3 /dev/vda /mnt
cd /mnt
mkdir Music
cp /data/12 Music/song.mp3
cp /data/13 old.doc
cp /data/4 notes.txt
touch -d "2023-01-02 03:04:05" Music/song.mp3 old.doc notes.txt
sync
rm Music/song.mp3 old.doc
sync
cd /
umount /mnt
SH

cat > "$work/root/init" <<'SH'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev
sh /$(cat /scenario) && echo SCENARIO-OK
poweroff -f
SH
chmod +x "$work/root/init"

run() { # scenario size mkfs-args...
    name=$1; size=$2; shift 2
    img="$work/$name.img"
    rm -f "$img"
    E2FSPROGS_FAKE_TIME=1700000000 mke2fs -q -F -U 6d5f2e2a-0b4c-4a8e-9a3d-2b1c0d9e8f7a -E nodiscard "$@" "$img" "$size"
    echo "$name.sh" > "$work/root/scenario"
    (cd "$work/root" && find . | cpio -o -H newc 2>/dev/null | gzip) > "$work/initrd.gz"
    out=$(qemu-system-x86_64 -enable-kvm -cpu host -m 256 -nographic -no-reboot \
        -kernel "$KERNEL" -initrd "$work/initrd.gz" -append "console=ttyS0 quiet panic=-1" \
        -drive "file=$img,format=raw,if=virtio")
    echo "$out" | grep -q SCENARIO-OK || { echo "$out"; exit 1; }
    e2fsck -fn "$img"
    gzip -9 -n -c "$img" > "$here/$name-kernel.img.gz"
}
run ext4 24M -t ext4 -b 4096 -O inline_data -L LINUXCARD
run ext3 16M -t ext3 -b 1024 -L OLDDISK
ls -l "$here"
